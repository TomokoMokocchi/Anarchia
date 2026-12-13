//! Per-friend notification sounds: the usual sound, none, or a sound file the user picked.
//! Kept in the encrypted data file on this device only (never sent anywhere).
use crate::node::Node;
use reaper_core::identity::PublicId;
use serde::{Deserialize, Serialize};

/// The biggest sound file kept (a few seconds of MP3/OGG, or a short WAV).
pub const MAX_SOUND_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub enum PingSound {
    /// The app's usual sound (and taskbar flash).
    #[default]
    Default,
    /// No sound or flash for this person (the notification still shows).
    Off,
    /// This sound file instead (its name, for showing, and its bytes).
    Custom { name: String, data: Vec<u8> },
}

fn key(id: &PublicId) -> String { format!("psound:{}", id.0.iter().map(|b| format!("{b:02x}")).collect::<String>()) }

impl Node {
    pub fn ping_sound(&self, id: PublicId) -> PingSound { self.inner.st().ext7.get::<PingSound>(&key(&id)).unwrap_or_default() }
    /// Sets someone's sound. A custom sound over `MAX_SOUND_BYTES` is refused.
    pub fn set_ping_sound(&self, id: PublicId, s: PingSound) -> Result<(), String> {
        if let PingSound::Custom { data, .. } = &s { if data.len() > MAX_SOUND_BYTES { return Err(format!("That file is too big (the limit is {} KB).", MAX_SOUND_BYTES / 1024)); } }
        {
            let mut st = self.inner.st();
            if s == PingSound::Default { st.ext7.kv.remove(&key(&id)); } else { st.ext7.set(&key(&id), &s); }
        }
        self.inner.save();
        Ok(())
    }
}
