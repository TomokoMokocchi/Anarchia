//! Offline delivery without anyone writing to anyone else's storage.
//!
//! Model ("outbox"): every user writes ONLY to their own cloud storage. For each
//! friend they keep a separate folder and share it READ-ONLY with that friend only.
//! To fetch offline messages you read the folder your friend shared with you,
//! which has synced to THEIR drive while they were online; you never need them
//! to be online, and they never get write access to anything of yours.
//!
//!  * `OwnStorage`   : my drive. Write/delete/share. Used for my outboxes.
//!  * `RemoteReader` : read-only view of a friend's outbox. No write method exists,
//!                     so the receive path physically can't modify anything.
//!  * Only `SealedMessage` (<= 64 KiB E2E ciphertext) can be published: attachments
//!    and profile images can't fit, so they never reach a provider.
//!  * Folder/object names are random-looking hex derived from the session.
//!  * Acks flow the other way through the receiver's own outbox (`Payload::Ack`);
//!    the sender prunes what has been acknowledged (plus a retention timeout).
use crate::protocol::Payload;
use crate::session::{frame_counter, Session};
use crate::{Error, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

pub const MAX_MAILBOX_MESSAGE: usize = 64 * 1024;
const LOOKAHEAD: u64 = 256;

pub struct SealedMessage(Vec<u8>);
impl SealedMessage {
    pub fn from_frame(frame: Vec<u8>) -> Result<Self> {
        if frame.len() > MAX_MAILBOX_MESSAGE { return Err(Error::TooLargeForMailbox(frame.len())); }
        Ok(Self(frame))
    }
    pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

/// How a friend finds my outbox for them. Sent inside an E2E message
/// (`Payload::Outbox`). For REST providers `locator` is the read-only share link;
/// for synced-folder providers it is the folder name that will appear in their
/// "shared with me" location.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Endpoint { pub provider: String, pub locator: String }

#[async_trait]
pub trait OwnStorage: Send + Sync {
    fn name(&self) -> &str;
    async fn put(&self, folder: &str, obj: &str, msg: &SealedMessage) -> Result<()>;
    async fn delete(&self, folder: &str, obj: &str) -> Result<()>;
    async fn list_own(&self, folder: &str) -> Result<Vec<String>>;
    /// Create (or fetch) a READ-ONLY, per-friend share of `folder`. REST providers
    /// create an unguessable view-only link; folder providers return the folder
    /// name and the user shares it as "Viewer" in their drive app.
    async fn share_read_only(&self, folder: &str) -> Result<Endpoint>;
    /// Revoke the share (e.g. when you remove/block the friend).
    async fn unshare(&self, folder: &str) -> Result<()>;
}

#[async_trait]
pub trait RemoteReader: Send + Sync {
    async fn list(&self, e: &Endpoint) -> Result<Vec<String>>;
    async fn get(&self, e: &Endpoint, obj: &str) -> Result<Vec<u8>>;
}

fn hexish(s: &str) -> Result<()> {
    if !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_hexdigit()) { Ok(()) } else { Err(Error::Crypto) }
}

// ---------------- sending ----------------

/// My outbox for ONE friend.
pub struct Outbox { pub folder: String, entries: BTreeMap<u64, u64> /* counter -> published_at */ }

impl Outbox {
    pub fn new(session: &Session) -> Self { Self { folder: session.outbox_id.clone(), entries: BTreeMap::new() } }

    pub async fn publish(&mut self, store: &dyn OwnStorage, s: &mut Session, p: &Payload, now: u64) -> Result<()> {
        let frame = s.seal_max(p, MAX_MAILBOX_MESSAGE)?; // too big => rejected before the ratchet moves
        let n = frame_counter(&frame).ok_or(Error::Crypto)?;
        store.put(&self.folder, &s.object_name(n, true), &SealedMessage::from_frame(frame)?).await?;
        self.entries.insert(n, now);
        Ok(())
    }

    /// Delete objects the friend acknowledged (`n < acked_up_to`) and anything older
    /// than `older_than` (retention). Returns how many were removed.
    pub async fn prune(&mut self, store: &dyn OwnStorage, s: &Session, acked_up_to: u64, older_than: Option<u64>) -> Result<usize> {
        let doomed: Vec<u64> = self.entries.iter().filter(|(n, t)| **n < acked_up_to || older_than.map_or(false, |c| **t < c)).map(|(n, _)| *n).collect();
        for n in &doomed {
            store.delete(&self.folder, &s.object_name(*n, true)).await.ok();
            self.entries.remove(n);
        }
        Ok(doomed.len())
    }
    pub fn pending(&self) -> usize { self.entries.len() }
}

// ---------------- receiving ----------------

/// Per-friend read position. Persist it with the contact.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct InboxCursor { next: u64, seen: BTreeSet<u64> }
impl InboxCursor {
    /// Everything below this counter has been received: send it as `Payload::Ack`.
    pub fn ack(&self) -> u64 { self.next }
}

/// Read new messages from a friend's shared outbox. Tolerates sync lag and
/// out-of-order arrival: gaps are retried on the next poll.
pub async fn poll(reader: &dyn RemoteReader, ep: &Endpoint, s: &mut Session, cur: &mut InboxCursor) -> Result<Vec<Payload>> {
    let listed: HashSet<String> = reader.list(ep).await?.into_iter().collect();
    let mut out = vec![];
    for n in cur.next..cur.next + LOOKAHEAD {
        if cur.seen.contains(&n) { continue; }
        let name = s.object_name(n, false);
        if !listed.contains(&name) { continue; }
        let Ok(bytes) = reader.get(ep, &name).await else { continue };
        if bytes.len() > MAX_MAILBOX_MESSAGE || frame_counter(&bytes) != Some(n) { continue; } // junk or mislabeled
        if let Ok(p) = s.open(&bytes) { cur.seen.insert(n); out.push(p); }
    }
    while cur.seen.remove(&cur.next) { cur.next += 1; }
    Ok(out)
}

// ---------------- synced-folder backend (works today) ----------------

/// Works with ANY provider that has a desktop sync client (Google Drive, OneDrive,
/// Dropbox, iCloud Drive, Syncthing, NAS...). `root` = a folder inside my synced drive.
/// Sharing is done by the user in their drive app (Viewer access); REST backends
/// automate that step and are needed on mobile.
pub struct FolderProvider { pub label: String, pub root: PathBuf }

#[async_trait]
impl OwnStorage for FolderProvider {
    fn name(&self) -> &str { &self.label }
    async fn put(&self, f: &str, o: &str, m: &SealedMessage) -> Result<()> {
        hexish(f)?; hexish(o)?;
        let d = self.root.join(f);
        std::fs::create_dir_all(&d)?;
        let tmp = d.join(format!("{o}.tmp"));
        std::fs::write(&tmp, m.as_bytes())?;
        std::fs::rename(tmp, d.join(format!("{o}.rpr")))?; // atomic: sync clients never upload half a file
        Ok(())
    }
    async fn delete(&self, f: &str, o: &str) -> Result<()> {
        hexish(f)?; hexish(o)?;
        std::fs::remove_file(self.root.join(f).join(format!("{o}.rpr")))?;
        Ok(())
    }
    async fn list_own(&self, f: &str) -> Result<Vec<String>> { list_dir(&self.root.join(checked(f)?)) }
    async fn share_read_only(&self, f: &str) -> Result<Endpoint> {
        hexish(f)?;
        std::fs::create_dir_all(self.root.join(f))?;
        Ok(Endpoint { provider: "folder".into(), locator: f.into() })
    }
    async fn unshare(&self, _f: &str) -> Result<()> { Ok(()) } // user removes the share in their drive app
}

/// Read side of the folder backend: `shared_root` is where friends' shared folders
/// show up on this machine ("Shared with me", a OneDrive shortcut folder, ...).
/// Note: no write methods exist on this type.
pub struct FolderReader { pub shared_root: PathBuf }

#[async_trait]
impl RemoteReader for FolderReader {
    async fn list(&self, e: &Endpoint) -> Result<Vec<String>> { list_dir(&self.shared_root.join(checked(&e.locator)?)) }
    async fn get(&self, e: &Endpoint, obj: &str) -> Result<Vec<u8>> {
        hexish(obj)?;
        let p = self.shared_root.join(checked(&e.locator)?).join(format!("{obj}.rpr"));
        if std::fs::metadata(&p)?.len() as usize > MAX_MAILBOX_MESSAGE { return Err(Error::TooLargeForMailbox(0)); }
        Ok(std::fs::read(p)?)
    }
}

fn checked(s: &str) -> Result<&str> { hexish(s)?; Ok(s) }
fn list_dir(d: &std::path::Path) -> Result<Vec<String>> {
    if !d.exists() { return Ok(vec![]); }
    let mut v: Vec<String> = std::fs::read_dir(d)?.filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".rpr")).map(String::from))
        .filter(|n| hexish(n).is_ok()).collect();
    v.sort();
    Ok(v)
}
