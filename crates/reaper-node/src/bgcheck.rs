//! Background check (phones, app closed): "is there something new for me?" without the vault.
//!
//! While the app is open it writes a small check list (`bg_list`): each friend's cloud file link,
//! the key to that file's OUTER layer (shared with all their friends) and the tag of my entry in it,
//! and each server's bulletin link and key. That's enough to see that my entry grew (= new messages
//! queued for me) or that a bulletin has newer posts, and never enough to read a DM (the inner keys
//! stay in the vault). A scheduled job (every ~15 minutes on Android) runs `bg_check` over Tor.
use crate::backup::{self, BackupReader};
use crate::node::{mentions, Node};
use reaper_core::identity::PublicId;
use reaper_core::mailbox::Endpoint;
use reaper_core::server::ServerId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct BgList {
    /// Changes every time the app writes the list (the job then starts again from these baselines).
    pub written_at: u64,
    pub me: Option<PublicId>,
    /// My names (account + per-server), to spot pings.
    pub names: Vec<String>,
    pub friends: Vec<BgFriend>,
    pub servers: Vec<BgServer>,
    /// My friend inbox (Google Drive): new comments there are friend requests or pings left for me.
    pub inbox: Option<Endpoint>,
    /// My member files (server, its name, link): new comments there are pings left for me.
    pub member_files: Vec<(ServerId, String, Endpoint)>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BgFriend { pub id: PublicId, pub name: String, pub ep: Endpoint, pub outer: [u8; 32], pub tag: [u8; 16], pub nkey: [u8; 32], pub base: Option<u64> }
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BgServer { pub id: ServerId, pub name: String, pub owner: PublicId, pub ep: Endpoint, pub key: [u8; 32], pub muted: bool, pub seen_at: u64 }

/// What the job saw last time (so it notifies once per new thing).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct BgSeen { pub list_at: u64, pub friends: HashMap<PublicId, u64>, pub servers: HashMap<ServerId, u64>,
    /// Pings already notified, per friend (their message number).
    pub pings: HashMap<PublicId, u64>,
    /// Newest comment already notified, per file link.
    pub comments: HashMap<String, String> }

#[derive(Clone, Debug, PartialEq)]
pub struct Note { pub title: String, pub body: String }

impl Node {
    /// The check list for the background job (see the module docs for what's in it).
    pub fn bg_list(&self) -> BgList {
        let st = self.inner.st();
        let lens: HashMap<PublicId, u64> = st.ext7.get("bg_len").unwrap_or_default();
        let friends = st.contacts.values().filter(|c| c.accepted() && !c.blocked && !c.muted).filter_map(|c| {
            let ep = c.their_outbox.clone()?;
            let writer = !c.session.is_initiator(); // the writer is THEM
            let nkey = backup::notify_key(&c.session.backup_key(writer));
            Some(BgFriend { id: c.id, name: c.display_name(), ep, outer: c.their_outer_key?, tag: c.outbox_tag(writer), nkey, base: lens.get(&c.id).copied() })
        }).collect();
        let servers = st.servers.iter().filter(|s| !s.left).filter_map(|s| {
            let (ep, key, _) = st.ext.server_keys.get(&s.file.id())?.bulletin.clone()?;
            let seen_at = s.file.messages.iter().map(|m| m.sent_at).max().unwrap_or(0);
            let name = s.file.meta.name.trim_start_matches(reaper_core::server::COMMUNITY_PREFIX).trim_start_matches(reaper_core::server::GROUP_PREFIX).to_string();
            Some(BgServer { id: s.file.id(), name, owner: s.file.meta.owner, ep, key, muted: s.muted, seen_at })
        }).collect();
        let mut names = vec![st.profile.username.clone()];
        names.extend(st.ext6.server_names.values().cloned());
        names.sort(); names.dedup();
        // Comments the app hasn't taken yet are new: it reads and deletes them while it's open.
        let inbox = st.ext7.get::<Endpoint>("inbox_ep");
        let member_files = st.servers.iter().filter(|s| !s.left && !s.muted).filter_map(|s| {
            let ep = st.ext5.my_mailbox.get(&s.file.id())?.0.clone()?;
            let name = s.file.meta.name.trim_start_matches(reaper_core::server::COMMUNITY_PREFIX).trim_start_matches(reaper_core::server::GROUP_PREFIX).to_string();
            Some((s.file.id(), name, ep))
        }).collect();
        BgList { written_at: crate::node::now(), me: Some(self.inner.identity.public()), names, friends, servers, inbox, member_files }
    }
}

/// The newest message number queued for me in a friend's cloud file, and the newest one that
/// mentions me (0 = nothing / none; None = couldn't read it, or their app is too old to write it).
fn my_newest(f: &BgFriend, data: &[u8]) -> Option<(u64, u64)> {
    let entries = backup::open_container(&f.outer, data)?;
    match entries.iter().find(|e| postcard::from_bytes::<([u8; 16], Vec<u8>)>(e).map_or(false, |(t, _)| t == f.tag)) {
        Some(e) => backup::read_trailer_full(&f.nkey, e),
        None => Some((0, 0)),
    }
}

/// One background check. Updates `seen`; returns what to notify about.
pub async fn bg_check(list: &BgList, seen: &mut BgSeen, reader: &dyn BackupReader) -> Vec<Note> {
    if seen.list_at != list.written_at { *seen = BgSeen { list_at: list.written_at, ..Default::default() }; }
    let mut notes = vec![];
    for f in &list.friends {
        let Ok(Some(data)) = reader.fetch(&f.ep, backup::MAX_BACKUP_FILE).await else { continue };
        let Some((cur, ping)) = my_newest(f, &data) else { continue };
        let base = seen.friends.get(&f.id).copied().or(f.base).unwrap_or(0);
        // A newer message number than I've seen: new messages for me. One of them mentions me
        // (and I wasn't told about that one yet): say so.
        let ping_new = ping > base && ping > seen.pings.get(&f.id).copied().unwrap_or(0);
        if ping_new { notes.push(Note { title: f.name.clone(), body: "mentioned you".into() }); }
        else if cur > base { notes.push(Note { title: f.name.clone(), body: "sent you new messages".into() }); }
        seen.friends.insert(f.id, cur.max(base));
        if ping > 0 { seen.pings.insert(f.id, ping); }
    }
    // Comments left on my files while I was away (sealed to me: only "something's there" is
    // visible here). Each new one once.
    let mut files: Vec<(Endpoint, Note)> = vec![];
    if let Some(ep) = &list.inbox { files.push((ep.clone(), Note { title: "Anarchia".into(), body: "you have a new friend request or mention".into() })); }
    for (_, name, ep) in &list.member_files { files.push((ep.clone(), Note { title: name.clone(), body: "someone mentioned you".into() })); }
    for (ep, note) in files {
        let newest = match reader.newest_comment(&ep).await {
            Ok(Some(n)) => n,
            Ok(None) => continue,
            // (Google may refuse this without an account: then comments just aren't seen here.)
            Err(e) => { tracing::warn!("background check, comments: {e}"); continue }
        };
        let k = ep.locator.clone();
        if seen.comments.get(&k).map_or(true, |s| newest > *s) { notes.push(note); seen.comments.insert(k, newest); }
    }
    for s in &list.servers {
        // Only the small head (messages/mentions) - never the whole bulletin or its images.
        let Ok(Some((_, extra, _))) = crate::community::pull_bulletin_head(reader, &s.ep, &s.key, s.id, s.owner).await else { continue };
        let base = seen.servers.get(&s.id).copied().unwrap_or(s.seen_at);
        let mut new: Vec<_> = extra.msgs.iter().filter(|m| m.sent_at > base && Some(m.author) != list.me).collect();
        new.sort_by_key(|m| m.sent_at);
        if let Some(newest) = new.last() {
            // Only an actual mention of me notifies for a server. Plain new messages (including thread
            // posts) don't push a notification any more — they still show as unread inside the app.
            let ping = new.iter().find(|m| list.names.iter().any(|n| !n.is_empty() && mentions(&m.body, n)));
            if let Some(shown) = ping {
                let text: String = reaper_core::server::ServerAtt::split(&shown.body).0.trim().chars().take(140).collect();
                notes.push(Note { title: format!("{} — {}", s.name, shown.author_name), body: format!("mentioned you: {text}") });
            }
            seen.servers.insert(s.id, newest.sent_at);
        }
    }
    notes
}
