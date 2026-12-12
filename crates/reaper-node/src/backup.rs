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
    /// Like `put`, but stored as a plain-text file (Google Drive takes comments on those everywhere,
    /// its website included). The bytes are the same; only the file's type differs.
    async fn put_text(&self, name: &str, data: &[u8]) -> Result<(), BackupError> { self.put(name, data).await }
    /// `put_text` into a folder of its own (`folder`: hex, e.g. a server's id). Only Google Drive
    /// has folders here (inside the app's "Anarchia" folder); elsewhere it's just `put_text`.
    async fn put_text_in(&self, _folder: &str, name: &str, data: &[u8]) -> Result<(), BackupError> { self.put_text(name, data).await }
    /// Create/overwrite `name` (in `folder`) from a file ON DISK, streaming it so the whole thing is
    /// never held in memory. Used for bulletins that carry embedded images, which can be large. The
    /// default reads the file and calls `put_text_in`; providers that support chunked/resumable
    /// uploads override this to stream from disk.
    async fn put_file(&self, folder: &str, name: &str, path: &std::path::Path) -> Result<(), BackupError> {
        let data = std::fs::read(path).map_err(|e| BackupError::msg(e.to_string()))?;
        self.put_text_in(folder, name, &data).await
    }
    /// Make `name` readable (read-only) by whoever holds the returned locator.
    async fn share(&self, name: &str) -> Result<Endpoint, BackupError>;
    /// Delete the file, which also kills its share link.
    async fn remove(&self, name: &str) -> Result<(), BackupError>;
    /// Delete EVERY file of mine in this cloud except `keep` (names as given to `put`), folders
    /// included. Used when an identity is deleted for good. Returns how many were deleted.
    async fn wipe_all(&self, _keep: &[&str]) -> Result<usize, BackupError> { Err(BackupError::msg("this cloud can't list its files")) }
    /// Read my own file `name` back (None = there's no such file). Works on a new device signed in
    /// to the same account (that's what account exports rely on).
    async fn get(&self, _name: &str) -> Result<Option<Vec<u8>>, BackupError> { Err(BackupError::msg("this cloud can't read files back")) }
    /// Like `share`, but whoever has the link may also leave comments (Google Drive). Providers
    /// without comments just share read-only.
    async fn share_commentable(&self, name: &str) -> Result<Endpoint, BackupError> { self.share(name).await }
    /// Comments left on my file `name`: (comment id, text).
    async fn comments(&self, _name: &str) -> Result<Vec<(String, String)>, BackupError> { Ok(vec![]) }
    async fn delete_comment(&self, _name: &str, _id: &str) -> Result<(), BackupError> { Ok(()) }
    /// Leave a comment on someone else's shared file.
    async fn comment_on(&self, _ep: &Endpoint, _text: &str) -> Result<(), BackupError> { Err(BackupError::msg("this cloud can't comment on files")) }
    /// Comments on a file (mine or someone else's I was given access to) changed after `since`
    /// (the provider's own time format; None = all): (id, text, modified). Sorted oldest first.
    async fn comments_on(&self, _ep: &Endpoint, _since: Option<&str>) -> Result<Vec<(String, String, String)>, BackupError> { Ok(vec![]) }
}

/// Read side: fetch a friend's shared file. Has no write methods by design.
#[async_trait]
pub trait BackupReader: Send + Sync {
    /// `Ok(None)` = the file isn't there (not uploaded yet, or the friend turned backups off).
    async fn fetch(&self, ep: &Endpoint, max_bytes: usize) -> Result<Option<Vec<u8>>, BackupError>;
    /// Fetch the byte range `[start, start+len)` of a shared file, so large files (bulletins with
    /// embedded images, cloud attachments) stream to disk a window at a time and are NEVER held
    /// whole in memory. Returns fewer than `len` bytes near end-of-file. The default fetches the
    /// whole file (capped) and slices; real cloud readers override it with an HTTP `Range` request.
    async fn fetch_range(&self, ep: &Endpoint, start: u64, len: usize) -> Result<Option<Vec<u8>>, BackupError> {
        let end = start.saturating_add(len as u64);
        Ok(self.fetch(ep, end as usize).await?.map(|d| {
            let s = (start as usize).min(d.len());
            let e = s.saturating_add(len).min(d.len());
            d[s..e].to_vec()
        }))
    }
    /// The newest comment on a shared file (a time or other text that sorts later for newer
    /// ones), without an account. `Ok(None)` = no comments, or this reader/cloud can't tell.
    async fn newest_comment(&self, _ep: &Endpoint) -> Result<Option<String>, BackupError> { Ok(None) }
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
        // Tor not up yet: wait for it (up to 2 minutes) instead of failing every cloud call made
        // during start-up (they'd all come back as errors and be retried later anyway).
        for _ in 0..480 {
            let h = self.inner.read().unwrap().clone();
            if let Some(h) = h { return h.send(req, max_body).await; }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        Err(BackupError::msg("Tor is still starting"))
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

// ---- "anything new for me?" without the vault (phones' background check) ----

/// Key for the small "newest message" tag after a friend's entry. Derived one-way from the pair's
/// backup key: it reveals a counter, never a message.
pub fn notify_key(backup_key: &[u8; 32]) -> [u8; 32] { blake3::derive_key("anarchia 2026 backup entry notify", backup_key) }
/// The tag written after an entry: the newest message counter, then the newest one that mentions
/// them (0 = none), each masked with a fresh nonce. (Older apps read only the first number.)
pub fn entry_trailer(nkey: &[u8; 32], newest: u64, ping: u64) -> Vec<u8> {
    let mut nonce = [0u8; 16];
    OsRng.fill_bytes(&mut nonce);
    let h = blake3::keyed_hash(nkey, &nonce);
    let pad = u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap());
    let pad2 = u64::from_le_bytes(h.as_bytes()[8..16].try_into().unwrap());
    let mut out = postcard::to_allocvec(&(nonce, newest ^ pad)).unwrap_or_default();
    out.extend(postcard::to_allocvec(&(ping ^ pad2)).unwrap_or_default());
    out
}
/// Both numbers of the tag: (newest, newest that mentions me). The second is 0 from older apps.
pub fn read_trailer_full(nkey: &[u8; 32], entry: &[u8]) -> Option<(u64, u64)> {
    let (_, rest) = postcard::take_from_bytes::<([u8; 16], Vec<u8>)>(entry).ok()?;
    let ((nonce, masked), rest): (([u8; 16], u64), &[u8]) = postcard::take_from_bytes(rest).ok()?;
    let h = blake3::keyed_hash(nkey, &nonce);
    let pad = u64::from_le_bytes(h.as_bytes()[..8].try_into().ok()?);
    let pad2 = u64::from_le_bytes(h.as_bytes()[8..16].try_into().ok()?);
    let ping = postcard::from_bytes::<u64>(rest).map_or(0, |p| p ^ pad2);
    Some((masked ^ pad, ping))
}
/// Read that tag from a whole entry (`(tag, inner)` then the trailer). None = an older app wrote it.
pub fn read_trailer(nkey: &[u8; 32], entry: &[u8]) -> Option<u64> {
    let (_, rest) = postcard::take_from_bytes::<([u8; 16], Vec<u8>)>(entry).ok()?;
    let (nonce, masked): ([u8; 16], u64) = postcard::from_bytes(rest).ok()?;
    let pad = u64::from_le_bytes(blake3::keyed_hash(nkey, &nonce).as_bytes()[..8].try_into().ok()?);
    Some(masked ^ pad)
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
        /// Every file: ("owner/name", bytes).
        pub fn all_named(&self) -> Vec<(String, Vec<u8>)> { self.files.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect() }
        /// One owner's files: (name, bytes).
        pub fn files_of(&self, owner: &str) -> Vec<(String, Vec<u8>)> { let p = format!("{owner}/"); self.files.lock().unwrap().iter().filter_map(|(k, v)| k.strip_prefix(&p).map(|n| (n.to_string(), v.clone()))).collect() }
        /// How many comments a shared file (by its link) has right now.
        pub fn comments_on_file(&self, locator: &str) -> usize {
            let Some(path) = self.shared.lock().unwrap().get(locator).cloned() else { return 0 };
            self.comments.lock().unwrap().get(&path).map_or(0, |v| v.len())
        }
    }
    #[async_trait]
    impl BackupStore for MemStore {
        fn provider(&self) -> String { "mem".into() }
        async fn put(&self, name: &str, data: &[u8]) -> Result<(), BackupError> {
            // Same rule as the real providers (reaper-cloud): hex names only.
            if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(BackupError::msg("bad backup name")); }
            if *self.cloud.broken.lock().unwrap() { return Err(BackupError::msg("cloud is down")); }
            *self.cloud.puts.lock().unwrap() += 1;
            self.cloud.files.lock().unwrap().insert(format!("{}/{name}", self.owner), data.to_vec());
            Ok(())
        }
        async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, BackupError> {
            if *self.cloud.broken.lock().unwrap() { return Err(BackupError::msg("cloud is down")); }
            Ok(self.cloud.files.lock().unwrap().get(&format!("{}/{name}", self.owner)).cloned())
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
        async fn comments_on(&self, ep: &Endpoint, since: Option<&str>) -> Result<Vec<(String, String, String)>, BackupError> {
            let Some(path) = self.cloud.shared.lock().unwrap().get(&ep.locator).cloned() else { return Ok(vec![]) };
            // Ids are "c<n>" with a growing n: that's the "modified" time here.
            let v: Vec<(String, String, String)> = self.cloud.comments.lock().unwrap().get(&path).cloned().unwrap_or_default().into_iter()
                .map(|(id, t)| { let n: u64 = id.trim_start_matches('c').parse().unwrap_or(0); (id, t, format!("{n:020}")) })
                .filter(|c| since.map_or(true, |s| c.2.as_str() > s)).collect();
            Ok(v)
        }
        async fn comment_on(&self, ep: &Endpoint, text: &str) -> Result<(), BackupError> {
            if !self.cloud.commentable.lock().unwrap().contains(&ep.locator) { return Err(BackupError::msg("not commentable")); }
            let path = self.cloud.shared.lock().unwrap().get(&ep.locator).cloned().ok_or(BackupError::msg("no such file"))?;
            let mut n = self.cloud.comment_count.lock().unwrap();
            *n += 1;
            self.cloud.comments.lock().unwrap().entry(path).or_default().push((format!("c{n}"), text.to_string()));
            Ok(())
        }
        async fn wipe_all(&self, keep: &[&str]) -> Result<usize, BackupError> {
            let mine = format!("{}/", self.owner);
            let keep: Vec<String> = keep.iter().map(|k| format!("{mine}{k}")).collect();
            let mut files = self.cloud.files.lock().unwrap();
            let before = files.len();
            files.retain(|k, _| !k.starts_with(&mine) || keep.contains(k));
            let n = before - files.len();
            self.cloud.shared.lock().unwrap().retain(|_, v| !v.starts_with(&mine) || keep.contains(v));
            Ok(n)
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
        async fn newest_comment(&self, ep: &Endpoint) -> Result<Option<String>, BackupError> {
            let Some(path) = self.shared.lock().unwrap().get(&ep.locator).cloned() else { return Ok(None) };
            // Ids are "c<n>" with a growing n (see `comment_on`).
            Ok(self.comments.lock().unwrap().get(&path).and_then(|v| v.iter().map(|(id, _)| id.trim_start_matches('c').parse::<u64>().unwrap_or(0)).max()).map(|n| format!("{n:020}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailer_works_with_older_apps_both_ways() {
        let k = [7u8; 32];
        let mut entry = postcard::to_allocvec(&([1u8; 16], vec![9u8; 5])).unwrap();
        let base = entry.clone();
        entry.extend(entry_trailer(&k, 42, 40));
        assert_eq!(read_trailer(&k, &entry), Some(42), "an older app still reads the newest number");
        assert_eq!(read_trailer_full(&k, &entry), Some((42, 40)));
        // An older app's tag (one number): no mention.
        let mut old = base;
        let nonce = [3u8; 16];
        let pad = u64::from_le_bytes(blake3::keyed_hash(&k, &nonce).as_bytes()[..8].try_into().unwrap());
        old.extend(postcard::to_allocvec(&(nonce, 42u64 ^ pad)).unwrap());
        assert_eq!(read_trailer_full(&k, &old), Some((42, 0)));
    }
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
