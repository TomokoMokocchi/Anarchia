//! Call media policy that works over Tor (TCP: ordered, bursty, high-latency).
//!
//! * Voice: Opus, 48 kHz mono, 20 ms frames, ~24 kbps VOIP mode with DTX + in-band
//!   FEC => ~60-80 byte packets, 50/s (~5 KB/s with overhead). Cheap enough for Tor.
//! * Video: independent compressed images (no inter-frame dependencies, so a late
//!   or dropped frame never corrupts the next one), 4:2:0, 20 FPS target at 420
//!   lines, stepping DOWN automatically when Tor can't keep up.
//! * Voice and video go on separate Tor streams so a fat video frame never delays audio.
//! This module is codec-free and OS-free: pure logic, unit-tested.
use std::collections::BTreeMap;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_FRAME_MS: u32 = 20;
pub const AUDIO_BITRATE_BPS: u32 = 24_000;
pub const AUDIO_JITTER_TARGET_FRAMES: usize = 8; // 160 ms; Tor jitter is high
pub const AUDIO_JITTER_MAX_FRAMES: usize = 30;   // 600 ms cap, then skip ahead to stay "live"

/// Plaintext prefix of every media packet (sealed afterwards by `call::seal_media`).
/// Layout: flags(1) | ts_ms(4, LE) | payload
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaHeader { pub ts_ms: u32, pub keyframe: bool }

pub fn pack(h: MediaHeader, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + payload.len());
    v.push(h.keyframe as u8);
    v.extend_from_slice(&h.ts_ms.to_le_bytes());
    v.extend_from_slice(payload);
    v
}
pub fn unpack(b: &[u8]) -> Option<(MediaHeader, &[u8])> {
    if b.len() < 5 { return None; }
    Some((MediaHeader { keyframe: b[0] & 1 == 1, ts_ms: u32::from_le_bytes(b[1..5].try_into().ok()?) }, &b[5..]))
}

// ---------- audio jitter buffer ----------
#[derive(Debug, PartialEq, Eq)]
pub enum Playout { Frame(Vec<u8>), /// ask Opus for packet-loss concealment
    Lost, NotReady }

pub struct JitterBuffer {
    q: BTreeMap<u64, Vec<u8>>,
    next: Option<u64>,
    primed: bool,
    target: usize,
    max: usize,
    pub late_dropped: u64,
    pub skipped: u64,
}
impl JitterBuffer {
    pub fn new(target: usize, max: usize) -> Self { Self { q: BTreeMap::new(), next: None, primed: false, target, max, late_dropped: 0, skipped: 0 } }
    pub fn push(&mut self, seq: u64, data: Vec<u8>) {
        if self.next.map_or(false, |n| seq < n) { self.late_dropped += 1; return; }
        self.q.insert(seq, data);
        // After a stall TCP delivers a burst. Don't build up seconds of delay: skip ahead.
        while self.q.len() > self.max {
            let k = *self.q.keys().next().unwrap();
            self.q.remove(&k);
            self.skipped += 1;
            self.next = self.q.keys().next().copied();
        }
    }
    /// Call every 20 ms from the playback clock.
    pub fn pop(&mut self) -> Playout {
        if !self.primed {
            if self.q.len() < self.target { return Playout::NotReady; }
            self.primed = true;
            self.next = self.q.keys().next().copied();
        }
        let n = match self.next { Some(n) => n, None => { self.primed = false; return Playout::NotReady; } };
        if let Some(d) = self.q.remove(&n) { self.next = Some(n + 1); return Playout::Frame(d); }
        match self.q.keys().next_back() {
            // Enough later frames are queued that `n` must be lost: conceal it and move on.
            Some(&newest) if newest.saturating_sub(n) >= self.target as u64 => { self.next = Some(n + 1); Playout::Lost }
            // `n` is just late but some frames are still queued: keep the cushion and wait for it.
            Some(_) => Playout::NotReady,
            // Fully drained (underrun): re-prime so we rebuild the jitter cushion before playing
            // again, instead of chasing each frame the instant it arrives (which chops speech).
            None => { self.primed = false; Playout::NotReady }
        }
    }
}

// ---------- video ----------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoTier { pub height: u32, pub fps: u32, pub quality: u8 }
impl VideoTier {
    pub fn width(&self) -> u32 { (self.height * 16 / 9) & !1 } // 16:9, even (4:2:0 needs even dims)
}
/// Best first. Tier 0 is the requested profile: 20 FPS at 420 lines.
pub const LADDER: [VideoTier; 5] = [
    VideoTier { height: 420, fps: 20, quality: 55 },
    VideoTier { height: 420, fps: 20, quality: 35 },
    VideoTier { height: 360, fps: 15, quality: 35 },
    VideoTier { height: 240, fps: 15, quality: 30 },
    VideoTier { height: 240, fps: 10, quality: 25 },
];

/// Holds only the newest frame. Over a congested circuit an old frame is worthless:
/// replace instead of queueing, and count what we dropped.
#[derive(Default)]
pub struct LatestFrame<T> { slot: Option<T>, pub dropped: u64, pub sent: u64 }
impl<T> LatestFrame<T> {
    pub fn new() -> Self { Self { slot: None, dropped: 0, sent: 0 } }
    pub fn submit(&mut self, f: T) { if self.slot.replace(f).is_some() { self.dropped += 1; } }
    pub fn take(&mut self) -> Option<T> { let f = self.slot.take(); if f.is_some() { self.sent += 1; } f }
}

#[cfg(test)]
mod jitter_tests {
    use super::*;
    fn f(j: &mut JitterBuffer) -> Playout { j.pop() }
    #[test]
    fn primes_then_plays_in_order() {
        let mut j = JitterBuffer::new(3, 10);
        j.push(0, vec![0]); j.push(1, vec![1]);
        assert_eq!(f(&mut j), Playout::NotReady); // under target, still priming
        j.push(2, vec![2]);
        assert_eq!(f(&mut j), Playout::Frame(vec![0]));
        assert_eq!(f(&mut j), Playout::Frame(vec![1]));
        assert_eq!(f(&mut j), Playout::Frame(vec![2]));
    }
    #[test]
    fn reprimes_after_a_full_underrun() {
        let mut j = JitterBuffer::new(3, 10);
        for s in 0..3 { j.push(s, vec![s as u8]); }
        for _ in 0..3 { let _ = f(&mut j); } // drain the three primed frames
        // Drained: must wait and rebuild the cushion, not chase single frames.
        assert_eq!(f(&mut j), Playout::NotReady);
        j.push(3, vec![3]); j.push(4, vec![4]);
        assert_eq!(f(&mut j), Playout::NotReady); // still under target → keeps buffering
        j.push(5, vec![5]);
        assert_eq!(f(&mut j), Playout::Frame(vec![3])); // re-primed, plays from the rebuilt cushion
    }
}

/// Steps quality down quickly, back up slowly. Feed it once per second.
pub struct AdaptiveVideo { tier: usize, bad: u32, good: u32, pub locked: bool }
impl AdaptiveVideo {
    pub fn new() -> Self { Self { tier: 0, bad: 0, good: 0, locked: false } }
    pub fn tier(&self) -> VideoTier { LADDER[self.tier] }
    /// `backlog_ms`: how long writes to the Tor stream were blocked / data waited.
    /// `drop_pct`: % of captured frames replaced before sending in the last second.
    pub fn observe(&mut self, backlog_ms: u32, drop_pct: u32) -> VideoTier {
        if self.locked { return self.tier(); }
        if backlog_ms > 400 || drop_pct > 25 { self.bad += 1; self.good = 0; }
        else if backlog_ms < 60 && drop_pct == 0 { self.good += 1; self.bad = 0; }
        else { self.bad = 0; self.good = 0; }
        if self.bad >= 2 && self.tier + 1 < LADDER.len() { self.tier += 1; self.bad = 0; }
        if self.good >= 10 && self.tier > 0 { self.tier -= 1; self.good = 0; }
        self.tier()
    }
}
