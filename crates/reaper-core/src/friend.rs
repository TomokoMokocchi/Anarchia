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
    /// My "friend inbox" file in my cloud (comments allowed), so a request can be left there while
    /// I'm offline. Signed by me; written after the invite (older apps ignore it).
    #[serde(skip)]
    pub inbox: Option<crate::mailbox::Endpoint>,
}

fn inbox_bytes(invite_x25519: &[u8; 32], ep: &crate::mailbox::Endpoint) -> Vec<u8> { postcard::to_allocvec(&(b"anarchia-invite-inbox", invite_x25519, ep)).unwrap() }

/// A friend request left as a comment on someone's inbox file: the Hello, encrypted to the friend
/// string's own key (comments on a shared file are visible to everyone who has the link).
const CLOUD_REQ: &str = "anarchia-freq1:";
pub fn seal_cloud_request(invite: &Invite, hello: &crate::session::Hello) -> String {
    let eph = StaticSecret::random_from_rng(OsRng);
    let eph_pub = PublicKey::from(&eph).to_bytes();
    let shared = eph.diffie_hellman(&PublicKey::from(invite.invite_x25519)).to_bytes();
    let key = blake3::derive_key("anarchia 2026 friend request via cloud", &shared);
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let ct = XChaCha20Poly1305::new((&key).into()).encrypt(XNonce::from_slice(&nonce), postcard::to_allocvec(hello).unwrap().as_ref()).unwrap();
    format!("{CLOUD_REQ}{}", B64.encode([&invite.invite_x25519[..], &eph_pub[..], &nonce[..], &ct].concat()))
}
/// Open one: `secret_for` gives the secret of my friend string with that public key (if I still
/// have it). Returns the friend string's key and the Hello.
pub fn open_cloud_request(text: &str, secret_for: impl Fn(&[u8; 32]) -> Option<[u8; 32]>) -> Option<([u8; 32], crate::session::Hello)> {
    let d = B64.decode(text.trim().strip_prefix(CLOUD_REQ)?.trim()).ok()?;
    if d.len() < 32 + 32 + 24 + 16 { return None; }
    let inv_pub: [u8; 32] = d[..32].try_into().ok()?;
    let eph_pub: [u8; 32] = d[32..64].try_into().ok()?;
    let secret = StaticSecret::from(secret_for(&inv_pub)?);
    let shared = secret.diffie_hellman(&PublicKey::from(eph_pub)).to_bytes();
    let key = blake3::derive_key("anarchia 2026 friend request via cloud", &shared);
    let pt = XChaCha20Poly1305::new((&key).into()).decrypt(XNonce::from_slice(&d[64..88]), &d[88..]).ok()?;
    Some((inv_pub, postcard::from_bytes(&pt).ok()?))
}

impl Invite {
    /// Add my friend-inbox link (signed) to an invite I'm making.
    pub fn with_inbox(mut self, _me: &Identity, ep: Option<crate::mailbox::Endpoint>) -> Self {
        self.inbox = ep;
        self
    }
    fn inbox_trailer(&self, me: Option<&Identity>) -> Vec<u8> {
        match (&self.inbox, me) {
            (Some(ep), Some(me)) => postcard::to_allocvec(&Some((ep, me.sign(&inbox_bytes(&self.invite_x25519, ep))))).unwrap(),
            _ => vec![],
        }
    }
    fn signing_bytes(&self) -> Vec<u8> {
        postcard::to_allocvec(&(&self.onion, &self.id, &self.invite_x25519, self.expires_at, &self.username_hint)).unwrap()
    }
    /// Returns the invite and the one-time secret you must keep until it's used.
    pub fn create(me: &Identity, onion: &str, username_hint: &str, now: u64, ttl_secs: u64) -> (Invite, [u8; 32]) {
        let secret = StaticSecret::random_from_rng(OsRng);
        let mut inv = Invite {
            onion: onion.into(), id: me.public(), invite_x25519: PublicKey::from(&secret).to_bytes(),
            expires_at: now.saturating_add(ttl_secs), username_hint: username_hint.into(), sig: vec![], inbox: None,
        };
        inv.sig = me.sign(&inv.signing_bytes());
        (inv, secret.to_bytes())
    }
    pub fn verify(&self, now: u64) -> Result<()> {
        if now > self.expires_at { return Err(Error::Expired); }
        self.id.verify(&self.signing_bytes(), &self.sig).map_err(|_| Error::FriendString("bad signature"))
    }

    pub fn encode(&self, passphrase: Option<&str>) -> String { self.encode_signed(passphrase, None) }
    /// Encode, with my signed inbox link after the invite (if it has one).
    pub fn encode_signed(&self, passphrase: Option<&str>, me: Option<&Identity>) -> String {
        let mut raw = postcard::to_allocvec(self).unwrap();
        raw.extend(self.inbox_trailer(me));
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
        let (mut inv, rest): (Invite, &[u8]) = postcard::take_from_bytes(&raw).map_err(|_| Error::FriendString("corrupt"))?;
        inv.verify(now)?;
        // The inbox link only counts if the invite's owner signed it.
        if let Ok(Some((ep, sig))) = postcard::from_bytes::<Option<(crate::mailbox::Endpoint, Vec<u8>)>>(rest) {
            if inv.id.verify(&inbox_bytes(&inv.invite_x25519, &ep), &sig).is_ok() { inv.inbox = Some(ep); }
        }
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

#[cfg(test)]
mod inbox_tests {
    use super::*;
    #[test]
    fn inbox_link_and_cloud_request() {
        let me = Identity::generate();
        let ep = crate::mailbox::Endpoint { provider: "gdrive".into(), locator: "FILE123".into() };
        let (inv, secret) = Invite::create(&me, "abc.onion", "Ann", 100, 1000);
        let inv = inv.with_inbox(&me, Some(ep.clone()));
        let s = inv.encode_signed(None, Some(&me));
        let back = Invite::decode(&s, None, 200).unwrap();
        assert_eq!(back.inbox, Some(ep.clone()), "signed inbox link survives");
        // A tampered link is dropped (the code still works for P2P).
        let other = Identity::generate();
        let forged = inv.clone().with_inbox(&other, Some(crate::mailbox::Endpoint { provider: "gdrive".into(), locator: "EVIL".into() })).encode_signed(None, Some(&other));
        assert_eq!(Invite::decode(&forged, None, 200).unwrap().inbox, None);
        // Old-style codes still decode.
        assert!(Invite::decode(&inv.encode(None), None, 200).unwrap().inbox.is_none());
        // A request sealed for the comment opens only with that code's secret.
        let them = Identity::generate();
        let (hello, _) = crate::session::Session::initiate(&back, &them, "them.onion", "Ben", 200).unwrap();
        let text = seal_cloud_request(&back, &hello);
        let (k, h) = open_cloud_request(&text, |k| (k == &inv.invite_x25519).then_some(secret)).unwrap();
        assert_eq!((k, h.id), (inv.invite_x25519, them.public()));
        assert!(open_cloud_request(&text, |_| Some([7u8; 32])).is_none());
    }
}
