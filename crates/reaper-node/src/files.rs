//! Attachments, peer-to-peer only (never via any cloud).
//!
//! * Sending a file does NOT copy it: the message remembers the original path and the bytes are
//!   read from there when the recipient downloads. If the file is deleted/changed later, both
//!   sides see it as missing.
//! * Pasted images are the exception: they have no file, so a copy goes into the image cache,
//!   which is cleaned after the configured number of days (or never).
//! * Downloads run on their own Tor stream (`Wire::Fetch`) so chat isn't blocked behind file
//!   chunks. The stream is only served if its routing tag belongs to the friend the attachment was
//!   sent to, and every chunk is encrypted with a per-file key only that friend has.
//! * Received files under the per-type limit (Settings > auto-download) download automatically
//!   while the sender is online; bigger ones wait for the user to click Download.
use crate::node::{now, rand_id, Event, Inner, Node, NodeError, Conn, DIAL_TIMEOUT, IO_TIMEOUT};
use crate::state::*;
use crate::transport::read_wire;
use reaper_core::attachments::{AttachmentOffer, AttachmentReceiver, CHUNK};
use reaper_core::identity::PublicId;
use reaper_core::protocol::{MsgId, Payload, Wire};
use reaper_core::settings::DownloadDecision;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::time::timeout;

#[derive(Default)]
pub(crate) struct Files {
    /// attachment id -> (bytes received, total)
    pub(crate) progress: Mutex<HashMap<[u8; 16], (u64, u64)>>,
    pub(crate) busy: Mutex<HashSet<[u8; 16]>>,
    /// Why the last download of a server attachment failed (shown on its card).
    pub(crate) errors: Mutex<HashMap<[u8; 16], String>>,
}

/// Guess a MIME type from the extension (enough to pick inline image/video display).
pub fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png", Some("jpg" | "jpeg") => "image/jpeg", Some("gif") => "image/gif",
        Some("webp") => "image/webp", Some("bmp") => "image/bmp",
        Some("mp4" | "m4v") => "video/mp4", Some("webm") => "video/webm", Some("mov") => "video/quicktime", Some("mkv") => "video/x-matroska", Some("avi") => "video/x-msvideo",
        Some("mp3") => "audio/mpeg", Some("ogg" | "opus") => "audio/ogg", Some("wav") => "audio/wav", Some("flac") => "audio/flac", Some("m4a") => "audio/mp4",
        Some("txt" | "log" | "md") => "text/plain", Some("pdf") => "application/pdf", Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

impl Node {
    /// Where pasted and received images are kept (auto-cleaned per Settings).
    pub fn image_cache_dir(&self) -> PathBuf { self.inner.dir.join("cache").join("images") }

    /// Send a file from its ORIGINAL location (it is not copied). Hashing a big file takes a moment.
    pub async fn send_file(&self, to: PublicId, path: &Path) -> Result<MsgId, NodeError> { self.send_file_ext(to, path, false).await }

    /// Save a pasted image (PNG bytes) into the image cache and send it.
    pub async fn send_pasted_image(&self, to: PublicId, png: &[u8]) -> Result<MsgId, NodeError> {
        let dir = self.image_cache_dir();
        std::fs::create_dir_all(&dir)?;
        // Named by content: pasting the same image again reuses the file instead of storing a copy.
        let name = format!("pasted-{}.png", &blake3::hash(png).to_hex()[..20]);
        let p = dir.join(name);
        if std::fs::metadata(&p).map_or(true, |m| m.len() != png.len() as u64) { std::fs::write(&p, png)?; }
        self.send_file_ext(to, &p, true).await
    }

    async fn send_file_ext(&self, to: PublicId, path: &Path, cached: bool) -> Result<MsgId, NodeError> {
        let i = self.inner.clone();
        i.check_sendable(to)?;
        let path = std::fs::canonicalize(path)?;
        if !path.is_file() { return Err(NodeError::other("that isn't a file")); }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
        let mime = mime_for(&path).to_string();
        let p2 = path.clone();
        let offer = tokio::task::spawn_blocking(move || -> Result<AttachmentOffer, NodeError> {
            Ok(AttachmentOffer::from_reader(std::io::BufReader::new(std::fs::File::open(&p2)?), &name, &mime)?)
        }).await.map_err(|e| NodeError::other(e.to_string()))??;
        let (msg_id, sent_at) = (rand_id(), now());
        {
            let mut st = i.st();
            if let Some(c) = st.contacts.get_mut(&to) { c.last_activity = sent_at; }
            st.messages.push(ChatMsg { id: msg_id, contact: to, outgoing: true, sent_at, body: String::new(), reply_to: None, state: MsgState::Queued, seen: true,
                attachments: vec![ChatAttachment { offer: offer.clone(), path: Some(path), state: FileState::Local, cached }], previews: vec![], backed_up: false, mentions_me: false });
        }
        i.save();
        i.emit(Event::Message(to, msg_id));
        i.send_durable(to, Payload::Attachment { msg_id, offer, sent_at }, Some(msg_id))?;
        Ok(msg_id)
    }

    /// Start (or resume) downloading an attachment someone sent me. Needs them online.
    pub fn download(&self, from: PublicId, msg_id: MsgId, att: [u8; 16]) {
        let i = self.inner.clone();
        tokio::spawn(async move { let _ = i.fetch_file(from, msg_id, att).await; });
    }
    /// (received, total) bytes while a download is running.
    pub fn file_progress(&self, att: &[u8; 16]) -> Option<(u64, u64)> { self.inner.files.progress.lock().unwrap().get(att).copied() }
    pub fn is_downloading(&self, att: &[u8; 16]) -> bool { self.inner.files.busy.lock().unwrap().contains(att) }
}


/// `dir/name`, or `dir/name (2)` ... if taken.
pub(crate) fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let free = |p: &Path| !p.exists() && !PathBuf::from(format!("{}.part", p.display())).exists();
    let p = dir.join(name);
    if free(&p) { return p; }
    let (stem, ext) = match name.rsplit_once('.') { Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")), _ => (name.to_string(), String::new()) };
    (2..).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| free(p)).unwrap()
}

impl Inner {
    fn find_att(&self, contact: PublicId, msg: MsgId, att: [u8; 16]) -> Option<ChatAttachment> {
        self.st().messages.iter().find(|m| m.id == msg && m.contact == contact)?.attachments.iter().find(|a| a.offer.id == att).cloned()
    }
    fn update_att(&self, contact: PublicId, att: [u8; 16], f: impl FnOnce(&mut ChatAttachment)) {
        let found = {
            let mut st = self.st();
            st.messages.iter_mut().filter(|m| m.contact == contact).flat_map(|m| m.attachments.iter_mut()).find(|a| a.offer.id == att).map(f).is_some()
        };
        if found { self.save(); self.emit(Event::File(contact, att)); }
    }

    /// Received an offer: download now if it's under my auto-download limit and the sender is online.
    /// I already have this exact file (same hash and size) from an earlier message, either direction:
    /// point this attachment at it instead of downloading or storing it again.
    pub(crate) fn reuse_existing(&self, from: PublicId, att: [u8; 16]) -> bool {
        let found = {
            let st = self.st();
            let Some(offer) = st.messages.iter().filter(|m| m.contact == from).flat_map(|m| m.attachments.iter()).find(|a| a.offer.id == att).map(|a| a.offer.clone()) else { return false };
            st.messages.iter().flat_map(|m| m.attachments.iter())
                .filter(|a| a.offer.id != att && a.offer.hash == offer.hash && a.offer.size == offer.size && a.available())
                .find(|a| a.path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map_or(false, |m| m.len() == offer.size))
                .map(|a| (a.path.clone(), a.cached))
        };
        let Some((path, cached)) = found else { return false };
        self.update_att(from, att, |x| { x.state = FileState::Done; x.path = path; x.cached = cached; });
        true
    }

    pub(crate) fn maybe_auto_download(self: &Arc<Self>, from: PublicId, msg: MsgId, att: [u8; 16]) {
        if self.reuse_existing(from, att) { return; }
        let Some(a) = self.find_att(from, msg, att) else { return };
        if self.st().settings.auto_download.decide(&a.offer.mime, a.offer.size) == DownloadDecision::Auto {
            // On-demand: this auto-download is ephemeral, tagged to the DM it belongs to, so it's
            // swept a few minutes after the user leaves that DM (unless it's open in a player).
            if self.on_demand() { self.note_ephemeral(att, Node::dm_conv_key(from)); }
            let i = self.clone();
            tokio::spawn(async move { let _ = i.fetch_file(from, msg, att).await; });
        }
    }

    pub(crate) fn mark_remote_gone(&self, from: PublicId, att: [u8; 16]) {
        self.update_att(from, att, |a| if a.state != FileState::Done { a.state = FileState::Gone; });
    }

    /// Receiver: one download on its own stream, resuming from a `.part` file.
    async fn fetch_file(self: &Arc<Self>, from: PublicId, msg: MsgId, att: [u8; 16]) -> Result<(), NodeError> {
        let a = self.find_att(from, msg, att).ok_or(NodeError::NoSuchContact)?;
        if a.available() || a.state == FileState::Gone { return Ok(()); }
        if self.reuse_existing(from, att) { return Ok(()); }
        if !self.files.busy.lock().unwrap().insert(att) { return Ok(()); }
        let r = self.fetch_inner(from, a).await;
        self.files.busy.lock().unwrap().remove(&att);
        self.files.progress.lock().unwrap().remove(&att);
        if let Err(e) = &r {
            tracing::debug!("download failed: {e}");
            self.update_att(from, att, |a| if a.state == FileState::Partial { a.state = FileState::Remote; });
        }
        r
    }

    async fn fetch_inner(self: &Arc<Self>, from: PublicId, a: ChatAttachment) -> Result<(), NodeError> {
        self.check_sendable(from)?;
        let offer = a.offer.clone();
        let (cached, dir) = {
            let st = self.st();
            let small_image = a.is_image() && offer.size <= 16 * 1024 * 1024;
            if small_image { (true, self.dir.join("cache").join("images")) } else { (false, st.settings.attachments_dir.clone()) }
        };
        std::fs::create_dir_all(&dir)?;
        // Keep using the same target (and its .part) across retries.
        let target = match a.path.clone().filter(|_| a.state == FileState::Partial) { Some(p) => p, None => unique_path(&dir, &offer.safe_name()) };
        let part = PathBuf::from(format!("{}.part", target.display()));
        self.update_att(from, offer.id, |x| { x.state = FileState::Partial; x.path = Some(target.clone()); x.cached = cached; });

        // Whole chunks already on disk count; a partial tail is cut off.
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) / CHUNK as u64 * CHUNK as u64;
        let f = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&part)?;
        f.set_len(have)?;
        let mut rx = {
            let mut existing = std::fs::File::open(&part)?;
            let mut out = f.try_clone()?;
            out.seek(SeekFrom::End(0))?;
            AttachmentReceiver::resume(offer.clone(), out, &mut existing)?
        };
        self.files.progress.lock().unwrap().insert(offer.id, (rx.next_index() * CHUNK as u64, offer.size));

        let (_, tag) = self.dial_info(from).ok_or(NodeError::NoSuchContact)?;
        // The file is on the device that sent it: try each of their devices until one has it.
        let targets = self.dial_targets(from);
        let mut picked = None;
        let mut last_err = NodeError::other("timed out");
        for (k, onion) in targets.iter().enumerate() {
            let last = k + 1 == targets.len();
            let Ok(Ok(io)) = timeout(DIAL_TIMEOUT, self.transport.connect(onion)).await else { continue };
            let (conn, mut rd) = self.new_conn(io);
            if !self.send_wire(&conn, &Wire::Fetch { tag, id: offer.id, start_chunk: rx.next_index() }).await { last_err = NodeError::other("connection lost"); continue; }
            if rx.is_complete() { picked = Some((conn, rd, None)); break; }
            match timeout(IO_TIMEOUT * 2, read_wire(&mut rd)).await {
                Ok(Ok(Some(w @ Wire::Chunk { .. }))) => { picked = Some((conn, rd, Some(w))); break; }
                Ok(Ok(Some(Wire::FileGone { id }))) if id == offer.id && last => { self.mark_remote_gone(from, offer.id); return Ok(()); }
                _ => { last_err = NodeError::other("download interrupted"); continue; }
            }
        }
        let Some((_conn, mut rd, mut first)) = picked else { return Err(last_err) };
        while !rx.is_complete() {
            let next = match first.take() { Some(w) => Ok(Ok(Some(w))), None => timeout(IO_TIMEOUT * 2, read_wire(&mut rd)).await };
            match next {
                Ok(Ok(Some(Wire::Chunk { id, index, data }))) if id == offer.id => {
                    let rate = self.st().ext6.down_kbps;
                    self.limits.down.take(data.len(), rate).await;
                    rx.push(index, &data)?;
                    self.files.progress.lock().unwrap().insert(offer.id, (((index + 1) * CHUNK as u64).min(offer.size), offer.size));
                    self.emit(Event::File(from, offer.id));
                }
                Ok(Ok(Some(Wire::FileGone { id }))) if id == offer.id => { self.mark_remote_gone(from, offer.id); return Ok(()); }
                _ => return Err(NodeError::other("download interrupted")),
            }
        }
        if rx.finish().is_err() {
            // Hash mismatch: the sender's file changed after it was offered.
            let _ = std::fs::remove_file(&part);
            self.mark_remote_gone(from, offer.id);
            return Ok(());
        }
        std::fs::rename(&part, &target)?;
        self.update_att(from, offer.id, |x| { x.state = FileState::Done; x.path = Some(target); });
        Ok(())
    }

    /// Sender: serve one attachment to the friend it was sent to, from the original file.
    pub(crate) async fn serve_file(self: &Arc<Self>, conn: &Arc<Conn>, tag: [u8; 16], att: [u8; 16], start: u64) {
        let Some(peer) = self.friend_by_tag(&tag) else { return };
        let found = {
            let st = self.st();
            st.messages.iter().filter(|m| m.contact == peer && m.outgoing).flat_map(|m| m.attachments.iter()).find(|a| a.offer.id == att).cloned()
        };
        let Some(a) = found else { let _ = self.send_wire(conn, &Wire::Refused { reason: "no such file".into() }).await; return };
        let ok_file = a.path.as_ref().filter(|_| a.state == FileState::Local).and_then(|p| std::fs::metadata(p).ok()).map_or(false, |m| m.is_file() && m.len() == a.offer.size);
        if !ok_file {
            self.update_att(peer, att, |x| x.state = FileState::Missing);
            let _ = self.send_wire(conn, &Wire::FileGone { id: att }).await;
            return;
        }
        let path = a.path.clone().unwrap();
        let Ok(mut f) = std::fs::File::open(&path) else { let _ = self.send_wire(conn, &Wire::FileGone { id: att }).await; return };
        let Some(off) = start.checked_mul(CHUNK as u64).filter(|o| *o <= a.offer.size) else { return };
        if f.seek(SeekFrom::Start(off)).is_err() { return; }
        let mut buf = vec![0u8; CHUNK];
        for index in start..a.offer.chunk_count() {
            if self.stopping() { return; }
            let want = (a.offer.size - index * CHUNK as u64).min(CHUNK as u64) as usize;
            if f.read_exact(&mut buf[..want]).is_err() { let _ = self.send_wire(conn, &Wire::FileGone { id: att }).await; return; }
            let rate = self.st().ext6.up_kbps;
            self.limits.up.take(want, rate).await;
            let Ok(data) = a.offer.encrypt_chunk(index, &buf[..want]) else { return };
            if !self.send_wire(conn, &Wire::Chunk { id: att, index, data }).await { return; }
        }
    }

    /// Periodic: delete expired cached images, notice deleted originals, tell recipients.
    pub(crate) fn sweep_files(self: &Arc<Self>) {
        let days = self.st().settings.image_cache_days;
        let cache = self.dir.join("cache").join("images");
        if let (Some(d), Ok(rd)) = (days, std::fs::read_dir(&cache)) {
            let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(d as u64 * 86_400);
            for e in rd.flatten() {
                if e.metadata().and_then(|m| m.modified()).map_or(false, |t| t < cutoff) { let _ = std::fs::remove_file(e.path()); }
            }
        }
        let mut gone_mine: Vec<(PublicId, [u8; 16])> = vec![];
        let mut changed = vec![];
        {
            let mut st = self.st();
            for m in st.messages.iter_mut() {
                for a in m.attachments.iter_mut() {
                    let exists = a.path.as_ref().map_or(false, |p| p.exists());
                    match a.state {
                        FileState::Local if !exists => { a.state = FileState::Missing; gone_mine.push((m.contact, a.offer.id)); changed.push((m.contact, a.offer.id)); }
                        // My downloaded copy was deleted (or the cache expired): it can be fetched again.
                        FileState::Done if !exists => { a.state = FileState::Remote; a.path = None; changed.push((m.contact, a.offer.id)); }
                        _ => {}
                    }
                }
            }
        }
        if changed.is_empty() { return; }
        self.save();
        for (c, a) in changed { self.emit(Event::File(c, a)); }
        for (c, a) in gone_mine {
            if self.check_sendable(c).is_ok() { let _ = self.send_durable(c, Payload::FileGone { id: a }, None); }
        }
    }
}
