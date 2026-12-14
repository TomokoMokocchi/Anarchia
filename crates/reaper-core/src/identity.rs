//! Identity. The username is *just a label*. Identity = Ed25519 public key.
//! To tell two "Alex"es apart we show a discriminator derived from the key
//! (`Alex#K7QD-92MF`) plus a longer safety number for out-of-band verification.
use crate::{Error, Result};
use data_encoding::BASE32_NOPAD;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};

// Animated GIF / APNG / animated WebP are free for everyone (no paywall tier).
pub const MAX_AVATAR_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_BANNER_BYTES: usize = 10 * 1024 * 1024;
/// Longest display name (characters) anyone can pick now. Names others picked before this limit
/// (up to 64) still verify, but show cut to this length.
pub const MAX_NAME: usize = 15;
/// A name as it is shown and stored for others: trimmed and cut to `MAX_NAME` characters.
pub fn clip_name(name: &str) -> String { name.trim().chars().take(MAX_NAME).collect::<String>().trim_end().to_string() }

/// Long-term identity. Used ONLY to sign handshakes. It never encrypts
/// messages: each contact gets its own fresh key (see `session`).
pub struct Identity {
    signing: SigningKey,
}

impl Identity {
    pub fn generate() -> Self { Self { signing: SigningKey::generate(&mut OsRng) } }
    pub fn from_secret_bytes(b: [u8; 32]) -> Self { Self { signing: SigningKey::from_bytes(&b) } }
    pub fn secret_bytes(&self) -> [u8; 32] { self.signing.to_bytes() }
    pub fn public(&self) -> PublicId { PublicId(self.signing.verifying_key().to_bytes()) }
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> { self.signing.sign(msg).to_bytes().to_vec() }
    /// X25519 secret matching `PublicId::x25519()` (for things sealed to my identity, e.g. server key rotation).
    pub fn x25519_secret(&self) -> [u8; 32] { self.signing.to_scalar_bytes() }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Debug)]
pub struct PublicId(pub [u8; 32]);

impl PublicId {
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> Result<()> {
        let vk = VerifyingKey::from_bytes(&self.0).map_err(|_| Error::Crypto)?;
        let sig = Signature::from_slice(sig).map_err(|_| Error::Crypto)?;
        vk.verify(msg, &sig).map_err(|_| Error::Crypto)
    }
    /// The X25519 (Montgomery) form of this identity key, to seal small secrets to its owner.
    pub fn x25519(&self) -> Option<[u8; 32]> { VerifyingKey::from_bytes(&self.0).ok().map(|v| v.to_montgomery().to_bytes()) }
    /// Short tag shown next to the username, e.g. `K7QD-92MF`.
    pub fn discriminator(&self) -> String {
        let h = blake3::hash(&self.0);
        let s = BASE32_NOPAD.encode(&h.as_bytes()[..5]); // 8 chars
        format!("{}-{}", &s[..4], &s[4..8])
    }
    /// 30-digit safety number: compare with your friend in person/voice.
    pub fn safety_number(a: &PublicId, b: &PublicId) -> String {
        let (x, y) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        let mut h = blake3::Hasher::new_derive_key("reaper safety number v1");
        h.update(&x.0);
        h.update(&y.0);
        let out = h.finalize();
        let digits: String = out.as_bytes()[..15].iter().map(|b| format!("{:02}", b % 100)).collect();
        digits.as_bytes().chunks(5).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ")
    }
}

/// What others see. Username is free-form and non-unique.
#[derive(Clone, Serialize, Deserialize, Default, Debug)]
pub struct Profile {
    pub username: String,
    pub bio: String,
    pub avatar: Option<Vec<u8>>, // PNG/JPEG/WebP bytes
    pub banner: Option<Vec<u8>>,
}

impl Profile {
    pub fn validate(&self) -> Result<()> {
        if self.username.trim().is_empty() || self.username.chars().count() > 64 {
            return Err(Error::Image("username must be 1-64 characters"));
        }
        for (img, max) in [(&self.avatar, MAX_AVATAR_BYTES), (&self.banner, MAX_BANNER_BYTES)] {
            if let Some(b) = img {
                if b.len() > max { return Err(Error::Image("image too large")); }
                let ok = b.starts_with(&[0x89, b'P', b'N', b'G']) || b.starts_with(&[0xFF, 0xD8])
                    || b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")
                    || (b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP");
                if !ok { return Err(Error::Image("must be PNG, JPEG, GIF or WebP")); }
            }
        }
        Ok(())
    }
    pub fn display_tag(&self, id: &PublicId) -> String { format!("{}#{}", self.username, id.discriminator()) }
}
