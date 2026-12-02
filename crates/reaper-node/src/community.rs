//! Community servers: no member limit, only the owner posts in normal channels, everyone else
//! talks in threads.
//!
//! Nobody syncs with everybody, and nobody connects to the owner (only moderators do, to hand in
//! their changes). Instead:
//!  * The owner's cloud bulletin carries the settings, bans, roles, the owner's and moderators'
//!    posts, the threads the owner knows and the member files it knows of.
//!  * Every member who shares their cloud with server members keeps a member file there: their own
//!    recent posts, their member entry, pings for people they couldn't reach, and the other member
//!    files they know of. Members read the bulletin and a batch of member files at launch and
//!    every few minutes; the links spread from file to file, so everyone finds everyone without
//!    anyone being a hub.
//!  * A thread is live only while it's open: opening it tells the people who wrote in it and the
//!    ones known to have it open (`ThreadPresence`); whoever has it open answers with who else does
//!    (`ThreadRoster`) and their copy, and new replies go straight to those people. At most
//!    `MAX_THREAD_LIVE` (30) are connected to a thread; the next one waits until someone closes it.
//!  * Banning is a list (in the bulletin and moderators' layouts): everyone refuses the banned
//!    person and their app removes the server. The key isn't rotated.
//!  * A ping (@name) goes straight to that person. If they can't be reached, it's sealed to them
//!    and put in my member file; they read it later if they check server members' clouds.
use crate::node::{now, Event, Inner, Node, NodeError};
use reaper_core::identity::PublicId;
use reaper_core::server::{self, BulletinExtra, ChannelId, MailboxFile, MailboxLink, Member, Packet, ServerId, ServerMsg, MAX_THREAD_LIVE};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// Someone counts as having a thread open this long after their last presence.
const LIVE_SECS: u64 = 75;
/// How often I repeat that I have a thread open.
const PRESENCE_SECS: u64 = 30;
/// Members the host's bulletin lists (their entries and member files): me, people with a role,
/// then the most recently active.
const BULLETIN_MEMBERS: usize = 100;
/// Replies per thread the owner's bulletin carries.
const BULLETIN_REPLIES: usize = 25;
/// Pings kept in my mailbox (and for how long).
const MAILBOX_KEEP: usize = 300;
const MAILBOX_DAYS: u64 = 14;
/// Member files read per check, and how often.
const MAILBOX_READS: usize = 64;
const FEED_READ_SECS: u64 = 300;
/// My own posts kept in my member file, and member-file links passed on.
const FEED_POSTS: usize = 200;
const FEED_LINKS: usize = 300;
/// Members a new member file's link is handed to.
const ANNOUNCE_TO: usize = 3;
const UPLOAD_EVERY_SECS: u64 = 60;
/// How often the host checks for notices on its bulletins (one small cloud call).
const NOTICES_EVERY_SECS: u64 = 60;
/// Longest comment I leave (a thread that doesn't fit goes in my file instead).
const NOTICE_MAX: usize = 2000;
/// Threads I list in my member file for members who have no cloud file.
const RELAY_KEEP: usize = 100;
/// Read-only looks into a full thread I hand out per minute before saying "busy".
const PEEKS_PER_MIN: usize = 6;
/// P2P fallback for announcements: connections at once while I'm looking at the channel / elsewhere.
const FANOUT_VIEWING: usize = 30;
const FANOUT_AWAY: usize = 3;

#[derive(Default)]
pub(crate) struct Threads {
    /// (server, thread) -> who has it open (and when they last said so).
    live: Mutex<HashMap<(ServerId, [u8; 16]), HashMap<PublicId, u64>>>,
    /// Threads I have open, and whether they turned me away (full).
    mine: Mutex<HashMap<(ServerId, [u8; 16]), MyThread>>,
    /// Owner: when each community's bulletin was last written.
    pub(crate) published: Mutex<HashMap<ServerId, (u64, u64)>>,
    /// Member: bulletin "at" last applied, per server (skip re-reading mailboxes when unchanged).
    applied: Mutex<HashMap<ServerId, u64>>,
    /// My member file needs writing again.
    dirty: Mutex<HashSet<ServerId>>,
    /// When I last read members' files, per server.
    feeds_read: Mutex<HashMap<ServerId, u64>>,
    /// Read-only looks I handed out lately (times), to say "busy" past `PEEKS_PER_MIN`.
    peeks: Mutex<Vec<u64>>,
    /// When I last wrote my member file, per server (at most once a minute).
    uploaded: Mutex<HashMap<ServerId, u64>>,
    /// My member file's link was handed to someone this run.
    announced: Mutex<HashSet<ServerId>>,
    /// Owner: when I last read the notices on each bulletin.
    notices_read: Mutex<HashMap<ServerId, u64>>,
    /// Host: P2P syncs running per community (paced).
    host_sync: Mutex<HashMap<ServerId, usize>>,
    /// Paced send-outs: connections open right now, per community.
    fanout_live: Mutex<HashMap<ServerId, usize>>,
    /// The channel on my screen (paces the P2P fallback).
    viewing: Mutex<Option<(ServerId, ChannelId)>>,
}
#[derive(Clone, Default)]
struct MyThread { last_presence: u64, admitted: bool, full: bool, peeked: bool }

/// How to lock a new thread.
#[derive(Clone, Debug)]
pub enum ThreadLockChoice { Key(String), Friends }

/// A thread's state for the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadLive { Closed, Connecting, Live(usize), Full }

fn hex16(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

impl Node {
    /// A community whose host keeps the bulletin on Google Drive, where I could leave an "I'm here"
    /// notice if I gave the app access to that file (Google's picker): the file's id. None = not
    /// applicable (or already done).
    pub fn notice_file(&self, id: ServerId) -> Option<String> {
        let st = self.inner.st();
        if st.ext6.notice_ok.contains(&id) || st.cloud.as_ref().map_or(true, |c| c.provider != "gdrive") { return None; }
        let s = st.servers.iter().find(|s| s.file.id() == id && !s.left && s.file.is_community())?;
        if s.file.meta.owner == self.inner.identity.public() { return None; }
        let (ep, _, _) = st.ext.server_keys.get(&id)?.bulletin.clone()?;
        (ep.provider == "gdrive").then_some(ep.locator)
    }
    /// The link (file id) of a server's cloud bulletin, if it has one.
    pub fn server_bulletin_locator(&self, id: ServerId) -> Option<String> { self.inner.st().ext.server_keys.get(&id)?.bulletin.as_ref().map(|b| b.0.locator.clone()) }
    /// The user picked the bulletin in Google's picker: leave my notice on it now.
    pub fn notice_granted(&self, id: ServerId) {
        self.inner.st().ext6.notice_ok.insert(id);
        self.inner.threads.announced.lock().unwrap().remove(&id);
        self.inner.save();
        self.inner.feed_dirty(id);
    }

    /// The UI says which server channel is on screen (None = something else).
    pub fn set_viewing(&self, v: Option<(ServerId, ChannelId)>) {
        let prev = std::mem::replace(&mut *self.inner.threads.viewing.lock().unwrap(), v);
        // The host opened their community: refresh its bulletin (at most every 30 s).
        if let Some((sid, _)) = v.filter(|x| prev.map(|p| p.0) != Some(x.0)) {
            let i = &self.inner;
            let mine = i.community_info_pub(sid).map_or(false, |(o, _)| o == i.identity.public());
            let recent = i.threads.published.lock().unwrap().get(&sid).map_or(false, |(_, at)| now().saturating_sub(*at) < 30);
            if mine && !recent {
                let i2 = i.clone();
                tokio::spawn(async move { let seq = i2.changed_seq(sid); if i2.publish_bulletin(sid).await.is_ok() { i2.threads.published.lock().unwrap().insert(sid, (seq, now())); } });
            }
        }
    }
    pub fn is_community(&self, id: ServerId) -> bool { self.inner.st().servers.iter().any(|s| s.file.id() == id && s.file.is_community()) }

    /// Make a community (needs a linked cloud account: its bulletin is how everyone gets updates).
    /// Starts with a read-only "announcements" channel and a "discussion" thread channel.
    pub fn create_community(&self, name: &str, icon: Option<Vec<u8>>) -> Result<ServerId, NodeError> {
        let title: String = name.trim().trim_start_matches(server::COMMUNITY_PREFIX).chars().take(60).collect();
        if title.is_empty() { return Err(NodeError::other("give the community a name")); }
        let id = self.create_server(&format!("{}{title}", server::COMMUNITY_PREFIX), icon)?;
        self.edit_server(id, |m| {
            m.channels[0].name = "announcements".into();
            m.channels.push(reaper_core::server::Channel { id: server::new_channel_id(), name: format!("{}discussion", server::THREAD_PREFIX) });
        })?;
        Ok(id)
    }

    /// Start a thread in a thread channel: `title` is its first line, `body` the opening post.
    pub fn start_thread(&self, id: ServerId, forum: ChannelId, title: &str, body: &str) -> Result<[u8; 16], NodeError> { self.start_thread_locked(id, forum, title, body, None) }
    /// Same, locked: `ThreadLockChoice::Key(passphrase)` or `Friends`.
    pub fn start_thread_locked(&self, id: ServerId, forum: ChannelId, title: &str, body: &str, lock: Option<ThreadLockChoice>) -> Result<[u8; 16], NodeError> {
        let title = title.trim();
        if title.is_empty() { return Err(NodeError::other("give the thread a title")); }
        let title: String = title.lines().next().unwrap_or("").to_string();
        let text = match &lock {
            None => if body.trim().is_empty() { title.to_string() } else { format!("{title}\n{}", body.trim()) },
            Some(ThreadLockChoice::Key(p)) => {
                if p.trim().chars().count() < 4 { return Err(NodeError::other("use a key of at least 4 characters")); }
                server::locked_starter(&title, body.trim(), p)
            }
            Some(ThreadLockChoice::Friends) => server::friends_starter(&title, body.trim()),
        };
        let mid = self.post(id, forum, &text)?;
        if let Some(ThreadLockChoice::Key(p)) = &lock {
            if let server::ThreadLock::Key { salt } = server::thread_lock(&text) { self.inner.st().ext6.thread_keys.insert(mid, server::thread_key(p, &salt)); self.inner.save(); }
        }
        self.open_thread(id, mid);
        Ok(mid)
    }
    /// The lock of a thread (by its starter id).
    pub fn thread_lock(&self, id: ServerId, thread: [u8; 16]) -> server::ThreadLock {
        self.inner.st().servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.messages.iter().find(|m| m.id == thread).map(|m| server::thread_lock(&m.body))).unwrap_or(server::ThreadLock::Open)
    }
    pub fn thread_unlocked(&self, thread: [u8; 16]) -> bool { self.inner.st().ext6.thread_keys.contains_key(&thread) }
    /// Try a key on a key-locked thread; remembered if it's right.
    pub fn unlock_thread(&self, id: ServerId, thread: [u8; 16], pass: &str) -> bool {
        let body = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.messages.iter().find(|m| m.id == thread).map(|m| m.body.clone())) };
        let Some(body) = body else { return false };
        let server::ThreadLock::Key { salt } = server::thread_lock(&body) else { return false };
        let key = server::thread_key(pass, &salt);
        if server::open_locked_starter(&body, &key).is_none() { return false; }
        self.inner.st().ext6.thread_keys.insert(thread, key);
        self.inner.save();
        self.inner.emit(Event::Server(id));
        true
    }
    /// Messages as they should be shown: key-locked ones decrypted (when I have the key), lock
    /// markers removed.
    pub(crate) fn readable(&self, id: ServerId, mut msgs: Vec<ServerMsg>) -> Vec<ServerMsg> {
        let st = self.inner.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return msgs };
        for m in msgs.iter_mut() {
            let lock = s.file.lock_of(m);
            if lock == server::ThreadLock::Open { continue; }
            let thread = if s.file.thread_of(&m.channel).is_some() { s.file.thread_of(&m.channel).map(|x| x.id) } else { Some(m.id) };
            let key = thread.and_then(|t| st.ext6.thread_keys.get(&t)).copied();
            if server::is_locked_reply(&m.body) {
                m.body = key.and_then(|k| server::open_locked_reply(&k, &m.body)).unwrap_or_else(|| "🔒 (encrypted: enter the thread's key to read it)".into());
            } else if thread == Some(m.id) {
                m.body = server::starter_text(&m.body, key.as_ref());
            }
        }
        msgs
    }

    /// Post in a channel or thread. Community: delivered to the owner, the people with the thread
    /// open, and anyone pinged; normal servers sync as usual.
    pub(crate) fn post(&self, id: ServerId, ch: ChannelId, body: &str) -> Result<[u8; 16], NodeError> {
        let i = &self.inner;
        let body = body.trim_end();
        if body.trim().is_empty() || body.len() > server::MAX_MSG { return Err(NodeError::BadMessage); }
        // A reply in a key-locked thread is encrypted with the thread's key.
        let locked = { let st = i.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.thread_of(&ch).map(|t| (t.id, server::thread_lock(&t.body)))) };
        let sealed;
        let body = match locked {
            Some((t, server::ThreadLock::Key { .. })) => {
                let key = i.st().ext6.thread_keys.get(&t).copied().ok_or(NodeError::other("enter the thread's key first"))?;
                sealed = server::seal_locked_reply(&key, body);
                if sealed.len() > server::MAX_MSG { return Err(NodeError::BadMessage); }
                sealed.as_str()
            }
            _ => body,
        };
        let m = {
            let mut st = i.st();
            let name = st.ext6.server_names.get(&id).cloned().unwrap_or_else(|| st.profile.username.clone());
            let s = st.servers.iter_mut().find(|s| s.file.id() == id && !s.left).ok_or(NodeError::other("no such server"))?;
            if !s.file.is_member(&i.identity.public()) { return Err(NodeError::other("you're not a member of this server")); }
            if !s.file.may_post(&i.identity.public(), &ch) { return Err(NodeError::other("only the owner posts here; start a thread instead")); }
            let m = ServerMsg::new(&i.identity, &name, ch, body, now());
            s.last_read.insert(ch, m.sent_at);
            if s.file.merge(vec![m.clone()]).is_empty() { return Err(NodeError::other("no such channel")); }
            m
        };
        i.save();
        i.touch_pub(id);
        i.emit(Event::Server(id));
        let community = self.is_community(id);
        let me = i.clone();
        if community { let m2 = m.clone(); tokio::spawn(async move { me.deliver(id, m2).await }); }
        else { tokio::spawn(async move { me.sync_server_pub(id).await }); }
        Ok(m.id)
    }

    /// I'm looking at this thread: connect to the people in it (up to 30).
    pub fn open_thread(&self, id: ServerId, thread: [u8; 16]) {
        let i = &self.inner;
        if !self.is_community(id) { return; }
        {
            let mut mine = i.threads.mine.lock().unwrap();
            if mine.contains_key(&(id, thread)) { return; }
            // In unless someone in it says it's full (nobody else in it = I'm in alone).
            mine.insert((id, thread), MyThread { last_presence: 0, admitted: true, full: false, peeked: false });
        }
        let me = i.clone();
        tokio::spawn(async move {
            // Cloud first: what the thread's people have in their member files (no connections),
            // then live (P2P) with whoever has it open right now.
            let authors: Vec<PublicId> = me.thread_msgs(id, thread).iter().map(|m| m.author).collect();
            if !authors.is_empty() { me.read_member_files(id, Some(authors)).await; }
            me.announce_thread(id, thread, true).await
        });
    }
    /// I closed the thread: tell the people in it, and stop getting its replies.
    pub fn close_thread(&self, id: ServerId, thread: [u8; 16]) {
        let i = &self.inner;
        if i.threads.mine.lock().unwrap().remove(&(id, thread)).is_none() { return; }
        let me = i.clone();
        tokio::spawn(async move { me.announce_thread(id, thread, false).await; me.threads.live.lock().unwrap().remove(&(id, thread)); });
    }
    pub fn thread_live(&self, id: ServerId, thread: [u8; 16]) -> ThreadLive {
        let i = &self.inner;
        let Some(t) = i.threads.mine.lock().unwrap().get(&(id, thread)).cloned() else { return ThreadLive::Closed };
        if t.full && !t.admitted { return ThreadLive::Full; }
        let n = i.live_in(id, thread).len() + 1;
        if t.admitted { ThreadLive::Live(n) } else { ThreadLive::Connecting }
    }
    /// The threads of a thread channel, newest activity first: (starter, replies, last activity).
    /// Friends-only threads are only listed for the starter and their friends.
    pub fn threads(&self, id: ServerId, forum: ChannelId) -> Vec<(ServerMsg, usize, u64)> {
        let v = self.threads_raw(id, forum);
        let me = self.my_id();
        let friends: std::collections::HashSet<PublicId> = { let st = self.inner.st(); st.contacts.iter().filter(|(_, c)| c.request == crate::state::FriendState::Accepted && !c.blocked).map(|(k, _)| *k).collect() };
        let v: Vec<_> = v.into_iter().filter(|(m, _, _)| server::thread_lock(&m.body) != server::ThreadLock::Friends || m.author == me || friends.contains(&m.author)).collect();
        let starters = self.readable(id, v.iter().map(|x| x.0.clone()).collect());
        v.into_iter().zip(starters).map(|((_, n, t), m)| (m, n, t)).collect()
    }
    fn threads_raw(&self, id: ServerId, forum: ChannelId) -> Vec<(ServerMsg, usize, u64)> {
        let st = self.inner.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return vec![] };
        let mut v: Vec<(ServerMsg, usize, u64)> = s.file.messages.iter().filter(|m| m.channel == forum).map(|m| {
            let tc = server::thread_channel(&m.id);
            let replies: Vec<&ServerMsg> = s.file.messages.iter().filter(|r| r.channel == tc).collect();
            let last = replies.iter().map(|r| r.sent_at).max().unwrap_or(m.sent_at);
            (m.clone(), replies.len(), last)
        }).collect();
        v.sort_by(|a, b| b.2.cmp(&a.2));
        v
    }

    /// If `ch` is a thread (not a real channel): the message that started it.
    pub fn thread_starter(&self, id: ServerId, ch: ChannelId) -> Option<ServerMsg> {
        let m = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id)?.file.thread_of(&ch).cloned()? };
        self.readable(id, vec![m]).pop()
    }
    /// May I post in this channel/thread? (Communities: only the owner in normal channels.)
    pub fn may_post(&self, id: ServerId, ch: ChannelId) -> bool {
        let me = self.my_id();
        self.inner.st().servers.iter().find(|s| s.file.id() == id).map_or(false, |s| s.file.may_post(&me, &ch))
    }

    /// Settings: read server members' ping mailboxes / keep one for them in my cloud.
    pub fn member_cloud_check(&self) -> bool { self.inner.st().ext5.check() }
    pub fn member_cloud_share(&self) -> bool { self.inner.st().ext5.share() }
    pub fn set_member_cloud(&self, check: bool, share: bool) {
        let gone: Vec<ServerId> = {
            let mut st = self.inner.st();
            st.ext5.member_cloud_check = Some(check);
            st.ext5.member_cloud_share = Some(share);
            if share { vec![] } else { st.ext5.my_mailbox.keys().copied().collect() }
        };
        self.inner.save();
        // Turned sharing off: delete the mailbox files (their links stop working).
        if !gone.is_empty() {
            let i = self.inner.clone();
            tokio::spawn(async move {
                let Some(store) = i.store.read().unwrap().clone() else { return };
                for id in gone { let _ = store.remove(&i.mailbox_name(&id)).await; i.st().ext5.my_mailbox.remove(&id); }
                i.save();
            });
        }
    }
}

impl Inner {
    pub(crate) fn community_info_pub(&self, id: ServerId) -> Option<(PublicId, Vec<Member>)> { self.community_info(id) }
    fn community_info(&self, id: ServerId) -> Option<(PublicId, Vec<Member>)> {
        let st = self.st();
        let s = st.servers.iter().find(|s| s.file.id() == id && !s.left && s.file.is_community())?;
        Some((s.file.meta.owner, s.file.members()))
    }
    pub(crate) fn live_in_pub(&self, id: ServerId, thread: [u8; 16]) -> Vec<PublicId> { self.live_in(id, thread) }
    fn live_in(&self, id: ServerId, thread: [u8; 16]) -> Vec<PublicId> {
        let t = now();
        let me = self.identity.public();
        self.threads.live.lock().unwrap().get(&(id, thread)).map(|m| m.iter().filter(|(p, at)| **p != me && t.saturating_sub(**at) < LIVE_SECS).map(|(p, _)| *p).collect()).unwrap_or_default()
    }
    /// The thread a message belongs to (a starter in a thread channel, or a reply in a thread).
    fn thread_key(&self, id: ServerId, m: &ServerMsg) -> Option<[u8; 16]> {
        let st = self.st();
        let s = st.servers.iter().find(|s| s.file.id() == id)?;
        if s.file.meta.channels.iter().any(|c| c.id == m.channel && server::is_thread_channel(&c.name)) { return Some(m.id); }
        s.file.thread_of(&m.channel).map(|x| x.id)
    }
    /// Everything I have of one thread: its starter and replies.
    fn thread_msgs(&self, id: ServerId, thread: [u8; 16]) -> Vec<ServerMsg> {
        let st = self.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return vec![] };
        let tc = server::thread_channel(&thread);
        s.file.messages.iter().filter(|m| m.id == thread || m.channel == tc).cloned().collect()
    }

    async fn push_to(self: &Arc<Self>, id: ServerId, who: &Member, pkt: Packet) -> bool {
        let frame = { let st = self.st(); match st.servers.iter().find(|s| s.file.id() == id) { Some(s) => s.file.seal(&pkt), None => return false } };
        if who.onion.is_empty() { return false; }
        self.push_frames(id, who, vec![frame]).await
    }

    /// Several packets on one stream.
    async fn push_many(self: &Arc<Self>, id: ServerId, who: &Member, pkts: Vec<Packet>) -> bool {
        let frames = { let st = self.st(); match st.servers.iter().find(|s| s.file.id() == id) { Some(s) => pkts.iter().map(|p| s.file.seal(p)).collect::<Vec<_>>(), None => return false } };
        if who.onion.is_empty() { return false; }
        self.push_frames(id, who, frames).await
    }
    /// Who I am and where my member file is (so people I talk to can reach me and read it).
    fn hello_packets(&self, id: ServerId, to: PublicId) -> Vec<Packet> {
        let st = self.st();
        let me = self.identity.public();
        let mut v = vec![];
        if let Some(t) = st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.ticket_of(&me).cloned()) { v.push(Packet::Tickets(vec![t])); }
        if let Some(l) = st.ext5.mailboxes.get(&id).and_then(|v| v.iter().find(|l| l.member == me).cloned()) { v.push(Packet::Mailbox(l)); }
        drop(st);
        if let Some(p) = self.pic_for(id, to) { v.push(Packet::Pic(p)); }
        if let Some(c) = self.card_for(id, to) { v.push(Packet::Card(c)); }
        v
    }

    /// Tell the thread's people that I opened / closed it: the ones known to have it open and
    /// (opening) the most recent people who wrote in it. Never the owner as such.
    async fn announce_thread(self: &Arc<Self>, id: ServerId, thread: [u8; 16], open: bool) {
        let Some((owner, members)) = self.community_info(id) else { return };
        let me = self.identity.public();
        if let Some(t) = self.threads.mine.lock().unwrap().get_mut(&(id, thread)) { t.last_presence = now(); }
        let mut who: Vec<PublicId> = self.live_in(id, thread);
        if open {
            let mut authors: Vec<(u64, PublicId)> = self.thread_msgs(id, thread).iter().map(|m| (m.sent_at, m.author)).collect();
            authors.sort_by(|a, b| b.0.cmp(&a.0));
            who.extend(authors.into_iter().map(|x| x.1));
        }
        let mut seen = HashSet::new();
        who.retain(|p| *p != me && seen.insert(*p));
        // The host is a last resort (thousands may be in the server): everyone else first.
        who.sort_by_key(|p| *p == owner);
        who.truncate(MAX_THREAD_LIVE + 1);
        for p in who {
            let Some(m) = members.iter().find(|m| m.id == p).cloned() else { continue };
            let i = self.clone();
            let mut pkts = if open { self.hello_packets(id, p) } else { vec![] };
            pkts.push(Packet::ThreadPresence { thread, open });
            tokio::spawn(async move { let _ = i.push_many(id, &m, pkts).await; });
        }
    }

    /// Someone opened / closed a thread I know.
    pub(crate) async fn on_thread_presence(self: &Arc<Self>, id: ServerId, from: PublicId, thread: [u8; 16], open: bool) {
        let Some((_, members)) = self.community_info(id) else { return };
        let me = self.identity.public();
        let t = now();
        if !open {
            if let Some(m) = self.threads.live.lock().unwrap().get_mut(&(id, thread)) { m.remove(&from); }
            self.emit(Event::Server(id));
            return;
        }
        // Only people who have the thread open (and were let in) answer.
        let i_have_it = self.threads.mine.lock().unwrap().get(&(id, thread)).map_or(false, |t| t.admitted);
        if !i_have_it { return; }
        let (full, list) = {
            let mut live = self.threads.live.lock().unwrap();
            let m = live.entry((id, thread)).or_default();
            m.retain(|_, at| t.saturating_sub(*at) < LIVE_SECS);
            let count = m.len() + if i_have_it { 1 } else { 0 };
            let known = m.contains_key(&from);
            if !known && count >= MAX_THREAD_LIVE { (true, vec![]) } else {
                m.insert(from, t);
                let mut l: Vec<PublicId> = m.keys().copied().filter(|p| *p != from).collect();
                if i_have_it { l.push(me); }
                (false, l)
            }
        };
        let Some(member) = members.iter().find(|m| m.id == from).cloned() else { return };
        let mut pkts = self.hello_packets(id, from);
        pkts.push(Packet::ThreadRoster { thread, open: list, full });
        let _ = self.push_many(id, &member, pkts).await;
        if !full {
            let msgs = self.thread_msgs(id, thread);
            for batch in msgs.chunks(150) { let _ = self.push_to(id, &member, Packet::Msgs(batch.to_vec())).await; }
        }
        self.emit(Event::Server(id));
    }

    /// Answer to my open: who's in the thread, or full.
    pub(crate) async fn on_thread_roster(self: &Arc<Self>, id: ServerId, from: PublicId, thread: [u8; 16], open: Vec<PublicId>, full: bool) {
        let me = self.identity.public();
        let newly: Vec<PublicId> = {
            let mut mine = self.threads.mine.lock().unwrap();
            let Some(t) = mine.get_mut(&(id, thread)) else { return };
            if full {
                if !t.admitted || mine_live_count(&self.threads, id, thread) == 0 { t.admitted = false; t.full = true; }
                // Full: ask this member for a read-only look at the last messages (once per open).
                let ask = t.full && !t.peeked;
                if ask { t.peeked = true; }
                drop(mine);
                self.emit(Event::Server(id));
                if ask { let i = self.clone(); tokio::spawn(async move { i.peek_thread(id, thread, from).await; }); }
                return;
            }
            t.admitted = true; t.full = false;
            let mut live = self.threads.live.lock().unwrap();
            let m = live.entry((id, thread)).or_default();
            let now_t = now();
            let mut fresh = vec![];
            for p in open.into_iter().chain(std::iter::once(from)).filter(|p| *p != me).take(MAX_THREAD_LIVE) {
                if m.insert(p, now_t).is_none() { fresh.push(p); }
            }
            fresh.retain(|p| *p != from);
            fresh
        };
        self.emit(Event::Server(id));
        // Say hello to the others in it too, so they send me their replies.
        let Some((_, members)) = self.community_info(id) else { return };
        for p in newly {
            let Some(m) = members.iter().find(|m| m.id == p).cloned() else { continue };
            let i = self.clone();
            let mut pkts = self.hello_packets(id, p);
            pkts.push(Packet::ThreadPresence { thread, open: true });
            tokio::spawn(async move { let _ = i.push_many(id, &m, pkts).await; });
        }
    }

    /// My picture changed: send it now to the people I'm connected to in threads I have open.
    pub(crate) async fn pic_to_thread_peers(self: &Arc<Self>, id: ServerId) {
        let Some((_, members)) = self.community_info(id) else { return };
        let threads: Vec<[u8; 16]> = self.threads.mine.lock().unwrap().keys().filter(|k| k.0 == id).map(|k| k.1).collect();
        let mut peers: Vec<PublicId> = threads.into_iter().flat_map(|t| self.live_in(id, t)).collect();
        peers.sort_by_key(|p| p.0); peers.dedup();
        for p in peers {
            let Some(m) = members.iter().find(|x| x.id == p).cloned() else { continue };
            let mut pkts = vec![];
            if let Some(pic) = self.pic_for(id, p) { pkts.push(Packet::Pic(pic)); }
            if let Some(c) = self.card_for(id, p) { pkts.push(Packet::Card(c)); }
            if pkts.is_empty() { continue; }
            let i = self.clone();
            tokio::spawn(async move { let _ = i.push_many(id, &m, pkts).await; });
        }
    }
    /// Ask `who` (in the thread) for its last messages, read-only. One short connection.
    async fn peek_thread(self: &Arc<Self>, id: ServerId, thread: [u8; 16], who: PublicId) {
        let Some((_, members)) = self.community_info(id) else { return };
        let Some(m) = members.iter().find(|x| x.id == who).cloned() else { return };
        let frames = { let st = self.st(); match st.servers.iter().find(|s| s.file.id() == id) { Some(s) => vec![s.file.seal(&Packet::ThreadPeek { thread }), s.file.seal(&Packet::Done)], None => return } };
        let _ = self.push_frames(id, &m, frames).await; // the answer is handled in `on_peek_reply`
    }
    /// Someone outside a full thread asks for a look. Busy (lots of asks, or I'm in a call): no.
    pub(crate) fn peek_answer(&self, id: ServerId, from: PublicId, thread: [u8; 16]) -> Packet {
        let busy = {
            let t = now();
            let mut p = self.threads.peeks.lock().unwrap();
            p.retain(|at| t.saturating_sub(*at) < 60);
            let busy = p.len() >= PEEKS_PER_MIN || self.voice_in_channel() || !self.threads.mine.lock().unwrap().get(&(id, thread)).map_or(false, |x| x.admitted);
            if !busy { p.push(t); }
            busy
        };
        if busy { return Packet::ThreadPeekReply { thread, msgs: vec![], busy: true }; }
        let st = self.st();
        let friends: std::collections::HashSet<PublicId> = st.contacts.iter().filter(|(_, c)| c.request == crate::state::FriendState::Accepted && !c.blocked).map(|(k, _)| *k).collect();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return Packet::ThreadPeekReply { thread, msgs: vec![], busy: true } };
        let Some(starter) = s.file.messages.iter().find(|m| m.id == thread).cloned() else { return Packet::ThreadPeekReply { thread, msgs: vec![], busy: true } };
        // A friends-only thread: only for my friends.
        if server::thread_lock(&starter.body) == server::ThreadLock::Friends && !friends.contains(&from) { return Packet::ThreadPeekReply { thread, msgs: vec![], busy: true }; }
        let tc = server::thread_channel(&thread);
        // Text only: messages that are just files are left out.
        let mut msgs: Vec<ServerMsg> = s.file.messages.iter().filter(|m| m.channel == tc && !server::ServerAtt::split(&m.body).0.trim().is_empty() && server::ServerAtt::split(&m.body).1.is_empty()).cloned().collect();
        if msgs.len() > server::PEEK_MSGS { msgs.drain(..msgs.len() - server::PEEK_MSGS); }
        msgs.insert(0, starter);
        Packet::ThreadPeekReply { thread, msgs, busy: false }
    }
    pub(crate) fn on_peek_reply(self: &Arc<Self>, id: ServerId, thread: [u8; 16], msgs: Vec<ServerMsg>, busy: bool) {
        if !self.threads.mine.lock().unwrap().contains_key(&(id, thread)) { return; }
        if busy {
            self.emit(Event::Notify { title: "Thread is full".into(), body: "The people in it are busy right now; try again later.".into(), ping: false });
            return;
        }
        let tc = server::thread_channel(&thread);
        let msgs: Vec<ServerMsg> = msgs.into_iter().filter(|m| m.id == thread || m.channel == tc).take(server::PEEK_MSGS + 1).collect();
        self.on_remote_msgs_pub(id, msgs);
    }
    /// My new thread can't go through a cloud file (I have none): send it to every member over
    /// P2P, paced like announcements (at most 20 connections at once while I'm looking at this
    /// server, 3 otherwise). Members who keep a cloud file list it in theirs, so it reaches the
    /// cloud from there.
    async fn relay_thread(self: &Arc<Self>, id: ServerId, starter: ServerMsg) {
        self.fan_out_pkt(id, None, Packet::RelayThread(starter)).await;
    }
    /// Someone with no cloud file asks me to list their new thread in my member file.
    pub(crate) fn on_relay_thread(self: &Arc<Self>, id: ServerId, from: PublicId, m: ServerMsg) {
        if m.author != from { return; }
        let ok = {
            let st = self.st();
            st.servers.iter().find(|s| s.file.id() == id).map_or(false, |s| s.file.is_community() && s.file.channels().iter().any(|c| c.id == m.channel && server::is_thread_channel(&c.name)) && !s.file.is_banned(&from) && server::thread_lock(&m.body) != server::ThreadLock::Friends)
        };
        if !ok { return; }
        let tid = m.id;
        self.on_remote_msgs_pub(id, vec![m]);
        // Only members who keep a cloud file list it there.
        if self.store.read().unwrap().is_none() || !self.st().ext5.share() { return; }
        {
            let mut st = self.st();
            let v = st.ext6.relayed.entry(id).or_default();
            if !v.contains(&tid) { v.push(tid); }
            if v.len() > RELAY_KEEP { let n = v.len() - RELAY_KEEP; v.drain(..n); }
        }
        self.save();
        self.feed_dirty(id);
    }
    /// A comment on the host's bulletin: "my member file is here (look at it now)". Only once the
    /// user gave the app access to that file (Google's picker). True if it went through.
    pub(crate) async fn post_notice(self: &Arc<Self>, id: ServerId) -> bool {
        let me = self.identity.public();
        let allowed = { let st = self.st(); st.ext6.drive_notices.unwrap_or(false) || st.ext6.notice_ok.contains(&id) };
        let Some(store) = self.store.read().unwrap().clone().filter(|_| allowed) else { return false };
        let target = {
            let st = self.st();
            let link = st.ext5.mailboxes.get(&id).and_then(|v| v.iter().find(|l| l.member == me).cloned());
            let ticket = st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.ticket_of(&me).cloned());
            let ep = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.0.clone()));
            let key = st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.key);
            ticket.zip(ep).zip(key).map(|((t, e), k)| (t, link, e, k))
        };
        let Some((ticket, link, ep, key)) = target else { return false };
        // How to reach me over Tor (my signed member entry) + my member file, for everyone who reads it.
        match store.comment_on(&ep, &server::notice_text(&key, &Packet::Joined { ticket, link })).await {
            Ok(()) => true,
            Err(e) => { tracing::info!("bulletin notice: {e} (handing it to members instead)"); false }
        }
    }
    /// A new thread itself as a comment on the host's bulletin (sealed with the server key, signed
    /// by me as every message is). False if it's too long for a comment or didn't go through.
    async fn post_thread_notice(self: &Arc<Self>, id: ServerId, m: &ServerMsg) -> bool {
        let Some(store) = self.store.read().unwrap().clone() else { return false };
        let target = { let st = self.st(); st.ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.0.clone())).zip(st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.key)) };
        let Some((ep, key)) = target else { return false };
        let text = server::notice_text(&key, &Packet::RelayThread(m.clone()));
        if text.len() > NOTICE_MAX { return false; }
        match store.comment_on(&ep, &text).await { Ok(()) => true, Err(e) => { tracing::info!("thread notice: {e}"); false } }
    }
    /// Server connections (all servers together) are at the overall maximum (30). Only then do
    /// friend connections give way.
    pub(crate) fn servers_busy(&self) -> bool {
        let hs: usize = self.threads.host_sync.lock().unwrap().values().sum();
        let fo: usize = self.threads.fanout_live.lock().unwrap().values().sum();
        hs + fo >= FANOUT_VIEWING
    }
    /// A friend I'm already connected to (as a friend): server traffic to them doesn't count
    /// against the server connection limit.
    fn counts_against_limit(&self, who: &PublicId) -> bool { self.conn_for(*who).is_none() }
    pub(crate) fn feed_dirty(&self, id: ServerId) { self.threads.dirty.lock().unwrap().insert(id); }

    /// A new post in a community: to the thread's live people and anyone pinged, and into my member
    /// file. Moderators' posts in normal channels also go to the owner (for the bulletin).
    pub(crate) async fn deliver(self: &Arc<Self>, id: ServerId, m: ServerMsg) {
        let Some((owner, members)) = self.community_info(id) else { return };
        let me = self.identity.public();
        let thread = self.thread_key(id, &m);
        let private = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map_or(false, |s| s.file.p2p_only(&m)) };
        if !private { self.feed_dirty(id); }
        // A new public thread from someone who connected to the host's file: write my member file
        // now (with the thread in it) and leave a notice on the host's bulletin pointing at it.
        let can_note = { let st = self.st(); st.ext6.notice_ok.contains(&id) || st.ext6.drive_notices.unwrap_or(false) };
        // A new public thread: through the cloud where I can (a comment on the host's file if I
        // connected it, my member file), AND to every member over P2P, paced (at most 30
        // connections at once while I'm looking at this server, 3 otherwise; the host last).
        if thread == Some(m.id) && !private {
            let i = self.clone();
            let m2 = m.clone();
            let has_file = self.store.read().unwrap().is_some() && self.st().ext5.share();
            tokio::spawn(async move {
                if can_note && owner != me && has_file {
                    if !i.post_thread_notice(id, &m2).await { if i.upload_mailbox(id).await.is_ok() { i.post_notice(id).await; } }
                }
                i.relay_thread(id, m2).await;
            });
        }
        // A friends-only thread's starter: straight to my friends in the server (P2P), nowhere else.
        if thread == Some(m.id) && server::thread_lock(&m.body) == server::ThreadLock::Friends {
            let friends: Vec<PublicId> = { let st = self.st(); st.contacts.iter().filter(|(_, c)| c.request == crate::state::FriendState::Accepted && !c.blocked).map(|(k, _)| *k).collect() };
            for f in members.iter().filter(|x| friends.contains(&x.id)).cloned() {
                let (i, m2) = (self.clone(), m.clone());
                tokio::spawn(async move { let _ = i.push_to(id, &f, Packet::Msgs(vec![m2])).await; });
            }
            return;
        }
        let mut to: Vec<PublicId> = vec![];
        match thread {
            Some(t) => to.extend(self.live_in(id, t)),
            None => {
                // A normal (announcement) channel: through the cloud, not to everyone.
                let i = self.clone();
                let m2 = m.clone();
                let host = members.iter().find(|x| x.id == owner).cloned();
                tokio::spawn(async move {
                    let cloud_ok = if owner == me {
                        // Host: the bulletin, now (not at the next minutely refresh).
                        let seq = i.changed_seq(id);
                        let r = i.publish_bulletin(id).await;
                        if r.is_ok() { i.threads.published.lock().unwrap().insert(id, (seq, now())); }
                        r.is_ok() && i.store.read().unwrap().is_some()
                    } else {
                        // Moderator: to the host (one connection), and my member file has it too.
                        let pushed = match host { Some(h) => i.push_to(id, &h, Packet::Msgs(vec![m2.clone()])).await, None => false };
                        pushed || (i.store.read().unwrap().is_some() && i.st().ext5.share())
                    };
                    // Only if the cloud really can't carry it: members one by one, paced.
                    if !cloud_ok { i.fan_out(id, m2.channel, vec![m2]).await; }
                });
            }
        }
        to.sort_by_key(|p| p.0); to.dedup();
        to.retain(|p| *p != me);
        // Pings: @name matches a member's name (or @everyone in a thread pings the people in it).
        let pinged: Vec<Member> = members.iter().filter(|x| x.id != me && !to.contains(&x.id) && crate::node::mentions_name_only(&m.body, &x.name)).take(20).cloned().collect();
        for p in to {
            let Some(mm) = members.iter().find(|x| x.id == p).cloned() else { continue };
            let (i, m2) = (self.clone(), m.clone());
            tokio::spawn(async move { let _ = i.push_to(id, &mm, Packet::Msgs(vec![m2])).await; });
        }
        // Pinged people get the thread starter too, so they can open it.
        let mut with_ctx = vec![m.clone()];
        if let Some(t) = thread { if t != m.id { if let Some(s) = self.thread_msgs(id, t).into_iter().find(|x| x.id == t) { with_ctx.insert(0, s); } } }
        for p in pinged {
            let (i, msgs) = (self.clone(), with_ctx.clone());
            tokio::spawn(async move {
                // (A ping in a locked thread never goes to a cloud mailbox.)
                if !i.push_to(id, &p, Packet::Msgs(msgs.clone())).await && !private { i.leave_in_mailbox(id, p.id, &msgs).await; }
            });
        }
    }

    /// Last resort for an announcement the cloud couldn't take: push it to every member over P2P,
    /// a few at a time with a pause between connections, so neither I nor anyone else gets swamped.
    /// At most `FANOUT_VIEWING` connections at once while I'm looking at that channel,
    /// `FANOUT_AWAY` while I'm elsewhere.
    pub(crate) async fn fan_out(self: &Arc<Self>, id: ServerId, ch: ChannelId, msgs: Vec<ServerMsg>) { self.fan_out_pkt(id, Some(ch), Packet::Msgs(msgs)).await }
    /// Same, any packet. `ch` = None: "looking" means looking at anything in this server.
    pub(crate) async fn fan_out_pkt(self: &Arc<Self>, id: ServerId, ch: Option<ChannelId>, pkt: Packet) { self.fan_out_with(id, ch, vec![pkt], false).await }
    /// I just joined: say hello (my member entry, picture, card) to the members listed in the host's
    /// bulletin, paced like everything else (the host last). Each one who hears it sends me what I
    /// don't have yet, and now knows I'm a member.
    pub(crate) async fn join_announce(self: &Arc<Self>, id: ServerId) { self.fan_out_with(id, None, vec![], true).await }
    async fn fan_out_with(self: &Arc<Self>, id: ServerId, ch: Option<ChannelId>, pkts: Vec<Packet>, hello: bool) {
        let Some((owner, members)) = self.community_info(id) else { return };
        let me = self.identity.public();
        let mut list: Vec<Member> = members.into_iter().filter(|m| m.id != me && !m.onion.is_empty()).collect();
        // The host last; except a hello when I join: my friends first (the host too, if a friend):
        // they know me, so they're the surest way in.
        let friends: HashSet<PublicId> = if hello { self.st().contacts.values().filter(|c| c.accepted() && !c.blocked).map(|c| c.id).collect() } else { HashSet::new() };
        list.sort_by_key(|m| { let f = friends.contains(&m.id); (!f, m.id == owner && !f) });
        let mut queue: std::collections::VecDeque<Member> = list.into_iter().collect();
        tracing::info!("sending to {} members directly (paced)", queue.len());
        let mut running = tokio::task::JoinSet::new();
        while !queue.is_empty() || !running.is_empty() {
            if self.stopping() { return; }
            let viewing = match (*self.threads.viewing.lock().unwrap(), ch) { (Some((s, c)), Some(want)) => s == id && c == want, (Some((s, _)), None) => s == id, _ => false };
            let limit = if viewing { FANOUT_VIEWING } else { FANOUT_AWAY };
            self.threads.fanout_live.lock().unwrap().insert(id, running.len());
            // Friends I'm already connected to don't take a slot.
            if let Some(pos) = queue.iter().position(|m| !self.counts_against_limit(&m.id)) {
                let m = queue.remove(pos).unwrap();
                let (i, p) = (self.clone(), self.fan_pkts(id, m.id, &pkts, hello));
                tokio::spawn(async move { let _ = i.push_many(id, &m, p).await; });
                continue;
            }
            if running.len() < limit {
                if let Some(m) = queue.pop_front() {
                    let (i, p) = (self.clone(), self.fan_pkts(id, m.id, &pkts, hello));
                    running.spawn(async move { let _ = i.push_many(id, &m, p).await; });
                    // Lazy: a short pause between new connections.
                    tokio::time::sleep(std::time::Duration::from_millis(if viewing { 150 } else { 1000 })).await;
                    continue;
                }
            }
            if running.join_next().await.is_none() { tokio::time::sleep(std::time::Duration::from_millis(200)).await; }
        }
        self.threads.fanout_live.lock().unwrap().remove(&id);
    }

    /// Say hello in a server to a friend who's in it (they get my member entry and send me what
    /// I'm missing; from then on we keep each other synced, see `community_tick`).
    pub(crate) async fn hello_friend(self: &Arc<Self>, id: ServerId, f: PublicId) {
        let m = {
            let st = self.st();
            let Some(c) = st.contacts.get(&f).filter(|c| c.accepted() && !c.blocked && !c.onion.is_empty()) else { return };
            let file_entry = st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.member(&f));
            file_entry.unwrap_or(server::Member { id: f, name: c.display_name(), onion: c.onion.clone() })
        };
        for attempt in 0..5u64 {
            if self.stopping() { return; }
            let mut pkts = self.hello_packets(id, f);
            pkts.push(Packet::Done);
            if self.push_many(id, &m, pkts).await { return; }
            tokio::time::sleep(std::time::Duration::from_secs(if self.fast() { 1 } else { 20 * (attempt + 1) })).await;
        }
    }

    fn fan_pkts(&self, id: ServerId, to: PublicId, pkts: &[Packet], hello: bool) -> Vec<Packet> {
        let mut v = if hello { self.hello_packets(id, to) } else { vec![] };
        v.extend(pkts.iter().cloned());
        if hello { v.push(Packet::Done); }
        v
    }

    // ---------- ping mailboxes ----------
    fn mailbox_name(&self, id: &ServerId) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, &[b"reaper/member-mailbox/".as_slice(), id].concat());
        h.to_hex()[..32].to_string()
    }
    /// Couldn't reach someone I pinged: seal it to them and put it in my mailbox (if I share one).
    async fn leave_in_mailbox(self: &Arc<Self>, id: ServerId, to: PublicId, msgs: &[ServerMsg]) {
        if !self.st().ext5.share() { return; }
        let Some(entry) = MailboxFile::seal_for(&to, &id, msgs) else { return };
        let t = now();
        {
            let mut st = self.st();
            let e = st.ext5.my_mailbox.entry(id).or_insert((None, vec![]));
            e.1.push((t, entry));
            e.1.retain(|(at, _)| t.saturating_sub(*at) < MAILBOX_DAYS * 86_400);
            if e.1.len() > MAILBOX_KEEP { let n = e.1.len() - MAILBOX_KEEP; e.1.drain(..n); }
        }
        self.save();
        let _ = self.upload_mailbox(id).await;
    }
    async fn upload_mailbox(self: &Arc<Self>, id: ServerId) -> Result<(), NodeError> {
        if self.restore_pending() { return Err(NodeError::other("restoring the account from the cloud first")); }
        let store = self.store.read().unwrap().clone().ok_or(crate::backup::BackupError::NotLinked)?;
        let me = self.identity.public();
        let (data, have_ep, owner, members, moderator) = {
            let st = self.st();
            let s = st.servers.iter().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?;
            let (ep, entries) = st.ext5.my_mailbox.get(&id).cloned().unwrap_or((None, vec![]));
            let mut posts: Vec<ServerMsg> = s.file.messages.iter().filter(|m| m.author == me && !s.file.p2p_only(m)).cloned().collect();
            if posts.len() > FEED_POSTS { posts.drain(..posts.len() - FEED_POSTS); }
            // Thread starters of threads I replied in, so readers can place my replies.
            let mut starters: Vec<ServerMsg> = posts.iter().filter_map(|m| s.file.thread_of(&m.channel).cloned()).filter(|x| x.author != me).collect();
            // Threads I list for members who have no cloud file.
            let relayed = st.ext6.relayed.get(&id).cloned().unwrap_or_default();
            let extra: Vec<ServerMsg> = s.file.messages.iter().filter(|m| relayed.contains(&m.id) && !s.file.p2p_only(m) && !starters.iter().any(|x| x.id == m.id)).cloned().collect();
            starters.extend(extra);
            let mut links: Vec<MailboxLink> = st.ext5.mailboxes.get(&id).cloned().unwrap_or_default();
            links.retain(|l| !s.file.is_banned(&l.member));
            if links.len() > FEED_LINKS { links.drain(..links.len() - FEED_LINKS); }
            let layout = s.file.layout.clone().filter(|_| s.file.perms_of(&me) != 0);
            let mut f = MailboxFile { server: id, entries, posts: starters.into_iter().chain(posts).collect(), ticket: s.file.ticket_of(&me).cloned(), links, layout, pic: None };
            // (No profile picture here: members' pictures only travel P2P.)
            f.pic = None;
            (f.seal(&s.file.key), ep.is_some(), s.file.meta.owner, s.file.members(), s.file.perms_of(&me) != 0)
        };
        let name = self.mailbox_name(&id);
        store.put(&name, &data).await?;
        if !have_ep {
            let ep = store.share(&name).await?;
            self.st().ext5.my_mailbox.entry(id).or_insert((None, vec![])).0 = Some(ep.clone());
            self.save();
            // Known to me (so it's passed on in my hellos and my member file). Moderators also give
            // it to the owner, who lists it in the bulletin.
            let link = MailboxLink::new(&self.identity, id, ep);
            self.add_mailbox_link(id, link.clone());
            if moderator && owner != me { if let Some(o) = members.iter().find(|m| m.id == owner).cloned() { let _ = self.push_to(id, &o, Packet::Mailbox(link)).await; } }
        }
        // Nobody can write into anyone else's cloud, so a new member file has to be pointed at
        // once: hand its link to a few random members who are online. They list it in their own
        // files, and from there it spreads to everyone (the owner's bulletin included). Repeated
        // on later uploads until someone took it.
        if !self.threads.announced.lock().unwrap().contains(&id) {
            let link = self.st().ext5.mailboxes.get(&id).and_then(|v| v.iter().find(|l| l.member == me).cloned());
            // Cloud first: a comment on the owner's bulletin (no connection to anyone).
            // (Off by default: commenting on someone else's file needs Google's full-Drive
            // permission, which needs Google's app verification. Members hand the link over P2P.)
            if owner != me && self.post_notice(id).await { self.threads.announced.lock().unwrap().insert(id); return Ok(()); }
            if let Some(link) = link {
                use rand::seq::SliceRandom;
                let mut pool: Vec<_> = members.into_iter().filter(|m| m.id != me && !m.onion.is_empty()).collect();
                pool.shuffle(&mut rand::rngs::OsRng);
                pool.sort_by_key(|m| m.id == owner); // the host only if nobody else answers
                let mut took = 0;
                for m in pool.into_iter().take(12) {
                    let mut pkts = self.hello_packets(id, m.id);
                    if !pkts.iter().any(|p| matches!(p, Packet::Mailbox(_))) { pkts.push(Packet::Mailbox(link.clone())); }
                    pkts.push(Packet::Done);
                    if self.push_many(id, &m, pkts).await { took += 1; if took >= ANNOUNCE_TO { break; } }
                }
                if took > 0 { self.threads.announced.lock().unwrap().insert(id); }
            }
        }
        Ok(())
    }
    pub(crate) fn add_mailbox_link(&self, id: ServerId, link: MailboxLink) {
        if link.server != id || !link.verify() { return; }
        let mut st = self.st();
        let v = st.ext5.mailboxes.entry(id).or_default();
        if v.iter().any(|l| *l == link) { return; }
        v.retain(|l| l.member != link.member);
        v.push(link);
        if v.len() > 5000 { let n = v.len() - 5000; v.drain(..n); }
        drop(st);
        if self.st().ext5.my_mailbox.get(&id).map_or(false, |m| m.0.is_some()) { self.feed_dirty(id); }
        self.save();
        self.touch_pub(id);
    }

    /// What the owner's bulletin carries for a community (`st` = the state, already locked).
    pub(crate) fn bulletin_extra_of(&self, st: &crate::state::State, id: ServerId) -> BulletinExtra {
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return BulletinExtra::default() };
        if !s.file.is_community() { return BulletinExtra::default(); }
        let chans = s.file.channels();
        let forums: Vec<ChannelId> = chans.iter().filter(|c| server::is_thread_channel(&c.name)).map(|c| c.id).collect();
        let starters: Vec<&ServerMsg> = s.file.messages.iter().filter(|m| forums.contains(&m.channel) && !s.file.p2p_only(m)).collect();
        let mut msgs: Vec<ServerMsg> = s.file.messages.iter().filter(|m| chans.iter().any(|c| c.id == m.channel) && !s.file.p2p_only(m)).cloned().collect();
        for st_m in starters {
            let tc = server::thread_channel(&st_m.id);
            let replies: Vec<&ServerMsg> = s.file.messages.iter().filter(|m| m.channel == tc).collect();
            let open: Vec<&&ServerMsg> = replies.iter().filter(|m| !s.file.p2p_only(m)).collect();
            msgs.extend(open.iter().rev().take(BULLETIN_REPLIES).rev().map(|m| (**m).clone()));
        }
        // Up to BULLETIN_MEMBERS members: me, people with a role, then the most recently active.
        let layout = s.file.layout();
        let mut last: HashMap<PublicId, u64> = HashMap::new();
        for m in &s.file.messages { let e = last.entry(m.author).or_insert(0); *e = (*e).max(m.sent_at); }
        let mut ranked: Vec<&server::MemberTicket> = s.file.tickets.iter().filter(|t| !t.left && !s.file.is_banned(&t.member.id)).collect();
        ranked.sort_by_key(|t| {
            let pinned = t.member.id == s.file.meta.owner || !layout.roles_of(&t.member.id).is_empty();
            (std::cmp::Reverse(pinned), std::cmp::Reverse(last.get(&t.member.id).copied().unwrap_or(t.joined_at)))
        });
        ranked.truncate(BULLETIN_MEMBERS);
        let listed: HashSet<PublicId> = ranked.iter().map(|t| t.member.id).collect();
        let tickets: Vec<server::MemberTicket> = ranked.into_iter().cloned().collect();
        let mut mailboxes = st.ext5.mailboxes.get(&id).cloned().unwrap_or_default();
        mailboxes.retain(|l| listed.contains(&l.member));
        BulletinExtra { tickets, msgs, mailboxes, layout: s.file.layout.clone(), images: vec![], pics: vec![], deletes: vec![], cards: vec![] }
    }

    /// Member: apply a community bulletin's extras, and read the members' mailboxes (when it changed).
    pub(crate) async fn apply_bulletin_extra(self: &Arc<Self>, id: ServerId, at: u64, extra: BulletinExtra) {
        if !extra.tickets.is_empty() {
            let changed = { let mut st = self.st(); st.servers.iter_mut().find(|s| s.file.id() == id).map_or(false, |s| s.file.merge_tickets(extra.tickets)) };
            if changed { self.save(); self.emit(Event::Server(id)); }
        }
        let host = self.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.meta.owner);
        for p in extra.pics.into_iter().filter(|p| Some(p.member) == host) { if self.take_member_pic(p) { self.emit(Event::Server(id)); } }
        for c in extra.cards.into_iter().filter(|c| Some(c.member) == host) { if self.take_member_card(c) { self.emit(Event::Server(id)); } }
        if let Some(l) = extra.layout { self.on_remote_layout(id, l); }
        for (mid, who, sig) in extra.deletes { self.apply_delete(id, mid, who, &sig); }
        // The bulletin is the host's own copy of the announcement channels: host messages there that
        // it no longer has were deleted (before deletions were recorded). Only ones older than the
        // bulletin, so a post that just came over P2P isn't dropped by an older bulletin.
        {
            let listed: HashSet<[u8; 16]> = extra.msgs.iter().map(|m| m.id).collect();
            let removed = {
                let mut st = self.st();
                st.servers.iter_mut().find(|s| s.file.id() == id).map_or(false, |s| {
                    let host = s.file.meta.owner;
                    let normal: HashSet<ChannelId> = s.file.channels().iter().filter(|c| !server::is_thread_channel(&c.name) && !server::is_voice_channel(&c.name)).map(|c| c.id).collect();
                    let n = s.file.messages.len();
                    s.file.messages.retain(|m| !(m.author == host && normal.contains(&m.channel) && m.sent_at + 30 < at && !listed.contains(&m.id)));
                    n != s.file.messages.len()
                })
            };
            if removed { self.save(); self.emit(Event::Server(id)); }
        }
        if !extra.msgs.is_empty() { self.on_host_msgs(id, extra.msgs); }
        if !extra.images.is_empty() { self.take_bulletin_images(id, extra.images); }
        for l in extra.mailboxes { self.add_mailbox_link(id, l); }
        let first = { let mut a = self.threads.applied.lock().unwrap(); let prev = a.insert(id, at); prev != Some(at) };
        if first { self.read_mailboxes(id).await; }
    }
    /// Owner: take the notices members left on my bulletin (their member-file links), then delete
    /// them (that also stops showing their Google names on it).
    async fn read_notices(self: &Arc<Self>, id: ServerId) {
        let Some(store) = self.store.read().unwrap().clone() else { return };
        let Some(key) = self.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.key) else { return };
        let Some(ep) = self.st().ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.0.clone())) else { return };
        let name = self.bulletin_name(&id);
        let since_key = format!("notice_since:{}", hex16(&id));
        let since: Option<String> = self.st().ext7.get(&since_key);
        let Ok(list) = store.comments_on(&ep, since.as_deref()).await else { return };
        let ids_key = format!("notice_ids:{}", hex16(&id));
        let mut kept: HashMap<PublicId, String> = self.st().ext7.get(&ids_key).unwrap_or_default();
        let mut who = vec![];
        let mut threads = vec![];
        let mut newest = since.clone();
        for (cid, text, modified) in list {
            if newest.as_deref().map_or(true, |n| modified.as_str() > n) { newest = Some(modified.clone()); }
            let banned = |m: &PublicId| self.st().servers.iter().any(|s| s.file.id() == id && s.file.is_banned(m));
            match server::notice_packet(&key, &text) {
                // "I joined": kept on the file (members read it too), one per member.
                Some(Packet::Joined { ticket, link }) if ticket.server == id && ticket.verify().is_ok() => {
                    let m = ticket.member.id;
                    if banned(&m) || ticket.left { let _ = store.delete_comment(&name, &cid).await; kept.remove(&m); continue; }
                    { let mut st = self.st(); if let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) { s.file.merge_tickets(vec![ticket]); } }
                    if let Some(l) = link.filter(|l| l.member == m && l.server == id && l.verify()) { self.add_mailbox_link(id, l); }
                    who.push(m);
                    if let Some(old) = kept.insert(m, cid.clone()) { if old != cid { let _ = store.delete_comment(&name, &old).await; } }
                }
                // Older apps' "here's my member file".
                _ if MailboxLink::from_notice(&key, &id, &text).is_some() => {
                    let l = MailboxLink::from_notice(&key, &id, &text).unwrap();
                    if !banned(&l.member) { who.push(l.member); self.add_mailbox_link(id, l); }
                    let _ = store.delete_comment(&name, &cid).await;
                }
                // A new thread itself (its author's signature is checked when it's merged).
                Some(Packet::RelayThread(m)) => {
                    let ok = self.st().servers.iter().find(|s| s.file.id() == id).map_or(false, |s| s.file.channels().iter().any(|c| c.id == m.channel && server::is_thread_channel(&c.name)) && server::thread_lock(&m.body) != server::ThreadLock::Friends);
                    if ok { threads.push(m); }
                    let _ = store.delete_comment(&name, &cid).await;
                }
                _ => { let _ = store.delete_comment(&name, &cid).await; }
            }
        }
        { let mut st = self.st(); st.ext7.set(&ids_key, &kept); if let Some(n) = &newest { st.ext7.set(&since_key, n); } }
        self.save();
        if !who.is_empty() { self.emit(Event::Server(id)); }
        if !threads.is_empty() { self.on_remote_msgs_pub(id, threads); }
        // Read exactly the files I was pointed at (new members), then the bulletin carries it all.
        if !who.is_empty() { self.read_member_files(id, Some(who.clone())).await; }
        if !who.is_empty() || self.changed_seq(id) != self.threads.published.lock().unwrap().get(&id).map_or(0, |p| p.0) { let _ = self.publish_bulletin(id).await; }
    }

    /// Host: remove a member's "I joined" comment (banned).
    pub(crate) async fn drop_join_comment(self: &Arc<Self>, id: ServerId, who: PublicId) {
        let Some(store) = self.store.read().unwrap().clone() else { return };
        let ids_key = format!("notice_ids:{}", hex16(&id));
        let cid = { let mut st = self.st(); let mut kept: HashMap<PublicId, String> = st.ext7.get(&ids_key).unwrap_or_default(); let c = kept.remove(&who); st.ext7.set(&ids_key, &kept); c };
        if let Some(cid) = cid { let _ = store.delete_comment(&self.bulletin_name(&id), &cid).await; self.save(); }
    }
    /// Members who gave the app access to the host's file: read its comments too (only new ones),
    /// so newcomers (and their Tor address) and new threads are found even while the host is away.
    pub(crate) async fn read_host_comments(self: &Arc<Self>, id: ServerId) {
        let Some(store) = self.store.read().unwrap().clone() else { return };
        let me = self.identity.public();
        let target = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id && !s.left && s.file.is_community() && s.file.meta.owner != me) else { return };
            let ep = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.0.clone()));
            ep.map(|e| (e, s.file.key))
        };
        let Some((ep, key)) = target else { return };
        let since_key = format!("notice_since:{}", hex16(&id));
        let since: Option<String> = self.st().ext7.get(&since_key);
        let Ok(list) = store.comments_on(&ep, since.as_deref()).await else { return };
        let mut newest = since.clone();
        let (mut tickets, mut links, mut threads) = (vec![], vec![], vec![]);
        for (_, text, modified) in list {
            if newest.as_deref().map_or(true, |n| modified.as_str() > n) { newest = Some(modified); }
            match server::notice_packet(&key, &text) {
                Some(Packet::Joined { ticket, link }) if ticket.server == id && ticket.verify().is_ok() && !ticket.left => {
                    if let Some(l) = link.filter(|l| l.member == ticket.member.id && l.server == id && l.verify()) { links.push(l); }
                    tickets.push(ticket);
                }
                Some(Packet::RelayThread(m)) => threads.push(m),
                _ => {}
            }
        }
        let changed = {
            let mut st = self.st();
            if let Some(n) = &newest { st.ext7.set(&since_key, n); }
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            tickets.retain(|t| !s.file.is_banned(&t.member.id));
            !tickets.is_empty() && s.file.merge_tickets(tickets)
        };
        for l in links { self.add_mailbox_link(id, l); }
        self.save();
        if changed { self.emit(Event::Server(id)); }
        if !threads.is_empty() {
            let ok: Vec<ServerMsg> = { let st = self.st(); let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return }; threads.into_iter().filter(|m| s.file.channels().iter().any(|c| c.id == m.channel && server::is_thread_channel(&c.name)) && server::thread_lock(&m.body) != server::ThreadLock::Friends).collect() };
            if !ok.is_empty() { self.on_remote_msgs_pub(id, ok); }
        }
    }

    /// Pings left for me in server members' mailboxes.
    pub(crate) async fn read_mailboxes(self: &Arc<Self>, id: ServerId) { self.read_member_files(id, None).await }
    /// Same, only the files of `only` (e.g. the people in a thread I'm opening).
    pub(crate) async fn read_member_files(self: &Arc<Self>, id: ServerId, only: Option<Vec<PublicId>>) {
        let Some(reader) = self.cfg.backup_reader.clone() else { return };
        let me = self.identity.public();
        let (links, key) = {
            let st = self.st();
            if !st.ext5.check() { return; }
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return };
            (st.ext5.mailboxes.get(&id).cloned().unwrap_or_default(), s.file.key)
        };
        if only.is_none() { self.threads.feeds_read.lock().unwrap().insert(id, now()); }
        let mut got = vec![];
        for l in links.into_iter().filter(|l| l.member != me && only.as_ref().map_or(true, |o| o.contains(&l.member))).rev().take(MAILBOX_READS) {
            let Ok(Some(data)) = reader.fetch(&l.ep, 8 * 1024 * 1024).await else { continue };
            let Some(f) = MailboxFile::open(&key, &data).filter(|f| f.server == id) else { continue };
            got.extend(f.open_mine(&self.identity));
            // Their posts must be theirs (or thread starters they replied under); bans still apply in `merge`.
            got.extend(f.posts.into_iter().filter(|m| m.author == l.member || self.st().servers.iter().any(|s| s.file.id() == id && s.file.channels().iter().any(|c| c.id == m.channel && server::is_thread_channel(&c.name)))));
            if let Some(t) = f.ticket.filter(|t| t.member.id == l.member) {
                let changed = { let mut st = self.st(); st.servers.iter_mut().find(|s| s.file.id() == id).map_or(false, |s| s.file.merge_tickets(vec![t])) };
                if changed { self.save(); }
            }
            if let Some(lay) = f.layout { self.on_remote_layout(id, lay); }
            for x in f.links.into_iter().take(FEED_LINKS) { self.add_mailbox_link(id, x); }
        }
        if !got.is_empty() { self.on_remote_msgs_pub(id, got); }
    }

    /// Background: keep saying which threads I have open, forget people who went quiet, and
    /// (owner) refresh the bulletin when the community changed.
    pub(crate) async fn community_tick(self: &Arc<Self>) {
        let t = now();
        let due: Vec<(ServerId, [u8; 16])> = self.threads.mine.lock().unwrap().iter().filter(|(_, v)| t.saturating_sub(v.last_presence) >= PRESENCE_SECS).map(|(k, _)| *k).collect();
        for (id, th) in due { self.announce_thread(id, th, true).await; }
        for m in self.threads.live.lock().unwrap().values_mut() { m.retain(|_, at| t.saturating_sub(*at) < LIVE_SECS); }
        let me = self.identity.public();
        // My member file, when my posts changed.
        let every_up = if self.fast() { 1 } else { UPLOAD_EVERY_SECS };
        let dirty: Vec<ServerId> = {
            let up = self.threads.uploaded.lock().unwrap();
            let mut d = self.threads.dirty.lock().unwrap();
            let due: Vec<ServerId> = d.iter().copied().filter(|id| up.get(id).map_or(true, |at| t.saturating_sub(*at) >= every_up)).collect();
            for id in &due { d.remove(id); }
            due
        };
        for id in dirty {
            self.threads.uploaded.lock().unwrap().insert(id, t);
            if !self.st().ext5.share() || self.store.read().unwrap().is_none() { continue; }
            if let Err(e) = self.upload_mailbox(id).await { tracing::warn!("member file: {e}"); self.feed_dirty(id); }
        }
        // Everyone's member files, now and then (the owner too: that's how the bulletin learns threads).
        let every = if self.fast() { 1 } else { FEED_READ_SECS };
        let due: Vec<ServerId> = { let fr = self.threads.feeds_read.lock().unwrap(); self.st().servers.iter().filter(|s| !s.left && s.file.is_community()).map(|s| s.file.id()).filter(|id| fr.get(id).map_or(true, |at| t.saturating_sub(*at) >= every)).collect() };
        for id in due { let i = self.clone(); tokio::spawn(async move { i.read_mailboxes(id).await; }); }
        let owned: Vec<ServerId> = self.st().servers.iter().filter(|s| !s.left && s.file.is_community() && s.file.meta.owner == me).map(|s| s.file.id()).collect();
        // Host: keep members in sync over P2P too (settings, roles, my picture, announcements,
        // threads), paced: at most 30 at once while I'm looking at the server, 3 otherwise; only
        // members who aren't up to date.
        for id in &owned {
            let viewing = self.threads.viewing.lock().unwrap().map_or(false, |v| v.0 == *id);
            let limit = if viewing { FANOUT_VIEWING } else { FANOUT_AWAY };
            let running = self.threads.host_sync.lock().unwrap().get(id).copied().unwrap_or(0);
            let (free, counted): (Vec<PublicId>, Vec<PublicId>) = self.members_needing_sync(*id).into_iter().partition(|w| !self.counts_against_limit(w));
            // Friends I'm already connected to: synced without taking a slot.
            for who in free { let (i, id) = (self.clone(), *id); tokio::spawn(async move { i.sync_member_pub(id, who).await; }); }
            if running >= limit { continue; }
            for who in counted.into_iter().take(limit - running) {
                *self.threads.host_sync.lock().unwrap().entry(*id).or_insert(0) += 1;
                let (i, id) = (self.clone(), *id);
                tokio::spawn(async move {
                    i.sync_member_pub(id, who).await;
                    if let Some(n) = i.threads.host_sync.lock().unwrap().get_mut(&id) { *n = n.saturating_sub(1); }
                });
            }
        }
        // Friends in the same community keep each other synced directly, whoever hosts it (only
        // over a connection we already have as friends, so it costs no extra connections).
        let joined_all: Vec<ServerId> = self.st().servers.iter().filter(|s| !s.left && s.file.is_community()).map(|s| s.file.id()).collect();
        if !self.servers_busy() {
            for id in joined_all {
                let changed = self.servers_rt_changed(id);
                let due: Vec<PublicId> = {
                    let st = self.st();
                    let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { continue };
                    st.contacts.values().filter(|c| c.accepted() && !c.blocked && c.id != me && s.file.member(&c.id).is_some() && s.synced.get(&c.id).map_or(true, |x| *x < changed)).map(|c| c.id).collect()
                };
                for f in due {
                    if self.conn_for(f).is_none() || self.servers_rt_retry_blocked(id, f) { continue; }
                    let i = self.clone();
                    tokio::spawn(async move { i.sync_member_pub(id, f).await; });
                }
            }
        }
        // Members: my own public posts and threads the host hasn't had from me yet, over P2P
        // (one connection, only when there's something new).
        let joined: Vec<ServerId> = self.st().servers.iter().filter(|s| !s.left && s.file.is_community() && s.file.meta.owner != me).map(|s| s.file.id()).collect();
        for id in joined {
            if self.threads.host_sync.lock().unwrap().get(&id).copied().unwrap_or(0) > 0 { continue; }
            let job = {
                let st = self.st();
                st.servers.iter().find(|s| s.file.id() == id).and_then(|s| {
                    let host = s.file.member(&s.file.meta.owner)?;
                    let since = s.synced.get(&host.id).copied().unwrap_or(0);
                    let mine: Vec<ServerMsg> = s.file.messages.iter().filter(|m| m.author == me && m.sent_at > since && !s.file.p2p_only(m) && server::thread_lock(&m.body) != server::ThreadLock::Friends).cloned().collect();
                    // Also when the host has never heard from me (I just joined): my member entry
                    // goes with the hello, so the host lists me even if the first try at joining failed.
                    let never = !s.synced.contains_key(&host.id);
                    let newest = mine.iter().map(|m| m.sent_at).max().or(if never { Some(1) } else { None })?;
                    Some((host, mine, newest))
                })
            };
            let Some((host, mine, newest)) = job else { continue };
            if self.servers_rt_retry_blocked(id, host.id) { continue; }
            *self.threads.host_sync.lock().unwrap().entry(id).or_insert(0) += 1;
            let i = self.clone();
            tokio::spawn(async move {
                let mut pkts: Vec<Packet> = i.hello_packets(id, host.id);
                for b in mine.chunks(100) { pkts.push(Packet::Msgs(b.to_vec())); }
                pkts.push(Packet::Done);
                let ok = i.push_many(id, &host, pkts).await;
                if ok { if let Some(s) = i.st().servers.iter_mut().find(|s| s.file.id() == id) { s.synced.insert(host.id, newest); } i.save(); }
                else { i.note_retry_cap(id, host.id, 45); } // one connection: retry soon
                if let Some(n) = i.threads.host_sync.lock().unwrap().get_mut(&id) { *n = n.saturating_sub(1); }
            });
        }
        // Owner: notices left on my bulletins (read with the member files).
        let every_note = if self.fast() { 1 } else { NOTICES_EVERY_SECS };
        let notices_due: Vec<ServerId> = { let fr = self.threads.notices_read.lock().unwrap(); owned.iter().copied().filter(|id| fr.get(id).map_or(true, |at| t.saturating_sub(*at) >= every_note)).collect() };
        for id in notices_due { self.threads.notices_read.lock().unwrap().insert(id, t); let i = self.clone(); tokio::spawn(async move { i.read_notices(id).await; }); }
        // Members with access to the host's file: newcomers and threads from its comments.
        let granted: Vec<ServerId> = {
            let st = self.st();
            let all = st.ext6.drive_notices.unwrap_or(false);
            st.servers.iter().filter(|s| !s.left && s.file.is_community() && s.file.meta.owner != me && (all || st.ext6.notice_ok.contains(&s.file.id()))).map(|s| s.file.id()).collect()
        };
        let due: Vec<ServerId> = { let mut fr = self.threads.notices_read.lock().unwrap(); granted.into_iter().filter(|id| { let ok = fr.get(id).map_or(true, |at| t.saturating_sub(*at) >= every_note); if ok { fr.insert(*id, t); } ok }).collect() };
        for id in due { let i = self.clone(); tokio::spawn(async move { i.read_host_comments(id).await; }); }
        for id in owned {
            // `published` = (change stamp that was published, when). Compare stamps, not clock
            // seconds: a change in the same second as the last publish must still go out.
            let changed = self.changed_seq(id);
            let (done, when) = self.threads.published.lock().unwrap().get(&id).copied().unwrap_or((0, 0));
            if changed != done && t.saturating_sub(when) >= if self.fast() { 1 } else { 60 } {
                self.threads.published.lock().unwrap().insert(id, (changed, t));
                // Failed (e.g. a Tor exit timed out): keep it marked unpublished so the next tick tries again.
                if let Err(e) = self.publish_bulletin(id).await { tracing::warn!("community bulletin: {e}"); self.threads.published.lock().unwrap().insert(id, (done, t)); }
            }
        }
    }
}

fn mine_live_count(t: &Threads, id: ServerId, thread: [u8; 16]) -> usize { t.live.lock().unwrap().get(&(id, thread)).map_or(0, |m| m.len()) }
