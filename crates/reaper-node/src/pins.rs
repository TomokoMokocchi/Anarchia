//! Pins: channels and threads I pinned for quick access (my home screen). Only for me: never sent
//! to a server or a friend, only kept in step across my own devices (newest change wins).
use crate::node::Node;
use reaper_core::server::{ChannelId, ServerId};
use serde::{Deserialize, Serialize};

/// One pinned channel or thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    pub server: ServerId,
    /// The channel (for a thread: the thread's own channel).
    pub channel: ChannelId,
    /// A thread: its first post (to open it).
    pub thread: Option<[u8; 16]>,
    /// Its name when it was pinned (shown if it isn't known any more).
    pub label: String,
}
const PINS: &str = "pins";
const PINS_AT: &str = "pins_at";
pub const MAX_PINS: usize = 100;

/// When pins last changed, in milliseconds (devices compare it: the newest list wins).
fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

pub(crate) fn pins_of(st: &crate::state::State) -> (Vec<Pin>, u64) { (st.ext7.get(PINS).unwrap_or_default(), st.ext7.get(PINS_AT).unwrap_or(0)) }
/// A list from another of my devices: taken if it's newer than mine. True if it was.
pub(crate) fn take_pins(st: &mut crate::state::State, pins: Vec<Pin>, at: u64) -> bool {
    if at <= st.ext7.get::<u64>(PINS_AT).unwrap_or(0) { return false; }
    let mut pins = pins; pins.truncate(MAX_PINS);
    st.ext7.set(PINS, &pins);
    st.ext7.set(PINS_AT, &at);
    true
}

impl Node {
    /// My pins, in the order I pinned them.
    pub fn pins(&self) -> Vec<Pin> { pins_of(&self.inner.st()).0 }
    pub fn is_pinned(&self, server: ServerId, channel: ChannelId) -> bool { self.pins().iter().any(|p| p.server == server && p.channel == channel) }
    /// Pin a channel (`thread`: None) or a thread (`channel`: its thread channel, `thread`: its first post).
    pub fn pin(&self, server: ServerId, channel: ChannelId, thread: Option<[u8; 16]>, label: &str) {
        self.change_pins(|v| {
            if v.iter().any(|p| p.server == server && p.channel == channel) || v.len() >= MAX_PINS { return; }
            v.push(Pin { server, channel, thread, label: label.chars().take(80).collect() });
        });
    }
    pub fn unpin(&self, server: ServerId, channel: ChannelId) { self.change_pins(|v| v.retain(|p| !(p.server == server && p.channel == channel))); }
    /// Move a pin up (-1) or down (+1).
    pub fn move_pin(&self, server: ServerId, channel: ChannelId, by: i32) {
        self.change_pins(|v| {
            let Some(i) = v.iter().position(|p| p.server == server && p.channel == channel) else { return };
            let j = (i as i64 + by as i64).clamp(0, v.len() as i64 - 1) as usize;
            let p = v.remove(i); v.insert(j, p);
        });
    }
    fn change_pins(&self, f: impl FnOnce(&mut Vec<Pin>)) {
        {
            let mut st = self.inner.st();
            let (mut v, _) = pins_of(&st);
            let before = v.clone();
            f(&mut v);
            if v == before { return; }
            st.ext7.set(PINS, &v);
            st.ext7.set(PINS_AT, &now_ms());
        }
        self.inner.save();
        self.inner.emit(crate::node::Event::SettingsChanged);
        self.inner.sib_kick();
    }
}
