//! Voice / video / screenshare signalling + media-frame crypto.
//! Capture/encode/render (Opus, VP9/AV1, screen capture) lives in the media
//! crate; this module is platform-neutral so mobile can reuse it.
use crate::{Error, Result};
use chacha20poly1305::{aead::{Aead, KeyInit}, ChaCha20Poly1305, Nonce};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Track { Audio, Video, Screen, /** system/app audio that goes with a screenshare */ ScreenAudio }

/// Tor carries TCP only, so calls over Tor are high-latency but anonymous.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum CallRoute {
    /// Default. Hidden from peer and network (expect ~0.3-1s of delay).
    Tor,
    /// Opt-in per call, both sides must accept: direct UDP, low latency, REVEALS IP to the peer.
    Direct,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CallSignal {
    Invite { call_id: [u8; 16], tracks: Vec<Track>, route: CallRoute },
    Accept { call_id: [u8; 16], route: CallRoute },
    Decline { call_id: [u8; 16] },
    AddTrack { call_id: [u8; 16], track: Track },
    RemoveTrack { call_id: [u8; 16], track: Track },
    End { call_id: [u8; 16] },
}

pub fn seal_media(key: &[u8; 32], track: Track, seq: u64, frame: &[u8]) -> Result<Vec<u8>> {
    ChaCha20Poly1305::new(key.into()).encrypt(Nonce::from_slice(&nonce(seq)), chacha20poly1305::aead::Payload { msg: frame, aad: &[track as u8] }).map_err(|_| Error::Crypto)
}
pub fn open_media(key: &[u8; 32], track: Track, seq: u64, data: &[u8]) -> Result<Vec<u8>> {
    ChaCha20Poly1305::new(key.into()).decrypt(Nonce::from_slice(&nonce(seq)), chacha20poly1305::aead::Payload { msg: data, aad: &[track as u8] }).map_err(|_| Error::Crypto)
}
fn nonce(s: u64) -> [u8; 12] { let mut n = [0u8; 12]; n[4..].copy_from_slice(&s.to_le_bytes()); n }
