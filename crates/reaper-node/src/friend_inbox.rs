//! Friend requests while I'm offline. With Google Drive linked, I keep a small "friend inbox" file
//! that anyone with the link may comment on, and my friend strings carry its link (signed by me).
//! Someone who can't reach me over Tor leaves their request as a comment there, encrypted to that
//! friend string's key (see reaper_core::friend::seal_cloud_request). My app reads the comments,
//! turns each into a normal friend request (same checks as one over Tor) and deletes them.
//! Accepting then goes over Tor as always. The P2P way is unchanged.
//!
//! Commenting on someone else's file needs Google's one-time grant for that file (the Picker); the
//! files I've picked are remembered so I'm not asked again (`picked_files`).
use crate::node::{now, Inner, Node, NodeError};
use crate::state::{Contact, FriendState};
use reaper_core::friend::{open_cloud_request, seal_cloud_request, Invite};
use reaper_core::identity::PublicId;
use reaper_core::mailbox::Endpoint;
use reaper_core::server::ServerId;
use reaper_core::session::Session;
use std::sync::Arc;

const INBOX_EVERY_SECS: u64 = 60;

/// A friend request waiting to get through (see `queue_friend_request`).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct QueuedRequest {
    pub id: PublicId,
    pub name: String,
    pub code: String,
    pub passphrase: Option<String>,
    /// Their cloud inbox, if their friend string has one.
    pub inbox: Option<Endpoint>,
    pub added: u64,
    /// Already left in their cloud (still retried over Tor, which also delivers their acceptance).
    pub left_in_cloud: bool,
}

impl Node {
    /// My friend inbox link (once Google Drive is linked and the file exists).
    pub fn friend_inbox(&self) -> Option<Endpoint> { self.inner.st().ext7.get("inbox_ep") }
    /// Did the test comment on my own inbox work? None = not checked yet; Some("") = works;
    /// Some(error) = Google said no.
    pub fn comment_check(&self) -> Option<String> {
        let st = self.inner.st();
        if !st.ext7.get::<bool>("comment_checked").unwrap_or(false) { return None; }
        Some(st.ext7.get::<String>("comment_check").unwrap_or_default())
    }
    /// The inbox link a friend string carries (if any; only when its owner signed it).
    pub fn friend_inbox_of(&self, friend_string: &str, passphrase: Option<&str>) -> Option<Endpoint> {
        Invite::decode(friend_string, passphrase, now()).ok()?.inbox
    }
    /// Leave a friend request in the code owner's cloud (they're offline). Needs Google Drive linked
    /// and Google's grant for their inbox file (the Picker; see `picked`).
    pub async fn request_via_cloud(&self, friend_string: &str, passphrase: Option<&str>) -> Result<PublicId, NodeError> {
        let i = &self.inner;
        let my_onion = i.transport.onion();
        if my_onion.is_empty() { return Err(NodeError::NotReady); }
        let t = now();
        // A request I already made (they were offline): the same one goes in their cloud. It was
        // made while their string was valid, so the string may have expired since.
        let saved: Option<(PublicId, reaper_core::session::Hello)> = Invite::decode(friend_string, passphrase, 0).ok().and_then(|inv| {
            let st = i.st();
            let waiting = st.contacts.get(&inv.id).map_or(false, |c| c.request == FriendState::Outgoing && !c.blocked);
            if waiting { st.ext7.get(&crate::node::hello_out_key_pub(&inv.id)).map(|h| (inv.id, h)) } else { None }
        });
        if let Some((id, hello)) = saved {
            let inv = Invite::decode(friend_string, passphrase, 0)?;
            if !i.comments_allowed() { return Ok(id); }
            let ep = inv.inbox.clone().ok_or(NodeError::other("this friend string has no cloud inbox: it only works while its owner is online"))?;
            let store = i.store.read().unwrap().clone().ok_or(NodeError::other("link Google Drive first (Settings > Cloud backups)"))?;
            store.comment_on(&ep, &seal_cloud_request(&inv, &hello)).await.map_err(|e| NodeError::other(e.to_string()))?;
            self.remember_pick(&ep.locator);
            return Ok(id);
        }
        let inv = Invite::decode(friend_string, passphrase, t)?;
        if inv.id == i.identity.public() { return Err(NodeError::SelfInvite); }
        match i.st().contacts.get(&inv.id) {
            Some(c) if c.blocked => return Err(NodeError::Blocked),
            Some(c) if c.request != FriendState::Removed => return Err(NodeError::AlreadyFriends),
            _ => {}
        }
        let username = i.st().profile.username.clone();
        let (hello, session) = Session::initiate(&inv, &i.identity, &my_onion, &username, t)?;
        // Cloud friend request = a comment on their inbox file, which would show MY account name there.
        // Skip it when the master comment switch is off; the hello still goes over Tor (P2P) below.
        if i.comments_allowed() {
            let ep = inv.inbox.clone().ok_or(NodeError::other("this friend string has no cloud inbox: it only works while its owner is online"))?;
            let store = i.store.read().unwrap().clone().ok_or(NodeError::other("link Google Drive first (Settings > Cloud backups)"))?;
            store.comment_on(&ep, &seal_cloud_request(&inv, &hello)).await.map_err(|e| NodeError::other(e.to_string()))?;
            self.remember_pick(&ep.locator);
        }
        let mut c = Contact::new(inv.id, inv.onion.clone(), &inv.username_hint, session, t);
        c.request = FriendState::Outgoing;
        // The hello also goes over P2P (resent until they answer), in case they don't read the comment.
        { let mut st = i.st(); st.contacts.insert(inv.id, c); st.ext7.set(&crate::node::hello_out_key_pub(&inv.id), &hello); }
        i.save();
        i.emit(crate::node::Event::FriendAdded(inv.id));
        // My name, then (I have a cloud) my picture, banner and pronouns: they arrive over Tor once
        // they're online, so they see who's asking before they accept.
        let _ = i.send_profile(inv.id);
        i.clone().show_profile_via_cloud(inv.id);
        Ok(inv.id)
    }
    /// A request that couldn't get through (they're offline): keep it. It's retried over Tor every
    /// minute, and left in their cloud as soon as that's possible (Google Drive linked and their
    /// file picked once), until we're friends or I remove it.
    pub fn queue_friend_request(&self, friend_string: &str, passphrase: Option<&str>) -> Result<(), NodeError> {
        let inv = Invite::decode(friend_string, passphrase, now())?;
        {
            let mut st = self.inner.st();
            let mut q: Vec<QueuedRequest> = st.ext7.get("queued_requests").unwrap_or_default();
            if !q.iter().any(|x| x.id == inv.id) {
                q.push(QueuedRequest { id: inv.id, name: inv.username_hint.clone(), code: friend_string.trim().to_string(), passphrase: passphrase.map(String::from), inbox: inv.inbox.clone(), added: now(), left_in_cloud: false });
            }
            st.ext7.set("queued_requests", &q);
        }
        self.inner.save();
        self.inner.emit(crate::node::Event::ContactUpdated(inv.id));
        Ok(())
    }
    /// Requests waiting to get through.
    pub fn queued_requests(&self) -> Vec<QueuedRequest> { self.inner.st().ext7.get("queued_requests").unwrap_or_default() }
    pub fn remove_queued_request(&self, id: PublicId) {
        { let mut st = self.inner.st(); let mut q: Vec<QueuedRequest> = st.ext7.get("queued_requests").unwrap_or_default(); q.retain(|x| x.id != id); st.ext7.set("queued_requests", &q); }
        self.inner.save();
        self.inner.emit(crate::node::Event::ContactUpdated(id));
    }

    /// Files I gave the app access to with Google's Picker (remembered, so I'm not asked again).
    pub fn picked(&self, locator: &str) -> bool { self.inner.st().ext7.get::<Vec<String>>("picked_files").unwrap_or_default().iter().any(|x| x == locator) }
    pub fn remember_pick(&self, locator: &str) {
        { let mut st = self.inner.st(); let mut v: Vec<String> = st.ext7.get("picked_files").unwrap_or_default(); if !v.iter().any(|x| x == locator) { v.push(locator.to_string()); if v.len() > 500 { v.remove(0); } } st.ext7.set("picked_files", &v); }
        self.inner.save();
    }
    /// Google said no (the grant was removed): ask again next time.
    pub fn forget_pick(&self, locator: &str) {
        { let mut st = self.inner.st(); let mut v: Vec<String> = st.ext7.get("picked_files").unwrap_or_default(); v.retain(|x| x != locator); st.ext7.set("picked_files", &v); }
        self.inner.save();
    }
}

impl Inner {
    /// Waiting friend requests: done once we're friends (or they answered); otherwise try Tor, and
    /// their cloud if I can comment there (Google Drive linked, their file picked before).
    pub(crate) async fn retry_queued_requests_pub(self: &Arc<Self>) { self.retry_queued_requests().await }
    async fn retry_queued_requests(self: &Arc<Self>) {
        let q: Vec<QueuedRequest> = {
            // Already out (or we're friends), maybe while an attempt is still waiting for their answer: done.
            let mut st = self.st();
            let q: Vec<QueuedRequest> = st.ext7.get("queued_requests").unwrap_or_default();
            let answered = |id: &PublicId| st.contacts.get(id).map_or(false, |c| c.request != FriendState::Removed) && !st.ext7.kv.contains_key(&crate::node::hello_out_key_pub(id));
            let left: Vec<QueuedRequest> = q.iter().filter(|r| !answered(&r.id)).cloned().collect();
            if left.len() != q.len() { st.ext7.set("queued_requests", &left); drop(st); self.save(); }
            left
        };
        // Each request on its own: someone who's online but slow to answer (a handshake can wait
        // up to 30 s, dialing over Tor longer) mustn't hold up the others. One attempt per request at a time.
        for mut r in q {
            if !self.queued_busy.lock().unwrap().insert(r.id) { continue; }
            let (me, node) = (self.clone(), Node { inner: self.clone() });
            tokio::spawn(async move {
                let pending = |me: &Arc<Inner>, id| me.st().contacts.get(&id).map_or(false, |c| c.request != FriendState::Removed);
                // It reached them (they answered), or we're friends: done. A request made while they
                // were offline is resent over Tor by `retry_unanswered_requests`; here it's also left
                // in their cloud when that's possible.
                let answered = |me: &Arc<Inner>, id| pending(me, id) && !me.st().ext7.kv.contains_key(&crate::node::hello_out_key_pub(&id));
                let mut done = answered(&me, r.id) || (!pending(&me, r.id) && node.add_friend(&r.code, r.passphrase.as_deref()).await.is_ok() && answered(&me, r.id));
                if !done {
                    let gdrive = me.store.read().unwrap().as_ref().map_or(false, |s| s.provider() == "gdrive" || s.provider() == "mem");
                    let can_cloud = !r.left_in_cloud && gdrive && r.inbox.as_ref().map_or(false, |ep| node.picked(&ep.locator));
                    if can_cloud && node.request_via_cloud(&r.code, r.passphrase.as_deref()).await.is_ok() { r.left_in_cloud = true; }
                    done = r.left_in_cloud && pending(&me, r.id);
                }
                {
                    // Update just this one (others may have been added or removed meanwhile).
                    let mut st = me.st();
                    let mut now_q: Vec<QueuedRequest> = st.ext7.get("queued_requests").unwrap_or_default();
                    if done { now_q.retain(|x| x.id != r.id); }
                    else if let Some(x) = now_q.iter_mut().find(|x| x.id == r.id) { x.left_in_cloud = r.left_in_cloud; }
                    st.ext7.set("queued_requests", &now_q);
                }
                me.save();
                me.queued_busy.lock().unwrap().remove(&r.id);
            });
        }
    }
    fn inbox_name(&self) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, b"reaper/friend-inbox");
        h.to_hex()[..32].to_string()
    }
    /// Make my inbox file once (Google Drive only: other clouds can't take comments), then read the
    /// requests left in it now and then.
    pub(crate) async fn friend_inbox_tick(self: &Arc<Self>, t: u64) {
        {
            let mut at = self.inbox_at.lock().unwrap();
            // Every 5 minutes, +1 per server I'm in (right away when I open a server: see set_viewing).
            let every = if self.fast() { 1 } else { INBOX_EVERY_SECS.max(crate::community::ping_check_secs(self.st().servers.iter().filter(|s| !s.left).count())) };
            if t.saturating_sub(*at) < every { return; }
            *at = t;
        }
        // (Requests waiting to get through are retried every minute from the maintenance loop.)
        let Some(store) = self.store.read().unwrap().clone() else { return };
        // Cloud backups switched off (master switch): nothing of mine goes to the cloud.
        if !self.st().settings.mailbox_enabled { return; }
        // Cloud comments switched off: don't share a commentable inbox or run the comment self-check.
        if !self.comments_allowed() { return; }
        if store.provider() != "gdrive" && store.provider() != "mem" { return; }
        let name = self.inbox_name();
        let have: Option<Endpoint> = self.st().ext7.get::<Endpoint>("inbox_ep");
        if have.is_none() {
            if store.put_text(&name, b"anarchia friend inbox").await.is_err() { return; }
            let Ok(ep) = store.share_commentable(&name).await else { return };
            self.st().ext7.set("inbox_ep", &ep);
            self.save();
            return;
        }
        // Once per run: make sure my shared files take comments (older ones were shared read-only),
        // and check it for real with a test comment on my own inbox (shown in Settings).
        if !self.comments_checked.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let me = self.identity.public();
            // (bulletin_name locks the state itself: collect the ids first, then let go of the lock)
            let ids: Vec<ServerId> = { let st = self.st(); st.servers.iter().filter(|s| !s.left && s.file.meta.owner == me && s.file.is_community()).map(|s| s.file.id()).collect() };
            let owned: Vec<String> = ids.iter().map(|id| self.bulletin_name(id)).collect();
            for b in owned { let _ = store.share_commentable(&b).await; }
            let result: Result<(), String> = async {
                let ep = store.share_commentable(&name).await.map_err(|e| e.to_string())?;
                store.comment_on(&ep, "anarchia comment check").await.map_err(|e| e.to_string())?;
                for (cid, text) in store.comments(&name).await.map_err(|e| e.to_string())? { if text == "anarchia comment check" { let _ = store.delete_comment(&name, &cid).await; } }
                Ok(())
            }.await;
            { let mut st = self.st(); st.ext7.set("comment_check", &result.as_ref().err().cloned().unwrap_or_default()); st.ext7.set("comment_checked", &true); }
            self.save();
        }
        let Ok(list) = store.comments(&name).await else { return };
        for (cid, text) in list {
            // A server ping left here for me (sealed to me).
            if self.take_ping_comment(&text) { let _ = store.delete_comment(&name, &cid).await; continue; }
            let opened = {
                let st = self.st();
                open_cloud_request(&text, |k| st.pending_invites.iter().find(|p| &p.invite.invite_x25519 == k && p.invite.expires_at >= t).map(|p| p.secret))
            };
            if let Some((_, hello)) = opened { let _ = self.take_hello(&hello); }
            let _ = store.delete_comment(&name, &cid).await;
        }
    }
}
