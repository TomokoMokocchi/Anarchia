//! "Login" on a new device. The OLD device shows a QR code / long string; the NEW
//! device scans it, connects over Tor, both derive a key from a fresh X25519
//! exchange and show a 6-digit code to compare (stops a man-in-the-middle), then
//! the old device streams an encrypted `SyncBundle`.
//!
//! The bundle carries: identity key, profile (incl. avatar/banner, even GIFs),
//! contacts + their sessions, text message history, portable settings.
//! It never carries attachment bytes (only metadata placeholders, which can be
//! re-requested from the sender if you choose) and never provider OAuth tokens
//! (re-link Drive/OneDrive on the new device).
//!
//! v1 semantics = TRANSFER: sessions are copied, so the old device must wipe them
//! (`SyncBundle` consumer is expected to). Running two live copies of one
//! ratchet would desync it. True simultaneous multi-device needs per-device
//! sessions (sender keys); the format has a `version` field for that upgrade.
use crate::attachments::{open_chunk, seal_chunk, AttachmentOffer, CHUNK};
use crate::identity::{Profile, PublicId};
use crate::session::Session;
use crate::settings::Settings;
use crate::{Error, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use hkdf::Hkdf;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

const PREFIX: &str = "anarchia-sync1:";
/// From when the app was called Reaper (still accepted).
const OLD_PREFIX: &str = "reaper-sync1:";
/// Does this look like an account-transfer string (new or old name)?
pub fn is_transfer_string(s: &str) -> bool { let s = s.trim(); s.starts_with(PREFIX) || s.starts_with(OLD_PREFIX) }

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct SyncOffer { pub onion: String, pub offer_x25519: [u8; 32], pub expires_at: u64, pub nonce: [u8; 16] }

pub struct SyncKeys { pub key: [u8; 32], pub confirm_code: String }

impl SyncOffer {
    /// Short-lived (use ~5 min) and single-use. Returns the secret to keep on the old device.
    pub fn create(onion: &str, now: u64, ttl_secs: u64) -> (SyncOffer, [u8; 32]) {
        let s = StaticSecret::random_from_rng(OsRng);
        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        (SyncOffer { onion: onion.into(), offer_x25519: PublicKey::from(&s).to_bytes(), expires_at: now + ttl_secs, nonce }, s.to_bytes())
    }
    pub fn encode(&self) -> String { format!("{PREFIX}{}", B64.encode(postcard::to_allocvec(self).unwrap())) }
    pub fn decode(s: &str, now: u64) -> Result<SyncOffer> {
        let b = s.trim().strip_prefix(PREFIX).or_else(|| s.trim().strip_prefix(OLD_PREFIX)).ok_or(Error::FriendString("not an Anarchia account-transfer string"))?;
        let o: SyncOffer = postcard::from_bytes(&B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?).map_err(|_| Error::FriendString("corrupt"))?;
        if now > o.expires_at { return Err(Error::Expired); }
        Ok(o)
    }
    /// New device: returns the public key to send to the old device, plus keys.
    pub fn new_device_keys(&self) -> ([u8; 32], SyncKeys) {
        let e = StaticSecret::random_from_rng(OsRng);
        let my_pub = PublicKey::from(&e).to_bytes();
        let dh = e.diffie_hellman(&PublicKey::from(self.offer_x25519)).to_bytes();
        (my_pub, derive(&dh, &self.nonce, &my_pub))
    }
    /// Old device: derive the same keys from the new device's public key.
    pub fn old_device_keys(&self, secret: &[u8; 32], new_pub: &[u8; 32]) -> SyncKeys {
        let dh = StaticSecret::from(*secret).diffie_hellman(&PublicKey::from(*new_pub)).to_bytes();
        derive(&dh, &self.nonce, new_pub)
    }
}

fn derive(dh: &[u8; 32], nonce: &[u8; 16], new_pub: &[u8; 32]) -> SyncKeys {
    let hk = Hkdf::<Sha256>::new(Some(&[&nonce[..], &new_pub[..]].concat()), dh);
    let (mut key, mut c) = ([0u8; 32], [0u8; 4]);
    hk.expand(b"reaper/sync/key", &mut key).unwrap();
    hk.expand(b"reaper/sync/confirm", &mut c).unwrap();
    SyncKeys { key, confirm_code: format!("{:06}", u32::from_le_bytes(c) % 1_000_000) }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ContactRecord {
    pub id: PublicId, pub onion: String, pub profile: Profile, pub session: Session,
    pub nickname: Option<String>, pub verified: bool, pub blocked: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct MessageRecord {
    pub id: [u8; 16], pub contact: PublicId, pub outgoing: bool, pub sent_at: u64,
    pub body: String, pub attachments: Vec<AttachmentOffer>, // metadata only
}
#[derive(Clone, Serialize, Deserialize)]
pub struct SyncBundle {
    pub version: u16,
    pub identity_secret: [u8; 32],
    pub profile: Profile,
    pub contacts: Vec<ContactRecord>,
    pub messages: Vec<MessageRecord>,
    pub settings: Settings,
}

/// Encrypt into authenticated chunks (truncation-safe) for streaming over Tor.
pub fn seal_bundle(key: &[u8; 32], b: &SyncBundle) -> Result<Vec<Vec<u8>>> {
    let raw = postcard::to_allocvec(b)?;
    let n = raw.chunks(CHUNK).count().max(1);
    let mut out = vec![];
    for i in 0..n {
        let part = raw.chunks(CHUNK).nth(i).unwrap_or(&[]);
        out.push(seal_chunk(key, i as u64, i + 1 == n, part)?);
    }
    Ok(out)
}
pub fn open_bundle(key: &[u8; 32], chunks: &[Vec<u8>]) -> Result<SyncBundle> {
    let mut raw = vec![];
    for (i, c) in chunks.iter().enumerate() { raw.extend(open_chunk(key, i as u64, i + 1 == chunks.len(), c)?); }
    Ok(postcard::from_bytes(&raw)?)
}

/// Encrypt arbitrary bytes into authenticated, truncation-safe chunks (same scheme as `seal_bundle`).
pub fn seal_bytes(key: &[u8; 32], raw: &[u8]) -> Result<Vec<Vec<u8>>> {
    let parts: Vec<&[u8]> = if raw.is_empty() { vec![&[][..]] } else { raw.chunks(CHUNK).collect() };
    let n = parts.len();
    parts.iter().enumerate().map(|(i, p)| seal_chunk(key, i as u64, i + 1 == n, p)).collect()
}
pub fn open_bytes(key: &[u8; 32], chunks: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut raw = vec![];
    for (i, c) in chunks.iter().enumerate() { raw.extend(open_chunk(key, i as u64, i + 1 == chunks.len(), c)?); }
    Ok(raw)
}
