//! Multi-device: one account on several devices at once (see docs/multi-device.md).
//!
//! - Each device has a number (the original is 0) and its own Tor address. Sessions give every
//!   device its own send chain (`Session::seal_as` / `open_any`), so devices never share a counter.
//! - The account's devices are listed in `my_devices` and sent to friends (`Payload::Devices`):
//!   they reach me through whichever device answers.
//! - My devices ("siblings") keep each other up to date over Tor, sealed with the account's sibling
//!   key: new friends (with their session), friend-request changes, DMs, my profile, the device list.
//!   What each sibling already has is tracked, so every change gets there whatever code path made it.
use crate::backup::{BackupError, BackupStore};
use crate::node::{now, Conn, Event, Inner, Kind, Node, NodeError};
use crate::state::{ChatMsg, Contact, FriendState, PendingInvite, ServerKeys, ServerState, State};
use reaper_core::server::{Layout, ServerFile, ServerId, ServerMsg};
use crate::transport::{read_wire, write_wire};
use async_trait::async_trait;
use chacha20poly1305::aead::{Aead, KeyInit, Payload as AeadPayload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use reaper_core::identity::{Profile, PublicId};
use reaper_core::mailbox::Endpoint;
use reaper_core::protocol::{Payload, Wire};
use reaper_core::session::DevChains;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::timeout;

const MY_DEV: &str = "my_dev";
const SIB_KEY: &str = "sib_key";
const MY_DEVICES: &str = "my_devices";
const SIB_Q: &str = "sib_q";
const SIB_SEQ: &str = "sib_seq";
/// The sibling key before the last rotation (unlinking a device), and until when it's accepted.
const SIB_KEY_OLD: &str = "sib_key_old";
/// Device 0 keeps the other devices' undelivered texts for the cloud outbox: "relay:<friend>".
fn relay_key(id: &PublicId) -> String { format!("relay:{}", hex(id)) }
const SIB_EVERY_SECS: u64 = 10;
/// In a bundle for a new device: the main address's key files (written before Tor starts there).
pub(crate) const MAIN_KEY_FILES: &str = "main_key_files";
/// Most devices one account can have.
pub const MAX_DEVICES: usize = 8;
/// The ONE everyone-readable object in my own cloud holding my latest profile (name/bio/pronouns/
/// avatar/banner + version). Single source of truth: my friends read it from here, and my own
/// newly-logged-in devices read it from here too — no second, owner-only copy. Sealed with a key
/// derived from my identity secret, which I hand my friends so they can open it.
pub(crate) const PROFILE_CLOUD_FILE: &str = "beac0ff1ce00";

/// A second everyone-readable object in my cloud, holding my SIGNED member profile bundle (my
/// `MemberCard` + default `MemberPic`). Server members who aren't my friends read it from here so
/// they can get my latest pfp/banner/bio while I'm offline; the parts are signed, so they flow
/// through the ordinary member-card/pic paths. Sealed with the same public-profile key.
pub(crate) const MEMBER_CLOUD_FILE: &str = "beefca5dca5d";

/// My whole identity profile in one versioned object: name/bio/avatar/banner, pronouns and card
/// styling, with a monotonic `at`. Lets a stale device adopt a newer profile while an older copy can
/// never clobber a newer one — both over Tor (`SibMsg::ProfileAt`) and through the cloud.
#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct ProfileSnapshot {
    pub profile: Profile,
    pub pronouns: String,
    pub card: reaper_core::protocol::CardInfo,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct DeviceList { pub ver: u64, pub devs: Vec<DeviceEntry> }
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DeviceEntry {
    pub dev: u32,
    /// Its Tor address ("" until the device has started once).
    pub onion: String,
    pub name: String,
    pub added: u64,
}

/// What one of my devices sends another.
#[derive(Serialize, Deserialize)]
enum SibMsg {
    Devices(DeviceList),
    /// A friend the other device doesn't have yet (with the session, so it can talk to them).
    Contact(Box<Contact>, DevChains),
    /// A friend request accepted, removed, ...
    Request { id: PublicId, state: FriendState },
    Dm(Box<ChatMsg>),
    /// A DM with `contact` (0) was deleted (id 1): remove it and tombstone it, so a stale device
    /// catching up drops its copy instead of re-adding the message.
    DeleteDm(PublicId, [u8; 16]),
    Profile(Box<Profile>),
    /// My profile, versioned (name/bio/avatar/banner + pronouns + card): adopted only if newer, so a
    /// stale device can't clobber a fresher profile. Supersedes `Profile`.
    ProfileAt(Box<ProfileSnapshot>),
    /// A friend's profile (pfp/banner/name/bio + their card styling + pronouns) changed on one of my
    /// devices: carry it to my others, so a friend's new picture reaches all my devices, not just the
    /// one that received it.
    ContactProfile { id: PublicId, profile: Box<Profile>, card: Option<reaper_core::protocol::CardInfo>, pronouns: String },
    /// A server (new to the other device, or its settings/members/key changed). Messages separately.
    Server { file: Box<ServerFile>, layout: Option<Layout>, keys: Option<ServerKeys>, left: bool, muted: bool },
    ServerMsgs { id: ServerId, msgs: Vec<ServerMsg> },
    /// I left (and forgot) this server.
    LeftServer(ServerId),
    /// A device was unlinked: this is the account's new sibling key (sent with the old one).
    NewKey([u8; 32]),
    /// My undelivered texts for a friend, for the device that writes the cloud outbox (replaces
    /// what I sent before): (counter, frame, queued at).
    Relay { friend: PublicId, frames: Vec<(u64, Vec<u8>, u64)> },
    /// A friend is calling me on this device: ring there too. `caller_dev`: their device's address.
    Ring { peer: PublicId, call_id: [u8; 16], caller_dev: Option<String> },
    /// Answered or declined on one of my devices: stop ringing.
    RingStop([u8; 16]),
    /// A GIF in my library (queued as just this; the file is read and sent in parts when delivered).
    GifRef(crate::gifs::GifEntry),
    /// One part of a GIF's file (the last part gets the acknowledgement).
    GifPart { entry: crate::gifs::GifEntry, index: u32, total: u32, data: Vec<u8> },
    GifGone([u8; 32]),
    /// Friend codes I made (any of my devices may get the request: the main address is shared).
    InvitesAdd(Vec<PendingInvite>),
    /// Friend codes revoked or used up.
    InvitesGone(Vec<[u8; 32]>),
    /// "I'm still here" (every few minutes): which of my devices are alive decides who writes the cloud.
    Alive(u64),
    /// My settings (the ones that aren't about this device: folders, audio devices, status stay).
    /// (When it was changed: the newest change wins.)
    Settings(Box<reaper_core::settings::Settings>, u64),
    /// My pinned channels and threads (the whole list; when it changed: the newest wins).
    Pins(Vec<crate::pins::Pin>, u64),
    /// One part of a queued item too big for one frame (e.g. my profile with both a picture and a
    /// banner): parts share the item's `seq`, and the item is used once all have arrived.
    Part { index: u32, total: u32, data: Vec<u8> },
    /// A server's imported history (signed by its owner); its pages are asked for when needed.
    History(Box<reaper_core::history::HistoryHead>),
    HistoryAsk { id: ServerId, want: Vec<reaper_core::history::BlobId> },
    HistoryBlobs { id: ServerId, blobs: Vec<Vec<u8>> },
}
const GIF_PART: usize = 512 * 1024;
/// Queued items bigger than this go in `SibMsg::Part`s (a frame holds at most 1 MB).
const SIB_PART: usize = 600 * 1024;
/// Parts received so far, per (data folder, device, seq): several nodes can share a process (tests).
fn sib_parts() -> &'static Mutex<HashMap<(std::path::PathBuf, u32, u64), Vec<Option<Vec<u8>>>>> {
    static P: std::sync::OnceLock<Mutex<HashMap<(std::path::PathBuf, u32, u64), Vec<Option<Vec<u8>>>>>> = std::sync::OnceLock::new();
    P.get_or_init(Default::default)
}
/// Undelivered texts other devices left with me for the cloud outbox, per device.
pub(crate) type Relayed = HashMap<u32, Vec<(u64, Vec<u8>, u64)>>;

#[derive(Clone, Serialize, Deserialize)]
struct SibQueued { seq: u64, to: u32, data: Vec<u8>, old_key: bool }

/// What a sibling already has from me.
#[derive(Clone, Serialize, Deserialize, Default)]
struct SibSync {
    contacts: HashMap<PublicId, FriendState>, msgs: HashSet<[u8; 16]>, profile: [u8; 32],
    servers: HashMap<ServerId, [u8; 32]>, srv_msgs: HashSet<[u8; 16]>,
    relay: HashMap<PublicId, [u8; 32]>,
    gifs: HashSet<[u8; 32]>,
    invites: HashSet<[u8; 32]>,
    /// Deleted-DM ids (tombstones) this sibling has already been told about.
    #[serde(default)]
    tombs: HashSet<[u8; 16]>,
    /// Per-contact profile digest (pfp/banner/name/bio + card + pronouns) this sibling has, so a
    /// friend's profile *change* reaches it, not just the friend's first appearance.
    #[serde(default)]
    cprof: HashMap<PublicId, [u8; 32]>,
}
/// My settings without what's per device (folders, audio devices, status): what my devices share.
pub(crate) fn settings_digest(s: &reaper_core::settings::Settings) -> [u8; 32] {
    let mut c = s.clone();
    c.data_dir = Default::default(); c.attachments_dir = Default::default();
    c.voice.input_device = None; c.voice.output_device = None;
    c.status = reaper_core::presence::Status::Online;
    *blake3::hash(&postcard::to_allocvec(&c).unwrap_or_default()).as_bytes()
}
/// Everything about a server except its messages (changes when members, settings or the key do).
fn server_digest(s: &ServerState, keys: Option<&ServerKeys>) -> [u8; 32] {
    let k = keys.map(|k| (k.epoch, k.bulletin.as_ref().map(|b| b.1)));
    let b = postcard::to_allocvec(&(&s.file.key, &s.file.meta, &s.file.tickets, &s.file.layout, k, s.left)).unwrap_or_default();
    *blake3::hash(&b).as_bytes()
}

fn hex(id: &PublicId) -> String { id.0.iter().map(|b| format!("{b:02x}")).collect() }
fn chains_key(id: &PublicId) -> String { format!("chains:{}", hex(id)) }
fn cdevs_key(id: &PublicId) -> String { format!("cdevs:{}", hex(id)) }
fn sync_key(dev: u32) -> String { format!("sib_sync:{dev}") }
fn profile_digest(p: &Profile) -> [u8; 32] { *blake3::hash(&postcard::to_allocvec(p).unwrap_or_default()).as_bytes() }

/// Everything `st` has, as a sibling would have it right after linking.
fn snapshot(st: &State) -> SibSync {
    let fpron: HashMap<PublicId, String> = st.ext7.get("fpronouns").unwrap_or_default();
    SibSync {
        contacts: st.contacts.values().map(|c| (c.id, c.request)).collect(),
        msgs: st.messages.iter().map(|m| m.id).collect(),
        profile: profile_digest(&st.profile),
        servers: st.servers.iter().map(|s| (s.file.id(), server_digest(s, st.ext.server_keys.get(&s.file.id())))).collect(),
        srv_msgs: st.servers.iter().flat_map(|s| s.file.messages.iter().map(|m| m.id)).collect(),
        relay: HashMap::new(),
        gifs: HashSet::new(),
        invites: st.pending_invites.iter().map(|p| p.invite.invite_x25519).collect(),
        // A freshly linked device gets a full snapshot that already excludes deleted DMs, so it needs
        // no DeleteDm for deletes that happened before it existed.
        tombs: st.ext.tombstones.values().flat_map(|v| v.iter().map(|(id, _)| *id)).collect(),
        // It also got every contact's profile/card/pronouns in the link bundle, so seed the digests.
        cprof: st.contacts.values().map(|c| {
            let card = st.ext.cards.get(&c.id).cloned();
            let pron = fpron.get(&c.id).cloned().unwrap_or_default();
            (c.id, *blake3::hash(&postcard::to_allocvec(&(&c.profile, &card, &pron)).unwrap_or_default()).as_bytes())
        }).collect(),
    }
}

// ---------------- sealing with per-device chains ----------------

/// My device number (0 = the account's original device).
pub(crate) fn my_dev(st: &State) -> u32 { st.ext7.get::<u32>(MY_DEV).unwrap_or(0) }

/// Seal a payload for friend `id` as this device.
pub(crate) fn seal_to(st: &mut State, id: PublicId, p: &Payload) -> Result<Vec<u8>, NodeError> {
    let dev = my_dev(st);
    let key = chains_key(&id);
    let mut ch: DevChains = if dev == 0 { DevChains::default() } else { st.ext7.get(&key).unwrap_or_default() };
    let c = st.contacts.get_mut(&id).ok_or(NodeError::NoSuchContact)?;
    let f = c.session.seal_as(&mut ch, dev, p, usize::MAX)?;
    if dev != 0 { st.ext7.set(&key, &ch); }
    Ok(f)
}
/// Open a frame from any of friend `id`'s devices. Returns the payload and whether it was a duplicate.
pub(crate) fn open_from(st: &mut State, id: PublicId, frame: &[u8]) -> (Result<Payload, reaper_core::Error>, bool) {
    let key = chains_key(&id);
    let dev = reaper_core::session::frame_device(frame);
    let n = reaper_core::session::frame_counter(frame).unwrap_or(0);
    let mut ch: DevChains = if dev == 0 { DevChains::default() } else { st.ext7.get(&key).unwrap_or_default() };
    let Some(c) = st.contacts.get_mut(&id) else { return (Err(reaper_core::Error::Crypto), false) };
    let r = c.session.open_any(&mut ch, frame);
    let dup = matches!(r, Err(reaper_core::Error::Replay)) && n < c.session.recv_position_of(&ch, dev);
    if dev != 0 && r.is_ok() { st.ext7.set(&key, &ch); }
    (r, dup)
}

/// May this frame from friend `id`'s device `dev` be used? Once they've told me their devices, only
/// frames from those (an unlinked device is refused). Their device list itself always gets through
/// (a newly linked device announces itself with it).
pub(crate) fn device_allowed(st: &State, id: PublicId, dev: u32, p: &Payload) -> bool {
    if matches!(p, Payload::Devices { .. }) { return true; }
    // Only devices they removed from their list (unlinked). One I haven't heard of yet may have just
    // signed in: its device list is on the way.
    !st.ext7.get::<HashSet<u32>>(&gone_key(&id)).map_or(false, |g| g.contains(&dev))
}
fn gone_key(id: &PublicId) -> String { format!("cgone:{}", hex(id)) }
/// Undelivered texts my other devices left with me for friend `id` (device 0 only).
pub(crate) fn relayed_frames(st: &State, id: &PublicId) -> Vec<(u64, Vec<u8>, u64)> {
    st.ext7.get::<Relayed>(&relay_key(id)).map(|r| r.into_values().flatten().collect()).unwrap_or_default()
}

// ---------------- the cloud from a second device ----------------

/// For now only the account's original device writes to the cloud (two devices writing the same
/// outbox file would overwrite each other). Other devices read: friends' files, my GIFs, ...
pub(crate) struct ReadOnlyStore(pub Arc<dyn BackupStore>);
fn read_only() -> BackupError { BackupError::msg("another of your devices is online and writes to the cloud right now") }
/// A device counts as alive this long after it last spoke over the device link.
const ALIVE_SECS: u64 = 600;
/// How often each device says it's alive.
const ALIVE_EVERY_SECS: u64 = 180;
#[async_trait]
impl BackupStore for ReadOnlyStore {
    fn provider(&self) -> String { self.0.provider() }
    async fn put(&self, _: &str, _: &[u8]) -> Result<(), BackupError> { Err(read_only()) }
    async fn put_text(&self, _: &str, _: &[u8]) -> Result<(), BackupError> { Err(read_only()) }
    async fn put_text_in(&self, _: &str, _: &str, _: &[u8]) -> Result<(), BackupError> { Err(read_only()) }
    async fn share(&self, _: &str) -> Result<Endpoint, BackupError> { Err(read_only()) }
    async fn remove(&self, _: &str) -> Result<(), BackupError> { Err(read_only()) }
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, BackupError> { self.0.get(name).await }
    async fn share_commentable(&self, _: &str) -> Result<Endpoint, BackupError> { Err(read_only()) }
    async fn comments(&self, name: &str) -> Result<Vec<(String, String)>, BackupError> { self.0.comments(name).await }
    async fn delete_comment(&self, _: &str, _: &str) -> Result<(), BackupError> { Err(read_only()) }
    async fn comment_on(&self, ep: &Endpoint, text: &str) -> Result<(), BackupError> { self.0.comment_on(ep, text).await }
    async fn comments_on(&self, ep: &Endpoint, since: Option<&str>) -> Result<Vec<(String, String, String)>, BackupError> { self.0.comments_on(ep, since).await }
}

// ---------------- the API ----------------

impl Node {
    /// This device's number (0 = the account's original device).
    pub fn device_number(&self) -> u32 { my_dev(&self.inner.st()) }
    /// The account's devices.
    pub fn my_devices(&self) -> DeviceList { self.inner.my_devices() }
    /// Rename one of my devices (shown in the device list).
    pub fn rename_device(&self, dev: u32, name: &str) {
        let name: String = name.trim().chars().take(40).collect();
        if name.is_empty() { return; }
        let mut l = self.inner.my_devices();
        let Some(e) = l.devs.iter_mut().find(|e| e.dev == dev) else { return };
        e.name = name;
        l.ver += 1;
        self.inner.set_my_devices(l, true);
    }
    /// A friend's devices (number, Tor address) as they announced them.
    pub fn friend_devices(&self, id: PublicId) -> Vec<(u32, String)> {
        self.inner.st().ext7.get::<DeviceList>(&cdevs_key(&id)).map(|l| l.devs.into_iter().map(|e| (e.dev, e.onion)).collect()).unwrap_or_default()
    }
    /// Unlink one of my other devices (lost, sold, ...). My other devices switch to a new sibling key,
    /// friends get the new device list and stop accepting messages from that device, and my server
    /// entries stop listing it. (It still has a copy of the account as it was: change your
    /// passphrase there if you can, and tell friends if it was stolen.)
    pub fn unlink_device(&self, dev: u32) -> Result<(), NodeError> {
        let i = &self.inner;
        let me = my_dev(&i.st());
        if dev == me { return Err(NodeError::other("that's this device")); }
        let mut l = i.my_devices();
        if !l.devs.iter().any(|d| d.dev == dev) { return Err(NodeError::other("no such device")); }
        l.devs.retain(|d| d.dev != dev);
        l.ver += 1;
        // New sibling key: the others get it sealed with the old one, which stays valid for a day.
        let mut k = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut k);
        let old = i.ensure_sib_key();
        {
            let mut st = i.st();
            st.ext7.set(SIB_KEY_OLD, &(old, now() + 86_400));
            st.ext7.set(SIB_KEY, &k);
            let mut q: Vec<SibQueued> = st.ext7.get(SIB_Q).unwrap_or_default();
            q.retain(|x| x.to != dev);
            st.ext7.set(SIB_Q, &q);
            st.ext7.kv.remove(&sync_key(dev));
        }
        for d in l.devs.iter().filter(|d| d.dev != me) { i.sib_enqueue_with(d.dev, &SibMsg::NewKey(k), true); }
        i.set_my_devices(l, true);
        Ok(())
    }
    /// Sibling messages still waiting to reach my other devices.
    pub fn sibling_queue_len(&self) -> usize { self.inner.st().ext7.get::<Vec<SibQueued>>(SIB_Q).map_or(0, |q| q.len()) }
}

impl Inner {
    pub(crate) fn my_devices(&self) -> DeviceList {
        let st = self.st();
        st.ext7.get::<DeviceList>(MY_DEVICES).unwrap_or_else(|| DeviceList { ver: 0, devs: vec![DeviceEntry { dev: my_dev(&st), onion: st.my_onion.clone(), name: "This device".into(), added: 0 }] })
    }
    /// This device's own address (multi-device), or the main one while it's the only device.
    pub(crate) fn own_onion(&self) -> String { self.transport.device_onion().unwrap_or_else(|| self.transport.onion()) }
    /// The main address's key files (the account's address, hosted by every device), for a new device.
    pub(crate) fn main_key_files(&self) -> Vec<(String, Vec<u8>)> {
        fn walk(base: &std::path::Path, d: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() { walk(base, &p, out); continue; }
                if !p.file_name().map_or(false, |n| n.to_string_lossy().starts_with("ks_hs_id")) { continue; }
                if let (Ok(rel), Ok(b)) = (p.strip_prefix(base), std::fs::read(&p)) { if b.len() <= 64 * 1024 { out.push((rel.to_string_lossy().replace('\\', "/"), b)); } }
            }
        }
        let mut v = vec![];
        walk(&self.dir, &self.dir.join("tor").join("state").join("keystore").join("hss").join("reaper"), &mut v);
        v
    }
    /// What goes in my server member entries: every device's address (space-separated, in device
    /// order, so all my devices write the same thing), or just this one's.
    pub(crate) fn my_member_onion(&self) -> String {
        let l = self.my_devices();
        let main = self.transport.onion();
        if l.devs.len() < 2 { return main; }
        let me = my_dev(&self.st());
        let mut v: Vec<(u32, String)> = l.devs.into_iter().map(|d| (d.dev, d.onion)).collect();
        if let Some(e) = v.iter_mut().find(|e| e.0 == me) { if e.1.is_empty() { e.1 = self.own_onion(); } }
        v.sort_by_key(|e| e.0);
        // The main address first (whichever device is online answers it), then each device's own.
        let mut all = vec![main];
        for (_, o) in v { if !o.is_empty() && !all.contains(&o) { all.push(o); } }
        all.into_iter().filter(|o| !o.is_empty()).collect::<Vec<_>>().join(" ")
    }
    fn sib_key(&self) -> Option<[u8; 32]> { self.st().ext7.get::<[u8; 32]>(SIB_KEY) }

    // ---- profile sync (versioned; over Tor to siblings, and through the cloud for stale devices) ----
    /// My profile's monotonic version: the newest of its parts' timestamps (name/bio/banner/pronouns
    /// share `card_at`; the avatar uses `my_pic_at`).
    pub(crate) fn profile_at(&self, st: &State) -> u64 {
        st.ext7.get::<u64>("card_at").unwrap_or(0).max(st.ext6.my_pic_at)
    }
    pub(crate) fn profile_snapshot(&self, st: &State) -> ProfileSnapshot {
        ProfileSnapshot { profile: st.profile.clone(), pronouns: st.ext7.get("pronouns").unwrap_or_default(), card: st.ext.my_card.clone(), at: self.profile_at(st) }
    }
    /// Take a profile from a sibling (Tor) or the cloud, but only if it's newer than mine; then pass
    /// it on to my friends and servers (they had my old copy). Returns whether I adopted it.
    pub(crate) fn adopt_profile(self: &Arc<Self>, snap: ProfileSnapshot) -> bool {
        {
            let mut st = self.st();
            if snap.at <= self.profile_at(&st) { return false; }
            st.profile = snap.profile;
            st.ext7.set("pronouns", &snap.pronouns);
            st.ext.my_card = snap.card;
            // Bring my version markers up to the adopted version so I'm consistent and won't clobber it back.
            st.ext7.set("card_at", &snap.at);
            st.ext6.my_pic_at = snap.at;
        }
        self.save();
        self.emit(Event::Transfer);
        let ids = { let st = self.st(); self.profile_targets_pub(&st) };
        for id in ids { let _ = self.send_parts(id, true, true, true); }
        self.clone().update_my_server_entries();
        self.clone().pic_changed();
        true
    }
    /// The key that opens my public profile file. Derived from my identity secret, so it's identical
    /// on every device I own (they share the secret) and I never have to store or sync it. One-way, so
    /// handing it to a friend reveals nothing about my identity secret — and my pfp/banner/bio/pronouns
    /// are friend-public anyway.
    pub(crate) fn pub_profile_key(&self) -> [u8; 32] {
        *blake3::keyed_hash(&self.st().identity_secret, b"reaper-public-profile-v1").as_bytes()
    }
    /// Publish my profile to the one everyone-readable file in my own cloud and return its share
    /// endpoint (so I can advertise where to read it). Overwrites in place — friends keep the same
    /// endpoint and just see newer content on their next read. No-op (None) without a cloud.
    pub(crate) async fn publish_profile_cloud(self: &Arc<Self>) -> Option<reaper_core::mailbox::Endpoint> {
        if !self.st().settings.mailbox_enabled { return None; } // master cloud switch off: nothing of mine goes up
        let store = self.store.read().unwrap().clone()?;
        let snap = { let st = self.st(); self.profile_snapshot(&st) };
        let plain = postcard::to_allocvec(&snap).ok()?;
        let sealed = crate::backup::seal_container(&self.pub_profile_key(), &[plain])?;
        if let Err(e) = store.put(PROFILE_CLOUD_FILE, &sealed).await { tracing::warn!("couldn't publish my profile to the cloud: {e}"); return None; }
        let ep = match store.share(PROFILE_CLOUD_FILE).await { Ok(ep) => ep, Err(e) => { tracing::warn!("couldn't share my profile file: {e}"); return None } };
        { let mut st = self.st(); st.ext7.set("my_profile_ep", &ep); }
        self.save();
        Some(ep)
    }
    /// Publish my profile and tell every friend where to read it from my cloud (so they always fetch my
    /// latest, never a copy they cached). Mirrors how I advertise my shared outbox.
    pub(crate) async fn advertise_profile_cloud(self: &Arc<Self>) {
        self.publish_member_cloud().await; // keep the signed member bundle in step with my profile
        let Some(ep) = self.publish_profile_cloud().await else { return };
        let key = self.pub_profile_key();
        let ids = { let st = self.st(); self.profile_targets_pub(&st) };
        for id in ids { let _ = self.send_durable(id, Payload::ProfileCloud { ep: ep.clone(), key }, None); }
    }
    /// Publish my SIGNED member profile bundle (card + default pic) to `MEMBER_CLOUD_FILE` and remember
    /// its share endpoint in `my_member_ep`, so my member card can advertise where members fetch it.
    pub(crate) async fn publish_member_cloud(self: &Arc<Self>) {
        if !self.st().settings.mailbox_enabled { return; } // master cloud switch off: nothing goes up
        let Some(store) = self.store.read().unwrap().clone() else { return };
        let bundle = reaper_core::server::MemberProfileBundle { card: self.my_member_card_base(None), pic: self.my_default_member_pic() };
        if bundle.card.is_none() && bundle.pic.is_none() { return; }
        let Some(plain) = postcard::to_allocvec(&bundle).ok() else { return };
        let Some(sealed) = crate::backup::seal_container(&self.pub_profile_key(), &[plain]) else { return };
        if let Err(e) = store.put(MEMBER_CLOUD_FILE, &sealed).await { tracing::warn!("couldn't publish my member profile: {e}"); return; }
        match store.share(MEMBER_CLOUD_FILE).await {
            Ok(ep) => {
                // The endpoint is stable for a given cloud account, so it changes only the first time
                // (or if the account changes). When it does, bump my card's version and clear the
                // "already sent" set so members get a fresh card carrying the locator — otherwise a
                // card sent before the cloud was linked (e.g. after a picture-only change, which
                // doesn't bump the card) would never advertise where to fetch my profile.
                let newly = { let mut st = self.st(); let changed = st.ext7.get::<reaper_core::mailbox::Endpoint>("my_member_ep").as_ref() != Some(&ep); st.ext7.set("my_member_ep", &ep); changed };
                if newly {
                    { let mut st = self.st(); let t = crate::node::now().max(st.ext7.get::<u64>("card_at").unwrap_or(0) + 1); st.ext7.set("card_at", &t); }
                    self.pics.cards_sent.lock().unwrap().clear();
                    self.save();
                    self.clone().pic_changed(); // re-push my card/entries to friends and server members
                } else {
                    self.save();
                }
            }
            Err(e) => tracing::warn!("couldn't share my member profile: {e}"),
        }
    }
    /// A member's signed card told me where their cloud profile lives. Remember the locator (or forget
    /// it if they advertised none); the 60s sweep fetches it — the case that matters is catching up
    /// while the member is offline, since an online member's card/pic already arrived P2P. Skipped for
    /// my friends — their profile comes through the friend cloud path instead.
    pub(crate) fn note_member_profile_cloud(&self, id: PublicId, cloud: Option<(reaper_core::mailbox::Endpoint, [u8; 32])>) {
        if id == self.identity.public() { return; }
        {
            let mut st = self.st();
            if st.contacts.get(&id).map_or(false, |c| c.accepted()) { return; } // a friend: handled elsewhere
            let mut m: HashMap<PublicId, (reaper_core::mailbox::Endpoint, [u8; 32])> = st.ext7.get("mprof_ep").unwrap_or_default();
            match &cloud {
                Some((ep, key)) => { if m.get(&id).map(|(e, k)| (e, k)) == Some((ep, key)) { return; } m.insert(id, (ep.clone(), *key)); }
                None => { if m.remove(&id).is_none() { return; } }
            }
            st.ext7.set("mprof_ep", &m);
            let mut dg: HashMap<PublicId, [u8; 32]> = st.ext7.get("mprof_dig").unwrap_or_default();
            dg.remove(&id); st.ext7.set("mprof_dig", &dg);
        }
        self.save();
    }
    /// Read server members' signed profile bundles straight from THEIR clouds and run the card + pic
    /// through the ordinary member paths (verify + newer-wins), so a member who isn't my friend still
    /// updates their pfp/banner/bio while they're offline. `only` = just these members; None = all.
    pub(crate) async fn fetch_member_profiles(self: &Arc<Self>, only: Option<Vec<PublicId>>) {
        let Some(reader) = self.cfg.backup_reader.clone() else { return };
        let targets: Vec<(PublicId, reaper_core::mailbox::Endpoint, [u8; 32])> = {
            let st = self.st();
            if !st.settings.mailbox_enabled { return; }
            let m: HashMap<PublicId, (reaper_core::mailbox::Endpoint, [u8; 32])> = st.ext7.get("mprof_ep").unwrap_or_default();
            m.into_iter()
                .filter(|(id, _)| !st.contacts.get(id).map_or(false, |c| c.accepted()) && only.as_ref().map_or(true, |o| o.contains(id)))
                .map(|(id, (ep, key))| (id, ep, key)).collect()
        };
        for (id, ep, key) in targets {
            let data = match reader.fetch(&ep, crate::backup::MAX_BACKUP_FILE).await {
                Ok(Some(d)) => d,
                Ok(None) => continue,
                Err(e) => { tracing::warn!("couldn't read a member's profile from their cloud: {e}"); continue }
            };
            let digest = *blake3::hash(&data).as_bytes();
            if { let st = self.st(); st.ext7.get::<HashMap<PublicId, [u8; 32]>>("mprof_dig").unwrap_or_default().get(&id) == Some(&digest) } { continue; }
            let Some(plain) = crate::backup::open_container(&key, &data).and_then(|v| v.into_iter().next()) else { continue };
            let Ok(bundle) = postcard::from_bytes::<reaper_core::server::MemberProfileBundle>(&plain) else { continue };
            let mut changed = false;
            if let Some(c) = bundle.card { if c.member == id { changed |= self.take_member_card(c); } }
            if let Some(p) = bundle.pic { if p.member == id { changed |= self.take_member_pic(p); } }
            { let mut st = self.st(); let mut dg: HashMap<PublicId, [u8; 32]> = st.ext7.get("mprof_dig").unwrap_or_default(); dg.insert(id, digest); st.ext7.set("mprof_dig", &dg); }
            self.save();
            if changed { self.emit(Event::ContactUpdated(id)); }
        }
    }
    /// One of my own devices catching up: read my profile from my cloud and adopt it if it's newer.
    /// This is the same file my friends read — no separate owner-only copy.
    pub(crate) async fn pull_profile_cloud(self: &Arc<Self>) {
        let Some(store) = self.store.read().unwrap().clone() else { return };
        let sealed = match store.get(PROFILE_CLOUD_FILE).await { Ok(Some(b)) => b, _ => return };
        let Some(plain) = crate::backup::open_container(&self.pub_profile_key(), &sealed).and_then(|v| v.into_iter().next()) else { return };
        if let Ok(snap) = postcard::from_bytes::<ProfileSnapshot>(&plain) { if self.clone().adopt_profile(snap) { tracing::info!("my profile caught up from my cloud"); } }
    }
    /// A friend told me where their profile lives in their cloud (`Payload::ProfileCloud`). Remember the
    /// locator, then fetch it right away.
    pub(crate) fn note_friend_profile_cloud(self: &Arc<Self>, id: PublicId, ep: reaper_core::mailbox::Endpoint, key: [u8; 32]) {
        {
            let mut st = self.st();
            let mut m: HashMap<PublicId, (reaper_core::mailbox::Endpoint, [u8; 32])> = st.ext7.get("fprof_ep").unwrap_or_default();
            m.insert(id, (ep, key)); st.ext7.set("fprof_ep", &m);
            // Force a re-read next pass even if the bytes look the same as before.
            let mut dg: HashMap<PublicId, [u8; 32]> = st.ext7.get("fprof_dig").unwrap_or_default();
            dg.remove(&id); st.ext7.set("fprof_dig", &dg);
        }
        self.save();
        { let i = self.clone(); tokio::spawn(async move { i.fetch_friend_profiles(Some(vec![id])).await; }); }
    }
    /// Read friends' profiles straight from THEIR clouds and always trust what's there over my cached
    /// copy — their storage is the source of truth for their profile (P2P is only the fallback).
    /// `only` = just these friends; None = everyone who advertised a profile cloud.
    pub(crate) async fn fetch_friend_profiles(self: &Arc<Self>, only: Option<Vec<PublicId>>) {
        let Some(reader) = self.cfg.backup_reader.clone() else { return };
        let targets: Vec<(PublicId, reaper_core::mailbox::Endpoint, [u8; 32])> = {
            let st = self.st();
            if !st.settings.mailbox_enabled { return; } // same gate as poll_pass: honor the master cloud switch
            let m: HashMap<PublicId, (reaper_core::mailbox::Endpoint, [u8; 32])> = st.ext7.get("fprof_ep").unwrap_or_default();
            m.into_iter()
                .filter(|(id, _)| st.contacts.get(id).map_or(false, |c| !c.blocked && c.accepted()) && only.as_ref().map_or(true, |o| o.contains(id)))
                .map(|(id, (ep, key))| (id, ep, key)).collect()
        };
        for (id, ep, key) in targets {
            let data = match reader.fetch(&ep, crate::backup::MAX_BACKUP_FILE).await {
                Ok(Some(d)) => d,
                Ok(None) => continue,
                Err(e) => { tracing::warn!("couldn't read a friend's profile from their cloud: {e}"); continue }
            };
            let digest = *blake3::hash(&data).as_bytes();
            if { let st = self.st(); st.ext7.get::<HashMap<PublicId, [u8; 32]>>("fprof_dig").unwrap_or_default().get(&id) == Some(&digest) } { continue; }
            let Some(items) = crate::backup::open_container(&key, &data) else { continue };
            let Some(Ok(snap)) = items.first().map(|p| postcard::from_bytes::<ProfileSnapshot>(p)) else { continue };
            self.clone().apply_friend_profile(id, snap);
            // They deleted their identity: their messages go after the period they chose.
            if let Some(Ok(d)) = items.get(1).map(|p| postcard::from_bytes::<crate::deletion::AccountDeleted>(p)) { self.friend_deleted(id, d); }
            { let mut st = self.st(); let mut dg: HashMap<PublicId, [u8; 32]> = st.ext7.get("fprof_dig").unwrap_or_default(); dg.insert(id, digest); st.ext7.set("fprof_dig", &dg); }
            self.save();
        }
    }
    /// Apply a friend's authoritative profile (read from their cloud): name/bio/card styling, avatar,
    /// banner and pronouns. Always trusted — it's their own storage. My other devices pick it up through
    /// the ordinary sibling profile diff.
    fn apply_friend_profile(self: &Arc<Self>, id: PublicId, snap: ProfileSnapshot) {
        let valid = |b: &Vec<u8>| b.len() <= reaper_core::protocol::MAX_CARD_IMAGE
            && Profile { username: "x".into(), avatar: Some(b.clone()), ..Default::default() }.validate().is_ok();
        {
            let mut st = self.st();
            let Some(c) = st.contacts.get_mut(&id) else { return };
            let name = reaper_core::identity::clip_name(&snap.profile.username);
            if !name.is_empty() { c.profile.username = name; }
            c.profile.bio = snap.profile.bio.chars().take(500).collect();
            c.profile.avatar = snap.profile.avatar.filter(|b| valid(b));
            c.profile.banner = snap.profile.banner.filter(|b| valid(b));
            st.ext.cards.insert(id, snap.card.clean());
            let pron: String = snap.pronouns.trim().chars().take(40).collect();
            let mut m: HashMap<PublicId, String> = st.ext7.get("fpronouns").unwrap_or_default();
            m.insert(id, pron); st.ext7.set("fpronouns", &m);
        }
        self.save();
        self.emit(Event::ContactUpdated(id));
    }
    /// The account's sibling key (made when the first extra device is linked).
    pub(crate) fn ensure_sib_key(&self) -> [u8; 32] {
        let mut st = self.st();
        if let Some(k) = st.ext7.get::<[u8; 32]>(SIB_KEY) { return k; }
        let mut k = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut k);
        st.ext7.set(SIB_KEY, &k);
        k
    }
    fn sib_tag(key: &[u8; 32]) -> [u8; 16] { blake3::keyed_hash(key, b"anarchia sibling route").as_bytes()[..16].try_into().unwrap() }
    fn sib_seal(key: &[u8; 32], seq: u64, plain: &[u8]) -> Option<Vec<u8>> {
        let k = blake3::derive_key("anarchia 2026 sibling frames", key);
        let mut nonce = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ct = XChaCha20Poly1305::new((&k).into()).encrypt(XNonce::from_slice(&nonce), AeadPayload { msg: plain, aad: &seq.to_le_bytes() }).ok()?;
        Some([&nonce[..], &ct].concat())
    }
    fn sib_open(key: &[u8; 32], seq: u64, data: &[u8]) -> Option<Vec<u8>> {
        if data.len() < 24 + 16 { return None; }
        let k = blake3::derive_key("anarchia 2026 sibling frames", key);
        XChaCha20Poly1305::new((&k).into()).decrypt(XNonce::from_slice(&data[..24]), AeadPayload { msg: &data[24..], aad: &seq.to_le_bytes() }).ok()
    }

    /// Store my device list; `announce`: tell my other devices and every friend.
    pub(crate) fn set_my_devices(self: &Arc<Self>, l: DeviceList, announce: bool) {
        let me = my_dev(&self.st());
        self.st().ext7.set(MY_DEVICES, &l);
        self.save();
        // My server entries list every device's address; the cloud writer may have changed.
        self.clone().update_my_server_entries();
        self.rewrap_store();
        if !announce { return; }
        for d in l.devs.iter().filter(|d| d.dev != me) { self.sib_enqueue(d.dev, &SibMsg::Devices(l.clone())); }
        let wire: Vec<(u32, String)> = l.devs.iter().filter(|d| !d.onion.is_empty()).map(|d| (d.dev, d.onion.clone())).collect();
        let friends: Vec<PublicId> = self.st().contacts.values().filter(|c| c.accepted() && !c.blocked).map(|c| c.id).collect();
        for f in friends { let _ = self.send_durable(f, Payload::Devices { ver: l.ver, devs: wire.clone() }, None); }
        self.emit(Event::Transfer);
    }
    /// A friend who hasn't got my current device list (only when I have more than one device).
    pub(crate) fn send_devices_if_needed(self: &Arc<Self>, id: PublicId) {
        let l = self.my_devices();
        if l.devs.len() < 2 { return; }
        let k = format!("devsent:{}", hex(&id));
        if self.st().ext7.get::<u64>(&k) == Some(l.ver) { return; }
        let wire: Vec<(u32, String)> = l.devs.iter().filter(|d| !d.onion.is_empty()).map(|d| (d.dev, d.onion.clone())).collect();
        if self.send_durable(id, Payload::Devices { ver: l.ver, devs: wire }, None).is_ok() { self.st().ext7.set(&k, &l.ver); }
    }
    /// A friend's device list.
    pub(crate) fn on_friend_devices(&self, id: PublicId, ver: u64, devs: Vec<(u32, String)>) {
        if devs.len() > MAX_DEVICES || devs.iter().any(|(_, o)| o.len() > 100) { return; }
        let key = cdevs_key(&id);
        let mut st = self.st();
        let prev = st.ext7.get::<DeviceList>(&key);
        if prev.as_ref().map_or(false, |l| l.ver >= ver) { return; }
        // Devices that were listed and aren't any more: unlinked, refused from now on.
        let mut gone: HashSet<u32> = st.ext7.get(&gone_key(&id)).unwrap_or_default();
        if let Some(p) = &prev { for d in &p.devs { if !devs.iter().any(|(n, _)| *n == d.dev) { gone.insert(d.dev); } } }
        for (n, _) in &devs { gone.remove(n); }
        st.ext7.set(&gone_key(&id), &gone);
        st.ext7.set(&key, &DeviceList { ver, devs: devs.into_iter().map(|(dev, onion)| DeviceEntry { dev, onion, name: String::new(), added: 0 }).collect() });
        drop(st);
        self.save();
    }
    /// Every address to try for friend `id`: the one I know first, then their other devices.
    pub(crate) fn dial_targets(&self, id: PublicId) -> Vec<String> {
        let st = self.st();
        let Some(c) = st.contacts.get(&id) else { return vec![] };
        let mut v = vec![c.onion.clone()];
        if let Some(l) = st.ext7.get::<DeviceList>(&cdevs_key(&id)) {
            for e in l.devs { if !e.onion.is_empty() && !v.contains(&e.onion) { v.push(e.onion); } }
        }
        v
    }

    /// Wrap the cloud for a device that isn't the original one (read-only for now).
    pub(crate) fn cloud_for_this_device(&self, s: Arc<dyn BackupStore>) -> Arc<dyn BackupStore> {
        if self.is_cloud_writer() { s } else { Arc::new(ReadOnlyStore(s)) }
    }
    /// Does this device write to the cloud? The lowest-numbered of my devices that is alive (this one,
    /// or one heard from over the device link in the last 10 minutes). So the cloud always has a
    /// writer: when the first device is off (or lost), the next one takes over by itself, and hands
    /// back when it returns. Only one device writes at a time, so files are never written twice.
    pub(crate) fn is_cloud_writer(&self) -> bool {
        let me = my_dev(&self.st());
        self.cloud_writer_with(me) == me
    }
    /// Which device writes the cloud (gets the others' undelivered texts).
    fn cloud_writer(&self) -> u32 { let me = my_dev(&self.st()); self.cloud_writer_with(me) }
    fn cloud_writer_with(&self, me: u32) -> u32 {
        let l = self.my_devices();
        let t = now();
        let alive = self.sib_alive.lock().unwrap().clone();
        let window = if self.fast() { 4 } else { ALIVE_SECS };
        // Not heard from yet since I started: count it as alive for a while (so two devices don't
        // both write the cloud right after starting; a device that's really gone drops out later).
        let started = self.started_at;
        l.devs.iter().map(|d| d.dev).filter(|d| *d == me || t.saturating_sub(alive.get(d).copied().unwrap_or(started)) < window).min().unwrap_or(me)
    }
    /// One of my devices was heard from.
    pub(crate) fn sib_heard(&self, dev: u32) { self.sib_alive.lock().unwrap().insert(dev, now()); }
    /// The device list changed: maybe this device writes the cloud now (or no longer).
    fn rewrap_store(&self) {
        let raw = self.raw_store.read().unwrap().clone();
        if let Some(s) = raw { *self.store.write().unwrap() = Some(self.cloud_for_this_device(s)); }
    }

    // ---------------- keeping my devices in step ----------------

    fn sib_enqueue(&self, to: u32, m: &SibMsg) { self.sib_enqueue_with(to, m, false) }
    /// Something to tell my other devices: on the next tick, not in a few minutes.
    pub(crate) fn sib_kick(&self) { *self.sib_at.lock().unwrap() = 0; }
    /// To all my other devices, delivered right away (calls can't wait for the next round).
    fn sib_now(self: &Arc<Self>, m: SibMsg) {
        let me = my_dev(&self.st());
        let devs: Vec<u32> = self.my_devices().devs.iter().map(|d| d.dev).filter(|d| *d != me).collect();
        if devs.is_empty() { return; }
        for d in devs { self.sib_enqueue(d, &m); }
        let i = self.clone();
        tokio::spawn(async move {
            // Another round may be busy delivering: wait for it, then deliver.
            for _ in 0..50 { if !i.sib_busy.swap(true, Ordering::SeqCst) { break; } tokio::time::sleep(Duration::from_millis(100)).await; }
            i.sib_flush().await;
            i.sib_busy.store(false, Ordering::SeqCst);
        });
    }
    /// Ask my other devices that are on for imported pages. False if none are.
    pub(crate) fn hist_ask_siblings(self: &Arc<Self>, id: ServerId, want: &[reaper_core::history::BlobId]) -> bool {
        let me = my_dev(&self.st());
        let t = now();
        let on: Vec<u32> = { let a = self.sib_alive.lock().unwrap(); self.my_devices().devs.iter().map(|d| d.dev).filter(|d| *d != me && a.get(d).map_or(false, |at| t.saturating_sub(*at) < 3 * ALIVE_EVERY_SECS)).collect() };
        if on.is_empty() { return false; }
        let m = SibMsg::HistoryAsk { id, want: want.iter().take(64).copied().collect() };
        for d in on { self.sib_enqueue(d, &m); }
        self.sib_kick();
        true
    }
    pub(crate) fn ring_siblings(self: &Arc<Self>, peer: PublicId, call_id: [u8; 16], caller_dev: Option<String>) { self.sib_now(SibMsg::Ring { peer, call_id, caller_dev }); }
    pub(crate) fn ring_stop_siblings(self: &Arc<Self>, call_id: [u8; 16]) { self.sib_now(SibMsg::RingStop(call_id)); }
    fn sib_enqueue_with(&self, to: u32, m: &SibMsg, old_key: bool) {
        let Ok(data) = postcard::to_allocvec(m) else { return };
        let mut st = self.st();
        let seq = st.ext7.get::<u64>(SIB_SEQ).unwrap_or(0) + 1;
        st.ext7.set(SIB_SEQ, &seq);
        let mut q: Vec<SibQueued> = st.ext7.get(SIB_Q).unwrap_or_default();
        q.push(SibQueued { seq, to, data, old_key });
        // A device that's gone for good mustn't make this grow forever.
        if q.len() > 20_000 { q.drain(..q.len() - 20_000); }
        st.ext7.set(SIB_Q, &q);
    }

    /// Now and then: my own address in the device list, what changed for each sibling, deliver.
    pub(crate) async fn devices_tick(self: &Arc<Self>, t: u64) {
        {
            let mut at = self.sib_at.lock().unwrap();
            if t.saturating_sub(*at) < if self.fast() { 1 } else { SIB_EVERY_SECS } { return; }
            *at = t;
        }
        if self.sib_busy.swap(true, Ordering::SeqCst) { return; }
        if self.sib_key().is_some() && self.transport.device_onion().is_none() && !self.transport.onion().is_empty() {
            let _ = self.transport.enable_device_onion().await;
        }
        self.check_my_entry();
        // Tell my other devices I'm alive now and then (decides who writes the cloud).
        let due = { let mut a = self.sib_alive_sent.lock().unwrap(); let d = t.saturating_sub(*a) >= if self.fast() { 2 } else { ALIVE_EVERY_SECS }; if d { *a = t; } d };
        if due {
            let me = my_dev(&self.st());
            let others: Vec<u32> = self.my_devices().devs.iter().map(|d| d.dev).filter(|d| *d != me).collect();
            for d in others {
                // (Only one waiting at a time.)
                let queued = self.st().ext7.get::<Vec<SibQueued>>(SIB_Q).unwrap_or_default().iter().any(|x| x.to == d && postcard::from_bytes::<SibMsg>(&x.data).map_or(false, |m| matches!(m, SibMsg::Alive(_))));
                if !queued { self.sib_enqueue(d, &SibMsg::Alive(t)); }
            }
        }
        self.sib_diff();
        self.sib_flush().await;
        // Who writes the cloud may have changed (a device came or went): wrap the store again.
        // (0 = not checked yet, 1 = wasn't the writer, 2 = was.)
        let w = self.is_cloud_writer();
        let prev = self.was_writer.swap(if w { 2 } else { 1 }, Ordering::SeqCst);
        if prev != 0 && (prev == 2) != w {
            self.rewrap_store();
            // Took over (the device that wrote is off): back up for my friends from here now
            // (the per-friend backup switches only lived on the old writer).
            let several = self.my_devices().devs.len() > 1;
            if w && several && self.st().ext.auto_backup() && self.st().settings.mailbox_enabled {
                let ids: Vec<PublicId> = { let st = self.st(); st.contacts.values().filter(|c| c.accepted() && !c.blocked && !c.backup).map(|c| c.id).collect() };
                let n = crate::node::Node { inner: self.clone() };
                tokio::spawn(async move { for id in ids { let _ = n.set_backup(id, true).await; } });
            }
        }
        self.sib_busy.store(false, Ordering::SeqCst);
    }

    /// My entry in the device list has my current Tor address (a new device fills it in on start).
    fn check_my_entry(self: &Arc<Self>) {
        let onion = self.own_onion();
        if onion.is_empty() || self.sib_key().is_none() { return; }
        let me = my_dev(&self.st());
        let mut l = self.my_devices();
        let Some(e) = l.devs.iter_mut().find(|e| e.dev == me) else { return };
        if e.onion == onion { return; }
        e.onion = onion;
        l.ver += 1;
        self.set_my_devices(l, true);
    }

    /// Queue for each sibling whatever it doesn't have yet.
    fn sib_diff(self: &Arc<Self>) {
        let me = my_dev(&self.st());
        let sibs: Vec<u32> = self.my_devices().devs.iter().map(|d| d.dev).filter(|d| *d != me).collect();
        // (Before taking the state lock: these take it themselves.)
        let (writer, i_write) = (self.cloud_writer(), self.is_cloud_writer());
        for dev in sibs.iter().copied() {
            // My settings, when they changed since that device last got them.
            let out = {
                let mut st = self.st();
                let d = settings_digest(&st.settings);
                let k = format!("sib_set:{dev}");
                if st.ext7.get::<[u8; 32]>(&k) != Some(d) { st.ext7.set(&k, &d); Some(st.settings.clone()) } else { None }
            };
            if let Some(s) = out { let at = self.st().ext7.get::<u64>("settings_at").unwrap_or(0); self.sib_enqueue(dev, &SibMsg::Settings(Box::new(s), at)); }
            // My pins, when they changed since that device last got them.
            let pins = {
                let mut st = self.st();
                let (p, at) = crate::pins::pins_of(&st);
                let k = format!("sib_pins:{dev}");
                if at > 0 && st.ext7.get::<u64>(&k) != Some(at) { st.ext7.set(&k, &at); Some((p, at)) } else { None }
            };
            if let Some((p, at)) = pins { self.sib_enqueue(dev, &SibMsg::Pins(p, at)); }
        }
        for dev in sibs {
            let msgs: Vec<SibMsg> = {
                let mut st = self.st();
                let key = sync_key(dev);
                let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                let mut out = vec![];
                let fpron: HashMap<PublicId, String> = st.ext7.get("fpronouns").unwrap_or_default();
                for c in st.contacts.values() {
                    match have.contacts.get(&c.id) {
                        None => {
                            let mut snap = c.clone();
                            snap.queue.clear(); // my frames, on my chain: theirs to resend, not its
                            snap.backup = false; snap.my_backup = None; snap.backup_digest = None; snap.backup_error = None;
                            let ch: DevChains = st.ext7.get(&chains_key(&c.id)).unwrap_or_default();
                            out.push(SibMsg::Contact(Box::new(snap), ch));
                        }
                        Some(s) if *s != c.request => out.push(SibMsg::Request { id: c.id, state: c.request }),
                        _ => {}
                    }
                    have.contacts.insert(c.id, c.request);
                    // A friend's profile (pfp/banner/name/bio + card + pronouns), re-sent when it changes.
                    let card = st.ext.cards.get(&c.id).cloned();
                    let pron = fpron.get(&c.id).cloned().unwrap_or_default();
                    let dig = *blake3::hash(&postcard::to_allocvec(&(&c.profile, &card, &pron)).unwrap_or_default()).as_bytes();
                    if have.cprof.get(&c.id) != Some(&dig) {
                        have.cprof.insert(c.id, dig);
                        out.push(SibMsg::ContactProfile { id: c.id, profile: Box::new(c.profile.clone()), card, pronouns: pron });
                    }
                }
                for m in st.messages.iter() {
                    if have.msgs.contains(&m.id) { continue; }
                    have.msgs.insert(m.id);
                    if m.body.is_empty() { continue; } // files stay on the device that has them
                    let mut copy = m.clone();
                    copy.attachments.clear();
                    copy.previews.clear();
                    out.push(SibMsg::Dm(Box::new(copy)));
                }
                // Forget ids of messages that are gone (keeps the set the size of the history).
                let live: HashSet<[u8; 16]> = st.messages.iter().map(|m| m.id).collect();
                have.msgs.retain(|id| live.contains(id));
                // Deletes the sibling hasn't been told about yet (so a stale device drops its copy on
                // catch-up instead of re-adding the message). Reconciled every pass against my tombstones.
                let mut tomb_live: HashSet<[u8; 16]> = HashSet::new();
                for (contact, ts) in st.ext.tombstones.iter() {
                    for (mid, _) in ts {
                        tomb_live.insert(*mid);
                        if have.tombs.insert(*mid) { out.push(SibMsg::DeleteDm(*contact, *mid)); }
                    }
                }
                have.tombs.retain(|id| tomb_live.contains(id));
                // Servers: settings/members/key when they change, and the messages it doesn't have.
                let mut srv_out = vec![];
                for s in st.servers.iter() {
                    let id = s.file.id();
                    let keys = st.ext.server_keys.get(&id);
                    let d = server_digest(s, keys);
                    if have.servers.get(&id) != Some(&d) {
                        have.servers.insert(id, d);
                        let mut f = s.file.clone();
                        f.messages.clear();
                        srv_out.push(SibMsg::Server { file: Box::new(f), layout: s.file.layout.clone(), keys: keys.cloned(), left: s.left, muted: s.muted });
                    }
                    let new: Vec<ServerMsg> = s.file.messages.iter().filter(|m| !have.srv_msgs.contains(&m.id)).cloned().collect();
                    for m in &new { have.srv_msgs.insert(m.id); }
                    for chunk in reaper_core::server::msg_batches(&new, 100) { srv_out.push(SibMsg::ServerMsgs { id, msgs: chunk }); }
                }
                // Servers it had from me that are gone here: I left them.
                let gone: Vec<ServerId> = have.servers.keys().filter(|id| !st.servers.iter().any(|s| s.file.id() == **id)).copied().collect();
                for id in gone { have.servers.remove(&id); srv_out.push(SibMsg::LeftServer(id)); }
                let live: HashSet<[u8; 16]> = st.servers.iter().flat_map(|s| s.file.messages.iter().map(|m| m.id)).collect();
                have.srv_msgs.retain(|id| live.contains(id));
                // (Once per run, not once ever: a device with an older version skipped it and gets another chance.)
                for h in Inner::hist_heads(&st) { if self.history.sib_told.lock().unwrap().insert((dev, h.server, h.version)) { srv_out.push(SibMsg::History(Box::new(h))); } }
                out.extend(srv_out);
                // Not the cloud writer: my undelivered texts go to device 0 for the cloud outbox.
                if !i_write && dev == writer {
                    let grace = self.cfg.backup_grace_secs.unwrap_or(20);
                    let t = now();
                    for c in st.contacts.values().filter(|c| c.accepted() && !c.blocked) {
                        let frames: Vec<(u64, Vec<u8>, u64)> = c.queue.iter().filter(|q| q.backup && q.queued_at + grace <= t).map(|q| (q.counter, q.frame.clone(), q.queued_at)).collect();
                        let d = *blake3::hash(&postcard::to_allocvec(&frames.iter().map(|f| f.0).collect::<Vec<_>>()).unwrap_or_default()).as_bytes();
                        let before = have.relay.get(&c.id).copied();
                        if before == Some(d) || (before.is_none() && frames.is_empty()) { continue; }
                        have.relay.insert(c.id, d);
                        out.push(SibMsg::Relay { friend: c.id, frames });
                    }
                }
                // Friend codes: new ones, and ones that are gone.
                let codes: Vec<PendingInvite> = st.pending_invites.iter().filter(|p| !have.invites.contains(&p.invite.invite_x25519)).cloned().collect();
                let live: HashSet<[u8; 32]> = st.pending_invites.iter().map(|p| p.invite.invite_x25519).collect();
                let gone: Vec<[u8; 32]> = have.invites.iter().filter(|k| !live.contains(*k)).copied().collect();
                if !codes.is_empty() { for c in &codes { have.invites.insert(c.invite.invite_x25519); } out.push(SibMsg::InvitesAdd(codes)); }
                if !gone.is_empty() { for k in &gone { have.invites.remove(k); } out.push(SibMsg::InvitesGone(gone)); }
                // My GIF library.
                let lib: Vec<crate::gifs::GifEntry> = st.ext7.get("gifs").unwrap_or_default();
                for g in &lib { if have.gifs.insert(g.id) { out.push(SibMsg::GifRef(g.clone())); } }
                let gone: Vec<[u8; 32]> = have.gifs.iter().filter(|id| !lib.iter().any(|g| g.id == **id)).copied().collect();
                for id in gone { have.gifs.remove(&id); out.push(SibMsg::GifGone(id)); }
                let snap = self.profile_snapshot(&st);
                let pd = *blake3::hash(&postcard::to_allocvec(&snap).unwrap_or_default()).as_bytes();
                if have.profile != pd { have.profile = pd; out.push(SibMsg::ProfileAt(Box::new(snap))); }
                st.ext7.set(&key, &have);
                out
            };
            if msgs.is_empty() { continue; }
            for m in &msgs { self.sib_enqueue(dev, m); }
            self.save();
        }
    }

    /// Deliver the queue: one stream per sibling, each frame acknowledged.
    async fn sib_flush(self: &Arc<Self>) {
        let Some(key) = self.sib_key() else { return };
        let me = my_dev(&self.st());
        let q: Vec<SibQueued> = self.st().ext7.get(SIB_Q).unwrap_or_default();
        if q.is_empty() { return; }
        let devs = self.my_devices();
        let targets: HashSet<u32> = q.iter().map(|x| x.to).collect();
        let old = self.sib_key_old();
        let main = self.transport.onion();
        for (dev, with_old) in targets.into_iter().flat_map(|d| [(d, true), (d, false)]) {
            // Never the main address: it may well be answered by this very device.
            let Some(onion) = devs.devs.iter().find(|d| d.dev == dev).map(|d| d.onion.clone()).filter(|o| !o.is_empty() && *o != main) else { continue };
            let items: Vec<SibQueued> = q.iter().filter(|x| x.to == dev && x.old_key == with_old).cloned().collect();
            if items.is_empty() { continue; }
            let k = if with_old { match old { Some(o) => o, None => key } } else { key };
            let acked = self.sib_send(&onion, &k, me, &items).await;
            if acked.is_empty() { continue; }
            self.sib_heard(dev);
            let mut st = self.st();
            let mut now_q: Vec<SibQueued> = st.ext7.get(SIB_Q).unwrap_or_default();
            now_q.retain(|x| !acked.contains(&x.seq));
            st.ext7.set(SIB_Q, &now_q);
            drop(st);
            self.save();
        }
        // A device removed from the list: drop what was waiting for it.
        let known: HashSet<u32> = devs.devs.iter().map(|d| d.dev).collect();
        let mut st = self.st();
        let mut now_q: Vec<SibQueued> = st.ext7.get(SIB_Q).unwrap_or_default();
        let before = now_q.len();
        now_q.retain(|x| known.contains(&x.to));
        if now_q.len() != before { st.ext7.set(SIB_Q, &now_q); }
    }

    async fn sib_send(&self, onion: &str, key: &[u8; 32], me: u32, items: &[SibQueued]) -> HashSet<u64> {
        let mut acked = HashSet::new();
        let Ok(Ok(mut io)) = timeout(crate::node::DIAL_TIMEOUT, self.transport.connect(onion)).await else { return acked };
        if write_wire(&mut io, &Wire::SibHi { tag: Self::sib_tag(key), dev: me }).await.is_err() { return acked; }
        for it in items.iter().take(500) {
            if let Ok(SibMsg::GifRef(entry)) = postcard::from_bytes::<SibMsg>(&it.data) {
                // The file, in parts (a frame holds at most 1 MB). Gone since? Send nothing: it's skipped below.
                let Ok(bytes) = std::fs::read(self.gif_path(&entry.id)) else { acked.insert(it.seq); continue };
                let parts: Vec<&[u8]> = if bytes.is_empty() { vec![&[][..]] } else { bytes.chunks(GIF_PART).collect() };
                let total = parts.len() as u32;
                for (index, part) in parts.into_iter().enumerate() {
                    let m = SibMsg::GifPart { entry: entry.clone(), index: index as u32, total, data: part.to_vec() };
                    let Some(data) = postcard::to_allocvec(&m).ok().and_then(|p| Self::sib_seal(key, it.seq, &p)) else { return acked };
                    if write_wire(&mut io, &Wire::SibFrame { seq: it.seq, data }).await.is_err() { return acked; }
                }
                continue;
            }
            if it.data.len() > SIB_PART {
                // Too big for one frame: in parts (otherwise it failed every time and nothing queued
                // after it ever reached the other device).
                let parts: Vec<&[u8]> = it.data.chunks(SIB_PART).collect();
                let total = parts.len() as u32;
                for (index, part) in parts.into_iter().enumerate() {
                    let m = SibMsg::Part { index: index as u32, total, data: part.to_vec() };
                    let Some(data) = postcard::to_allocvec(&m).ok().and_then(|p| Self::sib_seal(key, it.seq, &p)) else { return acked };
                    if write_wire(&mut io, &Wire::SibFrame { seq: it.seq, data }).await.is_err() { return acked; }
                }
                continue;
            }
            let Some(data) = Self::sib_seal(key, it.seq, &it.data) else { continue };
            if write_wire(&mut io, &Wire::SibFrame { seq: it.seq, data }).await.is_err() { return acked; }
        }
        let want = items.len().min(500);
        while acked.len() < want {
            match timeout(Duration::from_secs(30), read_wire(&mut io)).await {
                Ok(Ok(Some(Wire::Ack { n }))) => { acked.insert(n); }
                _ => break,
            }
        }
        acked
    }

    /// A stream from one of my other devices.
    /// The sibling key before the last rotation, while it's still accepted.
    fn sib_key_old(&self) -> Option<[u8; 32]> { self.st().ext7.get::<([u8; 32], u64)>(SIB_KEY_OLD).filter(|(_, until)| now() < *until).map(|(k, _)| k) }
    fn sib_keys(&self) -> Vec<[u8; 32]> { self.sib_key().into_iter().chain(self.sib_key_old()).collect() }
    pub(crate) fn on_sib_hi(&self, tag: [u8; 16], dev: u32, kind: &mut Kind) -> bool {
        if !self.sib_keys().iter().any(|k| Self::sib_tag(k) == tag) || dev == my_dev(&self.st()) { return false; }
        // Devices in my list, or (with the CURRENT key only) a device that just signed in from the
        // cloud and is introducing itself. An unlinked device only has an old key.
        let listed = self.my_devices().devs.iter().any(|d| d.dev == dev);
        let current = self.sib_key().map_or(false, |k| Self::sib_tag(&k) == tag);
        if !listed && !current { return false; }
        *kind = Kind::Sibling(dev);
        true
    }
    pub(crate) async fn on_sib_frame(self: &Arc<Self>, dev: u32, seq: u64, data: Vec<u8>, conn: &Arc<Conn>) -> bool {
        let Some(plain) = self.sib_keys().iter().find_map(|k| Self::sib_open(k, seq, &data)) else { return false };
        self.sib_heard(dev);
        match postcard::from_bytes::<SibMsg>(&plain) {
            Ok(SibMsg::GifPart { entry, index, total, data }) => {
                if !self.gif_part(dev, entry, index, total, &data) { return true; } // more to come
            }
            Ok(SibMsg::Part { index, total, data }) => {
                if total == 0 || total > 64 || index >= total { return self.send_wire(conn, &Wire::Ack { n: seq }).await; }
                let whole = {
                    let mut g = sib_parts().lock().unwrap();
                    let k = (self.dir.clone(), dev, seq);
                    let v = g.entry(k.clone()).or_insert_with(|| vec![None; total as usize]);
                    if v.len() != total as usize { *v = vec![None; total as usize]; }
                    v[index as usize] = Some(data);
                    if v.iter().all(|x| x.is_some()) { g.remove(&k).map(|v| v.into_iter().flatten().flatten().collect::<Vec<u8>>()) } else { None }
                };
                let Some(whole) = whole else { return true }; // more to come
                if let Ok(m) = postcard::from_bytes::<SibMsg>(&whole) { if !matches!(m, SibMsg::Part { .. } | SibMsg::GifPart { .. }) { self.apply_sib(dev, m); } }
            }
            Ok(m) => self.apply_sib(dev, m),
            Err(_) => {}
        }
        self.send_wire(conn, &Wire::Ack { n: seq }).await
    }

    /// A part of a GIF from my other device. Returns true when the GIF is complete (or can't be used).
    fn gif_part(&self, from: u32, entry: crate::gifs::GifEntry, index: u32, total: u32, data: &[u8]) -> bool {
        if total == 0 || total as usize > crate::gifs::MAX_GIF / GIF_PART + 1 || index >= total { return true; }
        let path = self.gif_path(&entry.id);
        let part = path.with_extension("part");
        if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
        let ok = if index == 0 { std::fs::write(&part, data).is_ok() } else {
            use std::io::Write;
            std::fs::OpenOptions::new().append(true).open(&part).and_then(|mut f| f.write_all(data)).is_ok()
        };
        if !ok { let _ = std::fs::remove_file(&part); return true; }
        if index + 1 < total { return false; }
        // Complete: the right file? Then it's in my library here too.
        let good = std::fs::read(&part).map_or(false, |b| *blake3::hash(&b).as_bytes() == entry.id && b.len() <= crate::gifs::MAX_GIF);
        if good && std::fs::rename(&part, &path).is_ok() { self.gif_add_local(entry.clone()); } else { let _ = std::fs::remove_file(&part); }
        let mut st = self.st();
        let key = sync_key(from);
        let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
        have.gifs.insert(entry.id);
        st.ext7.set(&key, &have);
        true
    }
    fn apply_sib(self: &Arc<Self>, from: u32, m: SibMsg) {
        let key = sync_key(from);
        match m {
            SibMsg::Alive(_) | SibMsg::Part { .. } => {}
            SibMsg::Pins(p, at) => {
                let took = { let mut st = self.st(); let t = crate::pins::take_pins(&mut st, p, at); if t { st.ext7.set(&format!("sib_pins:{from}"), &at); } t };
                if took { self.save(); self.emit(crate::node::Event::SettingsChanged); }
            }
            SibMsg::Settings(s, at) => {
                let merged = {
                    let mut st = self.st();
                    // Only a newer change than mine.
                    if at <= st.ext7.get::<u64>("settings_at").unwrap_or(0) { return; }
                    st.ext7.set("settings_at", &at);
                    let mut new = *s;
                    // What stays per device.
                    new.data_dir = st.settings.data_dir.clone();
                    new.attachments_dir = st.settings.attachments_dir.clone();
                    new.voice.input_device = st.settings.voice.input_device.clone();
                    new.voice.output_device = st.settings.voice.output_device.clone();
                    new.status = st.settings.status;
                    st.settings = new;
                    let d = settings_digest(&st.settings);
                    st.ext7.set(&format!("sib_set:{from}"), &d); // (don't send it straight back)
                    d
                };
                let _ = merged;
                self.save();
                self.emit(crate::node::Event::SettingsChanged);
            }
            SibMsg::Devices(l) => {
                let mine = self.my_devices();
                if l.ver <= mine.ver {
                    // An older list, but the sender knows its own entry best (a device that just signed in
                    // from the cloud started from an older copy): take that, and tell everyone.
                    let Some(theirs) = l.devs.iter().find(|e| e.dev == from).cloned() else { return };
                    if mine.devs.iter().any(|e| *e == theirs) { return; }
                    let mut m = mine;
                    if m.devs.len() >= MAX_DEVICES && !m.devs.iter().any(|e| e.dev == from) { return; }
                    m.devs.retain(|e| e.dev != from);
                    m.devs.push(theirs);
                    m.ver = m.ver.max(l.ver) + 1;
                    self.set_my_devices(m, true);
                    return;
                }
                // Keep my own entry right (my address is mine to say).
                let me = my_dev(&self.st());
                let mut l = l;
                let onion = self.own_onion();
                let fix = l.devs.iter_mut().find(|e| e.dev == me).map_or(false, |e| { let f = !onion.is_empty() && e.onion != onion; if f { e.onion = onion.clone(); } f });
                if fix { l.ver += 1; }
                self.set_my_devices(l, fix);
            }
            SibMsg::Contact(c, ch) => {
                let id = c.id;
                {
                    let mut st = self.st();
                    if !st.contacts.contains_key(&id) {
                        st.contacts.insert(id, *c);
                        if !ch.is_empty() { st.ext7.set(&chains_key(&id), &ch); }
                    } else if let Some(x) = st.contacts.get_mut(&id) {
                        // Already here: only what's not per-device.
                        if x.request != c.request { x.request = c.request; }
                    }
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.contacts.insert(id, st.contacts[&id].request);
                    st.ext7.set(&key, &have);
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            SibMsg::Request { id, state } => {
                {
                    let mut st = self.st();
                    let Some(c) = st.contacts.get_mut(&id) else { return };
                    c.request = state;
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.contacts.insert(id, state);
                    st.ext7.set(&key, &have);
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            SibMsg::ContactProfile { id, profile, card, pronouns } => {
                {
                    let mut st = self.st();
                    let Some(c) = st.contacts.get_mut(&id) else { return }; // not a contact here yet
                    c.profile = *profile;
                    match card { Some(ci) => { st.ext.cards.insert(id, ci); } None => { st.ext.cards.remove(&id); } }
                    let mut m: HashMap<PublicId, String> = st.ext7.get("fpronouns").unwrap_or_default();
                    if pronouns.trim().is_empty() { m.remove(&id); } else { m.insert(id, pronouns); }
                    st.ext7.set("fpronouns", &m);
                    // Mark it as in step with this sibling so I don't echo it straight back.
                    let card = st.ext.cards.get(&id).cloned();
                    let pron = m.get(&id).cloned().unwrap_or_default();
                    let dig = *blake3::hash(&postcard::to_allocvec(&(&st.contacts[&id].profile, &card, &pron)).unwrap_or_default()).as_bytes();
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.cprof.insert(id, dig);
                    st.ext7.set(&key, &have);
                }
                self.save();
                self.emit(Event::ContactUpdated(id));
            }
            SibMsg::Dm(msg) => {
                let (cid, mid) = (msg.contact, msg.id);
                let fresh = {
                    let mut st = self.st();
                    // A stale sibling may resend a message I've since deleted: refuse tombstoned ids.
                    if Inner::is_tombstoned(&st, &cid, &mid) || !st.contacts.contains_key(&cid) || st.messages.iter().any(|m| m.id == mid && m.contact == cid) { false } else {
                        let at = msg.sent_at;
                        let pos = st.messages.iter().rposition(|m| m.sent_at <= at).map_or(0, |p| p + 1);
                        st.messages.insert(pos, *msg);
                        if let Some(c) = st.contacts.get_mut(&cid) { c.last_activity = c.last_activity.max(at); }
                        let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                        have.msgs.insert(mid);
                        st.ext7.set(&key, &have);
                        true
                    }
                };
                if fresh { self.save(); self.emit(Event::Message(cid, mid)); }
            }
            SibMsg::DeleteDm(cid, mid) => {
                {
                    let mut st = self.st();
                    st.messages.retain(|m| !(m.id == mid && m.contact == cid));
                    Inner::tombstone(&mut st, cid, mid);
                    // Mark it known for this sibling, and don't resend the DM back to it.
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.tombs.insert(mid);
                    have.msgs.insert(mid);
                    st.ext7.set(&key, &have);
                }
                self.save();
                self.emit(Event::MessageDeleted(cid, mid));
            }
            SibMsg::Server { file, layout, keys, left, muted } => {
                let id = file.id();
                {
                    let mut st = self.st();
                    let blank = |f: ServerFile| ServerState { file: f, muted, last_read: Default::default(), synced: Default::default(), mentions: vec![], left };
                    let mut theirs = *file;
                    theirs.layout = layout;
                    let theirs_digest = server_digest(&blank(theirs.clone()), keys.as_ref());
                    match st.servers.iter().position(|s| s.file.id() == id) {
                        None => {
                            st.servers.push(blank(theirs));
                            if let Some(k) = keys { st.ext.server_keys.insert(id, k); }
                        }
                        Some(i) => {
                            let cur_epoch = st.ext.server_keys.get(&id).map_or(0, |k| k.epoch);
                            let newer_key = keys.as_ref().map_or(false, |k| k.epoch > cur_epoch);
                            let s = &mut st.servers[i];
                            s.file.merge_tickets(theirs.tickets.clone());
                            if reaper_core::server::accept_meta(&s.file.meta, &theirs.meta) { s.file.meta = theirs.meta.clone(); }
                            if let Some(l) = theirs.layout.clone() { if s.file.layout.is_none() || s.file.accept_layout(&l) { s.file.layout = Some(l); } }
                            if newer_key { s.file.key = theirs.key; }
                            s.left = left;
                            s.muted = muted;
                            if newer_key { if let Some(k) = keys { st.ext.server_keys.insert(id, k); } }
                            else if let Some(k) = keys { let e = st.ext.server_keys.entry(id).or_default(); if e.bulletin.is_none() { e.bulletin = k.bulletin; } }
                        }
                    }
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.servers.insert(id, theirs_digest);
                    st.ext7.set(&key, &have);
                }
                self.save();
                self.emit(Event::Server(id));
            }
            SibMsg::ServerMsgs { id, msgs } => {
                let fresh = {
                    let mut st = self.st();
                    let ids: Vec<[u8; 16]> = msgs.iter().map(|m| m.id).collect();
                    let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
                    // From my own device: vouched for, like the host's own copy.
                    let fresh = s.file.merge_from_host(msgs);
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.srv_msgs.extend(ids);
                    st.ext7.set(&key, &have);
                    !fresh.is_empty()
                };
                if fresh { self.save(); self.emit(Event::Server(id)); }
            }
            SibMsg::Ring { peer, call_id, caller_dev } => {
                if self.st().contacts.get(&peer).map_or(false, |c| c.accepted() && !c.blocked) { self.ring_here(peer, call_id, caller_dev); }
            }
            SibMsg::RingStop(call_id) => self.ring_stopped(call_id),
            SibMsg::History(h) => {
                self.history.sib_told.lock().unwrap().insert((from, h.server, h.version)); // (they have it: not sent back)
                let id = h.server;
                self.on_history_head(id, *h);
            }
            SibMsg::HistoryAsk { id, want } => {
                let blobs = self.hist_read(id, &want, 500 * 1024);
                if !blobs.is_empty() { self.sib_enqueue(from, &SibMsg::HistoryBlobs { id, blobs }); self.sib_kick(); }
            }
            SibMsg::HistoryBlobs { id, blobs } => self.on_history_data(id, blobs),
            SibMsg::GifGone(id) => {
                self.gif_remove_local(&id);
                let mut st = self.st();
                let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                have.gifs.remove(&id);
                st.ext7.set(&key, &have);
            }
            SibMsg::GifRef(_) | SibMsg::GifPart { .. } => {}
            SibMsg::InvitesAdd(list) => {
                {
                    let mut st = self.st();
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    for p in list.into_iter().take(500) {
                        have.invites.insert(p.invite.invite_x25519);
                        if !st.pending_invites.iter().any(|x| x.invite.invite_x25519 == p.invite.invite_x25519) { st.pending_invites.push(p); }
                    }
                    st.ext7.set(&key, &have);
                }
                self.save();
            }
            SibMsg::InvitesGone(keys) => {
                {
                    let mut st = self.st();
                    st.pending_invites.retain(|p| !keys.contains(&p.invite.invite_x25519));
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    for k in &keys { have.invites.remove(k); }
                    st.ext7.set(&key, &have);
                }
                self.save();
            }
            SibMsg::NewKey(k) => {
                let mut st = self.st();
                if let Some(old) = st.ext7.get::<[u8; 32]>(SIB_KEY) { if old != k { st.ext7.set(SIB_KEY_OLD, &(old, now() + 86_400)); } }
                st.ext7.set(SIB_KEY, &k);
                drop(st);
                self.save();
            }
            SibMsg::Relay { friend, frames } => {
                if !self.is_cloud_writer() || frames.len() > 2000 { return; }
                {
                    let mut st = self.st();
                    let mut r: Relayed = st.ext7.get(&relay_key(&friend)).unwrap_or_default();
                    if frames.is_empty() { r.remove(&from); } else { r.insert(from, frames); }
                    if r.is_empty() { st.ext7.kv.remove(&relay_key(&friend)); } else { st.ext7.set(&relay_key(&friend), &r); }
                }
                self.save();
            }
            SibMsg::LeftServer(id) => {
                {
                    let mut st = self.st();
                    // Like leaving here: a group DM is kept as "left" (without its messages), a server is forgotten.
                    let group = st.servers.iter().any(|s| s.file.id() == id && reaper_core::server::is_group(&s.file.meta.name));
                    if group { if let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) { s.left = true; s.file.messages.clear(); s.mentions.clear(); } }
                    else { st.servers.retain(|s| s.file.id() != id); }
                    let mut have: SibSync = st.ext7.get(&key).unwrap_or_default();
                    have.servers.remove(&id);
                    st.ext7.set(&key, &have);
                }
                self.save();
                self.emit(Event::Server(id));
            }
            SibMsg::Profile(p) => {
                // Legacy sibling (pre-versioning): only fill in a profile I don't have yet, so an old
                // copy can never clobber a newer one. Updated devices send ProfileAt instead.
                let mut st = self.st();
                if st.profile.username.trim().is_empty() { st.profile = *p; drop(st); self.save(); self.emit(Event::Transfer); }
            }
            SibMsg::ProfileAt(snap) => { self.clone().adopt_profile(*snap); }
        }
    }
}

// ---------------- linking (see transfer.rs) ----------------

/// Old device, linking: what goes into the bundle for the new device, and the changes here.
pub(crate) fn prepare_link(i: &Arc<Inner>, bundle: &mut State, new_dev: u32) {
    let key = i.ensure_sib_key();
    let mut l = i.my_devices();
    let me = my_dev(&i.st());
    // My entry: this device's own address (not the main one, which the new device will host too).
    let own = i.own_onion();
    if let Some(e) = l.devs.iter_mut().find(|e| e.dev == me) { if !own.is_empty() { e.onion = own; } }
    // The account's main address: the new device hosts it too, so whichever is online answers.
    bundle.ext7.set(MAIN_KEY_FILES, &i.main_key_files());

    l.devs.push(DeviceEntry { dev: new_dev, onion: String::new(), name: format!("Device {}", l.devs.len() + 1), added: now() });
    l.ver += 1;
    // The new device starts with everything I have, and so do I with it.
    let snap = snapshot(bundle);
    bundle.ext7.set(MY_DEV, &new_dev);
    bundle.ext7.set(SIB_KEY, &key);
    bundle.ext7.set(MY_DEVICES, &l);
    bundle.ext7.set(&sync_key(me), &snap);
    bundle.ext7.kv.remove(SIB_Q);
    bundle.ext7.kv.retain(|k, _| !k.starts_with("sib_sync:") || *k == sync_key(me));
    i.st().ext7.set(&sync_key(new_dev), &snap);
    // Its address isn't known yet: friends hear about it once it has started (it announces itself).
    i.set_my_devices(l, false);
}
/// A device number nobody in the list has.
pub(crate) fn new_device_number(i: &Inner) -> u32 {
    let used: Vec<u32> = i.my_devices().devs.iter().map(|d| d.dev).collect();
    loop { let n = rand::rngs::OsRng.next_u32(); if n != 0 && !used.contains(&n) { return n; } }
}
/// New device: a linked bundle (not a moved account).
pub(crate) fn is_linked(st: &State) -> bool { my_dev(st) != 0 && st.ext7.get::<[u8; 32]>(SIB_KEY).is_some() }

trait IsEmpty { fn is_empty(&self) -> bool; }
impl IsEmpty for DevChains { fn is_empty(&self) -> bool { postcard::to_allocvec(self).map_or(true, |b| b.len() <= 2) } }

/// An account copy from the cloud becomes a NEW device of that account (never a copy of an existing
/// one: their message chains would fork). Its own Tor address is filled in when it starts.
pub(crate) fn join_as_new_device(st: &mut State) {
    let mut l: DeviceList = st.ext7.get(MY_DEVICES).unwrap_or_else(|| DeviceList { ver: 0, devs: vec![DeviceEntry { dev: my_dev(st), onion: st.my_onion.clone(), name: "Device 1".into(), added: 0 }] });
    let n = loop { let n = rand::rngs::OsRng.next_u32(); if n != 0 && !l.devs.iter().any(|d| d.dev == n) { break n; } };
    l.devs.push(DeviceEntry { dev: n, onion: String::new(), name: format!("Device {}", l.devs.len() + 1), added: now() });
    l.ver += 1;
    st.ext7.set(MY_DEV, &n);
    st.ext7.set(MY_DEVICES, &l);
    st.ext7.kv.retain(|k, _| !(k.starts_with("sib_sync:") || k.starts_with("relay:") || k.starts_with("devsent:")) && k != SIB_Q);
}
/// Before an account copy goes to the cloud: the account has a sibling key and a device list (so a
/// device signing in from it can join the others).
pub(crate) fn ready_for_cloud_copy(i: &Arc<Inner>) {
    i.ensure_sib_key();
    let mut l = i.my_devices();
    let me = my_dev(&i.st());
    let onion = i.own_onion();
    let mut changed = i.st().ext7.get::<DeviceList>(MY_DEVICES).is_none();
    if let Some(e) = l.devs.iter_mut().find(|e| e.dev == me) { if e.onion != onion && !onion.is_empty() { e.onion = onion; changed = true; l.ver += 1; } }
    if changed { i.st().ext7.set(MY_DEVICES, &l); i.save(); }
}
/// Strip what stays on one device from an account copy.
/// A new device: put the main address's key where Tor looks for it (before Tor starts), then drop
/// it from the state. Only files under tor/state/keystore/hss/reaper, nothing that climbs out.
pub(crate) fn install_main_key(dir: &std::path::Path, st: &mut State) {
    let files: Vec<(String, Vec<u8>)> = st.ext7.get(MAIN_KEY_FILES).unwrap_or_default();
    st.ext7.kv.remove(MAIN_KEY_FILES);
    for (rel, b) in files {
        if !rel.starts_with("tor/state/keystore/hss/reaper/") || rel.split('/').any(|c| c == ".." || c.is_empty()) { continue; }
        let p = dir.join(&rel);
        if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
        let _ = std::fs::write(&p, &b);
        // arti refuses key stores other users could read (Linux/macOS): private folders and file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            let mut d = p.parent();
            while let Some(x) = d { if x == dir { break; } let _ = std::fs::set_permissions(x, std::fs::Permissions::from_mode(0o700)); d = x.parent(); }
        }
    }
}
pub(crate) fn strip_device_local(st: &mut State) {
    st.ext7.kv.retain(|k, _| !(k.starts_with("sib_sync:") || k.starts_with("relay:") || k.starts_with("devsent:")) && k != SIB_Q && k != SIB_KEY_OLD);
}
