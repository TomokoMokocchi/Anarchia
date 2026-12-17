//! Old messages brought into a server from somewhere else (a Discord export). They aren't posts of
//! members: the server's OWNER vouches for them with one signature, over a tree of sealed blobs:
//!
//! `HistoryHead` (signed) -> `Root` (channels) -> one page list per channel -> pages of 250 messages.
//!
//! Every blob is named by the hash of its sealed bytes, so a member can fetch it from ANY other
//! member and check it against the owner's signature. The same content always seals to the same blob
//! (the nonce comes from the content), so importing a newer export only changes the last pages.
use crate::error::{Error, Result};
use crate::identity::{Identity, PublicId};
use crate::server::{self, ChannelId, ServerAtt, ServerId, ServerMsg};
use chacha20poly1305::{aead::{Aead, KeyInit}, XChaCha20Poly1305, XNonce};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub type BlobId = [u8; 32];
/// Messages per page at most, and their text in bytes.
pub const PAGE_MSGS: usize = 250;
pub const PAGE_BYTES: usize = 256 * 1024;
/// A sealed blob must fit in one frame with room to spare; unpacked, never more than this.
pub const MAX_BLOB: usize = 900 * 1024;
const MAX_OPEN: usize = 16 * 1024 * 1024;
pub const MAX_CHANNELS: usize = 6000;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct HistoryHead {
    pub server: ServerId,
    /// Higher = newer.
    pub version: u64,
    /// Opens every blob.
    pub key: [u8; 32],
    pub root: BlobId,
    pub msgs: u64,
    pub sig: Vec<u8>,
}
impl HistoryHead {
    fn bytes(&self) -> Vec<u8> { postcard::to_allocvec(&(b"reaper-srv-history", &self.server, self.version, &self.key, &self.root, self.msgs)).unwrap() }
    pub fn new(owner: &Identity, server: ServerId, version: u64, key: [u8; 32], root: BlobId, msgs: u64) -> HistoryHead {
        let mut h = HistoryHead { server, version, key, root, msgs, sig: vec![] };
        h.sig = owner.sign(&h.bytes());
        h
    }
    pub fn verify(&self, owner: &PublicId) -> bool { owner.verify(&self.bytes(), &self.sig).is_ok() }
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Root {
    /// The server's name and id where it came from.
    pub name: String,
    pub guild: u64,
    pub channels: Vec<HistChannel>,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct HistChannel {
    /// The channel here that shows it (for a thread: its own, derived from its Discord id).
    pub id: ChannelId,
    pub discord: u64,
    pub name: String,
    /// A thread: the channel it was in.
    pub parent: Option<ChannelId>,
    pub count: u64,
    /// When the first and last messages were sent.
    pub first: u64,
    pub last: u64,
    /// Blob: `Vec<PageRef>`, oldest first.
    pub pages: BlobId,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct PageRef { pub blob: BlobId, pub count: u32, /// Ids of its first and last message.
    pub first: u64, pub last: u64 }

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Page { pub people: Vec<Person>, pub msgs: Vec<OldMsg> }
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Person { pub id: u64, pub name: String, pub color: Option<[u8; 3]>, pub bot: bool, /// Blob: a small picture.
    pub avatar: Option<BlobId>, /// Where the picture is on the web (for whoever imports).
    pub avatar_url: Option<String> }
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct OldMsg {
    pub id: u64,
    /// Index into the page's `people`.
    pub by: u32,
    pub edited: bool,
    pub pinned: bool,
    pub text: String,
    pub reply: Option<u64>,
    pub files: Vec<OldFile>,
    pub reactions: Vec<(String, u32)>,
}
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct OldFile {
    /// Its id at Discord (or a hash of its link): the same file in a later export.
    pub src: u64,
    pub name: String,
    pub mime: String,
    pub size: u64,
    /// Hash of the contents, once someone saved it: members can then get it from each other.
    pub hash: Option<[u8; 32]>,
    /// Where it was on the web (Discord's own file links stop working after about a day).
    pub url: Option<String>,
}
impl OldFile {
    /// How the chat shows it: the same card as any file in a server.
    pub fn att(&self) -> ServerAtt {
        match &self.hash {
            Some(h) => ServerAtt { id: h[..16].try_into().unwrap(), name: self.name.clone(), size: self.size, mime: self.mime.clone(), key: blake3::derive_key("reaper-server-att-key-v1", h), cloud: None },
            None => ServerAtt { id: blake3::hash(&[b"discord-file".as_slice(), &self.src.to_le_bytes()].concat()).as_bytes()[..16].try_into().unwrap(), name: self.name.clone(), size: self.size, mime: self.mime.clone(), key: [0; 32], cloud: None },
        }
    }
    /// Can its link still work? Discord's file links carry the time they end (`ex=`, hex seconds).
    pub fn link_alive(&self, now: u64) -> bool { self.url.as_deref().map_or(false, |u| link_alive(u, now)) }
}
pub fn link_alive(url: &str, now: u64) -> bool {
    let host = url.strip_prefix("https://").map(|r| r.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase());
    let Some(host) = host else { return false };
    let signed = matches!(host.as_str(), "cdn.discordapp.com" | "media.discordapp.net") && (url.contains("/attachments/") || url.contains("/ephemeral-attachments/"));
    if !signed { return true; }
    let ex = url.split(['?', '&']).find_map(|p| p.strip_prefix("ex=")).and_then(|x| u64::from_str_radix(x, 16).ok());
    ex.map_or(false, |ex| ex > now)
}

// ---------------- Discord ids ----------------
/// When a Discord id was made (that's when the message was sent), in unix seconds.
pub fn discord_time(id: u64) -> u64 { ((id >> 22) + 1_420_070_400_000) / 1000 }
const MSG_TAG: &[u8; 8] = b"discord\0";
const WHO_TAG: &[u8; 24] = b"anarchia-discord-person\0";
pub fn msg_id(discord: u64) -> [u8; 16] { let mut b = [0u8; 16]; b[..8].copy_from_slice(MSG_TAG); b[8..].copy_from_slice(&discord.to_be_bytes()); b }
pub fn discord_msg(id: &[u8; 16]) -> Option<u64> { (&id[..8] == MSG_TAG).then(|| u64::from_be_bytes(id[8..].try_into().unwrap())) }
/// Someone from Discord as an author. Nobody can have this as their identity: it's not a key, and
/// nothing signed "by" it is ever accepted.
pub fn person_id(discord: u64) -> PublicId { let mut b = [0u8; 32]; b[..24].copy_from_slice(WHO_TAG); b[24..].copy_from_slice(&discord.to_be_bytes()); PublicId(b) }
pub fn discord_person(id: &PublicId) -> Option<u64> { (&id.0[..24] == WHO_TAG).then(|| u64::from_be_bytes(id.0[24..].try_into().unwrap())) }
/// The channel of an old thread.
pub fn thread_id(server: &ServerId, discord: u64) -> ChannelId { blake3::keyed_hash(&blake3::derive_key("anarchia old thread v1", server), &discord.to_le_bytes()).as_bytes()[..8].try_into().unwrap() }

/// A page as ordinary (unsigned) messages, for showing and searching.
pub fn to_msgs(page: &Page, channel: ChannelId) -> Vec<ServerMsg> {
    page.msgs.iter().map(|m| {
        let who = page.people.get(m.by as usize);
        let mut body = m.text.clone();
        for f in &m.files { if !body.is_empty() { body.push('\n'); } body.push_str(&f.att().line()); }
        if let Some(r) = m.reply { body = server::reply_body(&msg_id(r), &body); }
        ServerMsg { id: msg_id(m.id), channel, author: person_id(who.map_or(0, |w| w.id)), author_name: who.map(|w| w.name.clone()).unwrap_or_default(), sent_at: discord_time(m.id), body, sig: vec![] }
    }).collect()
}

// ---------------- blobs ----------------
pub fn blob_id(sealed: &[u8]) -> BlobId { *blake3::hash(sealed).as_bytes() }
pub fn seal_bytes(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let nonce: [u8; 24] = blake3::keyed_hash(&blake3::derive_key("anarchia history nonce v1", key), plain).as_bytes()[..24].try_into().unwrap();
    [&nonce[..], &XChaCha20Poly1305::new(key.into()).encrypt(XNonce::from_slice(&nonce), plain).unwrap()].concat()
}
pub fn open_bytes(key: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>> {
    if sealed.len() < 40 { return Err(Error::Crypto); }
    XChaCha20Poly1305::new(key.into()).decrypt(XNonce::from_slice(&sealed[..24]), &sealed[24..]).map_err(|_| Error::Crypto)
}
pub fn seal<T: Serialize>(key: &[u8; 32], v: &T) -> Vec<u8> { seal_bytes(key, &miniz_oxide::deflate::compress_to_vec(&postcard::to_allocvec(v).unwrap(), 8)) }
pub fn open<T: DeserializeOwned>(key: &[u8; 32], sealed: &[u8]) -> Result<T> {
    let raw = miniz_oxide::inflate::decompress_to_vec_with_limit(&open_bytes(key, sealed)?, MAX_OPEN).map_err(|_| Error::Serde("damaged history page".into()))?;
    postcard::from_bytes(&raw).map_err(|e| Error::Serde(e.to_string()))
}

/// Cut messages (oldest first) into pages. The same start gives the same pages, so adding newer
/// messages only touches the last one.
pub fn paginate(msgs: Vec<(Person, OldMsg)>) -> Vec<Page> {
    let mut out: Vec<Page> = vec![];
    let (mut cur, mut bytes) = (Page::default(), 0usize);
    let mut seat: std::collections::HashMap<Person2, u32> = Default::default();
    for (who, mut m) in msgs {
        let n = m.text.len() + m.files.iter().map(|f| f.name.len() + f.url.as_ref().map_or(0, |u| u.len()) + 80).sum::<usize>() + 48;
        if !cur.msgs.is_empty() && (cur.msgs.len() >= PAGE_MSGS || bytes + n > PAGE_BYTES) { out.push(std::mem::take(&mut cur)); seat.clear(); bytes = 0; }
        let k = (who.id, who.name.clone(), who.avatar);
        m.by = *seat.entry(k).or_insert_with(|| { cur.people.push(who); cur.people.len() as u32 - 1 });
        bytes += n;
        cur.msgs.push(m);
    }
    if !cur.msgs.is_empty() { out.push(cur); }
    out
}
type Person2 = (u64, String, Option<BlobId>);

#[cfg(test)]
mod tests {
    use super::*;
    fn msgs(n: u64) -> Vec<(Person, OldMsg)> { (1..=n).map(|i| (Person { id: i % 3, name: format!("p{}", i % 3), ..Default::default() }, OldMsg { id: i << 22, text: format!("message {i}"), ..Default::default() })).collect() }

    #[test]
    fn adding_newer_messages_only_changes_the_last_page() {
        let key = [7u8; 32];
        let ids = |n| paginate(msgs(n)).iter().map(|p| blob_id(&seal(&key, p))).collect::<Vec<_>>();
        let (a, b) = (ids(1100), ids(1300));
        assert_eq!((a.len(), b.len()), (5, 6));
        assert_eq!(a[..4], b[..4]);
        assert_ne!(a[4], b[4]);
        let p: Page = open(&key, &seal(&key, &paginate(msgs(300))[1])).unwrap();
        assert_eq!(p.msgs.len(), 50);
        assert!(open::<Page>(&[8u8; 32], &seal(&key, &p)).is_err());
    }
    #[test]
    fn only_the_owner_signs_history_and_nobody_can_be_a_discord_person() {
        let (me, other) = (Identity::generate(), Identity::generate());
        let h = HistoryHead::new(&me, [1; 16], 5, [2; 32], [3; 32], 9);
        assert!(h.verify(&me.public()) && !h.verify(&other.public()));
        let mut bad = h.clone(); bad.root = [4; 32];
        assert!(!bad.verify(&me.public()));
        let who = person_id(123456789012345678);
        assert_eq!(discord_person(&who), Some(123456789012345678));
        assert_eq!(discord_person(&me.public()), None);
        let mut m = ServerMsg::new(&me, "x", [0; 8], "hi", 5); m.author = who;
        assert!(m.verify().is_err());
    }
    #[test]
    fn links_and_times() {
        // Discord's own example id: 2016-04-30 11:18:25.
        assert_eq!(discord_time(175928847299117063), 1462015105);
        let u = "https://cdn.discordapp.com/attachments/1/2/a.png?ex=66000000&is=1&hm=ab&";
        assert!(link_alive(u, 0x65ffffff) && !link_alive(u, 0x66000001));
        assert!(!link_alive("https://cdn.discordapp.com/attachments/1/2/a.png", 1), "unsigned file links never work");
        assert!(link_alive("https://media.tenor.com/x.gif", u64::MAX) && !link_alive("http://x.com/a.gif", 1));
    }
}
