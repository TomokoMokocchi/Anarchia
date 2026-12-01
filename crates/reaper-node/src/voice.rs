//! Voice channels in servers (up to 5 people). A mesh over Tor: everyone in the channel sends their
//! voice straight to every other participant on a server stream (`Wire::ServerHi` + sealed
//! `Packet::Voice`), so nobody relays anyone else's audio. Who's in a channel is announced with
//! `Packet::VoiceState`, repeated every few seconds while you're in it.
//! The engine only moves already-encoded frames; capture, mixing and per-person volume are the app's job.
use crate::node::{now, Event, Inner, Node, NodeError, DIAL_TIMEOUT};
use reaper_core::identity::PublicId;
use reaper_core::protocol::Wire;
use reaper_core::server::{self, ChannelId, Member, Packet, ServerId, MAX_VOICE};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Someone counts as "in the channel" this long after their last announcement or voice frame.
const PRESENT_SECS: u64 = 25;
/// How often I re-announce that I'm still in the channel.
pub(crate) const ANNOUNCE_SECS: u64 = 8;

/// A voice frame from someone in my current voice channel.
pub struct VoicePacket { pub server: ServerId, pub channel: ChannelId, pub from: PublicId, pub seq: u64, pub data: Vec<u8> }

pub(crate) struct Voice {
    cur: Mutex<Option<(ServerId, ChannelId)>>,
    present: Mutex<HashMap<(ServerId, ChannelId), HashMap<PublicId, u64>>>,
    out: Mutex<HashMap<PublicId, mpsc::Sender<Vec<u8>>>>,
    /// Camera / screen frames: their own small queue per person (so video never delays voice).
    vout: Mutex<HashMap<PublicId, mpsc::Sender<Vec<u8>>>>,
    /// Newest camera / screen frame per person in my call: (server, channel, person, track) -> (seq, JPEG, when).
    frames: Mutex<HashMap<(ServerId, ChannelId, PublicId, u8), (u64, Vec<u8>, u64)>>,
    vseq: AtomicU64,
    seq: AtomicU64,
    last_announce: AtomicU64,
    tx: mpsc::Sender<VoicePacket>,
    rx: Mutex<Option<mpsc::Receiver<VoicePacket>>>,
}
impl Default for Voice {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(2048);
        Voice { cur: Mutex::new(None), present: Default::default(), out: Default::default(), vout: Default::default(), frames: Default::default(), vseq: AtomicU64::new(0), seq: AtomicU64::new(0), last_announce: AtomicU64::new(0), tx, rx: Mutex::new(Some(rx)) }
    }
}

impl Node {
    /// The voice channel I'm in.
    pub fn voice_channel(&self) -> Option<(ServerId, ChannelId)> { *self.inner.voice.cur.lock().unwrap() }
    /// The app takes this once and plays what arrives (one stream per person, mixed by the app).
    pub fn take_voice_rx(&self) -> Option<mpsc::Receiver<VoicePacket>> { self.inner.voice.rx.lock().unwrap().take() }

    /// Who is in a voice channel right now (me included if I am).
    pub fn voice_participants(&self, sid: ServerId, ch: ChannelId) -> Vec<PublicId> {
        let t = now();
        let mut v: Vec<PublicId> = self.inner.voice.present.lock().unwrap().get(&(sid, ch))
            .map(|m| m.iter().filter(|(_, at)| t.saturating_sub(**at) < PRESENT_SECS).map(|(id, _)| *id).collect()).unwrap_or_default();
        if self.voice_channel() == Some((sid, ch)) { v.push(self.my_id()); }
        v.sort_by_key(|x| x.0);
        v.dedup();
        v
    }

    /// Join a voice channel (leaving any other one). Not possible during a 1:1 call.
    pub fn join_voice(&self, sid: ServerId, ch: ChannelId) -> Result<(), NodeError> {
        let i = &self.inner;
        if self.call_info().is_some() { return Err(NodeError::other("hang up your call first")); }
        {
            let st = i.st();
            let s = st.servers.iter().find(|s| s.file.id() == sid && !s.left).ok_or(NodeError::other("no such server"))?;
            if !s.file.is_member(&i.identity.public()) { return Err(NodeError::other("you're not a member of this server")); }
            if !voice_ok(&s.file, &ch) { return Err(NodeError::other("that isn't a voice channel")); }
            // Locked out (channel limited to some roles, or a key-locked thread I haven't unlocked): no call.
            if !s.file.may_post(&i.identity.public(), &ch) { return Err(NodeError::other("you don't have access to this channel")); }
            if let Some(t) = s.file.thread_of(&ch) { if matches!(server::thread_lock(&t.body), server::ThreadLock::Key { .. }) && !st.ext6.thread_keys.contains_key(&t.id) { return Err(NodeError::other("enter the thread's key first")); } }
        }
        if self.voice_participants(sid, ch).len() >= MAX_VOICE { return Err(NodeError::other(format!("this voice channel is full ({MAX_VOICE} people)"))); }
        if self.voice_channel().is_some() { self.leave_voice(); }
        *i.voice.cur.lock().unwrap() = Some((sid, ch));
        i.voice.out.lock().unwrap().clear();
        i.voice.last_announce.store(0, Ordering::Relaxed);
        let me = i.clone();
        tokio::spawn(async move { me.announce_voice(sid, ch, true).await; });
        i.emit(Event::Server(sid));
        Ok(())
    }

    pub fn leave_voice(&self) {
        let i = &self.inner;
        let Some((sid, ch)) = i.voice.cur.lock().unwrap().take() else { return };
        i.voice.out.lock().unwrap().clear();
        i.voice.vout.lock().unwrap().clear();
        i.voice.frames.lock().unwrap().clear();
        let me = i.clone();
        tokio::spawn(async move { me.announce_voice(sid, ch, false).await; });
        i.emit(Event::Server(sid));
    }

    /// A camera (`track` 1) or screen (2) frame (JPEG) to everyone in my voice channel / thread
    /// call. Never blocks: if Tor can't keep up, frames are dropped (only the newest matters).
    pub fn send_group_media(&self, track: u8, data: Vec<u8>) -> bool {
        let i = &self.inner;
        let Some((sid, ch)) = *i.voice.cur.lock().unwrap() else { return false };
        let seq = i.voice.vseq.fetch_add(1, Ordering::Relaxed);
        let me = i.identity.public();
        let (frame, members): (Vec<u8>, Vec<Member>) = {
            let st = i.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == sid) else { return false };
            (s.file.seal(&Packet::GroupMedia { channel: ch, track, seq, data }), s.file.members())
        };
        let t = now();
        let here: Vec<PublicId> = i.voice.present.lock().unwrap().get(&(sid, ch)).map(|m| m.iter().filter(|(_, at)| t.saturating_sub(**at) < PRESENT_SECS).map(|(id, _)| *id).collect()).unwrap_or_default();
        let mut sent = false;
        let mut out = i.voice.vout.lock().unwrap();
        for id in here.into_iter().filter(|x| *x != me) {
            let Some(m) = members.iter().find(|m| m.id == id).cloned() else { continue };
            let tx = out.entry(id).or_insert_with(|| {
                let (tx, rx) = mpsc::channel(2);
                i.rt.spawn(i.clone().video_writer(sid, m, rx));
                tx
            });
            if tx.try_send(frame.clone()).is_ok() { sent = true; } else if tx.is_closed() { out.remove(&id); }
        }
        sent
    }
    /// Newest camera / screen frames of the others in my call: (person, track 1=camera 2=screen, seq, JPEG).
    pub fn group_frames(&self, sid: ServerId, ch: ChannelId) -> Vec<(PublicId, u8, u64, Vec<u8>)> {
        let t = now();
        let mut f = self.inner.voice.frames.lock().unwrap();
        f.retain(|_, v| t.saturating_sub(v.2) < 6);
        f.iter().filter(|(k, _)| k.0 == sid && k.1 == ch).map(|(k, v)| (k.2, k.3, v.0, v.1.clone())).collect()
    }

    /// Send 20 ms of my (encoded) voice to everyone in my voice channel. Never blocks; safe from any thread.
    pub fn send_voice(&self, data: Vec<u8>) -> bool {
        let i = &self.inner;
        let Some((sid, ch)) = *i.voice.cur.lock().unwrap() else { return false };
        let seq = i.voice.seq.fetch_add(1, Ordering::Relaxed);
        let me = i.identity.public();
        let (frame, members): (Vec<u8>, Vec<Member>) = {
            let st = i.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == sid) else { return false };
            (s.file.seal(&Packet::Voice { channel: ch, seq, data }), s.file.members())
        };
        let t = now();
        let here: Vec<PublicId> = i.voice.present.lock().unwrap().get(&(sid, ch)).map(|m| m.iter().filter(|(_, at)| t.saturating_sub(**at) < PRESENT_SECS).map(|(id, _)| *id).collect()).unwrap_or_default();
        let mut sent = false;
        let mut out = i.voice.out.lock().unwrap();
        for id in here.into_iter().filter(|x| *x != me) {
            let Some(m) = members.iter().find(|m| m.id == id).cloned() else { continue };
            let tx = out.entry(id).or_insert_with(|| {
                let (tx, rx) = mpsc::channel(25);
                i.rt.spawn(i.clone().voice_writer(sid, m, rx));
                tx
            });
            if tx.try_send(frame.clone()).is_ok() { sent = true; } else if tx.is_closed() { out.remove(&id); }
        }
        sent
    }
}

impl Inner {
    pub(crate) fn voice_in_channel(&self) -> bool { self.voice.cur.lock().unwrap().is_some() }

    /// Tell every member whether I'm in a voice channel. A call in a community thread: only the
    /// people in that thread (and in the call), never the whole community.
    pub(crate) async fn announce_voice(self: &Arc<Self>, sid: ServerId, ch: ChannelId, joined: bool) {
        self.voice.last_announce.store(now(), Ordering::Relaxed);
        let me = self.identity.public();
        let thread = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == sid && s.file.is_community()).and_then(|s| s.file.thread_of(&ch).map(|m| m.id)) };
        let only: Option<Vec<PublicId>> = thread.map(|t| {
            let mut v = self.live_in_pub(sid, t);
            v.extend(self.voice.present.lock().unwrap().get(&(sid, ch)).map(|m| m.keys().copied().collect::<Vec<_>>()).unwrap_or_default());
            v
        });
        let targets: Vec<(Member, Vec<u8>)> = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == sid) else { return };
            s.file.members().into_iter().filter(|m| m.id != me && !m.onion.is_empty() && only.as_ref().map_or(true, |o| o.contains(&m.id))).map(|m| (m, s.file.seal(&Packet::VoiceState { channel: ch, joined }))).collect()
        };
        for (m, f) in targets {
            let i = self.clone();
            tokio::spawn(async move { let _ = timeout(DIAL_TIMEOUT, i.push_frames(sid, &m, vec![f])).await; });
        }
    }

    /// Called from the background loop: keep saying I'm here.
    pub(crate) fn voice_tick(self: &Arc<Self>) {
        let Some((sid, ch)) = *self.voice.cur.lock().unwrap() else { return };
        if now().saturating_sub(self.voice.last_announce.load(Ordering::Relaxed)) < ANNOUNCE_SECS { return; }
        let me = self.clone();
        tokio::spawn(async move { me.announce_voice(sid, ch, true).await; });
        // Forget people who stopped announcing.
        let t = now();
        for m in self.voice.present.lock().unwrap().values_mut() { m.retain(|_, at| t.saturating_sub(*at) < PRESENT_SECS * 2); }
    }

    pub(crate) fn on_voice_state(&self, sid: ServerId, from: PublicId, ch: ChannelId, joined: bool) {
        let ok = self.st().servers.iter().find(|s| s.file.id() == sid).map_or(false, |s| s.file.is_member(&from) && voice_ok(&s.file, &ch) && s.file.may_post(&from, &ch));
        if !ok { return; }
        {
            let mut p = self.voice.present.lock().unwrap();
            // A call is full at MAX_VOICE people (me included if I'm in it): nobody else is let in.
            let t = now();
            let mine = *self.voice.cur.lock().unwrap() == Some((sid, ch));
            let here = p.get(&(sid, ch)).map_or(0, |m| m.iter().filter(|(id, at)| **id != from && t.saturating_sub(**at) < PRESENT_SECS).count()) + mine as usize;
            let already = p.get(&(sid, ch)).map_or(false, |m| m.contains_key(&from));
            if joined && !already && here >= MAX_VOICE { return; }
            // Someone is only ever in one channel.
            for m in p.values_mut() { m.remove(&from); }
            if joined { p.entry((sid, ch)).or_default().insert(from, t); }
        }
        if !joined { self.voice.out.lock().unwrap().remove(&from); }
        // Someone new: answer at once so they know I'm here too.
        if joined && *self.voice.cur.lock().unwrap() == Some((sid, ch)) { self.voice.last_announce.store(0, Ordering::Relaxed); }
        self.emit(Event::Server(sid));
    }

    pub(crate) fn on_voice(&self, sid: ServerId, from: PublicId, ch: ChannelId, seq: u64, data: Vec<u8>) {
        if *self.voice.cur.lock().unwrap() != Some((sid, ch)) { return; }
        // Only people counted in the call are heard (keeps it at MAX_VOICE even if someone ignores the limit).
        let counted = self.voice.present.lock().unwrap().get(&(sid, ch)).map_or(false, |m| m.contains_key(&from));
        if !counted && self.voice.present.lock().unwrap().get(&(sid, ch)).map_or(0, |m| m.len()) + 1 >= MAX_VOICE { return; }
        let fresh = {
            let mut p = self.voice.present.lock().unwrap();
            let m = p.entry((sid, ch)).or_default();
            let fresh = !m.contains_key(&from);
            m.insert(from, now());
            fresh
        };
        if fresh { self.emit(Event::Server(sid)); }
        let _ = self.voice.tx.try_send(VoicePacket { server: sid, channel: ch, from, seq, data });
    }

    /// One long-lived stream to one participant, carrying my voice frames.
    pub(crate) fn on_group_media(&self, sid: ServerId, from: PublicId, ch: ChannelId, track: u8, seq: u64, data: Vec<u8>) {
        if *self.voice.cur.lock().unwrap() != Some((sid, ch)) || !(track == 1 || track == 2) || data.len() > 1 << 20 { return; }
        // Only people counted in the call.
        if !self.voice.present.lock().unwrap().get(&(sid, ch)).map_or(false, |m| m.contains_key(&from)) { return; }
        let mut f = self.voice.frames.lock().unwrap();
        let e = f.entry((sid, ch, from, track)).or_insert((0, vec![], 0));
        if seq >= e.0 || now().saturating_sub(e.2) > 3 { *e = (seq, data, now()); }
        drop(f);
        self.emit(Event::Server(sid));
    }
    /// One stream per person for my camera / screen frames.
    async fn video_writer(self: Arc<Self>, sid: ServerId, m: Member, mut rx: mpsc::Receiver<Vec<u8>>) {
        let me = self.identity.public();
        let proof = { let st = self.st(); match st.servers.iter().find(|s| s.file.id() == sid) { Some(s) => s.file.proof(&me), None => return } };
        let Ok(Ok(io)) = timeout(DIAL_TIMEOUT, self.transport.connect(&m.onion)).await else { self.voice.vout.lock().unwrap().remove(&m.id); return };
        let (conn, _rd) = self.new_conn(io);
        if !self.send_wire(&conn, &Wire::ServerHi { server: sid, from: me, proof }).await { self.voice.vout.lock().unwrap().remove(&m.id); return; }
        while let Ok(Some(f)) = timeout(std::time::Duration::from_secs(crate::servers::CONNECTED_SECS), rx.recv()).await {
            if self.stopping() || self.voice.cur.lock().unwrap().map(|c| c.0) != Some(sid) { break; }
            if !self.send_wire(&conn, &Wire::ServerFrame(f)).await { break; }
        }
        self.voice.vout.lock().unwrap().remove(&m.id);
    }
    async fn voice_writer(self: Arc<Self>, sid: ServerId, m: Member, mut rx: mpsc::Receiver<Vec<u8>>) {
        let me = self.identity.public();
        let proof = { let st = self.st(); match st.servers.iter().find(|s| s.file.id() == sid) { Some(s) => s.file.proof(&me), None => return } };
        let Ok(Ok(io)) = timeout(DIAL_TIMEOUT, self.transport.connect(&m.onion)).await else { self.voice.out.lock().unwrap().remove(&m.id); return };
        let (conn, _rd) = self.new_conn(io);
        if !self.send_wire(&conn, &Wire::ServerHi { server: sid, from: me, proof }).await { self.voice.out.lock().unwrap().remove(&m.id); return; }
        // Nothing to send for 3 minutes: disconnect (reconnects when there is).
        while let Ok(Some(f)) = timeout(std::time::Duration::from_secs(crate::servers::CONNECTED_SECS), rx.recv()).await {
            if self.stopping() || self.voice.cur.lock().unwrap().map(|c| c.0) != Some(sid) { break; }
            if !self.send_wire(&conn, &Wire::ServerFrame(f)).await { break; }
        }
        self.voice.out.lock().unwrap().remove(&m.id);
    }
}

/// A voice channel, or (communities) a thread: a thread can hold a call too.
fn voice_ok(f: &server::ServerFile, ch: &ChannelId) -> bool {
    f.channels().iter().any(|c| &c.id == ch && server::is_voice_channel(&c.name)) || (f.is_community() && f.thread_of(ch).is_some())
}
