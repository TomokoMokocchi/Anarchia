//! Servers (up to 5 members), see `reaper_core::server` for the file format and rules.
//!
//! Sync is simple anti-entropy over Tor: whenever my copy of a server changes, I push my metadata
//! and recent messages to every other member on a fresh stream (`Wire::ServerHi` + sealed
//! packets). Receivers merge (dedupe by id, verify signatures, keep the newest 100 per channel)
//! and confirm with `Done`. Members who are offline get it on a later retry, and anyone can relay
//! anyone's messages, so a message reaches everybody as long as SOME member who has it is online
//! at the same time as each of the others.
use crate::node::{now, Event, Inner, Node, NodeError, Conn, mentions, DIAL_TIMEOUT, IO_TIMEOUT};
use crate::state::*;
use crate::transport::read_wire;
use reaper_core::identity::PublicId;
use reaper_core::protocol::Wire;
use reaper_core::server::{self, accept_meta, BulletinFile, Channel, ChannelId, Member, MemberTicket, Packet, Rekey, ServerFile, ServerId, ServerMeta, ServerMsg};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::time::timeout;

#[derive(Default)]
pub(crate) struct ServerRuntime {
    /// When my copy of each server last changed (runtime only; pushes once after every start).
    changed: Mutex<HashMap<ServerId, u64>>,
    retry: Mutex<HashMap<(ServerId, PublicId), (u32, u64)>>,
    busy: Mutex<HashSet<(ServerId, PublicId)>>,
    seen: Mutex<HashMap<PublicId, u64>>,
    /// Last time I read each server's bulletin.
    polled: Mutex<HashMap<ServerId, u64>>,
}

/// How often members re-read the owner's bulletin (settings + key rotations).
const BULLETIN_POLL_SECS: u64 = 120;

impl Node {
    /// Hosting a server needs a linked cloud account: the server's bulletin (settings and key
    /// changes) lives there, so members who were offline still get them later.
    pub fn can_host_servers(&self) -> bool { self.inner.store.read().unwrap().is_some() }

    /// How many times this server's key has been rotated (after kicks), as far as I know.
    pub fn server_key_epoch(&self, id: ServerId) -> u64 { self.inner.st().ext.server_keys.get(&id).map_or(0, |k| k.epoch) }
    /// Does my copy know where the owner's bulletin is?
    pub fn server_has_bulletin(&self, id: ServerId) -> bool { self.inner.st().ext.server_keys.get(&id).map_or(false, |k| k.bulletin.is_some()) }

    pub fn create_server(&self, name: &str, icon: Option<Vec<u8>>) -> Result<ServerId, NodeError> {
        let i = &self.inner;
        if !self.can_host_servers() { return Err(NodeError::other("link a cloud account first (Settings > Cloud backups): a server keeps its settings and keys there so members get updates while you're offline")); }
        let f = ServerFile::create(&i.identity, &i.my_name(), &i.transport.onion(), name, icon)?;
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

    /// Import a `.reaperserver` file (or join with it). Adds you as a member if there's room.
    pub fn import_server_file(&self, data: &[u8], passphrase: Option<&str>) -> Result<ServerId, NodeError> {
        let f = ServerFile::import_file(data, passphrase)?;
        self.inner.clone().import_server(f)
    }
    pub fn import_server_string(&self, s: &str, passphrase: Option<&str>) -> Result<ServerId, NodeError> {
        let f = ServerFile::import_string(s, passphrase)?;
        self.inner.clone().import_server(f)
    }
    pub fn export_server_file(&self, id: ServerId, passphrase: Option<&str>) -> Option<Vec<u8>> {
        self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.export_file(passphrase))
    }
    pub fn export_server_string(&self, id: ServerId, passphrase: Option<&str>, with_history: bool) -> Option<String> {
        self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.export_string(passphrase, with_history))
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
            let unread_in = |c: &ChannelId| s.file.messages.iter().filter(|x| &x.channel == c && x.author != me && x.sent_at > s.last_read.get(c).copied().unwrap_or(0)).count();
            ServerView {
                id: m.server, name: m.name.clone(), icon: m.icon.clone(), owner: m.owner,
                members: s.file.members().into_iter().map(|x| (x.clone(), x.id == me || friends_online.contains(&x.id) || seen.get(&x.id).map_or(false, |l| t.saturating_sub(*l) < 120))).collect(),
                channels: m.channels.iter().map(|c| (c.clone(), unread_in(&c.id))).collect(),
                muted: s.muted, unread: m.channels.iter().map(|c| unread_in(&c.id)).sum(), mentions: s.mentions.len(), banned: m.banned.clone(),
            }
        }).collect()
    }
    pub fn server_messages(&self, id: ServerId, ch: ChannelId) -> Vec<ServerMsg> {
        self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.channel_msgs(ch)).unwrap_or_default()
    }
    /// Message ids in this server that ping me and that I haven't looked at.
    pub fn server_mentions(&self, id: ServerId) -> Vec<[u8; 16]> {
        self.inner.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.mentions.clone()).unwrap_or_default()
    }

    pub fn send_server_message(&self, id: ServerId, ch: ChannelId, body: &str) -> Result<(), NodeError> {
        let i = &self.inner;
        let body = body.trim_end();
        if body.trim().is_empty() || body.len() > server::MAX_MSG { return Err(NodeError::BadMessage); }
        {
            let mut st = i.st();
            let name = st.profile.username.clone();
            let s = st.servers.iter_mut().find(|s| s.file.id() == id && !s.left).ok_or(NodeError::other("no such server"))?;
            if !s.file.is_member(&i.identity.public()) { return Err(NodeError::other("you're not a member of this server")); }
            let m = ServerMsg::new(&i.identity, &name, ch, body, now());
            s.last_read.insert(ch, m.sent_at);
            if s.file.merge(vec![m]).is_empty() { return Err(NodeError::other("no such channel")); }
        }
        i.save();
        i.touch(id);
        i.emit(Event::Server(id));
        let me = i.clone();
        tokio::spawn(async move { me.sync_server(id, true).await });
        Ok(())
    }

    /// Delete one of MY messages for everyone.
    pub fn delete_server_message(&self, id: ServerId, msg: [u8; 16]) {
        let i = &self.inner;
        let me = i.identity.public();
        let ok = {
            let mut st = i.st();
            st.servers.iter_mut().find(|s| s.file.id() == id).map(|s| { let n = s.file.messages.len(); s.file.messages.retain(|m| !(m.id == msg && m.author == me)); n != s.file.messages.len() }).unwrap_or(false)
        };
        if !ok { return; }
        i.save();
        i.emit(Event::Server(id));
        let pkt = Packet::Delete { id: msg, author: me, sig: server::delete_sig(&i.identity, &msg) };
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
    pub fn kick_member(&self, id: ServerId, who: PublicId) -> Result<(), NodeError> {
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
        self.inner.clone().rotate_key(id);
        if let (Some(t), Some(f)) = (target, notice) {
            let i = self.inner.clone();
            tokio::spawn(async move { for _ in 0..5 { if i.push_frames_with(id, &t, vec![f.clone()], true).await { break; } tokio::time::sleep(std::time::Duration::from_secs(30)).await; } });
        }
        Ok(())
    }
    pub fn unban_member(&self, id: ServerId, who: PublicId) -> Result<(), NodeError> { self.edit_server(id, |m| m.banned.retain(|x| *x != who)) }

    pub async fn leave_server(&self, id: ServerId) {
        let i = self.inner.clone();
        let t = {
            let mut st = i.st();
            let name = st.profile.username.clone();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            s.left = true;
            let me = s.file.ticket_of(&i.identity.public()).map(|t| t.member.onion.clone()).unwrap_or_default();
            let t = s.file.ticket(&i.identity, &name, &me, now(), true);
            s.file.merge_tickets(vec![t.clone()]);
            t
        };
        i.save();
        let _ = timeout(std::time::Duration::from_secs(20), i.broadcast_packet(id, Packet::Tickets(vec![t]))).await;
        i.st().servers.retain(|s| s.file.id() != id);
        i.save();
        i.emit(Event::Server(id));
    }

    pub fn set_server_muted(&self, id: ServerId, muted: bool) {
        if let Some(s) = self.inner.st().servers.iter_mut().find(|s| s.file.id() == id) { s.muted = muted; }
        self.inner.save();
        self.inner.emit(Event::Server(id));
    }
    pub fn mark_channel_read(&self, id: ServerId, ch: ChannelId) {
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
    fn touch(&self, id: ServerId) { self.servers_rt.changed.lock().unwrap().insert(id, now()); }

    fn owner_of(&self, id: &ServerId) -> Option<PublicId> { self.st().servers.iter().find(|s| &s.file.id() == id).map(|s| s.file.meta.owner) }

    /// Owner: new server key for everyone still in, sent over Tor to whoever is online now and put
    /// in the bulletin for everyone else.
    pub(crate) fn rotate_key(self: Arc<Self>, id: ServerId) {
        if self.owner_of(&id) != Some(self.identity.public()) { return; }
        let sealed_old = {
            let mut st = self.st();
            let epoch = st.ext.server_keys.get(&id).map_or(0, |k| k.epoch) + 1;
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return };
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

    fn bulletin_name(&self, id: &ServerId) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, &[b"reaper/server-bulletin/".as_slice(), id].concat());
        h.to_hex()[..32].to_string()
    }

    /// Owner: write the bulletin (current settings + newest key rotation) to my cloud, and make sure
    /// members know where it is.
    pub(crate) async fn publish_bulletin(self: &Arc<Self>, id: ServerId) -> Result<(), NodeError> {
        if self.owner_of(&id) != Some(self.identity.public()) { return Ok(()); }
        let store = self.store.read().unwrap().clone().ok_or(crate::backup::BackupError::NotLinked)?;
        let (data, key, have_ep) = {
            let mut st = self.st();
            let rekey = st.ext.server_keys.get(&id).and_then(|k| k.rekey.clone());
            let key = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.1)).unwrap_or_else(|| { let mut k = [0u8; 32]; rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut k); k });
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return Ok(()) };
            let data = BulletinFile::make(&self.identity, &s.file, rekey, now()).seal(&key);
            let have = st.ext.server_keys.entry(id).or_default().bulletin.is_some();
            (data, key, have)
        };
        let name = self.bulletin_name(&id);
        store.put(&name, &data).await?;
        if !have_ep {
            let ep = store.share(&name).await?;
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
                let every = if self.fast() { 1 } else { BULLETIN_POLL_SECS };
                if polled.get(&id).map_or(false, |p| t.saturating_sub(*p) < every) { return None; }
                polled.insert(id, t);
                Some((id, s.file.meta.owner, ep, key))
            }).collect()
        };
        for (id, owner, ep, key) in todo {
            let Ok(Some(data)) = reader.fetch(&ep, 512 * 1024).await else { continue };
            let Some(b) = BulletinFile::open(&key, &data, &id, &owner) else { continue };
            if let Some(r) = &b.rekey { if self.adopt_rekey(id, r) { let me2 = self.clone(); tokio::spawn(async move { me2.sync_server(id, true).await; }); } }
            self.on_remote_meta(id, b.meta);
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
        if f.meta.banned.contains(&me) { return Err(NodeError::other("you were banned from this server")); }
        let exists = self.st().servers.iter().any(|s| s.file.id() == id);
        if exists {
            {
                let mut st = self.st();
                let s = st.servers.iter_mut().find(|s| s.file.id() == id).unwrap();
                if accept_meta(&s.file.meta, &f.meta) { s.file.meta = f.meta.clone(); }
                s.file.merge_tickets(f.tickets.clone());
                s.file.merge(f.messages.clone());
                s.left = false;
            }
        } else {
            if !f.has_room_for(&me) { return Err(NodeError::other("this server is full (5 members max)")); }
            let mut ss = ServerState { file: f, muted: false, last_read: HashMap::new(), synced: HashMap::new(), mentions: vec![], left: false };
            for c in &ss.file.meta.channels { ss.last_read.insert(c.id, ss.file.messages.iter().filter(|m| m.channel == c.id).map(|m| m.sent_at).max().unwrap_or(0)); }
            self.st().servers.push(ss);
        }
        self.save();
        // Holding the file = invited: publish my own (signed) member ticket.
        self.self_entry_edit(id)?;
        self.touch(id);
        self.emit(Event::Server(id));
        let me2 = self.clone();
        tokio::spawn(async move { me2.sync_server(id, true).await });
        Ok(id)
    }

    /// Join / refresh my name+address in a server (a new self-signed ticket, only if something changed).
    fn self_entry_edit(self: &Arc<Self>, id: ServerId) -> Result<(), NodeError> {
        let me = self.identity.public();
        let (name, onion) = (self.my_name(), self.transport.onion());
        let t = {
            let mut st = self.st();
            let s = st.servers.iter_mut().find(|s| s.file.id() == id).ok_or(NodeError::other("no such server"))?;
            if s.file.meta.banned.contains(&me) { return Err(NodeError::other("you were banned from this server")); }
            if !s.file.has_room_for(&me) { return Err(NodeError::other("this server is full (5 members max)")); }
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
        let (name, onion) = (self.my_name(), self.transport.onion());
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
    fn on_remote_meta(self: &Arc<Self>, id: ServerId, meta: ServerMeta) {
        let me = self.identity.public();
        let banned = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            if !accept_meta(&s.file.meta, &meta) { return; }
            s.file.meta = meta;
            s.file.trim();
            s.file.meta.banned.contains(&me)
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
        self.emit(Event::Notify { title: name, body: why.into(), ping: true });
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
            let t = { let mut st = self.st(); let name = st.profile.username.clone(); let s = st.servers.iter_mut().find(|s| s.file.id() == id).unwrap(); let t = s.file.ticket(&self.identity, &name, "", now(), true); s.file.merge_tickets(vec![t.clone()]); t };
            let me2 = self.clone();
            tokio::spawn(async move { me2.broadcast_packet(id, Packet::Tickets(vec![t])).await; me2.drop_server(id, "This server filled up (5 members max) before you could join."); });
            return;
        }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
    }

    fn on_remote_msgs(self: &Arc<Self>, id: ServerId, msgs: Vec<ServerMsg>) {
        let me = self.identity.public();
        let my_name = self.my_name();
        let (fresh, muted, name) = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            let fresh = s.file.merge(msgs);
            let fresh: Vec<ServerMsg> = fresh.into_iter().filter(|m| m.author != me).collect();
            for m in &fresh { if mentions(&m.body, &my_name) && !s.mentions.contains(&m.id) { s.mentions.push(m.id); } }
            (fresh, s.muted, s.file.meta.name.clone())
        };
        if fresh.is_empty() { return; }
        self.save();
        self.touch(id);
        self.emit(Event::Server(id));
        for m in fresh.iter().rev().take(3) {
            let ping = mentions(&m.body, &my_name);
            if ping || !muted { self.emit(Event::Notify { title: format!("{} — {}", name, m.author_name), body: m.body.chars().take(140).collect(), ping }); }
        }
    }

    /// Ok = accept the stream. Err(Some(frame)) = they hold the key but are banned: answer with the
    /// current settings (which tell them so) and close.
    pub(crate) fn server_hi_check(&self, server: &ServerId, from: &PublicId, proof: &[u8; 32]) -> Result<(), Option<Vec<u8>>> {
        let st = self.st();
        let Some(s) = st.servers.iter().find(|s| &s.file.id() == server && !s.left) else { return Err(None) };
        let same = |want: [u8; 32]| want.iter().zip(proof.iter()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
        if from == &self.identity.public() { return Err(None); }
        if same(s.file.proof(from)) {
            if s.file.meta.banned.contains(from) { return Err(Some(s.file.seal(&Packet::Meta(s.file.meta.clone())))); }
            return Ok(());
        }
        // They prove it with an older key: they missed a rotation (or were kicked). Answer with that key:
        // a banned person learns they're banned; a member gets the rotation and can retry.
        let ks = st.ext.server_keys.get(server).ok_or(None)?;
        let old = ks.old.iter().find(|k| { let mut f = s.file.clone(); f.key = **k; same(f.proof(from)) }).ok_or(None)?;
        if s.file.meta.banned.contains(from) { return Err(Some(server::seal_with(old, &Packet::Meta(s.file.meta.clone())))); }
        let r = ks.rekey.clone().ok_or(None)?;
        Err(Some(server::seal_with(old, &Packet::Rekey(r))))
    }

    /// One sealed packet from a member. `false` closes the stream.
    pub(crate) async fn on_server_frame(self: &Arc<Self>, id: ServerId, from: PublicId, data: &[u8], conn: &Arc<Conn>) -> bool {
        let Some((pkt, old_key)) = self.open_packet(id, data) else { return false };
        if old_key && !matches!(pkt, Packet::Rekey(_) | Packet::Done) { return true; } // nothing else is accepted on an old key
        self.servers_rt.seen.lock().unwrap().insert(from, now());
        match pkt {
            Packet::VoiceState { channel, joined } => self.on_voice_state(id, from, channel, joined),
            Packet::Voice { channel, seq, data } => self.on_voice(id, from, channel, seq, data),
            Packet::Rekey(r) => { if self.adopt_rekey(id, &r) { let me = self.clone(); tokio::spawn(async move { me.sync_server(id, true).await; }); } }
            Packet::Bulletin { ep, key, sig } => {
                let ok = self.owner_of(&id).map_or(false, |o| server::verify_bulletin_link(&o, &id, &ep, &key, &sig));
                let changed = ok && self.st().ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref()).map_or(true, |b| b.0 != ep || b.1 != key);
                if changed { self.st().ext.server_keys.entry(id).or_default().bulletin = Some((ep, key, sig)); self.save(); }
            }
            Packet::Meta(m) => self.on_remote_meta(id, m),
            Packet::Tickets(ts) => self.on_remote_tickets(id, ts),
            Packet::Msgs(ms) => self.on_remote_msgs(id, ms),
            Packet::Delete { id: mid, author, sig } => {
                if server::verify_delete(&author, &mid, &sig) {
                    let ok = { let mut st = self.st(); st.servers.iter_mut().find(|s| s.file.id() == id).map(|s| { let n = s.file.messages.len(); s.file.messages.retain(|m| !(m.id == mid && m.author == author)); n != s.file.messages.len() }).unwrap_or(false) };
                    if ok { self.save(); self.emit(Event::Server(id)); }
                }
            }
            Packet::Done => {
                let reply = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::Done)) };
                if let Some(r) = reply { let _ = self.send_wire(conn, &Wire::ServerFrame(r)).await; }
                // They're online now: if I have anything newer for them, push it back.
                let me = self.clone();
                tokio::spawn(async move { me.sync_member(id, from, false).await; });
                return false;
            }
        }
        true
    }

    pub(crate) async fn sync_all_servers(self: &Arc<Self>, force: bool) {
        let ids: Vec<ServerId> = self.st().servers.iter().filter(|s| !s.left).map(|s| s.file.id()).collect();
        for id in ids { self.sync_server(id, force).await; }
    }
    async fn sync_server(self: &Arc<Self>, id: ServerId, force: bool) {
        let me = self.identity.public();
        let members: Vec<PublicId> = self.st().servers.iter().find(|s| s.file.id() == id).map(|s| s.file.members().iter().map(|m| m.id).filter(|m| *m != me).collect()).unwrap_or_default();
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
            s.file.members().into_iter().filter(|m| m.id != me).map(|m| { let d = s.file.seal(&pkt); (m, d) }).collect()
        };
        let futs = targets.into_iter().map(|(m, data)| { let i = self.clone(); async move { let _ = i.push_frames(id, &m, vec![data]).await; } });
        futures_join(futs).await;
        self.touch(id);
    }

    /// Push my copy of a server to one member if they're behind (or `force`).
    async fn sync_member(self: &Arc<Self>, id: ServerId, who: PublicId, force: bool) {
        let t = now();
        let changed = self.servers_rt.changed.lock().unwrap().get(&id).copied().unwrap_or(t);
        let (member, frames) = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id && !s.left) else { return };
            let Some(m) = s.file.member(&who) else { return };
            if !force && s.synced.get(&who).map_or(false, |x| *x >= changed) { return; }
            let mut frames = vec![s.file.seal(&Packet::Meta(s.file.meta.clone())), s.file.seal(&Packet::Tickets(s.file.tickets.clone()))];
            if let Some((ep, key, sig)) = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.clone()) { frames.push(s.file.seal(&Packet::Bulletin { ep, key, sig })); }
            for batch in s.file.messages.chunks(150) { frames.push(s.file.seal(&Packet::Msgs(batch.to_vec()))); }
            frames.push(s.file.seal(&Packet::Done));
            (m, frames)
        };
        if member.onion.is_empty() { return; }
        if let Some((_, at)) = self.servers_rt.retry.lock().unwrap().get(&(id, who)) { if !force && t < *at { return; } }
        if !self.servers_rt.busy.lock().unwrap().insert((id, who)) { return; }
        let ok = self.push_frames(id, &member, frames).await;
        self.servers_rt.busy.lock().unwrap().remove(&(id, who));
        if ok {
            self.servers_rt.retry.lock().unwrap().remove(&(id, who));
            self.servers_rt.seen.lock().unwrap().insert(who, now());
            if let Some(s) = self.st().servers.iter_mut().find(|s| s.file.id() == id) { s.synced.insert(who, changed); }
            self.save();
        } else {
            let mut r = self.servers_rt.retry.lock().unwrap();
            let e = r.entry((id, who)).or_insert((0, 0));
            e.0 = (e.0 + 1).min(5);
            e.1 = now() + (15u64 << e.0).min(300);
        }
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
        let Ok(Ok(io)) = timeout(DIAL_TIMEOUT, self.transport.connect(&m.onion)).await else { return false };
        let (conn, mut rd) = self.new_conn(io);
        if !self.send_wire(&conn, &Wire::ServerHi { server: id, from: me, proof }).await { return false; }
        let n = frames.len();
        for f in frames { if !self.send_wire(&conn, &Wire::ServerFrame(f)).await { return false; } }
        if n == 1 { return true; } // single packet (delete/meta broadcast): fire and forget
        match timeout(IO_TIMEOUT, read_wire(&mut rd)).await {
            Ok(Ok(Some(Wire::ServerFrame(d)))) => {
                match self.open_packet(id, &d).map(|x| x.0) {
                    Some(Packet::Done) => true,
                    Some(Packet::Meta(m)) => { self.on_remote_meta(id, m); false } // e.g. I've been banned
                    Some(Packet::Rekey(r)) => { if self.adopt_rekey(id, &r) { self.servers_rt.retry.lock().unwrap().remove(&(id, m.id)); } false }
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
