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
            if n - rn > MAX_SKIP { return Err(Error::Replay); }
            while rn < n { let (mk, nx) = step(&ck); skipped.insert(rn, mk); ck = nx; rn += 1; }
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

/// Counter at the front of a sealed frame.
pub fn frame_counter(frame: &[u8]) -> Option<u64> { Some(u64::from_le_bytes(frame.get(..8)?.try_into().ok()?)) }
