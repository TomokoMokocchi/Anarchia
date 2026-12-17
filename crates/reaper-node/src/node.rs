//! The messaging engine. One `Node` = one identity, one transport, any number of friends.
//!
//! Delivery model (direct, over whatever `Transport` provides, i.e. Tor in the app):
//!  * Durable payloads (text, receipts, profile, link previews...) are sealed ONCE, stored in the
//!    contact's retry queue (persisted), and written to a stream. They leave the queue only when
//!    the peer answers `Wire::Ack{n}`. A reconnect resends whatever is still queued.
//!  * Ephemeral payloads (typing, presence heartbeats, activity) are only sent if a stream is up.
//!  * Every stream starts with a frame that says what it is for:
//!      `Hello` (new friend), `Hi` (chat with a friend), `Fetch` (download one attachment),
//!      `MediaHi` (one call track), `ServerHi` (server sync), `SyncHello` (moving the account).
//!  * Friend requests: using someone's friend string creates a request. Nothing but names goes
//!    either way until the other side accepts (`Payload::FriendAccept`).
use crate::backup::{self, BackupError, BackupReader, BackupStore, CloudLink};
use crate::state::*;
use crate::transport::{read_wire, write_wire, BoxIo, Transport, TransportError};
use reaper_core::call::Track;
use reaper_core::friend::Invite;
use reaper_core::identity::{Identity, Profile, PublicId};
use reaper_core::linkpreview::{extract_urls, fetch_preview, HttpFetcher};
use reaper_core::presence::{self, Status, HEARTBEAT_SECS};
use reaper_core::protocol::{Activity, CardInfo, MsgId, Payload, ProfileUpdate, Wire, MAX_CARD_IMAGE};
use reaper_core::server::ServerId;
use reaper_core::session::{frame_counter, Hello, Session};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tokio::time::timeout;

pub(crate) type BoxFut<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120); // 4 missed heartbeats
/// While servers are busy, a friend connection with no real exchange for this long is closed.
const FRIEND_IDLE_SECS: u64 = 120;
/// A friend's cloud message file is read this often while I'm not connected to them.
const FRIEND_POLL_SECS: u64 = 300;
/// How often profiles are re-read from the cloud (friends I'm not connected to, server members).
const PROFILE_READ_SECS: u64 = 900;
pub(crate) const DIAL_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_TEXT: usize = 32 * 1024;
/// ext7: people who asked to be my friend and said they have a cloud (their profile shows early).
const CLOUD_REQUESTERS: &str = "cloud_requesters";
fn hex_id(id: &PublicId) -> String { id.0.iter().map(|b| format!("{b:02x}")).collect() }
/// ext7: the hello of a request I sent, until they answer (it's resent until then).
fn hello_out_key(id: &PublicId) -> String { format!("hello_out:{}", hex_id(id)) }
pub(crate) fn hello_out_key_pub(id: &PublicId) -> String { hello_out_key(id) }
/// ext7: (their key, my invite's key) of a request I took: the same hello again is a retry, not a refusal.
fn hello_in_key(id: &PublicId) -> String { format!("hello_in:{}", hex_id(id)) }
/// Queue markers for profile frames: a newer one replaces an older one still waiting in the queue
/// (the gap in counters is fine, the receiver skips it).
const Q_PROFILE: MsgId = [0xC0; 16];
const Q_CARD: MsgId = [0xC1; 16];
const Q_PRONOUNS: MsgId = [0xC4; 16];
const Q_AVATAR: MsgId = [0xC2; 16];
const Q_BANNER: MsgId = [0xC3; 16];
pub(crate) const Q_SERVERS: MsgId = [0xC5; 16];
const Q_PROFILE_CLOUD: MsgId = [0xC6; 16];
/// How far back catch-up sync looks for missing messages.
const CATCHUP_DAYS: u64 = 14;

/// A friend string I made, for the UI.
#[derive(Clone, Debug)]
pub struct InviteView { pub key: [u8; 32], pub code: String, pub label: String, pub created: u64, pub expires_at: u64, pub permanent: bool, pub reusable: bool, pub uses: u32 }

/// Hex of a contact id (key for per-conversation settings).
pub fn conv_key(id: &PublicId) -> String { id.0.iter().map(|b| format!("{b:02x}")).collect() }

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("{0}")]
    Core(#[from] reaper_core::Error),
    #[error("{0}")]
    Transport(#[from] TransportError),
    #[error("{0}")]
    Vault(#[from] VaultError),
    #[error("no such contact")]
    NoSuchContact,
    #[error("that contact is blocked")]
    Blocked,
    #[error("that is your own friend string")]
    SelfInvite,
    #[error("you are already friends")]
    AlreadyFriends,
    #[error("the other side refused: {0}")]
    Refused(String),
    #[error("message is empty or too long")]
    BadMessage,
    #[error("Tor is still starting; try again in a moment")]
    NotReady,
    #[error("cloud backup: {0}")]
    Backup(#[from] BackupError),
    #[error("cloud backups are turned off in Settings")]
    BackupsDisabled,
    #[error("you can only message friends who accepted your request")]
    NotAccepted,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}
impl NodeError { pub fn other(s: impl Into<String>) -> Self { NodeError::Other(s.into()) } }

#[derive(Clone, Debug)]
pub enum Event {
    FriendAdded(PublicId),
    /// Someone used my friend string and is waiting for me to accept.
    FriendRequest(PublicId),
    ContactUpdated(PublicId),
    Connected(PublicId),
    Disconnected(PublicId),
    Presence(PublicId, Status),
    Activity(PublicId),
    Typing(PublicId),
    Message(PublicId, MsgId),
    MessageState(PublicId, MsgId, MsgState),
    MessageDeleted(PublicId, MsgId),
    /// Attachment progress/state changed.
    File(PublicId, [u8; 16]),
    Server(ServerId),
    Call(crate::calls::CallEvent),
    Transfer,
    /// Media: posts, comments or files changed.
    Social,
    /// Something the user should be told about (respects mutes; `ping` = they were mentioned;
    /// `from` = the person it's from, for their own sound).
    Notify { title: String, body: String, ping: bool, from: Option<PublicId> },
    /// My settings changed on another of my devices (the app reloads its copy).
    SettingsChanged,
}

#[derive(Default)]
pub struct NodeConfig {
    /// Builds link previews for URLs I send. Must fetch over Tor (see `reaper-tor`).
    pub fetcher: Option<Arc<dyn HttpFetcher>>,
    /// Called after every event, e.g. to wake the UI.
    pub on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called at once for every notification (title, body, ping), from the engine's own threads:
    /// phones show it even while the app's screen isn't being drawn (in the background).
    pub on_notify: Option<Arc<dyn Fn(&str, &str, bool) + Send + Sync>>,
    /// Reads friends' shared backup files (over Tor in the app).
    pub backup_reader: Option<Arc<dyn BackupReader>>,
    /// Web requests (over Tor in the app): the files of imported Discord channels.
    pub web: Option<Arc<dyn crate::backup::Http>>,
    /// Background loop period (default 5 s). Tests shorten it.
    pub tick: Option<Duration>,
    /// How long a text may sit unacknowledged before it goes into the cloud backup (default 20 s),
    /// so messages delivered promptly over Tor never touch the cloud at all.
    pub backup_grace_secs: Option<u64>,
}

/// How long after it expires a friend string still takes a request that was made in time but
/// couldn't reach me (I was offline).
pub(crate) const INVITE_GRACE_SECS: u64 = 30 * 86_400;
/// Is my request to them still waiting to reach them (made while they were offline)?
impl Node {
    pub fn request_waiting(&self, id: PublicId) -> bool {
        let st = self.inner.st();
        st.contacts.get(&id).map_or(false, |c| c.request == FriendState::Outgoing) && st.ext7.kv.contains_key(&hello_out_key(&id))
    }
    /// Is a Tor stream to them up right now?
    pub fn connected_to(&self, id: PublicId) -> bool { self.inner.conn_for(id).is_some() }
}
pub(crate) fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }
/// Total size (bytes) of every file under a directory, following subfolders.
fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| {
        let p = e.path();
        if p.is_dir() { dir_size(&p) } else { std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0) }
    }).sum()
}
pub(crate) fn rand_id() -> MsgId { let mut b = [0u8; 16]; rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b); b }

/// Does `body` ping `name` by name (@name only, not @everyone: used where "everyone" is thousands of people)?
pub fn mentions_name_only(body: &str, name: &str) -> bool {
    let (b, n) = (body.to_lowercase(), name.trim().to_lowercase());
    if n.is_empty() { return false; }
    let pat = format!("@{n}");
    b.match_indices(&pat).any(|(i, _)| b[i + pat.len()..].chars().next().map_or(true, |c| !c.is_alphanumeric() && c != '_'))
}

/// Does `body` ping someone called `name`? (`@name`, `@everyone`, `@here`; case-insensitive.)
pub fn mentions(body: &str, name: &str) -> bool {
    let b = body.to_lowercase();
    let n = name.trim().to_lowercase();
    if b.contains("@everyone") || b.contains("@here") { return true; }
    if n.is_empty() { return false; }
    let pat = format!("@{n}");
    b.match_indices(&pat).any(|(i, _)| b[i + pat.len()..].chars().next().map_or(true, |c| !c.is_alphanumeric() && c != '_'))
}

pub(crate) struct Conn {
    pub(crate) id: u64,
    pub(crate) w: AsyncMutex<WriteHalf<BoxIo>>,
    /// Queue counters already written on THIS stream (so a flush doesn't duplicate them).
    sent: Mutex<HashSet<u64>>,
}

/// What a stream is for (decided by its first frame).
pub(crate) enum Kind {
    Unknown,
    Friend(PublicId),
    Media { peer: PublicId, call_id: [u8; 16], track: Track },
    /// `trusted` = `from` is proven (a signed hello, or someone who has never signed one: an older
    /// version). False only for an unsigned hello claiming to be someone whose version signs.
    Server { id: ServerId, from: PublicId, trusted: bool },
    Sync,
    /// Another device of my own account.
    Sibling(u32),
    /// A friend's game, playing in my world (see `world.rs`).
    World { key: [u8; 32], seq: u64, tx: mpsc::Sender<Vec<u8>> },
    /// Someone asking for Media posts (see `social.rs`).
    Social(#[allow(dead_code)] crate::social::Serving),
}

pub(crate) struct Inner {
    pub(crate) transport: Arc<dyn Transport>,
    pub(crate) identity: Identity,
    pub(crate) vault: Arc<Mutex<Vault>>,
    /// Saves go to a background writer (newest snapshot wins), so nothing waits for the disk.
    save_tx: Mutex<std::sync::mpsc::Sender<(u64, Vec<u8>)>>,
    save_seq: AtomicU64,
    written_seq: Arc<AtomicU64>,
    pub(crate) dir: PathBuf,
    pub(crate) state: Mutex<State>,
    conns: Mutex<HashMap<PublicId, Arc<Conn>>>,
    presence: Mutex<HashMap<PublicId, (Status, u64)>>,
    pub(crate) activities: Mutex<HashMap<PublicId, Activity>>,
    my_activity: Mutex<Option<Activity>>,
    locks: Mutex<HashMap<PublicId, Arc<AsyncMutex<()>>>>,
    retry: Mutex<HashMap<PublicId, (u32, u64)>>,
    /// Last catch-up sync per friend (runtime only).
    catchup: Mutex<HashMap<PublicId, u64>>,
    typing_sent: Mutex<HashMap<PublicId, u64>>,
    events: mpsc::UnboundedSender<Event>,
    pub(crate) cfg: NodeConfig,
    next_conn: AtomicU64,
    pub(crate) shutdown: watch::Sender<bool>,
    /// Held while a message is opened and put in its chat (both or neither are in the last save).
    taking_in: RwLock<()>,
    pub(crate) store: RwLock<Option<Arc<dyn BackupStore>>>,
    /// The cloud as linked (`store` may be a read-only view of it on a device that doesn't write).
    pub(crate) raw_store: RwLock<Option<Arc<dyn BackupStore>>>,
    last_poll: Mutex<HashMap<PublicId, u64>>,
    /// Last real exchange (messages, typing, calls; not presence heartbeats) per friend.
    pub(crate) friend_active: Mutex<HashMap<PublicId, u64>>,
    /// When my server list was last checked for friends (0 = now, something changed).
    pub(crate) srv_list_at: Mutex<u64>,
    /// When the friend inbox was last read.
    pub(crate) inbox_at: Mutex<u64>,
    /// Waiting friend requests are being retried.
    pub(crate) queue_busy: Mutex<std::collections::HashSet<PublicId>>,
    /// Waiting friend requests being retried (their own set: the hello resends use `queue_busy`).
    pub(crate) queued_busy: Mutex<std::collections::HashSet<PublicId>>,
    pub(crate) gif_at: Mutex<u64>,
    /// My other devices: when each was last heard from (decides who writes the cloud).
    pub(crate) sib_alive: Mutex<HashMap<u32, u64>>,
    /// When I last told my other devices I'm alive.
    pub(crate) sib_alive_sent: Mutex<u64>,
    /// Was this device the cloud writer at the last check.
    pub(crate) was_writer: std::sync::atomic::AtomicU8,
    /// When this node started (seconds).
    pub(crate) started_at: u64,
    /// A repositories pass is running (they mustn't overlap).
    pub(crate) repos_busy: std::sync::atomic::AtomicBool,
    pub(crate) gif_busy: std::sync::atomic::AtomicBool,
    pub(crate) gifs_pulled: std::sync::atomic::AtomicBool,
    pub(crate) sib_at: Mutex<u64>,
    pub(crate) sib_busy: std::sync::atomic::AtomicBool,
    /// One account-copy upload at a time (two at once could each make a different key).
    pub(crate) ca_busy: tokio::sync::Mutex<()>,
    pub(crate) old_copy_removed: std::sync::atomic::AtomicBool,
    /// My shared files' comment permission was checked this run.
    pub(crate) comments_checked: std::sync::atomic::AtomicBool,
    /// An imported account's restore from the cloud is running.
    pub(crate) restoring: std::sync::atomic::AtomicBool,
    /// Friends whose cloud file still has to be read this session (None = the launch scan hasn't run).
    to_scan: Mutex<Option<HashSet<PublicId>>>,
    backup_busy: AsyncMutex<()>,
    pub(crate) files: crate::files::Files,
    pub(crate) servers_rt: crate::servers::ServerRuntime,
    pub(crate) history: crate::history::HistoryRt,
    pub(crate) calls: crate::calls::Calls,
    pub(crate) voice: crate::voice::Voice,
    pub(crate) world: crate::world::World,
    pub(crate) social: crate::social::Social,
    pub(crate) threads: crate::community::Threads,
    pub(crate) repos: crate::repos::Repos,
    pub(crate) limits: crate::ratelimit::Limits,
    pub(crate) pics: crate::member_pics::Pics,
    pub(crate) transfer: Mutex<Option<crate::transfer::Outgoing>>,
    /// On-demand ephemeral downloads (runtime only). `open_conv` = the conversation showing in the UI
    /// (conv_key: DM = contact id hex, server = "<server hex>/<channel hex>"); `conv_seen` = when each
    /// conversation was last open. A file auto-downloaded on demand is kept while its conversation is
    /// open and for a grace period after leaving, then swept — unless it's open in the player.
    pub(crate) open_conv: Mutex<Option<String>>,
    pub(crate) conv_seen: Mutex<HashMap<String, u64>>,
    /// Attachments open in the browser/player right now: never swept while open.
    pub(crate) media_open: Mutex<HashSet<[u8; 16]>>,
    /// So threads outside the runtime (audio/capture callbacks) can start tasks.
    pub(crate) rt: tokio::runtime::Handle,
}

#[derive(Clone)]
pub struct Node { pub(crate) inner: Arc<Inner> }

/// Whether the app is in the foreground. One account per process, so a process-global is enough.
/// Starts true (desktop stays true forever); phones flip it on background/foreground so that
/// `Inner::my_status` broadcasts Offline while the app isn't actually on screen.
static FOREGROUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn in_foreground() -> bool { FOREGROUND.load(Ordering::Relaxed) }

impl Node {
    /// Unlock (or create) the encrypted data file in `dir` and start the engine.
    /// Must be called inside a tokio runtime. `incoming` is the transport's inbound stream channel.
    pub fn open(
        dir: &Path, passphrase: &str, default_name: &str,
        transport: Arc<dyn Transport>, incoming: mpsc::Receiver<BoxIo>, cfg: NodeConfig,
    ) -> Result<(Node, mpsc::UnboundedReceiver<Event>), NodeError> {
        let (vault, st) = Vault::open(dir, passphrase)?;
        let mut st = match st { Some(s) => s, None => { let s = State::fresh(&reaper_core::identity::clip_name(default_name), dir.to_path_buf()); vault.save(&s)?; s } };
        // Names are at most 15 characters now: a longer one picked before is cut once, as a new
        // version of my card (so friends and servers get the short one).
        let clipped = reaper_core::identity::clip_name(&st.profile.username);
        if !clipped.is_empty() && clipped != st.profile.username.trim() {
            st.profile.username = clipped;
            let t = now().max(st.ext7.get::<u64>("card_at").unwrap_or(0) + 1);
            st.ext7.set("card_at", &t);
            vault.save(&st)?;
        }
        // One-time: friend/server file uploads default to 1 MB/s (passive limit). Applied once, so a
        // user who later picks "unlimited" (0) keeps it; downloads stay unlimited.
        if st.ext7.get::<bool>("up_rate_1mbps_v1") != Some(true) {
            if st.ext6.up_kbps == 0 { st.ext6.up_kbps = 1024; }
            st.ext7.set("up_rate_1mbps_v1", &true);
            vault.save(&st)?;
        }
        // One-time: storage-aware defaults. The auto-download cap defaults to 20 MB; on a small device
        // (under 15 GB free) it drops to 5 MB and downloaded files auto-delete after a day (5 years
        // otherwise). Applied once, and only while the settings are still at the old defaults, so a
        // user who has customised them keeps their choice. All of it stays user-adjustable.
        if st.ext7.get::<bool>("storage_defaults_v1") != Some(true) {
            const MIB: u64 = 1024 * 1024;
            let small = Self::free_disk(dir).map_or(false, |f| f < 15 * 1024 * MIB);
            let ad = &st.settings.auto_download;
            if ad.images == 5 * MIB && ad.audio == 5 * MIB && ad.video == 0 && ad.other == 0 {
                let cap = if small { 5 * MIB } else { 20 * MIB };
                st.settings.auto_download = reaper_core::settings::AutoDownload { images: cap, audio: cap, video: cap, other: cap };
            }
            if st.settings.auto_delete.attachments_after_days.is_none() {
                st.settings.auto_delete.attachments_after_days = Some(if small { 1 } else { 5 * 365 });
            }
            st.ext7.set("storage_defaults_v1", &true);
            vault.save(&st)?;
        }
        Ok(Self::start(dir, vault, st, transport, incoming, cfg))
    }

    pub(crate) fn start(dir: &Path, vault: Vault, st: State, transport: Arc<dyn Transport>, incoming: mpsc::Receiver<BoxIo>, cfg: NodeConfig) -> (Node, mpsc::UnboundedReceiver<Event>) {
        let identity = Identity::from_secret_bytes(st.identity_secret);
        let vault = Arc::new(Mutex::new(vault));
        let written = Arc::new(AtomicU64::new(0));
        let (save_tx, save_rx) = std::sync::mpsc::channel::<(u64, Vec<u8>)>();
        {
            let (v, w) = (vault.clone(), written.clone());
            std::thread::Builder::new().name("vault-writer".into()).spawn(move || {
                while let Ok(mut job) = save_rx.recv() {
                    // A burst of saves (many messages at once) becomes one write of the newest state.
                    while let Ok(newer) = save_rx.try_recv() { job = newer; }
                    let g = v.lock().unwrap();
                    if job.0 <= w.load(Ordering::SeqCst) { continue; }
                    if let Err(e) = g.write_plain(&job.1) { tracing::error!("saving state failed: {e}"); }
                    w.store(job.0, Ordering::SeqCst);
                }
            }).expect("vault writer");
        }
        let (etx, erx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            transport, identity, vault: vault.clone(), save_tx: Mutex::new(save_tx), save_seq: AtomicU64::new(0), written_seq: written.clone(), dir: dir.to_path_buf(), state: Mutex::new(st),
            conns: Default::default(), presence: Default::default(), activities: Default::default(), my_activity: Default::default(),
            locks: Default::default(), retry: Default::default(), catchup: Default::default(), typing_sent: Default::default(), events: etx, cfg,
            next_conn: AtomicU64::new(1), shutdown: watch::channel(false).0, taking_in: RwLock::new(()),
            store: RwLock::new(None), raw_store: RwLock::new(None), last_poll: Default::default(), friend_active: Default::default(), srv_list_at: Mutex::new(0), inbox_at: Mutex::new(0), queue_busy: Default::default(), queued_busy: Default::default(), gif_at: Mutex::new(0), sib_alive: Default::default(), sib_alive_sent: Mutex::new(0), was_writer: Default::default(), started_at: now(), repos_busy: Default::default(), gif_busy: Default::default(), gifs_pulled: Default::default(), sib_at: Mutex::new(0), sib_busy: Default::default(), ca_busy: Default::default(), old_copy_removed: Default::default(), comments_checked: Default::default(), restoring: Default::default(), to_scan: Mutex::new(None), backup_busy: AsyncMutex::new(()),
            files: Default::default(), servers_rt: Default::default(), history: Default::default(), calls: Default::default(), voice: Default::default(), world: Default::default(), social: Default::default(), threads: Default::default(), repos: Default::default(), limits: Default::default(), pics: Default::default(), transfer: Mutex::new(None),
            open_conv: Default::default(), conv_seen: Default::default(), media_open: Default::default(),
            rt: tokio::runtime::Handle::current(),
        });
        inner.social_load();
        tokio::spawn(inner.clone().accept_loop(incoming));
        tokio::spawn(inner.clone().maintenance());
        (Node { inner }, erx)
    }

    /// Stop all background work and close every stream. State is already saved after each change.
    pub fn shutdown(&self) {
        // Stop first, save second: from here on nothing is confirmed to anyone any more, so whatever
        // was confirmed is in this save. (The other way round, something arriving in between was
        // confirmed and lost: the sender never sent it again.)
        self.inner.shutdown.send_replace(true);
        drop(self.inner.taking_in.write().unwrap_or_else(|e| e.into_inner())); // let one being taken in finish
        self.inner.save_now();
        self.inner.social_save();
        self.inner.conns.lock().unwrap().clear();
        self.inner.calls.clear();
    }

    // ---------- identity / views ----------
    pub fn onion(&self) -> String { self.inner.transport.onion() }
    pub fn my_id(&self) -> PublicId { self.inner.identity.public() }
    pub fn my_profile(&self) -> Profile { self.inner.st().profile.clone() }
    pub fn my_tag(&self) -> String { let s = self.inner.st(); s.profile.display_tag(&self.inner.identity.public()) }
    pub fn data_dir(&self) -> PathBuf { self.inner.dir.clone() }
    pub fn settings(&self) -> reaper_core::settings::Settings { self.inner.st().settings.clone() }
    /// Replace settings (the UI edits a copy and writes it back). Status is applied via `set_status`.
    pub fn set_settings(&self, s: reaper_core::settings::Settings) {
        let sharing_off = {
            let mut st = self.inner.st();
            // (When the shared part changed: my other devices take the newest.)
            if crate::devices::settings_digest(&st.settings) != crate::devices::settings_digest(&s) { st.ext7.set("settings_at", &now()); }
            let status = st.settings.status;
            let was = st.settings.activity_sharing;
            st.settings = s; st.settings.status = status;
            was && !st.settings.activity_sharing
        };
        self.inner.save();
        if sharing_off { self.set_activity(None); }
    }
    /// Friend strings I've made that nobody has used yet.
    pub fn pending_invite_count(&self) -> usize { let t = now(); self.inner.st().pending_invites.iter().filter(|p| p.invite.expires_at >= t).count() }
    pub fn safety_number(&self, id: PublicId) -> String { PublicId::safety_number(&self.inner.identity.public(), &id) }

    /// Change the passphrase that encrypts the data file. Needs the current one (you must be logged in).
    pub fn change_passphrase(&self, old: &str, new: &str) -> Result<(), NodeError> {
        if new.chars().count() < 8 { return Err(NodeError::other("use at least 8 characters")); }
        let st = self.inner.st().clone();
        self.inner.vault.lock().unwrap().change_passphrase(&st, old, new)?;
        self.inner.cloud_passphrase_changed(new);
        Ok(())
    }
    pub fn check_passphrase(&self, pass: &str) -> bool { self.inner.vault.lock().unwrap().check(pass) }

    pub fn contacts(&self) -> Vec<ContactView> {
        let i = &self.inner;
        let (st, pres, conns, acts) = (i.st(), i.presence.lock().unwrap(), i.conns.lock().unwrap(), i.activities.lock().unwrap());
        let t = now();
        // One pass over the history for everyone's unread counts (not one pass per friend).
        let mut unseen: HashMap<PublicId, (usize, usize)> = HashMap::new();
        // (Minigame moves aren't unread messages: the game's board shows them.)
        for m in st.messages.iter().filter(|m| !m.outgoing && !m.seen && !reaper_core::games::is_step(&m.body)) { let e = unseen.entry(m.contact).or_default(); e.0 += 1; e.1 += m.mentions_me as usize; }
        let hidden_at: HashMap<PublicId, u64> = st.ext7.get("dm_hidden").unwrap_or_default();
        let mut v: Vec<ContactView> = st.contacts.values().map(|c| {
            let online = conns.contains_key(&c.id) && c.accepted();
            let status = if online { pres.get(&c.id).map(|(s, seen)| presence::effective(*s, *seen, t)).unwrap_or(Status::Online) } else { Status::Offline };
            let (unread, mentions) = unseen.get(&c.id).copied().unwrap_or((0, 0));
            ContactView {
                // Hidden until something new happens with them (a message either way, a new request...).
                hidden: hidden_at.get(&c.id).map_or(false, |h| *h >= c.last_activity),
                id: c.id, name: c.display_name(), tag: c.tag(), bio: c.profile.bio.clone(), status, online,
                blocked: c.blocked, verified: c.verified, queued: c.queue.len(),
                backup_mine: c.backup, backup_theirs: c.their_outbox.is_some(), backup_error: c.backup_error.clone(),
                unread, mentions, request: c.request, muted: c.muted, last_activity: c.last_activity,
                activity: if online { acts.get(&c.id).cloned() } else { None },
                card: st.ext.cards.get(&c.id).cloned().unwrap_or_default(),
                avatar_key: c.profile.avatar.as_deref().map(image_key),
                banner_key: c.profile.banner.as_deref().map(image_key),
                removed_at: st.ext.removed_at.get(&c.id).copied().filter(|_| c.request == FriendState::Removed),
                retention: st.settings.auto_delete.per_conversation.get(&conv_key(&c.id)).copied(),
            }
        }).collect();
        v.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        v
    }
    pub fn messages(&self, id: PublicId) -> Vec<ChatMsg> {
        self.inner.st().messages.iter().filter(|m| m.contact == id).cloned().collect()
    }

    // ---------- friends ----------
    /// Make a friend string. Single-use unless `reusable`; expires after `ttl_secs`.
    /// Whoever uses it shows up as a friend REQUEST; nothing gets through until you accept.
    pub fn create_invite(&self, passphrase: Option<&str>, ttl_secs: u64) -> Result<String, NodeError> { self.create_invite_ext(passphrase, ttl_secs, false) }
    pub fn create_invite_ext(&self, passphrase: Option<&str>, ttl_secs: u64, reusable: bool) -> Result<String, NodeError> { self.create_invite_full(passphrase, ttl_secs, reusable, false, "") }
    /// `permanent`: never expires and can be used again and again, until revoked (`revoke_invite`).
    pub fn create_invite_full(&self, passphrase: Option<&str>, ttl_secs: u64, reusable: bool, permanent: bool, label: &str) -> Result<String, NodeError> {
        let i = &self.inner;
        let onion = i.transport.onion();
        if onion.is_empty() { return Err(NodeError::NotReady); }
        let t = now();
        let ttl = if permanent { u64::MAX } else { ttl_secs };
        let (inv, secret) = { let st = i.st(); Invite::create(&i.identity, &onion, &st.profile.username, t, ttl) };
        // With my friend inbox (Google Drive): requests can be left there while I'm offline.
        let inbox: Option<reaper_core::mailbox::Endpoint> = i.st().ext7.get::<reaper_core::mailbox::Endpoint>("inbox_ep");
        let inv = inv.with_inbox(&i.identity, inbox);
        let enc = inv.encode_signed(passphrase, Some(&i.identity));
        {
            let mut st = i.st();
            st.pending_invites.retain(|p| p.invite.expires_at.saturating_add(INVITE_GRACE_SECS) >= t);
            let key = inv.invite_x25519;
            st.pending_invites.push(PendingInvite { invite: inv, secret, reusable: reusable || permanent });
            let label: String = label.trim().chars().take(40).collect();
            st.ext.invites.push(InviteInfo { key, code: enc.clone(), label, created: t, permanent, uses: 0 });
            let keys: HashSet<[u8; 32]> = st.pending_invites.iter().map(|p| p.invite.invite_x25519).collect();
            st.ext.invites.retain(|x| keys.contains(&x.key));
        }
        i.save();
        Ok(enc)
    }
    /// Friend strings I made that can still be used (newest first).
    pub fn invites(&self) -> Vec<InviteView> {
        let t = now();
        let st = self.inner.st();
        let mut v: Vec<InviteView> = st.pending_invites.iter().filter(|p| p.invite.expires_at >= t).map(|p| {
            let info = st.ext.invites.iter().find(|x| x.key == p.invite.invite_x25519);
            InviteView { key: p.invite.invite_x25519, code: info.map(|x| x.code.clone()).unwrap_or_default(), label: info.map(|x| x.label.clone()).unwrap_or_default(),
                created: info.map_or(0, |x| x.created), expires_at: p.invite.expires_at, permanent: info.map_or(false, |x| x.permanent), reusable: p.reusable, uses: info.map_or(0, |x| x.uses) }
        }).collect();
        v.sort_by(|a, b| b.created.cmp(&a.created));
        v
    }
    /// Stop one friend string from working.
    pub fn revoke_invite(&self, key: [u8; 32]) {
        { let mut st = self.inner.st(); st.pending_invites.retain(|p| p.invite.invite_x25519 != key); st.ext.invites.retain(|x| x.key != key); }
        self.inner.save();
    }
    /// Forget every friend string I've handed out (nobody can use them any more).
    pub fn revoke_invites(&self) { { let mut st = self.inner.st(); st.pending_invites.clear(); st.ext.invites.clear(); } self.inner.save(); }

    /// Use a friend string: connect over the transport, handshake, and send a friend request.
    pub async fn add_friend(&self, friend_string: &str, passphrase: Option<&str>) -> Result<PublicId, NodeError> {
        self.inner.clone().add_friend(friend_string, passphrase).await
    }

    /// Accept an incoming friend request.
    pub fn accept_friend(&self, id: PublicId) -> Result<(), NodeError> {
        let i = &self.inner;
        {
            let mut st = i.st();
            let c = st.contacts.get_mut(&id).ok_or(NodeError::NoSuchContact)?;
            if c.request != FriendState::Incoming { return Ok(()); }
            c.request = FriendState::Accepted;
            c.last_activity = now();
            Inner::set_cloud_requester(&mut st, id, false);
        }
        i.save();
        i.send_durable(id, Payload::FriendAccept, None)?;
        let _ = i.send_profile(id); i.mark_profile_sent(id);
        i.emit(Event::ContactUpdated(id));
        i.clone().maybe_auto_backup(id);
        Ok(())
    }

    /// Unfriend, but keep the conversation: it stays readable (and can be deleted separately with
    /// `delete_conversation`). They can be added again later with `add_friend_again`.
    pub async fn remove_friend(&self, id: PublicId) {
        let i = &self.inner;
        let _ = timeout(Duration::from_secs(5), i.send_ephemeral_dial(id, Payload::FriendRemove)).await;
        let had_backup = {
            let mut st = i.st();
            let Some(c) = st.contacts.get_mut(&id) else { return };
            c.request = FriendState::Removed; c.queue.clear(); c.their_outbox = None; c.their_outer_key = None; c.their_digest = None;
            let b = c.backup; c.backup = false; c.my_backup = None; c.backup_digest = None;
            st.ext.removed_at.remove(&id); // I did it, not them
            b
        };
        i.conns.lock().unwrap().remove(&id);
        i.activities.lock().unwrap().remove(&id);
        i.save();
        if had_backup { i.backup_changed().await; }
        i.emit(Event::ContactUpdated(id));
    }

    /// Delete my copy of a conversation. A friend stays a friend; anyone else is forgotten entirely.
    pub async fn delete_conversation(&self, id: PublicId) {
        let accepted = {
            let mut st = self.inner.st();
            let t = now();
            let ids: Vec<(MsgId, u64)> = st.messages.iter().filter(|m| m.contact == id && !m.outgoing).map(|m| (m.id, t)).collect();
            st.messages.retain(|m| m.contact != id);
            st.ext.tombstones.entry(id).or_default().extend(ids);
            // Out of the DM list too, until there's something new with them.
            let mut hidden: HashMap<PublicId, u64> = st.ext7.get("dm_hidden").unwrap_or_default();
            let last = st.contacts.get(&id).map_or(t, |c| c.last_activity.max(t));
            hidden.insert(id, last);
            st.ext7.set("dm_hidden", &hidden);
            st.contacts.get(&id).map_or(false, |c| c.accepted() || c.blocked)
        };
        self.inner.save();
        if !accepted { self.remove_contact(id).await; } else { self.inner.emit(Event::ContactUpdated(id)); }
    }

    /// Ask someone who isn't my friend any more (but isn't blocked) to be friends again, over the
    /// old conversation. No friend string needed. If they still have me as a friend, it's fixed at once.
    pub fn add_friend_again(&self, id: PublicId) -> Result<(), NodeError> {
        let i = &self.inner;
        let state = { let st = i.st(); let c = st.contacts.get(&id).ok_or(NodeError::NoSuchContact)?; if c.blocked { return Err(NodeError::Blocked); } c.request };
        match state {
            FriendState::Accepted => return Err(NodeError::AlreadyFriends),
            FriendState::Outgoing => return Ok(()),
            FriendState::Incoming => return self.accept_friend(id),
            FriendState::Removed => {
                let mut st = i.st();
                if let Some(c) = st.contacts.get_mut(&id) { c.request = FriendState::Outgoing; c.last_activity = now(); }
                st.ext.removed_at.remove(&id);
            }
        }
        i.save();
        i.retry.lock().unwrap().remove(&id);
        i.send_durable(id, Payload::FriendAgain, None)?;
        let _ = i.send_profile(id);
        i.emit(Event::ContactUpdated(id));
        Ok(())
    }

    /// Forget someone completely: decline a request, cancel mine, or drop a removed friend. History is deleted locally.
    /// (To unfriend but keep the chat, use `remove_friend`.)
    pub async fn remove_contact(&self, id: PublicId) {
        let i = &self.inner;
        // Tell them if we can (best effort: the stream may be down).
        let _ = timeout(Duration::from_secs(5), i.send_ephemeral_dial(id, Payload::FriendRemove)).await;
        let had_backup = i.st().contacts.get(&id).map_or(false, |c| c.backup);
        { let mut st = i.st(); st.contacts.remove(&id); st.messages.retain(|m| m.contact != id); Inner::set_cloud_requester(&mut st, id, false); st.ext7.kv.remove(&hello_in_key(&id)); st.ext7.kv.remove(&hello_out_key(&id)); }
        i.conns.lock().unwrap().remove(&id);
        i.activities.lock().unwrap().remove(&id);
        i.save();
        if had_backup { i.backup_changed().await; }
        i.emit(Event::ContactUpdated(id));
    }
    pub fn set_blocked(&self, id: PublicId, blocked: bool) {
        let drop_backup = {
            let mut st = self.inner.st();
            let Some(c) = st.contacts.get_mut(&id) else { return };
            c.blocked = blocked;
            if blocked { c.their_outbox = None; c.their_digest = None; c.their_outer_key = None; }
            let had = blocked && c.backup;
            if had { c.backup = false; }
            had
        };
        if blocked {
            self.inner.conns.lock().unwrap().remove(&id);
            self.inner.activities.lock().unwrap().remove(&id);
            if self.inner.calls.peer() == Some(id) { let n = self.clone(); tokio::spawn(async move { n.end_call().await; }); }
        }
        self.inner.save();
        if drop_backup { let i = self.inner.clone(); tokio::spawn(async move { i.backup_changed().await; }); }
        self.inner.emit(Event::ContactUpdated(id));
    }
    /// Muted DMs don't highlight or notify, except when they ping you.
    pub fn set_muted(&self, id: PublicId, muted: bool) {
        if let Some(c) = self.inner.st().contacts.get_mut(&id) { c.muted = muted; }
        self.inner.save();
        self.inner.emit(Event::ContactUpdated(id));
    }
    pub fn set_nickname(&self, id: PublicId, nick: Option<String>) {
        if let Some(c) = self.inner.st().contacts.get_mut(&id) { c.nickname = nick; }
        self.inner.save();
        self.inner.emit(Event::ContactUpdated(id));
    }
    pub fn set_verified(&self, id: PublicId, v: bool) {
        if let Some(c) = self.inner.st().contacts.get_mut(&id) { c.verified = v; }
        self.inner.save();
        self.inner.emit(Event::ContactUpdated(id));
    }

    // ---------- messaging ----------
    /// Queue a text message and start delivering it. Returns immediately; watch `Event::MessageState`.
    pub async fn send_text(&self, to: PublicId, body: &str, reply_to: Option<MsgId>) -> Result<MsgId, NodeError> {
        let body = body.trim_end().to_string();
        if body.trim().is_empty() || body.len() > MAX_TEXT { return Err(NodeError::BadMessage); }
        let i = self.inner.clone();
        let (id, sent_at) = (rand_id(), now());
        i.check_sendable(to)?;
        i.push_msg(ChatMsg { id, contact: to, outgoing: true, sent_at, body: body.clone(), reply_to, state: MsgState::Queued, seen: true, attachments: vec![], previews: vec![], backed_up: false, mentions_me: false });
        i.emit(Event::Message(to, id));
        i.send_durable(to, Payload::Text { id, body: body.clone(), reply_to, sent_at }, Some(id))?;

        let (want, fetcher) = { let st = i.st(); (st.settings.link_previews.send, i.cfg.fetcher.clone()) };
        if let (true, Some(f)) = (want, fetcher) {
            if let Some(url) = extract_urls(&body).into_iter().next() {
                tokio::spawn(async move {
                    let Ok(preview) = fetch_preview(f.as_ref(), &url).await else { return };
                    if preview.validate().is_err() { return; }
                    if let Some(m) = i.st().messages.iter_mut().find(|m| m.id == id) { m.previews.push(preview.clone()); }
                    let _ = i.send_durable(to, Payload::LinkPreview { msg_id: id, preview }, None);
                    i.emit(Event::Message(to, id));
                });
            }
        }
        Ok(id)
    }

    /// Edit a message I sent (the friend's copy changes too).
    pub fn edit_message(&self, to: PublicId, id: MsgId, body: &str) -> Result<(), NodeError> {
        let i = &self.inner;
        let body = body.trim_end().to_string();
        if body.trim().is_empty() || body.len() > MAX_TEXT { return Err(NodeError::BadMessage); }
        let ok = { let mut st = i.st(); let ok = st.messages.iter_mut().find(|m| m.id == id && m.contact == to && m.outgoing).map(|m| m.body = body.clone()).is_some(); if ok { st.ext6.edited.insert(id); } ok };
        if !ok { return Err(NodeError::other("you can only edit your own messages")); }
        i.save();
        if i.st().contacts.get(&to).map_or(false, |c| c.accepted() && !c.blocked) { i.send_durable(to, Payload::Edit { id, body }, None)?; }
        i.emit(Event::ContactUpdated(to));
        Ok(())
    }
    pub fn is_edited(&self, id: &MsgId) -> bool { self.inner.st().ext6.edited.contains(id) }

    pub async fn delete_message(&self, to: PublicId, id: MsgId) -> Result<(), NodeError> {
        let i = &self.inner;
        {
            let mut st = i.st();
            st.messages.retain(|m| !(m.id == id && m.contact == to));
            // Tombstone BOTH directions: it stops the peer re-sending (incoming) and, just as
            // important, stops a stale sibling device re-adding the message to me and re-sending it
            // back out when it reconnects (my siblings learn the delete via the sibling diff).
            Inner::tombstone(&mut st, to, id);
        }
        i.save();
        if i.st().contacts.get(&to).map_or(false, |c| c.accepted() && !c.blocked) { i.send_durable(to, Payload::Delete { msg_id: id }, None)?; }
        i.emit(Event::MessageDeleted(to, id));
        Ok(())
    }

    /// The user is looking at this conversation: mark incoming as seen and (if enabled) send read receipts.
    pub async fn mark_read(&self, from: PublicId) {
        let i = self.inner.clone();
        let (ids, send): (Vec<MsgId>, bool) = {
            let mut st = i.st();
            let send = st.settings.send_read_receipts && st.contacts.get(&from).map_or(false, |c| c.accepted() && !c.blocked);
            let ids = st.messages.iter_mut().filter(|m| m.contact == from && !m.outgoing && !m.seen).map(|m| { m.seen = true; m.id }).collect();
            (ids, send)
        };
        if ids.is_empty() { return; }
        i.save();
        i.emit(Event::ContactUpdated(from));
        if send { for id in ids.into_iter().rev().take(50) { let _ = i.send_durable(from, Payload::Receipt { msg_id: id, read: true }, None); } }
    }

    pub async fn send_typing(&self, to: PublicId) {
        let i = &self.inner;
        let (t, enabled) = (now(), i.st().settings.send_typing);
        if !enabled || i.check_sendable(to).is_err() { return; }
        { let mut m = i.typing_sent.lock().unwrap(); if m.get(&to).map_or(false, |p| t.saturating_sub(*p) < 3) { return; } m.insert(to, t); }
        i.send_ephemeral(to, Payload::Typing).await;
    }

    pub fn set_status(&self, s: Status) {
        self.inner.st().settings.status = s;
        self.inner.save();
        let i = self.inner.clone();
        tokio::spawn(async move { i.heartbeat().await });
    }

    /// Phones: call with `false` when the app goes to the background and `true` when it returns to the
    /// foreground. While in the background my presence broadcasts as Offline (see `my_status`). Desktop
    /// never calls this, so it always stays in the foreground. A change re-broadcasts presence at once.
    pub fn set_foreground(&self, on: bool) {
        if FOREGROUND.swap(on, Ordering::Relaxed) != on {
            // Spawn on the stored handle: this can be called from the Android pause thread, which has
            // no ambient tokio runtime.
            let i = self.inner.clone();
            i.rt.clone().spawn(async move { i.heartbeat().await });
        }
    }

    /// What I'm playing. Ignored (sent as nothing) unless activity sharing is on in Settings.
    pub fn set_activity(&self, game: Option<String>) {
        let i = &self.inner;
        let sharing = i.st().settings.activity_sharing;
        let new = if sharing { game.map(|g| g.chars().take(64).collect::<String>()).filter(|g| !g.trim().is_empty()) } else { None };
        let changed = {
            let mut cur = i.my_activity.lock().unwrap();
            if cur.as_ref().map(|a| &a.name) == new.as_ref() { false } else {
                *cur = new.map(|name| Activity { name, since: now() });
                true
            }
        };
        if changed { let i = i.clone(); tokio::spawn(async move { i.broadcast_activity().await }); }
    }
    pub fn my_activity(&self) -> Option<Activity> { self.inner.my_activity.lock().unwrap().clone() }

    /// My status text and name style.
    pub fn my_card(&self) -> CardInfo { self.inner.st().ext.my_card.clone() }
    /// Change my status text / name style and tell my friends.
    pub fn set_card(&self, info: CardInfo) {
        let i = &self.inner;
        let ids = { let mut st = i.st(); st.ext.my_card = CardInfo { updated: now(), ..info.clean() }; let t = now().max(st.ext7.get::<u64>("card_at").unwrap_or(0) + 1); st.ext7.set("card_at", &t); i.profile_targets(&st) };
        i.save();
        for id in ids { let _ = i.send_parts(id, true, false, false); }
        // Server members who aren't friends get it with server data.
        i.clone().pic_changed();
        { let i = i.clone(); tokio::spawn(async move { i.advertise_profile_cloud().await; }); }
    }
    /// Set (or remove) my profile picture (`banner = false`) or banner. PNG/JPEG/GIF/WebP, at most `MAX_CARD_IMAGE`.
    /// Friends get it over Tor, or from my cloud outbox if they're one of my backup friends.
    pub fn set_picture(&self, banner: bool, img: Option<Vec<u8>>) -> Result<(), NodeError> {
        if let Some(b) = &img {
            if b.len() > MAX_CARD_IMAGE { return Err(NodeError::other(format!("that image is too big (max {} KB)", MAX_CARD_IMAGE / 1024))); }
            let p = Profile { username: "x".into(), avatar: Some(b.clone()), ..Default::default() };
            p.validate()?;
        }
        let i = &self.inner;
        let ids = { let mut st = i.st(); if banner { st.profile.banner = img; let t = now().max(st.ext7.get::<u64>("card_at").unwrap_or(0) + 1); st.ext7.set("card_at", &t); } else { st.profile.avatar = img; st.ext6.my_pic_at = now(); } i.profile_targets(&st) };
        i.save();
        // Server members who aren't friends get it with server data.
        i.clone().pic_changed();
        for id in ids { let _ = i.send_parts(id, false, !banner, banner); }
        { let i = i.clone(); tokio::spawn(async move { i.advertise_profile_cloud().await; }); }
        Ok(())
    }
    /// Picture bytes: `id` = a friend or me; `banner` picks the banner instead of the avatar.
    pub fn picture(&self, id: PublicId, banner: bool) -> Option<Vec<u8>> {
        if let Some(b) = self.history_pic(&id).filter(|_| !banner) { return Some(b); }
        let st = self.inner.st();
        let p = if id == self.inner.identity.public() { &st.profile } else {
            match st.contacts.get(&id) {
                Some(c) => &c.profile,
                // Not a friend: a server member's picture (if one reached me).
                None => { drop(st); return if banner { self.inner.member_banner(&id) } else { self.inner.member_pic(&id, None) }; }
            }
        };
        if banner { p.banner.clone() } else { p.avatar.clone() }
    }
    /// "Back up for new friends automatically" (on by default; only does something once a cloud account is linked).
    pub fn auto_backup_new(&self) -> bool { self.inner.st().ext.auto_backup() }
    pub fn set_auto_backup_new(&self, on: bool) {
        self.inner.st().ext.auto_backup_new = Some(on);
        self.inner.save();
        if on { let i = self.inner.clone(); tokio::spawn(async move { i.backup_everyone().await; }); }
    }
    /// The user switched one friend on/off by hand. Off is remembered, so "back up automatically"
    /// never switches that friend back on; on clears it.
    pub async fn set_backup_choice(&self, id: PublicId, on: bool) -> Result<(), NodeError> {
        { let mut st = self.inner.st(); if on { st.ext4.backup_opt_out.remove(&id); } else { st.ext4.backup_opt_out.insert(id); } }
        self.inner.save();
        self.set_backup(id, on).await
    }
    /// Auto-delete for one conversation: None = use the default, Some(None) = keep forever, Some(Some(days)).
    pub fn set_retention(&self, id: PublicId, r: Option<Option<u32>>) {
        {
            let mut st = self.inner.st();
            let k = conv_key(&id);
            match r { None => { st.settings.auto_delete.per_conversation.remove(&k); } Some(v) => { st.settings.auto_delete.per_conversation.insert(k, v); } }
        }
        self.inner.save();
        self.inner.sweep_messages();
        self.inner.emit(Event::ContactUpdated(id));
    }
    /// Drop (and don't keep) messages in this DM sent before `before` (unix seconds). LOCAL to this
    /// device only — never synced to other devices; a storage saver for a long history. Clears
    /// matching messages now (burned ones included). None removes the cutoff.
    pub fn set_history_cutoff(&self, id: PublicId, before: Option<u64>) {
        { let mut st = self.inner.st(); let k = format!("dmhist:{}", conv_key(&id)); match before { Some(t) => st.ext7.set(&k, &t), None => { st.ext7.kv.remove(&k); } } }
        self.inner.save();
        self.inner.sweep_messages();
        self.inner.emit(Event::ContactUpdated(id));
    }
    /// This DM's local "hide history before" cutoff (unix seconds), if set.
    pub fn history_cutoff(&self, id: PublicId) -> Option<u64> { self.inner.st().ext7.get::<u64>(&format!("dmhist:{}", conv_key(&id))) }

    // ---------- storage ----------
    pub(crate) fn free_disk(dir: &Path) -> Option<u64> { fs4::available_space(dir).ok() }
    /// Free space (bytes) on the drive my data/downloads live on, or None if it can't be read.
    pub fn free_space(&self) -> Option<u64> { Self::free_disk(&self.inner.dir) }
    /// Total size (bytes) of that drive, or None if it can't be read.
    pub fn total_space(&self) -> Option<u64> { fs4::total_space(&self.inner.dir).ok() }
    /// A "small storage" device (under 15 GB free): stricter download/retention defaults, and the
    /// homepage + set-picture prompts nudge the user to save space.
    pub fn is_small_device(&self) -> bool { self.free_space().map_or(false, |f| f < 15 * 1024 * 1024 * 1024) }
    /// Bytes my downloaded files take on disk — the main thing the user can clear.
    pub fn downloads_size(&self) -> u64 { dir_size(&self.inner.st().settings.attachments_dir) }
    /// Delete every downloaded file (server attachments and chat files). Returns bytes freed.
    pub fn clear_downloads(&self) -> u64 {
        let dir = self.inner.st().settings.attachments_dir.clone();
        let freed = dir_size(&dir);
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        }
        { let mut st = self.inner.st(); st.ext6.got_atts.clear(); }
        self.inner.save();
        self.inner.emit(Event::Transfer);
        freed
    }

    /// Change my name/bio and tell every friend (and my servers).
    pub fn update_profile(&self, username: &str, bio: &str) -> Result<(), NodeError> {
        let i = &self.inner;
        let ids: Vec<PublicId> = {
            let mut st = i.st();
            if username.trim().chars().count() > reaper_core::identity::MAX_NAME { return Err(NodeError::other(format!("names can be at most {} characters", reaper_core::identity::MAX_NAME))); }
            let p = Profile { username: username.trim().into(), bio: bio.into(), ..st.profile.clone() };
            p.validate()?;
            st.profile = p;
            i.profile_targets(&st)
        };
        // About Me travels in my server card too: a new version for server members.
        { let mut st = i.st(); let t = now().max(st.ext7.get::<u64>("card_at").unwrap_or(0) + 1); st.ext7.set("card_at", &t); }
        i.save();
        for id in ids { let _ = i.send_parts(id, true, false, false); }
        i.clone().update_my_server_entries();
        i.clone().pic_changed();
        { let i = i.clone(); tokio::spawn(async move { i.advertise_profile_cloud().await; }); }
        Ok(())
    }

    // ---------- cloud backup ----------
    /// Plug in (or remove) my cloud storage. The app builds it from `cloud_link()` after sign-in.
    /// Plug in my cloud storage (after linking, and at every start). With "back up automatically"
    /// on, every friend not switched off by hand is added to my outbox file right away.
    pub fn set_backup_store(&self, s: Option<Arc<dyn BackupStore>>) {
        let linked = s.is_some();
        *self.inner.raw_store.write().unwrap() = s.clone();
        let s = s.map(|s| self.inner.cloud_for_this_device(s));
        *self.inner.store.write().unwrap() = s;
        self.inner.gifs_pulled.store(false, std::sync::atomic::Ordering::SeqCst); // a (new) cloud: see what GIFs it has
        if linked { let i = self.inner.clone(); tokio::spawn(async move { i.backup_everyone().await; i.advertise_profile_cloud().await; i.pull_profile_cloud().await; i.fetch_friend_profiles(None).await; i.fetch_member_profiles(None).await; }); }
    }
    pub fn has_backup_store(&self) -> bool { self.inner.store.read().unwrap().is_some() }
    pub fn cloud_link(&self) -> Option<CloudLink> { self.inner.st().cloud.clone() }
    /// Save (or forget) the cloud account. Providers call this when they refresh tokens.
    pub fn set_cloud_link(&self, l: Option<CloudLink>) {
        { let mut st = self.inner.st(); if l.is_none() { st.outbox_ep = None; } st.cloud = l; }
        self.inner.save();
    }

    /// Include (or stop including) undelivered text for one friend in my shared outbox file.
    /// Their setting is separate and unaffected. On: make sure the file exists and is shared, then send
    /// them the link + outer key over E2E. Off: drop their entry and tell them; delete the file when
    /// nobody is left in it.
    pub async fn set_backup(&self, id: PublicId, on: bool) -> Result<(), NodeError> {
        let i = &self.inner;
        {
            let st = i.st();
            let c = st.contacts.get(&id).ok_or(NodeError::NoSuchContact)?;
            if on && c.blocked { return Err(NodeError::Blocked); }
            if on && !c.accepted() { return Err(NodeError::NotAccepted); }
            if on && !st.settings.mailbox_enabled { return Err(NodeError::BackupsDisabled); }
        }
        if on {
            let ep = i.ensure_outbox().await?;
            let key = {
                let mut st = i.st();
                let key = st.outbox_key;
                let c = st.contacts.get_mut(&id).ok_or(NodeError::NoSuchContact)?;
                c.backup = true; c.my_backup = Some(ep.clone()); c.backup_digest = None; c.backup_error = None;
                key
            };
            i.save();
            i.send_durable(id, Payload::SharedOutbox { ep, key }, None)?;
            i.st().outbox_digest_reset();
            i.backup_pass().await;
        } else {
            let had = {
                let mut st = i.st();
                let c = st.contacts.get_mut(&id).ok_or(NodeError::NoSuchContact)?;
                c.backup = false; c.backup_digest = None; c.backup_error = None;
                let had = c.my_backup.take().is_some();
                for m in st.messages.iter_mut().filter(|m| m.contact == id) { m.backed_up = false; }
                had
            };
            i.save();
            if had { let _ = i.send_durable(id, Payload::Outbox(backup::revoked()), None); }
            i.backup_changed().await;
        }
        i.emit(Event::ContactUpdated(id));
        Ok(())
    }

    /// Run one backup upload + fetch round now (normally done by the background loop).
    pub async fn sync_backups_now(&self) {
        self.inner.last_poll.lock().unwrap().clear();
        self.inner.backup_pass().await;
        self.inner.poll_pass(None).await;
    }

    /// Forget reconnect backoff and try everyone now. Call when the transport becomes ready.
    pub fn transport_ready(&self) {
        self.inner.retry.lock().unwrap().clear();
        self.inner.clone().check_address();
        let ids: Vec<PublicId> = self.inner.st().contacts.values().filter(|c| !c.blocked && (c.request != FriendState::Removed || !c.queue.is_empty())).map(|c| c.id).collect();
        for id in ids { let i = self.inner.clone(); tokio::spawn(async move { i.flush(id).await; }); }
        let i = self.inner.clone();
        tokio::spawn(async move { i.sync_all_servers(true).await; });
    }

    /// Try to reach everyone with pending messages right now.
    pub fn nudge(&self) {
        let ids: Vec<PublicId> = self.inner.st().contacts.values().filter(|c| !c.queue.is_empty()).map(|c| c.id).collect();
        for id in ids {
            self.inner.retry.lock().unwrap().remove(&id);
            let i = self.inner.clone();
            tokio::spawn(async move { i.flush(id).await; });
        }
    }
}

impl State {
    fn outbox_digest_reset(&mut self) { for c in self.contacts.values_mut() { c.backup_digest = None; } }
}

impl Inner {
    pub(crate) fn st(&self) -> std::sync::MutexGuard<'_, State> { self.state.lock().unwrap() }
    /// Persist the state. Only the (fast) snapshot happens here, under the state lock; compressing,
    /// encrypting and writing happen on the writer thread, so a burst of messages never stalls the UI.
    pub(crate) fn save(&self) {
        if self.stopping() { return; } // (the last save is `shutdown`'s; a late one could hit a newer run's file)
        let snap = { let st = self.st(); Vault::encode(&st) };
        match snap {
            Ok(pt) => { let seq = self.save_seq.fetch_add(1, Ordering::SeqCst) + 1; let _ = self.save_tx.lock().unwrap().send((seq, pt)); }
            Err(e) => tracing::error!("saving state failed: {e}"),
        }
    }
    /// Write the current state now and wait (shutdown, before handing the account over).
    pub(crate) fn save_now(&self) {
        let pt = { let st = self.st(); Vault::encode(&st) };
        let Ok(pt) = pt else { return };
        let seq = self.save_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let g = self.vault.lock().unwrap();
        if let Err(e) = g.write_plain(&pt) { tracing::error!("saving state failed: {e}"); }
        self.written_seq.fetch_max(seq, Ordering::SeqCst);
    }
    pub(crate) fn emit(&self, e: Event) {
        if let (Event::Notify { title, body, ping, .. }, Some(f)) = (&e, &self.cfg.on_notify) { f(title, body, *ping); }
        let _ = self.events.send(e); if let Some(f) = &self.cfg.on_event { f(); } }
    fn push_msg(&self, m: ChatMsg) {
        { let mut st = self.st(); if let Some(c) = st.contacts.get_mut(&m.contact) { c.last_activity = c.last_activity.max(m.sent_at); } st.messages.push(m); }
        self.save();
    }
    pub(crate) fn conn_for(&self, id: PublicId) -> Option<Arc<Conn>> { self.conns.lock().unwrap().get(&id).cloned() }
    fn lock_for(&self, id: PublicId) -> Arc<AsyncMutex<()>> { self.locks.lock().unwrap().entry(id).or_default().clone() }
    pub(crate) fn stopping(&self) -> bool { *self.shutdown.borrow() }
    // During the first few seconds after launch the engine replays catch-up (messages that arrived
    // while we were closed). Those are not "new" — suppress their notifications so reopening the app
    // doesn't re-pop old pings as if they just came in.
    /// A message replayed as catch-up right after launch: sent before this run started, arriving in its
    /// first seconds. (Only those: something actually sent after launch still notifies - the old
    /// "no notifications at all for 8 s" also swallowed real new messages and pings.)
    pub(crate) fn startup_catchup(&self, sent_at: u64) -> bool { now().saturating_sub(self.started_at) < 8 && sent_at < self.started_at }
    /// Tests run the background loop fast; slow timers follow.
    pub(crate) fn fast(&self) -> bool { self.cfg.tick.map_or(false, |t| t < Duration::from_secs(1)) }
    pub(crate) fn my_name(&self) -> String { self.st().profile.username.clone() }

    pub(crate) fn check_sendable(&self, id: PublicId) -> Result<(), NodeError> {
        match self.st().contacts.get(&id) {
            None => Err(NodeError::NoSuchContact),
            Some(c) if c.blocked => Err(NodeError::Blocked),
            Some(c) if !c.accepted() => Err(NodeError::NotAccepted),
            _ => Ok(()),
        }
    }
    /// A friend (accepted, not blocked) whose stream sends `tag` (the `Hi`/`Fetch`/`MediaHi` routing tag).
    pub(crate) fn friend_by_tag(&self, tag: &[u8; 16]) -> Option<PublicId> {
        self.st().contacts.values().find(|c| !c.blocked && c.accepted() && &c.session.route_tag(!c.session.is_initiator()) == tag).map(|c| c.id)
    }
    /// (onion, my routing tag) to open a stream to a friend.
    pub(crate) fn dial_info(&self, id: PublicId) -> Option<(String, [u8; 16])> {
        let st = self.st();
        let c = st.contacts.get(&id)?;
        Some((c.onion.clone(), c.session.route_tag(c.session.is_initiator())))
    }

    /// Remember that a DM with `contact` was deleted, so it's never re-added (by a resending peer or
    /// a stale sibling) and the delete reaches my other devices through the sibling diff. De-duped.
    pub(crate) fn tombstone(st: &mut State, contact: PublicId, id: MsgId) {
        let v = st.ext.tombstones.entry(contact).or_default();
        if !v.iter().any(|(mid, _)| *mid == id) { v.push((id, now())); }
    }
    pub(crate) fn is_tombstoned(st: &State, contact: &PublicId, id: &MsgId) -> bool {
        st.ext.tombstones.get(contact).map_or(false, |v| v.iter().any(|(mid, _)| mid == id))
    }
    fn profile_version(st: &State) -> (u64, u64) { (st.ext7.get::<u64>("card_at").unwrap_or(0), st.ext6.my_pic_at) }
    fn profile_key(id: PublicId) -> String { format!("profsent:{}", id.0.iter().map(|b| format!("{b:02x}")).collect::<String>()) }
    pub(crate) fn profile_sent(&self, id: PublicId) -> bool { let st = self.st(); st.ext7.get::<(u64, u64)>(&Self::profile_key(id)) == Some(Self::profile_version(&st)) }
    pub(crate) fn mark_profile_sent(&self, id: PublicId) { { let mut st = self.st(); let v = Self::profile_version(&st); st.ext7.set(&Self::profile_key(id), &v); } self.save(); }
    /// Everything about my profile, for a friend who doesn't have it yet.
    pub(crate) fn send_profile(self: &Arc<Self>, to: PublicId) -> Result<(), NodeError> {
        let (a, b) = { let st = self.st(); (st.profile.avatar.is_some(), st.profile.banner.is_some()) };
        self.send_parts(to, true, a, b)
    }
    /// Who hears about profile changes.
    fn profile_targets(&self, st: &State) -> Vec<PublicId> {
        st.contacts.values().filter(|c| !c.blocked && c.request != FriendState::Removed).map(|c| c.id).collect()
    }
    /// Send parts of my profile. Each kind replaces an older copy still waiting in the queue.
    pub(crate) fn send_parts(self: &Arc<Self>, to: PublicId, card: bool, avatar: bool, banner: bool) -> Result<(), NodeError> {
        let (pu, info, av, bn) = { let st = self.st(); (self.profile_update_of(&st), st.ext.my_card.clone(), st.profile.avatar.clone(), st.profile.banner.clone()) };
        if card {
            self.send_replacing(to, Payload::Card { username: pu.username.clone(), bio: pu.bio.clone(), info }, Q_CARD)?;
            self.send_replacing(to, Payload::Profile(pu), Q_PROFILE)?; // for older versions
        }
        if card { let _ = self.send_pronouns(to); let _ = self.send_profile_cloud_locator(to); }
        if avatar { self.send_replacing(to, Payload::Avatar(av), Q_AVATAR)?; }
        if banner { self.send_replacing(to, Payload::Banner(bn), Q_BANNER)?; }
        Ok(())
    }
    pub(crate) fn send_pronouns(self: &Arc<Self>, to: PublicId) -> Result<(), NodeError> {
        let p: String = self.st().ext7.get("pronouns").unwrap_or_default();
        self.send_replacing(to, Payload::Pronouns(p), Q_PRONOUNS)
    }
    /// Tell one friend where to read my profile from my cloud, if I've published it. Sent alongside my
    /// card so a new or reconnecting friend learns the locator; the content itself lives in my cloud.
    pub(crate) fn send_profile_cloud_locator(self: &Arc<Self>, to: PublicId) -> Result<(), NodeError> {
        let Some(ep) = self.st().ext7.get::<reaper_core::mailbox::Endpoint>("my_profile_ep") else { return Ok(()) };
        self.send_replacing(to, Payload::ProfileCloud { ep, key: self.pub_profile_key() }, Q_PROFILE_CLOUD)
    }
    pub(crate) fn profile_targets_pub(&self, st: &State) -> Vec<PublicId> { self.profile_targets(st) }
    pub(crate) fn send_replacing_pub(self: &Arc<Self>, to: PublicId, p: Payload, mark: MsgId) -> Result<(), NodeError> { self.send_replacing(to, p, mark) }
    fn send_replacing(self: &Arc<Self>, to: PublicId, p: Payload, mark: MsgId) -> Result<(), NodeError> {
        if let Some(c) = self.st().contacts.get_mut(&to) { c.queue.retain(|q| q.msg_id != Some(mark)); }
        self.send_durable(to, p, Some(mark))
    }
    fn profile_update_of(&self, st: &State) -> ProfileUpdate {
        ProfileUpdate { username: st.profile.username.clone(), bio: st.profile.bio.clone(), avatar: None, banner: None }
    }

    /// "Back up automatically": add every accepted friend I haven't switched off by hand to my one
    /// outbox file. Runs when the account is linked, when the setting is turned on, and every few
    /// minutes (so friends who couldn't be added while Tor was starting get added later).
    pub(crate) async fn backup_everyone(self: &Arc<Self>) {
        if self.transport.onion().is_empty() || self.store.read().unwrap().is_none() { return; }
        let todo: Vec<PublicId> = {
            let st = self.st();
            if !st.ext.auto_backup() || !st.settings.mailbox_enabled || st.cloud.is_none() { return; }
            st.contacts.values().filter(|c| c.accepted() && !c.blocked && !c.backup && !st.ext4.backup_opt_out.contains(&c.id)).map(|c| c.id).collect()
        };
        let node = Node { inner: self.clone() };
        for id in todo {
            if let Err(e) = node.set_backup(id, true).await { tracing::warn!("couldn't turn on cloud backup for a friend: {e}"); break; }
        }
    }

    /// A friend was just accepted (either side): start backing up for them if that's switched on.
    fn maybe_auto_backup(self: Arc<Self>, id: PublicId) {
        let want = { let st = self.st(); st.ext.auto_backup() && st.settings.mailbox_enabled && st.cloud.is_some() && !st.ext4.backup_opt_out.contains(&id) && st.contacts.get(&id).map_or(false, |c| c.accepted() && !c.backup && !c.blocked) };
        if !want || self.store.read().unwrap().is_none() { return; }
        tokio::spawn(async move { let _ = (Node { inner: self }).set_backup(id, true).await; });
    }

    // ---------- catch-up sync ----------
    /// Tell a friend which of their recent messages I have, so they can resend anything missing.
    async fn send_have(self: &Arc<Self>, id: PublicId) {
        let t = now();
        {
            let mut m = self.catchup.lock().unwrap();
            if m.get(&id).map_or(false, |x| t.saturating_sub(*x) < 600) { return; }
            m.insert(id, t);
        }
        let since = t.saturating_sub(CATCHUP_DAYS * 86_400);
        let ids: Vec<MsgId> = {
            let st = self.st();
            let mut v: Vec<MsgId> = st.messages.iter().filter(|m| m.contact == id && !m.outgoing && m.sent_at >= since).map(|m| m.id).collect();
            if let Some(ts) = st.ext.tombstones.get(&id) { v.extend(ts.iter().map(|x| x.0)); }
            v.truncate(4000);
            v
        };
        let _ = self.send_durable(id, Payload::Have { since, ids }, None);
    }
    /// They told me what they have: resend my messages they're missing.
    fn on_have(self: &Arc<Self>, id: PublicId, since: u64, have: Vec<MsgId>) {
        let have: HashSet<MsgId> = have.into_iter().collect();
        let missing: Vec<ChatMsg> = {
            let st = self.st();
            let Some(c) = st.contacts.get(&id) else { return };
            let queued: HashSet<MsgId> = c.queue.iter().filter_map(|q| q.msg_id).collect();
            st.messages.iter().filter(|m| m.contact == id && m.outgoing && m.sent_at >= since && !have.contains(&m.id) && !queued.contains(&m.id)).take(500).cloned().collect()
        };
        if missing.is_empty() { return; }
        tracing::warn!("catch-up: resending {} message(s) a friend didn't have", missing.len());
        for m in missing {
            if !m.body.is_empty() || m.attachments.is_empty() {
                let _ = self.send_durable(id, Payload::Text { id: m.id, body: m.body.clone(), reply_to: m.reply_to, sent_at: m.sent_at }, Some(m.id));
            }
            for a in &m.attachments {
                let _ = self.send_durable(id, Payload::Attachment { msg_id: m.id, offer: a.offer.clone(), sent_at: m.sent_at }, None);
            }
            for p in &m.previews { let _ = self.send_durable(id, Payload::LinkPreview { msg_id: m.id, preview: p.clone() }, None); }
        }
    }

    // ---------- auto-delete ----------
    /// Delete messages older than each conversation's auto-delete setting (my copy only).
    pub(crate) fn sweep_messages(&self) {
        let t = now();
        let removed = {
            let mut st = self.st();
            let ad = st.settings.auto_delete.clone();
            let ids: Vec<PublicId> = st.contacts.keys().copied().collect();
            // Each DM's cutoff = the later of its rolling auto-delete and its local "hide before" date.
            let cut: HashMap<PublicId, u64> = ids.into_iter().filter_map(|id| {
                let k = conv_key(&id);
                let roll = ad.message_cutoff(&k, t);
                let abs = st.ext7.get::<u64>(&format!("dmhist:{k}"));
                roll.into_iter().chain(abs).max().map(|c| (id, c))
            }).collect();
            let mut gone: Vec<(PublicId, MsgId, bool)> = vec![];
            if !cut.is_empty() {
                st.messages.retain(|m| match cut.get(&m.contact) { Some(c) if m.sent_at < *c && !(m.outgoing && m.state == MsgState::Queued) => { gone.push((m.contact, m.id, m.outgoing)); false } _ => true });
            }
            for (c, id, out) in &gone { if !out { st.ext.tombstones.entry(*c).or_default().push((*id, t)); } }
            // Tombstones only matter inside the catch-up window.
            let old = t.saturating_sub((CATCHUP_DAYS + 2) * 86_400);
            for v in st.ext.tombstones.values_mut() { v.retain(|x| x.1 >= old); if v.len() > 4000 { let n = v.len() - 4000; v.drain(..n); } }
            st.ext.tombstones.retain(|_, v| !v.is_empty());
            gone
        };
        if removed.is_empty() { return; }
        self.save();
        for (c, id, _) in removed { self.emit(Event::MessageDeleted(c, id)); }
    }

    /// Seal, persist in the retry queue, and kick off delivery in the background.
    pub(crate) fn send_durable(self: &Arc<Self>, to: PublicId, p: Payload, msg_id: Option<MsgId>) -> Result<(), NodeError> {
        self.friend_active.lock().unwrap().insert(to, now());
        {
            let mut st = self.st();
            let c = st.contacts.get_mut(&to).ok_or(NodeError::NoSuchContact)?;
            if c.blocked { return Err(NodeError::Blocked); }
            // Text, deletes and my profile (so friends get it while I'm offline). Never attachments.
            let backup = matches!(p, Payload::Text { .. } | Payload::Delete { .. } | Payload::Card { .. } | Payload::Avatar(_) | Payload::Banner(_) | Payload::Profile(_) | Payload::Pronouns(_) | Payload::Edit { .. } | Payload::Servers(_));
            let _ = c;
            // Too big for one frame: refused here. Queued, it failed every time and held up
            // everything sent to this friend after it.
            if postcard::to_allocvec(&p).map_or(true, |b| b.len() > reaper_core::protocol::MAX_FRAME - 8 * 1024) { return Err(NodeError::other("that is too big to send in one message")); }
            let frame = crate::devices::seal_to(&mut st, to, &p)?;
            let counter = frame_counter(&frame).ok_or(reaper_core::Error::Crypto)?;
            let Some(c) = st.contacts.get_mut(&to) else { return Err(NodeError::NoSuchContact) };
            c.queue.push(Queued { counter, frame, msg_id, queued_at: now(), backup });
        }
        self.save();
        let me = self.clone();
        tokio::spawn(async move { me.flush(to).await; });
        Ok(())
    }

    /// Only if a stream is already up. Used for typing, heartbeats, activity and call signals.
    pub(crate) async fn send_ephemeral(self: &Arc<Self>, to: PublicId, p: Payload) -> bool {
        let Some(conn) = self.conn_for(to) else { return false };
        let frame = {
            let mut st = self.st();
            if st.contacts.get(&to).map_or(true, |c| c.blocked) { return false; }
            match crate::devices::seal_to(&mut st, to, &p) { Ok(f) => f, _ => return false }
        };
        let ok = self.send_wire(&conn, &Wire::Sealed(frame)).await;
        if !ok { self.drop_conn(to, conn.id); }
        self.save(); // ratchet advanced
        ok
    }
    /// Like `send_ephemeral`, but opens a stream first if there isn't one.
    pub(crate) async fn send_ephemeral_dial(self: &Arc<Self>, to: PublicId, p: Payload) -> bool {
        if self.conn_for(to).is_none() && self.dial(to).await.is_none() { return false; }
        self.send_ephemeral(to, p).await
    }

    pub(crate) async fn send_wire(&self, conn: &Conn, w: &Wire) -> bool {
        if self.stopping() { return false; } // (see `shutdown`: no confirmations after the last save)
        let mut g = conn.w.lock().await;
        matches!(timeout(IO_TIMEOUT, write_wire(&mut *g, w)).await, Ok(Ok(())))
    }
    /// First frame on a server stream to member `to`: the server-key proof, plus my signature that
    /// it really is me (older versions ignore the signature; see `protocol::server_hi_trailer`).
    pub(crate) async fn send_server_hi(&self, conn: &Conn, server: [u8; 16], proof: [u8; 32], to: PublicId) -> bool {
        let me = self.identity.public();
        let Ok(frame) = reaper_core::protocol::encode_frame_trailer(&Wire::ServerHi { server, from: me, proof }, &reaper_core::protocol::server_hi_trailer(&self.identity, &server, &to)) else { return false };
        let mut g = conn.w.lock().await;
        let w = async { use tokio::io::AsyncWriteExt; g.write_all(&frame).await?; g.flush().await };
        matches!(timeout(IO_TIMEOUT, w).await, Ok(Ok(())))
    }

    // ---------- connections ----------
    fn register_conn(&self, id: PublicId, conn: Arc<Conn>) {
        let prev = self.conns.lock().unwrap().insert(id, conn);
        if prev.is_none() { self.emit(Event::Connected(id)); }
        self.presence.lock().unwrap().insert(id, (Status::Online, now()));
    }
    fn drop_conn(&self, id: PublicId, conn_id: u64) {
        let gone = {
            let mut c = self.conns.lock().unwrap();
            if c.get(&id).map_or(false, |x| x.id == conn_id) { c.remove(&id); true } else { false }
        };
        if gone { self.activities.lock().unwrap().remove(&id); self.emit(Event::Disconnected(id)); }
    }
    pub(crate) fn new_conn(&self, io: BoxIo) -> (Arc<Conn>, ReadHalf<BoxIo>) {
        let (rd, wr) = tokio::io::split(io);
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        (Arc::new(Conn { id, w: AsyncMutex::new(wr), sent: Mutex::new(HashSet::new()) }), rd)
    }
    /// What I broadcast to friends. While the app is in the background on a phone, this is forced to
    /// Offline (see `FOREGROUND` / `Node::set_foreground`) so I don't look online when I'm not really
    /// here; another device that's still in the foreground keeps broadcasting the real status, and its
    /// fresher heartbeats win. Back in the foreground, my chosen status returns.
    fn my_status(&self) -> Status {
        if !FOREGROUND.load(Ordering::Relaxed) { return Status::Offline; }
        self.st().settings.status.broadcast()
    }

    /// Open a stream to a known friend and announce who we are.
    /// (Boxed because dial -> run_reader -> flush -> dial is a recursive async cycle.)
    pub(crate) fn dial(self: &Arc<Self>, id: PublicId) -> BoxFut<'static, Option<Arc<Conn>>> {
        let this = self.clone();
        Box::pin(async move {
            let (_, tag) = this.dial_info(id)?;
            let io = this.connect_any(this.dial_targets(id)).await?;
            let (conn, rd) = this.new_conn(io);
            if !this.send_wire(&conn, &Wire::Hi { tag }).await { return None; }
            this.register_conn(id, conn.clone());
            tokio::spawn(this.clone().run_reader(rd, conn.clone(), Kind::Friend(id), None));
            let me = this.clone();
            tokio::spawn(async move { me.greet(id).await });
            Some(conn)
        })
    }
    /// Connect to the first of `onions` that answers (a friend's devices, tried at once).
    pub(crate) async fn connect_any(&self, onions: Vec<String>) -> Option<BoxIo> {
        if onions.len() <= 1 {
            let o = onions.into_iter().next()?;
            return match timeout(DIAL_TIMEOUT, self.transport.connect(&o)).await { Ok(Ok(io)) => Some(io), _ => None };
        }
        let mut set = tokio::task::JoinSet::new();
        for o in onions {
            let t = self.transport.clone();
            set.spawn(async move { timeout(DIAL_TIMEOUT, t.connect(&o)).await.ok().and_then(|r| r.ok()) });
        }
        while let Some(r) = set.join_next().await {
            if let Ok(Some(io)) = r { set.abort_all(); return Some(io); }
        }
        None
    }
    /// A server member: their entry lists every device's address (space-separated).
    pub(crate) async fn connect_member(&self, onions: &str) -> Option<BoxIo> { self.connect_any(onions.split_whitespace().map(String::from).collect()).await }
    /// First ephemeral frames on a new stream: presence + activity.
    async fn greet(self: &Arc<Self>, id: PublicId) {
        if !self.st().contacts.get(&id).map_or(false, |c| c.accepted()) { return; }
        // A friend who never got my current profile (e.g. it was dropped before they accepted):
        // send it once per profile version.
        if !self.profile_sent(id) { let _ = self.send_profile(id); self.mark_profile_sent(id); }
        self.send_ephemeral(id, Payload::Presence(self.my_status())).await;
        let a = self.my_activity.lock().unwrap().clone();
        if a.is_some() { self.send_ephemeral(id, Payload::Activity(a)).await; }
        self.greet_world(id).await;
        self.send_have(id).await;
        self.send_devices_if_needed(id);
    }

    /// Make sure there's a stream, then write everything in the queue the peer hasn't acked.
    pub(crate) async fn flush(self: &Arc<Self>, id: PublicId) -> bool {
        if self.stopping() { return false; }
        let lock = self.lock_for(id);
        let _g = lock.lock().await;
        let had_conn = self.conn_for(id).is_some();
        if self.flush_once(id).await { return true; }
        // The stream I had just died (that device went offline?): dial again at once, which
        // tries all their devices, instead of waiting for the retry backoff.
        if had_conn && !self.stopping() && self.flush_once(id).await { return true; }
        false
    }
    async fn flush_once(self: &Arc<Self>, id: PublicId) -> bool {
        let conn = match self.conn_for(id) {
            Some(c) => c,
            None => match self.dial(id).await {
                Some(c) => c,
                None => { self.note_fail(id); return false; }
            },
        };
        self.retry.lock().unwrap().remove(&id);
        let todo: Vec<(u64, Vec<u8>, Option<MsgId>)> = {
            let st = self.st();
            let Some(c) = st.contacts.get(&id) else { return false };
            let sent = conn.sent.lock().unwrap();
            c.queue.iter().filter(|q| !sent.contains(&q.counter)).map(|q| (q.counter, q.frame.clone(), q.msg_id)).collect()
        };
        for (n, frame, msg_id) in todo {
            // One that can never fit in a frame (queued by an older version): drop it, don't let it
            // hold up everything behind it.
            if frame.len() > reaper_core::protocol::MAX_FRAME - 64 {
                { let mut st = self.st(); if let Some(c) = st.contacts.get_mut(&id) { c.queue.retain(|q| q.counter != n); } }
                self.save();
                continue;
            }
            if !self.send_wire(&conn, &Wire::Sealed(frame)).await { self.drop_conn(id, conn.id); self.note_fail(id); return false; }
            conn.sent.lock().unwrap().insert(n);
            if let Some(m) = msg_id { self.set_state(id, m, MsgState::Sent); }
        }
        true
    }

    /// Exponential backoff: 30 s, 60 s, ... capped at 5 min.
    fn note_fail(&self, id: PublicId) {
        let mut r = self.retry.lock().unwrap();
        let e = r.entry(id).or_insert((0, 0));
        e.0 = (e.0 + 1).min(6);
        e.1 = now() + (15u64 << e.0.min(5)).min(300);
    }
    fn retry_due(&self, id: PublicId, t: u64) -> bool { self.retry.lock().unwrap().get(&id).map_or(true, |(_, at)| t >= *at) }

    fn set_state(&self, id: PublicId, msg: MsgId, to: MsgState) {
        let changed = {
            let mut st = self.st();
            match st.messages.iter_mut().find(|m| m.id == msg && m.contact == id) {
                // never move backwards (Read > Delivered > Sent > Queued)
                Some(m) if rank(to) > rank(m.state) => { m.state = to; true }
                _ => false,
            }
        };
        if changed { self.save(); self.emit(Event::MessageState(id, msg, to)); }
    }

    // ---------- inbound ----------
    async fn accept_loop(self: Arc<Self>, mut incoming: mpsc::Receiver<BoxIo>) {
        let mut sd = self.shutdown.subscribe();
        loop {
            let io = tokio::select! {
                io = incoming.recv() => match io { Some(io) => io, None => break },
                _ = sd.wait_for(|v| *v) => break,
            };
            let (conn, rd) = self.new_conn(io);
            tokio::spawn(self.clone().run_reader(rd, conn, Kind::Unknown, None));
        }
    }

    pub(crate) async fn run_reader(self: Arc<Self>, mut rd: ReadHalf<BoxIo>, conn: Arc<Conn>, mut kind: Kind, first: Option<Wire>) {
        let mut pending = first;
        let mut sd = self.shutdown.subscribe();
        loop {
            // Sync streams wait for a human to type a code, so they get a longer idle limit.
            // Server streams (people I'm only in a server with): dropped after 3 minutes without data.
            let idle = match kind { Kind::Sync => Duration::from_secs(600), Kind::Server { .. } => Duration::from_secs(crate::servers::CONNECTED_SECS), _ => IDLE_TIMEOUT };
            let (wire, trailer) = match pending.take() {
                Some(w) => (w, vec![]),
                None => tokio::select! {
                    r = timeout(idle, crate::transport::read_wire_ex(&mut rd)) => match r { Ok(Ok(Some(w))) => w, _ => break },
                    _ = sd.wait_for(|v| *v) => break,
                },
            };
            if !self.on_wire(wire, &trailer, &conn, &mut kind).await { break; }
        }
        match kind {
            Kind::Friend(id) => self.drop_conn(id, conn.id),
            Kind::Media { peer, track, .. } => self.calls.remote_track_closed(peer, track),
            Kind::Sync => self.transfer_stream_closed(),
            _ => {}
        }
    }

    /// `false` = close this stream.
    async fn on_wire(self: &Arc<Self>, wire: Wire, trailer: &[u8], conn: &Arc<Conn>, kind: &mut Kind) -> bool {
        match (wire, &*kind) {
            (Wire::Hello(h), Kind::Unknown) => self.on_hello(h, conn, kind).await,
            (Wire::Hi { tag }, Kind::Unknown) => {
                // Pending requests and removed friends can connect too (that's how an acceptance or a
                // "be friends again" gets delivered). `on_payload` decides what gets through.
                let found = self.st().contacts.values()
                    .find(|c| !c.blocked && c.session.route_tag(!c.session.is_initiator()) == tag)
                    .map(|c| c.id);
                let Some(id) = found else { return false };
                *kind = Kind::Friend(id);
                self.register_conn(id, conn.clone());
                let me = self.clone();
                tokio::spawn(async move { me.flush(id).await; me.greet(id).await; });
                true
            }
            (Wire::Fetch { tag, id, start_chunk }, Kind::Unknown) => { self.serve_file(conn, tag, id, start_chunk).await; false }
            (Wire::MediaHi { tag, call_id, track }, Kind::Unknown) => {
                let Some(peer) = self.friend_by_tag(&tag) else { return false };
                if !self.calls.accepts_media(peer, call_id) { return false; }
                *kind = Kind::Media { peer, call_id, track };
                true
            }
            (Wire::Media { call_id, track, seq, data }, Kind::Media { peer, call_id: c, track: t }) => {
                if call_id != *c || track != *t { return false; }
                self.on_media(*peer, call_id, track, seq, &data);
                true
            }
            (Wire::ServerHi { server, from, proof }, Kind::Unknown) => match self.server_hi_check(&server, &from, &proof, trailer) {
                Ok(trusted) => { *kind = Kind::Server { id: server, from, trusted }; true }
                Err(Some(meta)) => { let _ = self.send_wire(conn, &Wire::ServerFrame(meta)).await; false }
                Err(None) => false,
            },
            (Wire::ServerFrame(data), Kind::Server { id, from, trusted }) => { let (id, from, trusted) = (*id, *from, *trusted); self.on_server_frame(id, from, trusted, &data, conn).await }
            (Wire::SyncHello { nonce, new_pub }, Kind::Unknown) => {
                let ok = self.on_sync_hello(nonce, new_pub, conn.clone());
                if ok { *kind = Kind::Sync; }
                ok
            }
            (Wire::WorldHi { tag, nonce }, Kind::Unknown) => self.on_world_hi(tag, nonce, conn, kind).await,
            (Wire::WorldData { data }, Kind::World { key, seq, tx }) => {
                let Ok(plain) = reaper_core::call::open_media(key, Track::Audio, *seq, &data) else { return false };
                let (key, seq, tx) = (*key, *seq + 1, tx.clone());
                *kind = Kind::World { key, seq, tx: tx.clone() };
                tx.send(plain).await.is_ok()
            }
            (Wire::Social(data), Kind::Unknown | Kind::Social(_)) => self.on_social(data, conn, kind).await,
            (Wire::SyncDone, Kind::Sync) => { self.on_sync_done(); false }
            (Wire::SibHi { tag, dev }, Kind::Unknown) => self.on_sib_hi(tag, dev, kind),
            (Wire::SibFrame { seq, data }, Kind::Sibling(dev)) => { let dev = *dev; self.on_sib_frame(dev, seq, data, conn).await }
            (Wire::Sealed(frame), Kind::Friend(id)) => { let id = *id; self.on_sealed(id, frame, conn).await; true }
            (Wire::Ack { n }, Kind::Friend(id)) => { self.on_ack(*id, n); true }
            (Wire::Refused { .. }, _) => false,
            (_, Kind::Unknown) => false, // anything else first is not allowed
            (_, Kind::Friend(_)) => {
                let _ = self.send_wire(conn, &Wire::Refused { reason: "not supported by this version".into() }).await;
                true
            }
            _ => false,
        }
    }

    /// A friend request (a Hello) made with one of my friend strings: the same checks whether it came
    /// over Tor or was left in my cloud. Ok = a new incoming request.
    pub(crate) fn take_hello(self: &Arc<Self>, h: &Hello) -> Result<PublicId, &'static str> {
        let t = now();
        // The same request again (their first try reached me but my answer didn't reach them): the
        // stream is theirs, nothing else changes. Checked against the signature, since the invite
        // may be used up by now.
        {
            let st = self.st();
            let known = st.contacts.get(&h.id).map_or(false, |c| !c.blocked && c.request != FriendState::Removed);
            if known {
                if let Some((x, inv_pub)) = st.ext7.get::<([u8; 32], [u8; 32])>(&hello_in_key(&h.id)) {
                    if x == h.x25519 && Session::hello_signed(h, &inv_pub) { return Ok(h.id); }
                }
            }
        }
        let outcome: Result<PublicId, &'static str> = {
            let mut st = self.st();
            // A string that expired still takes requests made while it was valid that couldn't
            // reach me until now (I was offline): for INVITE_GRACE_SECS after it expired.
            st.pending_invites.retain(|p| p.invite.expires_at.saturating_add(INVITE_GRACE_SECS) >= t);
            let found = st.pending_invites.iter().enumerate()
                .find_map(|(i, p)| Session::accept(&p.secret, &p.invite.invite_x25519, &h).ok().map(|s| (i, s, p.reusable)));
            let existing = st.contacts.get(&h.id).map(|c| (c.blocked, c.request));
            match (found, existing) {
                (None, _) => Err("invalid or expired friend string"),
                (Some(_), Some((true, _))) => Err("refused"),
                (Some(_), Some((false, r))) if r != FriendState::Removed => Err("already friends"),
                (Some((i, session, reusable)), _) => {
                    let key = st.pending_invites[i].invite.invite_x25519;
                    if let Some(x) = st.ext.invites.iter_mut().find(|x| x.key == key) { x.uses += 1; }
                    if !reusable { st.pending_invites.remove(i); st.ext.invites.retain(|x| x.key != key); } // burn: one friend per string
                    // A fresh request (an old, removed friendship is replaced; its history stays).
                    let mut c = Contact::new(h.id, h.onion.clone(), &h.username_hint, session, t);
                    c.request = FriendState::Incoming;
                    st.contacts.insert(h.id, c);
                    Self::set_cloud_requester(&mut st, h.id, false); // until this request says so
                    st.ext7.set(&hello_in_key(&h.id), &(h.x25519, key));
                    Ok(h.id)
                }
            }
        };
        if let Ok(id) = outcome {
            self.save();
            let name = self.st().contacts.get(&id).map(|c| c.display_name()).unwrap_or_default();
            self.emit(Event::FriendRequest(id));
            self.emit(Event::Notify { title: "Friend request".into(), body: name, ping: true, from: Some(id) });
            // My profile for the one who asked (they show it while waiting for my answer), and my
            // devices, so they can reach whichever of them is online.
            let _ = self.send_profile(id);
            self.send_devices_if_needed(id);
        }
        outcome
    }
    async fn on_hello(self: &Arc<Self>, h: Hello, conn: &Arc<Conn>, kind: &mut Kind) -> bool {
        // Hold their send lock until this stream is registered: otherwise the reply queued by
        // `take_hello` can race ahead, dial a second stream, and they wait on this one for nothing.
        let lock = self.lock_for(h.id);
        let _g = lock.lock().await;
        match self.take_hello(&h) {
            Err(reason) => { let _ = self.send_wire(conn, &Wire::Refused { reason: reason.into() }).await; false }
            Ok(id) => {
                *kind = Kind::Friend(id); self.register_conn(id, conn.clone());
                let me = self.clone(); tokio::spawn(async move { me.flush(id).await; });
                true
            }
        }
    }

    async fn on_sealed(self: &Arc<Self>, id: PublicId, frame: Vec<u8>, conn: &Arc<Conn>) {
        let Some(n) = frame_counter(&frame) else { return };
        // (Confirmed only once it's in: the sender never sends a confirmed one again.)
        if self.take_in(id, &frame) { let _ = self.send_wire(conn, &Wire::Ack { n }).await; }
    }
    /// Open a frame from a friend and use what's in it. True = confirm it.
    fn take_in(self: &Arc<Self>, id: PublicId, frame: &[u8]) -> bool {
        let _whole = self.taking_in.read().unwrap_or_else(|e| e.into_inner());
        if self.stopping() { return false; }
        let (res, dup, blocked, refused) = {
            let mut st = self.st();
            let Some(blocked) = st.contacts.get(&id).map(|c| c.blocked) else { return false };
            let (r, dup) = crate::devices::open_from(&mut st, id, frame);
            // From a device they unlinked: acknowledged (so it stops resending) but not used.
            let dev = reaper_core::session::frame_device(frame);
            let refused = matches!(&r, Ok(p) if !crate::devices::device_allowed(&st, id, dev, p));
            (r, dup, blocked, refused)
        };
        if refused { self.save(); return true; }
        if blocked { return false; }
        match res {
            Ok(p) => {
                self.request_answered(id);
                self.presence.lock().unwrap().entry(id).and_modify(|e| e.1 = now()).or_insert((Status::Online, now()));
                if !matches!(p, Payload::Presence(_) | Payload::Activity(_)) { self.friend_active.lock().unwrap().insert(id, now()); }
                self.on_payload(id, p);
                self.save(); // the ratchet moved: persist before we ack, so a crash can't desync us
                true
            }
            // Already processed (our ack was lost): re-ack so the sender stops resending.
            Err(_) => dup,
        }
    }

    fn on_ack(&self, id: PublicId, n: u64) {
        let msg = {
            let mut st = self.st();
            st.contacts.get_mut(&id).and_then(|c| c.queue.iter().position(|q| q.counter == n).map(|i| c.queue.remove(i).msg_id))
        };
        if let Some(m) = msg {
            self.save();
            if let Some(m) = m { self.set_state(id, m, MsgState::Delivered); }
        }
    }

    fn notify_dm(&self, id: PublicId, body: &str, ping: bool, sent_at: u64) {
        if self.startup_catchup(sent_at) { return; }
        let (muted, name) = { let st = self.st(); st.contacts.get(&id).map(|c| (c.muted, c.display_name())).unwrap_or((true, String::new())) };
        // A game step shows as its short text ("Played e2e4"), not the machine line.
        let body = reaper_core::games::GameMsg::find(body).map(|g| g.notice()).unwrap_or_else(|| body.to_string());
        if !muted || ping { self.emit(Event::Notify { title: name, body: body.chars().take(140).collect(), ping, from: Some(id) }); }
    }

    fn on_payload(self: &Arc<Self>, id: PublicId, p: Payload) {
        let (request, has_cloud) = { let st = self.st(); match st.contacts.get(&id) { Some(c) => (c.request, Self::cloud_requester(&st, &id)), None => return } };
        let p_kind = if matches!(p, Payload::Banner(_)) { PicKind::Banner } else { PicKind::Avatar };
        // Before a request is accepted only names, acceptance and removal get through. Except:
        // - to the one who sent the request: they chose to add this person (they hold their friend
        //   string), so the profile sent back (picture, banner, pronouns, devices) shows at once;
        // - from a requester with a cloud: "I have a cloud" comes first (see
        //   `show_profile_via_cloud`), then their picture, banner and pronouns get through too.
        let names_only = matches!(p, Payload::Profile(_) | Payload::Card { .. } | Payload::FriendAccept | Payload::FriendRemove | Payload::FriendAgain);
        let their_profile = matches!(p, Payload::Avatar(_) | Payload::Banner(_) | Payload::Pronouns(_));
        if request == FriendState::Incoming && matches!(&p, Payload::Outbox(ep) if backup::is_revoked(ep)) {
            { let mut st = self.st(); Self::set_cloud_requester(&mut st, id, true); }
            self.save();
            return;
        }
        let early = match request {
            FriendState::Outgoing => their_profile || matches!(p, Payload::Devices { .. }),
            FriendState::Incoming => has_cloud && their_profile,
            _ => false,
        };
        if request != FriendState::Accepted && !names_only && !early { return; }
        // They deleted their identity and their messages are wiped: a late copy doesn't bring one back.
        if matches!(p, Payload::Text { .. } | Payload::Attachment { .. }) && self.wiped_people().contains(&id) { return; }
        match p {
            Payload::Text { id: mid, body, reply_to, sent_at } => {
                if body.len() > MAX_TEXT { return; }
                // A date in the future would pin it below everything sent later.
                let sent_at = sent_at.min(now() + 300);
                let ping = mentions(&body, &self.my_name());
                let fresh = {
                    let mut st = self.st();
                    if st.messages.iter().any(|m| m.id == mid && m.contact == id) { false } else {
                        if let Some(c) = st.contacts.get_mut(&id) { c.last_activity = c.last_activity.max(now()); }
                        st.messages.push(ChatMsg { id: mid, contact: id, outgoing: false, sent_at, body: body.clone(), reply_to, state: MsgState::Delivered, seen: false, attachments: vec![], previews: vec![], backed_up: false, mentions_me: ping });
                        true
                    }
                };
                if fresh { self.save(); self.emit(Event::Message(id, mid)); self.notify_dm(id, &body, ping, sent_at); }
            }
            Payload::Attachment { msg_id, offer, sent_at } => {
                let sent_at = sent_at.min(now() + 300);
                let fresh = {
                    let mut st = self.st();
                    if st.messages.iter().any(|m| m.id == msg_id && m.contact == id) { false } else {
                        if let Some(c) = st.contacts.get_mut(&id) { c.last_activity = c.last_activity.max(now()); }
                        st.messages.push(ChatMsg { id: msg_id, contact: id, outgoing: false, sent_at, body: String::new(), reply_to: None, state: MsgState::Delivered, seen: false,
                            attachments: vec![ChatAttachment { offer: offer.clone(), path: None, state: FileState::Remote, cached: false }], previews: vec![], backed_up: false, mentions_me: false });
                        true
                    }
                };
                if fresh {
                    self.save();
                    self.emit(Event::Message(id, msg_id));
                    self.notify_dm(id, &format!("📎 {}", offer.safe_name()), false, sent_at);
                    self.maybe_auto_download(id, msg_id, offer.id);
                }
            }
            Payload::FileGone { id: att } => self.mark_remote_gone(id, att),
            Payload::LinkPreview { msg_id, preview } => {
                if !self.st().settings.link_previews.show || preview.validate().is_err() { return; }
                let ok = {
                    let mut st = self.st();
                    st.messages.iter_mut().find(|m| m.id == msg_id && m.contact == id && !m.outgoing && m.previews.len() < 4).map(|m| m.previews.push(preview)).is_some()
                };
                if ok { self.save(); self.emit(Event::Message(id, msg_id)); }
            }
            Payload::Receipt { msg_id, read } => { if read { self.set_state(id, msg_id, MsgState::Read); } }
            Payload::Delete { msg_id } => {
                {
                    let mut st = self.st();
                    st.messages.retain(|m| !(m.id == msg_id && m.contact == id && !m.outgoing));
                    // Tombstone even if I don't have it right now: a stale sibling may still hold it,
                    // and the sibling diff carries the delete to my other devices.
                    Inner::tombstone(&mut st, id, msg_id);
                }
                self.save();
                self.emit(Event::MessageDeleted(id, msg_id));
            }
            Payload::Typing => self.emit(Event::Typing(id)),
            Payload::Presence(s) => { self.presence.lock().unwrap().insert(id, (s, now())); self.emit(Event::Presence(id, s)); }
            Payload::Activity(a) => {
                let a = a.filter(|a| !a.name.trim().is_empty()).map(|a| Activity { name: a.name.chars().take(64).collect(), since: a.since });
                { let mut m = self.activities.lock().unwrap(); match a { Some(a) => { m.insert(id, a); } None => { m.remove(&id); } } }
                self.emit(Event::Activity(id));
            }
            Payload::Profile(u) => {
                let name = reaper_core::identity::clip_name(&u.username);
                if let Some(c) = self.st().contacts.get_mut(&id) {
                    if !name.is_empty() { c.profile.username = name; }
                    c.profile.bio = u.bio.chars().take(500).collect();
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            Payload::Card { username, bio, info } => {
                let name = reaper_core::identity::clip_name(&username);
                {
                    let mut st = self.st();
                    let newer = st.ext.cards.get(&id).map_or(true, |c| info.updated >= c.updated);
                    if !newer { return; }
                    if let Some(c) = st.contacts.get_mut(&id) {
                        if !name.is_empty() { c.profile.username = name; }
                        c.profile.bio = bio.chars().take(500).collect();
                    } else { return; }
                    st.ext.cards.insert(id, info.clean());
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            Payload::Avatar(img) | Payload::Banner(img) if request == FriendState::Accepted || early => {
                let banner = matches!(p_kind, PicKind::Banner);
                let img = img.filter(|b| b.len() <= MAX_CARD_IMAGE && Profile { username: "x".into(), avatar: Some(b.clone()), ..Default::default() }.validate().is_ok());
                if let Some(c) = self.st().contacts.get_mut(&id) { if banner { c.profile.banner = img; } else { c.profile.avatar = img; } }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            Payload::Avatar(_) | Payload::Banner(_) => {}
            Payload::FriendAgain => {
                // They want to be friends again over our old conversation.
                let (state, name) = { let st = self.st(); st.contacts.get(&id).map(|c| (c.request, c.display_name())).unwrap_or((FriendState::Removed, String::new())) };
                match state {
                    // I still count them as a friend (their side lost it): repair at once.
                    FriendState::Accepted | FriendState::Outgoing => {
                        if let Some(c) = self.st().contacts.get_mut(&id) { c.request = FriendState::Accepted; c.last_activity = now(); }
                        self.st().ext.removed_at.remove(&id);
                        self.save();
                        let _ = self.send_durable(id, Payload::FriendAccept, None);
                        let _ = self.send_profile(id);
                        self.emit(Event::ContactUpdated(id));
                        if state == FriendState::Outgoing { self.emit(Event::Notify { title: name, body: "is your friend again".into(), ping: true, from: Some(id) }); }
                    }
                    FriendState::Removed => {
                        if let Some(c) = self.st().contacts.get_mut(&id) { c.request = FriendState::Incoming; c.last_activity = now(); }
                        self.st().ext.removed_at.remove(&id);
                        self.save();
                        let _ = self.send_profile(id);
                        self.emit(Event::FriendRequest(id));
                        self.emit(Event::Notify { title: "Friend request".into(), body: name, ping: true, from: Some(id) });
                    }
                    FriendState::Incoming => {}
                }
            }
            Payload::Have { since, ids } => self.on_have(id, since, ids),
            Payload::GroupInvite { file } => { if file.len() <= 4 * 1024 * 1024 { self.on_group_invite(id, &file); } }
            Payload::Servers(list) => self.on_friend_servers(id, list),
            Payload::World(at) => self.on_friend_world(id, at),
            Payload::Devices { ver, devs } => self.on_friend_devices(id, ver, devs),
            Payload::Pronouns(p) => {
                let p: String = p.trim().chars().take(40).collect();
                let mut st = self.st();
                let mut m: HashMap<PublicId, String> = st.ext7.get("fpronouns").unwrap_or_default();
                if m.get(&id) != Some(&p) { m.insert(id, p); st.ext7.set("fpronouns", &m); drop(st); self.save(); self.emit(Event::ContactUpdated(id)); }
            }
            Payload::Edit { id: mid, body } => {
                // Only their own messages, and only text. Never a game move (that would rewrite the
                // game for everyone after the fact), in either direction.
                let ok = body.len() <= MAX_TEXT && !reaper_core::games::is_step(&body) && reaper_core::games::GameMsg::find(&body).is_none() && { let mut st = self.st(); let ok = st.messages.iter_mut().find(|m| m.id == mid && m.contact == id && !m.outgoing && reaper_core::games::GameMsg::find(&m.body).is_none()).map(|m| m.body = body.clone()).is_some(); if ok { st.ext6.edited.insert(mid); } ok };
                if ok { self.save(); self.emit(Event::ContactUpdated(id)); }
            }
            Payload::FriendAccept => {
                let ok = { let mut st = self.st(); st.contacts.get_mut(&id).filter(|c| c.request == FriendState::Outgoing).map(|c| { c.request = FriendState::Accepted; c.last_activity = now(); }).is_some() };
                if ok {
                    self.st().ext.removed_at.remove(&id);
                    self.save();
                    let name = self.st().contacts.get(&id).map(|c| c.display_name()).unwrap_or_default();
                    self.emit(Event::ContactUpdated(id));
                    self.emit(Event::Notify { title: name, body: "accepted your friend request".into(), ping: true, from: Some(id) });
                    // What I sent with the request (picture, banner, pronouns) was dropped until
                    // they accepted: send it again now.
                    let _ = self.send_profile(id);
                    self.mark_profile_sent(id);
                    let me = self.clone();
                    tokio::spawn(async move { me.greet(id).await });
                    self.clone().maybe_auto_backup(id);
                }
            }
            Payload::FriendRemove => {
                let had_backup = {
                    let mut st = self.st();
                    let Some(c) = st.contacts.get_mut(&id) else { return };
                    let was = c.request;
                    c.request = FriendState::Removed; c.queue.clear(); c.their_outbox = None; c.their_outer_key = None;
                    let b = c.backup; c.backup = false; c.my_backup = None;
                    let name = c.display_name();
                    st.ext.removed_at.insert(id, now());
                    tracing::warn!("{name} removed the friendship (was {was:?})");
                    b
                };
                self.save();
                self.activities.lock().unwrap().remove(&id);
                if had_backup { let i = self.clone(); tokio::spawn(async move { i.backup_changed().await; }); }
                self.emit(Event::ContactUpdated(id));
            }
            Payload::Address(onion) => {
                let onion = onion.trim().to_string();
                if onion.is_empty() || onion.len() > 100 || !onion.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') { return; }
                if let Some(c) = self.st().contacts.get_mut(&id) { c.onion = onion; }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            Payload::Outbox(ep) => {
                // Legacy per-friend backup file, or a revoke of any backup.
                if ep.provider.len() > 32 || ep.locator.len() > 512 { return; }
                if let Some(c) = self.st().contacts.get_mut(&id) {
                    c.their_digest = None; c.their_outer_key = None;
                    c.their_outbox = (!backup::is_revoked(&ep)).then_some(ep);
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            Payload::SharedOutbox { ep, key } => {
                if ep.provider.len() > 32 || ep.locator.len() > 512 { return; }
                if let Some(c) = self.st().contacts.get_mut(&id) {
                    c.their_digest = None;
                    let live = !backup::is_revoked(&ep);
                    c.their_outer_key = live.then_some(key);
                    c.their_outbox = live.then_some(ep);
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            Payload::ProfileCloud { ep, key } => {
                // Where to read this friend's profile from THEIR cloud. Remember it and fetch now; from
                // here on their cloud is the source of truth for their profile (P2P stays the fallback).
                if ep.provider.len() > 32 || ep.locator.len() > 512 { return; }
                self.note_friend_profile_cloud(id, ep, key);
            }
            Payload::Call(sig) => self.on_call_signal(id, sig),
            Payload::CallDevice { call_id, onion } => self.on_call_device(id, call_id, onion),
            Payload::Ack { .. } => {}
        }
    }

    // ---------- friend handshake (scanner side) ----------
    async fn add_friend(self: Arc<Self>, s: &str, pass: Option<&str>) -> Result<PublicId, NodeError> {
        let my_onion = self.transport.onion();
        if my_onion.is_empty() { return Err(NodeError::NotReady); }
        let t = now();
        let inv = Invite::decode(s, pass, t)?;
        if inv.id == self.identity.public() { return Err(NodeError::SelfInvite); }
        match self.st().contacts.get(&inv.id) {
            Some(c) if c.blocked => return Err(NodeError::Blocked),
            Some(c) if c.request != FriendState::Removed => return Err(NodeError::AlreadyFriends),
            _ => {}
        }
        let username = self.st().profile.username.clone();
        let (hello, session) = Session::initiate(&inv, &self.identity, &my_onion, &username, t)?;

        let io = timeout(DIAL_TIMEOUT, self.transport.connect(&inv.onion)).await
            .map_err(|_| TransportError::Connect("timed out".into())).and_then(|r| r);

        // They may have accepted the handshake even if we never hear back, so add the request now and
        // undo only on an explicit refusal. The hello is kept until they answer: if this attempt
        // got lost, it's sent again (see `retry_unanswered_requests`), also after a restart.
        let mut c = Contact::new(inv.id, inv.onion.clone(), &inv.username_hint, session, t);
        c.request = FriendState::Outgoing;
        { let mut st = self.st(); st.contacts.insert(inv.id, c); st.ext7.set(&hello_out_key(&inv.id), &hello); }
        self.save();
        // They're offline: the request is kept (made now, while their string is valid) and sent
        // every minute until it gets through - however long that takes, across restarts.
        let io = match io {
            Ok(io) => io,
            Err(e) => {
                tracing::info!("friend request kept until they're online: {e}");
                self.emit(Event::FriendAdded(inv.id));
                let _ = self.send_profile(inv.id);
                self.clone().show_profile_via_cloud(inv.id);
                return Ok(inv.id);
            }
        };
        match self.hello_over(inv.id, io, hello).await {
            Ok(None) => {}
            r => {
                { let mut st = self.st(); st.contacts.remove(&inv.id); st.ext7.kv.remove(&hello_out_key(&inv.id)); }
                self.save();
                return Err(match r { Ok(Some(reason)) => NodeError::Refused(reason), Err(e) => e, Ok(None) => unreachable!() });
            }
        }
        self.emit(Event::FriendAdded(inv.id));
        let _ = self.send_profile(inv.id);
        self.clone().show_profile_via_cloud(inv.id);
        Ok(inv.id)
    }

    /// Send my friend request's hello over a fresh stream and wait (a while) for the first answer.
    /// `Ok(Some(reason))` = they refused; `Ok(None)` = it's out (the stream is kept for their reply).
    async fn hello_over(self: &Arc<Self>, id: PublicId, io: BoxIo, hello: Hello) -> Result<Option<String>, NodeError> {
        let (conn, mut rd) = self.new_conn(io);
        { let mut g = conn.w.lock().await; write_wire(&mut *g, &Wire::Hello(hello)).await?; }
        let first = match timeout(IO_TIMEOUT, read_wire(&mut rd)).await {
            Ok(Ok(Some(Wire::Refused { reason }))) => return Ok(Some(reason)),
            Ok(Ok(Some(w @ Wire::Sealed(_)))) => Some(w),
            _ => None,
        };
        if first.is_some() { self.request_answered(id); }
        self.register_conn(id, conn.clone());
        tokio::spawn(self.clone().run_reader(rd, conn, Kind::Friend(id), first));
        Ok(None)
    }
    /// They have my request (they sent me something over our session): stop resending the hello.
    pub(crate) fn request_answered(&self, id: PublicId) {
        let k = hello_out_key(&id);
        let had = self.st().ext7.kv.remove(&k).is_some();
        if had { self.save(); }
    }
    /// Requests I sent that were never answered (the hello may not have arrived): send the hello
    /// again over P2P, once a minute, until they answer. Runs across restarts (the hello is saved).
    pub(crate) async fn retry_unanswered_requests(self: &Arc<Self>) {
        if self.transport.onion().is_empty() { return; }
        let todo: Vec<(PublicId, Hello)> = {
            let st = self.st();
            st.contacts.values().filter(|c| c.request == FriendState::Outgoing && !c.blocked)
                .filter_map(|c| st.ext7.get::<Hello>(&hello_out_key(&c.id)).map(|h| (c.id, h))).collect()
        };
        for (id, hello) in todo {
            // A stream is up (an earlier attempt waiting for their reply): leave it.
            if self.conn_for(id).is_some() { continue; }
            if !self.queue_busy.lock().unwrap().insert(id) { continue; }
            let me = self.clone();
            tokio::spawn(async move {
                // Their address, then their other devices'.
                if let Some(io) = me.connect_any(me.dial_targets(id)).await {
                    match me.hello_over(id, io, hello).await {
                        // They already have it (an older app says "already friends").
                        Ok(Some(r)) if r == "already friends" => me.request_answered(id),
                        Ok(Some(r)) => {
                            // Blocked: the request is over. Otherwise (e.g. their one-time string was
                            // used up by my first, lost attempt) keep it and stop resending.
                            tracing::warn!("friend request retry refused: {r}");
                            if r == "refused" { if let Some(c) = me.st().contacts.get_mut(&id) { c.request = FriendState::Removed; c.queue.clear(); } }
                            me.request_answered(id);
                            me.emit(Event::ContactUpdated(id));
                        }
                        Ok(None) => { let i = me.clone(); tokio::spawn(async move { i.flush(id).await; }); }
                        Err(_) => {}
                    }
                }
                me.queue_busy.lock().unwrap().remove(&id);
            });
        }
    }

    /// I sent a request and have a cloud linked: show them my whole profile before they accept.
    /// Pictures from someone who only asked are dropped; "I have a cloud" lets them through, so it
    /// goes first, then my picture, banner and pronouns again. Without a cloud, they see only my
    /// name until they accept. The marker is an `Outbox` revoke (no file is made, and nothing of a
    /// backup changes): versions before this drop it, like anything else before accepting.
    pub(crate) fn show_profile_via_cloud(self: Arc<Self>, id: PublicId) {
        if !self.st().settings.mailbox_enabled || self.store.read().unwrap().is_none() { return; }
        if self.send_durable(id, Payload::Outbox(backup::revoked()), None).is_err() { return; }
        let (a, b) = { let st = self.st(); (st.profile.avatar.is_some(), st.profile.banner.is_some()) };
        let _ = self.send_parts(id, false, a, b);
        let _ = self.send_pronouns(id);
    }
    /// Requesters who said they have a cloud (see `show_profile_via_cloud`).
    fn cloud_requester(st: &State, id: &PublicId) -> bool { st.ext7.get::<HashSet<PublicId>>(CLOUD_REQUESTERS).map_or(false, |s| s.contains(id)) }
    fn set_cloud_requester(st: &mut State, id: PublicId, on: bool) {
        let mut s: HashSet<PublicId> = st.ext7.get(CLOUD_REQUESTERS).unwrap_or_default();
        let changed = if on { s.insert(id) } else { s.remove(&id) };
        if changed { st.ext7.set(CLOUD_REQUESTERS, &s); }
    }

    // ---------- background ----------
    async fn heartbeat(self: &Arc<Self>) {
        let live: Vec<PublicId> = self.conns.lock().unwrap().keys().copied().collect();
        let s = self.my_status();
        for id in live {
            if self.st().contacts.get(&id).map_or(false, |c| c.accepted()) { self.send_ephemeral(id, Payload::Presence(s)).await; }
        }
    }
    async fn broadcast_activity(self: &Arc<Self>) {
        let a = self.my_activity.lock().unwrap().clone();
        let live: Vec<PublicId> = self.conns.lock().unwrap().keys().copied().collect();
        for id in live {
            if self.st().contacts.get(&id).map_or(false, |c| c.accepted()) { self.send_ephemeral(id, Payload::Activity(a.clone())).await; }
        }
    }

    /// If my Tor address changed since last run (account moved to a new device), tell everyone.
    fn check_address(self: Arc<Self>) {
        let onion = self.transport.onion();
        if onion.is_empty() { return; }
        let (changed, ids) = {
            let mut st = self.st();
            // With several devices the device list says where I am (each device has its own address).
            let several = st.ext7.get::<crate::devices::DeviceList>("my_devices").map_or(false, |l| l.devs.len() > 1);
            let changed = !st.my_onion.is_empty() && st.my_onion != onion && !several;
            st.my_onion = onion.clone();
            (changed, st.contacts.values().filter(|c| !c.blocked && c.request != FriendState::Removed).map(|c| c.id).collect::<Vec<_>>())
        };
        self.save();
        if changed {
            for id in ids { let _ = self.send_durable(id, Payload::Address(onion.clone()), None); }
        }
        self.update_my_server_entries();
    }

    async fn maintenance(self: Arc<Self>) {
        let mut tick = tokio::time::interval(self.cfg.tick.unwrap_or(Duration::from_secs(5)));
        let mut sd = self.shutdown.subscribe();
        let (mut last_hb, mut last_sweep, mut last_srv, mut last_prof, mut last_req) = (0u64, 0u64, 0u64, 0u64, 0u64);
        loop {
            tokio::select! { _ = tick.tick() => {}, _ = sd.wait_for(|v| *v) => break }
            let t = now();
            let me = self.identity.public().0;
            // Reconnect: anyone with undelivered messages, plus (to keep presence working) any friend whose
            // key sorts above mine. Only one side dials proactively, so we don't open duplicate streams.
            // Busy (a server on screen, or server syncing at its limit): friend connections that
            // have been quiet for 2 minutes are closed and not redialed just for presence. A
            // friend's message still gets through: they can always dial me, and anything I send
            // them dials at once. Not busy: friends are kept connected, first.
            let busy = self.servers_busy();
            if busy { self.drop_idle_friends(t).await; }
            let wanted: Vec<PublicId> = {
                let st = self.st();
                st.contacts.values().filter(|c| !c.blocked && (!c.queue.is_empty() || (!busy && c.accepted() && me < c.id.0))).map(|c| c.id).collect()
            };
            for id in wanted {
                if self.conn_for(id).is_none() && self.retry_due(id, t) {
                    let i = self.clone();
                    tokio::spawn(async move { i.flush(id).await; });
                }
            }
            if t.saturating_sub(last_hb) >= HEARTBEAT_SECS { last_hb = t; self.heartbeat().await; }
            self.voice_tick();
            // Friend requests that haven't reached them yet: try again (Tor only, every minute).
            if t.saturating_sub(last_req) >= (if self.fast() { 1 } else { 60 }) {
                last_req = t;
                let i = self.clone(); tokio::spawn(async move { i.retry_unanswered_requests().await; i.retry_queued_requests_pub().await; });
            }
            if t.saturating_sub(last_sweep) >= 60 { last_sweep = t; self.sweep_files(); self.sweep_messages(); self.clone().sweep_ephemeral(); self.sweep_deleted(); self.hist_sweep(); let i = self.clone(); tokio::spawn(async move { i.backup_everyone().await; }); }
            // Profiles from the cloud: once at start, then every 15 minutes - not every minute. Friends
            // I'm connected to send profile changes over Tor themselves, so only the others are read;
            // my own file only matters when I have other devices that may have changed it.
            // (Not before Tor is up: those reads would just fail, and then wait the full 15 minutes.)
            if !self.transport.onion().is_empty() && t.saturating_sub(last_prof) >= if self.fast() { 60 } else { PROFILE_READ_SECS } {
                last_prof = t;
                let i = self.clone();
                tokio::spawn(async move {
                    if i.my_devices().devs.len() > 1 { i.pull_profile_cloud().await; }
                    let ids: Vec<PublicId> = i.st().contacts.keys().copied().collect();
                    let away: Vec<PublicId> = ids.into_iter().filter(|id| i.conn_for(*id).is_none()).collect();
                    if !away.is_empty() { i.fetch_friend_profiles(Some(away)).await; }
                    i.fetch_member_profiles(None).await;
                });
            }
            if t.saturating_sub(last_srv) >= if self.fast() { 1 } else { 20 } { last_srv = t; let i = self.clone(); i.resume_cloud_atts(); tokio::spawn(async move { i.sync_all_servers(false).await; i.ensure_bulletins().await; i.poll_bulletins().await; }); }
            { let i = self.clone(); tokio::spawn(async move { i.community_tick().await; }); }
            if !self.repos_busy.swap(true, Ordering::SeqCst) { let i = self.clone(); tokio::spawn(async move { i.repos_tick(t).await; i.repos_busy.store(false, Ordering::SeqCst); }); }
            self.backup_pass().await;
            self.launch_scan(t).await;
            self.poll_unconnected_friends(t).await;
            self.share_servers_tick(t);
            { let i = self.clone(); tokio::spawn(async move { i.friend_inbox_tick(t).await; }); }
            { let i = self.clone(); tokio::spawn(async move { i.gif_tick(t).await; }); }
            { let i = self.clone(); tokio::spawn(async move { i.social_tick(t).await; }); }
            { let i = self.clone(); tokio::spawn(async move { i.devices_tick(t).await; }); }
            { let i = self.clone(); tokio::spawn(async move { i.cloud_account_tick(t, false).await; }); }
            if self.restore_pending() { let i = self.clone(); tokio::spawn(async move { i.restore_from_cloud().await; }); }
        }
    }

    /// A friend's cloud message file, every 2 minutes while I'm not connected to them (connections
    /// to friends can be dropped while servers are busy).
    async fn poll_unconnected_friends(self: &Arc<Self>, t: u64) {
        if self.cfg.backup_reader.is_none() || self.transport.onion().is_empty() { return; }
        let due: Vec<PublicId> = {
            let ids: Vec<PublicId> = self.st().contacts.values().filter(|c| c.their_outbox.is_some() && c.accepted() && !c.blocked).map(|c| c.id).collect();
            // Once at start, then every 5 minutes; the more friends are offline at once, the less
            // often (+2.5 minutes per 15 of them), so the cloud isn't asked too much. Friends I'm
            // connected to over Tor aren't read at all.
            let offline = ids.iter().filter(|id| self.conn_for(**id).is_none()).count() as u64;
            let every = if self.fast() { 1 } else { FRIEND_POLL_SECS + 150 * (offline / 15) };
            let mut polls = self.last_poll.lock().unwrap();
            let due: Vec<PublicId> = ids.into_iter().filter(|id| self.conn_for(*id).is_none() && polls.get(id).map_or(true, |p| t >= p + every)).collect();
            for id in &due { polls.insert(*id, t); }
            due
        };
        if !due.is_empty() { self.poll_pass(Some(due)).await; }
    }
    /// Close friend connections with no real exchange for `FRIEND_IDLE_SECS`.
    async fn drop_idle_friends(self: &Arc<Self>, t: u64) {
        let idle: Vec<(PublicId, Arc<Conn>)> = {
            let act = self.friend_active.lock().unwrap();
            self.conns.lock().unwrap().iter().filter(|(id, _)| t.saturating_sub(act.get(*id).copied().unwrap_or(0)) >= FRIEND_IDLE_SECS && self.call_peer() != Some(**id)).map(|(id, c)| (*id, c.clone())).collect()
        };
        for (id, c) in idle {
            let has_queue = self.st().contacts.get(&id).map_or(false, |x| !x.queue.is_empty());
            if has_queue { continue; }
            self.conns.lock().unwrap().remove(&id);
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut *c.w.lock().await).await;
        }
    }

    /// Read every friend's cloud file once per session, as soon as Tor is up: messages, profile
    /// pictures and banners they left while I was offline. After that Tor delivers everything live,
    /// so there's no polling. A friend whose file couldn't be read is retried every minute.
    async fn launch_scan(self: &Arc<Self>, t: u64) {
        if self.cfg.backup_reader.is_none() || self.transport.onion().is_empty() { return; }
        let pending: Vec<PublicId> = {
            let mut g = self.to_scan.lock().unwrap();
            let set = g.get_or_insert_with(|| self.st().contacts.values().filter(|c| c.their_outbox.is_some() && c.accepted() && !c.blocked).map(|c| c.id).collect());
            if set.is_empty() { return; }
            let mut polls = self.last_poll.lock().unwrap();
            let retry = if self.fast() { 1 } else { 60 };
            let due: Vec<PublicId> = set.iter().copied().filter(|id| polls.get(id).map_or(true, |p| t >= p + retry)).collect();
            for id in &due { polls.insert(*id, t); }
            due
        };
        if pending.is_empty() { return; }
        let done = self.poll_pass(Some(pending)).await;
        if let Some(set) = self.to_scan.lock().unwrap().as_mut() { for id in done { set.remove(&id); } }
    }

    // ---------- cloud backup: my side (one shared outbox file) ----------
    fn outbox_name(&self) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, b"reaper/shared-outbox/name");
        h.to_hex()[..32].to_string()
    }

    /// Create + share the shared outbox file if it doesn't exist yet.
    async fn ensure_outbox(self: &Arc<Self>) -> Result<reaper_core::mailbox::Endpoint, NodeError> {
        if let Some(ep) = self.st().outbox_ep.clone() { return Ok(ep); }
        let store = self.store.read().unwrap().clone().ok_or(BackupError::NotLinked)?;
        let _g = self.backup_busy.lock().await;
        let (name, key) = (self.outbox_name(), self.st().outbox_key);
        store.put(&name, &backup::seal_container(&key, &[]).expect("empty container")).await?;
        let ep = store.share(&name).await?;
        self.st().outbox_ep = Some(ep.clone());
        self.save();
        Ok(ep)
    }

    /// Someone left the outbox: rewrite it now, or delete it when nobody is in it any more.
    pub(crate) async fn backup_changed(self: &Arc<Self>) {
        let anyone = self.st().contacts.values().any(|c| c.backup && !c.blocked);
        if anyone { self.st().outbox_digest_reset(); self.backup_pass().await; return; }
        let had = self.st().outbox_ep.take().is_some();
        self.save();
        let store = self.store.read().unwrap().clone();
        if let (true, Some(store)) = (had, store) { let _g = self.backup_busy.lock().await; let _ = store.remove(&self.outbox_name()).await; }
    }

    /// Upload one file holding, for every friend I back up for, the text frames they haven't acked
    /// (older than the grace period, newer than the retention limit). Skips unchanged sets.
    async fn backup_pass(self: &Arc<Self>) {
        let Some(store) = self.store.read().unwrap().clone() else { return };
        let Ok(_g) = self.backup_busy.try_lock() else { return };
        let t = now();
        let grace = self.cfg.backup_grace_secs.unwrap_or(20);
        struct Entry { id: PublicId, tag: [u8; 16], key: [u8; 32], frames: Vec<(u64, Vec<u8>, Option<MsgId>, u64)>, digest: [u8; 32], their_name: String }
        let (mut entries, changed, outer, has_ep) = {
            let st = self.st();
            if !st.settings.mailbox_enabled { return; }
            let oldest = st.settings.outbox_retention_days.map(|d| t.saturating_sub(d as u64 * 86_400));
            let mut changed = false;
            let e: Vec<Entry> = st.contacts.values().filter(|c| c.backup && !c.blocked && c.accepted()).map(|c| {
                let mut frames: Vec<(u64, Vec<u8>, Option<MsgId>, u64)> = c.queue.iter()
                    .filter(|q| q.backup && q.queued_at + grace <= t && oldest.map_or(true, |o| q.queued_at >= o))
                    .map(|q| (q.counter, q.frame.clone(), q.msg_id, q.queued_at)).collect();
                frames.sort_by_key(|f| f.0);
                // My other devices' undelivered texts for them (only device 0 writes the cloud).
                let relayed: Vec<(u64, Vec<u8>, Option<MsgId>, u64)> = crate::devices::relayed_frames(&st, &c.id).into_iter()
                    .filter(|f| oldest.map_or(true, |o| f.2 >= o)).map(|(n, f, at)| (n, f, None, at)).collect();
                let mut counters: Vec<u64> = frames.iter().map(|f| f.0).collect();
                counters.extend(relayed.iter().map(|f| *blake3::hash(&f.1).as_bytes()).map(|h| u64::from_le_bytes(h[..8].try_into().unwrap())));
                frames.extend(relayed);
                let digest = *blake3::hash(&postcard::to_allocvec(&counters).unwrap_or_default()).as_bytes();
                if c.backup_digest != Some(digest) { changed = true; }
                let me_init = c.session.is_initiator();
                Entry { id: c.id, tag: c.outbox_tag(me_init), key: c.session.backup_key(me_init), frames, digest, their_name: c.profile.username.clone() }
            }).collect();
            (e, changed, st.outbox_key, st.outbox_ep.is_some())
        };
        if !changed || !has_ep || entries.is_empty() { return; }
        let name = self.outbox_name();
        // Too much for one file: the oldest frames drop out of the backup (they stay queued for Tor).
        let data = loop {
            let raw: Option<Vec<Vec<u8>>> = entries.iter().map(|e| {
                let inner = backup::seal_container(&e.key, &e.frames.iter().map(|f| f.1.clone()).collect::<Vec<_>>())?;
                // Then the newest message number, and the newest that mentions them, for the
                // friend's phone to see "something new" / "mentioned you" (see bgcheck).
                let newest = e.frames.iter().map(|f| f.0).max().unwrap_or(0);
                let ping = {
                    let st = self.st();
                    e.frames.iter().filter(|f| f.2.map_or(false, |mid| st.messages.iter().any(|m| m.id == mid && m.contact == e.id && m.outgoing && mentions(&m.body, &e.their_name)))).map(|f| f.0).max().unwrap_or(0)
                };
                let mut entry = postcard::to_allocvec(&(e.tag, inner)).ok()?;
                entry.extend(backup::entry_trailer(&backup::notify_key(&e.key), newest, ping));
                Some(entry)
            }).collect();
            if let Some(d) = raw.and_then(|r| backup::seal_container(&outer, &r)) { break d; }
            let Some(e) = entries.iter_mut().filter(|e| !e.frames.is_empty()).min_by_key(|e| e.frames[0].3) else { return };
            e.frames.remove(0);
        };
        let res = store.put(&name, &data).await;
        {
            let mut st = self.st();
            for e in &entries {
                let Some(c) = st.contacts.get_mut(&e.id) else { continue };
                if !c.backup { continue; } // turned off while uploading
                match &res { Ok(()) => { c.backup_digest = Some(e.digest); c.backup_error = None; } Err(err) => c.backup_error = Some(err.to_string()) }
            }
            if res.is_ok() {
                for e in &entries {
                    let inside: HashSet<MsgId> = e.frames.iter().filter_map(|f| f.2).collect();
                    for m in st.messages.iter_mut().filter(|m| m.contact == e.id && m.outgoing) { m.backed_up = inside.contains(&m.id); }
                }
            }
        }
        self.save();
        for e in entries { self.emit(Event::ContactUpdated(e.id)); }
    }

    // ---------- cloud backup: their side ----------
    /// For friends who share a backup with me and aren't connected right now: fetch the file,
    /// and open any frames I haven't seen. Duplicates (already received over Tor) are ignored.
    /// Read friends' cloud files (`only` = these friends; None = everyone who shares one) and open
    /// whatever I haven't seen. Returns the friends whose file was read (or isn't there).
    pub(crate) async fn poll_pass(self: &Arc<Self>, only: Option<Vec<PublicId>>) -> Vec<PublicId> {
        let Some(reader) = self.cfg.backup_reader.clone() else { return vec![] };
        let targets: Vec<(PublicId, reaper_core::mailbox::Endpoint)> = {
            let st = self.st();
            if !st.settings.mailbox_enabled { return vec![]; }
            st.contacts.values()
                .filter(|c| !c.blocked && c.accepted() && only.as_ref().map_or(true, |o| o.contains(&c.id)))
                .filter_map(|c| c.their_outbox.clone().map(|e| (c.id, e)))
                .collect()
        };
        let mut done = vec![];
        for (id, ep) in targets {
            let data = match reader.fetch(&ep, backup::MAX_BACKUP_FILE).await {
                Ok(Some(d)) => d,
                Ok(None) => { done.push(id); continue; }
                Err(e) => { tracing::warn!("couldn't read a friend's cloud file: {e}"); continue; }
            };
            done.push(id);
            let digest = *blake3::hash(&data).as_bytes();
            let (key, outer, tag) = {
                let st = self.st();
                let Some(c) = st.contacts.get(&id) else { continue };
                if c.their_digest == Some(digest) { continue; }
                let writer = !c.session.is_initiator(); // the writer is THEM
                (c.session.backup_key(writer), c.their_outer_key, c.outbox_tag(writer))
            };
            let frames = match outer {
                // Shared file: find my entry among everyone's.
                Some(ok) => backup::open_container(&ok, &data).and_then(|entries| {
                    entries.iter().filter_map(|e| postcard::from_bytes::<([u8; 16], Vec<u8>)>(e).ok())
                        .find(|(t, _)| *t == tag).and_then(|(_, inner)| backup::open_container(&key, &inner))
                }).or_else(|| backup::open_container(&ok, &data).map(|_| vec![])), // I'm not in it (yet): nothing for me
                None => backup::open_container(&key, &data),
            };
            // For the phone's background check: how big my entry is now (it compares against this).
            if let Some(ok) = outer {
                let nkey = backup::notify_key(&key);
                let ctr = backup::open_container(&ok, &data).and_then(|es| es.iter().find(|e| postcard::from_bytes::<([u8; 16], Vec<u8>)>(e).map_or(false, |(t, _)| t == tag)).map(|e| backup::read_trailer_full(&nkey, e).map(|x| x.0))).flatten();
                if let Some(ctr) = ctr { let mut st = self.st(); let mut m: HashMap<PublicId, u64> = st.ext7.get("bg_len").unwrap_or_default(); m.insert(id, ctr); st.ext7.set("bg_len", &m); }
            }
            let Some(frames) = frames else { continue };
            for f in frames { self.ingest(id, f); }
            if self.stopping() { return done; } // (some may not have been taken in: read it again next time)
            if let Some(c) = self.st().contacts.get_mut(&id) { c.their_digest = Some(digest); }
            self.save();
        }
        done
    }

    /// Open a frame that arrived without a stream (from a friend's backup).
    fn ingest(self: &Arc<Self>, id: PublicId, frame: Vec<u8>) {
        let _whole = self.taking_in.read().unwrap_or_else(|e| e.into_inner());
        if self.stopping() { return; }
        let res = {
            let mut st = self.st();
            match st.contacts.get(&id).map(|c| !c.blocked && c.accepted()) {
                Some(true) => match crate::devices::open_from(&mut st, id, &frame).0 {
                    Ok(p) if !crate::devices::device_allowed(&st, id, reaper_core::session::frame_device(&frame), &p) => return,
                    r => r,
                },
                _ => return,
            }
        };
        if let Ok(p) = res {
            self.save();
            // Only text, deletes and profile parts are ever published; ignore anything else defensively.
            if matches!(p, Payload::Text { .. } | Payload::Delete { .. } | Payload::Card { .. } | Payload::Avatar(_) | Payload::Banner(_) | Payload::Profile(_) | Payload::Pronouns(_) | Payload::Edit { .. } | Payload::Servers(_)) { self.on_payload(id, p); }
        }
    }
}

#[derive(Clone, Copy)]
enum PicKind { Avatar, Banner }

fn rank(s: MsgState) -> u8 { match s { MsgState::Queued => 0, MsgState::Sent => 1, MsgState::Delivered => 2, MsgState::Read => 3 } }

#[cfg(test)]
mod tests {
    #[test]
    fn mention_detection() {
        use super::mentions;
        assert!(mentions("hey @Ray look", "ray"));
        assert!(mentions("@ray", "Ray"));
        assert!(!mentions("hey @rayban", "ray"));
        assert!(mentions("@everyone party", "x"));
        assert!(!mentions("email me at a@b.c", "ray"));
    }
}
