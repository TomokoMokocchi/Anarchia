//! Small group servers (max 5 members). A server is a shareable FILE:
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

pub const MAX_MEMBERS: usize = 5;
pub const KEEP_PER_CHANNEL: usize = 100;
pub const MAX_CHANNELS: usize = 20;
pub const MAX_ICON: usize = 96 * 1024;
pub const MAX_MSG: usize = 4000;
const FILE_MAGIC: &[u8; 7] = b"RPRSRV1";
const STR_PLAIN: &str = "reaper-srv1:";
const STR_ENC: &str = "reaper-srv1e:";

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
    /// I joined / am still in / left a voice channel (sent to every member, repeated while I'm in it).
    VoiceState { channel: ChannelId, joined: bool },
    /// 20 ms of my voice in a voice channel (encoded by the app), straight to each other participant.
    Voice { channel: ChannelId, seq: u64, data: Vec<u8> },
}

/// Channel names starting with this are voice channels (older versions just show them as text channels).
pub const VOICE_PREFIX: &str = "🔊 ";
pub fn is_voice_channel(name: &str) -> bool { name.starts_with(VOICE_PREFIX) }
/// Most people in one voice channel at once (it's a mesh: everyone sends to everyone).
pub const MAX_VOICE: usize = 5;

/// A server key rotation, signed by the owner.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Rekey { pub server: ServerId, pub epoch: u64, pub eph: [u8; 32], pub boxes: Vec<(PublicId, Vec<u8>)>, pub sig: Vec<u8> }

/// The owner's bulletin: the newest settings and key rotation, kept in the owner's own cloud storage
/// so members who were offline pick them up later. Sealed with the bulletin key, signed by the owner.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct BulletinFile { pub server: ServerId, pub meta: ServerMeta, pub rekey: Option<Rekey>, pub at: u64, pub sig: Vec<u8> }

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
    pub fn seal(&self, key: &[u8; 32]) -> Vec<u8> { seal_blob(key, &postcard::to_allocvec(self).unwrap()) }
    /// Open it and check it's really from the owner of `server`.
    pub fn open(key: &[u8; 32], data: &[u8], server: &ServerId, owner: &PublicId) -> Option<BulletinFile> {
        let b: BulletinFile = postcard::from_bytes(&open_blob(key, data)?).ok()?;
        (b.server == *server && b.meta.owner == *owner && owner.verify(&bulletin_bytes(&b), &b.sig).is_ok() && b.meta.verify().is_ok()).then_some(b)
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
    if new.version < cur.version || (new.version == cur.version && new.sig <= cur.sig) { return false; }
    new.verify().is_ok() && new.sane().is_ok()
}

impl MemberTicket {
    fn signing_bytes(&self) -> Vec<u8> { postcard::to_allocvec(&(&self.server, &self.member, self.joined_at, self.seq, self.left)).unwrap() }
    pub fn verify(&self) -> Result<()> {
        if self.member.name.chars().count() > 64 || self.member.onion.len() > 100 { return Err(Error::FriendString("bad member entry")); }
        self.member.id.verify(&self.signing_bytes(), &self.sig)
    }
}

impl ServerMsg {
    fn signing_bytes(&self) -> Vec<u8> { postcard::to_allocvec(&(&self.id, &self.channel, &self.author, &self.author_name, self.sent_at, &self.body)).unwrap() }
    pub fn new(me: &Identity, name: &str, channel: ChannelId, body: &str, now: u64) -> ServerMsg {
        let mut m = ServerMsg { id: rand16(), channel, author: me.public(), author_name: name.chars().take(64).collect(), sent_at: now, body: body.into(), sig: vec![] };
        m.sig = me.sign(&m.signing_bytes());
        m
    }
    pub fn verify(&self) -> Result<()> {
        if self.body.len() > MAX_MSG || self.body.trim().is_empty() { return Err(Error::FriendString("bad message")); }
        self.author.verify(&self.signing_bytes(), &self.sig)
    }
}
pub fn delete_sig(me: &Identity, id: &[u8; 16]) -> Vec<u8> { me.sign(&[b"reaper-srv-del".as_slice(), id].concat()) }
pub fn verify_delete(author: &PublicId, id: &[u8; 16], sig: &[u8]) -> bool { author.verify(&[b"reaper-srv-del".as_slice(), id].concat(), sig).is_ok() }

/// Everything a member stores (and what an export file contains).
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ServerFile {
    pub key: [u8; 32],
    pub meta: ServerMeta,
    pub tickets: Vec<MemberTicket>,
    pub messages: Vec<ServerMsg>,
}

impl ServerFile {
    pub fn create(me: &Identity, my_name: &str, my_onion: &str, name: &str, icon: Option<Vec<u8>>) -> Result<ServerFile> {
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        let mut meta = ServerMeta {
            server: rand16(), version: 1, name: name.trim().into(), icon, owner: me.public(),
            channels: vec![Channel { id: new_channel_id(), name: "general".into() }], banned: vec![], sig: vec![],
        };
        meta.sane()?;
        meta.sig = me.sign(&meta.signing_bytes());
        let mut f = ServerFile { key, meta, tickets: vec![], messages: vec![] };
        let t = f.ticket(me, my_name, my_onion, 0, false);
        f.merge_tickets(vec![t]);
        Ok(f)
    }
    pub fn id(&self) -> ServerId { self.meta.server }

    /// Current members: latest ticket per person, not left, not banned, first 5 by join time.
    pub fn members(&self) -> Vec<Member> {
        let mut v: Vec<&MemberTicket> = self.tickets.iter().filter(|t| !t.left && !self.meta.banned.contains(&t.member.id)).collect();
        v.sort_by(|a, b| (a.member.id != self.meta.owner).cmp(&(b.member.id != self.meta.owner)).then(a.joined_at.cmp(&b.joined_at)).then(a.member.id.0.cmp(&b.member.id.0)));
        v.into_iter().take(MAX_MEMBERS).map(|t| t.member.clone()).collect()
    }
    pub fn is_member(&self, id: &PublicId) -> bool { self.members().iter().any(|m| &m.id == id) }
    pub fn member(&self, id: &PublicId) -> Option<Member> { self.members().into_iter().find(|m| &m.id == id) }
    pub fn ticket_of(&self, id: &PublicId) -> Option<&MemberTicket> { self.tickets.iter().find(|t| &t.member.id == id) }
    /// Would `id` get a seat if they joined now?
    pub fn has_room_for(&self, id: &PublicId) -> bool { self.is_member(id) || self.members().len() < MAX_MEMBERS }

    /// A new ticket for me (join, update, or leave). `now` = join time if this is my first.
    pub fn ticket(&self, me: &Identity, name: &str, onion: &str, now: u64, left: bool) -> MemberTicket {
        let prev = self.ticket_of(&me.public());
        let rejoin = prev.map_or(true, |p| p.left) && !left;
        let mut t = MemberTicket {
            server: self.meta.server,
            member: Member { id: me.public(), name: name.chars().take(64).collect(), onion: onion.into() },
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
        let mut m = self.meta.clone();
        f(&mut m);
        m.version = self.meta.version + 1;
        m.sane()?;
        m.sig = me.sign(&m.signing_bytes());
        Ok(m)
    }

    /// Add messages (verified, deduped, from people who have a ticket and aren't banned),
    /// keep the newest 100 per channel. Returns the new ones.
    pub fn merge(&mut self, msgs: Vec<ServerMsg>) -> Vec<ServerMsg> {
        let mut fresh = vec![];
        for m in msgs {
            if self.messages.iter().any(|x| x.id == m.id) { continue; }
            if !self.meta.channels.iter().any(|c| c.id == m.channel) { continue; }
            if self.ticket_of(&m.author).is_none() || self.meta.banned.contains(&m.author) || m.verify().is_err() { continue; }
            fresh.push(m.clone());
            self.messages.push(m);
        }
        if !fresh.is_empty() { self.trim(); }
        fresh
    }
    pub fn trim(&mut self) {
        self.messages.sort_by(|a, b| a.sent_at.cmp(&b.sent_at).then(a.id.cmp(&b.id)));
        let chans: Vec<ChannelId> = self.meta.channels.iter().map(|c| c.id).collect();
        self.messages.retain(|m| chans.contains(&m.channel));
        for c in chans {
            let n = self.messages.iter().filter(|m| m.channel == c).count();
            if n > KEEP_PER_CHANNEL {
                let mut drop = n - KEEP_PER_CHANNEL;
                self.messages.retain(|m| if m.channel == c && drop > 0 { drop -= 1; false } else { true });
            }
        }
    }
    pub fn channel_msgs(&self, c: ChannelId) -> Vec<ServerMsg> { self.messages.iter().filter(|m| m.channel == c).cloned().collect() }

    // ---- export / import ----
    fn raw(&self, with_history: bool) -> Vec<u8> {
        let f = ServerFile { key: self.key, meta: self.meta.clone(), tickets: self.tickets.clone(), messages: if with_history { self.messages.clone() } else { vec![] } };
        postcard::to_allocvec(&f).unwrap()
    }
    /// `.reaperserver` file: magic + optional passphrase layer.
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
    pub fn string_needs_passphrase(s: &str) -> bool { s.trim().starts_with(STR_ENC) }
    pub fn import_string(s: &str, passphrase: Option<&str>) -> Result<ServerFile> {
        let s = s.trim();
        let raw = if let Some(b) = s.strip_prefix(STR_ENC) {
            let d = B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?;
            open_pass(passphrase.ok_or(Error::FriendString("passphrase required"))?, &d)?
        } else if let Some(b) = s.strip_prefix(STR_PLAIN) {
            B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?
        } else { return Err(Error::FriendString("not an Anarchia server string")); };
        Self::from_raw(&raw)
    }
    fn from_raw(raw: &[u8]) -> Result<ServerFile> {
        let mut f: ServerFile = postcard::from_bytes(raw).map_err(|_| Error::FriendString("corrupt server file"))?;
        f.meta.verify().map_err(|_| Error::FriendString("server file signature is invalid"))?;
        f.meta.sane()?;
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
        let ids: Vec<Identity> = (0..5).map(|_| Identity::generate()).collect();
        // Everyone joins "at once" from the same copy: tickets merge without conflict.
        let tickets: Vec<MemberTicket> = ids.iter().enumerate().map(|(i, id)| f.ticket(id, &format!("m{i}"), "x.onion", 100 + i as u64, false)).collect();
        f.merge_tickets(tickets.clone());
        let members = f.members();
        assert_eq!(members.len(), 5, "cap");
        assert_eq!(members[0].id, owner.public());
        assert!(!f.is_member(&ids[4].public()), "latest joiner is the one left out");
        // Forged ticket (someone else's id) is ignored.
        let mut forged = tickets[0].clone(); forged.seq = 99; forged.left = true;
        assert!(!f.merge_tickets(vec![forged]));
        // Leave frees a seat.
        let leave = f.ticket(&ids[0], "m0", "x.onion", 200, true);
        f.merge_tickets(vec![leave]);
        assert!(f.is_member(&ids[4].public()));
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
