use crate::attachments::AttachmentOffer;
use crate::call::CallSignal;
use crate::presence::Status;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

pub type MsgId = [u8; 16];

/// Content of an E2E-encrypted message. Note there is no variant that carries
/// file bytes: attachments and profile images are only *referenced* here and
/// fetched peer-to-peer over Tor on demand.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum Payload {
    Text { id: MsgId, body: String, reply_to: Option<MsgId>, sent_at: u64 },
    Attachment { msg_id: MsgId, offer: AttachmentOffer, sent_at: u64 },
    /// Sender-built preview for a URL in message `msg_id` (receiver never fetches the site).
    LinkPreview { msg_id: MsgId, preview: crate::linkpreview::LinkPreview },
    Receipt { msg_id: MsgId, read: bool },
    Delete { msg_id: MsgId },
    Typing,
    Presence(Status),
    Profile(ProfileUpdate),
    Call(CallSignal),
    /// Read-only share of the sender's per-friend outbox (cloud mailbox).
    Outbox(crate::mailbox::Endpoint),
    /// "I have read everything below this counter": lets the sender prune its outbox.
    Ack { up_to: u64 },
    // ---- appended in v2 (keep order: postcard encodes the variant index) ----
    /// Inviter accepted the friend request. Until then neither side can send messages.
    FriendAccept,
    /// Request declined, cancelled, or the friendship was removed.
    FriendRemove,
    /// What I'm playing right now (only sent if the user turned activity sharing on). `None` clears it.
    Activity(Option<Activity>),
    /// My Tor address changed (e.g. the account moved to a new device).
    Address(String),
    /// One shared, everyone-readable outbox file in my cloud. `key` opens the outer layer; my
    /// frames for you are inside an entry only you can find (`tag`) and open.
    SharedOutbox { ep: crate::mailbox::Endpoint, key: [u8; 32] },
    /// The file behind attachment `id` is gone from my PC; don't try to download it.
    FileGone { id: [u8; 16] },
    // ---- appended in v3 ----
    /// Profile card: name, about me, custom status and name style. Pictures travel separately.
    Card { username: String, bio: String, info: CardInfo },
    /// My profile picture (PNG/JPEG/GIF/WebP), or `None` = removed.
    Avatar(Option<Vec<u8>>),
    /// My profile banner, or `None` = removed.
    Banner(Option<Vec<u8>>),
    /// "Let's be friends again" over an existing (removed) friendship. If they still count me as a
    /// friend, they answer `FriendAccept` straight away, which repairs a one-sided removal.
    FriendAgain,
    /// Catch-up: ids of the messages I have from you since `since` (plus the ones I deleted on
    /// purpose). You resend anything of yours that's missing.
    Have { since: u64, ids: Vec<MsgId> },
    /// "You're in this group DM": the group's file (a server string, see `server::GROUP_PREFIX`).
    GroupInvite { file: String },
    /// I edited my message `id` (its new text).
    Edit { id: MsgId, body: String },
    /// My pronouns (empty = none).
    Pronouns(String),
    /// The servers I let my friends see (empty = none, or I turned it off). Replaces the last list.
    Servers(Vec<FriendServer>),
    // ---- appended (multi-device) ----
    /// My devices' Tor addresses (device number, onion), newest `ver` wins. Reach me through any.
    Devices { ver: u64, devs: Vec<(u32, String)> },
    /// Sent before a call invite or answer: this call is on my device at `onion` (media and call
    /// signals go there, not to my other devices).
    CallDevice { call_id: [u8; 16], onion: String },
    // ---- appended (public profile cloud) ----
    /// Where to read my profile from my own cloud: one everyone-readable file holding my
    /// name/bio/pronouns/avatar/banner plus a version. `key` opens it. Friends ALWAYS trust this
    /// over any copy they cached, and it's the same file my own new devices read. P2P parts
    /// (`Card`/`Avatar`/`Banner`/`Pronouns`) stay as the fallback when I have no cloud.
    ProfileCloud { ep: crate::mailbox::Endpoint, key: [u8; 32] },
    // ---- appended (game worlds) ----
    /// My Minecraft world is open to you, on my device at this address, and which Minecraft version
    /// it is (`None` = not any more).
    World(Option<(String, String)>),
}

/// A server a friend is in, as they chose to show it.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct FriendServer {
    pub id: [u8; 16],
    pub name: String,
    /// Small icon (PNG/JPEG, at most 32 KB), if it has one.
    pub icon: Option<Vec<u8>>,
    pub members: u32,
    pub community: bool,
    /// How to join, if my friend allows joining from their list: a server invite (QR text or server
    /// string). None = visible only ("ask them for an invite").
    pub join: Option<String>,
}

/// Extra profile fields (v3). Sent in `Payload::Card` and kept per friend.
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct CardInfo {
    /// Custom status, shown under the name (separate from About Me).
    pub status_text: String,
    /// Display-name font: 0 = default, see `NAME_FONTS` in the app.
    pub font: u8,
    /// Display-name colour (None = default).
    pub color: Option<[u8; 3]>,
    /// When this card was made (newer wins).
    pub updated: u64,
}
impl CardInfo {
    pub fn clean(mut self) -> CardInfo {
        self.status_text = self.status_text.trim().chars().take(128).collect();
        self.font = self.font.min(15);
        self
    }
}

/// Biggest profile picture / banner that can be sent (each travels in one frame).
pub const MAX_CARD_IMAGE: usize = 900 * 1024;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Activity { pub name: String, pub since: u64 }

/// Profile pictures (incl. animated GIFs) are referenced by hash and fetched
/// directly from the peer, so they never bloat a mailbox either.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct ImageRef { pub hash: [u8; 32], pub size: u64 }

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ProfileUpdate { pub username: String, pub bio: String, pub avatar: Option<ImageRef>, pub banner: Option<ImageRef> }

/// Frames exchanged on a direct Tor stream.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum Wire {
    Sealed(Vec<u8>),
    FetchAttachment { id: [u8; 16], start_chunk: u64 },
    Chunk { id: [u8; 16], index: u64, data: Vec<u8> },
    FetchImage { hash: [u8; 32] },
    Image { hash: [u8; 32], data: Vec<u8> },
    Media { call_id: [u8; 16], track: crate::call::Track, seq: u64, data: Vec<u8> },
    Refused { reason: String },
    /// Handshake: scanner -> inviter, first frame on a fresh stream (appended last to keep wire indices stable).
    Hello(crate::session::Hello),
    /// Transport-level receipt: "I opened sealed frame number `n`". Lets the sender drop it from its retry queue.
    Ack { n: u64 },
    /// First frame on a stream to an existing friend: a routing tag derived from the shared session
    /// secret (`Session::route_tag`), so the receiver knows whose stream this is. Every later frame is
    /// still authenticated by the session AEAD; the tag is only a bearer hint.
    Hi { tag: [u8; 16] },
    // ---- appended in v2 ----
    /// First frame on a fresh stream that only downloads one attachment. `tag` proves which friend
    /// is asking (only the recipient of the offer is served).
    Fetch { tag: [u8; 16], id: [u8; 16], start_chunk: u64 },
    /// The sender no longer has the file (deleted/moved/changed on their PC).
    FileGone { id: [u8; 16] },
    /// First frame on a call media stream (one stream per track).
    MediaHi { tag: [u8; 16], call_id: [u8; 16], track: crate::call::Track },
    /// New device -> old device: start of an account transfer.
    SyncHello { nonce: [u8; 16], new_pub: [u8; 32] },
    /// Old device -> new device: encrypted account bundle, in chunks.
    SyncData { index: u32, total: u32, data: Vec<u8> },
    /// New device -> old device: bundle received and opened.
    SyncDone,
    /// First frame on a server stream: `proof` shows the sender holds the server key.
    ServerHi { server: [u8; 16], from: crate::identity::PublicId, proof: [u8; 32] },
    /// Server packet sealed with the server key.
    ServerFrame(Vec<u8>),
    // ---- appended (multi-device) ----
    /// First frame from another device of the same account: `tag` comes from the account's sibling key.
    SibHi { tag: [u8; 16], dev: u32 },
    /// A message between devices of the same account, sealed with the sibling key.
    SibFrame { seq: u64, data: Vec<u8> },
    // ---- appended (game worlds) ----
    /// First frame on a stream into a friend's world. The keys come from our session and both nonces.
    WorldHi { tag: [u8; 16], nonce: [u8; 16] },
    /// Come in; `name` is the joiner's player name there.
    WorldOk { nonce: [u8; 16], name: String, version: String },
    /// Sealed game bytes, numbered from 0 in each direction.
    WorldData { data: Vec<u8> },
    // ---- appended (Media) ----
    /// Media posts: see `reaper-node`'s `social.rs`. What's inside is public, so it isn't sealed.
    Social(Vec<u8>),
}

pub const MAX_FRAME: usize = 1 << 20;
pub fn encode_frame(w: &Wire) -> Result<Vec<u8>> {
    let b = postcard::to_allocvec(w)?;
    if b.len() > MAX_FRAME { return Err(Error::Serde("frame too large".into())); }
    Ok([&(b.len() as u32).to_be_bytes()[..], &b].concat())
}
/// Returns (frame, bytes consumed) or None if more data is needed.
pub fn decode_frame(buf: &[u8]) -> Result<Option<(Wire, usize)>> {
    Ok(decode_frame_ex(buf)?.map(|(w, _, n)| (w, n)))
}
/// Like `decode_frame`, plus whatever bytes follow the frame's `Wire` inside the same frame (a
/// trailer). Older versions decode a frame with a trailer exactly as before: postcard ignores
/// trailing bytes. That is how `ServerHi` carries its signature without breaking them.
pub fn decode_frame_ex(buf: &[u8]) -> Result<Option<(Wire, Vec<u8>, usize)>> {
    if buf.len() < 4 { return Ok(None); }
    let n = u32::from_be_bytes(buf[..4].try_into().unwrap()) as usize;
    if n > MAX_FRAME { return Err(Error::Serde("frame too large".into())); }
    if buf.len() < 4 + n { return Ok(None); }
    let (w, rest) = postcard::take_from_bytes::<Wire>(&buf[4..4 + n])?;
    Ok(Some((w, rest.to_vec(), 4 + n)))
}
/// A frame whose `Wire` is followed by `trailer` (see `decode_frame_ex`).
pub fn encode_frame_trailer(w: &Wire, trailer: &[u8]) -> Result<Vec<u8>> {
    let mut b = postcard::to_allocvec(w)?;
    b.extend_from_slice(trailer);
    if b.len() > MAX_FRAME { return Err(Error::Serde("frame too large".into())); }
    Ok([&(b.len() as u32).to_be_bytes()[..], &b].concat())
}

/// Trailer of a `ServerHi`: the sender's identity signature that the stream really is theirs. The
/// server-key `proof` alone only shows "some member", so without this any member could speak as
/// any other (voice, presence, the host's say-so). Bound to the receiver, so the one who gets it
/// can't replay it to anybody else.
const HI_SIG_MAGIC: &[u8; 4] = b"AHS1";
fn server_hi_sig_bytes(server: &[u8; 16], from: &crate::identity::PublicId, to: &crate::identity::PublicId) -> Vec<u8> {
    postcard::to_allocvec(&(b"anarchia-server-hi", server, from, to)).unwrap()
}
pub fn server_hi_trailer(me: &crate::identity::Identity, server: &[u8; 16], to: &crate::identity::PublicId) -> Vec<u8> {
    let sig = me.sign(&server_hi_sig_bytes(server, &me.public(), to));
    [&HI_SIG_MAGIC[..], &sig].concat()
}
/// What a `ServerHi`'s trailer says about who sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HiSig { None, Valid, Invalid }
pub fn check_server_hi_trailer(trailer: &[u8], server: &[u8; 16], from: &crate::identity::PublicId, me: &crate::identity::PublicId) -> HiSig {
    if trailer.is_empty() { return HiSig::None; }
    if trailer.len() < 4 || &trailer[..4] != HI_SIG_MAGIC { return HiSig::Invalid; }
    if from.verify(&server_hi_sig_bytes(server, from, me), &trailer[4..]).is_ok() { HiSig::Valid } else { HiSig::Invalid }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn server_hi_signature_reads_on_old_and_new_decoders() {
        let (a, b, c) = (Identity::generate(), Identity::generate(), Identity::generate());
        let server = [7u8; 16];
        let hi = Wire::ServerHi { server, from: a.public(), proof: [1; 32] };
        let frame = encode_frame_trailer(&hi, &server_hi_trailer(&a, &server, &b.public())).unwrap();
        // An older version (plain decode_frame) still reads the hello.
        let (w, n) = decode_frame(&frame).unwrap().unwrap();
        assert!(matches!(w, Wire::ServerHi { .. }) && n == frame.len());
        // A new one checks the signature: good for b, useless anywhere else, and not someone else's.
        let (_, t, _) = decode_frame_ex(&frame).unwrap().unwrap();
        assert_eq!(check_server_hi_trailer(&t, &server, &a.public(), &b.public()), HiSig::Valid);
        assert_eq!(check_server_hi_trailer(&t, &server, &a.public(), &c.public()), HiSig::Invalid);
        assert_eq!(check_server_hi_trailer(&t, &server, &c.public(), &b.public()), HiSig::Invalid);
        assert_eq!(check_server_hi_trailer(&t, &[8; 16], &a.public(), &b.public()), HiSig::Invalid);
        // Plain frames have no trailer.
        let (_, t, _) = decode_frame_ex(&encode_frame(&hi).unwrap()).unwrap().unwrap();
        assert_eq!(check_server_hi_trailer(&t, &server, &a.public(), &b.public()), HiSig::None);
    }
}
