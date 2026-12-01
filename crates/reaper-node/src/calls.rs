//! 1:1 calls over Tor: signalling over the E2E chat stream (`Payload::Call`), media on separate
//! streams, one per track (voice, screen video, screen audio), each opened with `Wire::MediaHi`.
//! Media frames are sealed with per-call, per-direction keys (`Session::call_key`).
//! The engine only moves opaque, already-encoded frames: capture/encode/playback is the app's job.
use crate::node::{now, rand_id, Event, Inner, Node, NodeError, DIAL_TIMEOUT};
use reaper_core::call::{open_media, seal_media, CallRoute, CallSignal, Track};
use reaper_core::identity::PublicId;
use reaper_core::protocol::{Payload, Wire};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

const RING_SECS: u64 = 45;

#[derive(Clone, Debug)]
pub enum CallEvent { Incoming(PublicId), Started(PublicId), Ended(PublicId, String), Tracks(PublicId) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallStage { Ringing { incoming: bool }, Active }

#[derive(Clone, Debug)]
pub struct CallInfo { pub peer: PublicId, pub call_id: [u8; 16], pub stage: CallStage, pub remote_tracks: Vec<Track>, pub my_tracks: Vec<Track>, pub since: u64 }

/// A decrypted media frame from the peer.
pub struct MediaPacket { pub peer: PublicId, pub track: Track, pub seq: u64, pub data: Vec<u8> }

struct CallState { info: CallInfo, senders: HashMap<Track, mpsc::Sender<Vec<u8>>> }

pub(crate) struct Calls {
    cur: Mutex<Option<CallState>>,
    tx: mpsc::Sender<MediaPacket>,
    rx: Mutex<Option<mpsc::Receiver<MediaPacket>>>,
}
impl Default for Calls {
    fn default() -> Self { let (tx, rx) = mpsc::channel(1024); Calls { cur: Mutex::new(None), tx, rx: Mutex::new(Some(rx)) } }
}
impl Calls {
    pub(crate) fn peer(&self) -> Option<PublicId> { self.cur.lock().unwrap().as_ref().map(|c| c.info.peer) }
    pub(crate) fn clear(&self) { *self.cur.lock().unwrap() = None; }
    pub(crate) fn accepts_media(&self, peer: PublicId, call_id: [u8; 16]) -> bool {
        self.cur.lock().unwrap().as_ref().map_or(false, |c| c.info.peer == peer && c.info.call_id == call_id && c.info.stage == CallStage::Active)
    }
    pub(crate) fn remote_track_closed(&self, _peer: PublicId, _t: Track) {}
}

impl Node {
    pub fn call_info(&self) -> Option<CallInfo> { self.inner.calls.cur.lock().unwrap().as_ref().map(|c| c.info.clone()) }
    /// The app takes this once and plays what arrives.
    pub fn take_media_rx(&self) -> Option<mpsc::Receiver<MediaPacket>> { self.inner.calls.rx.lock().unwrap().take() }

    pub async fn start_call(&self, peer: PublicId) -> Result<(), NodeError> {
        let i = self.inner.clone();
        i.check_sendable(peer)?;
        if i.voice_in_channel() { return Err(NodeError::other("leave the voice channel first")); }
        let call_id = rand_id();
        {
            let mut g = i.calls.cur.lock().unwrap();
            if g.is_some() { return Err(NodeError::other("you're already in a call")); }
            *g = Some(CallState { info: CallInfo { peer, call_id, stage: CallStage::Ringing { incoming: false }, remote_tracks: vec![], my_tracks: vec![Track::Audio], since: now() }, senders: HashMap::new() });
        }
        i.emit(Event::Call(CallEvent::Tracks(peer)));
        if !i.send_ephemeral_dial(peer, Payload::Call(CallSignal::Invite { call_id, tracks: vec![Track::Audio], route: CallRoute::Tor })).await {
            i.end_local(call_id, "they're offline");
            return Err(NodeError::other("they're offline"));
        }
        let i2 = i.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(RING_SECS)).await;
            let still = i2.calls.cur.lock().unwrap().as_ref().map_or(false, |c| c.info.call_id == call_id && c.info.stage != CallStage::Active);
            if still { i2.send_ephemeral(peer, Payload::Call(CallSignal::End { call_id })).await; i2.end_local(call_id, "no answer"); }
        });
        Ok(())
    }

    pub async fn accept_call(&self) -> Result<(), NodeError> {
        let i = &self.inner;
        let (peer, call_id) = {
            let mut g = i.calls.cur.lock().unwrap();
            let c = g.as_mut().ok_or(NodeError::other("no call"))?;
            if c.info.stage != (CallStage::Ringing { incoming: true }) { return Err(NodeError::other("nothing to answer")); }
            c.info.stage = CallStage::Active; c.info.since = now();
            (c.info.peer, c.info.call_id)
        };
        if !i.send_ephemeral_dial(peer, Payload::Call(CallSignal::Accept { call_id, route: CallRoute::Tor })).await {
            i.end_local(call_id, "connection lost");
            return Err(NodeError::other("connection lost"));
        }
        i.emit(Event::Call(CallEvent::Started(peer)));
        Ok(())
    }

    /// Hang up, decline, or cancel.
    pub async fn end_call(&self) {
        let i = &self.inner;
        let Some((peer, call_id, ringing_in)) = i.calls.cur.lock().unwrap().as_ref().map(|c| (c.info.peer, c.info.call_id, c.info.stage == CallStage::Ringing { incoming: true })) else { return };
        let sig = if ringing_in { CallSignal::Decline { call_id } } else { CallSignal::End { call_id } };
        i.end_local(call_id, "ended");
        let _ = timeout(Duration::from_secs(5), i.send_ephemeral(peer, Payload::Call(sig))).await;
    }

    /// Start/stop sending screen video (+ its audio) in the current call.
    pub async fn set_sharing(&self, track: Track, on: bool) {
        let i = &self.inner;
        let Some((peer, call_id)) = ({
            let mut g = i.calls.cur.lock().unwrap();
            g.as_mut().map(|c| {
                c.info.my_tracks.retain(|t| *t != track);
                if on { c.info.my_tracks.push(track); } else { c.senders.remove(&track); }
                (c.info.peer, c.info.call_id)
            })
        }) else { return };
        let sig = if on { CallSignal::AddTrack { call_id, track } } else { CallSignal::RemoveTrack { call_id, track } };
        i.send_ephemeral(peer, Payload::Call(sig)).await;
        i.emit(Event::Call(CallEvent::Tracks(peer)));
    }

    /// Queue one encoded frame. Never blocks: if Tor can't keep up, frames are dropped
    /// (video keeps only the newest; voice tolerates a short backlog). Safe to call from any thread.
    pub fn send_media(&self, track: Track, data: Vec<u8>) -> bool {
        let i = &self.inner;
        // No 1:1 call but in a voice channel / thread call: camera and screen go to the group.
        if i.calls.cur.lock().unwrap().is_none() {
            return match track { Track::Video => self.send_group_media(1, data), Track::Screen => self.send_group_media(2, data), _ => false };
        }
        let tx = {
            let mut g = i.calls.cur.lock().unwrap();
            let Some(c) = g.as_mut() else { return false };
            if c.info.stage != CallStage::Active { return false; }
            let (peer, call_id) = (c.info.peer, c.info.call_id);
            c.senders.entry(track).or_insert_with(|| {
                let cap = if track == Track::Screen || track == Track::Video { 2 } else { 25 };
                let (tx, rx) = mpsc::channel(cap);
                i.rt.spawn(i.clone().media_writer(peer, call_id, track, rx));
                tx
            }).clone()
        };
        tx.try_send(data).is_ok()
    }
}

impl Inner {
    fn end_local(&self, call_id: [u8; 16], why: &str) {
        let peer = {
            let mut g = self.calls.cur.lock().unwrap();
            if g.as_ref().map_or(true, |c| c.info.call_id != call_id) { return; }
            g.take().map(|c| c.info.peer)
        };
        if let Some(p) = peer { self.emit(Event::Call(CallEvent::Ended(p, why.into()))); }
    }

    pub(crate) fn on_call_signal(self: &Arc<Self>, peer: PublicId, sig: CallSignal) {
        match sig {
            CallSignal::Invite { call_id, .. } => {
                let busy = {
                    let mut g = self.calls.cur.lock().unwrap();
                    if g.is_some() { true } else {
                        *g = Some(CallState { info: CallInfo { peer, call_id, stage: CallStage::Ringing { incoming: true }, remote_tracks: vec![Track::Audio], my_tracks: vec![Track::Audio], since: now() }, senders: HashMap::new() });
                        false
                    }
                };
                if busy {
                    let me = self.clone();
                    tokio::spawn(async move { me.send_ephemeral(peer, Payload::Call(CallSignal::Decline { call_id })).await; });
                    return;
                }
                let name = self.st().contacts.get(&peer).map(|c| c.display_name()).unwrap_or_default();
                self.emit(Event::Call(CallEvent::Incoming(peer)));
                self.emit(Event::Notify { title: name, body: "is calling you".into(), ping: true });
                let me = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(RING_SECS + 5)).await;
                    let still = me.calls.cur.lock().unwrap().as_ref().map_or(false, |c| c.info.call_id == call_id && c.info.stage != CallStage::Active);
                    if still { me.end_local(call_id, "missed call"); }
                });
            }
            CallSignal::Accept { call_id, .. } => {
                let ok = {
                    let mut g = self.calls.cur.lock().unwrap();
                    match g.as_mut() {
                        Some(c) if c.info.call_id == call_id && c.info.peer == peer && c.info.stage == (CallStage::Ringing { incoming: false }) => {
                            c.info.stage = CallStage::Active; c.info.since = now(); c.info.remote_tracks = vec![Track::Audio]; true
                        }
                        _ => false,
                    }
                };
                if ok { self.emit(Event::Call(CallEvent::Started(peer))); }
            }
            CallSignal::Decline { call_id } => self.end_local(call_id, "declined"),
            CallSignal::End { call_id } => self.end_local(call_id, "ended"),
            CallSignal::AddTrack { call_id, track } | CallSignal::RemoveTrack { call_id, track } => {
                let add = matches!(sig, CallSignal::AddTrack { .. });
                let ok = {
                    let mut g = self.calls.cur.lock().unwrap();
                    g.as_mut().filter(|c| c.info.call_id == call_id && c.info.peer == peer).map(|c| {
                        c.info.remote_tracks.retain(|t| *t != track);
                        if add { c.info.remote_tracks.push(track); }
                    }).is_some()
                };
                if ok { self.emit(Event::Call(CallEvent::Tracks(peer))); }
            }
        }
    }

    pub(crate) fn on_media(&self, peer: PublicId, call_id: [u8; 16], track: Track, seq: u64, data: &[u8]) {
        let key = { let st = self.st(); match st.contacts.get(&peer) { Some(c) => c.session.call_key(&call_id, !c.session.is_initiator()), None => return } };
        if let Ok(plain) = open_media(&key, track, seq, data) {
            let _ = self.calls.tx.try_send(MediaPacket { peer, track, seq, data: plain });
        }
    }

    /// One outgoing media stream; reconnects while the call lasts.
    async fn media_writer(self: Arc<Self>, peer: PublicId, call_id: [u8; 16], track: Track, mut rx: mpsc::Receiver<Vec<u8>>) {
        let key = { let st = self.st(); match st.contacts.get(&peer) { Some(c) => c.session.call_key(&call_id, c.session.is_initiator()), None => return } };
        let mut seq = 0u64;
        'outer: loop {
            if !self.calls.accepts_media(peer, call_id) || self.stopping() { break; }
            let Some((onion, tag)) = self.dial_info(peer) else { break };
            let conn = match timeout(DIAL_TIMEOUT, self.transport.connect(&onion)).await {
                Ok(Ok(io)) => self.new_conn(io).0,
                _ => { tokio::time::sleep(Duration::from_secs(2)).await; continue; }
            };
            if !self.send_wire(&conn, &Wire::MediaHi { tag, call_id, track }).await { continue; }
            while let Some(frame) = rx.recv().await {
                let Ok(data) = seal_media(&key, track, seq, &frame) else { continue };
                if !self.send_wire(&conn, &Wire::Media { call_id, track, seq, data }).await { seq += 1; continue 'outer; }
                seq += 1;
            }
            break; // sender dropped: track stopped or call ended
        }
    }
}

impl Inner {
    /// Who I'm in a 1:1 call with, if anyone.
    pub(crate) fn call_peer(&self) -> Option<PublicId> { self.calls.cur.lock().unwrap().as_ref().map(|c| c.info.peer) }
}
