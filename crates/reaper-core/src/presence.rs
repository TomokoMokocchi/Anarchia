use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Status { Online, Idle, DoNotDisturb, Invisible, Offline }

pub const HEARTBEAT_SECS: u64 = 30;
pub const OFFLINE_AFTER_SECS: u64 = 95; // ~3 missed heartbeats

impl Status {
    /// What we actually broadcast: Invisible is announced as Offline.
    pub fn broadcast(self) -> Status { if self == Status::Invisible { Status::Offline } else { self } }
}

/// Status of a contact as seen locally.
pub fn effective(last: Status, last_seen: u64, now: u64) -> Status {
    if now.saturating_sub(last_seen) > OFFLINE_AFTER_SECS { Status::Offline } else { last }
}
