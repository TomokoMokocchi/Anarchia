//! My GIF library: GIFs I import to send in any chat. Each one is kept on this device and, when a
//! cloud account is linked, in my own cloud as base64 text (encrypted first, like everything else
//! there), plus one index file listing them. A new device, or an imported account, gets them back
//! from there.
use crate::node::{now, Inner, Node, NodeError};
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Biggest GIF I can import.
pub const MAX_GIF: usize = 8 * 1024 * 1024;
/// How many GIFs the library holds.
pub const MAX_GIFS: usize = 500;
const LIB: &str = "gifs";
const UPLOADED: &str = "gifs_up";
const DELETED: &str = "gifs_del";
const INDEX_DIRTY: &str = "gifs_dirty";
const GIF_EVERY_SECS: u64 = 15;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GifEntry {
    /// blake3 of the file.
    pub id: [u8; 32],
    pub name: String,
    pub size: u64,
    pub added: u64,
}

/// A GIF in my library, for the app.
#[derive(Clone, Debug)]
pub struct GifInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
    /// Where it is on this device (`None` while it's still coming from the cloud).
    pub path: Option<PathBuf>,
    /// Saved in my cloud.
    pub in_cloud: bool,
}

fn hex(id: &[u8; 32]) -> String { blake3::Hash::from(*id).to_hex().to_string() }

impl Node {
    /// Add a GIF to my library (kept on this device, and in my cloud when one is linked).
    pub fn import_gif(&self, name: &str, bytes: &[u8]) -> Result<String, NodeError> {
        if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) { return Err(NodeError::other("that isn't a GIF")); }
        if bytes.len() > MAX_GIF { return Err(NodeError::other(format!("that GIF is too big (the limit is {} MB)", MAX_GIF / 1024 / 1024))); }
        let id: [u8; 32] = *blake3::hash(bytes).as_bytes();
        let path = self.inner.gif_path(&id);
        if let Some(d) = path.parent() { std::fs::create_dir_all(d).map_err(|e| NodeError::other(e.to_string()))?; }
        std::fs::write(&path, bytes).map_err(|e| NodeError::other(e.to_string()))?;
        {
            let mut st = self.inner.st();
            let mut lib: Vec<GifEntry> = st.ext7.get(LIB).unwrap_or_default();
            if !lib.iter().any(|g| g.id == id) {
                if lib.len() >= MAX_GIFS { return Err(NodeError::other(format!("your GIF library is full ({MAX_GIFS}): remove some first"))); }
                let name: String = name.trim().chars().take(80).collect();
                lib.push(GifEntry { id, name: if name.is_empty() { "GIF".into() } else { name }, size: bytes.len() as u64, added: now() });
                st.ext7.set(LIB, &lib);
            }
            // Re-imported after a removal: don't delete it from the cloud.
            let mut del: Vec<[u8; 32]> = st.ext7.get(DELETED).unwrap_or_default();
            del.retain(|d| *d != id);
            st.ext7.set(DELETED, &del);
        }
        self.inner.save();
        Ok(hex(&id))
    }

    /// My GIFs, newest first.
    pub fn gifs(&self) -> Vec<GifInfo> {
        let (lib, up) = { let st = self.inner.st(); (st.ext7.get::<Vec<GifEntry>>(LIB).unwrap_or_default(), st.ext7.get::<Vec<[u8; 32]>>(UPLOADED).unwrap_or_default()) };
        // My device that writes the cloud saves them there (they reach it through my devices' sync).
        let writer = self.inner.is_cloud_writer();
        lib.iter().rev().map(|g| {
            let p = self.inner.gif_path(&g.id);
            GifInfo { id: hex(&g.id), name: g.name.clone(), size: g.size, path: p.is_file().then_some(p), in_cloud: up.contains(&g.id) || !writer }
        }).collect()
    }

    /// Take a GIF out of my library (and out of my cloud).
    pub fn remove_gif(&self, id: &str) {
        let Some(g) = self.inner.st().ext7.get::<Vec<GifEntry>>(LIB).unwrap_or_default().into_iter().find(|g| hex(&g.id) == id) else { return };
        {
            let mut st = self.inner.st();
            let mut lib: Vec<GifEntry> = st.ext7.get(LIB).unwrap_or_default();
            lib.retain(|x| x.id != g.id);
            st.ext7.set(LIB, &lib);
            let mut up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default();
            if up.contains(&g.id) {
                up.retain(|x| *x != g.id);
                let mut del: Vec<[u8; 32]> = st.ext7.get(DELETED).unwrap_or_default();
                if !del.contains(&g.id) { del.push(g.id); }
                st.ext7.set(DELETED, &del);
            }
            st.ext7.set(UPLOADED, &up);
            st.ext7.set(INDEX_DIRTY, &true);
        }
        let _ = std::fs::remove_file(self.inner.gif_path(&g.id));
        self.inner.save();
    }
}

impl Inner {
    pub(crate) fn gif_path(&self, id: &[u8; 32]) -> PathBuf { self.dir.join("gifs").join(format!("{}.gif", hex(id))) }
    fn gif_key(&self) -> [u8; 32] { blake3::derive_key("anarchia 2026 gif library", &self.st().identity_secret) }
    fn gif_cloud_name(&self, id: &[u8; 32]) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, &[b"reaper/gif/".as_slice(), id].concat());
        h.to_hex()[..32].to_string()
    }
    fn gif_index_name(&self) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, b"reaper/gif-index");
        h.to_hex()[..32].to_string()
    }
    /// Encrypt, then base64: what goes in the cloud file.
    fn gif_seal(&self, data: &[u8]) -> Option<Vec<u8>> {
        let mut nonce = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ct = XChaCha20Poly1305::new((&self.gif_key()).into()).encrypt(XNonce::from_slice(&nonce), data).ok()?;
        Some(base64::engine::general_purpose::STANDARD.encode([&nonce[..], &ct].concat()).into_bytes())
    }
    fn gif_open(&self, text: &[u8]) -> Option<Vec<u8>> {
        let raw = base64::engine::general_purpose::STANDARD.decode(String::from_utf8_lossy(text).trim()).ok()?;
        if raw.len() < 24 + 16 { return None; }
        XChaCha20Poly1305::new((&self.gif_key()).into()).decrypt(XNonce::from_slice(&raw[..24]), &raw[24..]).ok()
    }

    /// Keep my GIF library and my cloud in step: once per run fetch the index (a new device, or an
    /// imported account, gets its GIFs back), then upload new ones and delete removed ones.
    pub(crate) async fn gif_tick(self: &Arc<Self>, t: u64) {
        {
            let mut at = self.gif_at.lock().unwrap();
            if t.saturating_sub(*at) < if self.fast() { 1 } else { GIF_EVERY_SECS } { return; }
            *at = t;
        }
        if self.gif_busy.swap(true, Ordering::SeqCst) { return; }
        self.gif_sync().await;
        self.gif_busy.store(false, Ordering::SeqCst);
    }

    async fn gif_sync(self: &Arc<Self>) {
        let Some(store) = self.store.read().unwrap().clone() else { return };
        // Cloud backups switched off (master switch), or an imported account still restoring: hands off.
        let enabled = self.st().settings.mailbox_enabled; // (one lock at a time)
        if !enabled || self.restore_pending() { return; }
        let index = self.gif_index_name();
        if !self.gifs_pulled.load(Ordering::SeqCst) {
            let cloud: Vec<GifEntry> = match store.get(&index).await {
                Ok(Some(b)) => match self.gif_open(&b).and_then(|p| postcard::from_bytes(&p).ok()) { Some(v) => v, None => vec![] },
                Ok(None) => vec![],
                Err(_) => return, // try again later
            };
            let mut changed = false;
            for g in &cloud {
                let gone = self.st().ext7.get::<Vec<[u8; 32]>>(DELETED).unwrap_or_default().contains(&g.id);
                if gone { continue; }
                let path = self.gif_path(&g.id);
                if !path.is_file() {
                    let Ok(Some(text)) = store.get(&self.gif_cloud_name(&g.id)).await else { continue };
                    let Some(bytes) = self.gif_open(&text) else { continue };
                    if *blake3::hash(&bytes).as_bytes() != g.id { continue; }
                    if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
                    if std::fs::write(&path, &bytes).is_err() { continue; }
                }
                let mut st = self.st();
                let mut lib: Vec<GifEntry> = st.ext7.get(LIB).unwrap_or_default();
                if !lib.iter().any(|x| x.id == g.id) && lib.len() < MAX_GIFS { lib.push(g.clone()); st.ext7.set(LIB, &lib); changed = true; }
                let mut up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default();
                if !up.contains(&g.id) { up.push(g.id); st.ext7.set(UPLOADED, &up); }
            }
            // Anything here the cloud's index doesn't list: write the index again.
            let local: Vec<GifEntry> = self.st().ext7.get(LIB).unwrap_or_default();
            if local.iter().any(|l| !cloud.iter().any(|c| c.id == l.id)) || cloud.len() != local.len() { self.st().ext7.set(INDEX_DIRTY, &true); }
            {
                // Listed as uploaded but not in the cloud's index (an older device's list): upload again.
                let mut st = self.st();
                let mut up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default();
                up.retain(|id| cloud.iter().any(|c| c.id == *id));
                st.ext7.set(UPLOADED, &up);
            }
            if changed { self.emit(crate::node::Event::Transfer); } // (just wakes the app up)
            self.save();
            self.gifs_pulled.store(true, Ordering::SeqCst);
        }
        // Removed ones: out of the cloud.
        let del: Vec<[u8; 32]> = self.st().ext7.get(DELETED).unwrap_or_default();
        for id in del {
            if store.remove(&self.gif_cloud_name(&id)).await.is_ok() {
                let mut st = self.st();
                let mut d: Vec<[u8; 32]> = st.ext7.get(DELETED).unwrap_or_default();
                d.retain(|x| *x != id);
                st.ext7.set(DELETED, &d);
                st.ext7.set(INDEX_DIRTY, &true);
            }
        }
        // Only the newest `gifs_max` are kept in the cloud (the user's choice, 0 = none): older
        // ones that are up come out (they stay on this device).
        let max = self.cloud_sync_prefs().gifs_max as usize;
        let lib: Vec<GifEntry> = self.st().ext7.get(LIB).unwrap_or_default();
        let wanted: Vec<[u8; 32]> = lib.iter().rev().take(max).map(|g| g.id).collect();
        let extra: Vec<[u8; 32]> = { let st = self.st(); st.ext7.get::<Vec<[u8; 32]>>(UPLOADED).unwrap_or_default().into_iter().filter(|id| !wanted.contains(id)).collect() };
        for id in extra {
            if store.remove(&self.gif_cloud_name(&id)).await.is_ok() {
                let mut st = self.st();
                let mut up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default();
                up.retain(|x| *x != id);
                st.ext7.set(UPLOADED, &up);
                st.ext7.set(INDEX_DIRTY, &true);
            }
        }
        // New ones: up.
        let todo: Vec<GifEntry> = { let st = self.st(); let up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default(); st.ext7.get::<Vec<GifEntry>>(LIB).unwrap_or_default().into_iter().filter(|g| !up.contains(&g.id) && wanted.contains(&g.id)).collect() };
        for g in todo {
            let Ok(bytes) = std::fs::read(self.gif_path(&g.id)) else { continue };
            let Some(text) = self.gif_seal(&bytes) else { continue };
            if store.put_text(&self.gif_cloud_name(&g.id), &text).await.is_err() { break; }
            let mut st = self.st();
            // Still in the library (not removed while uploading)?
            if st.ext7.get::<Vec<GifEntry>>(LIB).unwrap_or_default().iter().any(|x| x.id == g.id) {
                let mut up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default();
                if !up.contains(&g.id) { up.push(g.id); }
                st.ext7.set(UPLOADED, &up);
                st.ext7.set(INDEX_DIRTY, &true);
            }
        }
        // The index: what's in the cloud.
        if self.st().ext7.get::<bool>(INDEX_DIRTY).unwrap_or(false) {
            let listed: Vec<GifEntry> = { let st = self.st(); let up: Vec<[u8; 32]> = st.ext7.get(UPLOADED).unwrap_or_default(); st.ext7.get::<Vec<GifEntry>>(LIB).unwrap_or_default().into_iter().filter(|g| up.contains(&g.id)).collect() };
            let Ok(plain) = postcard::to_allocvec(&listed) else { return };
            let Some(text) = self.gif_seal(&plain) else { return };
            if store.put_text(&index, &text).await.is_ok() { self.st().ext7.set(INDEX_DIRTY, &false); }
        }
        self.save();
    }
}

// ---------------- between my devices (see devices.rs) ----------------

impl Inner {
    /// My library as it is here.
    pub(crate) fn gif_entries(&self) -> Vec<GifEntry> { self.st().ext7.get(LIB).unwrap_or_default() }
    /// A GIF from my other device: its file is at `path` (already checked against the id).
    pub(crate) fn gif_add_local(&self, g: GifEntry) {
        {
            let mut st = self.st();
            let mut lib: Vec<GifEntry> = st.ext7.get(LIB).unwrap_or_default();
            if lib.iter().any(|x| x.id == g.id) || lib.len() >= MAX_GIFS { return; }
            lib.push(g);
            st.ext7.set(LIB, &lib);
        }
        self.save();
        self.emit(crate::node::Event::Transfer);
    }
    /// Removed on my other device.
    pub(crate) fn gif_remove_local(self: &Arc<Self>, id: &[u8; 32]) {
        let had = self.gif_entries().iter().any(|g| g.id == *id);
        if had { Node { inner: self.clone() }.remove_gif(&hex(id)); }
    }
}
