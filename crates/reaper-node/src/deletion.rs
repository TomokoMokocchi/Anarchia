//! Deleting an identity for good, when it has cloud storage.
//!
//! The identity's cloud is wiped except its public profile file, which becomes "Deleted user"
//! (no picture, no bio) plus a note: when it was deleted and how long friends keep its messages.
//! Friends read profiles from that file anyway, so they pick it up whenever they next look,
//! even long after every device of the deleted identity is gone. When the period is over, each
//! friend wipes that person's DMs (and files) and hides their server messages.
//!
//! A Tor-only identity has no such file and nothing reaches friends after it's gone, so deleting
//! it is just deleting it from the device (the app does that; nothing here).
use crate::devices::{ProfileSnapshot, PROFILE_CLOUD_FILE};
use crate::node::{now, Event, Inner, Node};
use reaper_core::identity::{Profile, PublicId};
use reaper_core::protocol::Payload;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The name a deleted identity shows as.
pub const DELETED_NAME: &str = "Deleted user";
/// The longest a deleted identity can ask friends to keep its messages.
pub const MAX_KEEP_SECS: u64 = 30 * 86_400;

/// Rides as the SECOND item of the sealed profile file (older apps read only the first one, so
/// they just see "Deleted user").
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AccountDeleted { pub at: u64, pub keep_secs: u64 }

/// ext7: friend -> when their messages get wiped here.
const WIPE_AT: &str = "fdeleted";
/// ext7: people whose messages were wiped (their server messages stay hidden).
const WIPED: &str = "fwiped";

impl Node {
    /// Delete this identity everywhere: its cloud is wiped except a "Deleted user" profile telling
    /// friends to drop its messages after `keep_secs` (0 = at once). Needs cloud storage. The app
    /// deletes the local folder afterwards.
    pub async fn delete_identity_everywhere(&self, keep_secs: u64) -> Result<usize, String> {
        let i = &self.inner;
        let store = i.store.read().unwrap().clone().ok_or_else(|| "no cloud storage is linked".to_string())?;
        let keep_secs = keep_secs.min(MAX_KEEP_SECS);
        let t = now();
        let snap = ProfileSnapshot {
            profile: Profile { username: DELETED_NAME.into(), ..Default::default() },
            pronouns: String::new(),
            card: Default::default(),
            // Newer than anything this identity ever published, so it wins everywhere.
            at: { let st = i.st(); i.profile_at(&st).max(t) + 1 },
        };
        let first = postcard::to_allocvec(&snap).map_err(|e| e.to_string())?;
        let second = postcard::to_allocvec(&AccountDeleted { at: t, keep_secs }).map_err(|e| e.to_string())?;
        let sealed = crate::backup::seal_container(&i.pub_profile_key(), &[first, second]).ok_or_else(|| "couldn't seal the profile".to_string())?;
        store.put(PROFILE_CLOUD_FILE, &sealed).await.map_err(|e| format!("couldn't write the deleted profile: {e}"))?;
        // Friends connected right now: tell them to read it at once (the rest read it later).
        let ep = store.share(PROFILE_CLOUD_FILE).await.map_err(|e| format!("couldn't share the deleted profile: {e}"))?;
        let key = i.pub_profile_key();
        let online: Vec<PublicId> = { let st = i.st(); i.profile_targets_pub(&st) }.into_iter().filter(|id| i.conn_for(*id).is_some()).collect();
        for id in &online { let _ = i.send_durable(*id, Payload::ProfileCloud { ep: ep.clone(), key }, None); }
        if !online.is_empty() { tokio::time::sleep(std::time::Duration::from_secs(3)).await; }
        let n = store.wipe_all(&[PROFILE_CLOUD_FILE]).await.map_err(|e| format!("the profile is marked deleted, but wiping the rest of the cloud failed: {e}"))?;
        Ok(n)
    }
    /// Do I know where this friend's cloud profile is (so I'd see it if they delete their identity)?
    pub fn knows_friend_profile_cloud(&self, id: PublicId) -> bool {
        self.inner.st().ext7.get::<HashMap<PublicId, (reaper_core::mailbox::Endpoint, [u8; 32])>>("fprof_ep").unwrap_or_default().contains_key(&id)
    }
    /// Friends who deleted their identity and when their messages go (for showing it).
    pub fn deleted_friends(&self) -> HashMap<PublicId, u64> { self.inner.st().ext7.get(WIPE_AT).unwrap_or_default() }
}

impl Inner {
    /// A friend's profile file said they deleted their identity: plan the wipe (or do it now).
    pub(crate) fn friend_deleted(self: &Arc<Self>, id: PublicId, d: AccountDeleted) {
        let when = d.at.saturating_add(d.keep_secs.min(MAX_KEEP_SECS));
        {
            let mut st = self.st();
            if st.ext7.get::<HashSet<PublicId>>(WIPED).unwrap_or_default().contains(&id) { return; }
            let mut m: HashMap<PublicId, u64> = st.ext7.get(WIPE_AT).unwrap_or_default();
            if m.get(&id) == Some(&when) { return; }
            m.insert(id, when); st.ext7.set(WIPE_AT, &m);
        }
        self.save();
        self.emit(Event::ContactUpdated(id));
        self.sweep_deleted();
    }
    /// Wipe the messages of deleted friends whose period is over (runs every minute).
    pub(crate) fn sweep_deleted(self: &Arc<Self>) {
        let t = now();
        let due: Vec<PublicId> = { let st = self.st(); st.ext7.get::<HashMap<PublicId, u64>>(WIPE_AT).unwrap_or_default().into_iter().filter(|(_, w)| *w <= t).map(|(id, _)| id).collect() };
        for id in due { self.wipe_person(id); }
        // Nothing of theirs stays, however it got back.
        let stray = { let mut st = self.st(); let w: HashSet<PublicId> = st.ext7.get(WIPED).unwrap_or_default(); let n = st.messages.len(); if !w.is_empty() { st.messages.retain(|m| m.outgoing || !w.contains(&m.contact)); } n != st.messages.len() };
        if stray { self.save(); }
    }
    fn wipe_person(self: &Arc<Self>, id: PublicId) {
        let files: Vec<std::path::PathBuf> = {
            let mut st = self.st();
            // Their files I downloaded (never my own originals).
            let files = st.messages.iter().filter(|m| m.contact == id && !m.outgoing).flat_map(|m| m.attachments.iter().filter_map(|a| a.path.clone())).collect();
            st.messages.retain(|m| m.contact != id);
            for s in st.servers.iter_mut() { s.file.messages.retain(|m| m.author != id); }
            let mut m: HashMap<PublicId, u64> = st.ext7.get(WIPE_AT).unwrap_or_default();
            m.remove(&id); st.ext7.set(WIPE_AT, &m);
            let mut w: HashSet<PublicId> = st.ext7.get(WIPED).unwrap_or_default();
            w.insert(id); st.ext7.set(WIPED, &w);
            files
        };
        let downloads = self.st().settings.attachments_dir.clone();
        let cache = self.dir.join("cache").join("images");
        for f in files { if f.starts_with(&downloads) || f.starts_with(&cache) { let _ = std::fs::remove_file(f); } }
        self.save();
        tracing::info!("wiped the messages of a friend who deleted their identity");
        self.emit(Event::ContactUpdated(id));
        self.emit(Event::Message(id, [0; 16]));
        let servers: Vec<_> = self.st().servers.iter().map(|s| s.file.id()).collect();
        for s in servers { self.emit(Event::Server(s)); }
    }
    /// Server messages of wiped people stay hidden (other members may still sync them back).
    pub(crate) fn wiped_people(&self) -> HashSet<PublicId> { self.st().ext7.get(WIPED).unwrap_or_default() }
}
