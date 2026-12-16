//! Older server messages, on request. Every device keeps what it has received; a new member starts
//! with the newest 100 per channel. Scrolling up past those asks another member for the 100 before.
//! What comes back is stored like any other message but stays quiet: no pings, no unread, and it isn't
//! pushed on to others (they ask for themselves).
use crate::node::{now, Event, Inner, Node};
use reaper_core::identity::PublicId;
use reaper_core::server::{self, ChannelId, Packet, ServerId, ServerMsg};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const PAGE: usize = 100;
const PAGE_BYTES: usize = 700 * 1024;
/// Members asked for one page before giving up.
const ASK: usize = 8;
const ANSWERS_PER_MIN: usize = 60;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Older { Asking, /// Everyone asked has nothing before my oldest one.
    Start, Nobody }
/// What came of a request: new messages / a member had none / still none came.
#[derive(Clone, Copy, PartialEq)]
enum Got { Nothing, Empty, Some }

#[derive(Default)]
pub(crate) struct OlderRt {
    state: Mutex<HashMap<(ServerId, ChannelId), Older>>,
    got: Mutex<HashMap<(ServerId, ChannelId), (Got, (u64, [u8; 16]))>>,
    answered: Mutex<Vec<u64>>,
}

impl Node {
    pub fn older_state(&self, id: ServerId, ch: ChannelId) -> Option<Older> {
        if let Some(x) = self.inner.servers_rt.older.state.lock().unwrap().get(&(id, ch)).copied() { return Some(x); }
        // Newcomers are sent the newest 100: with fewer than that here, there is nothing older.
        let n = self.inner.st().servers.iter().find(|s| s.file.id() == id).map_or(0, |s| s.file.messages.iter().filter(|m| m.channel == ch).take(server::KEEP_PER_CHANNEL).count());
        (n < server::KEEP_PER_CHANNEL).then_some(Older::Start)
    }
    /// Get the messages before the oldest one I have in this channel (or thread).
    pub fn ask_older(&self, id: ServerId, ch: ChannelId) {
        let i = self.inner.clone();
        if i.servers_rt.older.state.lock().unwrap().insert((id, ch), Older::Asking) == Some(Older::Asking) { return; }
        self.inner.rt.spawn(async move {
            let r = i.fetch_older(id, ch).await;
            { let mut s = i.servers_rt.older.state.lock().unwrap(); match r { Some(x) => { s.insert((id, ch), x); } None => { s.remove(&(id, ch)); } } }
            i.emit(Event::Server(id));
        });
    }
}

impl Inner {
    async fn fetch_older(self: &Arc<Self>, id: ServerId, ch: ChannelId) -> Option<Older> {
        let me = self.identity.public();
        let seen = self.servers_rt.seen.lock().unwrap().clone();
        let (before, frames, mut members) = {
            let st = self.st();
            let s = st.servers.iter().find(|s| s.file.id() == id && !s.left)?;
            let before = s.file.messages.iter().filter(|m| m.channel == ch).map(|m| (m.sent_at, m.id)).min()?;
            let frames = vec![s.file.seal(&Packet::OlderReq { channel: ch, before }), s.file.seal(&Packet::Done)];
            (before, frames, s.file.members().into_iter().filter(|m| m.id != me && !m.onion.is_empty() && !s.file.is_banned(&m.id)).collect::<Vec<_>>())
        };
        // Who was there last, first.
        members.sort_by_key(|m| std::cmp::Reverse(seen.get(&m.id).copied().unwrap_or(0)));
        let mut empty = false;
        for m in members.into_iter().take(ASK) {
            if self.stopping() { return None; }
            self.servers_rt.older.got.lock().unwrap().insert((id, ch), (Got::Nothing, before));
            self.push_frames(id, &m, frames.clone()).await; // the answer is handled in `on_older`
            match self.servers_rt.older.got.lock().unwrap().remove(&(id, ch)) { Some((Got::Some, _)) => return None, Some((Got::Empty, _)) => empty = true, _ => {} }
        }
        Some(if empty { Older::Start } else { Older::Nobody })
    }

    /// Someone asks for older messages of a channel: the sealed answer.
    pub(crate) fn older_answer(&self, id: ServerId, from: PublicId, channel: ChannelId, before: (u64, [u8; 16])) -> Option<Vec<u8>> {
        {
            let t = now();
            let mut a = self.servers_rt.older.answered.lock().unwrap();
            a.retain(|at| t.saturating_sub(*at) < 60);
            if a.len() >= ANSWERS_PER_MIN { return None; }
            a.push(t);
        }
        let st = self.st();
        let friend = st.contacts.get(&from).map_or(false, |c| c.accepted() && !c.blocked);
        let s = st.servers.iter().find(|s| s.file.id() == id && !s.left)?;
        let mut v: Vec<&ServerMsg> = s.file.messages.iter().filter(|m| m.channel == channel && (m.sent_at, m.id) < before)
            .filter(|m| (friend && !s.file.is_community()) || s.file.lock_of(m) != server::ThreadLock::Friends)
            .filter(|m| !s.file.is_community() || !s.file.p2p_only(m)).collect();
        v.sort_by_key(|m| (m.sent_at, m.id));
        let (mut msgs, mut bytes) = (vec![], 0);
        while msgs.len() < PAGE {
            let Some(m) = v.last() else { break };
            bytes += m.body.len() + m.author_name.len() + m.sig.len() + 96;
            if bytes > PAGE_BYTES && !msgs.is_empty() { break; }
            msgs.push((*m).clone());
            v.pop();
        }
        Some(s.file.seal(&Packet::Older { channel, msgs, more: !v.is_empty() }))
    }

    /// The answer to my question.
    pub(crate) fn on_older(self: &Arc<Self>, id: ServerId, from: PublicId, channel: ChannelId, mut msgs: Vec<ServerMsg>, _more: bool) {
        let Some((_, before)) = self.servers_rt.older.got.lock().unwrap().get(&(id, channel)).copied() else { return };
        let none = msgs.is_empty();
        let gone = self.deletes_of(&id);
        msgs.truncate(PAGE);
        msgs.retain(|m| m.channel == channel && (m.sent_at, m.id) < before && (server::anarchy_undeletable(&m.body) || !gone.iter().any(|d| d.0 == m.id && d.1 == m.author)));
        let n = {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            // (From the host: posts of people banned since then count too, as everywhere.)
            if s.file.meta.owner == from { s.file.merge_from_host(msgs) } else { s.file.merge(msgs) }.len()
        };
        if n > 0 { self.save(); }
        if let Some(g) = self.servers_rt.older.got.lock().unwrap().get_mut(&(id, channel)) { if n > 0 { g.0 = Got::Some; } else if none { g.0 = Got::Empty; } }
    }
}
