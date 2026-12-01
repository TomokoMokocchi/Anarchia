//! Optional per-friend cloud backup ("outbox") for text messages a friend hasn't received.
//!
//! * Strictly per friend and per direction. If Alice turns it on for Bob, Alice's undelivered
//!   messages FOR Bob go into ONE file in Alice's own cloud storage, shared read-only via an
//!   unguessable link that is sent to Bob inside the E2E channel. Bob's own setting for Alice is
//!   independent: if his is off, nothing of his ever goes to any cloud.
//! * Only text (and deletes of text). Attachments, images, receipts, typing, presence and link
//!   previews never leave the device this way.
//! * The file holds already-sealed E2E frames inside a second encrypted, padded container, so the
//!   provider sees a fixed-size-bucket blob, when it changes and when it is read, not how many
//!   messages there are.
//! * Delivery still prefers Tor: a frame only goes to the backup if it is still unacknowledged
//!   after a grace period. When the friend's ack arrives (over Tor, next time both are online)
//!   the frame is pruned and the file is rewritten. Frames older than the retention period are
//!   dropped from the file (they stay queued for Tor delivery).
use async_trait::async_trait;
use chacha20poly1305::{aead::{Aead, KeyInit}, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use reaper_core::mailbox::Endpoint;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};

pub const MAX_BACKUP_FILE: usize = 2 * 1024 * 1024;
const PAD: usize = 16 * 1024;
const MAGIC: &[u8; 6] = b"RPRBK1";

#[derive(Debug, Clone, thiserror::Error)]
pub enum BackupError {
    #[error("no cloud account linked")]
    NotLinked,
    #[error("cloud sign-in expired; link your account again")]
    Auth,
    #[error("{0}")]
    Other(String),
}
impl BackupError { pub fn msg(s: impl Into<String>) -> Self { BackupError::Other(s.into()) } }

/// The user's OWN storage (Google Drive / OneDrive / Dropbox ...). Write side.
#[async_trait]
pub trait BackupStore: Send + Sync {
    /// Short provider id that goes into the `Endpoint` (`"gdrive"`, `"onedrive"`, `"dropbox"`, ...).
    fn provider(&self) -> String;
    /// Create or overwrite `name`. Must keep the SAME file so an existing share link keeps working.
    async fn put(&self, name: &str, data: &[u8]) -> Result<(), BackupError>;
    /// Make `name` readable (read-only) by whoever holds the returned locator.
    async fn share(&self, name: &str) -> Result<Endpoint, BackupError>;
    /// Delete the file, which also kills its share link.
    async fn remove(&self, name: &str) -> Result<(), BackupError>;
    /// Like `share`, but whoever has the link may also leave comments (Google Drive). Providers
    /// without comments just share read-only.
    async fn share_commentable(&self, name: &str) -> Result<Endpoint, BackupError> { self.share(name).await }
    /// Comments left on my file `name`: (comment id, text).
    async fn comments(&self, _name: &str) -> Result<Vec<(String, String)>, BackupError> { Ok(vec![]) }
    async fn delete_comment(&self, _name: &str, _id: &str) -> Result<(), BackupError> { Ok(()) }
    /// Leave a comment on someone else's shared file.
    async fn comment_on(&self, _ep: &Endpoint, _text: &str) -> Result<(), BackupError> { Err(BackupError::msg("this cloud can't comment on files")) }
}

/// Read side: fetch a friend's shared file. Has no write methods by design.
#[async_trait]
pub trait BackupReader: Send + Sync {
    /// `Ok(None)` = the file isn't there (not uploaded yet, or the friend turned backups off).
    async fn fetch(&self, ep: &Endpoint, max_bytes: usize) -> Result<Option<Vec<u8>>, BackupError>;
}

/// Encrypted cloud credentials, kept inside the vault. `secret` is provider-specific.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct CloudLink { pub provider: String, pub account_label: String, pub secret: Vec<u8> }

/// Plain HTTP, so cloud providers can run over Tor (implemented by `reaper-tor`) or a test double.
#[derive(Clone, Debug, Default)]
pub struct HttpRequest { pub method: String, pub url: String, pub headers: Vec<(String, String)>, pub body: Vec<u8> }
#[derive(Clone, Debug, Default)]
pub struct HttpResponse { pub status: u16, pub headers: Vec<(String, String)>, pub body: Vec<u8> }
impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn ok(&self) -> bool { (200..300).contains(&self.status) }
}
impl HttpRequest {
    pub fn new(method: &str, url: impl Into<String>) -> Self { Self { method: method.into(), url: url.into(), ..Default::default() } }
    pub fn header(mut self, k: &str, v: impl Into<String>) -> Self { self.headers.push((k.into(), v.into())); self }
    pub fn body(mut self, b: impl Into<Vec<u8>>) -> Self { self.body = b.into(); self }
}
#[async_trait]
pub trait Http: Send + Sync {
    /// One request, no automatic redirects. Response body truncated at `max_body`.
    async fn send(&self, req: HttpRequest, max_body: usize) -> Result<HttpResponse, BackupError>;
}

/// `Http` that can be plugged in later (the app sets it once Tor is up). Fails until then,
/// so nothing ever goes to a cloud provider outside Tor by accident.
#[derive(Default)]
pub struct LateHttp { inner: RwLock<Option<Arc<dyn Http>>> }
impl LateHttp {
    pub fn new() -> Arc<Self> { Arc::new(Self::default()) }
    pub fn set(&self, h: Arc<dyn Http>) { *self.inner.write().unwrap() = Some(h); }
}
#[async_trait]
impl Http for LateHttp {
    async fn send(&self, req: HttpRequest, max_body: usize) -> Result<HttpResponse, BackupError> {
        let h = self.inner.read().unwrap().clone();
        match h { Some(h) => h.send(req, max_body).await, None => Err(BackupError::msg("Tor is still starting")) }
    }
}

/// Seal frames into one padded, encrypted file. Returns `None` if they don't fit.
pub fn seal_container(key: &[u8; 32], frames: &[Vec<u8>]) -> Option<Vec<u8>> {
    let inner = postcard::to_allocvec(frames).ok()?;
    let mut pt = Vec::with_capacity(inner.len() + PAD);
    pt.extend_from_slice(&(inner.len() as u32).to_le_bytes());
    pt.extend_from_slice(&inner);
    let padded = (pt.len() + 16 + 30 + PAD - 1) / PAD * PAD - 16 - 30; // whole file lands on a PAD multiple
    pt.resize(padded.max(pt.len()), 0);
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let ct = XChaCha20Poly1305::new(key.into()).encrypt(XNonce::from_slice(&nonce), pt.as_ref()).ok()?;
    let out = [&MAGIC[..], &nonce[..], &ct].concat();
    (out.len() <= MAX_BACKUP_FILE).then_some(out)
}

pub fn open_container(key: &[u8; 32], data: &[u8]) -> Option<Vec<Vec<u8>>> {
    if data.len() < 6 + 24 + 16 || &data[..6] != MAGIC || data.len() > MAX_BACKUP_FILE { return None; }
    let pt = XChaCha20Poly1305::new(key.into()).decrypt(XNonce::from_slice(&data[6..30]), &data[30..]).ok()?;
    let n = u32::from_le_bytes(pt.get(..4)?.try_into().ok()?) as usize;
    postcard::from_bytes(pt.get(4..4 + n)?).ok()
}

/// What a friend's endpoint looks like when they turn backups off.
pub fn revoked() -> Endpoint { Endpoint { provider: String::new(), locator: String::new() } }
pub fn is_revoked(e: &Endpoint) -> bool { e.provider.is_empty() || e.locator.is_empty() }

/// In-memory provider for tests and demos. One instance = one user's cloud drive; reading needs
/// only the locator, like an anyone-with-the-link share.
pub mod mem {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct MemCloud { files: Mutex<HashMap<String, Vec<u8>>>, shared: Mutex<HashMap<String, String>>, pub puts: Mutex<u32>, comments: Mutex<HashMap<String, Vec<(String, String)>>>, commentable: Mutex<std::collections::HashSet<String>>, pub comment_count: Mutex<u32>, pub broken: Mutex<bool> }
    pub struct MemStore { pub cloud: Arc<MemCloud>, pub owner: String }

    impl MemCloud {
        pub fn new() -> Arc<Self> { Arc::new(Self::default()) }
        pub fn store(self: &Arc<Self>, owner: &str) -> Arc<MemStore> { Arc::new(MemStore { cloud: self.clone(), owner: owner.into() }) }
        pub fn file_count(&self) -> usize { self.files.lock().unwrap().len() }
        pub fn all_bytes(&self) -> Vec<Vec<u8>> { self.files.lock().unwrap().values().cloned().collect() }
    }
    #[async_trait]
    impl BackupStore for MemStore {
        fn provider(&self) -> String { "mem".into() }
        async fn put(&self, name: &str, data: &[u8]) -> Result<(), BackupError> {
            if *self.cloud.broken.lock().unwrap() { return Err(BackupError::msg("cloud is down")); }
            *self.cloud.puts.lock().unwrap() += 1;
            self.cloud.files.lock().unwrap().insert(format!("{}/{name}", self.owner), data.to_vec());
            Ok(())
        }
        async fn share(&self, name: &str) -> Result<Endpoint, BackupError> {
            let link = format!("link-{}-{name}", self.owner);
            self.cloud.shared.lock().unwrap().insert(link.clone(), format!("{}/{name}", self.owner));
            Ok(Endpoint { provider: "mem".into(), locator: link })
        }
        async fn share_commentable(&self, name: &str) -> Result<Endpoint, BackupError> {
            let ep = self.share(name).await?;
            self.cloud.commentable.lock().unwrap().insert(ep.locator.clone());
            Ok(ep)
        }
        async fn comments(&self, name: &str) -> Result<Vec<(String, String)>, BackupError> {
            Ok(self.cloud.comments.lock().unwrap().get(&format!("{}/{name}", self.owner)).cloned().unwrap_or_default())
        }
        async fn delete_comment(&self, name: &str, id: &str) -> Result<(), BackupError> {
            if let Some(v) = self.cloud.comments.lock().unwrap().get_mut(&format!("{}/{name}", self.owner)) { v.retain(|c| c.0 != id); }
            Ok(())
        }
        async fn comment_on(&self, ep: &Endpoint, text: &str) -> Result<(), BackupError> {
            if !self.cloud.commentable.lock().unwrap().contains(&ep.locator) { return Err(BackupError::msg("not commentable")); }
            let path = self.cloud.shared.lock().unwrap().get(&ep.locator).cloned().ok_or(BackupError::msg("no such file"))?;
            let mut n = self.cloud.comment_count.lock().unwrap();
            *n += 1;
            self.cloud.comments.lock().unwrap().entry(path).or_default().push((format!("c{n}"), text.to_string()));
            Ok(())
        }
        async fn remove(&self, name: &str) -> Result<(), BackupError> {
            let key = format!("{}/{name}", self.owner);
            self.cloud.files.lock().unwrap().remove(&key);
            self.cloud.shared.lock().unwrap().retain(|_, v| *v != key);
            Ok(())
        }
    }
    #[async_trait]
    impl BackupReader for MemCloud {
        async fn fetch(&self, ep: &Endpoint, _max: usize) -> Result<Option<Vec<u8>>, BackupError> {
            let Some(path) = self.shared.lock().unwrap().get(&ep.locator).cloned() else { return Ok(None) };
            Ok(self.files.lock().unwrap().get(&path).cloned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn container_roundtrip_padding_and_tamper() {
        let k = [7u8; 32];
        let empty = seal_container(&k, &[]).unwrap();
        let some = seal_container(&k, &[vec![1; 100], vec![2; 3000]]).unwrap();
        assert_eq!(empty.len() % PAD, 0);
        assert_eq!(empty.len(), some.len(), "a few messages must not change the file size");
        assert_eq!(open_container(&k, &some).unwrap(), vec![vec![1; 100], vec![2; 3000]]);
        assert!(open_container(&[8u8; 32], &some).is_none(), "wrong key");
        let mut bad = some.clone(); let l = bad.len(); bad[l - 1] ^= 1;
        assert!(open_container(&k, &bad).is_none(), "tampered");
        assert!(seal_container(&k, &[vec![0; MAX_BACKUP_FILE]]).is_none(), "too big");
    }
}
