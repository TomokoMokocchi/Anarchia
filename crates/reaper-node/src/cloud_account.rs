//! "Sign in with your cloud": a copy of the account, kept in my own cloud storage, that a new device
//! opens after signing in to that cloud (plus a passphrase of its own for this device's data file).
//!
//! - Opt-in (Settings > Cloud backups, or by creating the account with "Sign in with ...").
//! - The copy is encrypted with my account passphrase (stretched with Argon2) together with a
//!   secret kept next to it in the same cloud: opening it takes BOTH the cloud sign-in and the
//!   passphrase. The device keeps only the stretched key (in its encrypted data file) so it can
//!   update the copy without asking again; changing the passphrase re-keys it.
//! - A device that signs in this way joins as a NEW device of the account (see devices.rs), so it
//!   never forks another device's message chains, even from an older copy.
//! - Written by the device that writes the cloud, when the account changed (at most every 10 minutes).
use crate::backup::BackupStore;
use crate::node::{now, Inner, Node, NodeError};
use crate::state::State;
use crate::transfer::TransferBundle;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use std::sync::Arc;

/// The key for the copy (random, made once). Names are hex: cloud file names must be.
const KEY_FILE: &str = "acc0c10d0a5ec7";
/// The account copy.
const ACCOUNT_FILE: &str = "acc0c10d0aacc7";
const ON: &str = "cloud_signin";
/// Bumped with the format: a new key forces a fresh upload.
const DIGEST: &str = "cloud_signin_digest2";
const AT: &str = "cloud_signin_at";
/// The stretched passphrase key and its salt (this device's encrypted data file only).
const PASS_KEY: &str = "cloud_signin_pk";
const EVERY_SECS: u64 = 120;
/// Format: MAGIC || salt (16) || nonce (24) || ciphertext.
const MAGIC: &[u8] = b"ANCS2";

/// ext7: when the cloud copy was last checked; how often.
const CHECKED: &str = "cloud_signin_checked";
const CHECK_SECS: u64 = 1800;
/// The last uploaded copy and its key, kept in the data folder.
const BACKUP_COPY: &str = "cloud-signin.bak";
const BACKUP_KEY: &str = "cloud-signin.key";
/// Does this copy open with my passphrase (same salt) and this cloud secret?
fn copy_opens(blob: &[u8], stretched: &[u8; 32], salt: &[u8; 16], secret: &[u8]) -> bool {
    if secret.len() != 32 || blob.len() < MAGIC.len() + 16 + 24 + 16 || !blob.starts_with(MAGIC) { return false; }
    let rest = &blob[MAGIC.len()..];
    if &rest[..16] != &salt[..] { return false; }
    XChaCha20Poly1305::new((&copy_key(stretched, secret)).into()).decrypt(XNonce::from_slice(&rest[16..40]), &rest[40..]).is_ok()
}
fn copy_key(stretched: &[u8; 32], secret: &[u8]) -> [u8; 32] { blake3::derive_key("anarchia 2026 cloud sign-in v2", &[&stretched[..], secret].concat()) }

/// An account copy found in a cloud, still locked (it opens with the account passphrase).
pub struct CloudCopy { secret: Vec<u8>, data: Vec<u8> }

/// Look for an account copy in this cloud. `None`: there isn't one.
pub async fn fetch_cloud_account(store: &dyn BackupStore) -> Result<Option<CloudCopy>, NodeError> {
    let secret = match store.get(KEY_FILE).await { Ok(Some(s)) => s, Ok(None) => return Ok(None), Err(e) => return Err(NodeError::other(format!("couldn't read your cloud: {e}"))) };
    let data = match store.get(ACCOUNT_FILE).await { Ok(Some(d)) => d, Ok(None) => return Ok(None), Err(e) => return Err(NodeError::other(format!("couldn't read your cloud: {e}"))) };
    if !data.starts_with(MAGIC) {
        return Err(NodeError::other("the account copy in your cloud is from an older version without a passphrase: open Anarchia (updated) on your other device and turn \"Sign in with ... on new devices\" on again"));
    }
    Ok(Some(CloudCopy { secret, data }))
}
/// Open a copy with the account passphrase (the one used on the other device), as a new device.
pub fn open_cloud_account(copy: &CloudCopy, passphrase: &str) -> Result<TransferBundle, NodeError> {
    let d = &copy.data[MAGIC.len()..];
    if d.len() < 16 + 24 + 16 { return Err(NodeError::other("the account in your cloud is damaged")); }
    let stretched = crate::state::derive(passphrase, &d[..16]);
    let raw = XChaCha20Poly1305::new((&copy_key(&stretched, &copy.secret)).into()).decrypt(XNonce::from_slice(&d[16..40]), &d[40..])
        .map_err(|_| NodeError::other("wrong passphrase: use the one you type on your other device"))?;
    let (mut st, rest): (State, &[u8]) = postcard::take_from_bytes(&raw).map_err(|_| NodeError::other("the account in your cloud couldn't be read (different app versions?)"))?;
    crate::state::decode_ext(&mut st, rest);
    crate::devices::join_as_new_device(&mut st);
    Ok(TransferBundle::from_state(st))
}
/// Both steps at once (tests, tools).
pub async fn read_cloud_account(store: &dyn BackupStore, passphrase: &str) -> Result<Option<TransferBundle>, NodeError> {
    match fetch_cloud_account(store).await? { Some(c) => open_cloud_account(&c, passphrase).map(Some), None => Ok(None) }
}

impl Node {
    /// Is this account kept in my cloud for signing in on other devices?
    pub fn cloud_signin(&self) -> bool { self.inner.st().ext7.get::<bool>(ON).unwrap_or(false) }
    /// Turn signing in with my cloud on (needs this account's passphrase: the copy is locked with it)
    /// or off (the copy is deleted from the cloud).
    pub fn set_cloud_signin(&self, on: bool, passphrase: Option<&str>) -> Result<(), NodeError> {
        if on {
            let pass = passphrase.ok_or(NodeError::other("type your passphrase"))?;
            if !self.check_passphrase(pass) { return Err(NodeError::other("wrong passphrase")); }
            self.inner.set_cloud_pass_key(pass);
        }
        {
            let mut st = self.inner.st();
            st.ext7.set(ON, &on);
            st.ext7.kv.remove(DIGEST);
            st.ext7.kv.remove(AT);
            if !on { st.ext7.kv.remove(PASS_KEY); }
        }
        self.inner.save();
        let i = self.inner.clone();
        if on { tokio::spawn(async move { i.cloud_account_tick(0, true).await; }); }
        else if let Some(store) = self.inner.store.read().unwrap().clone() {
            tokio::spawn(async move { let _ = store.remove(ACCOUNT_FILE).await; let _ = store.remove(KEY_FILE).await; });
        }
        Ok(())
    }
    /// A device that just signed in with the cloud: keep the copy locked with the account
    /// passphrase that opened it (this device's own passphrase may be different).
    pub fn keep_cloud_signin(&self, account_passphrase: &str) {
        self.inner.set_cloud_pass_key(account_passphrase);
        { let mut st = self.inner.st(); st.ext7.set(ON, &true); }
        self.inner.save();
    }
    /// On, but turned on by a version without the passphrase lock: it needs the passphrase once.
    pub fn cloud_signin_needs_passphrase(&self) -> bool { let st = self.inner.st(); st.ext7.get::<bool>(ON).unwrap_or(false) && st.ext7.get::<([u8; 32], [u8; 16])>(PASS_KEY).is_none() }
    /// When the copy in my cloud was last updated (0 = not yet).
    pub fn cloud_signin_updated(&self) -> u64 { self.inner.st().ext7.get::<u64>(AT).unwrap_or(0) }
    /// Update the sign-in copy now (if anything changed). Only the device that writes it does.
    pub fn upload_cloud_signin_now(&self) -> bool {
        if !self.inner.is_cloud_writer() { return false; }
        let i = self.inner.clone();
        tokio::spawn(async move { i.cloud_account_tick(now(), true).await; });
        true
    }
}

impl Inner {
    /// Remember the stretched passphrase key (new salt) and make the next update re-lock the copy.
    pub(crate) fn set_cloud_pass_key(&self, pass: &str) {
        let mut salt = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        let k = crate::state::derive(pass, &salt);
        let mut st = self.st();
        st.ext7.set(PASS_KEY, &(k, salt));
        st.ext7.kv.remove(DIGEST);
    }
    /// The passphrase changed: re-lock the copy with the new one (if signing in with the cloud is on).
    pub(crate) fn cloud_passphrase_changed(&self, new: &str) {
        let has = self.st().ext7.get::<([u8; 32], [u8; 16])>(PASS_KEY).is_some();
        if has { self.set_cloud_pass_key(new); self.save(); }
    }
    /// Keep the copy in my cloud up to date (the device that writes the cloud does it).
    pub(crate) async fn cloud_account_tick(self: &Arc<Self>, t: u64, force: bool) {
        // (One lock at a time: a guard in the first part of an `||` lives through the rest.)
        let on = self.st().ext7.get::<bool>(ON).unwrap_or(false);
        if !on || self.restore_pending() || !self.is_cloud_writer() { return; }
        let last = self.st().ext7.get::<u64>(AT).unwrap_or(0);
        if !force && t.saturating_sub(last) < if self.fast() { 1 } else { EVERY_SECS } { return; }
        let Some(store) = self.store.read().unwrap().clone() else { return };
        if !self.st().settings.mailbox_enabled { return; }
        let _one = self.ca_busy.lock().await;
        let pk = self.st().ext7.get::<([u8; 32], [u8; 16])>(PASS_KEY);
        let Some((stretched, salt)) = pk else {
            // Turned on before copies were locked with the passphrase: take the old one down until
            // the passphrase is given (Settings asks).
            if !self.old_copy_removed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                if let Ok(Some(d)) = store.get(ACCOUNT_FILE).await { if !d.starts_with(MAGIC) { let _ = store.remove(ACCOUNT_FILE).await; } }
            }
            return;
        };
        // My own address in the copy's device list (a device signing in from it reaches me there).
        let _ = self.transport.enable_device_onion().await;
        crate::devices::ready_for_cloud_copy(self);
        let prefs = self.cloud_sync_prefs();
        let raw = {
            let mut st = self.st().clone();
            st.cloud = None;               // sign-ins stay on each device
            // Friend codes stay: the main address (and its key) comes along, so they keep working.
            st.outbox_ep = None;
            for c in st.contacts.values_mut() { c.backup = false; c.my_backup = None; c.backup_digest = None; c.backup_error = None; c.queue.clear(); }
            st.ext7.kv.remove(ON); st.ext7.kv.remove(DIGEST); st.ext7.kv.remove(AT); st.ext7.kv.remove(PASS_KEY); st.ext7.kv.remove(CHECKED);
            // Bookkeeping that changes by itself while the app just sits there (who's been synced
            // when, the last-read digest of friends' cloud files): left out, or every idle sync made
            // the copy "changed" and uploaded it again. A device restoring from the copy re-syncs anyway.
            for s in st.servers.iter_mut() { s.synced.clear(); }
            for c in st.contacts.values_mut() { c.their_digest = None; }
            st.ext7.kv.remove(crate::account::RESTORE_PENDING);
            crate::devices::strip_device_local(&mut st);
            // What the user chose to leave out (Cloud screen / Settings).
            crate::cloud_prefs::strip_for_cloud(&mut st, &prefs);
            st.ext7.set(crate::devices::MAIN_KEY_FILES, &self.main_key_files());
            let Ok(mut b) = postcard::to_allocvec(&st) else { return };
            let Ok(e) = crate::state::encode_ext(&st) else { return };
            b.extend(e);
            b
        };
        let digest = *blake3::hash(&raw).as_bytes();
        // Now and then (every 30 minutes): is the copy in the cloud still there and readable? If not
        // (deleted, damaged), put back the last good one kept on this device, or upload anew.
        let check_due = force || t.saturating_sub(self.st().ext7.get::<u64>(CHECKED).unwrap_or(0)) >= if self.fast() { 2 } else { CHECK_SECS };
        if check_due {
            self.st().ext7.set(CHECKED, &t);
            let ok = match (store.get(ACCOUNT_FILE).await, store.get(KEY_FILE).await) {
                (Ok(Some(blob)), Ok(Some(secret))) => copy_opens(&blob, &stretched, &salt, &secret),
                (Err(_), _) | (_, Err(_)) => true, // couldn't look: try again next time
                _ => false,
            };
            if !ok {
                tracing::warn!("cloud sign-in copy missing or damaged: putting it back");
                let bak = (std::fs::read(self.dir.join(BACKUP_COPY)), std::fs::read(self.dir.join(BACKUP_KEY)));
                let restored = match bak {
                    (Ok(blob), Ok(secret)) if copy_opens(&blob, &stretched, &salt, &secret) =>
                        store.put(KEY_FILE, &secret).await.is_ok() && store.put(ACCOUNT_FILE, &blob).await.is_ok(),
                    _ => false,
                };
                // No good copy here either: make a new one below.
                if !restored { self.st().ext7.kv.remove(DIGEST); }
            }
        }
        // Unchanged: nothing to upload (and no need to look again before the next interval).
        if self.st().ext7.get::<[u8; 32]>(DIGEST) == Some(digest) { self.st().ext7.set(AT, &now()); return; }
        // The key: made once, kept in the cloud next to the copy.
        let secret = match store.get(KEY_FILE).await {
            Ok(Some(s)) if s.len() == 32 => s,
            Ok(_) => {
                let mut s = [0u8; 32];
                rand::rngs::OsRng.fill_bytes(&mut s);
                if store.put(KEY_FILE, &s).await.is_err() { return; }
                s.to_vec()
            }
            Err(_) => return,
        };
        let mut nonce = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let Ok(ct) = XChaCha20Poly1305::new((&copy_key(&stretched, &secret)).into()).encrypt(XNonce::from_slice(&nonce), raw.as_ref()) else { return };
        let blob = [MAGIC, &salt[..], &nonce[..], &ct].concat();
        if store.put(ACCOUNT_FILE, &blob).await.is_err() { return; }
        // The last good copy, kept on this device too (put back if the cloud's is ever damaged).
        let _ = std::fs::write(self.dir.join(BACKUP_COPY), &blob);
        let _ = std::fs::write(self.dir.join(BACKUP_KEY), &secret);
        { let mut st = self.st(); st.ext7.set(DIGEST, &digest); st.ext7.set(AT, &now()); }
        self.save();
    }
}
