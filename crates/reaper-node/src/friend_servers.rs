//! Friends can see which servers I'm in, and join them from my list, only if I turn that on
//! (both off by default), with a per-server override. The list goes to friends over the friend
//! connection (and my cloud file for friends who are offline); a newer list replaces the old one.
use crate::node::{Inner, Node, NodeError};
use crate::state::FriendState;
use reaper_core::identity::PublicId;
use reaper_core::protocol::{FriendServer, Payload};
use reaper_core::server::{self, ServerId};
use std::collections::HashMap;
use std::sync::Arc;

/// Per-server choice: follow the global setting, or force on / off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Share { #[default] Default, On, Off }

const ICON_MAX: usize = 32 * 1024;
const LIST_EVERY_SECS: u64 = 30;

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn vis_key(id: &ServerId) -> String { format!("srvvis:{}", hex(id)) }
fn join_key(id: &ServerId) -> String { format!("srvjoin:{}", hex(id)) }
fn sent_key(f: &PublicId) -> String { format!("srvsent:{}", hex(&f.0)) }

/// A server my friends are in (one entry per server, with every friend who shows it).
#[derive(Clone, Debug)]
pub struct DiscoverServer { pub server: FriendServer, pub friends: Vec<(PublicId, String)>, pub joinable_via: Option<PublicId> }

impl Node {
    /// Global: friends can see my servers (off by default).
    pub fn servers_visible(&self) -> bool { self.inner.st().ext7.get("share_servers").unwrap_or(false) }
    pub fn set_servers_visible(&self, on: bool) { { self.inner.st().ext7.set("share_servers", &on); } self.inner.save(); self.inner.list_dirty(); }
    /// Global: friends can join my servers from my list (off by default).
    pub fn servers_joinable(&self) -> bool { self.inner.st().ext7.get("share_joins").unwrap_or(false) }
    pub fn set_servers_joinable(&self, on: bool) { { self.inner.st().ext7.set("share_joins", &on); } self.inner.save(); self.inner.list_dirty(); }
    /// Per server: (visible to friends, joinable by friends).
    pub fn server_share(&self, id: ServerId) -> (Share, Share) {
        let st = self.inner.st();
        (st.ext7.get(&vis_key(&id)).unwrap_or_default(), st.ext7.get(&join_key(&id)).unwrap_or_default())
    }
    pub fn set_server_share(&self, id: ServerId, visible: Share, joinable: Share) {
        { let mut st = self.inner.st(); st.ext7.set(&vis_key(&id), &visible); st.ext7.set(&join_key(&id), &joinable); }
        self.inner.save();
        self.inner.list_dirty();
    }
    /// What my friends show me, grouped by server, minus the ones I'm already in.
    pub fn discover_servers(&self) -> Vec<DiscoverServer> {
        let st = self.inner.st();
        let all: HashMap<PublicId, Vec<FriendServer>> = st.ext7.get("friend_servers").unwrap_or_default();
        let mine: Vec<ServerId> = st.servers.iter().filter(|s| !s.left).map(|s| s.file.id()).collect();
        let mut out: Vec<DiscoverServer> = vec![];
        for (fid, list) in all {
            let Some(c) = st.contacts.get(&fid).filter(|c| c.request == FriendState::Accepted && !c.blocked) else { continue };
            for s in list {
                if mine.contains(&s.id) { continue; }
                let joinable = s.join.is_some();
                match out.iter_mut().find(|d| d.server.id == s.id) {
                    Some(d) => {
                        d.friends.push((fid, c.display_name()));
                        if d.joinable_via.is_none() && joinable { d.joinable_via = Some(fid); d.server = s; }
                    }
                    None => out.push(DiscoverServer { joinable_via: if joinable { Some(fid) } else { None }, friends: vec![(fid, c.display_name())], server: s }),
                }
            }
        }
        out.sort_by(|a, b| b.friends.len().cmp(&a.friends.len()).then(b.server.members.cmp(&a.server.members)));
        out
    }
    /// Join a server from a friend's list (only if they allow it).
    pub async fn join_friend_server(&self, friend: PublicId, id: ServerId) -> Result<ServerId, NodeError> {
        let code = {
            let st = self.inner.st();
            let all: HashMap<PublicId, Vec<FriendServer>> = st.ext7.get("friend_servers").unwrap_or_default();
            all.get(&friend).and_then(|l| l.iter().find(|s| s.id == id)).and_then(|s| s.join.clone())
        }.ok_or(NodeError::other("your friend doesn't let friends join this server from their list: ask them for an invite"))?;
        if server::QrInvite::is(&code) { return self.import_server_qr_from(&code, Some(friend)).await; }
        let joined = self.import_server_string(&code, None)?;
        self.hello_friend_in(joined, friend);
        Ok(joined)
    }
    /// The list my friends get right now (for showing in Settings).
    pub fn my_shared_servers(&self) -> Vec<FriendServer> { self.shared_list() }

    fn shared_list(&self) -> Vec<FriendServer> {
        let (global_vis, global_join, servers) = {
            let st = self.inner.st();
            let gv: bool = st.ext7.get("share_servers").unwrap_or(false);
            let gj: bool = st.ext7.get("share_joins").unwrap_or(false);
            let v: Vec<(ServerId, Share, Share, String, Option<Vec<u8>>, u32, bool)> = st.servers.iter()
                .filter(|s| !s.left && !server::is_group(&s.file.meta.name))
                .map(|s| {
                    let id = s.file.id();
                    (id, st.ext7.get(&vis_key(&id)).unwrap_or_default(), st.ext7.get(&join_key(&id)).unwrap_or_default(),
                     s.file.meta.name.clone(), s.file.meta.icon.clone().filter(|i| i.len() <= ICON_MAX), s.file.members().len() as u32, s.file.is_community())
                })
                .collect();
            (gv, gj, v)
        };
        let on = |s: Share, g: bool| match s { Share::On => true, Share::Off => false, Share::Default => g };
        servers.into_iter().filter(|x| on(x.1, global_vis)).map(|(id, _, j, name, icon, members, community)| {
            let join = if on(j, global_join) { self.export_server_qr(id).or_else(|| self.export_server_string(id, None, false)) } else { None };
            FriendServer { id, name, icon, members, community, join }
        }).collect()
    }
}

impl Inner {
    pub(crate) fn list_dirty(&self) { *self.srv_list_at.lock().unwrap() = 0; }
    /// Every so often: friends who don't have my current list get it (this also covers changes).
    pub(crate) fn share_servers_tick(self: &Arc<Self>, t: u64) {
        {
            let mut at = self.srv_list_at.lock().unwrap();
            if t.saturating_sub(*at) < if self.fast() { 1 } else { LIST_EVERY_SECS } { return; }
            *at = t;
        }
        let list = Node { inner: self.clone() }.shared_list();
        let digest: [u8; 32] = *blake3::hash(&postcard::to_allocvec(&list).unwrap_or_default()).as_bytes();
        let due: Vec<PublicId> = {
            let st = self.st();
            st.contacts.values()
                .filter(|c| c.request == FriendState::Accepted && !c.blocked)
                .filter(|c| {
                    let sent: Option<[u8; 32]> = st.ext7.get(&sent_key(&c.id));
                    // Never sent anything and nothing to show: no need to send an empty list.
                    let nothing_ever = sent.is_none() && list.is_empty();
                    sent != Some(digest) && !nothing_ever
                })
                .map(|c| c.id).collect()
        };
        if due.is_empty() { return; }
        for f in due {
            if self.send_replacing_pub(f, Payload::Servers(list.clone()), crate::node::Q_SERVERS).is_ok() { self.st().ext7.set(&sent_key(&f), &digest); }
        }
        self.save();
    }
    pub(crate) fn on_friend_servers(&self, from: PublicId, mut list: Vec<FriendServer>) {
        list.truncate(200);
        for s in &mut list {
            s.name = s.name.chars().take(100).collect();
            if s.icon.as_ref().map_or(false, |i| i.len() > ICON_MAX) { s.icon = None; }
            if s.join.as_ref().map_or(false, |j| j.len() > 256 * 1024) { s.join = None; }
        }
        {
            let mut st = self.st();
            let mut all: HashMap<PublicId, Vec<FriendServer>> = st.ext7.get("friend_servers").unwrap_or_default();
            if list.is_empty() { all.remove(&from); } else { all.insert(from, list); }
            st.ext7.set("friend_servers", &all);
        }
        self.save();
        self.emit(crate::node::Event::ContactUpdated(from));
    }
}
