//! Friend strings / QR invites. An invite carries the sender's Tor address, their
//! public identity, and a ONE-TIME X25519 key made just for this invite. It can
//! optionally be encrypted with a passphrase (Argon2id + XChaCha20-Poly1305), so
//! posting it somewhere public doesn't leak the onion address.
use crate::identity::{Identity, PublicId};
use crate::{Error, Result};
use argon2::Argon2;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use chacha20poly1305::{aead::{Aead, KeyInit}, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

const PLAIN: &str = "anarchia1:";
const ENC: &str = "anarchia1e:";
/// From when the app was called Reaper (still accepted).
const OLD_PLAIN: &str = "reaper1:";
const OLD_ENC: &str = "reaper1e:";

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Invite {
    pub onion: String,
    pub id: PublicId,
    pub invite_x25519: [u8; 32],
    pub expires_at: u64,
    pub username_hint: String,
    pub sig: Vec<u8>,
}

impl Invite {
    fn signing_bytes(&self) -> Vec<u8> {
        postcard::to_allocvec(&(&self.onion, &self.id, &self.invite_x25519, self.expires_at, &self.username_hint)).unwrap()
    }
    /// Returns the invite and the one-time secret you must keep until it's used.
    pub fn create(me: &Identity, onion: &str, username_hint: &str, now: u64, ttl_secs: u64) -> (Invite, [u8; 32]) {
        let secret = StaticSecret::random_from_rng(OsRng);
        let mut inv = Invite {
            onion: onion.into(), id: me.public(), invite_x25519: PublicKey::from(&secret).to_bytes(),
            expires_at: now.saturating_add(ttl_secs), username_hint: username_hint.into(), sig: vec![],
        };
        inv.sig = me.sign(&inv.signing_bytes());
        (inv, secret.to_bytes())
    }
    pub fn verify(&self, now: u64) -> Result<()> {
        if now > self.expires_at { return Err(Error::Expired); }
        self.id.verify(&self.signing_bytes(), &self.sig).map_err(|_| Error::FriendString("bad signature"))
    }

    pub fn encode(&self, passphrase: Option<&str>) -> String {
        let raw = postcard::to_allocvec(self).unwrap();
        match passphrase {
            None => format!("{PLAIN}{}", B64.encode(raw)),
            Some(p) => {
                let (mut salt, mut nonce) = ([0u8; 16], [0u8; 24]);
                OsRng.fill_bytes(&mut salt);
                OsRng.fill_bytes(&mut nonce);
                let ct = XChaCha20Poly1305::new((&kdf(p, &salt)).into()).encrypt(XNonce::from_slice(&nonce), raw.as_ref()).unwrap();
                format!("{ENC}{}", B64.encode([&salt[..], &nonce[..], &ct].concat()))
            }
        }
    }
    pub fn needs_passphrase(s: &str) -> bool { s.trim().starts_with(ENC) || s.trim().starts_with(OLD_ENC) }
    pub fn decode(s: &str, passphrase: Option<&str>, now: u64) -> Result<Invite> {
        let s = s.trim();
        let raw = if let Some(b) = s.strip_prefix(ENC).or_else(|| s.strip_prefix(OLD_ENC)) {
            let d = B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?;
            if d.len() < 40 { return Err(Error::FriendString("truncated")); }
            let key = kdf(passphrase.ok_or(Error::FriendString("passphrase required"))?, &d[..16]);
            XChaCha20Poly1305::new((&key).into()).decrypt(XNonce::from_slice(&d[16..40]), &d[40..]).map_err(|_| Error::FriendString("wrong passphrase"))?
        } else if let Some(b) = s.strip_prefix(PLAIN).or_else(|| s.strip_prefix(OLD_PLAIN)) {
            B64.decode(b).map_err(|_| Error::FriendString("bad encoding"))?
        } else { return Err(Error::FriendString("not an Anarchia friend string")); };
        let inv: Invite = postcard::from_bytes(&raw).map_err(|_| Error::FriendString("corrupt"))?;
        inv.verify(now)?;
        Ok(inv)
    }
    /// QR module matrix (true = dark) for any UI to draw.
    pub fn qr_matrix(encoded: &str) -> Option<Vec<Vec<bool>>> {
        let qr = qrcode::QrCode::new(encoded.as_bytes()).ok()?;
        let w = qr.width();
        let c = qr.to_colors();
        Some((0..w).map(|y| (0..w).map(|x| c[y * w + x] == qrcode::Color::Dark).collect()).collect())
    }
}

fn kdf(pass: &str, salt: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 32];
    Argon2::default().hash_password_into(pass.as_bytes(), salt, &mut k).unwrap();
    k
}
