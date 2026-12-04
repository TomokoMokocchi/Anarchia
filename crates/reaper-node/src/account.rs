//! Account export / import: move an account to another device with a small file.
//!
//! What's in it: my identity key, profile name and settings, friends (their sessions and cloud
//! links), servers (their files, no history), my friend codes, my own cloud file address, and
//! whatever extra files the app adds (the Tor address key, so friend codes stay valid). Not in it: messages, pictures, banners (they come back over
//! P2P / the cloud), cloud sign-in tokens.
//!
//! Importing then pulls the rest back from the cloud BEFORE anything is published: my picture and
//! banner (a small encrypted profile file the export writes next to its key), and every server's
//! bulletin (channels, layout, members, messages, threads, pictures, deletions) for servers I host
//! and servers I joined. Until that's done nothing of mine is uploaded, so the stripped-down import
//! can never overwrite the live cloud copies. (`restore_pending` in the vault.)
//!
//! The file alone is useless. It's encrypted with a key made from BOTH the passphrase and a random
//! secret that only exists in my own cloud drive (in this app's private files, never shared). So
//! importing needs the passphrase AND signing in to that same cloud account. Each export makes a new
//! secret, so older export files stop working.
use crate::backup::BackupStore;
use crate::node::{now, Node, NodeError};
use crate::state::State;
use crate::transfer::TransferBundle;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};

const MAGIC: &[u8] = b"ANARCHIA-ACCOUNT1\n";
/// The secret half of the key, in my own cloud (a file in this app's private files). Cloud file
/// names are hex only (see reaper-cloud), so this is a fixed hex name.
pub const KEY_FILE: &str = "acc0e7c0a7e5ec7e7";
/// My picture and banner (not in the export file to keep it small), sealed with a key derived from
/// the export's key: in my cloud next to KEY_FILE.
pub const PROFILE_FILE: &str = "acc0e7f0f11e";
/// Set on an imported account until its servers were restored from the cloud.
pub(crate) const RESTORE_PENDING: &str = "restore_pending";

fn profile_key(k: &[u8; 32]) -> [u8; 32] { blake3::derive_key("anarchia 2026 account profile", k) }

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ExportHeader {
    /// Which cloud to sign in to when importing ("gdrive", "dropbox", ...).
    pub provider: String,
    /// The account's display name, for the import screen.
    pub name: String,
    pub created: u64,
    salt: [u8; 16],
    nonce: [u8; 24],
}

#[derive(Serialize, Deserialize)]
struct Payload { state: Vec<u8>, files: Vec<(String, Vec<u8>)> }

/// What else goes in the export file. My own profile (name, picture, banner, pronouns, About Me,
/// card) always does. Anything left out still comes back after importing (servers from their
/// bulletins, friends' profiles from the friends), except chat history: the cloud only holds
/// messages until they're delivered, so DMs and server chats come back only if they're in the file.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExportOptions {
    /// Direct-message history.
    pub dms: bool,
    /// Messages in servers' normal channels.
    pub server_chats: bool,
    /// Threads (their first posts and replies).
    pub threads: bool,
    /// Server members' pictures and cards (the local cache).
    pub server_pics: bool,
    /// Friends' pictures, banners and profile cards (font, name colour, ...), pronouns.
    pub friend_pics: bool,
}

/// What an import gives back: the account, plus the extra files (e.g. the Tor key) to put in place.
pub struct ImportedAccount { pub bundle: TransferBundle, pub files: Vec<(String, Vec<u8>)> }

fn key(pass: &str, salt: &[u8; 16], secret: &[u8]) -> [u8; 32] {
    let stretched = crate::state::derive(pass, salt);
    blake3::derive_key("anarchia 2026 account export", &[&stretched[..], secret].concat())
}

/// Read the header (which cloud, whose account) without the passphrase.
pub fn export_header(file: &[u8]) -> Option<ExportHeader> {
    let rest = file.strip_prefix(MAGIC)?;
    postcard::take_from_bytes::<ExportHeader>(rest).ok().map(|x| x.0)
}

impl Node {
    /// Make an account export file, protected by `passphrase` (the account's own or a new one).
    /// Needs a linked cloud: the secret half of the key goes there.
    pub async fn export_account(&self, passphrase: &str, files: Vec<(String, Vec<u8>)>) -> Result<Vec<u8>, NodeError> { self.export_account_with(passphrase, files, ExportOptions::default()).await }
    /// Same, choosing what else to include (see `ExportOptions`).
    pub async fn export_account_with(&self, passphrase: &str, mut files: Vec<(String, Vec<u8>)>, opts: ExportOptions) -> Result<Vec<u8>, NodeError> {
        if passphrase.chars().count() < 8 { return Err(NodeError::other("use a passphrase of at least 8 characters")); }
        let store = self.inner.store.read().unwrap().clone().ok_or(NodeError::other("link a cloud service first (Settings > Cloud backups): the export's key is kept there"))?;
        let (avatar, banner) = { let st = self.inner.st(); (st.profile.avatar.clone(), st.profile.banner.clone()) };
        let (raw, name) = {
            let mut st = self.inner.st().clone();
            // My own profile always comes along (picture and banner too).
            if !opts.dms { st.messages.clear(); }
            if !opts.friend_pics {
                for c in st.contacts.values_mut() { c.profile.avatar = None; c.profile.banner = None; }
                st.ext.cards.clear();
                st.ext7.kv.remove("fpronouns");
            }
            st.cloud = None; // sign in again on the new device (that's part of the protection)
            // Friend codes (permanent ones too) keep working: the Tor address moves with the account.
            for s in st.servers.iter_mut() {
                let forums: Vec<reaper_core::server::ChannelId> = s.file.channels().iter().filter(|c| reaper_core::server::is_thread_channel(&c.name)).map(|c| c.id).collect();
                let thread_ids: std::collections::HashSet<reaper_core::server::ChannelId> = s.file.messages.iter().filter(|m| forums.contains(&m.channel)).map(|m| reaper_core::server::thread_channel(&m.id)).collect();
                s.file.messages.retain(|m| {
                    let in_thread = forums.contains(&m.channel) || thread_ids.contains(&m.channel);
                    if in_thread { opts.threads } else { opts.server_chats }
                });
                if !opts.server_chats && !opts.threads { s.mentions.clear(); }
            }
            let name = st.profile.username.clone();
            let mut b = postcard::to_allocvec(&st).map_err(|e| NodeError::other(e.to_string()))?;
            b.extend(crate::state::encode_ext(&st).map_err(|e| NodeError::other(e.to_string()))?);
            (b, name)
        };
        // Server members' pictures and cards (the local cache), if asked.
        if opts.server_pics {
            let dir = self.inner.dir.join("cache").join("members");
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                if let (true, Ok(b)) = (p.is_file(), std::fs::read(&p)) { files.push((format!("cache/members/{}", e.file_name().to_string_lossy()), b)); }
            }
        }
        let mut secret = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut secret);
        store.put(KEY_FILE, &secret).await.map_err(|e| NodeError::other(format!("couldn't save the export's key in your cloud: {e}")))?;
        let (mut salt, mut nonce) = ([0u8; 16], [0u8; 24]);
        rand::rngs::OsRng.fill_bytes(&mut salt);
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let k = key(passphrase, &salt, &secret);
        // Picture + banner: in the cloud, not in the file.
        let pic = postcard::to_allocvec(&(avatar, banner)).map_err(|e| NodeError::other(e.to_string()))?;
        let sealed = crate::backup::seal_container(&profile_key(&k), &[pic]).ok_or(NodeError::other("your picture/banner are too big to save"))?;
        store.put(PROFILE_FILE, &sealed).await.map_err(|e| NodeError::other(format!("couldn't save your picture in your cloud: {e}")))?;
        let body = postcard::to_allocvec(&Payload { state: raw, files }).map_err(|e| NodeError::other(e.to_string()))?;
        let ct = XChaCha20Poly1305::new((&k).into()).encrypt(XNonce::from_slice(&nonce), body.as_ref()).map_err(|_| NodeError::other("encryption failed"))?;
        let header = ExportHeader { provider: store.provider(), name, created: now(), salt, nonce };
        let mut out = MAGIC.to_vec();
        out.extend(postcard::to_allocvec(&header).map_err(|e| NodeError::other(e.to_string()))?);
        out.extend(ct);
        Ok(out)
    }
}

/// Open an export: needs the passphrase and `store` signed in to the SAME cloud account it was made
/// with (the secret half of the key is read from there).
pub async fn read_account_export(file: &[u8], passphrase: &str, store: &dyn BackupStore) -> Result<ImportedAccount, NodeError> {
    let rest = file.strip_prefix(MAGIC).ok_or(NodeError::other("that's not an Anarchia account export"))?;
    let (h, ct): (ExportHeader, &[u8]) = postcard::take_from_bytes(rest).map_err(|_| NodeError::other("the export file is damaged"))?;
    if store.provider() != h.provider { return Err(NodeError::other(format!("this export was made with a different cloud ({}): sign in to that one", h.provider))); }
    let secret = match store.get(KEY_FILE).await {
        Ok(Some(s)) => s,
        Ok(None) => return Err(NodeError::other("this export's key isn't in the cloud account you signed in to: use the account the old device was linked to (and the newest export)")),
        Err(e) => return Err(NodeError::other(format!("couldn't read your cloud: {e}"))),
    };
    let k = key(passphrase, &h.salt, &secret);
    let body = XChaCha20Poly1305::new((&k).into()).decrypt(XNonce::from_slice(&h.nonce), ct)
        .map_err(|_| NodeError::other("wrong passphrase, or a different cloud account than the one this export was made with (or an older export)"))?;
    let p: Payload = postcard::from_bytes(&body).map_err(|_| NodeError::other("the export file is damaged"))?;
    let (mut st, rest): (State, &[u8]) = postcard::take_from_bytes(&p.state).map_err(|_| NodeError::other("the account data couldn't be read (different app versions?)"))?;
    crate::state::decode_ext(&mut st, rest);
    // My picture and banner, from the cloud.
    if let Ok(Some(sealed)) = store.get(PROFILE_FILE).await {
        if let Some(pic) = crate::backup::open_container(&profile_key(&k), &sealed).and_then(|v| v.into_iter().next()) {
            if let Ok((a, b)) = postcard::from_bytes::<(Option<Vec<u8>>, Option<Vec<u8>>)>(&pic) { st.profile.avatar = a; st.profile.banner = b; }
        }
    }
    // Servers come back from their bulletins once Tor is up; nothing is published before that.
    st.ext7.set(RESTORE_PENDING, &true);
    Ok(ImportedAccount { bundle: TransferBundle::from_state(st), files: p.files })
}

impl crate::node::Inner {
    pub(crate) fn restore_pending(&self) -> bool { self.st().ext7.get::<bool>(RESTORE_PENDING).unwrap_or(false) }
    /// Imported account: pull every server back from its bulletin (mine and the ones I joined),
    /// then let publishing resume and ask friends to send their profiles again. Retried every tick
    /// until it works (a cloud that can't be reached now isn't skipped).
    pub(crate) async fn restore_from_cloud(self: &std::sync::Arc<Self>) {
        if !self.restore_pending() || self.transport.onion().is_empty() { return; }
        let Some(reader) = self.cfg.backup_reader.clone() else { return };
        if self.restoring.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
        let me = self.identity.public();
        let todo: Vec<(reaper_core::server::ServerId, reaper_core::identity::PublicId, reaper_core::mailbox::Endpoint, [u8; 32])> = {
            let st = self.st();
            let done: Vec<reaper_core::server::ServerId> = st.ext7.get("restored").unwrap_or_default();
            st.servers.iter().filter(|s| !s.left && !done.contains(&s.file.id())).filter_map(|s| {
                let (ep, key, _) = st.ext.server_keys.get(&s.file.id())?.bulletin.clone()?;
                Some((s.file.id(), s.file.meta.owner, ep, key))
            }).collect()
        };
        let mut all_ok = true;
        for (id, owner, ep, key) in todo {
            match crate::community::pull_bulletin_head(&*reader, &ep, &key, id, owner).await {
                Ok(Some((b, extra, head_end))) => {
                    if owner != me { self.on_remote_meta_pub(id, b.meta); }
                    let imgs = extra.images.clone();
                    let at = b.at;
                    self.apply_bulletin_extra(id, at, extra).await;
                    if head_end != u64::MAX && !imgs.is_empty() { self.stream_bulletin_images(id, &ep, key, &imgs, head_end).await; }
                }
                Ok(None) => {} // no bulletin (yet): nothing to restore
                Err(e) => { tracing::warn!("restoring a server from the cloud: {e} (trying again)"); all_ok = false; continue; }
            }
            let mut st = self.st();
            let mut done: Vec<reaper_core::server::ServerId> = st.ext7.get("restored").unwrap_or_default();
            done.push(id);
            st.ext7.set("restored", &done);
        }
        if all_ok {
            let friends: Vec<reaper_core::identity::PublicId> = {
                let mut st = self.st();
                st.ext7.set(RESTORE_PENDING, &false);
                st.ext7.kv.remove("restored");
                st.contacts.values().filter(|c| c.accepted() && !c.blocked).map(|c| c.id).collect()
            };
            self.save();
            // Their pictures, banners and cards: their apps think I have them; ask again.
            for f in friends { let _ = self.send_durable(f, reaper_core::protocol::Payload::FriendAgain, None); }
            tracing::info!("account restored from the cloud");
        } else { self.save(); }
        self.restoring.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn key_file_name_is_a_valid_cloud_name() {
        assert!(super::KEY_FILE.len() <= 64 && super::KEY_FILE.bytes().all(|b| b.is_ascii_hexdigit()), "cloud file names must be hex");
    }
}
