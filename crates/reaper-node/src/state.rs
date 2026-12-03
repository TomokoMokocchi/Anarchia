//! Everything the node persists, plus the passphrase-encrypted file it lives in.
//! The identity secret and all sessions are in here, so the file is encrypted
//! (Argon2id -> XChaCha20-Poly1305), never written in the clear.
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{aead::{Aead, KeyInit}, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use reaper_core::attachments::AttachmentOffer;
use reaper_core::friend::Invite;
use reaper_core::identity::{Profile, PublicId};
use reaper_core::linkpreview::LinkPreview;
use reaper_core::mailbox::Endpoint;
use reaper_core::presence::Status;
use reaper_core::protocol::MsgId;
use reaper_core::session::Session;
use reaper_core::server::{ChannelId, ServerFile, ServerId};
use reaper_core::settings::Settings;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum MsgState {
    /// Sealed and waiting in the retry queue (peer offline / not yet connected).
    Queued,
    /// Written to a live Tor stream; peer hasn't confirmed yet.
    Sent,
    /// Peer's node opened it.
    Delivered,
    /// Peer's user has seen it.
    Read,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ChatMsg {
    pub id: MsgId,
    pub contact: PublicId,
    pub outgoing: bool,
    pub sent_at: u64,
    pub body: String,
    pub reply_to: Option<MsgId>,
    pub state: MsgState,
    /// Incoming only: has the local user seen it?
    pub seen: bool,
    pub attachments: Vec<ChatAttachment>,
    pub previews: Vec<LinkPreview>,
    /// Outgoing only: currently stored in my cloud backup for this friend.
    pub backed_up: bool,
    /// Incoming only: the text pings me (@my name, @everyone, @here).
    pub mentions_me: bool,
}

/// Where an attachment's bytes are on THIS computer.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum FileState {
    /// Mine: served from `path` (the original file; never copied) while I'm online.
    Local,
    /// Mine: the original file is gone or changed. Shown as missing on both sides.
    Missing,
    /// Theirs: not downloaded yet.
    Remote,
    /// Theirs: downloading now / paused part-way.
    Partial,
    /// Theirs: downloaded to `path`.
    Done,
    /// Theirs: the sender doesn't have it any more.
    Gone,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ChatAttachment {
    pub offer: AttachmentOffer,
    /// Sender: original path. Receiver: downloaded file.
    pub path: Option<PathBuf>,
    pub state: FileState,
    /// Lives in the image cache (pasted/received images) and is auto-deleted after the configured time.
    pub cached: bool,
}
impl ChatAttachment {
    pub fn is_image(&self) -> bool { self.offer.mime.starts_with("image/") }
    pub fn is_video(&self) -> bool { self.offer.mime.starts_with("video/") }
    /// The file is usable right now on this computer.
    pub fn available(&self) -> bool { matches!(self.state, FileState::Local | FileState::Done) && self.path.as_ref().map_or(false, |p| p.exists()) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum FriendState {
    Accepted,
    /// They used my friend string; I haven't accepted yet. Nothing but their name gets through.
    Incoming,
    /// I used their friend string; waiting for them to accept.
    Outgoing,
    /// They removed me as a friend (or declined). History stays readable; nothing can be sent.
    Removed,
}

/// A sealed frame waiting for the peer's `Wire::Ack`.
#[derive(Clone, Serialize, Deserialize)]
pub struct Queued {
    pub counter: u64,
    pub frame: Vec<u8>,
    pub msg_id: Option<MsgId>,
    pub queued_at: u64,
    /// Allowed into the cloud backup (text and deletes only; never attachments, receipts, previews...).
    pub backup: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Contact {
    pub id: PublicId,
    pub onion: String,
    pub profile: Profile,
    pub session: Session,
    pub nickname: Option<String>,
    pub verified: bool,
    pub blocked: bool,
    pub queue: Vec<Queued>,
    pub added_at: u64,
    // ---- cloud backup, MY side (independent of theirs) ----
    /// I keep undelivered text for this friend in my cloud storage.
    pub backup: bool,
    /// The read-only share I created and sent them.
    pub my_backup: Option<Endpoint>,
    /// Which queued frames the uploaded file currently holds (so unchanged state isn't re-uploaded).
    pub backup_digest: Option<[u8; 32]>,
    pub backup_error: Option<String>,
    // ---- cloud backup, THEIR side ----
    /// Their read-only share for me, if they turned it on.
    pub their_outbox: Option<Endpoint>,
    /// Hash of the last copy of their file I processed.
    pub their_digest: Option<[u8; 32]>,
    // ---- v2 ----
    pub request: FriendState,
    /// Muted DM: no unread highlight/badge or notification unless they ping me.
    pub muted: bool,
    /// Last message either way (sorts the DM list like Discord).
    pub last_activity: u64,
    /// Outer key for their shared outbox file (`Payload::SharedOutbox`). None = legacy per-friend file.
    pub their_outer_key: Option<[u8; 32]>,
}

impl Contact {
    pub fn new(id: PublicId, onion: String, name: &str, session: Session, added_at: u64) -> Contact {
        let name: String = name.trim().chars().take(64).collect();
        Contact {
            id, onion, session, added_at,
            profile: Profile { username: if name.is_empty() { "Unknown".into() } else { name }, ..Default::default() },
            nickname: None, verified: false, blocked: false, queue: vec![],
            backup: false, my_backup: None, backup_digest: None, backup_error: None, their_outbox: None, their_digest: None,
            request: FriendState::Accepted, muted: false, last_activity: added_at, their_outer_key: None,
        }
    }
    /// File name in my storage: random-looking, derived from the session, so it says nothing about either of us.
    pub fn backup_name(&self) -> String { self.session.outbox_id.chars().take(32).collect() }
    pub fn display_name(&self) -> String {
        self.nickname.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| self.profile.username.clone())
    }
    pub fn tag(&self) -> String { self.id.discriminator() }
    pub fn accepted(&self) -> bool { self.request == FriendState::Accepted }
    /// Tag that marks this friend's entry in my shared outbox file (only they and I can compute it).
    pub fn outbox_tag(&self, writer_is_initiator: bool) -> [u8; 16] {
        let k = self.session.backup_key(writer_is_initiator);
        let h = blake3::keyed_hash(&k, b"reaper/shared-outbox/tag");
        h.as_bytes()[..16].try_into().unwrap()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PendingInvite { pub invite: Invite, pub secret: [u8; 32], pub reusable: bool }

/// A server I'm in.
#[derive(Clone, Serialize, Deserialize)]
pub struct ServerState {
    pub file: ServerFile,
    pub muted: bool,
    /// Newest message time I've seen per channel.
    pub last_read: HashMap<ChannelId, u64>,
    /// Per member: newest message time they've confirmed having from me (anti-entropy sync).
    pub synced: HashMap<PublicId, u64>,
    /// Messages I mention-pinged in and haven't opened yet.
    pub mentions: Vec<[u8; 16]>,
    /// I left on purpose (don't auto-rejoin).
    pub left: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct State {
    pub identity_secret: [u8; 32],
    pub profile: Profile,
    pub settings: Settings,
    pub contacts: HashMap<PublicId, Contact>,
    pub pending_invites: Vec<PendingInvite>,
    pub messages: Vec<ChatMsg>,
    /// Linked cloud account (tokens), if any. Lives only inside this encrypted file.
    pub cloud: Option<crate::backup::CloudLink>,
    // ---- v2 ----
    pub servers: Vec<ServerState>,
    /// Outer key of my single shared outbox file (friends I back up for get it over E2E).
    pub outbox_key: [u8; 32],
    /// The shared outbox file's share link (same for every friend).
    pub outbox_ep: Option<Endpoint>,
    /// My Tor address last time I ran. If it changes (new device), friends and servers are told.
    pub my_onion: String,
    /// v3 additions. NOT part of the v2 layout above: saved right after it (see `Ext`).
    #[serde(skip)]
    pub ext: Ext,
    /// Added after `Ext` (saved right after it).
    #[serde(skip)]
    pub ext4: Ext4,
    /// Added after `Ext4`.
    #[serde(skip)]
    pub ext5: Ext5,
    /// Added after `Ext5`.
    #[serde(skip)]
    pub ext6: Ext6,
    /// Added after `Ext6`: the open-ended section (key -> value).
    #[serde(skip)]
    pub ext7: Ext7,
}

/// Something for my inbox: a reply in a thread I started or wrote in, or a message that pings me.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct InboxItem {
    pub server: ServerId,
    pub channel: ChannelId,
    pub msg: [u8; 16],
    pub author: PublicId,
    pub name: String,
    pub snippet: String,
    pub at: u64,
    pub ping: bool,
    pub read: bool,
}

/// Fifth and last appended section: named values (key -> postcard bytes). New settings go here
/// under a new key, so the file layout never has to change again.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Ext7 { pub kv: HashMap<String, Vec<u8>> }
impl Ext7 {
    pub fn get<T: serde::de::DeserializeOwned>(&self, k: &str) -> Option<T> { self.kv.get(k).and_then(|b| postcard::from_bytes(b).ok()) }
    pub fn set<T: Serialize>(&mut self, k: &str, v: &T) { if let Ok(b) = postcard::to_allocvec(v) { self.kv.insert(k.to_string(), b); } }
}

/// Fourth appended section: server roles/categories, attachments and transfer speed limits.
/// FROZEN: never add, remove or reorder fields (a reader can't skip a missing field, so an older
/// file would fail to load and this whole section would be lost). New things go in `Ext7`.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Ext6 {
    /// Each server's layout (roles, categories...). Filled from `ServerFile::layout` when saving.
    pub layouts: HashMap<ServerId, reaper_core::server::Layout>,
    /// Attachment speed limits in KB/s (0 = unlimited).
    pub up_kbps: u32,
    pub down_kbps: u32,
    /// Server attachments I posted that stay on this device: id -> (server, file, attachment).
    pub local_atts: HashMap<[u8; 16], (ServerId, std::path::PathBuf, reaper_core::server::ServerAtt)>,
    /// Server attachments I downloaded: id -> where.
    pub got_atts: HashMap<[u8; 16], std::path::PathBuf>,
    /// Last choice for posting files in servers: through my cloud (true) or from this device.
    pub attach_cloud: Option<bool>,
    /// Leave notices (where my member file is) as comments on community bulletins (Google Drive;
    /// shows my Google account name to the owner). None = on.
    pub drive_notices: Option<bool>,
    /// When I last changed my profile picture (versions it for server members).
    pub my_pic_at: u64,
    /// Keys of key-locked threads I've unlocked: thread (starter id) -> key.
    pub thread_keys: HashMap<[u8; 16], [u8; 32]>,
    /// DM messages that were edited (mine or theirs).
    pub edited: std::collections::HashSet<[u8; 16]>,
    /// My name / picture just for one server (else my usual ones). Picture: (when set, bytes).
    pub server_names: HashMap<ServerId, String>,
    pub server_pics: HashMap<ServerId, (u64, Vec<u8>)>,
    /// Thread starters I list in my member file for members who have no cloud file: server -> ids.
    pub relayed: HashMap<ServerId, Vec<[u8; 16]>>,
    /// Communities whose bulletin I may comment on (I gave the app access to it with Google's picker).
    pub notice_ok: std::collections::HashSet<ServerId>,
}

/// Second appended section (after `Ext`). Same rule: never change it, append another one.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Ext4 {
    /// Friends I switched cloud backup OFF for myself: "back up automatically" leaves them alone.
    pub backup_opt_out: std::collections::HashSet<PublicId>,
}

/// Third appended section: community servers and server-member cloud sharing.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Ext5 {
    /// Read the ping mailboxes of server members (None = on).
    pub member_cloud_check: Option<bool>,
    /// Keep a ping mailbox in my cloud for server members I can't reach (None = on, once a cloud account is linked).
    pub member_cloud_share: Option<bool>,
    /// Known ping mailboxes per server (from the owner's bulletin; the owner collects them).
    pub mailboxes: HashMap<ServerId, Vec<reaper_core::server::MailboxLink>>,
    /// My own mailbox per server: its link once shared, and the sealed pings in it (time, entry).
    pub my_mailbox: HashMap<ServerId, (Option<Endpoint>, Vec<(u64, Vec<u8>)>)>,
}
impl Ext5 {
    pub fn check(&self) -> bool { self.member_cloud_check.unwrap_or(true) }
    pub fn share(&self) -> bool { self.member_cloud_share.unwrap_or(true) }
}

/// The appended sections (`Ext`, `Ext4`, `Ext5`) as bytes, written after the v2 `State`.
pub fn encode_ext(st: &State) -> Result<Vec<u8>, postcard::Error> {
    let mut b = postcard::to_allocvec(&st.ext)?;
    b.extend(postcard::to_allocvec(&st.ext4)?);
    b.extend(postcard::to_allocvec(&st.ext5)?);
    let mut e6 = st.ext6.clone();
    e6.layouts = st.servers.iter().filter_map(|s| s.file.layout.clone().map(|l| (s.file.id(), l))).collect();
    b.extend(postcard::to_allocvec(&e6)?);
    b.extend(postcard::to_allocvec(&st.ext7)?);
    Ok(b)
}
/// Read the appended sections; anything missing (an older file) stays at its default.
pub fn decode_ext(st: &mut State, rest: &[u8]) {
    st.ext = Ext::default();
    st.ext4 = Ext4::default();
    st.ext5 = Ext5::default();
    st.ext6 = Ext6::default();
    st.ext7 = Ext7::default();
    if rest.is_empty() { return; }
    let Ok((ext, rest)) = postcard::take_from_bytes::<Ext>(rest) else { return };
    st.ext = ext;
    let Ok((e4, rest)) = postcard::take_from_bytes::<Ext4>(rest) else { return };
    st.ext4 = e4;
    let Ok((e5, rest)) = postcard::take_from_bytes::<Ext5>(rest) else { return };
    st.ext5 = e5;
    let Ok((e6, rest)) = postcard::take_from_bytes::<Ext6>(rest) else { return };
    for s in st.servers.iter_mut() { s.file.layout = e6.layouts.get(&s.file.id()).cloned(); }
    st.ext6 = e6;
    if let Ok(e7) = postcard::from_bytes::<Ext7>(rest) { st.ext7 = e7; }
    // Once: the image cache used to be cleared after 30 days by default. Nothing in the local
    // cache is deleted unless the user turns that on, so the old default goes back to "never".
    if st.ext7.get::<bool>("cache_kept") != Some(true) {
        if st.settings.image_cache_days == Some(30) { st.settings.image_cache_days = None; }
        st.ext7.set("cache_kept", &true);
    }
}

#[cfg(test)]
mod layout_guard {
    /// `Ext6` is frozen (see its doc). If this fails, a field was added/removed: put it in `Ext7`.
    #[test]
    fn ext6_layout_is_frozen() {
        let b = postcard::to_allocvec(&super::Ext6::default()).unwrap();
        assert_eq!(b.len(), EXT6_DEFAULT_LEN, "Ext6 changed: old account files would lose this section");
    }
    const EXT6_DEFAULT_LEN: usize = 14;
}

/// Everything added after the v2 file layout. It's written AFTER the v2 `State` in the same
/// encrypted file. postcard ignores trailing bytes, so older builds still open the file (they just
/// don't see this part). Never change the fields of this struct: add a new struct and append it
/// after this one, the same way.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Ext {
    /// My status text and name style (my name, about me and pictures are in `State::profile`).
    pub my_card: reaper_core::protocol::CardInfo,
    /// Friends' status text and name style.
    pub cards: HashMap<PublicId, reaper_core::protocol::CardInfo>,
    /// Details of the friend strings I made (matched to `pending_invites` by their one-time key).
    pub invites: Vec<InviteInfo>,
    /// "Back up for new friends automatically". None = on (the default).
    pub auto_backup_new: Option<bool>,
    /// Incoming messages I deleted on purpose (by hand or auto-delete), so catch-up sync doesn't bring them back.
    pub tombstones: HashMap<PublicId, Vec<(MsgId, u64)>>,
    /// When a friend removed me (shown in the chat so a surprise removal can be checked).
    pub removed_at: HashMap<PublicId, u64>,
    /// Server key rotation: current epoch and older keys (still accepted from members who haven't updated yet).
    pub server_keys: HashMap<ServerId, ServerKeys>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
pub struct ServerKeys {
    /// How many times the key was rotated.
    pub epoch: u64,
    /// Earlier keys (only used to read a rotation sent by someone who hasn't switched yet).
    pub old: Vec<[u8; 32]>,
    /// The owner's bulletin file: (where, key that opens it, owner's signature over both).
    pub bulletin: Option<(Endpoint, [u8; 32], Vec<u8>)>,
    /// The newest rotation (owner keeps it so it goes into the bulletin).
    pub rekey: Option<reaper_core::server::Rekey>,
}

/// A friend string I made.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct InviteInfo {
    /// The invite's one-time public key (identifies it in `pending_invites`).
    pub key: [u8; 32],
    /// The friend string itself, so a permanent one can be shown again.
    pub code: String,
    pub label: String,
    pub created: u64,
    pub permanent: bool,
    pub uses: u32,
}

impl Ext {
    pub fn auto_backup(&self) -> bool { self.auto_backup_new.unwrap_or(true) }
}

fn rand32() -> [u8; 32] { let mut k = [0u8; 32]; OsRng.fill_bytes(&mut k); k }

impl State {
    pub fn fresh(username: &str, base: PathBuf) -> State {
        let id = reaper_core::identity::Identity::generate();
        State {
            identity_secret: id.secret_bytes(),
            profile: Profile { username: username.into(), ..Default::default() },
            settings: Settings::defaults(base),
            contacts: HashMap::new(),
            pending_invites: vec![],
            messages: vec![],
            cloud: None,
            servers: vec![],
            outbox_key: rand32(),
            outbox_ep: None,
            my_onion: String::new(),
            ext: Ext::default(),
            ext4: Ext4::default(),
            ext5: Ext5::default(),
            ext6: Ext6::default(),
            ext7: Ext7::default(),
        }
    }
}

/// A live view of a contact for the UI (no secrets).
#[derive(Clone, Debug)]
pub struct ContactView {
    pub id: PublicId,
    /// The conversation was deleted and nothing new has happened with them since: not in the DM list.
    pub hidden: bool,
    pub name: String,
    pub tag: String,
    pub bio: String,
    pub status: Status,
    pub online: bool,
    pub blocked: bool,
    pub verified: bool,
    pub unread: usize,
    pub queued: usize,
    /// I back up undelivered text for them.
    pub backup_mine: bool,
    /// They back up undelivered text for me (I can read their share).
    pub backup_theirs: bool,
    pub backup_error: Option<String>,
    pub request: FriendState,
    pub muted: bool,
    /// Unseen messages that ping me (shown even when muted).
    pub mentions: usize,
    pub last_activity: u64,
    pub activity: Option<reaper_core::protocol::Activity>,
    // ---- v3 ----
    pub card: reaper_core::protocol::CardInfo,
    /// Changes whenever their picture/banner changes (fetch the bytes with `Node::picture`).
    pub avatar_key: Option<u64>,
    pub banner_key: Option<u64>,
    /// When they removed me (if they did).
    pub removed_at: Option<u64>,
    /// Auto-delete for this conversation: None = use the global default, Some(None) = keep forever, Some(Some(days)).
    pub retention: Option<Option<u32>>,
}

/// A live view of a server for the UI.
#[derive(Clone, Debug)]
pub struct ServerView {
    pub id: ServerId,
    pub name: String,
    pub icon: Option<Vec<u8>>,
    pub owner: PublicId,
    pub members: Vec<(reaper_core::server::Member, bool)>,
    pub channels: Vec<(reaper_core::server::Channel, usize)>,
    pub muted: bool,
    pub unread: usize,
    pub mentions: usize,
    pub banned: Vec<PublicId>,
    /// A group DM (lives in the DM list), not a server.
    pub is_group: bool,
    /// Newest message (sorts groups among DMs).
    pub last_activity: u64,
    /// Roles, categories, moderator channels and bans.
    pub layout: reaper_core::server::Layout,
    /// My permission bits (`perm::*`).
    pub my_perms: u32,
    pub is_community: bool,
    /// Anarchy server: its member limit (0 = none). No roles, moderation or settings there.
    pub anarchy: Option<u32>,
    /// The member limit this server carries in its id, host or anarchy (0 = none); None for a plain
    /// server (the default cap) or a community. For display only — `anarchy` still gates behavior.
    pub member_limit: Option<u32>,
}

// ---------------- encrypted file ----------------

const MAGIC_V1: &[u8; 5] = b"RPRV1";
const MAGIC_V2: &[u8; 5] = b"RPRV2";
/// v3: same contents as v2, deflate-compressed before encryption (repeated messages and history
/// shrink a lot). Builds older than v3 can't open it; the first v3 save keeps a `.v2-backup`.
const MAGIC: &[u8; 5] = b"RPRV3";

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("wrong passphrase or corrupted data file")]
    BadPassphrase,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("data file is damaged: {0}")]
    Corrupt(String),
}

pub struct Vault { path: PathBuf, salt: [u8; 16], key: [u8; 32], destroyed: bool }

pub(crate) fn derive(pass: &str, salt: &[u8]) -> [u8; 32] {
    // 64 MiB, 3 passes: ~0.3 s on a laptop, paid once per unlock (not per save).
    let params = Params::new(64 * 1024, 3, 1, Some(32)).expect("argon2 params");
    let mut k = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into(pass.as_bytes(), salt, &mut k).expect("argon2");
    k
}

/// The vault's file in `dir`. It used to be `reaper.vault` (from when the app was called Reaper):
/// an old one (and its backups) is renamed the first time this is asked.
pub fn vault_path(dir: &Path) -> std::path::PathBuf {
    let new = dir.join("anarchia.vault");
    let old = dir.join("reaper.vault");
    if !new.exists() && old.exists() && std::fs::rename(&old, &new).is_ok() {
        for ext in ["v1-backup", "v2-backup"] {
            let (o, n) = (dir.join(format!("reaper.vault.{ext}")), dir.join(format!("anarchia.vault.{ext}")));
            if o.exists() && !n.exists() { let _ = std::fs::rename(o, n); }
        }
    }
    if new.exists() { new } else if old.exists() { old } else { new }
}
pub fn vault_exists(dir: &Path) -> bool { vault_path(dir).exists() }

impl Vault {
    /// Open (or prepare to create) the vault. `Ok((vault, None))` = first run.
    pub fn open(dir: &Path, pass: &str) -> Result<(Vault, Option<State>), VaultError> {
        std::fs::create_dir_all(dir)?;
        let path = vault_path(dir);
        if !path.exists() {
            let mut salt = [0u8; 16];
            OsRng.fill_bytes(&mut salt);
            return Ok((Vault { key: derive(pass, &salt), salt, path, destroyed: false }, None));
        }
        let raw = std::fs::read(&path)?;
        let v1 = raw.len() >= 5 && &raw[..5] == MAGIC_V1;
        let v2 = raw.len() >= 5 && &raw[..5] == MAGIC_V2;
        if raw.len() < 5 + 16 + 24 + 16 || !(v1 || v2 || &raw[..5] == MAGIC) { return Err(VaultError::Corrupt("bad header".into())); }
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&raw[5..21]);
        let key = derive(pass, &salt);
        let pt = XChaCha20Poly1305::new((&key).into())
            .decrypt(XNonce::from_slice(&raw[21..45]), &raw[45..])
            .map_err(|_| VaultError::BadPassphrase)?;
        let pt = if v1 || v2 { pt } else {
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&pt, 2 << 30).map_err(|e| VaultError::Corrupt(format!("decompress: {e:?}")))?
        };
        if v2 { let b = path.with_extension("vault.v2-backup"); if !b.exists() { let _ = std::fs::copy(&path, b); } }
        let st: State = if v1 {
            // Older data file: read the v1 layout, convert, and keep a copy of the original next to it.
            let old: crate::legacy::StateV1 = postcard::from_bytes(&pt).map_err(|e| VaultError::Corrupt(e.to_string()))?;
            let _ = std::fs::copy(&path, path.with_extension("vault.v1-backup"));
            old.migrate()
        } else {
            // v2 layout, then (v3+) the `Ext` section. A file from an older build simply has no Ext.
            let (mut st, rest): (State, &[u8]) = postcard::take_from_bytes(&pt).map_err(|e| VaultError::Corrupt(e.to_string()))?;
            decode_ext(&mut st, rest);
            st
        };
        let vault = Vault { path, salt, key, destroyed: false };
        if v1 || v2 { vault.save(&st)?; }
        Ok((vault, Some(st)))
    }

    /// Does `pass` unlock this vault? (Re-derives with the stored salt; constant-time compare.)
    pub fn check(&self, pass: &str) -> bool {
        let k = derive(pass, &self.salt);
        k.iter().zip(self.key.iter()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
    }

    /// Re-encrypt under a new passphrase (fresh salt). Only works with the current passphrase.
    pub fn change_passphrase(&mut self, st: &State, old: &str, new: &str) -> Result<(), VaultError> {
        if !self.check(old) { return Err(VaultError::BadPassphrase); }
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let (old_salt, old_key) = (self.salt, self.key);
        self.salt = salt;
        self.key = derive(new, &salt);
        if let Err(e) = self.save(st) { self.salt = old_salt; self.key = old_key; return Err(e); }
        // Old-format copies are encrypted with the OLD passphrase: don't leave them around.
        let _ = std::fs::remove_file(self.path.with_extension("vault.v1-backup"));
        let _ = std::fs::remove_file(self.path.with_extension("vault.v2-backup"));
        Ok(())
    }

    /// Remove the data file for good (account moved to another device). Later saves do nothing.
    pub fn destroy(&mut self) -> Result<(), VaultError> {
        self.destroyed = true;
        if self.path.exists() {
            // Overwrite before unlinking so the old ciphertext isn't trivially recoverable.
            let len = std::fs::metadata(&self.path)?.len() as usize;
            let mut junk = vec![0u8; len];
            OsRng.fill_bytes(&mut junk);
            std::fs::write(&self.path, junk)?;
            std::fs::remove_file(&self.path)?;
        }
        let _ = std::fs::remove_file(self.path.with_extension("vault.v1-backup"));
        let _ = std::fs::remove_file(self.path.with_extension("vault.v2-backup"));
        Ok(())
    }
    pub fn path(&self) -> &Path { &self.path }

    /// Atomic write (temp file + rename) with a fresh nonce every time.
    pub fn save(&self, st: &State) -> Result<(), VaultError> { self.write_plain(&Vault::encode(st)?) }

    /// The file's contents before compression/encryption. Fast (no crypto), so it can be taken
    /// while holding the state lock; `write_plain` does the slow part without it.
    pub fn encode(st: &State) -> Result<Vec<u8>, VaultError> {
        let mut pt = postcard::to_allocvec(st).map_err(|e| VaultError::Corrupt(e.to_string()))?;
        pt.extend(encode_ext(st).map_err(|e| VaultError::Corrupt(e.to_string()))?);
        Ok(pt)
    }

    /// Compress, encrypt and write `encode`d contents. Does nothing once the file was destroyed.
    pub fn write_plain(&self, pt: &[u8]) -> Result<(), VaultError> {
        if self.destroyed { return Ok(()); }
        let pt = miniz_oxide::deflate::compress_to_vec_zlib(pt, 6);
        let mut nonce = [0u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let ct = XChaCha20Poly1305::new((&self.key).into()).encrypt(XNonce::from_slice(&nonce), pt.as_ref()).map_err(|_| VaultError::Corrupt("encrypt".into()))?;
        let mut out = Vec::with_capacity(45 + ct.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, out)?;
        // Antivirus scanners briefly lock freshly written files on Windows: retry the swap.
        let mut tries = 0;
        loop {
            match std::fs::rename(&tmp, &self.path) {
                Ok(()) => return Ok(()),
                Err(e) if tries < 20 => { tries += 1; let _ = e; std::thread::sleep(std::time::Duration::from_millis(50)); }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Test helper: write a data file in the v1 format.
#[cfg(test)]
pub(crate) fn write_v1_for_test(dir: &Path, pass: &str, plain: &[u8]) {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let key = derive(pass, &salt);
    let nonce = [3u8; 24];
    let ct = XChaCha20Poly1305::new((&key).into()).encrypt(XNonce::from_slice(&nonce), plain).unwrap();
    std::fs::write(dir.join("reaper.vault"), [&MAGIC_V1[..], &salt, &nonce, &ct].concat()).unwrap();
}

/// Cheap identity of an image, so the UI only reloads a picture when it changed.
pub fn image_key(b: &[u8]) -> u64 { u64::from_le_bytes(blake3::hash(b).as_bytes()[..8].try_into().unwrap()) }
