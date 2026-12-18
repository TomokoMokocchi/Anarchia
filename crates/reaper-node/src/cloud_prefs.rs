//! What this account keeps in its own cloud (the sign-in copy and the GIF library), the limits on
//! how often the app talks to the cloud, and "do it now" buttons for the Cloud screen.
//!
//! Always in the sign-in copy, whatever the switches say: my friends (with their names, pronouns
//! and bios) and my own profile (name, picture, banner, bio, pronouns, name colour and font).
use crate::node::{now, Inner, Node};
use crate::state::State;
use reaper_core::server;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const SYNC: &str = "cloud_sync";
const LIMITS: &str = "cloud_limits";

/// What goes in the cloud (on top of the bare minimum, which always does).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CloudSync {
    /// The servers I'm in (and their settings, roles, channels).
    pub servers: bool,
    /// Messages in servers' normal channels.
    pub server_messages: bool,
    /// Threads (their starters and replies).
    pub threads: bool,
    /// My direct messages with friends.
    pub dms: bool,
    /// Friends' profile pictures.
    pub friend_pics: bool,
    /// Friends' banners.
    pub friend_banners: bool,
    /// Friend codes I made that nobody used yet.
    pub invites: bool,
    /// How many of my GIFs (the newest first) are kept in the cloud. 0 = none.
    pub gifs_max: u32,
}
impl Default for CloudSync {
    fn default() -> Self { CloudSync { servers: true, server_messages: true, threads: true, dms: true, friend_pics: true, friend_banners: true, invites: true, gifs_max: crate::gifs::MAX_GIFS as u32 } }
}

/// The Cloud screen's manual buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudAction {
    /// The sign-in copy (if anything changed since the last one).
    UploadSignIn,
    /// The GIF library (new ones up, removed ones out).
    SyncGifs,
    /// My backups for friends (the messages waiting for them).
    UploadBackups,
    /// Friends' files: anything new for me?
    ReadFriends,
    /// Servers' host files and members' files.
    ReadServers,
}

impl Node {
    pub fn cloud_sync(&self) -> CloudSync { self.inner.st().ext7.get(SYNC).unwrap_or_default() }
    pub fn set_cloud_sync(&self, s: CloudSync) {
        let mut s = s;
        s.gifs_max = s.gifs_max.min(crate::gifs::MAX_GIFS as u32);
        self.inner.st().ext7.set(SYNC, &s);
        self.inner.save();
        // The copy and the GIFs follow at once.
        let i = self.inner.clone();
        tokio::spawn(async move { i.cloud_account_tick(now(), true).await; i.gif_now().await; });
    }
    /// Requests per minute to my own cloud account and for reading shared files (0 = no limit).
    /// The app hands them to the cloud code (they're kept here so they come back on every start).
    /// Not set yet: 120 a minute for my account, 240 for reading shared files (a sane ceiling; the
    /// Cloud screen can raise it or set "no limit", which is still capped to a few requests at once).
    pub fn cloud_limits(&self) -> (u32, u32) { self.inner.st().ext7.get(LIMITS).unwrap_or((120, 240)) }
    pub fn set_cloud_limits(&self, account: u32, public: u32) { self.inner.st().ext7.set(LIMITS, &(account, public)); self.inner.save(); }

    pub fn cloud_action(&self, a: CloudAction) {
        let i = self.inner.clone();
        tokio::spawn(async move {
            match a {
                CloudAction::UploadSignIn => i.cloud_account_tick(now(), true).await,
                CloudAction::SyncGifs => i.gif_now().await,
                CloudAction::UploadBackups => i.backup_everyone().await,
                CloudAction::ReadFriends => { i.poll_pass(None).await; }
                CloudAction::ReadServers => {
                    i.servers_rt.polled.lock().unwrap().clear();
                    i.poll_bulletins().await;
                    let ids: Vec<server::ServerId> = i.st().servers.iter().filter(|s| !s.left && s.file.is_community()).map(|s| s.file.id()).collect();
                    for id in ids { i.read_mailboxes(id).await; }
                }
            }
        });
    }
}

impl Inner {
    pub(crate) fn cloud_sync_prefs(&self) -> CloudSync { self.st().ext7.get(SYNC).unwrap_or_default() }
}

/// Take out of an account copy what the user chose not to keep in the cloud.
pub(crate) fn strip_for_cloud(st: &mut State, s: &CloudSync) {
    // Server history in the cloud: the newest 100 per channel (this device keeps all of it).
    for sv in st.servers.iter_mut() { sv.file.cloud_cut(); }
    if !s.dms { st.messages.clear(); }
    if !s.servers {
        let ids: Vec<server::ServerId> = st.servers.iter().map(|x| x.file.id()).collect();
        st.servers.clear();
        for id in ids { st.ext.server_keys.remove(&id); }
    } else if !s.server_messages || !s.threads {
        for sv in st.servers.iter_mut() {
            let threads: std::collections::HashSet<server::ChannelId> = sv.file.channels().iter().filter(|c| server::is_thread_channel(&c.name)).map(|c| c.id).collect();
            let keep_normal = s.server_messages;
            let keep_threads = s.threads;
            let f = sv.file.clone();
            sv.file.messages.retain(|m| {
                let in_thread = threads.contains(&m.channel) || f.thread_of(&m.channel).is_some();
                if in_thread { keep_threads } else { keep_normal }
            });
        }
    }
    if !s.friend_pics { for c in st.contacts.values_mut() { c.profile.avatar = None; } }
    if !s.friend_banners { for c in st.contacts.values_mut() { c.profile.banner = None; } }
    if !s.invites { st.pending_invites.clear(); }
}

impl Inner {
    /// The GIF library, now (outside the usual every-15-seconds pass).
    pub(crate) async fn gif_now(self: &Arc<Self>) {
        *self.gif_at.lock().unwrap() = 0;
        self.gif_tick(now()).await;
    }
}

/// The app's own settings that aren't in `Settings` (the desktop app's translation choices and such),
/// as it writes them, with when they changed. Kept in the account, so they come along to the copy in
/// my cloud, an account file and a new device.
const APP_PREFS: &str = "app_prefs";
impl Node {
    pub fn app_prefs(&self) -> Option<(u64, String)> { self.inner.st().ext7.get(APP_PREFS) }
    /// Returns when they changed (now, or earlier if they didn't).
    pub fn set_app_prefs(&self, prefs: &str) -> u64 {
        let at = {
            let mut st = self.inner.st();
            match st.ext7.get::<(u64, String)>(APP_PREFS) {
                Some((at, p)) if p == prefs => return at,
                _ => { let at = now(); st.ext7.set(APP_PREFS, &(at, prefs.to_string())); at }
            }
        };
        self.inner.save();
        at
    }
}
