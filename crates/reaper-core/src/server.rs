//! Small group servers (max 20 members; group DMs are servers too). A server is a shareable FILE:
//!   * a random 32-byte server key (holding the file = being invited),
//!   * signed metadata: name, icon, owner, members (id + name + Tor address), channels, bans,
//!   * the last 100 messages of every channel, in clear text inside the (encrypted) file.
//!
//! Members talk directly to each other over Tor. Every packet is sealed with the server key and
//! every message is signed by its author's identity key, so other members can't forge each other.
//! Settings (name, icon, channels, bans) are signed by the owner and versioned. Membership is a set
//! of self-signed tickets: anyone holding the file can join (if there's room and they aren't
//! banned), and everyone can leave or update their own name/address. Tickets merge without
//! conflicts, so people joining at the same time never undo each other.
use crate::identity::{Identity, PublicId};
use crate::{Error, Result};
use argon2::Argon2;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use chacha20poly1305::{aead::{Aead, KeyInit}, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};

/// Most members a server (or group DM) can have. Every member needs a version that agrees on this:
/// an older one (5) would only count the first 5.
pub const MAX_MEMBERS: usize = 20;
/// Most people in a group DM (you + 9). Groups are smaller than servers on purpose.
pub const MAX_GROUP_MEMBERS: usize = 10;
pub const KEEP_PER_CHANNEL: usize = 100;
/// Minigame moves kept per channel in cloud storage (on top of its messages; see `cloud_cut`).
pub const KEEP_GAME_STEPS: usize = 600;
/// Messages kept per channel on a device: the whole history (nothing is ever dropped in practice).
/// `KEEP_PER_CHANNEL` / `KEEP_THREADS` apply to cloud copies.
pub const KEEP_ON_DEVICE: usize = 5_000_000;
pub const MAX_CHANNELS: usize = 20;
pub const MAX_ICON: usize = 96 * 1024;
pub const MAX_MSG: usize = 4000;
const FILE_MAGIC: &[u8; 7] = b"RPRSRV1";
const STR_PLAIN: &str = "anarchia-srv1:";
const STR_ENC: &str = "anarchia-srv1e:";
/// From when the app was called Reaper (still accepted).
const OLD_STR_PLAIN: &str = "reaper-srv1:";
const OLD_STR_ENC: &str = "reaper-srv1e:";

pub type ServerId = [u8; 16];
pub type ChannelId = [u8; 8];

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Member { pub id: PublicId, pub name: String, pub onion: String }

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Channel { pub id: ChannelId, pub name: String }

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct ServerMeta {
    pub server: ServerId,
    pub version: u64,
    pub name: String,
    pub icon: Option<Vec<u8>>,
    pub owner: PublicId,
    pub channels: Vec<Channel>,
    pub banned: Vec<PublicId>,
    /// Signed by the owner (only the owner can change these settings).
    pub sig: Vec<u8>,
}

/// A member's own, self-signed entry. Joining, leaving and updating your name/address are all
/// done by publishing a new ticket with a higher `seq`; nobody can forge someone else's.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct MemberTicket {
    pub server: ServerId,
    pub member: Member,
    /// When they (first) joined. Decides who's in if more than 5 try to join at once.
    pub joined_at: u64,
    pub seq: u64,
    pub left: bool,
    pub sig: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct ServerMsg {
    pub id: [u8; 16],
    pub channel: ChannelId,
    pub author: PublicId,
    pub author_name: String,
    pub sent_at: u64,
    pub body: String,
    pub sig: Vec<u8>,
}

/// What members send each other (sealed with the server key).
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum Packet {
    Meta(ServerMeta),
    Tickets(Vec<MemberTicket>),
    Msgs(Vec<ServerMsg>),
    /// Author deleted their message.
    Delete { id: [u8; 16], author: PublicId, sig: Vec<u8> },
    /// End of a sync push; the receiver answers with its own `Done` once everything is stored.
    Done,
    // ---- appended in v3 ----
    /// The owner rotated the server key (after a kick/ban). Sealed with the OLD key; the new key is
    /// inside `boxes`, one per remaining member, sealed to that member's identity key. Signed by the owner.
    Rekey(Rekey),
    /// Where the owner's bulletin file is (in the owner's cloud) and the key that opens it. Signed by the owner.
    Bulletin { ep: crate::mailbox::Endpoint, key: [u8; 32], sig: Vec<u8> },
    /// I opened / still have open / closed a thread (community servers). Sent to the owner and the
    /// people who have the thread open.
    ThreadPresence { thread: [u8; 16], open: bool },
    /// Answer to an open: who else has the thread open (connect to them too), or `full` = 30 people
    /// are in it already, try again when someone leaves.
    ThreadRoster { thread: [u8; 16], open: Vec<PublicId>, full: bool },
    /// Where my ping mailbox is (to the owner, who lists it in the bulletin).
    Mailbox(MailboxLink),
    /// I joined / am still in / left a voice channel (sent to every member, repeated while I'm in it).
    VoiceState { channel: ChannelId, joined: bool },
    /// 20 ms of my voice in a voice channel (encoded by the app), straight to each other participant.
    Voice { channel: ChannelId, seq: u64, data: Vec<u8> },
    // ---- appended in v4 ----
    /// Roles, categories, extra channels and bans (signed by the owner or someone allowed to).
    Layout(Layout),
    /// Send me attachment `att` (one I posted, kept on my device) from byte `start`.
    FileReq { att: [u8; 16], start: u64 },
    /// A piece of an attachment (encrypted with the attachment's own key, see `ServerAtt`).
    FileData { att: [u8; 16], offset: u64, total: u64, data: Vec<u8> },
    /// I don't have that attachment (any more).
    FileGone { att: [u8; 16] },
    /// A member's profile picture (signed by them), for members who aren't their friends.
    Pic(MemberPic),
    /// The thread is full: may I read its last messages (read-only)?
    ThreadPeek { thread: [u8; 16] },
    /// Answer: its last (up to `PEEK_MSGS`) text messages, or `busy` = not now.
    ThreadPeekReply { thread: [u8; 16], msgs: Vec<ServerMsg>, busy: bool },
    /// A new thread from someone with no cloud file (sent to members directly, paced); members
    /// who keep a cloud file list it in theirs.
    RelayThread(ServerMsg),
    /// A camera (`track` 1) or screen-share (2) frame in a voice channel / thread call (JPEG).
    GroupMedia { channel: ChannelId, track: u8, seq: u64, data: Vec<u8> },
    /// I'm closing the app: show me as disconnected now.
    Bye,
    /// A member's profile card (name font/colour, status text, banner), signed by them.
    Card(MemberCard),
    /// "I joined": a comment on the host's bulletin with my signed member entry (how to reach me
    /// over Tor) and my member file's link if I keep one. Members read these too, so newcomers are
    /// found without the host and without anyone passing them on.
    Joined { ticket: MemberTicket, link: Option<MailboxLink> },
    // ---- appended in v5 ----
    /// Who's in which voice channel right now? (Sent when I open a server; anyone who knows answers.)
    VoiceAsk,
    /// Answer: the people I know are in each voice channel (me included if I am).
    VoiceRoster(Vec<(ChannelId, Vec<PublicId>)>),
    /// I don't have this thread open, but these people do (as far as I know): try them.
    ThreadKnown { thread: [u8; 16], open: Vec<PublicId> },
    /// Where pings can wait for me when I can't be reached: my identity inbox (a commentable file in
    /// my cloud), signed by me. Only shared if I turned "receive server pings through my cloud" on.
    PingInbox(MailboxLink),
    /// Repository channels (see docs/git-channels.md): I keep (or stopped keeping) a copy.
    GitFollow { channel: ChannelId, on: bool },
    /// The branches I have, each signed by whoever pushed it.
    GitRefs { channel: ChannelId, refs: Vec<RefUpdate> },
    /// Send me these commits (and what they need that I lack; I have `haves`).
    GitWant { channel: ChannelId, wants: Vec<String>, haves: Vec<String> },
    /// Git objects: (1 commit, 2 tree, 3 blob, 4 tag; raw data). Their ids are recomputed on arrival.
    GitObjects { channel: ChannelId, objs: Vec<(u8, Vec<u8>)> },
    // ---- appended (older messages on request) ----
    /// Someone scrolled up past what they have: the messages of `channel` before this one (time, id).
    OlderReq { channel: ChannelId, before: (u64, [u8; 16]) },
    /// Answer: up to 100 of them, the ones closest to it, and whether I have still older ones.
    Older { channel: ChannelId, msgs: Vec<ServerMsg>, more: bool },
    // ---- appended (imported history, see `history`) ----
    /// The owner brought in old messages from elsewhere: what there is (signed by the owner).
    HistoryHead(crate::history::HistoryHead),
    /// Send me these blobs of it.
    HistoryReq(Vec<crate::history::BlobId>),
    /// The ones I have (each is checked against its name).
    HistoryData(Vec<Vec<u8>>),
}

/// A branch of a repository channel moved: signed by the member who pushed it there.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct RefUpdate { pub name: String, pub oid: String, pub prev: String, pub pusher: PublicId, pub at: u64, pub sig: Vec<u8> }
fn ref_bytes(server: &ServerId, ch: &ChannelId, name: &str, oid: &str, prev: &str, at: u64) -> Vec<u8> { postcard::to_allocvec(&(b"anarchia-git-ref", server, ch, name, oid, prev, at)).unwrap() }
impl RefUpdate {
    pub fn new(me: &Identity, server: &ServerId, ch: &ChannelId, name: &str, oid: &str, prev: &str, at: u64) -> RefUpdate {
        RefUpdate { name: name.into(), oid: oid.into(), prev: prev.into(), pusher: me.public(), at, sig: me.sign(&ref_bytes(server, ch, name, oid, prev, at)) }
    }
    pub fn verify(&self, server: &ServerId, ch: &ChannelId) -> bool {
        self.name.len() <= 200 && !self.name.contains("..") && self.name.starts_with("heads/") && self.oid.len() == 40 && self.prev.len() <= 40
            && self.pusher.verify(&ref_bytes(server, ch, &self.name, &self.oid, &self.prev, self.at), &self.sig).is_ok()
    }
}
/// Messages a full thread's member hands out as a read-only preview.
pub const PEEK_MSGS: usize = 30;

/// A member's profile card for people who aren't their friends: name font and colour, status
/// text, banner (empty = none). Signed by them; newest `at` wins.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct MemberCard {
    pub member: PublicId, pub at: u64, pub card: crate::protocol::CardInfo, pub bio: String, pub pronouns: String, pub banner: Vec<u8>,
    /// Where this member's full profile bundle lives in their own cloud (share endpoint + the key
    /// that opens it), so other members can fetch their latest pfp/banner/bio while they're offline.
    /// Signed, so it can't be forged; `None` = they have no cloud (P2P only).
    #[serde(default)]
    pub cloud: Option<(crate::mailbox::Endpoint, [u8; 32])>,
    pub sig: Vec<u8>,
}
fn card_bytes(member: &PublicId, at: u64, card: &crate::protocol::CardInfo, bio: &str, pronouns: &str, banner: &[u8], cloud: &Option<(crate::mailbox::Endpoint, [u8; 32])>) -> Vec<u8> { postcard::to_allocvec(&(b"anarchia-member-card", member, at, card, bio, pronouns, blake3::hash(banner).as_bytes(), cloud)).unwrap() }
impl MemberCard {
    pub fn new(me: &Identity, at: u64, card: crate::protocol::CardInfo, bio: String, pronouns: String, banner: Vec<u8>, cloud: Option<(crate::mailbox::Endpoint, [u8; 32])>) -> MemberCard { let sig = me.sign(&card_bytes(&me.public(), at, &card, &bio, &pronouns, &banner, &cloud)); MemberCard { member: me.public(), at, card, bio, pronouns, banner, cloud, sig } }
    pub fn verify(&self) -> bool { self.banner.len() <= crate::protocol::MAX_CARD_IMAGE && self.card.status_text.len() <= 512 && self.bio.len() <= 4096 && self.pronouns.len() <= 160 && self.member.verify(&card_bytes(&self.member, self.at, &self.card, &self.bio, &self.pronouns, &self.banner, &self.cloud), &self.sig).is_ok() }
}

/// A member's self-published profile bundle, sealed in their cloud with their public-profile key.
/// Both parts are individually signed by the member, so a fetcher runs them through the ordinary
/// `take_member_card` / `take_member_pic` paths (verify + newer-wins) exactly as if they arrived P2P.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct MemberProfileBundle { pub card: Option<MemberCard>, pub pic: Option<MemberPic> }

/// A member's profile picture, signed by them, so it can travel through anyone (P2P, the host's
/// bulletin, member files) without being forged. Empty `pic` = they removed it.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct MemberPic { pub member: PublicId, pub server: Option<ServerId>, pub at: u64, pub pic: Vec<u8>, pub sig: Vec<u8> }
fn pic_bytes(member: &PublicId, server: &Option<ServerId>, at: u64, pic: &[u8]) -> Vec<u8> { postcard::to_allocvec(&(b"anarchia-member-pic", member, server, at, blake3::hash(pic).as_bytes())).unwrap() }
impl MemberPic {
    /// `server`: a picture just for that server (else my usual one).
    pub fn new(me: &Identity, server: Option<ServerId>, at: u64, pic: Vec<u8>) -> MemberPic { let sig = me.sign(&pic_bytes(&me.public(), &server, at, &pic)); MemberPic { member: me.public(), server, at, pic, sig } }
    pub fn verify(&self) -> bool { self.pic.len() <= crate::protocol::MAX_CARD_IMAGE && self.member.verify(&pic_bytes(&self.member, &self.server, self.at, &self.pic), &self.sig).is_ok() }
}

// ---------------- roles, permissions, categories ----------------

pub type RoleId = [u8; 8];
/// Permission bits a role can grant. The owner has all of them.
pub mod perm {
    /// Everything below, and edit any role ranked under theirs.
    pub const ADMIN: u32 = 1;
    /// Create, rename and delete channels and categories.
    pub const MANAGE_CHANNELS: u32 = 2;
    /// Create and edit roles ranked under theirs, give and take them.
    pub const MANAGE_ROLES: u32 = 4;
    /// Kick and ban members ranked under them.
    pub const BAN: u32 = 8;
    /// Delete other people's messages.
    pub const MANAGE_MESSAGES: u32 = 16;
    /// Post in announcement channels (community servers' normal channels, and channels limited to roles).
    pub const POST: u32 = 32;
    /// @everyone pings everyone.
    pub const MENTION_EVERYONE: u32 = 64;
    pub const ALL: u32 = 127;
    pub const LIST: [(u32, &str); 7] = [
        (ADMIN, "Administrator"), (MANAGE_CHANNELS, "Manage channels & categories"), (MANAGE_ROLES, "Manage roles"),
        (BAN, "Kick & ban members"), (MANAGE_MESSAGES, "Delete others' messages"), (POST, "Post in announcement channels"),
        (MENTION_EVERYONE, "Mention @everyone"),
    ];
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Role { pub id: RoleId, pub name: String, pub color: [u8; 3], pub perms: u32 }
/// A channel category ("Main channels", "Personal channels"...). Channels in no category are shown first.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Category { pub id: [u8; 8], pub name: String, pub channels: Vec<ChannelId> }

/// Everything about a server that people with permissions (not just the owner) can change.
/// Newest version wins; each version is signed by its editor, who must have been allowed to make
/// that change under the version before it (the owner always is).
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Layout {
    pub server: ServerId,
    pub version: u64,
    /// Highest rank first.
    pub roles: Vec<Role>,
    pub assigned: Vec<(PublicId, Vec<RoleId>)>,
    pub categories: Vec<Category>,
    /// Channels made by people with "Manage channels" (the owner's own are in `ServerMeta`).
    pub channels: Vec<Channel>,
    /// Channels only these roles may post in (plus admins and the owner).
    pub post_roles: Vec<(ChannelId, Vec<RoleId>)>,
    /// Banned by moderators (the owner's own bans are in `ServerMeta`).
    pub banned: Vec<PublicId>,
    pub editor: PublicId,
    pub sig: Vec<u8>,
}
fn layout_bytes(l: &Layout) -> Vec<u8> {
    postcard::to_allocvec(&(b"reaper-srv-layout", &l.server, l.version, &l.roles, &l.assigned, &l.categories, &l.channels, &l.post_roles, &l.banned, &l.editor)).unwrap()
}
impl Layout {
    pub fn empty(server: ServerId, owner: PublicId) -> Layout {
        Layout { server, version: 0, roles: vec![], assigned: vec![], categories: vec![], channels: vec![], post_roles: vec![], banned: vec![], editor: owner, sig: vec![] }
    }
    pub fn roles_of(&self, who: &PublicId) -> Vec<RoleId> { self.assigned.iter().find(|(m, _)| m == who).map(|(_, r)| r.clone()).unwrap_or_default() }
    /// Index of `who`'s highest role (lower = higher rank); `usize::MAX` without roles.
    pub fn top_rank(&self, who: &PublicId) -> usize {
        let mine = self.roles_of(who);
        self.roles.iter().position(|r| mine.contains(&r.id)).unwrap_or(usize::MAX)
    }
    pub fn perms_of(&self, owner: &PublicId, who: &PublicId) -> u32 {
        if who == owner { return perm::ALL; }
        let mine = self.roles_of(who);
        let p = self.roles.iter().filter(|r| mine.contains(&r.id)).fold(0, |a, r| a | r.perms);
        if p & perm::ADMIN != 0 { perm::ALL } else { p }
    }
    fn sane(&self) -> bool {
        let name_ok = |s: &str| !s.trim().is_empty() && s.chars().count() <= 48;
        self.roles.len() <= 64 && self.categories.len() <= 64 && self.channels.len() <= 200 && self.post_roles.len() <= 264
            && self.banned.len() <= 100_000 && self.assigned.len() <= 100_000
            && self.roles.iter().all(|r| name_ok(&r.name) && r.perms & !perm::ALL == 0)
            && self.categories.iter().all(|c| name_ok(&c.name) && c.channels.len() <= 264)
            && self.channels.iter().all(|c| name_ok(&c.name))
    }
}

/// An attachment in a server message (one line of the body, see `ServerAtt::line`). The file is
/// encrypted with `key`. `cloud` = it's in the poster's cloud (anyone reads it there, the poster's
/// device isn't involved); None = it stays on the poster's device and is fetched from them.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct ServerAtt { pub id: [u8; 16], pub name: String, pub size: u64, pub mime: String, pub key: [u8; 32], pub cloud: Option<crate::mailbox::Endpoint> }
const ATT_MARK: &str = "\u{2063}📎";
impl ServerAtt {
    pub fn line(&self) -> String { format!("{ATT_MARK}{}", B64.encode(postcard::to_allocvec(self).unwrap())) }
    /// Split a body into its text and its attachments.
    pub fn split(body: &str) -> (String, Vec<ServerAtt>) {
        let mut text = vec![];
        let mut atts = vec![];
        for l in body.lines() {
            match l.strip_prefix(ATT_MARK).and_then(|b| B64.decode(b.trim()).ok()).and_then(|d| postcard::from_bytes::<ServerAtt>(&d).ok()) {
                Some(a) => atts.push(a),
                None => text.push(l),
            }
        }
        (text.join("\n"), atts)
    }
    pub fn seal_chunk(&self, offset: u64, data: &[u8]) -> Vec<u8> { seal_blob(&self.chunk_key(offset), data) }
    pub fn open_chunk(&self, offset: u64, data: &[u8]) -> Option<Vec<u8>> { open_blob(&self.chunk_key(offset), data) }
    fn chunk_key(&self, offset: u64) -> [u8; 32] { *blake3::keyed_hash(&self.key, &[b"reaper-srv-att".as_slice(), &self.id, &offset.to_le_bytes()].concat()).as_bytes() }
    /// Whole file (cloud copies).
    pub fn seal_file(&self, data: &[u8]) -> Vec<u8> { seal_blob(&self.key, data) }
    pub fn open_file(&self, data: &[u8]) -> Option<Vec<u8>> { open_blob(&self.key, data) }
}

/// The cloud "endpoint" of a host's store-in-cloud attachment whose upload is still running. The post
/// goes out at once with this; members wait for the real cloud copy instead of dialing the poster's
/// device, and the host swaps in the real endpoint (or, if the upload failed, none) when it's done.
pub const CLOUD_PENDING: &str = "pending";
impl ServerAtt {
    /// Going to the poster's cloud, not there yet.
    pub fn cloud_pending(&self) -> bool { self.cloud.as_ref().map_or(false, |e| e.provider == CLOUD_PENDING) }
    /// Where to download it from the cloud (None = not in the cloud, or still uploading).
    pub fn cloud_ready(&self) -> Option<&crate::mailbox::Endpoint> { self.cloud.as_ref().filter(|e| e.provider != CLOUD_PENDING) }
    pub fn pending_endpoint() -> crate::mailbox::Endpoint { crate::mailbox::Endpoint { provider: CLOUD_PENDING.into(), locator: String::new() } }
}

/// True if `new_body` is the SAME message as `old_body` (same attachments, in order, and same caption)
/// but with a cloud endpoint now set on an attachment that previously had none — i.e. a host's
/// background cloud upload has finished. Lets a member replace its P2P-only copy with the
/// cloud-reachable one (so it can fetch the attachment from the cloud while the host is offline).
pub fn att_cloud_upgrade(old_body: &str, new_body: &str) -> bool {
    let (ot, oa) = ServerAtt::split(old_body);
    let (nt, na) = ServerAtt::split(new_body);
    if ot != nt || oa.is_empty() || oa.len() != na.len() { return false; }
    let mut upgraded = false;
    for (o, n) in oa.iter().zip(na.iter()) {
        if o.id != n.id { return false; }
        match (&o.cloud, &n.cloud) {
            (a, b) if a == b => {}                   // unchanged
            // Newly in the cloud (straight away, or after "uploading"): the upgrade we allow.
            (None, Some(e)) if e.provider != CLOUD_PENDING => upgraded = true,
            (Some(p), Some(e)) if p.provider == CLOUD_PENDING && e.provider != CLOUD_PENDING => upgraded = true,
            // The upload failed: the file is on the poster's device only from now on.
            (Some(p), None) if p.provider == CLOUD_PENDING => upgraded = true,
            _ => return false,                       // any other cloud change is not an upgrade
        }
    }
    upgraded
}

/// Server names starting with this are communities: no member limit, only the owner posts in normal
/// channels, everyone else talks in threads (channels starting with `THREAD_PREFIX`). Members only
/// connect to people who have the same thread open; the owner's cloud bulletin carries the rest.
pub const COMMUNITY_PREFIX: &str = "🌐 ";
pub fn is_community(name: &str) -> bool { name.starts_with(COMMUNITY_PREFIX) }
/// Channel names starting with this are thread (forum) channels: each message posted in it starts a
/// thread (first line = title); replies go to that thread's own channel (`thread_channel`).
pub const THREAD_PREFIX: &str = "🧵 ";
pub fn is_thread_channel(name: &str) -> bool { name.starts_with(THREAD_PREFIX) }
/// The channel a thread's replies live in, derived from the message that started the thread.
pub fn thread_channel(starter: &[u8; 16]) -> ChannelId {
    let h = blake3::keyed_hash(&[7u8; 32], &[b"reaper-thread".as_slice(), starter].concat());
    h.as_bytes()[..8].try_into().unwrap()
}
/// Threads kept per thread channel, and replies kept per thread.
pub const KEEP_THREADS: usize = 200;
/// Most people connected to one thread at once. The 31st waits until someone closes it.
pub const MAX_THREAD_LIVE: usize = 30;

/// Server names starting with this are group DMs (shown in the DM list, created from friends).
pub const GROUP_PREFIX: &str = "👥 ";

// ---- anarchy servers ----
/// Anarchy servers: no roles, permissions, bans, kicks or mutes; anyone may post and make channels.
/// The only setting is a member limit chosen when it's made, which can never change: it lives in
/// the server's id (which nothing can change), after this marker. 0 = no limit.
pub const ANARCHY_MAGIC: [u8; 4] = *b"ANR1";
/// Shown in front of an anarchy server's name.
pub const ANARCHY_PREFIX: &str = "Ⓐ ";
/// Smallest member limit (a limit of 0 means none).
pub const ANARCHY_MIN: u32 = 2;
/// An anarchy server's member limit (0 = unlimited), or None for any other server.
pub fn anarchy_limit(id: &ServerId) -> Option<u32> {
    (id[..4] == ANARCHY_MAGIC).then(|| u32::from_le_bytes(id[4..8].try_into().unwrap()))
}
/// A new anarchy server id with member limit `limit` (0 = unlimited; otherwise at least 2).
pub fn new_anarchy_id(limit: u32) -> ServerId {
    let mut id = rand16();
    id[..4].copy_from_slice(&ANARCHY_MAGIC);
    let limit = if limit == 0 { 0 } else { limit.max(ANARCHY_MIN) };
    id[4..8].copy_from_slice(&limit.to_le_bytes());
    id
}

// ---- host servers with a chosen member limit ----
/// A normal ("host") server whose creator chose the member limit (it still has roles/permissions,
/// unlike anarchy). Like anarchy, the limit lives in the id and can never change. 0 = no limit.
/// This is the "let the community decide their own size" option: no cloud account is required.
pub const HOST_MAGIC: [u8; 4] = *b"HST1";
pub const HOST_MIN: u32 = 2;
/// A host server's chosen member limit (0 = unlimited), or None if the id carries no host limit.
pub fn host_limit(id: &ServerId) -> Option<u32> {
    (id[..4] == HOST_MAGIC).then(|| u32::from_le_bytes(id[4..8].try_into().unwrap()))
}
/// A new host-server id carrying member limit `limit` (0 = unlimited; otherwise at least 2).
pub fn new_host_id(limit: u32) -> ServerId {
    let mut id = rand16();
    id[..4].copy_from_slice(&HOST_MAGIC);
    let limit = if limit == 0 { 0 } else { limit.max(HOST_MIN) };
    id[4..8].copy_from_slice(&limit.to_le_bytes());
    id
}
/// The member limit carried by a server id, whether anarchy or host (0 = unlimited); None if the id
/// carries no limit (a plain server, capped at `MAX_MEMBERS` unless it's a community).
pub fn id_member_limit(id: &ServerId) -> Option<u32> { anarchy_limit(id).or_else(|| host_limit(id)) }
/// Anarchy: the hidden channel where everyone's "new channel" posts live (signed like any post).
pub fn anarchy_channels_channel(id: &ServerId) -> ChannelId {
    let h = blake3::hash(&[b"anarchia/anarchy-channels/".as_slice(), id].concat());
    h.as_bytes()[..8].try_into().unwrap()
}
/// Anarchy: the id of the channel a "new channel" post (message `msg`) makes.
pub fn anarchy_channel_id(msg: &[u8; 16]) -> ChannelId {
    let h = blake3::hash(&[b"anarchia/anarchy-channel/".as_slice(), msg].concat());
    h.as_bytes()[..8].try_into().unwrap()
}
const ANARCHY_CHANNEL_TAG: &str = "\u{1}channel\u{1}";
const ANARCHY_CATEGORY_TAG: &str = "\u{1}category\u{1}";
const ANARCHY_RENAME_TAG: &str = "\u{1}rename\u{1}";
const ANARCHY_CHRENAME_TAG: &str = "\u{1}chrename\u{1}";
fn hex8(b: &[u8; 8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn unhex8(s: &str) -> Option<[u8; 8]> {
    if s.len() != 16 { return None; }
    let mut out = [0u8; 8];
    for i in 0..8 { out[i] = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?; }
    Some(out)
}
fn clean_name(name: &str) -> String { name.trim().chars().take(48).collect() }
fn ok_name(n: &str) -> Option<&str> { let n = n.trim(); (!n.is_empty() && n.chars().count() <= 48).then_some(n) }
/// The body of a "new channel" post (in category `cat`, or none).
pub fn anarchy_channel_body(name: &str) -> String { format!("{ANARCHY_CHANNEL_TAG}{}", clean_name(name)) }
pub fn anarchy_channel_body_in(name: &str, cat: Option<[u8; 8]>) -> String {
    match cat { Some(c) => format!("{ANARCHY_CHANNEL_TAG}{}\u{1}{}", hex8(&c), clean_name(name)), None => anarchy_channel_body(name) }
}
/// A "new channel" post: (its category, if any; its name).
pub fn anarchy_channel_def(body: &str) -> Option<(Option<[u8; 8]>, &str)> {
    let rest = body.strip_prefix(ANARCHY_CHANNEL_TAG)?;
    if let Some((c, n)) = rest.split_once('\u{1}') { if let Some(cat) = unhex8(c) { return ok_name(n).map(|n| (Some(cat), n)); } }
    ok_name(rest).map(|n| (None, n))
}
/// The channel name in a "new channel" post.
pub fn anarchy_channel_name(body: &str) -> Option<&str> { anarchy_channel_def(body).map(|x| x.1) }
/// The body of a "rename channel" post (only its creator's count, newest wins). The channel keeps its
/// id (which comes from the original "new channel" post), so only the displayed name changes.
pub fn anarchy_channel_rename_body(ch: ChannelId, name: &str) -> String { format!("{ANARCHY_CHRENAME_TAG}{}\u{1}{}", hex8(&ch), clean_name(name)) }
pub fn anarchy_channel_rename_def(body: &str) -> Option<(ChannelId, &str)> {
    let (c, n) = body.strip_prefix(ANARCHY_CHRENAME_TAG)?.split_once('\u{1}')?;
    Some((unhex8(c)?, ok_name(n)?))
}
/// The body of a "new category" post.
pub fn anarchy_category_body(name: &str) -> String { format!("{ANARCHY_CATEGORY_TAG}{}", clean_name(name)) }
pub fn anarchy_category_name(body: &str) -> Option<&str> { body.strip_prefix(ANARCHY_CATEGORY_TAG).and_then(ok_name) }
/// The id of the category a "new category" post (message `msg`) makes.
pub fn anarchy_category_id(msg: &[u8; 16]) -> [u8; 8] {
    let h = blake3::hash(&[b"anarchia/anarchy-category/".as_slice(), msg].concat());
    h.as_bytes()[..8].try_into().unwrap()
}
/// The body of a "rename category" post (only its creator's count).
pub fn anarchy_rename_body(cat: [u8; 8], name: &str) -> String { format!("{ANARCHY_RENAME_TAG}{}\u{1}{}", hex8(&cat), clean_name(name)) }
pub fn anarchy_rename_def(body: &str) -> Option<([u8; 8], &str)> {
    let (c, n) = body.strip_prefix(ANARCHY_RENAME_TAG)?.split_once('\u{1}')?;
    Some((unhex8(c)?, ok_name(n)?))
}
/// A category's posts (making or renaming it) can't be deleted: categories are never removed.
pub fn anarchy_undeletable(body: &str) -> bool { body.starts_with(ANARCHY_CATEGORY_TAG) || body.starts_with(ANARCHY_RENAME_TAG) }
/// Most channels an anarchy server lists (the oldest win).
pub const ANARCHY_MAX_CHANNELS: usize = 500;
pub fn is_group(name: &str) -> bool { name.starts_with(GROUP_PREFIX) }

/// Channel names starting with this are voice channels (older versions just show them as text channels).
pub const VOICE_PREFIX: &str = "🔊 ";
pub fn is_voice_channel(name: &str) -> bool { name.starts_with(VOICE_PREFIX) }
/// A repository channel: a git repository every follower keeps a copy of (see docs/git-channels.md).
pub const REPO_PREFIX: &str = "📦 ";
pub fn is_repo_channel(name: &str) -> bool { name.starts_with(REPO_PREFIX) }
/// Most people in any voice call at once: server voice channels and group-DM calls (it's a mesh:
/// everyone sends to everyone, so this keeps each person's upload to 4 streams).
pub const MAX_VOICE: usize = 5;

/// A server key rotation, signed by the owner.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Rekey { pub server: ServerId, pub epoch: u64, pub eph: [u8; 32], pub boxes: Vec<(PublicId, Vec<u8>)>, pub sig: Vec<u8> }

/// The owner's bulletin: the newest settings and key rotation, kept in the owner's own cloud storage
/// so members who were offline pick them up later. Sealed with the bulletin key, signed by the owner.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct BulletinFile { pub server: ServerId, pub meta: ServerMeta, pub rekey: Option<Rekey>, pub at: u64, pub sig: Vec<u8> }

/// Appended after a `BulletinFile` (older readers ignore it): everything a community member needs
/// without connecting to anyone. Each item carries its own author signature.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct BulletinExtra {
    pub tickets: Vec<MemberTicket>,
    pub msgs: Vec<ServerMsg>,
    pub mailboxes: Vec<MailboxLink>,
    pub layout: Option<Layout>,
    /// Index of the host's newest images / GIFs from normal channels. Only the index lives in the
    /// sealed head; the bytes are appended to the bulletin file as sealed chunks (see `BulletinImg`)
    /// and streamed to disk. At most `BULLETIN_IMAGES`, each at most `BULLETIN_IMAGE_MAX`.
    pub images: Vec<BulletinImg>,
    /// Profile pictures (the host's). Written after this struct, so older readers ignore it.
    #[serde(skip)]
    pub pics: Vec<MemberPic>,
    /// Deleted messages (id, who deleted it, their signature), written after the pictures, so
    /// members who got a message from the cloud drop it too.
    #[serde(skip)]
    pub deletes: Vec<([u8; 16], PublicId, Vec<u8>)>,
    /// Profile cards (the host's), written after the deletions.
    #[serde(skip)]
    pub cards: Vec<MemberCard>,
    /// Repository channels the host follows: their branches (signed by whoever pushed), written after
    /// the cards, so members who were away know what's new and fetch it from any follower.
    #[serde(skip)]
    pub repos: Vec<(ChannelId, Vec<RefUpdate>)>,
    /// Google Drive: the host's comment boards, in order (each also links to the next). Members
    /// leave notices on the emptiest one they can, so no single file gets too many comments.
    /// Written after the repositories, so older readers ignore it.
    #[serde(skip)]
    pub boards: Vec<crate::mailbox::Endpoint>,
}
/// Most comment boards a host keeps (they start at `BOARDS_START` and double as they fill).
pub const BOARDS_MAX: usize = 320;
pub const BOARDS_START: usize = 10;
pub const BULLETIN_IMAGES: usize = 5;
/// Largest image/GIF the host may carry in the bulletin. The bytes are NEVER held whole in memory:
/// they ride the bulletin file as independently-sealed chunks that the host appends from disk and
/// every member streams straight to disk (see `bulletin_img_seal`/`bulletin_img_open`). So this can
/// be large without hurting a server with thousands of members, each of whom only ever holds one
/// `BULLETIN_CHUNK` in RAM at a time.
pub const BULLETIN_IMAGE_MAX: u64 = 100 * 1024 * 1024;
/// Plaintext size of one sealed bulletin-image chunk (kept small so neither side buffers a whole
/// image). Each sealed chunk on the wire is this plus `SEAL_OVERHEAD` bytes.
pub const BULLETIN_CHUNK: usize = 1024 * 1024;
/// Largest the sealed bulletin HEAD (everything except image bytes: messages, tickets, links, the
/// image index) may be. Bounds what a member reads into memory before it streams images to disk.
pub const BULLETIN_HEAD_MAX: usize = 8 * 1024 * 1024;
/// Bytes `seal_blob` adds to a plaintext: 24-byte XNonce + 16-byte Poly1305 tag.
pub const SEAL_OVERHEAD: u64 = 40;
/// A community host may store up to this many of their posted images/GIFs in their own cloud (as a
/// per-post choice). Past this, new posts stay on the host's device (P2P) by default.
pub const SERVER_CLOUD_ATTS: usize = 5;
/// Largest image/GIF a host can put in their cloud this way. Cloud attachments are transferred in
/// `BULLETIN_CHUNK`-sized sealed chunks, streamed to disk on both ends, so this can be large (whole
/// files are never held in RAM). Clients still check the declared size against free disk before
/// writing.
pub const SERVER_CLOUD_MAX: u64 = 1024 * 1024 * 1024;

/// One image carried by a bulletin: just the index entry. The bytes are appended to the bulletin
/// file after the sealed head, as `ceil(size / BULLETIN_CHUNK)` independently-sealed chunks, in the
/// same order as this list, so a member can seek to and stream any image without reading the rest.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct BulletinImg { pub id: [u8; 16], pub name: String, pub mime: String, pub size: u64 }

/// Per-chunk key for a bulletin image: the bulletin key, the attachment id, and the chunk index.
fn bulletin_img_key(key: &[u8; 32], id: &[u8; 16], chunk: u64) -> [u8; 32] {
    *blake3::keyed_hash(key, &[b"reaper-bulletin-img".as_slice(), id, &chunk.to_le_bytes()].concat()).as_bytes()
}
/// Seal one plaintext chunk of a bulletin image (host side, streamed from disk).
pub fn bulletin_img_seal(key: &[u8; 32], id: &[u8; 16], chunk: u64, plain: &[u8]) -> Vec<u8> { seal_blob(&bulletin_img_key(key, id, chunk), plain) }
/// Open one sealed chunk of a bulletin image (member side, streamed to disk). `None` = tampered/wrong key.
pub fn bulletin_img_open(key: &[u8; 32], id: &[u8; 16], chunk: u64, data: &[u8]) -> Option<Vec<u8>> { open_blob(&bulletin_img_key(key, id, chunk), data) }
/// How many chunks an image of `size` bytes takes.
pub fn bulletin_img_chunks(size: u64) -> u64 { if size == 0 { 1 } else { (size + BULLETIN_CHUNK as u64 - 1) / BULLETIN_CHUNK as u64 } }
/// Total on-the-wire length of an image's sealed-chunk segment in the bulletin file.
pub fn bulletin_img_seg_len(size: u64) -> u64 { size + SEAL_OVERHEAD * bulletin_img_chunks(size) }
/// Sealed length of chunk `chunk` of an image of `size` bytes (the last chunk is shorter).
pub fn bulletin_img_chunk_len(size: u64, chunk: u64) -> u64 {
    let c = BULLETIN_CHUNK as u64;
    let plain = (size - chunk * c).min(c);
    plain + SEAL_OVERHEAD
}

/// A bulletin extra from before `images` existed.
/// A bulletin extra from before `images` existed.
#[derive(Deserialize)]
struct BulletinExtraV1 { tickets: Vec<MemberTicket>, msgs: Vec<ServerMsg>, mailboxes: Vec<MailboxLink>, layout: Option<Layout> }

/// "My pings for server members are in this file in my cloud", signed by that member.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct MailboxLink { pub server: ServerId, pub member: PublicId, pub ep: crate::mailbox::Endpoint, pub sig: Vec<u8> }
fn mailbox_link_bytes(server: &ServerId, member: &PublicId, ep: &crate::mailbox::Endpoint) -> Vec<u8> { postcard::to_allocvec(&(b"reaper-srv-mailbox", server, member, &ep.provider, &ep.locator)).unwrap() }
impl MailboxLink {
    pub fn new(me: &Identity, server: ServerId, ep: crate::mailbox::Endpoint) -> MailboxLink {
        let sig = me.sign(&mailbox_link_bytes(&server, &me.public(), &ep));
        MailboxLink { server, member: me.public(), ep, sig }
    }
    pub fn verify(&self) -> bool { self.member.verify(&mailbox_link_bytes(&self.server, &self.member, &self.ep), &self.sig).is_ok() }
}

/// A notice left as a comment on a community's bulletin: "my member file is here", sealed with
/// the server key (so the cloud provider and outsiders can't read it) and signed by the member.
const NOTICE: &str = "anarchia-notice:";
/// Any notice packet as comment text (a new thread goes as `Packet::RelayThread`).
/// A ping left as a comment on someone's identity inbox: which server, and the messages sealed to them.
const PING_TAG: &str = "anarchia-ping:";
pub fn ping_text(server: &ServerId, sealed: &[u8]) -> String { format!("{PING_TAG}{}", B64.encode(postcard::to_allocvec(&(server, sealed)).unwrap_or_default())) }
pub fn ping_parse(text: &str) -> Option<(ServerId, Vec<u8>)> {
    let b = B64.decode(text.trim().strip_prefix(PING_TAG)?).ok()?;
    postcard::from_bytes::<(ServerId, Vec<u8>)>(&b).ok().filter(|(_, s)| s.len() <= 64 * 1024)
}
pub fn notice_text(key: &[u8; 32], p: &Packet) -> String { format!("{NOTICE}{}", B64.encode(seal_with(key, p))) }
pub fn notice_packet(key: &[u8; 32], text: &str) -> Option<Packet> {
    let d = B64.decode(text.trim().strip_prefix(NOTICE)?.trim()).ok()?;
    open_with(key, &d).ok()
}
impl MailboxLink {
    pub fn to_notice(&self, key: &[u8; 32]) -> String { format!("{NOTICE}{}", B64.encode(seal_with(key, &Packet::Mailbox(self.clone())))) }
    pub fn from_notice(key: &[u8; 32], server: &ServerId, text: &str) -> Option<MailboxLink> {
        let d = B64.decode(text.trim().strip_prefix(NOTICE)?.trim()).ok()?;
        match open_with(key, &d).ok()? { Packet::Mailbox(l) if &l.server == server && l.verify() => Some(l), _ => None }
    }
}

/// A member's ping mailbox (in their cloud): pings for people they couldn't reach. Each entry is
/// sealed to one recipient's identity key; entries carry no names, so a reader can only open its own.
///
/// It's also the member's feed for that server: their own recent posts (signed), their member
/// entry, the other members' files they know of (so everyone finds everyone without asking the
/// owner) and, if they're a moderator, the newest layout they signed.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct MailboxFile {
    pub server: ServerId,
    pub entries: Vec<(u64, Vec<u8>)>,
    pub posts: Vec<ServerMsg>,
    pub ticket: Option<MemberTicket>,
    pub links: Vec<MailboxLink>,
    pub layout: Option<Layout>,
    /// The member's profile picture (written after this struct).
    #[serde(skip)]
    pub pic: Option<MemberPic>,
}
impl MailboxFile {
    /// Seal messages for `to`.
    pub fn seal_for(to: &PublicId, server: &ServerId, msgs: &[ServerMsg]) -> Option<Vec<u8>> {
        let xp = to.x25519()?;
        let eph = x25519_dalek::StaticSecret::random_from_rng(OsRng);
        let eph_pub = x25519_dalek::PublicKey::from(&eph).to_bytes();
        let shared = eph.diffie_hellman(&x25519_dalek::PublicKey::from(xp)).to_bytes();
        let body = seal_blob(&box_key(&shared, server, u64::MAX, to), &postcard::to_allocvec(msgs).ok()?);
        Some([&eph_pub[..], &body].concat())
    }
    /// One entry sealed with `seal_for` (e.g. a ping left as a comment): the messages, if it's mine.
    pub fn open_sealed(me: &Identity, server: &ServerId, e: &[u8]) -> Vec<ServerMsg> {
        if e.len() < 32 { return vec![]; }
        let secret = x25519_dalek::StaticSecret::from(me.x25519_secret());
        let eph: [u8; 32] = e[..32].try_into().unwrap();
        let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(eph)).to_bytes();
        open_blob(&box_key(&shared, server, u64::MAX, &me.public()), &e[32..]).and_then(|pt| postcard::from_bytes::<Vec<ServerMsg>>(&pt).ok()).unwrap_or_default()
    }
    /// Try every entry; return the messages sealed to me.
    pub fn open_mine(&self, me: &Identity) -> Vec<ServerMsg> {
        let mine = me.public();
        let secret = x25519_dalek::StaticSecret::from(me.x25519_secret());
        let mut out = vec![];
        for (_, e) in &self.entries {
            if e.len() < 32 { continue; }
            let eph: [u8; 32] = e[..32].try_into().unwrap();
            let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(eph)).to_bytes();
            if let Some(pt) = open_blob(&box_key(&shared, &self.server, u64::MAX, &mine), &e[32..]) {
                if let Ok(v) = postcard::from_bytes::<Vec<ServerMsg>>(&pt) { out.extend(v); }
            }
        }
        out
    }
    pub fn seal(&self, key: &[u8; 32]) -> Vec<u8> { let mut b = postcard::to_allocvec(self).unwrap(); b.extend(postcard::to_allocvec(&self.pic).unwrap()); seal_blob(key, &b) }
    pub fn open(key: &[u8; 32], data: &[u8]) -> Option<MailboxFile> {
        let pt = open_blob(key, data)?;
        let (mut f, tail): (MailboxFile, &[u8]) = postcard::take_from_bytes(&pt).ok()?;
        f.pic = postcard::from_bytes::<Option<MemberPic>>(tail).ok().flatten().filter(|p| p.verify());
        Some(f)
    }
}

fn rekey_bytes(r: &Rekey) -> Vec<u8> { postcard::to_allocvec(&(b"reaper-srv-rekey", &r.server, r.epoch, &r.eph, &r.boxes)).unwrap() }
fn bulletin_link_bytes(server: &ServerId, ep: &crate::mailbox::Endpoint, key: &[u8; 32]) -> Vec<u8> { postcard::to_allocvec(&(b"reaper-srv-bulletin", server, &ep.provider, &ep.locator, key)).unwrap() }
fn bulletin_bytes(b: &BulletinFile) -> Vec<u8> { postcard::to_allocvec(&(b"reaper-srv-bfile", &b.server, &b.meta, &b.rekey, b.at)).unwrap() }

fn box_key(shared: &[u8; 32], server: &ServerId, epoch: u64, to: &PublicId) -> [u8; 32] {
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(server), shared);
    let mut o = [0u8; 32];
    hk.expand(&[b"reaper-srv-box".as_slice(), &epoch.to_le_bytes(), &to.0].concat(), &mut o).unwrap();
    o
}

/// Seal / open a packet with a given key (current or an older one).
pub fn seal_with(key: &[u8; 32], p: &Packet) -> Vec<u8> { seal_blob(key, &postcard::to_allocvec(p).unwrap()) }
pub fn open_with(key: &[u8; 32], data: &[u8]) -> Result<Packet> {
    let pt = open_blob(key, data).ok_or(Error::Crypto)?;
    Ok(postcard::from_bytes(&pt)?)
}
fn seal_blob(key: &[u8; 32], raw: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    [&nonce[..], &XChaCha20Poly1305::new(key.into()).encrypt(XNonce::from_slice(&nonce), raw).unwrap()].concat()
}
fn open_blob(key: &[u8; 32], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 40 { return None; }
    XChaCha20Poly1305::new(key.into()).decrypt(XNonce::from_slice(&data[..24]), &data[24..]).ok()
}

/// Owner: make a new server key for the current members (banned people are left out).
pub fn make_rekey(f: &ServerFile, owner: &Identity, epoch: u64) -> (Rekey, [u8; 32]) {
    let mut new = [0u8; 32];
    OsRng.fill_bytes(&mut new);
    let eph = x25519_dalek::StaticSecret::random_from_rng(OsRng);
    let eph_pub = x25519_dalek::PublicKey::from(&eph).to_bytes();
    let server = f.id();
    let boxes = f.members().into_iter().filter_map(|m| {
        let xp = m.id.x25519()?;
        let shared = eph.diffie_hellman(&x25519_dalek::PublicKey::from(xp)).to_bytes();
        Some((m.id, seal_blob(&box_key(&shared, &server, epoch, &m.id), &new)))
    }).collect();
    let mut r = Rekey { server, epoch, eph: eph_pub, boxes, sig: vec![] };
    r.sig = owner.sign(&rekey_bytes(&r));
    (r, new)
}
/// Member: check the owner's signature and take my new key out of a rotation.
pub fn open_rekey(owner: &PublicId, me: &Identity, r: &Rekey) -> Option<[u8; 32]> {
    owner.verify(&rekey_bytes(r), &r.sig).ok()?;
    let mine = me.public();
    let (_, b) = r.boxes.iter().find(|(id, _)| *id == mine)?;
    let secret = x25519_dalek::StaticSecret::from(me.x25519_secret());
    let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(r.eph)).to_bytes();
    open_blob(&box_key(&shared, &r.server, r.epoch, &mine), b)?.try_into().ok()
}

pub fn sign_bulletin_link(owner: &Identity, server: &ServerId, ep: &crate::mailbox::Endpoint, key: &[u8; 32]) -> Vec<u8> { owner.sign(&bulletin_link_bytes(server, ep, key)) }
pub fn verify_bulletin_link(owner: &PublicId, server: &ServerId, ep: &crate::mailbox::Endpoint, key: &[u8; 32], sig: &[u8]) -> bool { owner.verify(&bulletin_link_bytes(server, ep, key), sig).is_ok() }

impl BulletinFile {
    pub fn make(owner: &Identity, f: &ServerFile, rekey: Option<Rekey>, at: u64) -> BulletinFile {
        let mut b = BulletinFile { server: f.id(), meta: f.meta.clone(), rekey, at, sig: vec![] };
        b.sig = owner.sign(&bulletin_bytes(&b));
        b
    }
    pub fn seal(&self, key: &[u8; 32]) -> Vec<u8> { self.seal_with_extra(key, &BulletinExtra::default()) }
    pub fn seal_with_extra(&self, key: &[u8; 32], extra: &BulletinExtra) -> Vec<u8> {
        let mut pt = postcard::to_allocvec(self).unwrap();
        pt.extend(postcard::to_allocvec(extra).unwrap());
        pt.extend(postcard::to_allocvec(&extra.pics).unwrap());
        pt.extend(postcard::to_allocvec(&extra.deletes).unwrap());
        pt.extend(postcard::to_allocvec(&extra.cards).unwrap());
        pt.extend(postcard::to_allocvec(&extra.repos).unwrap());
        pt.extend(postcard::to_allocvec(&extra.boards).unwrap());
        seal_blob(key, &pt)
    }
    /// Open it and check it's really from the owner of `server`.
    pub fn open(key: &[u8; 32], data: &[u8], server: &ServerId, owner: &PublicId) -> Option<BulletinFile> { Self::open_with_extra(key, data, server, owner).map(|x| x.0) }
    /// Same, plus the appended extras (members, messages, mailboxes; empty for an older bulletin).
    pub fn open_with_extra(key: &[u8; 32], data: &[u8], server: &ServerId, owner: &PublicId) -> Option<(BulletinFile, BulletinExtra)> {
        let pt = open_blob(key, data)?;
        let (b, rest): (BulletinFile, &[u8]) = postcard::take_from_bytes(&pt).ok()?;
        let ok = b.server == *server && b.meta.owner == *owner && owner.verify(&bulletin_bytes(&b), &b.sig).is_ok() && b.meta.verify().is_ok();
        if !ok { return None; }
        let extra = if rest.is_empty() { BulletinExtra::default() } else {
            postcard::take_from_bytes::<BulletinExtra>(rest).ok().map(|(mut e, tail)| {
                let (pics, tail) = postcard::take_from_bytes::<Vec<MemberPic>>(tail).unwrap_or_default();
                e.pics = pics.into_iter().filter(|p| p.verify()).collect();
                let (dels, tail) = postcard::take_from_bytes::<Vec<([u8; 16], PublicId, Vec<u8>)>>(tail).unwrap_or_default();
                e.deletes = dels.into_iter().filter(|(id, who, sig)| verify_delete(who, id, sig)).collect();
                let (cards, tail) = postcard::take_from_bytes::<Vec<MemberCard>>(tail).unwrap_or_default();
                e.cards = cards.into_iter().filter(|c| c.verify()).collect();
                let (repos, tail) = postcard::take_from_bytes::<Vec<(ChannelId, Vec<RefUpdate>)>>(tail).unwrap_or_default();
                e.repos = repos.into_iter().take(64).map(|(c, r)| (c, r.into_iter().filter(|u| u.verify(server, &c)).take(200).collect())).collect();
                e.boards = postcard::from_bytes::<Vec<crate::mailbox::Endpoint>>(tail).unwrap_or_default().into_iter().take(BOARDS_MAX).filter(|b| b.provider.len() <= 32 && b.locator.len() <= 512).collect();
                e
            }).or_else(|| postcard::from_bytes(rest).ok()).or_else(|| postcard::from_bytes::<BulletinExtraV1>(rest).ok().map(|o| BulletinExtra { tickets: o.tickets, msgs: o.msgs, mailboxes: o.mailboxes, layout: o.layout, images: vec![], pics: vec![], deletes: vec![], cards: vec![], repos: vec![], boards: vec![] })).unwrap_or_default()
        };
        Some((b, extra))
    }
}

fn rand16() -> [u8; 16] { let mut b = [0u8; 16]; OsRng.fill_bytes(&mut b); b }
pub fn new_channel_id() -> ChannelId { let mut b = [0u8; 8]; OsRng.fill_bytes(&mut b); b }

impl ServerMeta {
    fn signing_bytes(&self) -> Vec<u8> {
        postcard::to_allocvec(&(&self.server, self.version, &self.name, &self.icon, &self.owner, &self.channels, &self.banned)).unwrap()
    }
    pub fn verify(&self) -> Result<()> { self.owner.verify(&self.signing_bytes(), &self.sig) }
    fn sane(&self) -> Result<()> {
        let bad = |s: &'static str| Err(Error::FriendString(s));
        if self.name.trim().is_empty() || self.name.chars().count() > 64 { return bad("server name must be 1-64 characters"); }
        if self.icon.as_ref().map_or(false, |i| i.len() > MAX_ICON) { return bad("server icon too large"); }
        if self.channels.is_empty() || self.channels.len() > MAX_CHANNELS { return bad("1-20 channels"); }
        if self.channels.iter().any(|c| c.name.trim().is_empty() || c.name.chars().count() > 48) { return bad("channel names must be 1-48 characters"); }
        Ok(())
    }
}

/// Should `new` replace `cur`? Only the owner signs metadata; newest version wins, ties broken
/// deterministically so every member converges.
pub fn accept_meta(cur: &ServerMeta, new: &ServerMeta) -> bool {
    if new.server != cur.server || new.owner != cur.owner { return false; }
    // Anarchy: what it was made with is final (the creator can't rename it, ban anyone, ...).
    if anarchy_limit(&cur.server).is_some() { return false; }
    if new.version < cur.version || (new.version == cur.version && new.sig <= cur.sig) { return false; }
    new.verify().is_ok() && new.sane().is_ok()
}

impl MemberTicket {
    fn signing_bytes(&self) -> Vec<u8> { postcard::to_allocvec(&(&self.server, &self.member, self.joined_at, self.seq, self.left)).unwrap() }
    pub fn verify(&self) -> Result<()> {
        // `onion`: every device's address, space-separated (one account on up to 8 devices).
        if self.member.name.chars().count() > 64 || self.member.onion.len() > 600 { return Err(Error::FriendString("bad member entry")); }
        self.member.id.verify(&self.signing_bytes(), &self.sig)
    }
}

impl ServerMsg {
    fn signing_bytes(&self) -> Vec<u8> { postcard::to_allocvec(&(&self.id, &self.channel, &self.author, &self.author_name, self.sent_at, &self.body)).unwrap() }
    pub fn new(me: &Identity, name: &str, channel: ChannelId, body: &str, now: u64) -> ServerMsg {
        let mut m = ServerMsg { id: rand16(), channel, author: me.public(), author_name: crate::identity::clip_name(name), sent_at: now, body: body.into(), sig: vec![] };
        m.sig = me.sign(&m.signing_bytes());
        m
    }
    /// The same message (same id/channel/author/time) with a new body, re-signed by its author. Used
    /// to attach a cloud locator to an attachment once a background cloud upload finishes, so the post
    /// appears instantly and members pick up the cloud copy when it's ready.
    pub fn resigned(&self, me: &Identity, body: String) -> ServerMsg {
        let mut m = ServerMsg { id: self.id, channel: self.channel, author: me.public(), author_name: self.author_name.clone(), sent_at: self.sent_at, body, sig: vec![] };
        m.sig = me.sign(&m.signing_bytes());
        m
    }
    pub fn verify(&self) -> Result<()> {
        // (The name too: one message with a huge name made every sync batch holding it too big to
        // send, so nothing after it ever got through.)
        if self.body.len() > MAX_MSG || self.body.trim().is_empty() || self.author_name.chars().count() > 64 { return Err(Error::FriendString("bad message")); }
        self.author.verify(&self.signing_bytes(), &self.sig)
    }
}

/// Messages split into batches that each fit comfortably in one frame (`protocol::MAX_FRAME`):
/// at most `max_count` messages and about 600 KB per batch.
pub fn msg_batches(msgs: &[ServerMsg], max_count: usize) -> Vec<Vec<ServerMsg>> {
    const BUDGET: usize = 600 * 1024;
    let size = |m: &ServerMsg| m.body.len() + m.author_name.len() + m.sig.len() + 96;
    let mut out: Vec<Vec<ServerMsg>> = vec![];
    let (mut cur, mut bytes) = (vec![], 0usize);
    for m in msgs {
        let n = size(m);
        if !cur.is_empty() && (cur.len() >= max_count.max(1) || bytes + n > BUDGET) { out.push(std::mem::take(&mut cur)); bytes = 0; }
        cur.push(m.clone());
        bytes += n;
    }
    if !cur.is_empty() { out.push(cur); }
    out
}
/// Posts dated further ahead than this are refused until that time comes (they'd sit at the end of
/// a channel forever and push real posts out of the cloud copy). Their author's device offers them
/// again with later syncs, so a clock that is merely wrong only delays them.
pub const MAX_FUTURE_SECS: u64 = 86_400;
fn unix_now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(u64::MAX) }
pub fn delete_sig(me: &Identity, id: &[u8; 16]) -> Vec<u8> { me.sign(&[b"reaper-srv-del".as_slice(), id].concat()) }
pub fn verify_delete(author: &PublicId, id: &[u8; 16], sig: &[u8]) -> bool { author.verify(&[b"reaper-srv-del".as_slice(), id].concat(), sig).is_ok() }

/// Everything a member stores (and what an export file contains).
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ServerFile {
    pub key: [u8; 32],
    pub meta: ServerMeta,
    pub tickets: Vec<MemberTicket>,
    pub messages: Vec<ServerMsg>,
    /// Kept outside this struct when stored (older files don't have it); travels in exports after it.
    #[serde(skip)]
    pub layout: Option<Layout>,
    /// Where the owner's bulletin is (so a community invite works without asking the owner).
    #[serde(skip)]
    pub bulletin: Option<(crate::mailbox::Endpoint, [u8; 32], Vec<u8>)>,
}

impl ServerFile {
    pub fn layout(&self) -> Layout {
        // Anarchy: no roles or bans; the categories are everyone's "new category" posts.
        if self.is_anarchy() { let mut l = Layout::empty(self.id(), self.meta.owner); l.categories = self.anarchy_categories(); return l; }
        self.layout.clone().unwrap_or_else(|| Layout::empty(self.id(), self.meta.owner))
    }
    /// Anarchy: the categories (oldest first), each with its newest name from its creator and the
    /// channels made in it.
    pub fn anarchy_categories(&self) -> Vec<Category> {
        let sys = anarchy_channels_channel(&self.id());
        let mut posts: Vec<&ServerMsg> = self.messages.iter().filter(|m| m.channel == sys).collect();
        posts.sort_by(|a, b| a.sent_at.cmp(&b.sent_at).then(a.id.cmp(&b.id)));
        let mut cats: Vec<(Category, PublicId)> = vec![];
        for m in &posts {
            if cats.len() >= ANARCHY_MAX_CHANNELS { break; }
            if let Some(n) = anarchy_category_name(&m.body) { cats.push((Category { id: anarchy_category_id(&m.id), name: n.to_string(), channels: vec![] }, m.author)); }
        }
        for m in &posts {
            if let Some((cat, n)) = anarchy_rename_def(&m.body) {
                if let Some((c, _)) = cats.iter_mut().find(|(c, by)| c.id == cat && *by == m.author) { c.name = n.to_string(); }
            }
        }
        let listed: Vec<ChannelId> = self.channels().iter().map(|c| c.id).collect();
        for m in &posts {
            if let Some((Some(cat), _)) = anarchy_channel_def(&m.body) {
                let ch = anarchy_channel_id(&m.id);
                if !listed.contains(&ch) { continue; }
                if let Some((c, _)) = cats.iter_mut().find(|(c, _)| c.id == cat) { c.channels.push(ch); }
            }
        }
        cats.into_iter().map(|x| x.0).collect()
    }
    /// Anarchy: who made channel `ch` (None: the creator's first channel, or not a made one).
    pub fn anarchy_channel_creator(&self, ch: &ChannelId) -> Option<(PublicId, [u8; 16])> {
        let sys = anarchy_channels_channel(&self.id());
        self.messages.iter().find(|m| m.channel == sys && anarchy_channel_def(&m.body).is_some() && anarchy_channel_id(&m.id) == *ch).map(|m| (m.author, m.id))
    }
    /// Anarchy: who made category `cat`.
    pub fn anarchy_category_creator(&self, cat: &[u8; 8]) -> Option<PublicId> {
        let sys = anarchy_channels_channel(&self.id());
        self.messages.iter().find(|m| m.channel == sys && anarchy_category_name(&m.body).is_some() && anarchy_category_id(&m.id) == *cat).map(|m| m.author)
    }
    /// The owner's channels and the ones moderators made.
    pub fn channels(&self) -> Vec<Channel> {
        let mut v = self.meta.channels.clone();
        // Anarchy: anyone's "new channel" posts (the channel's id comes from the post's), the oldest first.
        if self.is_anarchy() {
            let sys = anarchy_channels_channel(&self.id());
            let mut defs: Vec<&ServerMsg> = self.messages.iter().filter(|m| m.channel == sys).collect();
            defs.sort_by(|a, b| a.sent_at.cmp(&b.sent_at).then(a.id.cmp(&b.id)));
            let mut creator: std::collections::HashMap<ChannelId, PublicId> = std::collections::HashMap::new();
            for m in &defs {
                if v.len() >= ANARCHY_MAX_CHANNELS { break; }
                let id = anarchy_channel_id(&m.id);
                if let Some((_, n)) = anarchy_channel_def(&m.body) { if !v.iter().any(|c| c.id == id) { v.push(Channel { id, name: n.to_string() }); creator.insert(id, m.author); } }
            }
            // A channel's own creator can rename it (newest rename wins); nobody else's rename counts.
            for m in &defs {
                if let Some((ch, n)) = anarchy_channel_rename_def(&m.body) {
                    if creator.get(&ch) == Some(&m.author) { if let Some(c) = v.iter_mut().find(|c| c.id == ch) { c.name = n.to_string(); } }
                }
            }
            return v;
        }
        if let Some(l) = &self.layout { v.extend(l.channels.iter().filter(|c| !self.meta.channels.iter().any(|x| x.id == c.id)).cloned()); }
        v
    }
    /// Nobody is banned from an anarchy server.
    pub fn is_banned(&self, id: &PublicId) -> bool { !self.is_anarchy() && (self.meta.banned.contains(id) || self.layout.as_ref().map_or(false, |l| l.banned.contains(id))) }
    /// Nobody has permissions in an anarchy server (its creator neither).
    pub fn perms_of(&self, id: &PublicId) -> u32 { if self.is_anarchy() { 0 } else { self.layout().perms_of(&self.meta.owner, id) } }
    pub fn can(&self, id: &PublicId, p: u32) -> bool { self.perms_of(id) & p != 0 }
    /// A new layout, changed by me (if I'm allowed to make that change).
    pub fn edit_layout(&self, me: &Identity, f: impl FnOnce(&mut Layout)) -> Result<Layout> {
        if self.is_anarchy() { return Err(Error::NotAllowed("an anarchy server has no roles, permissions or moderation")); }
        let cur = self.layout();
        let mut l = cur.clone();
        f(&mut l);
        l.server = self.id();
        l.version = cur.version + 1;
        l.editor = me.public();
        l.sig = me.sign(&layout_bytes(&l));
        if !self.layout_allowed(&cur, &l) { return Err(Error::FriendString("you don't have permission to do that")); }
        Ok(l)
    }
    /// Should `new` replace the layout I have?
    pub fn accept_layout(&self, new: &Layout) -> bool {
        let cur = self.layout();
        if new.server != self.id() || self.is_anarchy() { return false; }
        if self.layout.is_some() && (new.version < cur.version || (new.version == cur.version && new.sig <= cur.sig)) { return false; }
        new.editor.verify(&layout_bytes(new), &new.sig).is_ok() && self.layout_allowed(&cur, new)
    }
    fn layout_allowed(&self, cur: &Layout, new: &Layout) -> bool {
        if !new.sane() { return false; }
        let owner = &self.meta.owner;
        if &new.editor == owner { return true; }
        if self.is_banned(&new.editor) { return false; }
        let p = cur.perms_of(owner, &new.editor);
        if p == 0 { return false; }
        let top = cur.top_rank(&new.editor);
        // Roles ranked at or above mine stay exactly as they are, in place, given to the same people.
        let keep = top.saturating_add(1).min(cur.roles.len());
        if new.roles.len() < keep || new.roles[..keep] != cur.roles[..keep] { return false; }
        let guarded: Vec<RoleId> = cur.roles[..keep].iter().map(|r| r.id).collect();
        let pairs = |l: &Layout| { let mut v: Vec<([u8; 32], RoleId)> = l.assigned.iter().flat_map(|(m, rs)| rs.iter().filter(|r| guarded.contains(r)).map(move |r| (m.0, *r))).collect(); v.sort(); v.dedup(); v };
        if pairs(cur) != pairs(new) { return false; }
        // Nobody hands out permissions they don't have.
        if new.roles.iter().any(|r| r.perms & !p != 0 && !cur.roles.contains(r)) { return false; }
        if (new.roles != cur.roles || new.assigned != cur.assigned || new.post_roles != cur.post_roles) && p & perm::MANAGE_ROLES == 0 { return false; }
        if (new.categories != cur.categories || new.channels != cur.channels) && p & perm::MANAGE_CHANNELS == 0 { return false; }
        if new.banned != cur.banned {
            if p & perm::BAN == 0 { return false; }
            // Not the owner, nor anyone ranked at or above me (unbanning is fine).
            if new.banned.iter().filter(|b| !cur.banned.contains(b)).any(|b| b == owner || cur.top_rank(b) <= top) { return false; }
        }
        true
    }
    pub fn create(me: &Identity, my_name: &str, my_onion: &str, name: &str, icon: Option<Vec<u8>>) -> Result<ServerFile> {
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        let mut meta = ServerMeta {
            server: rand16(), version: 1, name: name.trim().into(), icon, owner: me.public(),
            channels: vec![Channel { id: new_channel_id(), name: "general".into() }], banned: vec![], sig: vec![],
        };
        meta.sane()?;
        meta.sig = me.sign(&meta.signing_bytes());
        let mut f = ServerFile { key, meta, tickets: vec![], messages: vec![], layout: None, bulletin: None };
        let t = f.ticket(me, my_name, my_onion, 0, false);
        f.merge_tickets(vec![t]);
        Ok(f)
    }
    pub fn id(&self) -> ServerId { self.meta.server }
    /// An anarchy server (see `ANARCHY_MAGIC`)?
    pub fn is_anarchy(&self) -> bool { anarchy_limit(&self.meta.server).is_some() }
    /// Its member limit (0 = unlimited); None for other servers.
    pub fn anarchy_limit(&self) -> Option<u32> { anarchy_limit(&self.meta.server) }
    /// The chosen member limit this server carries in its id (anarchy or host); None for a plain
    /// server (capped at `MAX_MEMBERS`) or a community (unlimited). 0 = unlimited.
    pub fn member_limit(&self) -> Option<u32> { id_member_limit(&self.meta.server) }
    /// A new normal ("host") server whose creator picked the member limit (`limit` members at most;
    /// 0 = unlimited, else at least 2). Unlike anarchy it keeps roles/permissions. No cloud needed.
    pub fn create_with_limit(me: &Identity, my_name: &str, my_onion: &str, name: &str, icon: Option<Vec<u8>>, limit: u32) -> Result<ServerFile> {
        let mut f = Self::create(me, my_name, my_onion, name, icon)?;
        f.meta.server = new_host_id(limit);
        f.meta.sig = me.sign(&f.meta.signing_bytes());
        f.tickets.clear();
        let t = f.ticket(me, my_name, my_onion, 0, false);
        f.merge_tickets(vec![t]);
        Ok(f)
    }
    /// A new anarchy server: `limit` members at most (0 = unlimited, else at least 2), forever.
    pub fn create_anarchy(me: &Identity, my_name: &str, my_onion: &str, name: &str, icon: Option<Vec<u8>>, limit: u32) -> Result<ServerFile> {
        let name = name.trim().trim_start_matches(ANARCHY_PREFIX);
        let mut f = Self::create(me, my_name, my_onion, &format!("{ANARCHY_PREFIX}{name}"), icon)?;
        f.meta.server = new_anarchy_id(limit);
        f.meta.sig = me.sign(&f.meta.signing_bytes());
        f.tickets.clear();
        let t = f.ticket(me, my_name, my_onion, 0, false);
        f.merge_tickets(vec![t]);
        Ok(f)
    }

    /// Current members: latest ticket per person, not left, not banned, first 5 by join time.
    pub fn members(&self) -> Vec<Member> {
        let mut v: Vec<&MemberTicket> = self.tickets.iter().filter(|t| !t.left && !self.is_banned(&t.member.id)).collect();
        v.sort_by(|a, b| (a.member.id != self.meta.owner).cmp(&(b.member.id != self.meta.owner)).then(a.joined_at.cmp(&b.joined_at)).then(a.member.id.0.cmp(&b.member.id.0)));
        let cap = match self.member_limit() { Some(0) => usize::MAX, Some(n) => n as usize, None if self.is_community() => usize::MAX, None if self.is_group() => MAX_GROUP_MEMBERS, None => MAX_MEMBERS };
        v.into_iter().take(cap).map(|t| t.member.clone()).collect()
    }
    pub fn is_community(&self) -> bool { is_community(&self.meta.name) }
    /// The thread channel a message id started, if `ch` is one of this server's threads.
    pub fn thread_of(&self, ch: &ChannelId) -> Option<&ServerMsg> {
        let forums: Vec<ChannelId> = self.channels().iter().filter(|c| is_thread_channel(&c.name)).map(|c| c.id).collect();
        self.messages.iter().find(|m| forums.contains(&m.channel) && thread_channel(&m.id) == *ch)
    }
    /// Can `author` post in channel `ch`? Communities: in normal channels only the owner and roles
    /// with "Post in announcement channels"; anyone in thread channels (= start a thread) and threads.
    /// A channel limited to some roles: those roles, admins and the owner.
    pub fn may_post(&self, author: &PublicId, ch: &ChannelId) -> bool {
        // Anarchy: anyone, anywhere (the hidden "new channel" channel too).
        if self.is_anarchy() { let _ = author; return *ch == anarchy_channels_channel(&self.id()) || self.channels().iter().any(|c| &c.id == ch) || self.thread_of(ch).is_some(); }
        let chans = self.channels();
        let Some(c) = chans.iter().find(|c| &c.id == ch) else { return self.thread_of(ch).is_some() };
        let p = self.perms_of(author);
        if let Some((_, only)) = self.layout.as_ref().and_then(|l| l.post_roles.iter().find(|(x, _)| x == ch)) {
            if !only.is_empty() {
                let mine = self.layout().roles_of(author);
                return p & perm::ADMIN != 0 || only.iter().any(|r| mine.contains(r));
            }
        }
        // Voice and repository channels: anyone (unless limited to some roles, above).
        is_voice_channel(&c.name) || is_repo_channel(&c.name) || !self.is_community() || is_thread_channel(&c.name) || p & perm::POST != 0
    }
    pub fn is_member(&self, id: &PublicId) -> bool { self.members().iter().any(|m| &m.id == id) }
    pub fn member(&self, id: &PublicId) -> Option<Member> { self.members().into_iter().find(|m| &m.id == id) }
    pub fn ticket_of(&self, id: &PublicId) -> Option<&MemberTicket> { self.tickets.iter().find(|t| &t.member.id == id) }
    /// Would `id` get a seat if they joined now?
    pub fn has_room_for(&self, id: &PublicId) -> bool {
        match self.member_limit() {
            Some(limit) => limit == 0 || self.is_member(id) || self.members().len() < limit as usize,
            None if self.is_community() => true,
            None => self.is_member(id) || self.members().len() < if self.is_group() { MAX_GROUP_MEMBERS } else { MAX_MEMBERS },
        }
    }
    /// A group DM (listed with your DMs; smaller cap than a server).
    pub fn is_group(&self) -> bool { is_group(&self.meta.name) }

    /// A new ticket for me (join, update, or leave). `now` = join time if this is my first.
    pub fn ticket(&self, me: &Identity, name: &str, onion: &str, now: u64, left: bool) -> MemberTicket {
        let prev = self.ticket_of(&me.public());
        let rejoin = prev.map_or(true, |p| p.left) && !left;
        let mut t = MemberTicket {
            server: self.meta.server,
            member: Member { id: me.public(), name: crate::identity::clip_name(name), onion: onion.into() },
            joined_at: if rejoin { now } else { prev.map_or(now, |p| p.joined_at) },
            seq: prev.map_or(1, |p| p.seq + 1), left, sig: vec![],
        };
        t.sig = me.sign(&t.signing_bytes());
        t
    }
    /// Keep the highest-seq valid ticket per person. Returns true if anything changed.
    pub fn merge_tickets(&mut self, ts: Vec<MemberTicket>) -> bool {
        let mut changed = false;
        for t in ts {
            if t.server != self.meta.server || t.verify().is_err() { continue; }
            match self.tickets.iter_mut().find(|x| x.member.id == t.member.id) {
                Some(x) if x.seq >= t.seq => {}
                Some(x) => { *x = t; changed = true; }
                None => { self.tickets.push(t); changed = true; }
            }
        }
        changed
    }
    /// Owner only: a new signed meta.
    pub fn edit(&self, me: &Identity, f: impl FnOnce(&mut ServerMeta)) -> Result<ServerMeta> {
        if me.public() != self.meta.owner { return Err(Error::FriendString("only the server owner can do that")); }
        if self.is_anarchy() { return Err(Error::NotAllowed("an anarchy server can't be changed (its member limit is the only setting, chosen when it was made)")); }
        let mut m = self.meta.clone();
        f(&mut m);
        m.version = self.meta.version + 1;
        m.sane()?;
        m.sig = me.sign(&m.signing_bytes());
        Ok(m)
    }

    /// Add messages (verified, deduped, from people who have a ticket and aren't banned),
    /// keep the newest 100 per channel. Returns the new ones.
    pub fn merge(&mut self, msgs: Vec<ServerMsg>) -> Vec<ServerMsg> { self.merge_with(msgs, false) }
    /// Messages the host vouches for (its bulletin, or sent by the host itself): a banned person's
    /// posts from before the ban are kept, like Discord (the host can still delete them). Nothing new
    /// gets in that way: a banned person can't reach anyone, the host included.
    pub fn merge_from_host(&mut self, msgs: Vec<ServerMsg>) -> Vec<ServerMsg> { self.merge_with(msgs, true) }
    fn merge_with(&mut self, mut msgs: Vec<ServerMsg>, vouched: bool) -> Vec<ServerMsg> {
        let mut fresh = vec![];
        let known: Vec<ChannelId> = self.channels().iter().map(|c| c.id).collect();
        msgs.sort_by_key(|m| !known.contains(&m.channel)); // thread starters before their replies
        for m in msgs {
            if let Some(x) = self.messages.iter_mut().find(|x| x.id == m.id) {
                // A cloud-upgraded re-send of a message we already have (its attachment reached the
                // host's cloud): adopt it so we can fetch from the cloud. Author-signed, strictly
                // additive (a cloud locator appears where there was none); never re-announced as new.
                if m.author == x.author && m.verify().is_ok() && att_cloud_upgrade(&x.body, &m.body) { *x = m; }
                continue;
            }
            if !self.may_post(&m.author, &m.channel) { continue; }
            if m.sent_at > unix_now().saturating_add(MAX_FUTURE_SECS) { continue; }
            // Communities have too many members to always know everyone's ticket: a valid signature is enough there.
            // (Anarchy: posts travel hop by hop, maybe ahead of their author's ticket: a valid signature is enough too.)
            if (self.ticket_of(&m.author).is_none() && !self.is_community() && !self.is_anarchy()) || (self.is_banned(&m.author) && !vouched) || m.verify().is_err() { continue; }
            fresh.push(m.clone());
            self.messages.push(m);
        }
        if !fresh.is_empty() { self.trim(); }
        fresh
    }
    /// On this device: the whole history (up to a very generous safety cap per channel).
    pub fn trim(&mut self) { self.trim_with(KEEP_ON_DEVICE, KEEP_ON_DEVICE, KEEP_ON_DEVICE); }
    /// What goes into cloud storage: the newest 100 per channel (200 threads per forum), plus the
    /// moves of games still shown.
    pub fn cloud_cut(&mut self) { self.trim_with(KEEP_PER_CHANNEL, KEEP_THREADS, KEEP_GAME_STEPS); }
    /// `msgs` (from this server) cut down for cloud storage, like `cloud_cut`.
    pub fn for_cloud(&self, msgs: Vec<ServerMsg>) -> Vec<ServerMsg> {
        let mut f = ServerFile { key: self.key, meta: self.meta.clone(), tickets: vec![], messages: msgs, layout: None, bulletin: None };
        f.cloud_cut();
        f.messages
    }
    fn trim_with(&mut self, per_channel: usize, threads_per_forum: usize, game_steps: usize) {
        self.messages.sort_by(|a, b| a.sent_at.cmp(&b.sent_at).then(a.id.cmp(&b.id)));
        let all = self.channels();
        let forums: Vec<ChannelId> = all.iter().filter(|c| is_thread_channel(&c.name)).map(|c| c.id).collect();
        let mut chans: Vec<(ChannelId, usize)> = all.iter().map(|c| (c.id, if forums.contains(&c.id) { threads_per_forum } else { per_channel })).collect();
        // Anarchy: the "new channel" posts are the channel list: keep them all.
        let sys = self.is_anarchy().then(|| anarchy_channels_channel(&self.id()));
        if let Some(sys) = sys { chans.push((sys, ANARCHY_MAX_CHANNELS * 2)); }
        // Threads of the forum channels count as channels too (while their starter is kept).
        let threads: Vec<ChannelId> = self.messages.iter().filter(|m| forums.contains(&m.channel)).map(|m| thread_channel(&m.id)).collect();
        chans.extend(threads.into_iter().map(|t| (t, per_channel)));
        // Minigame moves don't count towards the channel's messages (a long chess game would push
        // the chat out): they have their own cap. Each carries the board, so a game whose start
        // is gone still shows from them.
        let step = |m: &ServerMsg| crate::games::GameMsg::find(&m.body).filter(|g| g.hidden()).map(|g| g.game);
        for (c, keep) in &chans {
            let n = self.messages.iter().filter(|m| m.channel == *c && step(m).is_none()).count();
            if n > *keep {
                let mut drop = n - keep;
                self.messages.retain(|m| if m.channel == *c && drop > 0 && step(m).is_none() { drop -= 1; false } else { true });
            }
            let n = self.messages.iter().filter(|m| m.channel == *c && step(m).is_some()).count();
            if n > game_steps {
                let mut drop = n - game_steps;
                self.messages.retain(|m| if m.channel == *c && drop > 0 && step(m).is_some() { drop -= 1; false } else { true });
            }
        }
        // Replies whose thread starter is gone go too.
        let alive: std::collections::HashSet<ChannelId> = all.iter().map(|c| c.id).chain(sys)
            .chain(self.messages.iter().filter(|m| forums.contains(&m.channel)).map(|m| thread_channel(&m.id))).collect();
        self.messages.retain(|m| alive.contains(&m.channel));
    }
    pub fn channel_msgs(&self, c: ChannelId) -> Vec<ServerMsg> { self.messages.iter().filter(|m| m.channel == c).cloned().collect() }

    // ---- export / import ----
    fn raw(&self, with_history: bool) -> Vec<u8> {
        let f = ServerFile { key: self.key, meta: self.meta.clone(), tickets: self.tickets.clone(), messages: if with_history { self.messages.clone() } else { vec![] }, layout: None, bulletin: None };
        let mut b = postcard::to_allocvec(&f).unwrap();
        // After the file (older versions ignore it): the layout and the bulletin link.
        b.extend(postcard::to_allocvec(&(&self.layout, &self.bulletin)).unwrap());
        b
    }
    /// `.anarchiaserver` file (older `.reaperserver` ones are the same format): magic + optional passphrase layer.
    pub fn export_file(&self, passphrase: Option<&str>) -> Vec<u8> {
        let raw = self.raw(true);
        let mut out = FILE_MAGIC.to_vec();
        match passphrase {
            None => { out.push(0); out.extend(raw); }
            Some(p) => { out.push(1); out.extend(seal_pass(p, &raw)); }
        }
        out
    }
    pub fn import_file(data: &[u8], passphrase: Option<&str>) -> Result<ServerFile> {
        if data.len() < 8 || &data[..7] != FILE_MAGIC { return Err(Error::FriendString("not an Anarchia server file")); }
        let raw = match data[7] {
            0 => data[8..].to_vec(),
            1 => open_pass(passphrase.ok_or(Error::FriendString("passphrase required"))?, &data[8..])?,
            _ => return Err(Error::FriendString("unknown server file version")),
        };
        Self::from_raw(&raw)
    }
    pub fn file_needs_passphrase(data: &[u8]) -> bool { data.len() > 8 && &data[..7] == FILE_MAGIC && data[7] == 1 }
    /// Copy-paste string. History is optional so the string stays short.
    pub fn export_string(&self, passphrase: Option<&str>, with_history: bool) -> String {
        let raw = self.raw(with_history);
        match passphrase { None => format!("{STR_PLAIN}{}", B64.encode(raw)), Some(p) => format!("{STR_ENC}{}", B64.encode(seal_pass(p, &raw))) }
    }
    pub fn string_needs_passphrase(s: &str) -> bool { s.trim().starts_with(STR_ENC) || s.trim().starts_with(OLD_STR_ENC) }
    pub fn import_string(s: &str, passphrase: Option<&str>) -> Result<ServerFile> {
        let s = s.trim();
        let raw = if let Some(b) = s.strip_prefix(STR_ENC).or_else(|| s.strip_prefix(OLD_STR_ENC)) {
            let d = B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?;
            open_pass(passphrase.ok_or(Error::FriendString("passphrase required"))?, &d)?
        } else if let Some(b) = s.strip_prefix(STR_PLAIN).or_else(|| s.strip_prefix(OLD_STR_PLAIN)) {
            B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?
        } else { return Err(Error::FriendString("not an Anarchia server string")); };
        Self::from_raw(&raw)
    }
    fn from_raw(raw: &[u8]) -> Result<ServerFile> {
        let (mut f, rest): (ServerFile, &[u8]) = postcard::take_from_bytes(raw).map_err(|_| Error::FriendString("corrupt server file"))?;
        f.meta.verify().map_err(|_| Error::FriendString("server file signature is invalid"))?;
        f.meta.sane()?;
        if let Ok((layout, bulletin)) = postcard::from_bytes::<(Option<Layout>, Option<(crate::mailbox::Endpoint, [u8; 32], Vec<u8>)>)>(rest) {
            if let Some(l) = layout { if f.accept_layout(&l) { f.layout = Some(l); } }
            f.bulletin = bulletin.filter(|(ep, k, sig)| verify_bulletin_link(&f.meta.owner, &f.meta.server, ep, k, sig));
        }
        let tickets = std::mem::take(&mut f.tickets);
        f.merge_tickets(tickets);
        let msgs = std::mem::take(&mut f.messages);
        f.merge(msgs);
        Ok(f)
    }

    // ---- packets between members ----
    pub fn seal(&self, p: &Packet) -> Vec<u8> { seal_with(&self.key, p) }
    pub fn open(&self, data: &[u8]) -> Result<Packet> { open_with(&self.key, data) }
    /// Proof on `Wire::ServerHi` that the sender holds the key.
    pub fn proof(&self, from: &PublicId) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.key);
        h.update(b"reaper-srv-hi");
        h.update(&self.meta.server);
        h.update(&from.0);
        *h.finalize().as_bytes()
    }
}

fn kdf(pass: &str, salt: &[u8]) -> [u8; 32] { let mut k = [0u8; 32]; Argon2::default().hash_password_into(pass.as_bytes(), salt, &mut k).unwrap(); k }
fn seal_pass(p: &str, raw: &[u8]) -> Vec<u8> {
    let (mut salt, mut nonce) = ([0u8; 16], [0u8; 24]);
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let ct = XChaCha20Poly1305::new((&kdf(p, &salt)).into()).encrypt(XNonce::from_slice(&nonce), raw).unwrap();
    [&salt[..], &nonce[..], &ct].concat()
}
fn open_pass(p: &str, d: &[u8]) -> Result<Vec<u8>> {
    if d.len() < 40 + 16 { return Err(Error::FriendString("truncated")); }
    XChaCha20Poly1305::new((&kdf(p, &d[..16])).into()).decrypt(XNonce::from_slice(&d[16..40]), &d[40..]).map_err(|_| Error::FriendString("wrong passphrase"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_only_change_what_they_are_allowed_to() {
        let owner = Identity::generate();
        let (admin, mod_, user) = (Identity::generate(), Identity::generate(), Identity::generate());
        let mut f = ServerFile::create(&owner, "O", "o.onion", "S", None).unwrap();
        let l = f.edit_layout(&owner, |l| {
            l.roles = vec![Role { id: [1; 8], name: "Admin".into(), color: [0; 3], perms: perm::ADMIN }, Role { id: [2; 8], name: "Mod".into(), color: [0; 3], perms: perm::BAN | perm::MANAGE_CHANNELS }];
            l.assigned = vec![(admin.public(), vec![[1; 8]]), (mod_.public(), vec![[2; 8]])];
        }).unwrap();
        assert!(f.accept_layout(&l)); f.layout = Some(l);
        assert_eq!(f.perms_of(&admin.public()), perm::ALL);
        // A mod can make categories and ban plain users, but not ban the admin or touch roles.
        let ok = f.edit_layout(&mod_, |l| { l.categories.push(Category { id: [3; 8], name: "Personal".into(), channels: vec![] }); l.banned.push(user.public()); }).unwrap();
        assert!(f.accept_layout(&ok));
        assert!(f.edit_layout(&mod_, |l| l.banned.push(admin.public())).is_err());
        assert!(f.edit_layout(&mod_, |l| l.roles[1].perms = perm::ALL).is_err());
        assert!(f.edit_layout(&user, |l| l.categories.clear()).is_err());
        // The admin can't change the admin role itself, but can change the one below.
        assert!(f.edit_layout(&admin, |l| l.roles[0].name = "Boss".into()).is_err());
        assert!(f.edit_layout(&admin, |l| l.roles[1].perms |= perm::MANAGE_MESSAGES).is_ok());
        // A forged editor field doesn't verify.
        let mut fake = ok.clone(); fake.editor = owner.public(); fake.version += 5;
        assert!(!f.accept_layout(&fake));
        f.layout = Some(ok);
        assert!(f.is_banned(&user.public()) && !f.is_member(&user.public()));
        // Exports carry the layout (the owner's countersigned copy: a newcomer can't check a
        // moderator's signature against versions it never saw).
        let cs = f.edit_layout(&owner, |_| {}).unwrap(); f.layout = Some(cs);
        let g = ServerFile::import_string(&f.export_string(None, false), None).unwrap();
        assert_eq!(g.layout().categories.len(), 1);
        // A voice channel limited to a role: no call for people without it.
        let vc = Channel { id: [5; 8], name: format!("{VOICE_PREFIX}staff") };
        let lim = f.edit_layout(&owner, |l| { l.channels.push(vc.clone()); l.post_roles.push((vc.id, vec![[2; 8]])); }).unwrap();
        let mut g2 = f.clone(); g2.layout = Some(lim);
        assert!(g2.may_post(&mod_.public(), &vc.id) && !g2.may_post(&Identity::generate().public(), &vc.id));
        // Invites made before the rename still work.
        let old = f.export_string(None, false).replacen("anarchia-srv1:", "reaper-srv1:", 1);
        assert!(old.starts_with("reaper-srv1:") && ServerFile::import_string(&old, None).is_ok());
    }

    #[test]
    fn twenty_members_then_full() {
        let owner = Identity::generate();
        let mut f = ServerFile::create(&owner, "Owner", "o.onion", "Big", None).unwrap();
        let people: Vec<Identity> = (0..MAX_MEMBERS).map(|_| Identity::generate()).collect();
        for (i, p) in people.iter().enumerate() {
            let room = f.has_room_for(&p.public());
            let t = f.ticket(p, &format!("p{i}"), "x.onion", 10 + i as u64, false);
            f.merge_tickets(vec![t]);
            assert_eq!(room, i + 1 < MAX_MEMBERS, "member {} of {MAX_MEMBERS}", i + 2);
        }
        assert_eq!(f.members().len(), MAX_MEMBERS);
        assert!(!f.has_room_for(&Identity::generate().public()), "full at {MAX_MEMBERS}");
    }

    #[test]
    fn rekey_reaches_members_but_not_the_banned() {
        let owner = Identity::generate();
        let (amy, bob) = (Identity::generate(), Identity::generate());
        let mut f = ServerFile::create(&owner, "Owner", "o.onion", "Club", None).unwrap();
        for (who, n) in [(&amy, "Amy"), (&bob, "Bob")] { let t = f.ticket(who, n, "x.onion", 5, false); f.merge_tickets(vec![t]); }
        let m = f.edit(&owner, |m| m.banned.push(bob.public())).unwrap();
        f.meta = m;
        let (r, key) = make_rekey(&f, &owner, 1);
        assert_eq!(open_rekey(&owner.public(), &amy, &r), Some(key));
        assert_eq!(open_rekey(&owner.public(), &bob, &r), None, "banned member gets no box");
        let mut forged = r.clone(); forged.epoch = 9;
        assert_eq!(open_rekey(&owner.public(), &amy, &forged), None, "signature covers the epoch");
        let bk = [7u8; 32];
        let b = BulletinFile::make(&owner, &f, Some(r), 10).seal(&bk);
        let got = BulletinFile::open(&bk, &b, &f.id(), &owner.public()).unwrap();
        assert_eq!(got.rekey.unwrap().epoch, 1);
        assert!(BulletinFile::open(&bk, &b, &f.id(), &amy.public()).is_none(), "only the owner's bulletin counts");
    }

    #[test]
    fn join_cap_leave_ban() {
        let owner = Identity::generate();
        let mut f = ServerFile::create(&owner, "Own", "own.onion", "Club", None).unwrap();
        let ids: Vec<Identity> = (0..MAX_MEMBERS).map(|_| Identity::generate()).collect();
        // Everyone joins "at once" from the same copy: tickets merge without conflict.
        let tickets: Vec<MemberTicket> = ids.iter().enumerate().map(|(i, id)| f.ticket(id, &format!("m{i}"), "x.onion", 100 + i as u64, false)).collect();
        f.merge_tickets(tickets.clone());
        let members = f.members();
        assert_eq!(members.len(), MAX_MEMBERS, "cap");
        assert_eq!(members[0].id, owner.public());
        assert!(!f.is_member(&ids[MAX_MEMBERS - 1].public()), "latest joiner is the one left out");
        // Forged ticket (someone else's id) is ignored.
        let mut forged = tickets[0].clone(); forged.seq = 99; forged.left = true;
        assert!(!f.merge_tickets(vec![forged]));
        // Leave frees a seat.
        let leave = f.ticket(&ids[0], "m0", "x.onion", 200, true);
        f.merge_tickets(vec![leave]);
        assert!(f.is_member(&ids[MAX_MEMBERS - 1].public()));
        // Only the owner edits settings; owner bans.
        assert!(f.edit(&ids[1], |m| m.name = "Hijack".into()).is_err());
        let m = f.edit(&owner, |m| m.banned.push(ids[1].public())).unwrap();
        assert!(accept_meta(&f.meta, &m));
        f.meta = m;
        assert!(!f.is_member(&ids[1].public()));
        let mut old = f.meta.clone(); old.version = 1;
        assert!(!accept_meta(&f.meta, &old));
    }

    #[test]
    fn oversized_or_future_posts_are_refused_and_batches_fit_a_frame() {
        let owner = Identity::generate();
        let mut f = ServerFile::create(&owner, "Own", "own.onion", "Club", None).unwrap();
        let ch = f.meta.channels[0].id;
        let now = unix_now();
        // A huge author name (it used to make every sync batch holding it too big to send).
        let mut big = ServerMsg::new(&owner, "Own", ch, "hi", now);
        big.author_name = "x".repeat(900_000);
        big.sig = owner.sign(&big.signing_bytes());
        assert!(big.verify().is_err());
        // Dated far ahead: refused for now (it would sit at the end forever).
        let future = ServerMsg::new(&owner, "Own", ch, "from the future", now + 10 * 86_400);
        let soon = ServerMsg::new(&owner, "Own", ch, "clock a bit fast", now + 3_600);
        let fresh = f.merge(vec![big, future, soon]);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].body, "clock a bit fast");
        // Names are cut to 15 characters.
        assert_eq!(ServerMsg::new(&owner, "  A very long display name ", ch, "x", now).author_name, "A very long dis");
        // Batches: never more than the count, and each well under one frame.
        let msgs: Vec<ServerMsg> = (0..400).map(|i| ServerMsg::new(&owner, "Own", ch, &"y".repeat(if i % 2 == 0 { 3_900 } else { 10 }), now)).collect();
        let batches = msg_batches(&msgs, 150);
        assert_eq!(batches.iter().map(|b| b.len()).sum::<usize>(), 400);
        for b in &batches {
            assert!(b.len() <= 150);
            assert!(postcard::to_allocvec(&Packet::Msgs(b.clone())).unwrap().len() < crate::protocol::MAX_FRAME);
        }
    }

    #[test]
    fn game_moves_dont_push_chat_out() {
        use crate::games::{GameKind, GameMsg, Op};
        let owner = Identity::generate();
        let mut f = ServerFile::create(&owner, "Own", "own.onion", "Club", None).unwrap();
        let ch = f.meta.channels[0].id;
        let step = |op| GameMsg { game: "0a0b0c0d".into(), op }.encode();
        let mut msgs: Vec<ServerMsg> = (0..90).map(|i| ServerMsg::new(&owner, "Own", ch, &format!("m{i}"), 1000 + i)).collect();
        msgs.push(ServerMsg::new(&owner, "Own", ch, &step(Op::New(GameKind::Chess)), 2000));
        msgs.extend((0..300).map(|i| ServerMsg::new(&owner, "Own", ch, &step(Op::Move { ply: i, mv: "e2e4".into(), snap: None }), 3000 + i as u64)));
        // An old game whose start is gone: its moves stay (they carry the board).
        msgs.extend((0..5).map(|i| ServerMsg::new(&owner, "Own", ch, &GameMsg { game: "ffff".into(), op: Op::Join }.encode(), 10 + i)));
        f.merge(msgs);
        assert_eq!(f.messages.len(), 91 + 300 + 5, "this device keeps everything");
        f.cloud_cut();
        let chat = f.messages.iter().filter(|m| !crate::games::is_step(&m.body)).count();
        assert_eq!(chat, 91, "all the chat and the game's start are still here");
        assert_eq!(f.messages.len(), 91 + 305);
        // More chat pushes the oldest chat out of the cloud copy as usual; the running game stays.
        f.merge((0..20).map(|i| ServerMsg::new(&owner, "Own", ch, &format!("n{i}"), 5000 + i)).collect());
        f.cloud_cut();
        assert_eq!(f.messages.iter().filter(|m| !crate::games::is_step(&m.body)).count(), 100);
        assert_eq!(f.messages.iter().filter(|m| crate::games::is_step(&m.body)).count(), 305);
    }

    #[test]
    fn messages_signed_trimmed_and_files_roundtrip() {
        let owner = Identity::generate();
        let mut f = ServerFile::create(&owner, "Own", "own.onion", "Club", Some(vec![1, 2, 3])).unwrap();
        let ch = f.meta.channels[0].id;
        let mut msgs: Vec<ServerMsg> = (0..130).map(|i| ServerMsg::new(&owner, "Own", ch, &format!("m{i}"), 1000 + i)).collect();
        let stranger = Identity::generate();
        msgs.push(ServerMsg::new(&stranger, "X", ch, "spam", 5000));
        let mut forged = ServerMsg::new(&owner, "Own", ch, "real", 6000); forged.body = "forged".into();
        msgs.push(forged);
        f.merge(msgs);
        assert_eq!(f.messages.len(), 130, "this device keeps the whole history");
        assert_eq!(f.for_cloud(f.messages.clone()).len(), 100, "the cloud copy has the newest 100");
        f.cloud_cut();
        assert_eq!(f.messages.len(), 100);
        assert_eq!(f.messages[0].body, "m30");
        assert!(f.messages.iter().all(|m| m.author == owner.public()));

        let file = f.export_file(Some("pw"));
        assert!(ServerFile::file_needs_passphrase(&file));
        assert!(ServerFile::import_file(&file, Some("nope")).is_err());
        let g = ServerFile::import_file(&file, Some("pw")).unwrap();
        assert_eq!((g.meta.name.as_str(), g.meta.icon.clone(), g.messages.len(), g.key), ("Club", Some(vec![1, 2, 3]), 100, f.key));
        assert_eq!(g.members().len(), 1);
        let s = f.export_string(None, false);
        let h = ServerFile::import_string(&s, None).unwrap();
        assert!(h.messages.is_empty() && h.meta == f.meta);

        let pkt = f.seal(&Packet::Msgs(vec![]));
        assert!(h.open(&pkt).is_ok());
        let other = ServerFile::create(&owner, "Own", "o", "Other", None).unwrap();
        assert!(other.open(&pkt).is_err(), "other server's key can't open it");
    }
}

// ---------------- locked threads ----------------

/// How a thread is locked (from its starter's body).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ThreadLock {
    Open,
    /// Needs a key (passphrase): the opening post and replies are encrypted; the title is visible.
    Key { salt: [u8; 16] },
    /// Only the starter's friends see it at all; never goes through anyone's cloud.
    Friends,
}
const LOCK_KEY: &str = "\u{2063}🔒k:";
const LOCK_FRIENDS: &str = "\u{2063}👥f";
const LOCKED_REPLY: &str = "\u{2063}🔒:";
/// The key for a key-locked thread, from its passphrase.
pub fn thread_key(pass: &str, salt: &[u8; 16]) -> [u8; 32] { kdf(pass.trim(), &[b"anarchia-thread".as_slice(), salt].concat()) }
pub fn thread_lock(starter_body: &str) -> ThreadLock {
    for l in starter_body.lines().skip(1) {
        if let Some(b) = l.strip_prefix(LOCK_KEY) {
            if let Some(d) = B64.decode(b.trim()).ok().filter(|d| d.len() > 16) { return ThreadLock::Key { salt: d[..16].try_into().unwrap() }; }
        }
        if l.starts_with(LOCK_FRIENDS) { return ThreadLock::Friends; }
    }
    ThreadLock::Open
}
/// Starter body of a key-locked thread: the title in the clear, the opening post encrypted.
pub fn locked_starter(title: &str, opening: &str, pass: &str) -> String {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let key = thread_key(pass, &salt);
    let sealed = seal_blob(&key, format!("anarchia-thread-ok\n{opening}").as_bytes());
    format!("{title}\n{LOCK_KEY}{}", B64.encode([&salt[..], &sealed].concat()))
}
pub fn friends_starter(title: &str, opening: &str) -> String {
    if opening.trim().is_empty() { format!("{title}\n{LOCK_FRIENDS}") } else { format!("{title}\n{LOCK_FRIENDS}\n{opening}") }
}
/// Does `key` open this key-locked starter? Returns the opening post.
pub fn open_locked_starter(starter_body: &str, key: &[u8; 32]) -> Option<String> {
    let b = starter_body.lines().skip(1).find_map(|l| l.strip_prefix(LOCK_KEY))?;
    let d = B64.decode(b.trim()).ok()?;
    let pt = String::from_utf8(open_blob(key, d.get(16..)?)?).ok()?;
    pt.strip_prefix("anarchia-thread-ok\n").map(String::from)
}
pub fn seal_locked_reply(key: &[u8; 32], text: &str) -> String { format!("{LOCKED_REPLY}{}", B64.encode(seal_blob(key, text.as_bytes()))) }
pub fn open_locked_reply(key: &[u8; 32], body: &str) -> Option<String> {
    let d = B64.decode(body.trim().strip_prefix(LOCKED_REPLY)?.trim()).ok()?;
    String::from_utf8(open_blob(key, &d)?).ok()
}
pub fn is_locked_reply(body: &str) -> bool { body.trim_start().starts_with(LOCKED_REPLY) }
/// Text to show for a starter (title, plus the opening post if it's readable), without lock markers.
pub fn starter_text(body: &str, key: Option<&[u8; 32]>) -> String {
    let title = body.lines().next().unwrap_or("").to_string();
    match thread_lock(body) {
        ThreadLock::Open => body.to_string(),
        ThreadLock::Friends => body.lines().filter(|l| !l.starts_with(LOCK_FRIENDS)).collect::<Vec<_>>().join("\n"),
        ThreadLock::Key { .. } => match key.and_then(|k| open_locked_starter(body, k)) {
            Some(o) if !o.trim().is_empty() => format!("{title}\n{o}"),
            Some(_) => title,
            None => title,
        },
    }
}

impl ServerFile {
    /// The lock of the thread a message belongs to (its starter's), if it's in a thread.
    pub fn lock_of(&self, m: &ServerMsg) -> ThreadLock {
        let chans = self.channels();
        if chans.iter().any(|c| c.id == m.channel && is_thread_channel(&c.name)) { return thread_lock(&m.body); }
        self.thread_of(&m.channel).map_or(ThreadLock::Open, |s| thread_lock(&s.body))
    }
    /// Must this message stay off every cloud (bulletin, member files)? Friends-only threads
    /// entirely, and the replies of key-locked threads (their starter, with only the title in the
    /// clear, may be listed).
    pub fn p2p_only(&self, m: &ServerMsg) -> bool {
        match self.lock_of(m) {
            ThreadLock::Open => false,
            ThreadLock::Friends => true,
            ThreadLock::Key { .. } => self.thread_of(&m.channel).is_some(),
        }
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    #[test]
    fn key_locked_threads_need_the_key() {
        let body = locked_starter("Secret plans", "the opening post", "hunter2");
        let ThreadLock::Key { salt } = thread_lock(&body) else { panic!() };
        assert!(!body.contains("opening"));
        assert_eq!(open_locked_starter(&body, &thread_key("hunter2", &salt)).as_deref(), Some("the opening post"));
        assert_eq!(open_locked_starter(&body, &thread_key("wrong", &salt)), None);
        let k = thread_key("hunter2", &salt);
        let r = seal_locked_reply(&k, "a reply");
        assert!(is_locked_reply(&r) && !r.contains("reply"));
        assert_eq!(open_locked_reply(&k, &r).as_deref(), Some("a reply"));
        assert_eq!(starter_text(&body, None), "Secret plans");
        assert_eq!(thread_lock(&friends_starter("Hi", "x")), ThreadLock::Friends);
        assert_eq!(starter_text(&friends_starter("Hi", "x"), None), "Hi\nx");
    }
}

// ---------------- replies and edits (server messages) ----------------
// Both are ordinary signed messages with a marker line, so they travel and sync like any other
// message (and stay encrypted inside key-locked threads).
const REPLY_MARK: &str = "\u{2063}↩";
const EDIT_MARK: &str = "\u{2063}✏";
/// Body of a reply to message `to`.
pub fn reply_body(to: &[u8; 16], text: &str) -> String { format!("{REPLY_MARK}{}\n{text}", B64.encode(to)) }
/// (replied-to message, the text without the marker).
pub fn split_reply(body: &str) -> (Option<[u8; 16]>, String) {
    let mut lines = body.splitn(2, '\n');
    let first = lines.next().unwrap_or("");
    match first.strip_prefix(REPLY_MARK).and_then(|b| B64.decode(b.trim()).ok()).and_then(|d| <[u8; 16]>::try_from(d.as_slice()).ok()) {
        Some(id) => (Some(id), lines.next().unwrap_or("").to_string()),
        None => (None, body.to_string()),
    }
}
/// Body of an edit of my message `of`.
pub fn edit_body(of: &[u8; 16], text: &str) -> String { format!("{EDIT_MARK}{}\n{text}", B64.encode(of)) }
pub fn parse_edit(body: &str) -> Option<([u8; 16], String)> {
    let mut lines = body.splitn(2, '\n');
    let id = lines.next()?.strip_prefix(EDIT_MARK).and_then(|b| B64.decode(b.trim()).ok()).and_then(|d| <[u8; 16]>::try_from(d.as_slice()).ok())?;
    Some((id, lines.next().unwrap_or("").to_string()))
}
/// Apply edits (an author's own, newest wins) and drop the edit messages themselves.
/// Returns the messages and the ids that were edited.
pub fn apply_edits(msgs: Vec<ServerMsg>) -> (Vec<ServerMsg>, std::collections::HashSet<[u8; 16]>) {
    let mut edits: std::collections::HashMap<[u8; 16], (u64, PublicId, String)> = Default::default();
    for m in &msgs {
        if let Some((of, text)) = parse_edit(&m.body) {
            let e = edits.entry(of).or_insert((0, m.author, String::new()));
            if m.sent_at >= e.0 && e.1 == m.author { *e = (m.sent_at, m.author, text); }
        }
    }
    let mut edited = std::collections::HashSet::new();
    let out = msgs.into_iter().filter(|m| parse_edit(&m.body).is_none()).map(|mut m| {
        if let Some((_, who, text)) = edits.get(&m.id) {
            if *who == m.author && !text.trim().is_empty() {
                let (to, _) = split_reply(&m.body);
                m.body = match to { Some(t) => reply_body(&t, text), None => text.clone() };
                edited.insert(m.id);
            }
        }
        m
    }).collect();
    (out, edited)
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    #[test]
    fn replies_and_edits() {
        let (a, b) = (Identity::generate(), Identity::generate());
        let ch = [1u8; 8];
        let m1 = ServerMsg::new(&a, "A", ch, "hello", 1);
        let r = ServerMsg::new(&b, "B", ch, &reply_body(&m1.id, "hi back"), 2);
        assert_eq!(split_reply(&r.body), (Some(m1.id), "hi back".to_string()));
        let e = ServerMsg::new(&a, "A", ch, &edit_body(&m1.id, "hello there"), 3);
        let forged = ServerMsg::new(&b, "B", ch, &edit_body(&m1.id, "pwned"), 4);
        let (out, edited) = apply_edits(vec![m1.clone(), r, e, forged]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].body, "hello there", "only the author's own edit counts");
        assert!(edited.contains(&m1.id));
    }
}

// ---------------- compact invite (fits in a QR code) ----------------

/// A server invite small enough for a QR code: the key, the host's signed member entry and where
/// the host's bulletin is. The joiner reads the rest (settings, icon, channels, members) from the
/// bulletin, then connects to the host.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct QrInvite {
    pub server: ServerId,
    pub owner: PublicId,
    pub key: [u8; 32],
    pub host: MemberTicket,
    pub bulletin: (crate::mailbox::Endpoint, [u8; 32], Vec<u8>),
}
const QR_PREFIX: &str = "anarchia-srvqr1:";
impl QrInvite {
    pub fn encode(&self) -> String { format!("{QR_PREFIX}{}", B64.encode(postcard::to_allocvec(self).unwrap())) }
    pub fn is(s: &str) -> bool { s.trim().starts_with(QR_PREFIX) }
    pub fn decode(s: &str) -> Result<QrInvite> {
        let b = B64.decode(s.trim().strip_prefix(QR_PREFIX).ok_or(Error::FriendString("not an Anarchia server QR"))?.trim()).map_err(|_| Error::FriendString("bad encoding"))?;
        let q: QrInvite = postcard::from_bytes(&b).map_err(|_| Error::FriendString("corrupt server QR"))?;
        let (ep, k, sig) = &q.bulletin;
        if !verify_bulletin_link(&q.owner, &q.server, ep, k, sig) { return Err(Error::FriendString("this server QR isn't signed by its host")); }
        if q.host.member.id != q.owner || q.host.server != q.server || q.host.verify().is_err() { return Err(Error::FriendString("this server QR is damaged")); }
        Ok(q)
    }
}
impl ServerFile {
    /// The QR invite for this server (needs the bulletin link, and the host's member entry).
    pub fn qr_invite(&self) -> Option<QrInvite> {
        Some(QrInvite { server: self.id(), owner: self.meta.owner, key: self.key, host: self.ticket_of(&self.meta.owner)?.clone(), bulletin: self.bulletin.clone()? })
    }
    /// Build the server from a QR invite and the host's bulletin.
    pub fn from_qr(q: &QrInvite, bulletin: &[u8]) -> Result<ServerFile> {
        let (b, extra) = BulletinFile::open_with_extra(&q.bulletin.1, bulletin, &q.server, &q.owner).ok_or(Error::FriendString("couldn't read the server's bulletin"))?;
        b.meta.sane()?;
        let mut f = ServerFile { key: q.key, meta: b.meta, tickets: vec![], messages: vec![], layout: None, bulletin: Some(q.bulletin.clone()) };
        if let Some(l) = extra.layout { if f.accept_layout(&l) { f.layout = Some(l); } }
        let mut ts = extra.tickets; ts.push(q.host.clone());
        f.merge_tickets(ts);
        f.merge_from_host(extra.msgs);
        Ok(f)
    }
}

/// A server invite shown as a card in chat (name, icon, member count, Join). `code` is the
/// `QrInvite` text; the name/icon are just for show: joining checks everything against the host.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
/// `code` is a `QrInvite` (servers with a cloud bulletin). `file` is a compact, history-less server
/// string (`export_string`) for servers without a cloud (anarchy / peer-to-peer), so those get the
/// same Join card instead of a bare file attachment. Exactly one of the two is set.
pub struct InviteCard { pub name: String, pub icon: Option<Vec<u8>>, pub members: u32, pub code: String, pub file: Option<String> }
const CARD_PREFIX: &str = "anarchia-invite1:";
impl InviteCard {
    pub fn encode(&self) -> String { format!("{CARD_PREFIX}{}", B64.encode(postcard::to_allocvec(self).unwrap())) }
    /// The invite card in a message, if it has one.
    pub fn find(body: &str) -> Option<InviteCard> {
        body.lines().find_map(|l| l.trim().strip_prefix(CARD_PREFIX).and_then(|b| B64.decode(b.trim()).ok()).and_then(|d| postcard::from_bytes::<InviteCard>(&d).ok()))
            .filter(|c| (QrInvite::is(&c.code) || c.file.is_some())
                && c.file.as_ref().map_or(true, |f| f.len() <= 256 * 1024)
                && c.name.chars().count() <= 80 && c.icon.as_ref().map_or(true, |i| i.len() <= 64 * 1024))
    }
    /// The server id, from the QR code or (for a file card) by reading the embedded server string.
    pub fn server(&self) -> Option<ServerId> {
        if let Ok(q) = QrInvite::decode(&self.code) { return Some(q.server); }
        self.file.as_ref().and_then(|s| ServerFile::import_string(s, None).ok()).map(|f| f.id())
    }
}

#[cfg(test)]
mod invite_tests {
    use super::*;
    #[test]
    fn invite_cards_round_trip() {
        let owner = Identity::generate();
        let mut f = ServerFile::create(&owner, "Host", "h.onion", "Cards", None).unwrap();
        let ep = crate::mailbox::Endpoint { provider: "gdrive".into(), locator: "FILEid_1234567890".into() };
        let k = [3u8; 32];
        f.bulletin = Some((ep.clone(), k, sign_bulletin_link(&owner, &f.id(), &ep, &k)));
        let code = f.qr_invite().unwrap().encode();
        assert_eq!(QrInvite::decode(&code).unwrap().server, f.id());
        let card = InviteCard { name: "Cards".into(), icon: None, members: 3, code, file: None };
        let msg = format!("join us!\n{}", card.encode());
        assert_eq!(InviteCard::find(&msg), Some(card.clone()));
        assert_eq!(card.server(), Some(f.id()));
        assert!(InviteCard::find("anarchia-invite1:garbage").is_none());
        // A file card (no QR code) carries a history-less server string and still resolves its id.
        let file_card = InviteCard { name: "P2P".into(), icon: None, members: 1, code: String::new(), file: Some(f.export_string(None, false)) };
        let msg2 = format!("come in\n{}", file_card.encode());
        assert_eq!(InviteCard::find(&msg2).and_then(|c| c.server()), Some(f.id()));
    }
}

#[cfg(test)]
mod anarchy_tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn limit_lives_in_the_id_and_is_kept() {
        let me = Identity::generate();
        let f = ServerFile::create_anarchy(&me, "Ann", "a.onion", "Wild", None, 3).unwrap();
        assert!(f.is_anarchy() && f.anarchy_limit() == Some(3) && f.meta.verify().is_ok());
        assert!(f.meta.name.starts_with(ANARCHY_PREFIX));
        assert_eq!(anarchy_limit(&new_anarchy_id(1)), Some(ANARCHY_MIN), "at least 2");
        assert_eq!(anarchy_limit(&new_anarchy_id(0)), Some(0), "0 = unlimited");
        let normal = ServerFile::create(&me, "Ann", "a.onion", "Plain", None).unwrap();
        assert!(!normal.is_anarchy());
    }

    #[test]
    fn member_limit_then_full() {
        let me = Identity::generate();
        let mut f = ServerFile::create_anarchy(&me, "Ann", "a.onion", "Two", None, 2).unwrap();
        let bob = Identity::generate();
        assert!(f.has_room_for(&bob.public()));
        let t = f.ticket(&bob, "Bob", "b.onion", 5, false); f.merge_tickets(vec![t]);
        assert_eq!(f.members().len(), 2);
        assert!(!f.has_room_for(&Identity::generate().public()), "full at 2");
        // Unlimited: well past the normal 20.
        let mut big = ServerFile::create_anarchy(&me, "Ann", "a.onion", "Big", None, 0).unwrap();
        for i in 0..40 { let p = Identity::generate(); let t = big.ticket(&p, "x", "x.onion", i, false); big.merge_tickets(vec![t]); }
        assert_eq!(big.members().len(), 41);
        assert!(big.has_room_for(&Identity::generate().public()));
    }

    #[test]
    fn anyone_posts_and_makes_channels_nobody_moderates() {
        let me = Identity::generate();
        let mut f = ServerFile::create_anarchy(&me, "Ann", "a.onion", "Free", None, 0).unwrap();
        let bob = Identity::generate();
        let t = f.ticket(&bob, "Bob", "b.onion", 5, false); f.merge_tickets(vec![t]);
        assert_eq!(f.perms_of(&me.public()), 0, "not even the creator");
        assert_eq!(f.perms_of(&bob.public()), 0);
        // Bob makes a channel by posting in the hidden channel; then posts in it.
        let sys = anarchy_channels_channel(&f.id());
        let def = ServerMsg::new(&bob, "Bob", sys, &anarchy_channel_body("memes"), 10);
        assert_eq!(f.merge(vec![def.clone()]).len(), 1);
        let ch = f.channels().into_iter().find(|c| c.name == "memes").expect("Bob's channel").id;
        assert_eq!(ch, anarchy_channel_id(&def.id));
        let post = ServerMsg::new(&bob, "Bob", ch, "hello", 11);
        assert_eq!(f.merge(vec![post]).len(), 1);
        // A stranger's post (no ticket yet: it came hop by hop) still counts.
        let carol = Identity::generate();
        assert_eq!(f.merge(vec![ServerMsg::new(&carol, "Carol", ch, "hi from afar", 12)]).len(), 1);
        // Bans don't exist here.
        f.meta.banned.push(bob.public());
        assert!(!f.is_banned(&bob.public()));
        // The creator can't change anything, and nobody's changes are taken.
        assert!(f.edit(&me, |m| m.name = "Mine".into()).is_err());
        assert!(f.edit_layout(&me, |_| {}).is_err());
        let mut forged = f.meta.clone(); forged.version += 1; forged.name = "Renamed".into(); forged.sig = me.sign(&forged.signing_bytes());
        assert!(!accept_meta(&f.meta, &forged));
        // Lots of posts later, the channel list stays.
        for i in 0..(KEEP_PER_CHANNEL as u64 + 50) { f.merge(vec![ServerMsg::new(&bob, "Bob", ch, "spam", 100 + i)]); }
        f.cloud_cut();
        assert!(f.channels().iter().any(|c| c.name == "memes"), "channel list never trimmed away");
        // Categories: Bo makes one and a channel in it; only Bo's renames count.
        let cat_post = ServerMsg::new(&bob, "Bob", sys, &anarchy_category_body("Fun"), 500);
        f.merge(vec![cat_post.clone()]);
        let cat = anarchy_category_id(&cat_post.id);
        let inside = ServerMsg::new(&carol, "Carol", sys, &anarchy_channel_body_in("games", Some(cat)), 501);
        f.merge(vec![inside.clone()]);
        let l = f.layout();
        assert_eq!(l.categories.len(), 1);
        assert_eq!(l.categories[0].name, "Fun");
        assert_eq!(l.categories[0].channels, vec![anarchy_channel_id(&inside.id)], "Carol's channel is in Bo's category");
        assert_eq!(f.anarchy_category_creator(&cat), Some(bob.public()));
        assert_eq!(f.anarchy_channel_creator(&anarchy_channel_id(&inside.id)).map(|x| x.0), Some(carol.public()));
        f.merge(vec![ServerMsg::new(&carol, "Carol", sys, &anarchy_rename_body(cat, "Carol's now"), 502)]);
        assert_eq!(f.layout().categories[0].name, "Fun", "not Carol's to rename");
        f.merge(vec![ServerMsg::new(&bob, "Bob", sys, &anarchy_rename_body(cat, "Fun & games"), 503)]);
        assert_eq!(f.layout().categories[0].name, "Fun & games", "Bo renames his own");
        assert!(anarchy_undeletable(&cat_post.body));
    }
}

#[cfg(test)]
mod cloud_pending_tests {
    use super::*;
    fn att(cloud: Option<crate::mailbox::Endpoint>) -> String {
        ServerAtt { id: [7; 16], name: "a.gif".into(), size: 10, mime: "image/gif".into(), key: [1; 32], cloud }.line()
    }
    fn real() -> Option<crate::mailbox::Endpoint> { Some(crate::mailbox::Endpoint { provider: "gdrive".into(), locator: "X".into() }) }
    #[test]
    fn pending_upgrades_to_the_cloud_or_back_to_p2p_only() {
        let pending = att(Some(ServerAtt::pending_endpoint()));
        assert!(att_cloud_upgrade(&att(None), &att(real())), "P2P-only -> cloud");
        assert!(att_cloud_upgrade(&pending, &att(real())), "uploading -> cloud");
        assert!(att_cloud_upgrade(&pending, &att(None)), "uploading -> failed (P2P only)");
        assert!(!att_cloud_upgrade(&att(None), &pending), "never back to 'uploading'");
        assert!(!att_cloud_upgrade(&att(real()), &att(None)), "a cloud copy isn't dropped");
        assert!(!att_cloud_upgrade(&att(real()), &pending));
        let (_, a) = ServerAtt::split(&pending);
        assert!(a[0].cloud_pending() && a[0].cloud_ready().is_none());
        let (_, a) = ServerAtt::split(&att(real()));
        assert!(!a[0].cloud_pending() && a[0].cloud_ready().is_some());
    }
}
