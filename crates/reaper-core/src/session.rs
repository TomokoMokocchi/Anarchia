//! Per-contact E2E session. EVERY contact gets its own fresh X25519 key, so keys
//! are never shared between conversations and the long-term identity key never
//! encrypts anything. Messages use a symmetric hash ratchet (forward secrecy:
//! old message keys are deleted after use) with a bounded skipped-key cache so
//! out-of-order delivery (Tor + cloud mailbox) works.
//! NOTE: before a public release, swap in an audited Double Ratchet (e.g.
//! vodozemac/libsignal) for post-compromise security. The API here is the seam.
use crate::identity::{Identity, PublicId};
use crate::protocol::Payload;
use crate::{Error, Result};
use chacha20poly1305::{aead::{Aead, KeyInit, Payload as AeadPayload}, ChaCha20Poly1305, Nonce};
use data_encoding::HEXLOWER;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;
use x25519_dalek::{PublicKey, StaticSecret};

const MAX_SKIP: u64 = 1000;
/// How far ahead a frame may be (frames in between went to another of my devices): stepped over.
const MAX_JUMP: u64 = 200_000;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Hello {
    pub id: PublicId,
    pub x25519: [u8; 32],
    pub onion: String,
    pub username_hint: String,
    pub sig: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    root: [u8; 32],
    initiator: bool,
    send_ck: [u8; 32],
    send_n: u64,
    recv_ck: [u8; 32],
    recv_n: u64,
    skipped: HashMap<u64, [u8; 32]>,
    /// Folder in MY OWN storage where I publish messages for this peer (shared read-only with them).
    pub outbox_id: String,
    /// Folder in THEIR storage that they share read-only with me.
    pub peer_outbox_id: String,
}

impl Session {
    /// Scanner side: reply to an invite. Send the `Hello` to the inviter over Tor.
    pub fn initiate(invite: &crate::friend::Invite, me: &Identity, my_onion: &str, username_hint: &str, now: u64) -> Result<(Hello, Session)> {
        invite.verify(now)?;
        let eph = StaticSecret::random_from_rng(OsRng); // fresh key for THIS contact only
        let my_pub = PublicKey::from(&eph).to_bytes();
        let shared = eph.diffie_hellman(&PublicKey::from(invite.invite_x25519)).to_bytes();
        let mut h = Hello { id: me.public(), x25519: my_pub, onion: my_onion.into(), username_hint: username_hint.into(), sig: vec![] };
        h.sig = me.sign(&hello_bytes(&h, &invite.invite_x25519));
        Ok((h, Session::derive(&shared, true, &invite.invite_x25519, &my_pub)))
    }
    /// Inviter side: is this `Hello` signed by its sender for the invite with public key `invite_pub`?
    /// (A retry of a hello I already accepted: the invite itself may be burnt by now.)
    pub fn hello_signed(hello: &Hello, invite_pub: &[u8; 32]) -> bool {
        hello.id.verify(&hello_bytes(hello, invite_pub), &hello.sig).is_ok()
    }
    /// Inviter side: complete the handshake. Burn `invite_secret` afterwards.
    pub fn accept(invite_secret: &[u8; 32], invite_pub: &[u8; 32], hello: &Hello) -> Result<Session> {
        hello.id.verify(&hello_bytes(hello, invite_pub), &hello.sig)?;
        let shared = StaticSecret::from(*invite_secret).diffie_hellman(&PublicKey::from(hello.x25519)).to_bytes();
        Ok(Session::derive(&shared, false, invite_pub, &hello.x25519))
    }
    fn derive(shared: &[u8; 32], initiator: bool, inv_pub: &[u8; 32], peer_pub: &[u8; 32]) -> Session {
        let hk = Hkdf::<Sha256>::new(Some(&[&inv_pub[..], &peer_pub[..]].concat()), shared);
        let g = |l: &str| { let mut o = [0u8; 32]; hk.expand(l.as_bytes(), &mut o).unwrap(); o };
        let (i2r, r2i) = (g("reaper/i2r"), g("reaper/r2i"));
        let (ibx_i, ibx_r) = (HEXLOWER.encode(&g("reaper/outbox/i")), HEXLOWER.encode(&g("reaper/outbox/r")));
        let (send, recv, mine, theirs) = if initiator { (i2r, r2i, ibx_i, ibx_r) } else { (r2i, i2r, ibx_r, ibx_i) };
        Session { root: g("reaper/root"), initiator, send_ck: send, send_n: 0, recv_ck: recv, recv_n: 0, skipped: HashMap::new(), outbox_id: mine, peer_outbox_id: theirs }
    }

    /// Encrypt a payload. Output is the wire frame (counter || ciphertext).
    pub fn seal(&mut self, p: &Payload) -> Result<Vec<u8>> { self.seal_max(p, usize::MAX) }
    /// Like `seal`, but refuses BEFORE touching the ratchet if the frame would exceed
    /// `max_frame` (so a rejected oversize message doesn't burn a counter).
    pub fn seal_max(&mut self, p: &Payload, max_frame: usize) -> Result<Vec<u8>> {
        let plain = postcard::to_allocvec(p)?;
        let size = 8 + plain.len() + 16;
        if size > max_frame { return Err(Error::TooLargeForMailbox(size)); }
        let (mk, next) = step(&self.send_ck);
        self.send_ck = next;
        let n = self.send_n;
        self.send_n += 1;
        let ct = ChaCha20Poly1305::new((&mk).into())
            .encrypt(Nonce::from_slice(&nonce(n)), AeadPayload { msg: &plain, aad: self.outbox_id.as_bytes() })
            .map_err(|_| Error::Crypto)?;
        Ok([&n.to_le_bytes()[..], &ct].concat())
    }
    /// Unguessable, deterministic object name for message `n` in the writer's outbox.
    /// `mine=true`: a message I wrote; `false`: one my peer wrote.
    pub fn object_name(&self, n: u64, mine: bool) -> String {
        let writer_initiator = if mine { self.initiator } else { !self.initiator };
        let hk = Hkdf::<Sha256>::new(Some(&n.to_le_bytes()), &self.root);
        let mut o = [0u8; 16];
        hk.expand(if writer_initiator { b"reaper/obj/i" } else { b"reaper/obj/r" }, &mut o).unwrap();
        HEXLOWER.encode(&o)
    }
    pub fn open(&mut self, frame: &[u8]) -> Result<Payload> {
        if frame.len() < 8 + 16 { return Err(Error::Crypto); }
        let n = u64::from_le_bytes(frame[..8].try_into().unwrap());
        let ct = &frame[8..];
        let (mut ck, mut rn, mut skipped) = (self.recv_ck, self.recv_n, self.skipped.clone());
        let mk = if n < rn {
            skipped.remove(&n).ok_or(Error::Replay)? // already seen, or too old
        } else {
            if n - rn > MAX_JUMP { return Err(Error::Replay); }
            // Far ahead (another of my devices took the ones in between): step over them, keep only the last MAX_SKIP.
            while rn < n { let (mk, nx) = step(&ck); if n - rn <= MAX_SKIP { skipped.insert(rn, mk); } ck = nx; rn += 1; }
            let (mk, nx) = step(&ck);
            ck = nx;
            rn += 1;
            mk
        };
        let plain = ChaCha20Poly1305::new((&mk).into())
            .decrypt(Nonce::from_slice(&nonce(n)), AeadPayload { msg: ct, aad: self.peer_outbox_id.as_bytes() })
            .map_err(|_| Error::Crypto)?;
        // Commit state only after authentication succeeds.
        self.recv_ck = ck; self.recv_n = rn; self.skipped = skipped;
        while self.skipped.len() as u64 > MAX_SKIP { if let Some(k) = self.skipped.keys().min().copied() { self.skipped.remove(&k); } }
        Ok(postcard::from_bytes(&plain)?)
    }
    /// Per-call, per-direction media key.
    pub fn call_key(&self, call_id: &[u8; 16], sender_is_initiator: bool) -> [u8; 32] {
        let hk = Hkdf::<Sha256>::new(Some(call_id), &self.root);
        let mut o = [0u8; 32];
        hk.expand(if sender_is_initiator { b"reaper/call/i" } else { b"reaper/call/r" }, &mut o).unwrap();
        o
    }
    pub fn is_initiator(&self) -> bool { self.initiator }
    /// Secret per-direction routing tag (see `Wire::Hi`). `from_initiator` = the role of the SENDER.
    pub fn route_tag(&self, from_initiator: bool) -> [u8; 16] {
        let hk = Hkdf::<Sha256>::new(None, &self.root);
        let mut o = [0u8; 16];
        hk.expand(if from_initiator { b"reaper/route/i" } else { b"reaper/route/r" }, &mut o).unwrap();
        o
    }
    /// Key for the per-friend cloud backup file written by `writer_is_initiator`'s side.
    /// The file's frames are already E2E-sealed; this outer layer hides how many there are.
    pub fn backup_key(&self, writer_is_initiator: bool) -> [u8; 32] {
        let hk = Hkdf::<Sha256>::new(None, &self.root);
        let mut o = [0u8; 32];
        hk.expand(if writer_is_initiator { b"reaper/backup/i" } else { b"reaper/backup/r" }, &mut o).unwrap();
        o
    }
    /// Next counter expected from the peer. A frame numbered below this that fails to
    /// open is a duplicate (already processed), not an attack.
    pub fn recv_position(&self) -> u64 { self.recv_n }
}

fn hello_bytes(h: &Hello, inv_pub: &[u8; 32]) -> Vec<u8> {
    postcard::to_allocvec(&(&h.id, &h.x25519, &h.onion, &h.username_hint, inv_pub)).unwrap()
}
fn step(ck: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let f = |b: u8| { let mut m = <Hmac<Sha256> as Mac>::new_from_slice(ck).unwrap(); m.update(&[b]); m.finalize().into_bytes().into() };
    (f(1), f(2))
}
fn nonce(n: u64) -> [u8; 12] { let mut o = [0u8; 12]; o[4..].copy_from_slice(&n.to_le_bytes()); o }

/// Counter at the front of a sealed frame (either format).
pub fn frame_counter(frame: &[u8]) -> Option<u64> {
    let mut b: [u8; 8] = frame.get(..8)?.try_into().ok()?;
    if b[7] == DEV_MARK { b[7] = 0; }
    Some(u64::from_le_bytes(b))
}
/// Which of the sender's devices sealed this frame (0 = the original device / legacy format).
pub fn frame_device(frame: &[u8]) -> u32 {
    if frame.len() >= 12 && frame[7] == DEV_MARK { u32::from_le_bytes(frame[8..12].try_into().unwrap()) } else { 0 }
}

// ---------------- multi-device ----------------
// Device 0 (the account's original device) uses the session's own chains, as always. Any other
// device d sends on its own chain, derived from the root: `HKDF(root, "reaper/dev/{i|r}" || d)`,
// so devices never share a counter. Frames from device d: `n (7 bytes LE) || DEV_MARK || d (4 bytes
// LE) || ciphertext`. Legacy frames' 8th byte is always 0 (counters stay below 2^56).
const DEV_MARK: u8 = 0xDE;

#[derive(Clone, Serialize, Deserialize, Debug)]
struct RecvChain { ck: [u8; 32], n: u64, skipped: HashMap<u64, [u8; 32]> }

/// The per-device chains of one session: my device's send chain and the receive chains of the
/// peer's devices. Kept next to the `Session` (stored separately, so old data still loads).
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct DevChains {
    /// My send chain (only when my device isn't 0): (device, chain key, next counter).
    send: Option<(u32, [u8; 32], u64)>,
    /// The peer's devices (other than 0).
    recv: HashMap<u32, RecvChain>,
}

impl Session {
    fn dev_chain(&self, initiator_side: bool, dev: u32) -> [u8; 32] {
        let hk = Hkdf::<Sha256>::new(None, &self.root);
        let mut o = [0u8; 32];
        hk.expand(&[if initiator_side { &b"reaper/dev/i"[..] } else { &b"reaper/dev/r"[..] }, &dev.to_le_bytes()[..]].concat(), &mut o).unwrap();
        o
    }
    fn dev_aad(&self, writer_initiator: bool, dev: u32) -> Vec<u8> {
        let ob = if writer_initiator == self.initiator { &self.outbox_id } else { &self.peer_outbox_id };
        [ob.as_bytes(), &dev.to_le_bytes()[..]].concat()
    }
    /// Seal as device `my_dev` (0 = the original device: the classic format and chain).
    pub fn seal_as(&mut self, chains: &mut DevChains, my_dev: u32, p: &Payload, max_frame: usize) -> Result<Vec<u8>> {
        if my_dev == 0 { return self.seal_max(p, max_frame); }
        let plain = postcard::to_allocvec(p)?;
        let size = 12 + plain.len() + 16;
        if size > max_frame { return Err(Error::TooLargeForMailbox(size)); }
        let (ck, n) = match chains.send { Some((d, ck, n)) if d == my_dev => (ck, n), _ => (self.dev_chain(self.initiator, my_dev), 0) };
        if n >= 1 << 56 { return Err(Error::Crypto); }
        let (mk, next) = step(&ck);
        chains.send = Some((my_dev, next, n + 1));
        let ct = ChaCha20Poly1305::new((&mk).into())
            .encrypt(Nonce::from_slice(&dev_nonce(my_dev, n)), AeadPayload { msg: &plain, aad: &self.dev_aad(self.initiator, my_dev) })
            .map_err(|_| Error::Crypto)?;
        let mut head = n.to_le_bytes();
        head[7] = DEV_MARK;
        Ok([&head[..], &my_dev.to_le_bytes()[..], &ct].concat())
    }
    /// Open a frame from any of the peer's devices.
    pub fn open_any(&mut self, chains: &mut DevChains, frame: &[u8]) -> Result<Payload> {
        let dev = frame_device(frame);
        if dev == 0 { return self.open(frame); }
        if frame.len() < 12 + 16 { return Err(Error::Crypto); }
        let n = frame_counter(frame).ok_or(Error::Crypto)?;
        let peer_init = !self.initiator;
        let rc = chains.recv.get(&dev).cloned().unwrap_or_else(|| RecvChain { ck: self.dev_chain(peer_init, dev), n: 0, skipped: HashMap::new() });
        let (mut ck, mut rn, mut skipped) = (rc.ck, rc.n, rc.skipped);
        let mk = if n < rn {
            skipped.remove(&n).ok_or(Error::Replay)?
        } else {
            if n - rn > MAX_JUMP { return Err(Error::Replay); }
            while rn < n { let (mk, nx) = step(&ck); if n - rn <= MAX_SKIP { skipped.insert(rn, mk); } ck = nx; rn += 1; }
            let (mk, nx) = step(&ck);
            ck = nx; rn += 1;
            mk
        };
        let plain = ChaCha20Poly1305::new((&mk).into())
            .decrypt(Nonce::from_slice(&dev_nonce(dev, n)), AeadPayload { msg: &frame[12..], aad: &self.dev_aad(peer_init, dev) })
            .map_err(|_| Error::Crypto)?;
        while skipped.len() as u64 > MAX_SKIP { if let Some(k) = skipped.keys().min().copied() { skipped.remove(&k); } }
        // Commit only after it authenticated (and cap how many peer devices are tracked).
        if !chains.recv.contains_key(&dev) && chains.recv.len() >= 32 { return Err(Error::Crypto); }
        chains.recv.insert(dev, RecvChain { ck, n: rn, skipped });
        Ok(postcard::from_bytes(&plain)?)
    }
    /// Next counter expected from the peer's device `dev` (duplicates are below it).
    pub fn recv_position_of(&self, chains: &DevChains, dev: u32) -> u64 {
        if dev == 0 { self.recv_n } else { chains.recv.get(&dev).map_or(0, |r| r.n) }
    }
}
fn dev_nonce(dev: u32, n: u64) -> [u8; 12] { let mut o = [0u8; 12]; o[..4].copy_from_slice(&dev.to_le_bytes()); o[4..].copy_from_slice(&n.to_le_bytes()); o }
