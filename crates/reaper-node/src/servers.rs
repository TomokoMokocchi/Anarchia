//! Servers (up to 20 members, also used for group DMs), see `reaper_core::server` for the file format and rules.
//!
//! Sync is simple anti-entropy over Tor: whenever my copy of a server changes, I push my metadata
//! and recent messages to every other member on a fresh stream (`Wire::ServerHi` + sealed
//! packets). Everyone keeps whatever they received. A new member gets the newest 100 per channel (from
//! members or from the host's cloud file), and older ones only when they ask for them (`Older`).
//! Receivers merge (dedupe by id, verify signatures)
//! and confirm with `Done`. Members who are offline get it on a later retry, and anyone can relay
//! anyone's messages, so a message reaches everybody as long as SOME member who has it is online
//! at the same time as each of the others.
use crate::node::{now, Event, Inner, Node, NodeError, Conn, mentions, IO_TIMEOUT};
use crate::state::*;
use crate::transport::read_wire;
use reaper_core::identity::PublicId;
use reaper_core::protocol::Wire;
use reaper_core::server::{self, accept_meta, perm, BulletinFile, Channel, ChannelId, Layout, Member, MemberTicket, Packet, Rekey, ServerFile, ServerId, ServerMeta, ServerMsg};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::time::timeout;

/// Build a bulletin file on disk: `[u32 LE head_len][sealed head][image segment]...`. Each image's
/// bytes are read from its own file and sealed one `BULLETIN_CHUNK` at a time, so no image (and not
/// the whole bulletin) is ever held in memory. The image index in `head` must match `images` in
/// order/size, so members can seek to each segment. An image whose file changed is an error (the
/// publish is retried later).
fn build_bulletin_file(path: &std::path::Path, head: &[u8], images: &[(server::BulletinImg, std::path::PathBuf)], key: &[u8; 32]) -> std::io::Result<()> {
    use server::{bulletin_img_chunks, bulletin_img_seal, BULLETIN_CHUNK};
    use std::io::{Read, Write};
    let mut out = std::fs::File::create(path)?;
    out.write_all(&(head.len() as u32).to_le_bytes())?;
    out.write_all(head)?;
    let mut buf = vec![0u8; BULLETIN_CHUNK];
    for (img, src) in images {
        let mut f = std::fs::File::open(src)?;
        for j in 0..bulletin_img_chunks(img.size) {
            let want = ((img.size - j * BULLETIN_CHUNK as u64).min(BULLETIN_CHUNK as u64)) as usize;
            let mut got = 0;
            while got < want { let n = f.read(&mut buf[got..want])?; if n == 0 { break; } got += n; }
            if got != want { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "image changed while publishing")); }
            out.write_all(&bulletin_img_seal(key, &img.id, j, &buf[..want]))?;
        }
    }
    out.flush()
}

#[derive(Default)]
pub(crate) struct ServerRuntime {
    /// When my copy of each server last changed (runtime only; pushes once after every start).
    changed: Mutex<HashMap<ServerId, u64>>,
    retry: Mutex<HashMap<(ServerId, PublicId), (u32, u64)>>,
    busy: Mutex<HashSet<(ServerId, PublicId)>>,
    /// When posts reached me this run (by post id). A post that arrives late (dated long before)
    /// still counts as new for members I sync with afterwards: by date alone it fell outside their
    /// window and, past the newest 100 of its channel, never got passed on.
    arrived: Mutex<HashMap<[u8; 16], u64>>,
    pub(crate) seen: Mutex<HashMap<PublicId, u64>>,
    pub(crate) older: crate::older::OlderRt,
    change_seq: Mutex<HashMap<ServerId, u64>>,
    /// Bulletins being uploaded (true = changed again meanwhile).
    publishing: Mutex<HashMap<ServerId, bool>>,
    /// When each bulletin was last uploaded (republishes are spaced out).
    published_at: Mutex<HashMap<ServerId, std::time::Instant>>,
    /// My attachments whose own cloud upload is under way: they stay out of the bulletin meanwhile
    /// (otherwise the same image went up twice over Tor - inside the bulletin AND as its own file).
    pub(crate) cloud_pending: Mutex<HashSet<[u8; 16]>>,
    /// Bulletins whose next upload skips the 15 s spacing (a post's cloud locator just arrived).
    pub(crate) publish_soon: Mutex<HashSet<ServerId>>,
    /// Last time I read each server's bulletin.
    pub(crate) polled: Mutex<HashMap<ServerId, u64>>,
}

/// A server member counts as connected (and their streams stay open) this long after the last data
/// exchanged with them; after that, non-friends are disconnected.
pub const CONNECTED_SECS: u64 = 60;

/// Inbox entries kept.
const INBOX_KEEP: usize = 300;
/// ext7 key: everyone whose server hellos came signed (see `server_hi_check`).
const HI_SIGNERS: &str = "hi_signers";
fn hexs(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
/// Deleted messages remembered per server (so they don't come back).
const MAX_DELETES: usize = 1000;
/// Anarchy servers: at most this many members each one keeps in step with (the rest through them).
const ANARCHY_PEERS: usize = 30;
/// ...of which this many on each side of me on the ring (the rest are shortcuts).
const ANARCHY_RING: usize = 10;
fn ban_name_key(who: &PublicId) -> String { format!("banname:{}", hexs(&who.0)) }
fn del_key(id: &ServerId) -> String { format!("srvdel:{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>()) }

/// How often members re-read the owner's bulletin (settings + key rotations).
const BULLETIN_POLL_SECS: u64 = 120;

impl Node {
    /// Closing the app: tell the server members I've exchanged data with lately (and friends, via
    /// presence) that I'm gone, so they show me as disconnected right away. Waits at most `wait`.
    pub async fn say_goodbye(&self, wait: std::time::Duration) {
        let i = self.inner.clone();
        let t = now();
        let recent: HashSet<PublicId> = i.servers_rt.seen.lock().unwrap().iter().filter(|(_, at)| t.saturating_sub(**at) < CONNECTED_SECS).map(|(p, _)| *p).collect();
        let me = i.identity.public();
        let jobs: Vec<(ServerId, Member)> = {
            let st = i.st();
            st.servers.iter().filter(|s| !s.left).flat_map(|s| s.file.members().into_iter().filter(|m| m.id != me && recent.contains(&m.id) && !m.onion.is_empty()).map(move |m| (s.file.id(), m))).take(30).collect()
        };
        let mut set = tokio::task::JoinSet::new();
        for (id, m) in jobs {
            let i2 = i.clone();
            set.spawn(async move {
                let f = { let st = i2.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::Bye)) };
                if let Some(f) = f { let _ = i2.push_frames(id, &m, vec![f]).await; }
            });
        }
        let _ = timeout(wait, async { while set.join_next().await.is_some() {} }).await;
    }
    /// Hosting a server needs a linked cloud account: the server's bulletin (settings and key
    /// changes) lives there, so members who were offline still get them later.
    pub fn can_host_servers(&self) -> bool { self.inner.store.read().unwrap().is_some() }

    /// How many times this server's key has been rotated (after kicks), as far as I know.
    pub fn server_key_epoch(&self, id: ServerId) -> u64 { self.inner.st().ext.server_keys.get(&id).map_or(0, |k| k.epoch) }
    /// Does my copy know where the owner's bulletin is?
    pub fn server_has_bulletin(&self, id: ServerId) -> bool { self.inner.st().ext.server_keys.get(&id).map_or(false, |k| k.bulletin.is_some()) }

    /// Start a group DM with these friends (you + up to 9). It's a server underneath (same sync,
    /// signatures and key changes), with one text channel and a call channel, listed with your
    /// DMs. Friends get it over your encrypted DM and are in it right away. No cloud account needed.
    pub fn create_group(&self, name: &str, friends: &[PublicId]) -> Result<ServerId, NodeError> {
        let i = &self.inner;
        if friends.is_empty() { return Err(NodeError::other("pick at least one friend")); }
        if friends.len() + 1 > server::MAX_GROUP_MEMBERS { return Err(NodeError::other(format!("a group can have {} people at most", server::MAX_GROUP_MEMBERS))); }
        for f in friends { i.check_sendable(*f)?; }
        let title = {
            let n = name.trim();
            if n.is_empty() {
                let st = i.st();
                let mut names: Vec<String> = std::iter::once(st.profile.username.clone()).chain(friends.iter().filter_map(|f| st.contacts.get(f).map(|c| c.display_name()))).collect();
                if names.len() > 4 { names.truncate(4); names.push("…".into()); }
                names.join(", ")
            } else { n.to_string() }
        };
        let title: String = title.chars().take(60).collect();
        let mut f = ServerFile::create(&i.identity, &i.my_name(), &i.my_member_onion(), &format!("{}{title}", server::GROUP_PREFIX), None)?;
        f.meta = f.edit(&i.identity, |m| { m.channels[0].name = "chat".into(); m.channels.push(Channel { id: server::new_channel_id(), name: format!("{}Call", server::VOICE_PREFIX) }); })?;
        let id = f.id();
        let mut ss = ServerState { file: f, muted: false, last_read: HashMap::new(), synced: HashMap::new(), mentions: vec![], left: false };
        for c in ss.file.meta.channels.clone() { ss.last_read.insert(c.id, now()); }
        i.st().servers.push(ss);
        i.save();
        i.touch(id);
        i.emit(Event::Server(id));
        self.add_to_group(id, friends)?;
        let i2 = i.clone();
        tokio::spawn(async move { let _ = i2.publish_bulletin(id).await; });
        Ok(id)
    }

    /// Send friends into a group DM I'm in (anyone in the group can add their friends, up to the limit).
    pub fn add_to_group(&self, id: ServerId, friends: &[PublicId]) -> Result<(), NodeError> {
        let i = &self.inner;
        let file = {
            let st = i.st();
            let s = st.servers.iter().find(|s| s.file.id() == id && !s.left).ok_or(NodeError::other("no such group"))?;
            if !server::is_group(&s.file.meta.name) { return Err(NodeError::other("that's a server, not a group")); }
            if s.file.members().len() + friends.iter().filter(|f| !s.file.is_member(f)).count() > server::MAX_GROUP_MEMBERS { return Err(NodeError::other(format!("a group can have {} people at most", server::MAX_GROUP_MEMBERS))); }
            // (With the newest 100 per channel: the rest comes in their first sync.)
            let mut f = s.file.clone();
            f.messages = f.for_cloud(f.messages.clone());
            let full = f.export_string(None, true);
            // Must fit in one message: if the history makes it too big, none (their first sync brings it).
            if full.len() <= 700 * 1024 { full } else { f.messages.clear(); f.export_string(None, true) }
        };
        for f in friends {
            i.check_sendable(*f)?;
            i.send_durable(*f, reaper_core::protocol::Payload::GroupInvite { file: file.clone() }, None)?;
        }
        Ok(())
    }

    /// Make a normal ("host") server. `limit` is the member cap the creator chose (`Some(0)` =
    /// unlimited, `Some(n)` = n members, `None` = the default `MAX_MEMBERS`). It keeps roles and
    /// permissions (unlike anarchy) and needs no cloud account — members keep each other up to date
    /// peer to peer. "This is anarchy: let the community pick their own size."
    pub fn create_server(&self, name: &str, icon: Option<Vec<u8>>, limit: Option<u32>) -> Result<ServerId, NodeError> {
        let i = &self.inner;
        // Communities (no member limit) live on the host's cloud bulletin. A host server (any limit,
        // including none) works without one, fully peer to peer: members keep each other up to date.
        if server::is_community(name) && !self.can_host_servers() { return Err(NodeError::other("link a cloud account first (Settings > Cloud backups): a community keeps its settings, keys and posts there")); }
        let f = match limit {
            Some(n) => ServerFile::create_with_limit(&i.identity, &i.my_name(), &i.my_member_onion(), name, icon, n)?,
            None => ServerFile::create(&i.identity, &i.my_name(), &i.my_member_onion(), name, icon)?,
        };
        let id = f.id();
        let mut ss = ServerState { file: f, muted: false, last_read: HashMap::new(), synced: HashMap::new(), mentions: vec![], left: false };
        ss.last_read.insert(ss.file.meta.channels[0].id, now());
        i.st().servers.push(ss);
        i.save();
        i.touch(id);
        i.emit(Event::Server(id));
        let i2 = i.clone();
        tokio::spawn(async move { let _ = i2.publish_bulletin(id).await; });
        Ok(id)
    }

    /// A new anarchy server: no roles, permissions or moderation (not even for me), anyone may post
    /// and make channels. `limit` members at most (0 = no limit, else at least 2); it can never change.
    /// Members keep each other up to date peer to peer, each with at most 30 others (a chain, not
    /// everyone with everyone).
    pub fn create_anarchy(&self, name: &str, icon: Option<Vec<u8>>, limit: u32) -> Result<ServerId, NodeError> {
        let i = &self.inner;
        let f = ServerFile::create_anarchy(&i.identity, &i.my_name(), &i.my_member_onion(), name, icon, limit)?;
        let id = f.id();
        let mut ss = ServerState { file: f, muted: false, last_read: HashMap::new(), synced: HashMap::new(), mentions: vec![], left: false };
        ss.last_read.insert(ss.file.meta.channels[0].id, now());
        i.st().servers.push(ss);
        i.save();
        i.touch(id);
        i.emit(Event::Server(id));
        // With a cloud: a bulletin (and, on Google Drive, comment boards for "joined" / "new channel").
        let i2 = i.clone();
        tokio::spawn(async move { let _ = i2.publish_bulletin(id).await; });
        Ok(id)
    }
    /// Make a category (anarchy: anyone, as a post; elsewhere: needs "Manage channels").
    pub fn create_category(&self, id: ServerId, name: &str) -> Result<[u8; 8], NodeError> {
        let name: String = name.trim().chars().take(48).collect();
        if name.is_empty() { return Err(NodeError::other("category names are 1-48 characters")); }
        if server::anarchy_limit(&id).is_some() {
            let mid = self.post(id, server::anarchy_channels_channel(&id), &server::anarchy_category_body(&name))?;
            self.inner.clone().anarchy_channel_notice(id, mid);
            return Ok(server::anarchy_category_id(&mid));
        }
        let mut cid = [0u8; 8];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut cid);
        self.edit_layout(id, |l| l.categories.push(reaper_core::server::Category { id: cid, name, channels: vec![] }))?;
        Ok(cid)
    }
    /// Rename a category (anarchy: only the person who made it).
    pub fn rename_category(&self, id: ServerId, cat: [u8; 8], name: &str) -> Result<(), NodeError> {
        let name: String = name.trim().chars().take(48).collect();
        if name.is_empty() { return Err(NodeError::other("category names are 1-48 characters")); }
        if server::anarchy_limit(&id).is_some() {
            if self.category_creator(id, cat) != Some(self.my_id()) { return Err(NodeError::other("only the person who made a category can rename it")); }
            self.post(id, server::anarchy_channels_channel(&id), &server::anarchy_rename_body(cat, &name))?;
            return Ok(());
        }
        self.edit_layout(id, |l| if let Some(c) = l.categories.iter_mut().find(|c| c.id == cat) { c.name = name; })
    }
    /// Anarchy: who made this channel (None for the first one, or another kind of server).
    pub fn channel_creator(&self, id: ServerId, ch: ChannelId) -> Option<PublicId> { self.inner.st().servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.anarchy_channel_creator(&ch)).map(|x| x.0) }
    /// Anarchy: who made this category.
    pub fn category_creator(&self, id: ServerId, cat: [u8; 8]) -> Option<PublicId> { self.inner.st().servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.anarchy_category_creator(&cat)) }
    /// An anarchy server's member limit (0 = none); None if it isn't one.
    pub fn anarchy_limit(&self, id: ServerId) -> Option<u32> { server::anarchy_limit(&id) }

    /// Import a `.anarchiaserver` file (or an older `.reaperserver` one) (or join with it). Adds you as a member if there's room.
    pub fn import_server_file(&self, data: &[u8], passphrase: Option<&str>) -> Result<ServerId, NodeError> {
        let f = ServerFile::import_file(data, passphrase)?;
        self.inner.clone().import_server(f)
    }
    /// A server QR invite (small): `anarchia-srvqr1:...`, for a QR code / screenshot.
    pub fn export_server_qr(&self, id: ServerId) -> Option<String> { self.export_copy(id)?.qr_invite().map(|q| q.encode()) }
    /// Join from a QR invite: reads the server's bulletin (over Tor), then joins like a file.
    pub async fn import_server_qr(&self, s: &str) -> Result<ServerId, NodeError> { self.import_server_qr_from(s, None).await }
    /// Same, from an invite a friend sent me: also say hello to that friend in the server (they may
    /// not be among the members in the host's bulletin), so we sync with each other from the start.
    pub async fn import_server_qr_from(&self, s: &str, inviter: Option<PublicId>) -> Result<ServerId, NodeError> {
        let id = self.import_server_qr_inner(s).await?;
        if let Some(f) = inviter { let i = self.inner.clone(); tokio::spawn(async move { i.hello_friend(id, f).await; }); }
        Ok(id)
    }
    /// Joined from a server file a friend sent: say hello to them in it (see `import_server_qr_from`).
    pub fn hello_friend_in(&self, id: ServerId, f: PublicId) { let i = self.inner.clone(); tokio::spawn(async move { i.hello_friend(id, f).await; }); }
    async fn import_server_qr_inner(&self, s: &str) -> Result<ServerId, NodeError> {
        let q = server::QrInvite::decode(s)?;
        let reader = self.inner.cfg.backup_reader.clone().ok_or(NodeError::other("can't read cloud links in this build"))?;
        let ep = &q.bulletin.0;
        // Read only the small head (metadata); the bulletin's images stream to disk later, during
        // normal sync, so joining never pulls a big bulletin into memory.
        let head = {
            let mut got = None;
            if let Some(lead) = reader.fetch_range(ep, 0, 4).await? {
                if lead.len() >= 4 {
                    let hl = u32::from_le_bytes([lead[0], lead[1], lead[2], lead[3]]) as usize;
                    if hl > 0 && hl <= server::BULLETIN_HEAD_MAX { got = reader.fetch_range(ep, 4, hl).await?; }
                }
            }
            match got {
                Some(h) => h,
                None => reader.fetch(ep, 24 * 1024 * 1024).await?.ok_or(NodeError::other("the server's bulletin isn't there (yet): ask the host to open Anarchia"))?,
            }
        };
        let f = ServerFile::from_qr(&q, &head)?;
        self.inner.clone().import_server(f)
    }
    pub fn import_server_string(&self, s: &str, passphrase: Option<&str>) -> Result<ServerId, NodeError> {
        let f = ServerFile::import_string(s, passphrase)?;
        self.inner.clone().import_server(f)
    }
    pub fn export_server_file(&self, id: ServerId, passphrase: Option<&str>) -> Option<Vec<u8>> {
        self.export_copy(id).map(|f| f.export_file(passphrase))
    }
    pub fn export_server_string(&self, id: ServerId, passphrase: Option<&str>, with_history: bool) -> Option<String> {
        self.export_copy(id).map(|f| f.export_string(passphrase, with_history))
    }
    /// The server file to hand out, with the bulletin link (so a community invite works offline).
    fn export_copy(&self, id: ServerId) -> Option<ServerFile> {
        let st = self.inner.st();
        let mut f = st.servers.iter().find(|s| s.file.id() == id)?.file.clone();
        f.bulletin = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.clone());
        Some(f)
    }

    // ---------------- inbox ----------------
    /// Replies in my threads and pings, newest first.
    pub fn inbox(&self) -> Vec<InboxItem> {
        let mut v = self.inner.inbox_all();
        let alive: HashSet<ServerId> = self.inner.st().servers.iter().filter(|s| !s.left).map(|s| s.file.id()).collect();
        v.retain(|x| alive.contains(&x.server));
        v.reverse();
        v
    }
    pub fn inbox_unread(&self) -> usize { self.inbox().iter().filter(|x| !x.read).count() }
    pub fn inbox_read(&self, msg: [u8; 16]) { self.inner.mark_inbox_read(|x| x.msg == msg); self.inner.save(); }
    pub fn inbox_read_all(&self) { self.inner.mark_inbox_read(|_| true); self.inner.save(); }
    /// Mute threads in a server: only pings reach the inbox and notify.
    pub fn threads_muted(&self, id: ServerId) -> bool { self.inner.threads_muted_in(&id) }
    pub fn set_threads_muted(&self, id: ServerId, on: bool) {
        self.inner.st().ext7.set(&format!("threads_muted:{}", hexs(&id)), &on);
        self.inner.save();
        self.inner.emit(Event::Server(id));
    }

    /// The order the server icons are shown in on the home rail. Servers not in the list are shown
    /// after the listed ones, in their natural order. Stored per account (follows me to my devices).
    pub fn server_order(&self) -> Vec<ServerId> { self.inner.st().ext7.get("server_order").unwrap_or_default() }
    pub fn set_server_order(&self, order: Vec<ServerId>) {
        self.inner.st().ext7.set("server_order", &order);
        self.inner.save();
    }

    // ---------------- roles, categories, channels ----------------
    pub fn server_layout(&self, id: ServerId) -> Option<Layout> { self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.layout()) }
    /// My permission bits in a server (`perm::*`; the owner has all).
    pub fn my_perms(&self, id: ServerId) -> u32 { let me = self.my_id(); self.inner.st().servers.iter().find(|s| s.file.id() == id).map_or(0, |s| s.file.perms_of(&me)) }
    pub fn member_perms(&self, id: ServerId, who: PublicId) -> u32 { self.inner.st().servers.iter().find(|s| s.file.id() == id).map_or(0, |s| s.file.perms_of(&who)) }
    /// Change roles / categories / moderator channels / moderator bans (if I'm allowed to).
    pub fn edit_layout(&self, id: ServerId, f: impl FnOnce(&mut Layout)) -> Result<(), NodeError> {
        let l = {
            let st = self.inner.st();
            let s = st.servers.iter().find(|s| s.file.id() == id && !s.left).ok_or(NodeError::other("no such server"))?;
            s.file.edit_layout(&self.inner.identity, f)?
        };
        self.inner.adopt_layout(id, l);
        Ok(())
    }
    /// New text/voice/thread channel, optionally in a category. The owner's go in the server
    /// settings (older versions see them too); moderators' in the layout.
    pub fn create_channel(&self, id: ServerId, name: &str, category: Option<[u8; 8]>) -> Result<ChannelId, NodeError> {
        let name = name.trim().trim_start_matches('#').trim().to_string();
        if name.is_empty() || name.chars().count() > 48 { return Err(NodeError::other("channel names are 1-48 characters")); }
        // Anarchy: anyone makes channels, with a (signed) post in the hidden channel list.
        if server::anarchy_limit(&id).is_some() {
            let mid = self.post(id, server::anarchy_channels_channel(&id), &server::anarchy_channel_body_in(&name, category))?;
            self.inner.clone().anarchy_channel_notice(id, mid);
            return Ok(server::anarchy_channel_id(&mid));
        }
        let me = self.my_id();
        let (owner, n) = { let st = self.inner.st(); let s = st.servers.iter().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?; (s.file.meta.owner == me, s.file.meta.channels.len()) };
        let ch = server::new_channel_id();
        let c = Channel { id: ch, name };
        if owner && n < server::MAX_CHANNELS {
            self.edit_server(id, |m| m.channels.push(c))?;
            if let Some(cat) = category { self.edit_layout(id, |l| if let Some(x) = l.categories.iter_mut().find(|x| x.id == cat) { x.channels.push(ch); })?; }
        } else {
            self.edit_layout(id, |l| {
                l.channels.push(c);
                if let Some(x) = category.and_then(|cat| l.categories.iter_mut().find(|x| x.id == cat)) { x.channels.push(ch); }
            })?;
        }
        Ok(ch)
    }
    pub fn delete_channel(&self, id: ServerId, ch: ChannelId) -> Result<(), NodeError> {
        let me = self.my_id();
        // Anarchy: only the person who made a channel can delete it (by deleting their "new channel" post).
        if server::anarchy_limit(&id).is_some() {
            let made = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.anarchy_channel_creator(&ch)) };
            match made {
                Some((by, post)) if by == me => { self.delete_server_message(id, post); return Ok(()); }
                _ => return Err(NodeError::other("only the person who made a channel can delete it")),
            }
        }
        let in_meta = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).map_or(false, |s| s.file.meta.channels.iter().any(|c| c.id == ch) && s.file.meta.owner == me) };
        if in_meta { self.edit_server(id, |m| m.channels.retain(|c| c.id != ch))?; }
        let has = self.server_layout(id).map_or(false, |l| l.channels.iter().any(|c| c.id == ch) || l.categories.iter().any(|c| c.channels.contains(&ch)) || l.post_roles.iter().any(|(c, _)| *c == ch));
        if has { self.edit_layout(id, |l| { l.channels.retain(|c| c.id != ch); for c in l.categories.iter_mut() { c.channels.retain(|x| *x != ch); } l.post_roles.retain(|(c, _)| *c != ch); })?; }
        Ok(())
    }
    pub fn rename_channel(&self, id: ServerId, ch: ChannelId, name: &str) -> Result<(), NodeError> {
        let name = name.trim().trim_start_matches('#').trim().to_string();
        if name.is_empty() || name.chars().count() > 48 { return Err(NodeError::other("channel names are 1-48 characters")); }
        let me = self.my_id();
        // Anarchy: only the person who made a channel can rename it (a signed "rename channel" post;
        // the channel keeps its id, only the displayed name changes). edit_layout would reject anarchy.
        if server::anarchy_limit(&id).is_some() {
            let made = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.anarchy_channel_creator(&ch)) };
            match made {
                Some((by, _)) if by == me => {
                    let mid = self.post(id, server::anarchy_channels_channel(&id), &server::anarchy_channel_rename_body(ch, &name))?;
                    self.inner.clone().anarchy_channel_notice(id, mid);
                    return Ok(());
                }
                _ => return Err(NodeError::other("only the person who made a channel can rename it")),
            }
        }
        let in_meta = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).map_or(false, |s| s.file.meta.channels.iter().any(|c| c.id == ch) && s.file.meta.owner == me) };
        if in_meta { let n = name.clone(); return self.edit_server(id, |m| if let Some(c) = m.channels.iter_mut().find(|c| c.id == ch) { c.name = n; }); }
        self.edit_layout(id, |l| if let Some(c) = l.channels.iter_mut().find(|c| c.id == ch) { c.name = name; })
    }

    pub fn servers(&self) -> Vec<ServerView> {
        let i = &self.inner;
        let me = i.identity.public();
        let seen = i.servers_rt.seen.lock().unwrap().clone();
        let t = now();
        let friends_online: HashSet<PublicId> = self.contacts().into_iter().filter(|c| c.online).map(|c| c.id).collect();
        let st = i.st();
        st.servers.iter().filter(|s| !s.left).map(|s| {
            let m = &s.file.meta;
            let unread_in = |c: &ChannelId| s.file.messages.iter().filter(|x| &x.channel == c && x.author != me && x.sent_at > s.last_read.get(c).copied().unwrap_or(0) && !reaper_core::games::is_step(&x.body)).count();
            let chans = s.file.channels();
            let mut banned = m.banned.clone();
            if let Some(l) = &s.file.layout { banned.extend(l.banned.iter().filter(|b| !m.banned.contains(b))); }
            ServerView {
                id: m.server, name: m.name.clone(), icon: m.icon.clone(), owner: m.owner,
                members: s.file.members().into_iter().map(|x| (x.clone(), x.id == me || friends_online.contains(&x.id) || seen.get(&x.id).map_or(false, |l| t.saturating_sub(*l) < CONNECTED_SECS))).collect(),
                channels: chans.iter().map(|c| (c.clone(), unread_in(&c.id))).collect(),
                muted: s.muted, unread: chans.iter().map(|c| unread_in(&c.id)).sum(), mentions: s.mentions.len(), banned,
                layout: s.file.layout(), my_perms: s.file.perms_of(&me), is_community: s.file.is_community(), anarchy: s.file.anarchy_limit(), member_limit: s.file.member_limit(),
                is_group: server::is_group(&m.name),
                last_activity: s.file.messages.iter().map(|x| x.sent_at).max().unwrap_or(0).max(s.file.tickets.iter().map(|t| t.joined_at).max().unwrap_or(0)),
            }
        }).collect()
    }
    pub fn server_messages(&self, id: ServerId, ch: ChannelId) -> Vec<ServerMsg> {
        let raw = self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.channel_msgs(ch)).unwrap_or_default();
        self.inner.hist_merge(id, ch, server::apply_edits(self.readable(id, raw)).0)
    }
    /// Which messages of a channel were edited (to show "(edited)").
    pub fn edited_server_messages(&self, id: ServerId, ch: ChannelId) -> HashSet<[u8; 16]> {
        let raw = self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.channel_msgs(ch)).unwrap_or_default();
        server::apply_edits(self.readable(id, raw)).1
    }
    /// Edit my message in a server (an edit is a small signed message that syncs like any other).
    pub fn edit_server_message(&self, id: ServerId, msg: [u8; 16], text: &str) -> Result<(), NodeError> {
        let me = self.my_id();
        let ch = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.messages.iter().find(|m| m.id == msg && m.author == me).map(|m| m.channel)) }.ok_or(NodeError::other("you can only edit your own messages"))?;
        // Keep the text only (a reply stays a reply: see `apply_edits`).
        let text = server::split_reply(text).1;
        self.post(id, ch, &server::edit_body(&msg, text.trim_end())).map(|_| ())
    }
    /// Reply to a message in a server channel or thread.
    pub fn reply_server_message(&self, id: ServerId, ch: ChannelId, to: [u8; 16], text: &str) -> Result<(), NodeError> {
        if text.trim().is_empty() { return Err(NodeError::BadMessage); }
        self.post(id, ch, &server::reply_body(&to, text.trim_end())).map(|_| ())
    }
    /// Message ids in this server that ping me and that I haven't looked at.
    pub fn server_mentions(&self, id: ServerId) -> Vec<[u8; 16]> {
        self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.mentions.clone()).unwrap_or_default()
    }

    pub fn send_server_message(&self, id: ServerId, ch: ChannelId, body: &str) -> Result<(), NodeError> { self.post(id, ch, body).map(|_| ()) }

    /// Delete one of MY messages for everyone.
    pub fn delete_server_message(&self, id: ServerId, msg: [u8; 16]) {
        let i = &self.inner;
        let me = i.identity.public();
        let sig = server::delete_sig(&i.identity, &msg);
        if !i.apply_delete(id, msg, me, &sig) { return; }
        let pkt = Packet::Delete { id: msg, author: me, sig };
        let me2 = i.clone();
        tokio::spawn(async move { me2.broadcast_packet(id, pkt).await });
    }

    /// Owner only: change name/icon/channels or ban members.
    pub fn edit_server(&self, id: ServerId, f: impl FnOnce(&mut ServerMeta)) -> Result<(), NodeError> {
        let i = &self.inner;
        let meta = {
            let st = i.st();
            let s = st.servers.iter().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?;
            s.file.edit(&i.identity, f)?
        };
        i.clone().adopt_meta(id, meta);
        let i2 = i.clone();
        tokio::spawn(async move { let _ = i2.publish_bulletin(id).await; });
        Ok(())
    }
    pub fn add_channel(&self, id: ServerId, name: &str) -> Result<(), NodeError> {
        let name = name.trim().trim_start_matches('#').to_string();
        self.edit_server(id, |m| m.channels.push(Channel { id: server::new_channel_id(), name }))
    }
    /// Owner: remove someone and ban them (so the file they still have can't bring them back), then
    /// rotate the server key so that copy of the file can't read anything new either.
    /// Communities don't rotate the key (that would mean a copy of the key per member, thousands):
    /// the ban list is in the owner's bulletin, every member refuses the banned person, and their
    /// app removes the server when it sees the ban.
    pub fn kick_member(&self, id: ServerId, who: PublicId) -> Result<(), NodeError> {
        let (is_owner, community) = { let st = self.inner.st(); let s = st.servers.iter().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?; (s.file.meta.owner == self.my_id(), s.file.is_community()) };
        // Bans are by identity (public key); the name is only kept so the ban list can show who it was.
        { let mut st = self.inner.st(); if let Some(n) = st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.member(&who)).map(|m| m.name.clone()) { st.ext7.set(&ban_name_key(&who), &n); } }
        if !is_owner { return self.edit_layout(id, |l| if !l.banned.contains(&who) { l.banned.push(who); }); }
        let target = self.inner.st().servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.member(&who));
        let meta = {
            let st = self.inner.st();
            let s = st.servers.iter().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?;
            s.file.edit(&self.inner.identity, |m| if !m.banned.contains(&who) { m.banned.push(who); })?
        };
        {
            let mut st = self.inner.st();
            if let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) { s.file.meta = meta.clone(); s.file.trim(); }
        }
        // Tell them with the key they still have (they're not a member any more, so sync skips them).
        let notice = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::Meta(s.file.meta.clone()))) };
        self.inner.touch_pub(id);
        self.inner.emit(Event::Server(id));
        if community {
            let i = self.inner.clone();
            tokio::spawn(async move {
                let _ = i.publish_bulletin(id).await;
                // Their "I joined" comment on my bulletin goes too (it said how to reach them).
                i.drop_join_comment(id, who).await;
            });
        }
        else { self.inner.clone().rotate_key(id); }
        if let (Some(t), Some(f)) = (target, notice) {
            let i = self.inner.clone();
            tokio::spawn(async move { for _ in 0..5 { if i.push_frames_with(id, &t, vec![f.clone()], true).await { break; } tokio::time::sleep(std::time::Duration::from_secs(30)).await; } });
        }
        Ok(())
    }
    pub fn unban_member(&self, id: ServerId, who: PublicId) -> Result<(), NodeError> {
        let owner = self.inner.owner_of(&id) == Some(self.my_id());
        let in_meta = self.inner.st().servers.iter().any(|s| s.file.id() == id && s.file.meta.banned.contains(&who));
        if owner && in_meta { self.edit_server(id, |m| m.banned.retain(|x| *x != who))?; }
        if self.server_layout(id).map_or(false, |l| l.banned.contains(&who)) { self.edit_layout(id, |l| l.banned.retain(|x| *x != who))?; }
        Ok(())
    }
    /// The name someone had when they were banned (just for the ban list).
    pub fn banned_name(&self, who: PublicId) -> Option<String> { self.inner.st().ext7.get(&ban_name_key(&who)) }
    /// Everyone banned (by the owner or moderators).
    pub fn banned_members(&self, id: ServerId) -> Vec<PublicId> {
        let st = self.inner.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return vec![] };
        let mut v = s.file.meta.banned.clone();
        if let Some(l) = &s.file.layout { v.extend(l.banned.iter().filter(|b| !s.file.meta.banned.contains(b))); }
        v
    }

    pub async fn leave_server(&self, id: ServerId) {
        let i = self.inner.clone();
        let t = {
            let mut st = i.st();
            let name = st.ext6.server_names.get(&id).cloned().unwrap_or_else(|| st.profile.username.clone());
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            s.left = true;
            let me = s.file.ticket_of(&i.identity.public()).map(|t| t.member.onion.clone()).unwrap_or_default();
            let t = s.file.ticket(&i.identity, &name, &me, now(), true);
            s.file.merge_tickets(vec![t.clone()]);
            t
        };
        i.save();
        let _ = timeout(std::time::Duration::from_secs(20), i.broadcast_packet(id, Packet::Tickets(vec![t]))).await;
        {
            let mut st = i.st();
            // A group DM is remembered as "left" (without its messages), so a member adding me again
            // doesn't pull me back in. A server is forgotten: its file brings me back if I want.
            let group = st.servers.iter().any(|s| s.file.id() == id && server::is_group(&s.file.meta.name));
            if group { if let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) { s.file.messages.clear(); s.mentions.clear(); } }
            else { st.servers.retain(|s| s.file.id() != id); }
        }
        i.save();
        i.emit(Event::Server(id));
    }

    pub fn set_server_muted(&self, id: ServerId, muted: bool) {
        if let Some(s) = self.inner.st().servers.iter_mut().find(|s| s.file.id() == id) { s.muted = muted; }
        self.inner.save();
        self.inner.emit(Event::Server(id));
    }
    pub fn mark_channel_read(&self, id: ServerId, ch: ChannelId) {
        self.inner.mark_inbox_read(|x| x.server == id && x.channel == ch);
        let changed = {
            let mut st = self.inner.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            let newest = s.file.messages.iter().filter(|m| m.channel == ch).map(|m| m.sent_at).max().unwrap_or(0);
            let ids: HashSet<[u8; 16]> = s.file.messages.iter().filter(|m| m.channel == ch).map(|m| m.id).collect();
            let before = (s.last_read.get(&ch).copied(), s.mentions.len());
            let e = s.last_read.entry(ch).or_insert(0); *e = (*e).max(newest);
            s.mentions.retain(|m| !ids.contains(m));
            before != (s.last_read.get(&ch).copied(), s.mentions.len())
        };
        if changed { self.inner.save(); self.inner.emit(Event::Server(id)); }
    }
}

impl Inner {
    fn touch(&self, id: ServerId) {
        // Strictly later than the last change (clock seconds alone aren't enough): a member synced
        // in the same second as this change would otherwise count as up to date and never get it.
        { let mut c = self.servers_rt.changed.lock().unwrap(); let e = c.entry(id).or_insert(0); *e = now().max(*e + 1); }
        *self.servers_rt.change_seq.lock().unwrap().entry(id).or_insert(0) += 1;
    }
    /// Counts every change (unlike `changed`, which is a time in whole seconds).
    pub(crate) fn changed_seq(&self, id: ServerId) -> u64 { self.servers_rt.change_seq.lock().unwrap().get(&id).copied().unwrap_or(0) }
    pub(crate) fn touch_pub(&self, id: ServerId) { self.touch(id); }
    pub(crate) async fn sync_server_pub(self: &Arc<Self>, id: ServerId) { self.sync_server(id, true).await }
    pub(crate) fn on_remote_msgs_pub(self: &Arc<Self>, id: ServerId, msgs: Vec<ServerMsg>) { self.on_remote_msgs(id, msgs) }
    /// A community's owner (None = not a community: those sync member-to-member).
    fn community_owner(&self, id: &ServerId) -> Option<PublicId> { self.st().servers.iter().find(|s| &s.file.id() == id && s.file.is_community()).map(|s| s.file.meta.owner) }

    /// A friend put me in a group DM. Only from a friend who is in that group, and only if I
    /// haven't left it on purpose.
    pub(crate) fn on_group_invite(self: &Arc<Self>, from: PublicId, file: &str) {
        let Ok(f) = ServerFile::import_string(file, None) else { return };
        if !server::is_group(&f.meta.name) || f.meta.verify().is_err() || !f.is_member(&from) { return; }
        let id = f.id();
        if self.st().servers.iter().any(|s| s.file.id() == id && s.left) { return; } // I left it
        let name = f.meta.name.trim_start_matches(server::GROUP_PREFIX).to_string();
        let who = self.st().contacts.get(&from).map(|c| c.display_name()).unwrap_or_default();
        if self.clone().import_server(f).is_ok() {
            self.emit(Event::Notify { title: name, body: format!("{who} added you to the group"), ping: true, from: None });
        }
    }

    /// I changed my profile picture: small servers sync it, communities get it via my member file
    /// (and the bulletin, if I host).
    pub(crate) fn pic_changed(self: Arc<Self>) {
        let me = self.identity.public();
        let ids: Vec<(ServerId, bool, bool)> = self.st().servers.iter().filter(|s| !s.left).map(|s| (s.file.id(), s.file.is_community(), s.file.meta.owner == me)).collect();
        tokio::spawn(async move {
            for (id, community, host) in ids {
                self.touch(id);
                // Community: only the host's picture goes in the bulletin; everyone's goes P2P to the
                // people they're connected to in threads (and with each later thread hello).
                if community { if host { let _ = self.publish_bulletin(id).await; } self.pic_to_thread_peers(id).await; }
                else { self.sync_server(id, true).await; }
            }
        });
    }
    /// My name for a server changed: a new member entry.
    pub(crate) fn refresh_my_entry(self: Arc<Self>, id: ServerId) { let _ = self.self_entry_edit(id); }
    /// My picture for one server changed.
    pub(crate) fn pic_changed_in(self: Arc<Self>, id: ServerId) {
        let me = self.identity.public();
        let (community, host) = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map_or((false, false), |s| (s.file.is_community(), s.file.meta.owner == me)) };
        tokio::spawn(async move {
            self.touch(id);
            if community { if host { let _ = self.publish_bulletin(id).await; } self.pic_to_thread_peers(id).await; }
            else { self.sync_server(id, true).await; }
        });
    }
    /// My own layout change: keep it and pass it on.
    pub(crate) fn adopt_layout(self: &Arc<Self>, id: ServerId, l: Layout) {
        let me = self.identity.public();
        let (community, owner) = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            s.file.layout = Some(l);
            s.file.trim();
            (s.file.is_community(), s.file.meta.owner)
        };
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        let i = self.clone();
        tokio::spawn(async move {
            if !community { i.sync_server(id, true).await; return; }
            // Community: the owner's bulletin carries it (`community_tick` republishes); a moderator
            // sends it to the owner and puts it in their own member file.
            if owner != me { i.feed_dirty(id); i.sync_server(id, true).await; }
        });
    }
    /// Someone's layout change arrived.
    pub(crate) fn on_remote_layout(self: &Arc<Self>, id: ServerId, l: Layout) {
        let me = self.identity.public();
        let (banned, owner_countersign) = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            if !s.file.accept_layout(&l) { return; }
            let editor = l.editor;
            s.file.layout = Some(l);
            s.file.trim();
            // The owner signs a moderator's change again, so members who missed the versions in
            // between (and can't check the moderator was allowed) still take it.
            let cs = if s.file.meta.owner == me && editor != me { s.file.edit_layout(&self.identity, |_| {}).ok() } else { None };
            (s.file.is_banned(&me), cs)
        };
        if banned { self.drop_server(id, "You were removed from this server."); return; }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        if let Some(l2) = owner_countersign { self.adopt_layout(id, l2); }
    }
    pub(crate) fn owner_of(&self, id: &ServerId) -> Option<PublicId> { self.st().servers.iter().find(|s| &s.file.id() == id).map(|s| s.file.meta.owner) }

    /// Owner: new server key for everyone still in, sent over Tor to whoever is online now and put
    /// in the bulletin for everyone else.
    pub(crate) fn rotate_key(self: Arc<Self>, id: ServerId) {
        if self.owner_of(&id) != Some(self.identity.public()) { return; }
        let sealed_old = {
            let mut st = self.st();
            let epoch = st.ext.server_keys.get(&id).map_or(0, |k| k.epoch) + 1;
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return };
            // Communities never rotate (see `kick_member`).
            if s.file.is_community() { return; }
            let (r, new) = server::make_rekey(&s.file, &self.identity, epoch);
            let sealed_old = s.file.seal(&Packet::Rekey(r.clone())); // members still on the old key can read it
            let old = s.file.key;
            if let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) { s.file.key = new; }
            let ks = st.ext.server_keys.entry(id).or_default();
            ks.epoch = epoch; ks.old.push(old); ks.rekey = Some(r);
            if ks.old.len() > 8 { ks.old.remove(0); }
            sealed_old
        };
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        tracing::warn!("server key rotated");
        tokio::spawn(async move {
            let me = self.identity.public();
            let members: Vec<Member> = self.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.members().into_iter().filter(|m| m.id != me).collect()).unwrap_or_default();
            for m in members { let i = self.clone(); let f = sealed_old.clone(); tokio::spawn(async move { let _ = i.push_frames_with(id, &m, vec![f], true).await; }); }
            let _ = self.publish_bulletin(id).await;
            self.sync_server(id, true).await;
        });
    }

    /// Anarchy: tell the creator's Google Drive about a channel I made (if I may comment there).
    pub(crate) fn anarchy_channel_notice(self: Arc<Self>, id: ServerId, mid: [u8; 16]) {
        let can = { let st = self.st(); st.ext6.notice_ok.contains(&id) || st.ext6.drive_notices.unwrap_or(false) };
        if !can { return; }
        let m = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.messages.iter().find(|m| m.id == mid).cloned()) };
        let Some(m) = m else { return };
        tokio::spawn(async move { let _ = self.post_thread_notice_pub(id, &m).await; });
    }
    pub(crate) fn bulletin_name(&self, id: &ServerId) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, &[b"reaper/server-bulletin/".as_slice(), id].concat());
        h.to_hex()[..32].to_string()
    }

    /// Owner: write the bulletin (current settings + newest key rotation) to my cloud, and make sure
    /// members know where it is.
    /// One upload at a time per server (an older one finishing last would overwrite newer content,
    /// and the very first one creates the bulletin key). A change during an upload means one more
    /// upload right after it.
    pub(crate) async fn publish_bulletin(self: &Arc<Self>, id: ServerId) -> Result<(), NodeError> {
        {
            let mut p = self.servers_rt.publishing.lock().unwrap();
            if let Some(again) = p.get_mut(&id) { *again = true; return Ok(()); }
            p.insert(id, false);
        }
        loop {
            // Not more than one upload every 15 s per bulletin: a post, its cloud re-sign, a join and
            // the minute tick used to each re-upload the whole bulletin back to back. Whatever asks in
            // the meantime is merged into the next one (the `publishing` flag above).
            let soon = self.servers_rt.publish_soon.lock().unwrap().remove(&id);
            let gap = if self.fast() || soon { std::time::Duration::ZERO } else { std::time::Duration::from_secs(15) };
            let wait = self.servers_rt.published_at.lock().unwrap().get(&id).map(|t| gap.saturating_sub(t.elapsed()));
            if let Some(w) = wait.filter(|w| !w.is_zero()) { tokio::time::sleep(w).await; }
            let r = self.publish_bulletin_once(id).await;
            self.servers_rt.published_at.lock().unwrap().insert(id, std::time::Instant::now());
            let mut p = self.servers_rt.publishing.lock().unwrap();
            if r.is_ok() && p.get(&id) == Some(&true) { p.insert(id, false); continue; }
            p.remove(&id);
            return r;
        }
    }
    async fn publish_bulletin_once(self: &Arc<Self>, id: ServerId) -> Result<(), NodeError> {
        if self.owner_of(&id) != Some(self.identity.public()) { return Ok(()); }
        // An imported account hasn't pulled its servers back yet: publishing now would overwrite the
        // live bulletin with the stripped-down copy.
        if self.restore_pending() { return Err(NodeError::other("restoring the account from the cloud first")); }
        let store = self.store.read().unwrap().clone().ok_or(crate::backup::BackupError::NotLinked)?;
        let images = self.bulletin_images(id);
        let my_pic = self.my_member_pic(id);
        let my_card = self.my_member_card();
        let repos = self.repo_refs_for_bulletin(id);
        // Google Drive: the comment boards members leave notices on (made once; listed below).
        self.ensure_boards(id).await;
        let (head, key, have_ep) = {
            let mut st = self.st();
            let rekey = st.ext.server_keys.get(&id).and_then(|k| k.rekey.clone());
            let key = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.1)).unwrap_or_else(|| { let mut k = [0u8; 32]; rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut k); k });
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return Ok(()) };
            let mut extra = self.bulletin_extra_of(&st, id);
            // Only the image INDEX goes in the sealed head; the bytes are appended below, from disk.
            extra.images = images.iter().map(|(i, _)| i.clone()).collect();
            extra.pics = my_pic.into_iter().collect();
            extra.cards = my_card.into_iter().collect();
            extra.repos = repos;
            extra.deletes = st.ext7.get(&del_key(&id)).unwrap_or_default();
            let head = BulletinFile::make(&self.identity, &s.file, rekey, now()).seal_with_extra(&key, &extra);
            let have = st.ext.server_keys.entry(id).or_default().bulletin.is_some();
            (head, key, have)
        };
        let name = self.bulletin_name(&id);
        // Build the bulletin ON DISK ([head_len][head][sealed image chunks]) and upload it streamed,
        // so the host never holds the images (or the whole bulletin) in memory either.
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = std::env::temp_dir().join(format!("anarchia-bul-{hex}.tmp"));
        {
            // (Sealing images is CPU and disk work: off the async workers, which also carry Tor.)
            let (t2, h2, i2) = (tmp.clone(), head.clone(), images.clone());
            tokio::task::spawn_blocking(move || build_bulletin_file(&t2, &h2, &i2, &key)).await
                .map_err(|e| NodeError::other(format!("building bulletin: {e}")))?
                .map_err(|e| NodeError::other(format!("building bulletin: {e}")))?;
        }
        let put = store.put_file(&crate::boards::folder_of(&id), &name, &tmp).await;
        let _ = std::fs::remove_file(&tmp);
        put?;
        if !have_ep {
            // Commentable (Google Drive): community members leave notices on it (see `community`).
            // If I turned the master comment switch off, share it read-only instead (no notices).
            let ep = if self.comments_allowed() { store.share_commentable(&name).await? } else { store.share(&name).await? };
            let sig = server::sign_bulletin_link(&self.identity, &id, &ep, &key);
            self.st().ext.server_keys.entry(id).or_default().bulletin = Some((ep, key, sig));
            self.save();
            self.touch(id);
            self.sync_server(id, true).await;
        }
        Ok(())
    }

    /// A rotation from the owner: switch to the new key if it's newer than mine and has a box for me.
    fn adopt_rekey(&self, id: ServerId, r: &Rekey) -> bool {
        let Some(owner) = self.owner_of(&id) else { return false };
        if r.server != id || owner == self.identity.public() { return false; }
        if self.st().ext.server_keys.get(&id).map_or(false, |k| k.epoch >= r.epoch) { return false; }
        let Some(new) = server::open_rekey(&owner, &self.identity, r) else { return false };
        {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return false };
            let old = s.file.key;
            s.file.key = new;
            let ks = st.ext.server_keys.entry(id).or_default();
            ks.epoch = r.epoch; ks.old.push(old);
            if ks.old.len() > 8 { ks.old.remove(0); }
        }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        true
    }

    /// Open a server packet with the current key, or (for a rotation only) with an older one.
    fn open_packet(&self, id: ServerId, data: &[u8]) -> Option<(Packet, bool)> {
        let st = self.st();
        let s = st.servers.iter().find(|s| s.file.id() == id)?;
        if let Ok(p) = s.file.open(data) { return Some((p, false)); }
        st.ext.server_keys.get(&id)?.old.iter().rev().find_map(|k| server::open_with(k, data).ok()).map(|p| (p, true))
    }

    /// Members: read the owner's bulletin now and then (that's how a member who was offline during a
    /// kick gets the new key, and how settings reach people while the owner is offline).
    pub(crate) async fn poll_bulletins(self: &Arc<Self>) {
        let Some(reader) = self.cfg.backup_reader.clone() else { return };
        let t = now();
        let me = self.identity.public();
        let todo: Vec<(ServerId, PublicId, reaper_core::mailbox::Endpoint, [u8; 32])> = {
            let st = self.st();
            let mut polled = self.servers_rt.polled.lock().unwrap();
            st.servers.iter().filter(|s| !s.left && s.file.meta.owner != me).filter_map(|s| {
                let (ep, key, _) = st.ext.server_keys.get(&s.file.id())?.bulletin.clone()?;
                let id = s.file.id();
                // The host is uploading something to the cloud for a recent post: look again soon, so
                // its cloud copy shows up in seconds rather than minutes.
                let waiting = s.file.messages.iter().rev().take(50).any(|m| m.author == s.file.meta.owner && server::ServerAtt::split(&m.body).1.iter().any(|a| a.cloud_pending()));
                // (Servers not on screen: every 5 minutes.)
                let on_screen = self.threads.viewing.lock().unwrap().map_or(false, |v| v.0 == id);
                let every = if self.fast() { 1 } else if waiting { 15 } else if on_screen { BULLETIN_POLL_SECS } else { BULLETIN_POLL_SECS * 5 / 2 };
                if polled.get(&id).map_or(false, |p| t.saturating_sub(*p) < every) { return None; }
                polled.insert(id, t);
                Some((id, s.file.meta.owner, ep, key))
            }).collect()
        };
        for (id, owner, ep, key) in todo {
            let Ok(Some((b, extra, head_end))) = crate::community::pull_bulletin_head(&*reader, &ep, &key, id, owner).await else { continue };
            if let Some(r) = &b.rekey { if self.adopt_rekey(id, r) { let me2 = self.clone(); tokio::spawn(async move { me2.sync_server(id, true).await; }); } }
            let at = b.at;
            let imgs = extra.images.clone();
            self.on_remote_meta(id, b.meta);
            self.apply_bulletin_extra(id, at, extra).await;
            // Stream the bulletin's images straight to disk (never whole in RAM); only the ones we
            // don't already have, a window at a time.
            if head_end != u64::MAX && !imgs.is_empty() { self.stream_bulletin_images(id, &ep, key, &imgs, head_end).await; }
        }
    }

    /// Owner: servers made before the bulletin existed get one as soon as a cloud account is linked.
    pub(crate) async fn ensure_bulletins(self: &Arc<Self>) {
        if self.store.read().unwrap().is_none() { return; }
        let me = self.identity.public();
        let ids: Vec<ServerId> = { let st = self.st(); st.servers.iter().filter(|s| !s.left && s.file.meta.owner == me && st.ext.server_keys.get(&s.file.id()).map_or(true, |k| k.bulletin.is_none())).map(|s| s.file.id()).collect() };
        for id in ids { if let Err(e) = self.publish_bulletin(id).await { tracing::warn!("server bulletin: {e}"); } }
    }

    fn import_server(self: Arc<Self>, f: ServerFile) -> Result<ServerId, NodeError> {
        let id = f.id();
        let me = self.identity.public();
        if f.is_banned(&me) { return Err(NodeError::other("you were banned from this server")); }
        if let Some(b) = f.bulletin.clone() {
            let mut st = self.st();
            let ks = st.ext.server_keys.entry(id).or_default();
            if ks.bulletin.is_none() { ks.bulletin = Some(b); }
        }
        let exists = self.st().servers.iter().any(|s| s.file.id() == id);
        if exists {
            {
                let mut st = self.st();
                let s = st.servers.iter_mut().find(|s| s.file.id() == id).unwrap();
                if accept_meta(&s.file.meta, &f.meta) { s.file.meta = f.meta.clone(); }
                s.file.merge_tickets(f.tickets.clone());
                if let Some(l) = &f.layout { if s.file.accept_layout(l) { s.file.layout = Some(l.clone()); } }
                s.file.merge(f.messages.clone());
                s.left = false;
            }
        } else {
            if !f.has_room_for(&me) { return Err(NodeError::other(format!("this server is full ({} members max)", server::MAX_MEMBERS))); }
            let mut ss = ServerState { file: f, muted: false, last_read: HashMap::new(), synced: HashMap::new(), mentions: vec![], left: false };
            for c in &ss.file.channels() { ss.last_read.insert(c.id, ss.file.messages.iter().filter(|m| m.channel == c.id).map(|m| m.sent_at).max().unwrap_or(0)); }
            self.st().servers.push(ss);
        }
        self.save();
        // Holding the file = invited: publish my own (signed) member ticket.
        self.self_entry_edit(id)?;
        // A community: write my member file and say I'm here (a notice on the host's bulletin if
        // I can, else handed to a few members; the host last).
        // Anarchy, on Google Drive: "I joined" as a comment on the creator's file (if I may comment there).
        if !exists && server::anarchy_limit(&id).is_some() { let i = self.clone(); tokio::spawn(async move { i.post_notice(id).await; }); }
        if let Some(owner) = self.community_owner(&id) {
            self.feed_dirty(id);
            // New here: announce myself to the members listed in the host's bulletin (paced, the
            // host last) and get what I'm missing from them.
            if !exists && owner != me { let i = self.clone(); tokio::spawn(async move { i.join_announce(id).await; }); }
        }
        self.touch(id);
        self.emit(Event::Server(id));
        let me2 = self.clone();
        tokio::spawn(async move { me2.sync_server(id, true).await });
        Ok(id)
    }

    /// Join / refresh my name+address in a server (a new self-signed ticket, only if something changed).
    fn self_entry_edit(self: &Arc<Self>, id: ServerId) -> Result<(), NodeError> {
        let me = self.identity.public();
        let name = { let st = self.st(); st.ext6.server_names.get(&id).cloned().unwrap_or_else(|| st.profile.username.clone()) };
        let onion = self.my_member_onion();
        let t = {
            let mut st = self.st();
            let s = st.servers.iter_mut().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?;
            if s.file.meta.banned.contains(&me) { return Err(NodeError::other("you were banned from this server")); }
            if !s.file.has_room_for(&me) { return Err(NodeError::other(format!("this server is full ({} members max)", server::MAX_MEMBERS))); }
            let prev = s.file.ticket_of(&me).cloned();
            let onion = if onion.is_empty() { prev.as_ref().map(|p| p.member.onion.clone()).unwrap_or_default() } else { onion };
            if prev.as_ref().map_or(false, |p| !p.left && p.member.name == name && p.member.onion == onion) { return Ok(()); }
            let t = s.file.ticket(&self.identity, &name, &onion, now(), false);
            s.file.merge_tickets(vec![t.clone()]);
            t
        };
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        let me2 = self.clone();
        tokio::spawn(async move { me2.broadcast_packet(id, Packet::Tickets(vec![t])).await; });
        Ok(())
    }

    pub(crate) fn update_my_server_entries(self: Arc<Self>) {
        let me = self.identity.public();
        let (name, onion) = (self.my_name(), self.my_member_onion());
        if onion.is_empty() { return; }
        let todo: Vec<ServerId> = self.st().servers.iter().filter(|s| !s.left)
            .filter(|s| s.file.ticket_of(&me).map_or(false, |m| !m.left && (m.member.name != name || m.member.onion != onion))).map(|s| s.file.id()).collect();
        for id in todo { let _ = self.self_entry_edit(id); }
    }

    /// Take a (verified, allowed) new meta and push it to everyone.
    fn adopt_meta(self: Arc<Self>, id: ServerId, meta: ServerMeta) {
        {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            s.file.meta = meta;
            s.file.trim();
        }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        tokio::spawn(async move { self.sync_server(id, true).await });
    }

    /// Someone else's meta arrived.
    pub(crate) fn on_remote_meta_pub(self: &Arc<Self>, id: ServerId, meta: ServerMeta) { self.on_remote_meta(id, meta) }
    fn on_remote_meta(self: &Arc<Self>, id: ServerId, meta: ServerMeta) {
        let me = self.identity.public();
        let banned = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            if !accept_meta(&s.file.meta, &meta) { return; }
            s.file.meta = meta;
            s.file.trim();
            s.file.is_banned(&me)
        };
        if banned { self.drop_server(id, "You were removed from this server."); return; }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
    }

    fn drop_server(&self, id: ServerId, why: &str) {
        let name = self.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.meta.name.clone()).unwrap_or_default();
        self.st().servers.retain(|s| s.file.id() != id);
        self.save();
        self.emit(Event::Server(id));
        self.emit(Event::Notify { title: name, body: why.into(), ping: true, from: None });
    }

    fn on_remote_tickets(self: &Arc<Self>, id: ServerId, ts: Vec<MemberTicket>) {
        let me = self.identity.public();
        let lost_seat = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            if !s.file.merge_tickets(ts) { return; }
            // More than 5 joined at once and I was one of the last: give the seat back.
            s.file.ticket_of(&me).map_or(false, |t| !t.left) && !s.file.is_member(&me)
        };
        if lost_seat {
            let t = { let mut st = self.st(); let name = st.ext6.server_names.get(&id).cloned().unwrap_or_else(|| st.profile.username.clone()); let s = st.servers.iter_mut().find(|s| s.file.id() == id).unwrap(); let t = s.file.ticket(&self.identity, &name, "", now(), true); s.file.merge_tickets(vec![t.clone()]); t };
            let me2 = self.clone();
            tokio::spawn(async move { me2.broadcast_packet(id, Packet::Tickets(vec![t])).await; me2.drop_server(id, &format!("This server filled up ({} members max) before you could join.", server::MAX_MEMBERS)); });
            return;
        }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
    }

    fn on_remote_msgs(self: &Arc<Self>, id: ServerId, msgs: Vec<ServerMsg>) { self.on_remote_msgs_ex(id, msgs, false) }
    /// From the host (bulletin, or the host's own connection): see `ServerFile::merge_from_host`.
    pub(crate) fn on_host_msgs(self: &Arc<Self>, id: ServerId, msgs: Vec<ServerMsg>) { self.on_remote_msgs_ex(id, msgs, true) }
    fn on_remote_msgs_ex(self: &Arc<Self>, id: ServerId, mut msgs: Vec<ServerMsg>, vouched: bool) {
        let dels = self.deletes_of(&id);
        if server::anarchy_limit(&id).is_some() {
            // Anarchy: only a post's own author can delete it, and never a category.
            msgs.retain(|m| server::anarchy_undeletable(&m.body) || !dels.iter().any(|d| d.0 == m.id && d.1 == m.author));
        } else {
            let gone: HashSet<[u8; 16]> = dels.into_iter().map(|d| d.0).collect();
            msgs.retain(|m| !gone.contains(&m.id));
        }
        let me = self.identity.public();
        let my_name = self.my_name();
        let my_server_name = { let st = self.st(); st.ext6.server_names.get(&id).cloned() };
        let pings = |body: &str| mentions(body, &my_name) || my_server_name.as_deref().map_or(false, |n| mentions(body, n));
        // People I blocked never ping me or notify me (their posts still show where the server shows them).
        let blocked: HashSet<PublicId> = self.st().contacts.values().filter(|c| c.blocked).map(|c| c.id).collect();
        let threads_muted = self.threads_muted_in(&id);
        let (fresh, name, community, thread_news) = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            let fresh = if vouched { s.file.merge_from_host(msgs) } else { s.file.merge(msgs) };
            let fresh: Vec<ServerMsg> = fresh.into_iter().filter(|m| m.author != me).collect();
            {
                let t = now();
                let mut a = self.servers_rt.arrived.lock().unwrap();
                for m in &fresh { if m.sent_at.saturating_add(600) < t { a.insert(m.id, t); } }
                if a.len() > 100_000 { a.retain(|_, at| t.saturating_sub(*at) < 86_400); }
            }
            for m in &fresh { if (pings(&m.body) && !blocked.contains(&m.author)) && !s.mentions.contains(&m.id) { s.mentions.push(m.id); } }
            // Inbox: replies in threads I'm part of (started or wrote in), and pings anywhere.
            let mut news: Vec<(ServerMsg, bool)> = vec![];
            for m in &fresh {
                let ping = pings(&m.body) && !blocked.contains(&m.author);
                let mine_thread = s.file.thread_of(&m.channel).map_or(false, |st_m| st_m.author == me || s.file.messages.iter().any(|x| x.channel == m.channel && x.author == me));
                if ping || (mine_thread && !threads_muted) { news.push((m.clone(), ping)); }
            }
            (fresh, s.file.meta.name.clone(), s.file.is_community(), news)
        };
        if fresh.is_empty() { return; }
        if community && self.community_owner(&id) == Some(me) {
            let new_thread = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map_or(false, |s| { let ch = s.file.channels(); fresh.iter().any(|m| ch.iter().any(|c| c.id == m.channel && server::is_thread_channel(&c.name)) && !s.file.p2p_only(m)) }) };
            if new_thread { let i = self.clone(); tokio::spawn(async move { let _ = i.publish_bulletin(id).await; }); }
        }
        if !thread_news.is_empty() { self.add_to_inbox(id, &thread_news); }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        for m in fresh.iter().rev().take(3) {
            // Only an actual mention of me notifies for a server. Plain messages and thread replies
            // no longer push a notification — they still show as unread and in the thread inbox.
            // Suppress during the startup grace window so reopening doesn't re-pop old mentions.
            if self.startup_catchup(m.sent_at) { continue; }
            let ping = pings(&m.body) && !blocked.contains(&m.author);
            if ping { self.emit(Event::Notify { title: format!("{} — {}", name, m.author_name), body: { let (t, atts) = server::ServerAtt::split(&m.body); let mut b = t; for x in atts { b.push_str(&format!(" 📎 {}", x.name)); } b.trim().chars().take(140).collect() }, ping, from: Some(m.author) }); }
        }
    }

    /// Ok = accept the stream. Err(Some(frame)) = they hold the key but are banned: answer with the
    /// current settings (which tell them so) and close.
    /// Ok(trusted): see `Kind::Server`. A hello with a bad signature is refused outright.
    pub(crate) fn server_hi_check(&self, server: &ServerId, from: &PublicId, proof: &[u8; 32], trailer: &[u8]) -> Result<bool, Option<Vec<u8>>> {
        use reaper_core::protocol::{check_server_hi_trailer, HiSig};
        let sig = check_server_hi_trailer(trailer, server, from, &self.identity.public());
        if sig == HiSig::Invalid { return Err(None); }
        let mut st = self.st();
        let Some(s) = st.servers.iter().find(|s| &s.file.id() == server && !s.left) else { return Err(None) };
        let same = |want: [u8; 32]| want.iter().zip(proof.iter()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
        // Another device of mine (it signed): it only gets files this way; the rest goes device to device.
        if from == &self.identity.public() { return if matches!(sig, HiSig::Valid) && same(s.file.proof(from)) { Ok(false) } else { Err(None) }; }
        if same(s.file.proof(from)) {
            if s.file.is_banned(from) { return Err(Some(s.file.seal(&Packet::Meta(s.file.meta.clone())))); }
            // Once someone has signed a hello, an unsigned one in their name is a member posing as
            // them: it still syncs (everything that matters there is signed) but can't speak for them.
            let mut signers: HashSet<PublicId> = st.ext7.get(HI_SIGNERS).unwrap_or_default();
            let trusted = match sig {
                HiSig::Valid => { if signers.insert(*from) { st.ext7.set(HI_SIGNERS, &signers); drop(st); self.save(); } true }
                _ => !signers.contains(from),
            };
            return Ok(trusted);
        }
        // They prove it with an older key: they missed a rotation (or were kicked). Answer with that key:
        // a banned person learns they're banned; a member gets the rotation and can retry.
        let ks = st.ext.server_keys.get(server).ok_or(None)?;
        let old = ks.old.iter().find(|k| { let mut f = s.file.clone(); f.key = **k; same(f.proof(from)) }).ok_or(None)?;
        if s.file.is_banned(from) { return Err(Some(server::seal_with(old, &Packet::Meta(s.file.meta.clone())))); }
        let r = ks.rekey.clone().ok_or(None)?;
        Err(Some(server::seal_with(old, &Packet::Rekey(r))))
    }

    /// One sealed packet from a member. `false` closes the stream.
    pub(crate) async fn on_server_frame(self: &Arc<Self>, id: ServerId, from: PublicId, trusted: bool, data: &[u8], conn: &Arc<Conn>) -> bool {
        let Some((pkt, old_key)) = self.open_packet(id, data) else { return false };
        if old_key && !matches!(pkt, Packet::Rekey(_) | Packet::Done) { return true; } // nothing else is accepted on an old key
        // Not proven to be `from` (see `Kind::Server`): only what carries its own signature, and
        // nothing that speaks for them (voice, video, presence, rosters, the host's vouching).
        if !trusted && !matches!(pkt, Packet::Meta(_) | Packet::Tickets(_) | Packet::Msgs(_) | Packet::Delete { .. } | Packet::Done | Packet::Rekey(_)
            | Packet::Bulletin { .. } | Packet::Mailbox(_) | Packet::Layout(_) | Packet::Pic(_) | Packet::Card(_) | Packet::Joined { .. } | Packet::FileReq { .. } | Packet::HistoryHead(_)) {
            return true;
        }
        self.servers_rt.seen.lock().unwrap().insert(from, now());
        match pkt {
            Packet::VoiceState { channel, joined } => self.on_voice_state(id, from, channel, joined),
            Packet::Voice { channel, seq, data } => self.on_voice(id, from, channel, seq, data),
            Packet::VoiceAsk => self.on_voice_ask(id, from),
            Packet::VoiceRoster(list) => self.on_voice_roster(id, from, list),
            Packet::Rekey(r) => { if self.adopt_rekey(id, &r) { let me = self.clone(); tokio::spawn(async move { me.sync_server(id, true).await; }); } }
            Packet::Bulletin { ep, key, sig } => {
                let ok = self.owner_of(&id).map_or(false, |o| server::verify_bulletin_link(&o, &id, &ep, &key, &sig));
                let changed = ok && self.st().ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref()).map_or(true, |b| b.0 != ep || b.1 != key);
                if changed { self.st().ext.server_keys.entry(id).or_default().bulletin = Some((ep, key, sig)); self.save(); }
            }
            Packet::Meta(m) => self.on_remote_meta(id, m),
            Packet::Tickets(ts) => self.on_remote_tickets(id, ts),
            Packet::Msgs(ms) => { if trusted && self.owner_of(&id) == Some(from) { self.on_host_msgs(id, ms) } else { self.on_remote_msgs(id, ms) } }
            Packet::Delete { id: mid, author, sig } => { self.apply_delete(id, mid, author, &sig); }
            Packet::Done => {
                // Anarchy: someone without a seat (the member limit was reached before they joined)
                // gets the member list, so their copy sees it's full too.
                let seats = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id && s.file.is_anarchy() && !s.file.is_member(&from)).map(|s| s.file.seal(&Packet::Tickets(s.file.tickets.clone()))) };
                if let Some(f) = seats { let _ = self.send_wire(conn, &Wire::ServerFrame(f)).await; }
                let reply = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::Done)) };
                if let Some(r) = reply { let _ = self.send_wire(conn, &Wire::ServerFrame(r)).await; }
                // They're online now: if I have anything newer for them, push it back (not in a
                // community: there the owner's bulletin is how members catch up).
                // They just reached me, so they're reachable: forget any backoff for them.
                self.servers_rt.retry.lock().unwrap().remove(&(id, from));
                match self.community_owner(&id) {
                    None => { let me = self.clone(); tokio::spawn(async move { me.sync_member(id, from, false).await; }); }
                    // Community owner: just tell them where the bulletin is (that's how they catch up).
                    Some(o) if o == self.identity.public() => {
                        let frame = { let st = self.st(); st.ext.server_keys.get(&id).and_then(|k| k.bulletin.clone()).and_then(|(ep, key, sig)| st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::Bulletin { ep, key, sig }))) };
                        let member = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.member(&from)) };
                        if let (Some(f), Some(m)) = (frame, member) { let me = self.clone(); tokio::spawn(async move { let _ = me.push_frames(id, &m, vec![f]).await; }); }
                    }
                    // A member: someone I've never synced with (e.g. they just joined and said hello):
                    // send them what they don't have yet. Once per person, and not while I'm busy.
                    Some(_) => {
                        let first = self.st().servers.iter().find(|s| s.file.id() == id).map_or(false, |s| !s.synced.contains_key(&from));
                        if first && !self.servers_busy() { let me = self.clone(); tokio::spawn(async move { me.sync_member(id, from, false).await; }); }
                    }
                }
                return false;
            }
            Packet::ThreadPresence { thread, open } => self.on_thread_presence(id, from, thread, open).await,
            Packet::ThreadRoster { thread, open, full } => self.on_thread_roster(id, from, thread, open, full).await,
            Packet::ThreadKnown { thread, open } => self.on_thread_known(id, from, thread, open).await,
            Packet::PingInbox(l) => self.on_ping_inbox(id, from, l),
            Packet::GitFollow { channel, on } => self.on_git_follow(id, from, channel, on).await,
            Packet::GitRefs { channel, refs } => self.on_git_refs(id, from, channel, refs).await,
            Packet::GitWant { channel, wants, haves } => self.on_git_want(id, from, channel, wants, haves).await,
            Packet::GitObjects { channel, objs } => self.on_git_objects(id, from, channel, objs),
            Packet::Mailbox(link) => { if link.member == from { self.add_mailbox_link(id, link); } }
            Packet::Layout(l) => self.on_remote_layout(id, l),
            Packet::FileReq { att, start } => { self.serve_server_file(id, from, conn, att, start).await; return false; }
            Packet::FileData { .. } | Packet::FileGone { .. } => {}
            Packet::Pic(p) => { if self.take_member_pic(p) { self.emit(Event::Server(id)); } }
            Packet::ThreadPeek { thread } => {
                let reply = self.peek_answer(id, from, thread);
                let frame = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&reply)) };
                if let Some(f) = frame { let _ = self.send_wire(conn, &Wire::ServerFrame(f)).await; }
                return false; // that's all: close
            }
            Packet::ThreadPeekReply { .. } | Packet::Older { .. } | Packet::HistoryData(_) => {}
            Packet::HistoryHead(h) => self.on_history_head(id, h),
            Packet::HistoryReq(want) => {
                let blobs = self.hist_answer(id, &want);
                let rate = self.st().ext6.up_kbps;
                self.limits.up.take(blobs.iter().map(|b| b.len()).sum(), rate).await;
                let frame = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::HistoryData(blobs))) };
                if let Some(f) = frame { let _ = self.send_wire(conn, &Wire::ServerFrame(f)).await; }
                return false;
            }
            Packet::OlderReq { channel, before } => {
                let frame = self.older_answer(id, from, channel, before);
                if let Some(f) = frame { let _ = self.send_wire(conn, &Wire::ServerFrame(f)).await; }
                return false;
            }
            Packet::RelayThread(m) => self.on_relay_thread(id, from, m),
            Packet::GroupMedia { channel, track, seq, data } => self.on_group_media(id, from, channel, track, seq, data),
            Packet::Card(c) => { if c.member == from && self.take_member_card(c) { self.emit(Event::Server(id)); } }
            // Someone's "I joined" over P2P: only their own entry counts.
            Packet::Joined { ticket, link } => {
                if ticket.member.id == from && ticket.server == id && ticket.verify().is_ok() { self.on_remote_tickets(id, vec![ticket]); }
                if let Some(l) = link.filter(|l| l.member == from) { self.add_mailbox_link(id, l); }
            }
            Packet::Bye => { self.servers_rt.seen.lock().unwrap().remove(&from); self.emit(Event::Server(id)); return false; }
        }
        true
    }

    pub(crate) async fn sync_all_servers(self: &Arc<Self>, force: bool) {
        let ids: Vec<ServerId> = self.st().servers.iter().filter(|s| !s.left).map(|s| s.file.id()).collect();
        for id in ids { self.sync_server(id, force).await; }
    }
    async fn sync_server(self: &Arc<Self>, id: ServerId, force: bool) {
        let me = self.identity.public();
        let members: Vec<PublicId> = match self.community_owner(&id) {
            // Community: nobody syncs with everybody. Moderators send their changes to the owner (for
            // the bulletin); everyone else's posts go to the thread's people and their own cloud.
            // (A member whose invite didn't say where the bulletin is asks the owner, once.)
            Some(o) => {
                let st = self.st();
                let moderator = st.servers.iter().any(|s| s.file.id() == id && s.file.perms_of(&me) != 0);
                let lost = st.ext.server_keys.get(&id).map_or(true, |k| k.bulletin.is_none());
                if o != me && (moderator || lost) { vec![o] } else { vec![] }
            }
            // (Anarchy: only my peers, at most 30; posts spread from them.)
            None => self.st().servers.iter().find(|s| s.file.id() == id).map(|s| { let peers = self.anarchy_peers(&s.file); s.file.members().iter().map(|m| m.id).filter(|m| *m != me && peers.as_ref().map_or(true, |p| p.contains(m))).collect() }).unwrap_or_default(),
        };
        for m in members {
            if force { self.servers_rt.retry.lock().unwrap().remove(&(id, m)); }
            let i = self.clone();
            tokio::spawn(async move { i.sync_member(id, m, force).await; });
        }
    }
    async fn broadcast_packet(self: &Arc<Self>, id: ServerId, pkt: Packet) {
        let me = self.identity.public();
        let targets: Vec<(Member, Vec<u8>)> = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return };
            let owner = s.file.meta.owner;
            let community = s.file.is_community();
            // Community: only to the owner (everyone else gets it through the bulletin).
            let peers = self.anarchy_peers(&s.file);
            s.file.members().into_iter().filter(|m| m.id != me && (!community || m.id == owner) && peers.as_ref().map_or(true, |p| p.contains(&m.id))).map(|m| { let d = s.file.seal(&pkt); (m, d) }).collect()
        };
        let futs = targets.into_iter().map(|(m, data)| { let i = self.clone(); async move { let _ = i.push_frames(id, &m, vec![data]).await; } });
        futures_join(futs).await;
        self.touch(id);
    }

    /// Push my copy of a server to one member if they're behind (or `force`).
    async fn sync_member(self: &Arc<Self>, id: ServerId, who: PublicId, force: bool) {
        let t = now();
        let changed = self.servers_rt.changed.lock().unwrap().get(&id).copied().unwrap_or(t);
        // (Before taking the state lock: building my picture takes it too.)
        let my_pic = self.my_member_pic(id).filter(|p| !self.pics.sent.lock().unwrap().contains(&(id, who, p.at)));
        let my_card = self.my_member_card().filter(|c| !self.pics.cards_sent.lock().unwrap().contains(&(id, who, c.at)));
        let (member, frames) = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id && !s.left) else { return };
            let Some(m) = s.file.member(&who) else { return };
            if !force && s.synced.get(&who).map_or(false, |x| *x >= changed) { return; }
            let mut frames = vec![s.file.seal(&Packet::Meta(s.file.meta.clone())), s.file.seal(&Packet::Tickets(s.file.tickets.clone()))];
            if let Some((ep, key, sig)) = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.clone()) { frames.push(s.file.seal(&Packet::Bulletin { ep, key, sig })); }
            if let Some(l) = &s.file.layout { frames.push(s.file.seal(&Packet::Layout(l.clone()))); }
            if let Some(p) = &my_pic { frames.push(s.file.seal(&Packet::Pic(p.clone()))); }
            if let Some(c) = &my_card { frames.push(s.file.seal(&Packet::Card(c.clone()))); }
            // Friends-only threads only go to my friends (they pass them on to theirs).
            let friend = st.contacts.get(&who).map_or(false, |c| c.request == FriendState::Accepted && !c.blocked);
            let mut msgs: Vec<ServerMsg> = s.file.messages.iter().filter(|m| friend || s.file.lock_of(m) != server::ThreadLock::Friends).cloned().collect();
            if !s.file.is_community() {
                // The newest 100 per channel, and everything that's new since their last sync. Older
                // ones stay here (devices keep everything) until they ask (`Older`).
                let since = s.synced.get(&who).map(|t| t.saturating_sub(600));
                let recent: HashSet<[u8; 16]> = s.file.for_cloud(msgs.clone()).iter().map(|m| m.id).collect();
                let arrived = self.servers_rt.arrived.lock().unwrap();
                msgs.retain(|m| recent.contains(&m.id) || since.map_or(false, |since| m.sent_at >= since || arrived.get(&m.id).map_or(false, |at| *at >= since)));
            } else {
                // Community (P2P sync from the host): never locked/friends-only threads, and only
                // what's new since their last sync (the first time: the newest 100 per channel).
                let since = s.synced.get(&who).copied().unwrap_or(0).saturating_sub(600);
                msgs.retain(|m| !s.file.p2p_only(m) && server::thread_lock(&m.body) != server::ThreadLock::Friends && m.sent_at >= since);
                if since == 0 { msgs = s.file.for_cloud(msgs); }
                // Member entries: the same 100 the bulletin lists.
                frames[1] = s.file.seal(&Packet::Tickets(self.listed_tickets(&s.file)));
            }
            for batch in server::msg_batches(&msgs, 150) { frames.push(s.file.seal(&Packet::Msgs(batch))); }
            let dels: Vec<([u8; 16], PublicId, Vec<u8>)> = st.ext7.get(&del_key(&id)).unwrap_or_default();
            for (mid, author, sig) in dels.into_iter().rev().take(200) { frames.push(s.file.seal(&Packet::Delete { id: mid, author, sig })); }
            frames.push(s.file.seal(&Packet::Done));
            (m, frames)
        };
        if member.onion.is_empty() { return; }
        if let Some((_, at)) = self.servers_rt.retry.lock().unwrap().get(&(id, who)) { if !force && t < *at { return; } }
        if !self.servers_rt.busy.lock().unwrap().insert((id, who)) { return; }
        let ok = self.push_frames(id, &member, frames).await;
        self.servers_rt.busy.lock().unwrap().remove(&(id, who));
        if ok {
            // Only what was in these frames: a picture or card changed meanwhile (its forced sync
            // found this one running and was skipped) still goes with the next sync.
            if let Some(p) = &my_pic { self.pics.sent.lock().unwrap().insert((id, who, p.at)); }
            if let Some(c) = &my_card { self.pics.cards_sent.lock().unwrap().insert((id, who, c.at)); }
            self.servers_rt.retry.lock().unwrap().remove(&(id, who));
            self.servers_rt.seen.lock().unwrap().insert(who, now());
            self.hist_tell(id, &member);
            // Where my pings can wait (if I share it): once per member per run, on its own (an app
            // too old to know it then just drops that one packet).
            let inbox = { let st = self.st(); if st.ext7.get::<bool>(crate::community::PING_INBOX_ON).unwrap_or(false) { st.ext7.get::<reaper_core::mailbox::Endpoint>("inbox_ep") } else { None } };
            if let Some(ep) = inbox {
                if self.threads.inbox_sent.lock().unwrap().insert((id, who)) {
                    let f = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::PingInbox(server::MailboxLink::new(&self.identity, id, ep)))) };
                    if let Some(f) = f { let (i, m) = (self.clone(), member.clone()); tokio::spawn(async move { let _ = i.push_frames(id, &m, vec![f]).await; }); }
                }
            }
            if let Some(s) = self.st().servers.iter_mut().find(|s| s.file.id() == id) { s.synced.insert(who, changed); }
            self.save();
        } else {
            let mut r = self.servers_rt.retry.lock().unwrap();
            let e = r.entry((id, who)).or_insert((0, 0));
            e.0 = (e.0 + 1).min(5);
            // (Test runs tick fast: retry within seconds there, not minutes.)
            e.1 = now() + (15u64 << e.0).min(if self.fast() { 3 } else { 300 });
        }
    }

    pub(crate) async fn sync_member_pub(self: &Arc<Self>, id: ServerId, who: PublicId) { self.sync_member(id, who, false).await }
    fn inbox_all(&self) -> Vec<InboxItem> { self.st().ext7.get("inbox").unwrap_or_default() }
    pub(crate) fn threads_muted_in(&self, id: &ServerId) -> bool { self.st().ext7.get::<bool>(&format!("threads_muted:{}", hexs(id))).unwrap_or(false) }
    fn add_to_inbox(&self, id: ServerId, news: &[(ServerMsg, bool)]) {
        let items: Vec<InboxItem> = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return };
            news.iter().map(|(m, ping)| {
                let locked = server::is_locked_reply(&m.body);
                let text = if locked { "🔒 (encrypted)".to_string() } else { server::split_reply(&server::ServerAtt::split(&m.body).0).1 };
                let _ = s;
                InboxItem { server: id, channel: m.channel, msg: m.id, author: m.author, name: m.author_name.clone(), snippet: text.lines().next().unwrap_or("").chars().take(120).collect(), at: m.sent_at, ping: *ping, read: false }
            }).collect()
        };
        let mut st = self.st();
        let mut v: Vec<InboxItem> = st.ext7.get("inbox").unwrap_or_default();
        for it in items { if !v.iter().any(|x| x.msg == it.msg) { v.push(it); } }
        v.sort_by_key(|x| x.at);
        if v.len() > INBOX_KEEP { let n = v.len() - INBOX_KEEP; v.drain(..n); }
        st.ext7.set("inbox", &v);
    }
    pub(crate) fn mark_inbox_read(&self, f: impl Fn(&InboxItem) -> bool) {
        let mut st = self.st();
        let mut v: Vec<InboxItem> = st.ext7.get("inbox").unwrap_or_default();
        let mut changed = false;
        for x in v.iter_mut() { if !x.read && f(x) { x.read = true; changed = true; } }
        if changed { st.ext7.set("inbox", &v); }
    }
    /// Deleted messages I know of in a server: (id, who deleted it, signature), newest last.
    pub(crate) fn deletes_of(&self, id: &ServerId) -> Vec<([u8; 16], PublicId, Vec<u8>)> { self.st().ext7.get(&del_key(id)).unwrap_or_default() }
    /// A deletion (mine or someone's): drop the message, remember it so it never comes back, and
    /// pass it on (the bulletin and the P2P sync carry it). True if it removed something here.
    pub(crate) fn apply_delete(self: &Arc<Self>, id: ServerId, mid: [u8; 16], author: PublicId, sig: &[u8]) -> bool {
        if !server::verify_delete(&author, &mid, sig) { return false; }
        let (removed, allowed) = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return false };
            let modr = s.file.can(&author, perm::MANAGE_MESSAGES);
            // Anarchy: categories are never removed.
            if s.file.is_anarchy() && s.file.messages.iter().any(|m| m.id == mid && server::anarchy_undeletable(&m.body)) { return false; }
            let target = s.file.messages.iter().find(|m| m.id == mid).map(|m| m.author);
            // Imported messages belong to nobody here: only moderators remove them.
            if reaper_core::history::discord_msg(&mid).is_some() && !modr { return false; }
            // Allowed: the author, a moderator, or (message not here) remembered anyway in case it arrives later.
            let allowed = target.map_or(true, |a| a == author || modr);
            if !allowed { return false; }
            let n = s.file.messages.len();
            s.file.messages.retain(|m| m.id != mid);
            let removed = n != s.file.messages.len();
            if removed { s.file.trim(); } // a deleted thread starter takes its replies with it
            let mut v: Vec<([u8; 16], PublicId, Vec<u8>)> = st.ext7.get(&del_key(&id)).unwrap_or_default();
            let fresh = !v.iter().any(|d| d.0 == mid);
            if fresh { v.push((mid, author, sig.to_vec())); if v.len() > MAX_DELETES { let k = v.len() - MAX_DELETES; v.drain(..k); } st.ext7.set(&del_key(&id), &v); }
            (removed || (fresh && reaper_core::history::discord_msg(&mid).is_some()), fresh)
        };
        if reaper_core::history::discord_msg(&mid).is_some() { self.hist_drop(id, &mid); }
        if removed || allowed {
            self.save();
            self.touch(id);
            self.emit(Event::Server(id));
            // Host: the bulletin drops it for everyone reading the cloud.
            if self.community_owner(&id) == Some(self.identity.public()) { let i = self.clone(); tokio::spawn(async move { let _ = i.publish_bulletin(id).await; }); }
        }
        removed
    }
    pub(crate) fn servers_rt_changed(&self, id: ServerId) -> u64 { self.servers_rt.changed.lock().unwrap().get(&id).copied().unwrap_or(0) }
    pub(crate) fn servers_rt_retry_blocked(&self, id: ServerId, who: PublicId) -> bool { self.servers_rt.retry.lock().unwrap().get(&(id, who)).map_or(false, |(_, at)| now() < *at) }
    /// A push to `who` failed: back off before the next try.
    /// Same, waiting at most `cap` seconds.
    pub(crate) fn note_retry_cap(&self, id: ServerId, who: PublicId, cap: u64) {
        let mut r = self.servers_rt.retry.lock().unwrap();
        let e = r.entry((id, who)).or_insert((0, 0));
        e.0 = (e.0 + 1).min(5);
        e.1 = now() + (15u64 << e.0).min(if self.fast() { 3 } else { cap });
    }
    /// Members whose copy is older than mine (and not being synced / backing off right now).
    /// Anarchy servers: the members I keep in step with, at most `ANARCHY_PEERS`: my neighbours on a
    /// ring of all members (the same ring for everyone, so it's connected), plus a few far ones that
    /// change every hour (shortcuts). Everything spreads hop by hop. None for other servers.
    pub(crate) fn anarchy_peers(&self, f: &ServerFile) -> Option<std::collections::HashSet<PublicId>> {
        if !f.is_anarchy() { return None; }
        let ms: Vec<PublicId> = f.members().into_iter().map(|m| m.id).collect();
        Some(anarchy_peers_of(&f.id(), &ms, &self.identity.public(), now() / 3600))
    }
    pub(crate) fn members_needing_sync(&self, id: ServerId) -> Vec<PublicId> {
        let t = now();
        let me = self.identity.public();
        let changed = self.servers_rt.changed.lock().unwrap().get(&id).copied().unwrap_or(t);
        let busy = self.servers_rt.busy.lock().unwrap().clone();
        let retry = self.servers_rt.retry.lock().unwrap().clone();
        let st = self.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id && !s.left) else { return vec![] };
        let peers = self.anarchy_peers(&s.file);
        s.file.members().into_iter()
            .filter(|m| peers.as_ref().map_or(true, |p| p.contains(&m.id)))
            .filter(|m| m.id != me && !m.onion.is_empty() && !busy.contains(&(id, m.id)))
            .filter(|m| s.synced.get(&m.id).map_or(true, |x| *x < changed))
            .filter(|m| retry.get(&(id, m.id)).map_or(true, |(_, at)| t >= *at))
            .map(|m| m.id).collect()
    }
    /// The member entries a community shares (owner, people with roles, then the most recently active; 100).
    pub(crate) fn listed_tickets(&self, f: &ServerFile) -> Vec<MemberTicket> {
        let layout = f.layout();
        let mut last: HashMap<PublicId, u64> = HashMap::new();
        for m in &f.messages { let e = last.entry(m.author).or_insert(0); *e = (*e).max(m.sent_at); }
        let mut v: Vec<&MemberTicket> = f.tickets.iter().filter(|t| !t.left && !f.is_banned(&t.member.id)).collect();
        v.sort_by_key(|t| { let pinned = t.member.id == f.meta.owner || !layout.roles_of(&t.member.id).is_empty(); (std::cmp::Reverse(pinned), std::cmp::Reverse(last.get(&t.member.id).copied().unwrap_or(t.joined_at))) });
        v.truncate(100);
        v.into_iter().cloned().collect()
    }
    /// Open a server stream to `m`, write `frames`; if the last one is `Done`, wait for theirs.
    pub(crate) async fn push_frames(self: &Arc<Self>, id: ServerId, m: &Member, frames: Vec<Vec<u8>>) -> bool { self.push_frames_with(id, m, frames, false).await }
    /// `old_key`: prove membership with the previous key (the receiver may not have the new one yet).
    async fn push_frames_with(self: &Arc<Self>, id: ServerId, m: &Member, frames: Vec<Vec<u8>>, old_key: bool) -> bool {
        if self.stopping() { return false; }
        let me = self.identity.public();
        let proof = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return false };
            match st.ext.server_keys.get(&id).and_then(|k| k.old.last()).filter(|_| old_key) {
                Some(k) => { let mut f = s.file.clone(); f.key = *k; f.proof(&me) }
                None => s.file.proof(&me),
            }
        };
        let Some(io) = self.connect_member(&m.onion).await else { return false };
        let (conn, mut rd) = self.new_conn(io);
        if !self.send_server_hi(&conn, id, proof, m.id).await { return false; }
        let n = frames.len();
        // If they close on us (e.g. they answered the hello with a new key or "you're banned"),
        // still read that answer.
        let mut cut = false;
        for f in frames { if !self.send_wire(&conn, &Wire::ServerFrame(f)).await { cut = true; break; } }
        if n == 1 && !cut { return true; } // single packet (delete/meta broadcast): fire and forget
        match timeout(IO_TIMEOUT, read_wire(&mut rd)).await {
            Ok(Ok(Some(Wire::ServerFrame(d)))) => {
                match self.open_packet(id, &d).map(|x| x.0) {
                    Some(Packet::Done) => true,
                    Some(Packet::Meta(m)) => { self.on_remote_meta(id, m); false } // e.g. I've been banned
                    Some(Packet::ThreadPeekReply { thread, msgs, busy }) => { self.on_peek_reply(id, thread, msgs, busy); true }
                    Some(Packet::Older { channel, msgs, more }) => { self.on_older(id, m.id, channel, msgs, more); true }
                    Some(Packet::HistoryData(blobs)) => { self.on_history_data(id, blobs); true }
                    Some(Packet::Rekey(r)) => { if self.adopt_rekey(id, &r) { self.servers_rt.retry.lock().unwrap().remove(&(id, m.id)); } false }
                    // Anarchy: I have no seat (it was full): who does.
                    Some(Packet::Tickets(ts)) => { self.on_remote_tickets(id, ts); true }
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

async fn futures_join<F: std::future::Future<Output = ()>>(futs: impl Iterator<Item = F>) {
    let hs: Vec<_> = futs.map(|f| Box::pin(f)).collect();
    for h in hs { h.await; }
}

/// Where a search hit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place { Dm(PublicId), Channel(ServerId, ChannelId) }

/// One message that matched a search.
#[derive(Clone, Debug)]
pub struct SearchHit { pub place: Place, pub id: [u8; 16], pub author: PublicId, pub author_name: String, pub sent_at: u64, pub body: String }

impl Node {
    /// Find messages containing all the words of `query` (case-insensitive), newest first.
    /// `within`: only that conversation/channel; None = every DM and server channel.
    pub fn search(&self, query: &str, within: Option<Place>, limit: usize) -> Vec<SearchHit> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
        if words.is_empty() { return vec![]; }
        let hit = |b: &str| { let l = b.to_lowercase(); words.iter().all(|w| l.contains(w.as_str())) };
        let i = &self.inner;
        let me = i.identity.public();
        let st = i.st();
        let mut out: Vec<SearchHit> = vec![];
        for m in st.messages.iter().filter(|m| !m.body.is_empty() || !m.attachments.is_empty()) {
            if let Some(p) = within { if p != Place::Dm(m.contact) { continue; } }
            let text = if m.body.is_empty() { m.attachments.iter().map(|a| a.offer.safe_name()).collect::<Vec<_>>().join(" ") } else { m.body.clone() };
            if !hit(&text) { continue; }
            let (author, author_name) = if m.outgoing { (me, st.profile.username.clone()) } else { (m.contact, st.contacts.get(&m.contact).map(|c| c.display_name()).unwrap_or_default()) };
            out.push(SearchHit { place: Place::Dm(m.contact), id: m.id, author, author_name, sent_at: m.sent_at, body: text });
        }
        for s in st.servers.iter().filter(|s| !s.left) {
            for m in &s.file.messages {
                let place = Place::Channel(s.file.id(), m.channel);
                if let Some(p) = within { if p != place { continue; } }
                if hit(&m.body) { out.push(SearchHit { place, id: m.id, author: m.author, author_name: m.author_name.clone(), sent_at: m.sent_at, body: m.body.clone() }); }
            }
        }
        out.sort_by(|a, b| b.sent_at.cmp(&a.sent_at));
        out.truncate(limit);
        out
    }
}

/// `me`'s peers among `members` of anarchy server `sid` (see `Inner::anarchy_peers`); `hour`
/// picks the shortcuts.
pub(crate) fn anarchy_peers_of(sid: &ServerId, members: &[PublicId], me: &PublicId, hour: u64) -> std::collections::HashSet<PublicId> {
    let mut ms: Vec<PublicId> = members.to_vec();
    if !ms.contains(me) { ms.push(*me); }
    if ms.len() <= ANARCHY_PEERS + 1 { return ms.into_iter().filter(|m| m != me).collect(); }
    ms.sort_by_key(|p| *blake3::hash(&[sid.as_slice(), &p.0].concat()).as_bytes());
    let n = ms.len();
    let pos = ms.iter().position(|m| m == me).unwrap_or(0);
    let mut set = std::collections::HashSet::new();
    for d in 1..=ANARCHY_RING { set.insert(ms[(pos + d) % n]); set.insert(ms[(pos + n - d) % n]); }
    let mut far: Vec<PublicId> = ms.iter().copied().filter(|m| m != me && !set.contains(m)).collect();
    far.sort_by_key(|p| *blake3::hash(&[&me.0[..], &p.0, &hour.to_le_bytes()].concat()).as_bytes());
    let room = ANARCHY_PEERS.saturating_sub(set.len());
    set.extend(far.into_iter().take(room));
    set.remove(me);
    set
}

#[cfg(test)]
mod anarchy_peer_tests {
    use super::*;
    #[test]
    fn at_most_30_each_and_everyone_reachable() {
        let sid = reaper_core::server::new_anarchy_id(0);
        for n in [2usize, 31, 32, 300] {
            let ms: Vec<PublicId> = (0..n).map(|_| reaper_core::identity::Identity::generate().public()).collect();
            let peers: HashMap<PublicId, std::collections::HashSet<PublicId>> = ms.iter().map(|m| (*m, anarchy_peers_of(&sid, &ms, m, 7))).collect();
            assert!(peers.values().all(|p| p.len() <= ANARCHY_PEERS), "n={n}: at most {ANARCHY_PEERS} each");
            // Posts go to peers, and anyone a post reaches passes it on: everyone gets it.
            let mut seen = std::collections::HashSet::from([ms[0]]);
            let mut todo = vec![ms[0]];
            while let Some(x) = todo.pop() { for p in &peers[&x] { if seen.insert(*p) { todo.push(*p); } } }
            assert_eq!(seen.len(), n, "n={n}: everyone reached");
            if n <= ANARCHY_PEERS + 1 { assert!(peers.values().all(|p| p.len() == n - 1), "small: everyone with everyone"); }
        }
    }
}
