//! Files posted in servers. The poster picks where the file lives:
//!  * In their cloud: uploaded once (encrypted), everyone downloads it from there. The poster's
//!    device isn't involved, so a file posted to thousands of people doesn't flood it.
//!  * On their device: nothing is uploaded; each member who wants it fetches it from the poster over
//!    Tor (only while the poster is online), encrypted with the attachment's own key.
//! The message carries the attachment as one line (`ServerAtt`). Transfers obey the attachment
//! speed limits (`ratelimit`).
use crate::files::unique_path;
use crate::node::{now, Event, Inner, Node, NodeError, Conn, DIAL_TIMEOUT, IO_TIMEOUT};
use crate::transport::{read_wire, BoxIo};
use reaper_core::identity::PublicId;
use reaper_core::protocol::Wire;
use reaper_core::server::{ChannelId, Packet, ServerAtt, ServerId};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::ReadHalf;
use tokio::time::timeout;

const PIECE: usize = 64 * 1024;

impl Node {
    /// Post a file in a server channel/thread. Files stay on this device and go P2P to whoever
    /// downloads them; the one exception is the host's images / small GIFs in a community's normal
    /// channels, which also ride in the host's cloud bulletin (the newest few).
    /// Returns `true` if a cloud upload was asked for but had to fall back to P2P (so the UI can say
    /// so instead of the file silently ending up P2P-only).
    pub async fn post_server_file(&self, id: ServerId, ch: ChannelId, path: &Path, caption: &str, cloud: bool) -> Result<bool, NodeError> {
        let a = self.build_server_att(id, path).await?;
        let body = if caption.trim().is_empty() { a.line() } else { format!("{}\n{}", caption.trim(), a.line()) };
        let mid = self.post(id, ch, &body)?;
        // Post appears instantly over P2P; the cloud upload (many slow Tor round-trips) runs in the
        // background and attaches its locator to this message when done (see spawn_cloud_atts). Blocking
        // the post on it is what made "Post" look like it did nothing.
        let want = cloud && self.inner.cloud_att_allowed(id, ch, path);
        if want { self.inner.clone().spawn_cloud_atts(id, mid, vec![(a.id, path.to_path_buf())]); }
        Ok(want)
    }

    /// Post up to `SERVER_CLOUD_ATTS` (5) images/GIFs in ONE message, with an optional clear-text
    /// caption. The message is posted immediately (P2P); each eligible image/GIF the host asked to
    /// cloud-store is then uploaded in the background and its cloud locator attached to the message.
    /// Returns `true` if any cloud upload was started (so the UI can say it's uploading).
    pub async fn post_server_files(&self, id: ServerId, ch: ChannelId, paths: Vec<PathBuf>, caption: &str, cloud: bool) -> Result<bool, NodeError> {
        let mut lines = vec![];
        let mut to_cloud: Vec<([u8; 16], PathBuf)> = vec![];
        for p in paths.iter().take(reaper_core::server::SERVER_CLOUD_ATTS) {
            let a = self.build_server_att(id, p).await?;
            if cloud && self.inner.cloud_att_allowed(id, ch, p) { to_cloud.push((a.id, p.clone())); }
            lines.push(a.line());
        }
        let mut body = String::new();
        if !caption.trim().is_empty() { body.push_str(caption.trim()); }
        for l in lines { if !body.is_empty() { body.push('\n'); } body.push_str(&l); }
        if body.is_empty() { return Ok(false); }
        let mid = self.post(id, ch, &body)?;
        let want = !to_cloud.is_empty();
        if want { self.inner.clone().spawn_cloud_atts(id, mid, to_cloud); }
        Ok(want)
    }

    /// Build one server attachment from a file: content-address it (id + key from the bytes, streamed
    /// so a big file isn't held in memory) and remember it locally. The cloud upload (if any) happens
    /// separately in the background. Content-addressing means the SAME file posted again, by anyone,
    /// over P2P or cloud, gets the same id, so peers reuse their copy and cloud uploads are deduplicated.
    async fn build_server_att(&self, id: ServerId, path: &Path) -> Result<ServerAtt, NodeError> {
        let i = &self.inner;
        let md = std::fs::metadata(path)?;
        if !md.is_file() { return Err(NodeError::other("that's not a file")); }
        let digest = {
            let mut f = std::fs::File::open(path)?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = vec![0u8; 256 * 1024];
            loop { let n = std::io::Read::read(&mut f, &mut buf)?; if n == 0 { break; } hasher.update(&buf[..n]); }
            hasher.finalize()
        };
        let att_id: [u8; 16] = digest.as_bytes()[..16].try_into().unwrap();
        let key: [u8; 32] = blake3::derive_key("reaper-server-att-key-v1", digest.as_bytes());
        let name: String = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into()).chars().take(120).collect();
        let a = ServerAtt { id: att_id, name, size: md.len(), mime: crate::files::mime_for(path).into(), key, cloud: None };
        i.st().ext6.local_atts.insert(a.id, (id, path.to_path_buf(), a.clone()));
        i.save();
        Ok(a)
    }
    /// Would this file go in the server's cloud bulletin (instead of only P2P)?
    pub fn goes_in_bulletin(&self, id: ServerId, ch: ChannelId, path: &Path) -> bool {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
        crate::files::mime_for(path).starts_with("image/") && size <= reaper_core::server::BULLETIN_IMAGE_MAX && self.inner.is_host_channel(id, &ch)
    }
    /// For the post dialog: if this image/GIF is eligible to be stored in the host's cloud (a
    /// community normal channel I host, cloud linked, under the size cap), returns how many of the
    /// cloud slots are already used and the max. `None` = not an eligible cloud candidate (P2P only).
    pub fn server_cloud_slot(&self, id: ServerId, ch: ChannelId, path: &Path) -> Option<(usize, usize)> {
        let i = &self.inner;
        if i.store.read().unwrap().is_none() { return None; }
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
        let img = crate::files::mime_for(path).starts_with("image/");
        if !(img && size <= reaper_core::server::SERVER_CLOUD_MAX && i.is_host_channel(id, &ch)) { return None; }
        Some((i.cloud_atts_in(id), reaper_core::server::SERVER_CLOUD_ATTS))
    }

    /// Where a server attachment is on this device (mine, or downloaded).
    pub fn server_att_path(&self, att: &[u8; 16]) -> Option<PathBuf> {
        let st = self.inner.st();
        st.ext6.got_atts.get(att).cloned().or_else(|| st.ext6.local_atts.get(att).map(|x| x.1.clone())).filter(|p| p.exists())
    }
    /// Download a server attachment (progress: `file_progress`, done: `server_att_path`).
    pub fn download_server_att(&self, id: ServerId, author: PublicId, a: ServerAtt) {
        let i = self.inner.clone();
        if !i.files.busy.lock().unwrap().insert(a.id) { return; }
        i.files.errors.lock().unwrap().remove(&a.id);
        tokio::spawn(async move {
            let r = i.fetch_server_att(id, author, &a).await;
            i.files.busy.lock().unwrap().remove(&a.id);
            i.files.progress.lock().unwrap().remove(&a.id);
            if let Err(e) = r {
                tracing::warn!("server file {}: {e}", a.name);
                i.files.errors.lock().unwrap().insert(a.id, e.to_string());
            }
            i.emit(Event::Server(id));
        });
    }

    /// Should a file of this type and size download automatically (under the user's per-type
    /// auto-download limit)? The UI calls this for every attachment on screen, so a file under the
    /// limit starts downloading the moment its channel is opened.
    pub fn auto_download_ok(&self, mime: &str, size: u64) -> bool {
        self.inner.st().settings.auto_download.decide(mime, size) == reaper_core::settings::DownloadDecision::Auto
    }

    /// Leave "my member file is here" notices as comments on community bulletins (Google Drive).
    pub fn drive_notices(&self) -> bool { self.inner.st().ext6.drive_notices.unwrap_or(false) }
    pub fn set_drive_notices(&self, on: bool) { self.inner.st().ext6.drive_notices = Some(on); self.inner.save(); }
    /// Why the last download of this server attachment failed, if it did.
    pub fn server_att_error(&self, att: &[u8; 16]) -> Option<String> { self.inner.files.errors.lock().unwrap().get(att).cloned() }
    /// Attachment speed limits in KB/s (0 = unlimited). Calls are never limited.
    pub fn rate_limits(&self) -> (u32, u32) { let st = self.inner.st(); (st.ext6.up_kbps, st.ext6.down_kbps) }
    pub fn set_rate_limits(&self, up_kbps: u32, down_kbps: u32) {
        { let mut st = self.inner.st(); st.ext6.up_kbps = up_kbps; st.ext6.down_kbps = down_kbps; }
        self.inner.save();
    }
}


impl Inner {
    /// A community's normal channel, and I'm its host.
    pub(crate) fn is_host_channel(&self, id: ServerId, ch: &ChannelId) -> bool {
        let me = self.identity.public();
        self.st().servers.iter().any(|s| s.file.id() == id && s.file.is_community() && s.file.meta.owner == me && s.file.channels().iter().any(|c| &c.id == ch && !reaper_core::server::is_thread_channel(&c.name) && !reaper_core::server::is_voice_channel(&c.name)))
    }
    /// How many of my posted attachments in this community currently live in my cloud (distinct ids).
    pub(crate) fn cloud_atts_in(&self, id: ServerId) -> usize {
        let me = self.identity.public();
        let st = self.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return 0 };
        let mut ids = std::collections::HashSet::new();
        for m in s.file.messages.iter().filter(|m| m.author == me) {
            for a in ServerAtt::split(&m.body).1.into_iter().filter(|a| a.cloud.is_some()) { ids.insert(a.id); }
        }
        ids.len()
    }
    /// May I still put this image/GIF in my cloud? (Cloud linked, eligible file, host channel, under the cap.)
    pub(crate) fn cloud_att_allowed(&self, id: ServerId, ch: ChannelId, path: &Path) -> bool {
        if self.store.read().unwrap().is_none() { return false; }
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
        crate::files::mime_for(path).starts_with("image/")
            && size <= reaper_core::server::SERVER_CLOUD_MAX
            && self.is_host_channel(id, &ch)
            && self.cloud_atts_in(id) < reaper_core::server::SERVER_CLOUD_ATTS
    }
    /// Upload one attachment (whole file, sealed with its own key) to my cloud, in the server's folder.
    /// Returns the shared endpoint members download from, or `None` if cloud isn't linked.
    async fn upload_server_att(self: &Arc<Self>, id: ServerId, a: &ServerAtt, path: &Path) -> Result<Option<reaper_core::mailbox::Endpoint>, NodeError> {
        let Some(store) = self.store.read().unwrap().clone() else { return Ok(None) };
        let data = std::fs::read(path)?;
        if data.len() as u64 != a.size { return Err(NodeError::other("the file changed while posting")); }
        let sealed = a.seal_file(&data);
        // Cloud file names must be HEX ONLY (both MemStore and reaper-cloud reject anything else) - a
        // non-hex name like "att-<id>" makes `put` fail, the upload is silently kept P2P, and members
        // can't fetch the image while the host is offline. The attachment id is already 32 hex chars.
        let name = a.id.iter().map(|b| format!("{b:02x}")).collect::<String>();
        store.put_text_in(&crate::boards::folder_of(&id), &name, &sealed).await?;
        Ok(Some(store.share(&name).await?))
    }

    /// Upload each attachment of a just-posted message to my cloud in the background, then attach the
    /// cloud locator to the message so members can fetch it from the cloud. Keeps the UI instant: the
    /// message is already posted P2P; this only adds the cloud copy when it's ready.
    pub(crate) fn spawn_cloud_atts(self: std::sync::Arc<Self>, id: ServerId, mid: [u8; 16], atts: Vec<([u8; 16], PathBuf)>) {
        tokio::spawn(async move {
            let mut eps: std::collections::HashMap<[u8; 16], reaper_core::mailbox::Endpoint> = std::collections::HashMap::new();
            for (aid, path) in atts {
                let a = self.st().ext6.local_atts.get(&aid).map(|x| x.2.clone());
                let Some(a) = a else { continue };
                match self.upload_server_att(id, &a, &path).await {
                    Ok(Some(ep)) => { eps.insert(aid, ep); }
                    Ok(None) => {}
                    Err(e) => tracing::warn!("cloud upload for server file {}: {e} (it stays P2P)", a.name),
                }
            }
            if !eps.is_empty() { self.attach_cloud_to_msg(id, mid, eps).await; }
        });
    }

    /// Re-sign my already-posted message with the cloud locator(s) filled in, then re-publish so
    /// members adopt the cloud copy (merge's cloud-upgrade rule replaces their P2P-only copy).
    async fn attach_cloud_to_msg(self: &std::sync::Arc<Self>, id: ServerId, mid: [u8; 16], eps: std::collections::HashMap<[u8; 16], reaper_core::mailbox::Endpoint>) {
        let me = self.identity.public();
        {
            let mut st = self.st();
            let Some(s) = st.servers.iter_mut().find(|s| s.file.id() == id) else { return };
            let Some(old) = s.file.messages.iter().find(|m| m.id == mid && m.author == me).cloned() else { return };
            let (text, mut atts) = reaper_core::server::ServerAtt::split(&old.body);
            let mut changed = false;
            for a in atts.iter_mut() { if a.cloud.is_none() { if let Some(ep) = eps.get(&a.id) { a.cloud = Some(ep.clone()); changed = true; } } }
            if !changed { return; }
            let mut body = text.trim_end().to_string();
            for a in &atts { if !body.is_empty() { body.push('\n'); } body.push_str(&a.line()); }
            let nm = old.resigned(&self.identity, body);
            if let Some(x) = s.file.messages.iter_mut().find(|m| m.id == mid) { *x = nm; }
            for a in &atts { if let Some(ep) = &a.cloud { if let Some(la) = st.ext6.local_atts.get_mut(&a.id) { la.2.cloud = Some(ep.clone()); } } }
        }
        self.save();
        self.emit(Event::Server(id));
        // Re-publish my bulletin so offline/online members pick up the cloud locator from it.
        let _ = self.publish_bulletin(id).await;
    }
    /// Host: the newest images posted in my community's normal channels, read from disk, for the bulletin.
    pub(crate) fn bulletin_images(&self, id: ServerId) -> Vec<([u8; 16], Vec<u8>)> {
        use reaper_core::server::{BULLETIN_IMAGES, BULLETIN_IMAGE_MAX};
        let me = self.identity.public();
        let picks: Vec<([u8; 16], PathBuf, u64)> = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == id && s.file.is_community() && s.file.meta.owner == me) else { return vec![] };
            let normal: Vec<ChannelId> = s.file.channels().iter().filter(|c| !reaper_core::server::is_thread_channel(&c.name) && !reaper_core::server::is_voice_channel(&c.name)).map(|c| c.id).collect();
            s.file.messages.iter().rev().filter(|m| m.author == me && normal.contains(&m.channel))
                .flat_map(|m| ServerAtt::split(&m.body).1)
                .filter(|a| a.mime.starts_with("image/") && a.size <= BULLETIN_IMAGE_MAX)
                .filter_map(|a| st.ext6.local_atts.get(&a.id).map(|x| (a.id, x.1.clone(), a.size)))
                .take(BULLETIN_IMAGES).collect()
        };
        picks.into_iter().filter_map(|(att, p, size)| std::fs::read(&p).ok().filter(|d| d.len() as u64 == size).map(|d| (att, d))).collect()
    }
    /// Member: keep the images that came in the bulletin (they're the host's, from normal channels).
    pub(crate) fn take_bulletin_images(&self, id: ServerId, images: Vec<([u8; 16], Vec<u8>)>) {
        let mut got = false;
        for (att, data) in images {
            let a = {
                let st = self.st();
                if st.ext6.got_atts.get(&att).map_or(false, |p| p.exists()) { continue; }
                let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return };
                let owner = s.file.meta.owner;
                s.file.messages.iter().filter(|m| m.author == owner).flat_map(|m| ServerAtt::split(&m.body).1).find(|a| a.id == att)
            };
            let Some(a) = a.filter(|a| a.size == data.len() as u64 && a.mime.starts_with("image/")) else { continue };
            let dir = self.st().settings.attachments_dir.clone();
            if std::fs::create_dir_all(&dir).is_err() { return; }
            let safe: String = a.name.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect();
            let target = unique_path(&dir, if safe.trim().is_empty() { "image" } else { &safe });
            if std::fs::write(&target, &data).is_ok() { self.st().ext6.got_atts.insert(att, target); got = true; }
        }
        if got { self.save(); self.emit(Event::Server(id)); }
    }

    async fn fetch_server_att(self: &Arc<Self>, id: ServerId, author: PublicId, a: &ServerAtt) -> Result<(), NodeError> {
        // Server attachments are content-addressed (id = hash of the bytes), so the same file posted
        // again - by anyone, in any channel - has the same id. If we already have those exact bytes on
        // disk (an earlier post of ours, or a previous CLOUD or P2P download), reuse that copy instead
        // of fetching it over again.
        if let Some(p) = { let st = self.st(); st.ext6.got_atts.get(&a.id).cloned().or_else(|| st.ext6.local_atts.get(&a.id).map(|x| x.1.clone())) } {
            if p.exists() { self.st().ext6.got_atts.insert(a.id, p); self.save(); self.files.progress.lock().unwrap().remove(&a.id); return Ok(()); }
        }
        let dir = self.st().settings.attachments_dir.clone();
        std::fs::create_dir_all(&dir)?;
        let safe: String = a.name.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect();
        let target = unique_path(&dir, if safe.trim().is_empty() { "file" } else { &safe });
        self.files.progress.lock().unwrap().insert(a.id, (0, a.size));
        if let Some(ep) = &a.cloud {
            let reader = self.cfg.backup_reader.clone().ok_or(NodeError::other("cloud reading isn't available"))?;
            let data = reader.fetch(ep, (a.size + 64 * 1024) as usize).await?.ok_or(NodeError::other("the file is gone from the poster's cloud"))?;
            let plain = a.open_file(&data).ok_or(NodeError::other("the file is damaged"))?;
            // Cloud downloads come in one piece: the limit paces what's written after it.
            let rate = self.st().ext6.down_kbps;
            self.limits.down.take(plain.len(), rate).await;
            std::fs::write(&target, &plain)?;
        } else {
            if author == self.identity.public() { return Err(NodeError::other("it's your own file, but it isn't on this computer any more (moved or deleted?)")); }
            let member = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.member(&author)) }.ok_or(NodeError::other("the poster's address isn't known yet (they haven't been connected)"))?;
            if member.onion.is_empty() { return Err(NodeError::other("the poster's address isn't known yet")); }
            let me = self.identity.public();
            let proof = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.proof(&me)) }.ok_or(NodeError::other("no such server"))?;
            let req = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(&Packet::FileReq { att: a.id, start: 0 })) }.ok_or(NodeError::other("no such server"))?;
            // Their entry lists all their devices; the file is on whichever posted it. Dial them ALL AT
            // ONCE and take the first that connects and actually has the file - a fresh Tor circuit can
            // take tens of seconds, so trying them one-by-one (up to DIAL_TIMEOUT each) was the
            // "download stuck at 0%" on an otherwise-connected peer.
            let onions: Vec<String> = member.onion.split_whitespace().map(String::from).collect();
            let Some((_conn, mut rd, first)) = self.race_file_source(id, onions, me, proof, req).await else {
                return Err(NodeError::other("the poster is offline, or none of their devices has the file"));
            };
            let mut first = Some(first);
            let part = PathBuf::from(format!("{}.part", target.display()));
            let mut out = std::fs::File::create(&part)?;
            let mut have = 0u64;
            while have < a.size {
                let frame = match first.take() { Some(f) => f, None => match timeout(IO_TIMEOUT * 2, read_wire(&mut rd)).await { Ok(Ok(Some(Wire::ServerFrame(d)))) => d, _ => { let _ = std::fs::remove_file(&part); return Err(NodeError::other("download interrupted")); } } };
                let pkt = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.open(&frame).ok()) };
                match pkt {
                    Some(Packet::FileData { att, offset, data, .. }) if att == a.id && offset == have => {
                        let plain = a.open_chunk(offset, &data).ok_or(NodeError::other("the file is damaged"))?;
                        let rate = self.st().ext6.down_kbps;
                        self.limits.down.take(plain.len(), rate).await;
                        out.write_all(&plain)?;
                        have += plain.len() as u64;
                        self.files.progress.lock().unwrap().insert(a.id, (have, a.size));
                        self.emit(Event::Server(id));
                    }
                    Some(Packet::FileGone { .. }) => { let _ = std::fs::remove_file(&part); return Err(NodeError::other("the poster doesn't have the file any more")); }
                    _ => { let _ = std::fs::remove_file(&part); return Err(NodeError::other("download interrupted")); }
                }
            }
            drop(out);
            std::fs::rename(&part, &target)?;
        }
        self.st().ext6.got_atts.insert(a.id, target);
        self.save();
        Ok(())
    }

    /// Dial every one of the poster's device addresses AT ONCE, ask each for the file, and return the
    /// first that connects and actually has it (connection, its read half, and the first frame). A
    /// fresh Tor circuit can take tens of seconds to build, so dialling the addresses one-by-one (up
    /// to `DIAL_TIMEOUT` each) made a download sit at 0% for ages even when a working address was in
    /// the list. Racing them means the first live device wins immediately.
    async fn race_file_source(self: &Arc<Self>, id: ServerId, onions: Vec<String>, me: PublicId, proof: [u8; 32], req: Vec<u8>) -> Option<(Arc<Conn>, ReadHalf<BoxIo>, Vec<u8>)> {
        let mut set = tokio::task::JoinSet::new();
        for onion in onions {
            let me2 = self.clone();
            let req = req.clone();
            set.spawn(async move {
                let Ok(Ok(io)) = timeout(DIAL_TIMEOUT, me2.transport.connect(&onion)).await else { return None };
                let (conn, mut rd) = me2.new_conn(io);
                if !me2.send_wire(&conn, &Wire::ServerHi { server: id, from: me, proof }).await { return None; }
                if !me2.send_wire(&conn, &Wire::ServerFrame(req)).await { return None; }
                let Ok(Ok(Some(Wire::ServerFrame(f)))) = timeout(IO_TIMEOUT * 2, read_wire(&mut rd)).await else { return None };
                let gone = { let st = me2.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.open(&f).ok()) };
                if matches!(gone, Some(Packet::FileGone { .. })) { return None; }
                Some((conn, rd, f))
            });
        }
        while let Some(r) = set.join_next().await {
            if let Ok(Some(hit)) = r { set.abort_all(); return Some(hit); }
        }
        None
    }

    /// A member asked for a file I posted (kept on this device).
    pub(crate) async fn serve_server_file(self: &Arc<Self>, id: ServerId, from: PublicId, conn: &Arc<Conn>, att: [u8; 16], start: u64) {
        let seal = |p: &Packet| { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.seal(p)) };
        let found = { let st = self.st(); if st.servers.iter().any(|s| s.file.id() == id && s.file.is_banned(&from)) { return; } st.ext6.local_atts.get(&att).cloned() };
        let gone = || async { if let Some(f) = seal(&Packet::FileGone { att }) { let _ = self.send_wire(conn, &Wire::ServerFrame(f)).await; } };
        let Some((sid, path, a)) = found.filter(|x| x.0 == id) else { gone().await; return };
        let _ = sid;
        let ok = std::fs::metadata(&path).map_or(false, |m| m.is_file() && m.len() == a.size);
        let Ok(mut f) = std::fs::File::open(&path) else { gone().await; return };
        if !ok || f.seek(SeekFrom::Start(start)).is_err() { gone().await; return; }
        let mut buf = vec![0u8; PIECE];
        let mut offset = start;
        while offset < a.size {
            if self.stopping() { return; }
            let want = (a.size - offset).min(PIECE as u64) as usize;
            if f.read_exact(&mut buf[..want]).is_err() { gone().await; return; }
            let rate = self.st().ext6.up_kbps;
            self.limits.up.take(want, rate).await;
            let Some(frame) = seal(&Packet::FileData { att, offset, total: a.size, data: a.seal_chunk(offset, &buf[..want]) }) else { return };
            if !self.send_wire(conn, &Wire::ServerFrame(frame)).await { return; }
            offset += want as u64;
        }
        let _ = now();
    }
}
