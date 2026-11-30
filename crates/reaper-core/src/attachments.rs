//! Attachments: ANY size, streamed in encrypted chunks directly peer-to-peer
//! (over Tor). They are NEVER written to a storage provider: `mailbox` only
//! accepts small `SealedMessage`s, and an offer carries metadata, not bytes.
//! Whether to download is each receiver's choice (see `settings::AutoDownload`).
use crate::{Error, Result};
use chacha20poly1305::{aead::{Aead, KeyInit, Payload}, ChaCha20Poly1305, Nonce};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

pub const CHUNK: usize = 256 * 1024;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct AttachmentOffer {
    pub id: [u8; 16],
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub hash: [u8; 32], // blake3 of plaintext
    pub key: [u8; 32],  // random per attachment; travels only inside E2E message
}

impl AttachmentOffer {
    pub fn chunk_count(&self) -> u64 { (self.size + CHUNK as u64 - 1) / CHUNK as u64 }

    /// Stream-hash a reader of any length and build an offer.
    pub fn from_reader<R: Read>(mut r: R, name: &str, mime: &str) -> Result<Self> {
        let (mut h, mut size, mut buf) = (blake3::Hasher::new(), 0u64, vec![0u8; CHUNK]);
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 { break; }
            h.update(&buf[..n]);
            size += n as u64;
        }
        let (mut id, mut key) = ([0u8; 16], [0u8; 32]);
        OsRng.fill_bytes(&mut id);
        OsRng.fill_bytes(&mut key);
        Ok(Self { id, name: name.into(), mime: mime.into(), size, hash: *h.finalize().as_bytes(), key })
    }
    /// Strip path separators etc. so a hostile name can't escape the download dir.
    pub fn safe_name(&self) -> String {
        let n: String = self.name.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }).collect();
        let n = n.trim_matches(|c| c == '.' || c == ' ');
        if n.is_empty() { "attachment".into() } else { n.chars().take(120).collect() }
    }
    pub fn encrypt_chunk(&self, index: u64, plain: &[u8]) -> Result<Vec<u8>> {
        seal_chunk(&self.key, index, index + 1 >= self.chunk_count(), plain)
    }
    pub fn decrypt_chunk(&self, index: u64, data: &[u8]) -> Result<Vec<u8>> {
        // "last" is derived from the signed offer, not from the sender's wire flag,
        // so truncation attacks fail authentication.
        open_chunk(&self.key, index, index + 1 >= self.chunk_count(), data)
    }
}

pub(crate) fn seal_chunk(key: &[u8; 32], index: u64, last: bool, plain: &[u8]) -> Result<Vec<u8>> {
    let c = ChaCha20Poly1305::new(key.into());
    c.encrypt(Nonce::from_slice(&nonce(index)), Payload { msg: plain, aad: &[last as u8] }).map_err(|_| Error::Crypto)
}
pub(crate) fn open_chunk(key: &[u8; 32], index: u64, last: bool, data: &[u8]) -> Result<Vec<u8>> {
    let c = ChaCha20Poly1305::new(key.into());
    c.decrypt(Nonce::from_slice(&nonce(index)), Payload { msg: data, aad: &[last as u8] }).map_err(|_| Error::Crypto)
}
fn nonce(i: u64) -> [u8; 12] { let mut n = [0u8; 12]; n[4..].copy_from_slice(&i.to_le_bytes()); n }

/// Receives chunks in order, writes plaintext, verifies the final hash.
pub struct AttachmentReceiver<W: Write> {
    offer: AttachmentOffer,
    out: W,
    hasher: blake3::Hasher,
    next: u64,
}

impl<W: Write> AttachmentReceiver<W> {
    pub fn new(offer: AttachmentOffer, out: W) -> Self { Self { offer, out, hasher: blake3::Hasher::new(), next: 0 } }
    /// Resume a partial download: `existing` is what is already on disk
    /// (must be a whole number of chunks; caller truncates any partial tail).
    pub fn resume<R: Read>(offer: AttachmentOffer, out: W, mut existing: R) -> Result<Self> {
        let mut me = Self::new(offer, out);
        let mut buf = vec![0u8; CHUNK];
        loop {
            let mut got = 0;
            while got < CHUNK { let n = existing.read(&mut buf[got..])?; if n == 0 { break; } got += n; }
            if got == 0 { break; }
            if got != CHUNK && me.next + 1 != me.offer.chunk_count() { return Err(Error::Crypto); }
            me.hasher.update(&buf[..got]);
            me.next += 1;
        }
        Ok(me)
    }
    pub fn next_index(&self) -> u64 { self.next }
    pub fn is_complete(&self) -> bool { self.next >= self.offer.chunk_count() }
    pub fn push(&mut self, index: u64, data: &[u8]) -> Result<()> {
        if index != self.next || self.is_complete() { return Err(Error::Replay); }
        let plain = self.offer.decrypt_chunk(index, data)?;
        self.hasher.update(&plain);
        self.out.write_all(&plain)?;
        self.next += 1;
        Ok(())
    }
    pub fn finish(mut self) -> Result<()> {
        if !self.is_complete() || *self.hasher.finalize().as_bytes() != self.offer.hash { return Err(Error::Crypto); }
        self.out.flush()?;
        Ok(())
    }
}
