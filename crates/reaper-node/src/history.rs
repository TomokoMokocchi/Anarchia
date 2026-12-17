//! Imported history (old Discord messages, see `reaper_core::history`) on this device.
//!
//! It isn't part of the saved state (that's one file, rewritten on every change; this can be
//! hundreds of thousands of messages): each blob is its own sealed file in `history/<server>/`.
//! Members get the owner's signed head with a sync and fetch a page when someone scrolls up to it,
//! from whichever member has it. Files: from the owner or any member who has them; if none of them
//! answers, from the link they had on Discord, while that still works.
use crate::node::{now, Event, Inner, Node, NodeError};
use reaper_core::history::{self, blob_id, BlobId, HistChannel, HistoryHead, OldFile, OldMsg, Page, PageRef, Person, Root};
use reaper_core::identity::PublicId;
use reaper_core::server::{perm, ChannelId, Member, Packet, ServerAtt, ServerId, ServerMsg};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Members asked for a page: this many at once, this many in all.
const ASK_AT_ONCE: usize = 3;
const ASK: usize = 9;
const WANT: usize = 64;
const ANSWER_BYTES: usize = 500 * 1024;
const ANSWERS_PER_MIN: usize = 240;
/// How long members get to send a file before its Discord link is tried too.
const LINK_AFTER: Duration = Duration::from_secs(12);
/// A long save is published every so often: nothing is lost if the app closes.
const PUBLISH_EVERY: Duration = Duration::from_secs(120);

/// Is there more imported history above what's shown?
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OldHist {
    No,
    More,
    Loading,
    /// Nobody who has it is online.
    Nobody,
}

struct Shown { lo: usize, hi: usize, total: usize, pages: Vec<(usize, Vec<ServerMsg>)> }
pub struct Extra { pub reactions: Vec<(String, u32)>, pub pinned: bool, pub edited: bool }
type Index = HashMap<[u8; 16], (PathBuf, OldFile)>;
/// Makes a small profile picture (the app does it: the engine has no image code).
pub type Small = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

/// Saving the files behind the links (after an import).
#[derive(Clone, Debug, Default)]
pub struct SaveJob { pub done: u64, pub total: u64, pub failed: u64, pub bytes: u64, pub finished: bool, pub error: String }
/// Which files to save: sound and everything else (videos, documents) up to a size (0 = none).
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct SaveWhat { pub pictures: bool, pub sound_max: u64, pub other_max: u64 }
impl Default for SaveWhat { fn default() -> Self { SaveWhat { pictures: true, sound_max: 10 << 20, other_max: 0 } } }
impl SaveWhat {
    pub fn wants(&self, mime: &str, size: u64) -> bool {
        if mime.starts_with("image/") { self.pictures } else if mime.starts_with("audio/") { size <= self.sound_max } else { size <= self.other_max && self.other_max > 0 }
    }
}

#[derive(Default)]
pub(crate) struct HistoryRt {
    heads: Mutex<HashMap<ServerId, Option<HistoryHead>>>,
    roots: Mutex<HashMap<ServerId, (BlobId, Arc<Root>)>>,
    shown: Mutex<HashMap<(ServerId, ChannelId), Shown>>,
    state: Mutex<HashMap<(ServerId, ChannelId), OldHist>>,
    files: Mutex<HashMap<[u8; 16], (ServerId, OldFile)>>,
    people: Mutex<HashMap<PublicId, (ServerId, Person)>>,
    extras: Mutex<HashMap<[u8; 16], Arc<Extra>>>,
    /// Blobs I asked someone for (nothing else is taken).
    asked: Mutex<HashMap<BlobId, u32>>,
    index: Mutex<HashMap<ServerId, Index>>,
    pics_asked: Mutex<HashSet<BlobId>>,
    head_sent: Mutex<HashSet<(ServerId, PublicId, u64)>>,
    /// Heads my other devices have: (device, server, version).
    pub(crate) sib_told: Mutex<HashSet<(u32, ServerId, u64)>>,
    answered: Mutex<Vec<u64>>,
    jobs: Mutex<HashMap<ServerId, (SaveJob, Arc<AtomicBool>)>>,
    pulls: Mutex<HashMap<ServerId, (usize, usize)>>,
}

fn hexs(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn save_key(id: &ServerId) -> String { format!("history_save:{}", hexs(id)) }
fn head_key(id: &ServerId) -> String { format!("history:{}", hexs(id)) }
pub(crate) fn safe_name(s: &str, or: &str) -> String {
    let n: String = s.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).take(120).collect();
    let n = n.trim().trim_end_matches('.').to_string();
    if n.is_empty() { or.into() } else { n }
}

impl Node {
    /// What was imported into this server (None: nothing, or the list isn't here yet).
    pub fn history_root(&self, id: ServerId) -> Option<Arc<Root>> { self.inner.hist_root(&id) }
    pub fn history_exists(&self, id: ServerId) -> bool { self.inner.hist_head(&id).is_some() }
    /// An old thread (it has no channel of its own here).
    pub fn history_thread(&self, id: ServerId, ch: ChannelId) -> Option<HistChannel> { self.inner.hist_root(&id)?.channels.iter().find(|c| c.id == ch && c.parent.is_some()).cloned() }
    /// The old threads of a channel, newest first.
    pub fn history_threads(&self, id: ServerId, parent: ChannelId) -> Vec<HistChannel> {
        let Some(r) = self.inner.hist_root(&id) else { return vec![] };
        let mut v: Vec<HistChannel> = r.channels.iter().filter(|c| c.parent == Some(parent)).cloned().collect();
        v.sort_by_key(|c| std::cmp::Reverse(c.last));
        v
    }
    /// Is there imported history above what's shown in this channel?
    pub fn history_state(&self, id: ServerId, ch: ChannelId) -> OldHist {
        let h = &self.inner.history;
        if self.inner.hist_head(&id).is_none() { return OldHist::No; }
        if h.shown.lock().unwrap().get(&(id, ch)).map_or(false, |s| s.lo == 0) { return OldHist::No; }
        if let Some(r) = self.inner.hist_root(&id) { if !r.channels.iter().any(|c| c.id == ch && c.count > 0) { return OldHist::No; } }
        h.state.lock().unwrap().get(&(id, ch)).copied().unwrap_or(OldHist::More)
    }
    /// Looking at an older part (after a jump from search): what's newer isn't shown below it.
    pub fn history_detached(&self, id: ServerId, ch: ChannelId) -> bool { self.inner.history.shown.lock().unwrap().get(&(id, ch)).map_or(false, |s| s.hi < s.total) }
    /// Load the page above what's shown.
    pub fn history_more(&self, id: ServerId, ch: ChannelId) { self.inner.hist_load(id, ch, Go::Up) }
    pub fn history_newer(&self, id: ServerId, ch: ChannelId) { self.inner.hist_load(id, ch, Go::Down) }
    /// Back to the newest messages.
    pub fn history_latest(&self, id: ServerId, ch: ChannelId) { self.inner.history.shown.lock().unwrap().remove(&(id, ch)); self.inner.emit(Event::Server(id)); }
    /// Show the part with this message (a search result).
    pub fn history_jump(&self, id: ServerId, ch: ChannelId, msg: [u8; 16]) {
        let Some(d) = history::discord_msg(&msg) else { return };
        if self.inner.history.shown.lock().unwrap().get(&(id, ch)).map_or(false, |s| s.pages.iter().any(|p| p.1.iter().any(|m| m.id == msg))) { return; }
        self.inner.hist_load(id, ch, Go::To(d));
    }
    pub fn history_extra(&self, msg: &[u8; 16]) -> Option<Arc<Extra>> { self.inner.history.extras.lock().unwrap().get(msg).cloned() }
    pub fn history_person(&self, who: &PublicId) -> Option<Person> { self.inner.history.people.lock().unwrap().get(who).map(|p| p.1.clone()) }
    /// Is this file from imported history?
    pub fn history_file(&self, att: &[u8; 16]) -> Option<OldFile> { self.inner.history.files.lock().unwrap().get(att).map(|f| f.1.clone()) }
    pub(crate) fn history_pic_key(&self, who: &PublicId) -> Option<u64> {
        history::discord_person(who)?;
        let (sid, p) = self.inner.history.people.lock().unwrap().get(who).cloned()?;
        let b = p.avatar?;
        if self.inner.hist_path(&sid, &b).exists() { return Some(u64::from_le_bytes(b[..8].try_into().unwrap())); }
        if self.inner.history.pics_asked.lock().unwrap().insert(b) {
            // All the pictures of the page at once, not one connection each.
            let i = self.inner.clone();
            self.inner.rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let want: Vec<BlobId> = {
                    let all: HashSet<BlobId> = i.history.people.lock().unwrap().values().filter(|x| x.0 == sid).filter_map(|x| x.1.avatar).collect();
                    all.into_iter().filter(|b| !i.hist_path(&sid, b).exists()).collect()
                };
                i.history.pics_asked.lock().unwrap().extend(want.iter().copied());
                for w in want.chunks(WANT) { if i.hist_need(sid, w).await { i.emit(Event::Server(sid)); } }
            });
        }
        None
    }
    pub(crate) fn history_pic(&self, who: &PublicId) -> Option<Vec<u8>> {
        history::discord_person(who)?;
        let (sid, p) = self.inner.history.people.lock().unwrap().get(who).cloned()?;
        let key = self.inner.hist_head(&sid)?.key;
        history::open_bytes(&key, &std::fs::read(self.inner.hist_path(&sid, &p.avatar?)).ok()?).ok()
    }

    /// How much of the imported text is on this device (pages here, pages in all). Reads the disk.
    pub fn history_here(&self, id: ServerId) -> (usize, usize) {
        let Some(r) = self.inner.hist_root(&id) else { return (0, 0) };
        let (mut a, mut b) = (0, 0);
        for c in &r.channels {
            match self.inner.hist_open::<Vec<PageRef>>(&id, &c.pages) {
                Some(l) => { b += l.len(); a += l.iter().filter(|p| self.inner.hist_path(&id, &p.blob).exists()).count(); }
                None => b += (c.count as usize).div_ceil(history::PAGE_MSGS),
            }
        }
        (a, b)
    }
    /// Fetch all of the text (so it can be searched here, and I can pass it on). Progress: `history_pulling`.
    pub fn history_get_all(&self, id: ServerId) {
        let i = self.inner.clone();
        if i.history.pulls.lock().unwrap().insert(id, (0, 0)).is_some() { return; }
        self.inner.rt.spawn(async move {
            if let Some(r) = i.hist_root_wait(id).await {
                let lists: Vec<BlobId> = r.channels.iter().map(|c| c.pages).collect();
                for w in lists.chunks(WANT) { i.hist_need(id, w).await; }
                let pages: Vec<BlobId> = lists.iter().filter_map(|l| i.hist_open::<Vec<PageRef>>(&id, l)).flatten().map(|p| p.blob).filter(|b| !i.hist_path(&id, b).exists()).collect();
                let total = pages.len();
                let mut have = 0;
                for w in pages.chunks(12) {
                    i.history.pulls.lock().unwrap().insert(id, (have, total));
                    i.emit(Event::Server(id));
                    if i.stopping() || !i.hist_need(id, w).await { break; }
                    have += w.len();
                }
            }
            i.history.pulls.lock().unwrap().remove(&id);
            i.emit(Event::Server(id));
        });
    }
    pub fn history_pulling(&self, id: ServerId) -> Option<(usize, usize)> { self.inner.history.pulls.lock().unwrap().get(&id).copied() }

    /// Search the imported history on this device. Slow on big ones: not from the UI thread.
    pub fn history_search(&self, query: &str, within: Option<(ServerId, ChannelId)>, limit: usize, stop: &AtomicBool) -> Vec<crate::SearchHit> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
        let mut out = vec![];
        if words.is_empty() { return out; }
        let i = &self.inner;
        let ids: Vec<ServerId> = i.st().servers.iter().filter(|s| !s.left).map(|s| s.file.id()).filter(|s| within.map_or(true, |w| w.0 == *s)).collect();
        for id in ids {
            let Some(r) = i.hist_root(&id) else { continue };
            let gone = i.hist_deleted(&id);
            for c in r.channels.iter().filter(|c| within.map_or(true, |w| w.1 == c.id || c.parent == Some(w.1))) {
                let Some(list) = i.hist_open::<Vec<PageRef>>(&id, &c.pages) else { continue };
                let mut here = 0;
                for p in list.iter().rev() {
                    if stop.load(Ordering::Relaxed) { return out; }
                    let Some(page) = i.hist_open::<Page>(&id, &p.blob) else { continue };
                    for m in page.msgs.iter().rev() {
                        let l = m.text.to_lowercase();
                        let hit = words.iter().all(|w| l.contains(w.as_str()) || m.files.iter().any(|f| f.name.to_lowercase().contains(w.as_str())));
                        if !hit || gone.contains(&history::msg_id(m.id)) { continue; }
                        let who = page.people.get(m.by as usize);
                        let body = if m.text.is_empty() { m.files.iter().map(|f| f.name.clone()).collect::<Vec<_>>().join(" ") } else { m.text.clone() };
                        out.push(crate::SearchHit {
                            place: crate::Place::Channel(id, c.id), id: history::msg_id(m.id), author: history::person_id(who.map_or(0, |w| w.id)),
                            author_name: who.map(|w| w.name.clone()).unwrap_or_default(), sent_at: history::discord_time(m.id), body,
                        });
                        here += 1;
                    }
                    if here >= limit { break; }
                }
            }
        }
        out.sort_by_key(|h| std::cmp::Reverse(h.sent_at));
        out.truncate(limit);
        out
    }

    // ---------------- importing (owner) ----------------
    /// Start changing the imported history of a server I own.
    pub fn history_writer(&self, id: ServerId) -> Result<HistoryWriter, NodeError> {
        let i = &self.inner;
        {
            let st = i.st();
            let s = st.servers.iter().find(|s| s.file.id() == id && !s.left).ok_or(NodeError::other("no such server"))?;
            if s.file.meta.owner != i.identity.public() { return Err(NodeError::other("only the server's owner can import into it")); }
            if s.file.is_community() || s.file.is_anarchy() || s.file.is_group() { return Err(NodeError::other("importing works in normal servers, not in communities, anarchy servers or groups")); }
        }
        let dir = i.hist_dir(&id);
        std::fs::create_dir_all(&dir)?;
        let head = i.hist_head(&id);
        let root = match &head {
            Some(_) => (*i.hist_root(&id).ok_or(NodeError::other("this server's imported history isn't on this device; import on the one that has it"))?).clone(),
            None => Root::default(),
        };
        let key = head.map(|h| h.key).unwrap_or_else(rand::random);
        Ok(HistoryWriter { id, dir, key, root, files: i.hist_index(&id, |x| x.clone()), deleted: i.hist_deleted(&id) })
    }
    /// Publish what the writer made: sign it, keep it, tell the members.
    pub fn history_commit(&self, w: &HistoryWriter) -> Result<(), NodeError> {
        let i = &self.inner;
        let root = w.put(&w.root)?;
        let old = i.hist_head(&w.id);
        let same = old.as_ref().map_or(false, |h| h.root == root);
        if !same {
            let before: HashSet<BlobId> = i.hist_root(&w.id).map(|r| i.hist_pages_of(&w.id, &r)).unwrap_or_default();
            let head = HistoryHead::new(&i.identity, w.id, now().max(old.map_or(0, |h| h.version) + 1), w.key, root, w.root.channels.iter().map(|c| c.count).sum());
            if !i.hist_adopt(head) { return Err(NodeError::other("that server can't take imported messages")); }
            let after = i.hist_pages_of(&w.id, &w.root);
            for b in before.difference(&after) { let _ = std::fs::remove_file(i.hist_path(&w.id, b)); }
        }
        i.history.index.lock().unwrap().insert(w.id, w.files.clone());
        i.hist_write_index(&w.id);
        if !same {
            i.touch_pub(w.id);
            let (me, id) = (i.clone(), w.id);
            i.rt.spawn(async move { me.sync_server_pub(id).await });
        }
        Ok(())
    }
    /// Where this server's saved files go.
    pub fn history_files_dir(&self, server_name: &str) -> PathBuf { self.inner.st().settings.attachments_dir.join("Discord").join(safe_name(server_name, "server")) }

    pub fn history_save_job(&self, id: ServerId) -> Option<SaveJob> { self.inner.history.jobs.lock().unwrap().get(&id).map(|j| j.0.clone()) }
    pub fn history_save_stop(&self, id: ServerId) { if let Some(j) = self.inner.history.jobs.lock().unwrap().get(&id) { j.1.store(true, Ordering::Relaxed); } }
    pub fn history_save_dismiss(&self, id: ServerId) { self.inner.history.jobs.lock().unwrap().retain(|k, j| *k != id || !j.0.finished); }
    /// Save the files that so far only have a link (and people's pictures, through `small`).
    pub fn history_save_files(&self, id: ServerId, what: SaveWhat, small: Small) {
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut j = self.inner.history.jobs.lock().unwrap();
            if j.get(&id).map_or(false, |j| !j.0.finished) { return; }
            j.insert(id, (SaveJob::default(), stop.clone()));
        }
        // (Goes on next time if the app closes before it's done.)
        self.inner.st().ext7.set(&save_key(&id), &what);
        self.inner.save();
        let n = self.clone();
        self.inner.rt.spawn(async move {
            let r = n.save_files(id, what, small, &stop).await;
            if !n.inner.stopping() { n.inner.st().ext7.kv.remove(&save_key(&id)); n.inner.save(); }
            if let Some(j) = n.inner.history.jobs.lock().unwrap().get_mut(&id) { j.0.finished = true; if let Err(e) = r { j.0.error = e.to_string(); } }
            n.inner.emit(Event::Server(id));
        });
    }
    /// Go on with the saving that was cut short when the app closed (once the web can be reached).
    pub fn history_resume_saves(&self, small: Small) {
        let todo: Vec<(ServerId, SaveWhat)> = { let st = self.inner.st(); st.servers.iter().filter(|s| !s.left).filter_map(|s| { let id = s.file.id(); st.ext7.get::<SaveWhat>(&save_key(&id)).map(|w| (id, w)) }).collect() };
        for (id, w) in todo { self.history_save_files(id, w, small.clone()); }
    }
    /// How many imported files are only a link so far that still works, and their size. Reads the disk.
    pub fn history_unsaved(&self, id: ServerId) -> (u64, u64) {
        let Some(r) = self.inner.hist_root(&id) else { return (0, 0) };
        let (mut n, mut b, t) = (0, 0, now());
        for p in r.channels.iter().filter_map(|c| self.inner.hist_open::<Vec<PageRef>>(&id, &c.pages)).flatten().filter_map(|p| self.inner.hist_open::<Page>(&id, &p.blob)) {
            for f in p.msgs.iter().flat_map(|m| &m.files).filter(|f| f.hash.is_none() && f.link_alive(t)) { n += 1; b += f.size; }
        }
        (n, b)
    }
    async fn save_files(&self, id: ServerId, what: SaveWhat, small: Small, stop: &AtomicBool) -> Result<(), NodeError> {
        let i = self.inner.clone();
        let mut w = self.history_writer(id)?;
        let name = self.servers().into_iter().find(|s| s.id == id).map(|s| s.name).unwrap_or_default();
        let dir = self.history_files_dir(&name);
        let job = |f: &dyn Fn(&mut SaveJob)| { if let Some(j) = i.history.jobs.lock().unwrap().get_mut(&id) { f(&mut j.0); } i.emit(Event::Server(id)); };
        let halt = || stop.load(Ordering::Relaxed) || i.stopping();
        let t = now();
        let wanted = |f: &OldFile| f.hash.is_none() && f.link_alive(t) && what.wants(&f.mime, f.size);
        // What there is to do.
        let chans = w.root.channels.clone();
        let (mut faces, mut total): (HashMap<u64, String>, u64) = (HashMap::new(), 0);
        for c in &chans {
            for p in w.list(c)? {
                if halt() { return Ok(()); }
                let Some(page) = w.page(&p.blob) else { continue };
                total += page.msgs.iter().flat_map(|m| &m.files).filter(|f| wanted(f)).count() as u64;
                for x in page.people { if x.avatar.is_none() { if let Some(u) = x.avatar_url.filter(|u| history::link_alive(u, t)) { faces.insert(x.id, u); } } }
            }
        }
        total += faces.len() as u64;
        job(&|j| j.total = total);
        // People's pictures first: they're small, and everything looks right at once.
        let mut pics: HashMap<u64, BlobId> = HashMap::new();
        let mut todo: Vec<(u64, String)> = faces.into_iter().collect();
        let mut set = tokio::task::JoinSet::new();
        loop {
            while set.len() < 4 && !halt() {
                let Some((pid, url)) = todo.pop() else { break };
                let i = i.clone();
                set.spawn(async move { (pid, i.web_bytes(&url, 4 << 20).await) });
            }
            let Some(Ok((pid, r))) = set.join_next().await else { break };
            match r.ok().and_then(|b| small(&b)) {
                Some(b) => { pics.insert(pid, w.put_bytes(&b)?); job(&|j| j.done += 1); }
                None => job(&|j| { j.done += 1; j.failed += 1; }),
            }
        }
        let mut last = std::time::Instant::now();
        for c in &chans {
            let mut list = w.list(c)?;
            let cdir = dir.join(safe_name(&c.name, "channel"));
            let mut changed = false;
            for k in 0..list.len() {
                if halt() { break; }
                let Some(mut page) = w.page(&list[k].blob) else { continue };
                let mut dirty = false;
                for x in page.people.iter_mut() { if x.avatar.is_none() { if let Some(b) = pics.get(&x.id) { x.avatar = Some(*b); dirty = true; } } }
                let mut todo: Vec<OldFile> = page.msgs.iter().flat_map(|m| m.files.iter()).filter(|f| wanted(f)).cloned().collect();
                let mut got: HashMap<u64, ([u8; 32], u64, PathBuf)> = HashMap::new();
                let mut set = tokio::task::JoinSet::new();
                loop {
                    while set.len() < 4 && !halt() {
                        let Some(f) = todo.pop() else { break };
                        let (i, cdir) = (i.clone(), cdir.clone());
                        set.spawn(async move { let r = i.save_one(&f, &cdir).await; (f, r) });
                    }
                    let Some(Ok((f, r))) = set.join_next().await else { break };
                    match r {
                        Ok((h, size, path)) => { job(&|j| { j.done += 1; j.bytes += size; }); got.insert(f.src, (h, size, path)); }
                        Err(e) => { tracing::info!("saving an imported file: {e}"); job(&|j| { j.done += 1; j.failed += 1; }); }
                    }
                }
                for f in page.msgs.iter_mut().flat_map(|m| m.files.iter_mut()) {
                    let Some((h, size, path)) = got.get(&f.src) else { continue };
                    f.hash = Some(*h); f.size = *size; dirty = true;
                    w.files.insert(f.att().id, (path.clone(), f.clone()));
                }
                if dirty { list[k].blob = w.put(&page)?; changed = true; }
                if changed && last.elapsed() > PUBLISH_EVERY { w.set_list(c.id, &list)?; self.history_commit(&w)?; changed = false; last = std::time::Instant::now(); }
            }
            if changed { w.set_list(c.id, &list)?; }
        }
        self.history_commit(&w)
    }
}

/// Builds the blobs of an import. Blocking disk work: use it off the UI thread.
pub struct HistoryWriter {
    pub id: ServerId,
    dir: PathBuf,
    key: [u8; 32],
    pub root: Root,
    /// Files on this device, by attachment id.
    pub files: HashMap<[u8; 16], (PathBuf, OldFile)>,
    /// Messages deleted here since: they stay out.
    deleted: HashSet<[u8; 16]>,
}
impl HistoryWriter {
    fn write(&self, sealed: Vec<u8>) -> Result<BlobId, NodeError> {
        if sealed.len() > history::MAX_BLOB { return Err(NodeError::other("that history is too big")); }
        let id = blob_id(&sealed);
        let p = self.dir.join(hexs(&id));
        if !p.exists() { let t = p.with_extension("part"); std::fs::write(&t, &sealed)?; std::fs::rename(&t, &p)?; }
        Ok(id)
    }
    pub fn put<T: serde::Serialize>(&self, v: &T) -> Result<BlobId, NodeError> { self.write(history::seal(&self.key, v)) }
    pub fn put_bytes(&self, b: &[u8]) -> Result<BlobId, NodeError> { self.write(history::seal_bytes(&self.key, b)) }
    fn open<T: serde::de::DeserializeOwned>(&self, b: &BlobId) -> Option<T> { history::open(&self.key, &std::fs::read(self.dir.join(hexs(b))).ok()?).ok() }
    fn page(&self, b: &BlobId) -> Option<Page> { self.open(b) }
    fn list(&self, c: &HistChannel) -> Result<Vec<PageRef>, NodeError> { self.open(&c.pages).ok_or(NodeError::other("part of the imported history is missing on this device")) }
    fn set_list(&mut self, id: ChannelId, l: &Vec<PageRef>) -> Result<(), NodeError> {
        let b = self.put(l)?;
        if let Some(c) = self.root.channels.iter_mut().find(|c| c.id == id) { c.pages = b; }
        Ok(())
    }
    /// All messages of a channel so far.
    pub fn read_channel(&self, discord: u64) -> Result<Vec<(Person, OldMsg)>, NodeError> {
        let mut out = vec![];
        for c in self.root.channels.iter().filter(|c| c.discord == discord) {
            for p in self.list(c)? {
                let Page { people, msgs } = self.page(&p.blob).ok_or(NodeError::other("part of the imported history is missing on this device"))?;
                out.extend(msgs.into_iter().filter_map(|m| people.get(m.by as usize).cloned().map(|w| (w, m))));
            }
        }
        Ok(out)
    }
    /// Replace a channel's history (oldest first).
    pub fn set_channel(&mut self, id: ChannelId, discord: u64, name: &str, parent: Option<ChannelId>, mut msgs: Vec<(Person, OldMsg)>) -> Result<(), NodeError> {
        msgs.retain(|m| !self.deleted.contains(&history::msg_id(m.1.id)));
        let time = |m: Option<&(Person, OldMsg)>| m.map_or(0, |m| history::discord_time(m.1.id));
        let (count, first, last) = (msgs.len() as u64, time(msgs.first()), time(msgs.last()));
        let mut list = vec![];
        for p in history::paginate(msgs) { list.push(PageRef { count: p.msgs.len() as u32, first: p.msgs[0].id, last: p.msgs[p.msgs.len() - 1].id, blob: self.put(&p)? }); }
        let c = HistChannel { id, discord, name: name.into(), parent, count, first, last, pages: self.put(&list)? };
        match self.root.channels.iter_mut().find(|x| x.discord == discord) { Some(x) => *x = c, None => self.root.channels.push(c) }
        if self.root.channels.len() > history::MAX_CHANNELS { return Err(NodeError::other("that's too many channels and threads for one server")); }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Go { Up, Down, To(u64), Again }

impl Inner {
    fn hist_dir(&self, id: &ServerId) -> PathBuf { self.dir.join("history").join(hexs(id)) }
    fn hist_path(&self, id: &ServerId, b: &BlobId) -> PathBuf { self.hist_dir(id).join(hexs(b)) }
    pub(crate) fn hist_head(&self, id: &ServerId) -> Option<HistoryHead> {
        if let Some(h) = self.history.heads.lock().unwrap().get(id) { return h.clone(); }
        let h: Option<HistoryHead> = self.st().ext7.get(&head_key(id));
        self.history.heads.lock().unwrap().insert(*id, h.clone());
        h
    }
    fn hist_open<T: serde::de::DeserializeOwned>(&self, id: &ServerId, b: &BlobId) -> Option<T> {
        let key = self.hist_head(id)?.key;
        history::open(&key, &std::fs::read(self.hist_path(id, b)).ok()?).ok()
    }
    /// The list of imported channels, if it's on this device.
    fn hist_root(&self, id: &ServerId) -> Option<Arc<Root>> {
        let h = self.hist_head(id)?;
        let old = self.history.roots.lock().unwrap().get(id).cloned();
        if let Some((b, r)) = &old { if *b == h.root { return Some(r.clone()); } }
        // (The newest list isn't here yet: the one before it will do.)
        let Some(r) = self.hist_open::<Root>(id, &h.root) else { return old.map(|o| o.1) };
        let r = Arc::new(r);
        self.history.roots.lock().unwrap().insert(*id, (h.root, r.clone()));
        Some(r)
    }
    async fn hist_root_wait(self: &Arc<Self>, id: ServerId) -> Option<Arc<Root>> {
        let h = self.hist_head(&id)?;
        if !self.hist_need(id, &[h.root]).await { return None; }
        self.hist_root(&id)
    }
    fn hist_pages_of(&self, id: &ServerId, r: &Root) -> HashSet<BlobId> {
        r.channels.iter().flat_map(|c| std::iter::once(c.pages).chain(self.hist_open::<Vec<PageRef>>(id, &c.pages).unwrap_or_default().into_iter().map(|p| p.blob))).collect()
    }
    /// Imported messages removed by the owner or a moderator.
    fn hist_deleted(&self, id: &ServerId) -> HashSet<[u8; 16]> {
        let dels = self.deletes_of(id);
        let st = self.st();
        let Some(s) = st.servers.iter().find(|s| &s.file.id() == id) else { return HashSet::new() };
        dels.into_iter().filter(|d| history::discord_msg(&d.0).is_some() && s.file.can(&d.1, perm::MANAGE_MESSAGES)).map(|d| d.0).collect()
    }
    /// An imported message was deleted: off the screen.
    pub(crate) fn hist_drop(&self, id: ServerId, msg: &[u8; 16]) {
        for (_, s) in self.history.shown.lock().unwrap().iter_mut().filter(|(k, _)| k.0 == id) { for p in s.pages.iter_mut() { p.1.retain(|m| &m.id != msg); } }
    }

    // ---------------- the head ----------------
    /// Keep a head (mine, or one that came from a member) if the owner signed it and it's newer.
    pub(crate) fn hist_adopt(self: &Arc<Self>, h: HistoryHead) -> bool {
        let id = h.server;
        let ok = { let st = self.st(); st.servers.iter().any(|s| s.file.id() == id && !s.left && h.verify(&s.file.meta.owner)) };
        if !ok || self.hist_head(&id).map_or(false, |o| o.version >= h.version) { return false; }
        self.st().ext7.set(&head_key(&id), &h);
        self.history.heads.lock().unwrap().insert(id, Some(h));
        let before = self.history.roots.lock().unwrap().get(&id).map(|r| r.1.clone());
        self.save();
        self.sib_kick();
        self.emit(Event::Server(id));
        let i = self.clone();
        self.rt.spawn(async move {
            let Some(r) = i.hist_root_wait(id).await else { return };
            // What's on screen stays there: read again in place (its files may have been saved since),
            // unless the channel got other messages.
            let open: Vec<ChannelId> = i.history.shown.lock().unwrap().keys().filter(|k| k.0 == id).map(|k| k.1).collect();
            for ch in open {
                let n = |r: &Root| r.channels.iter().find(|c| c.id == ch).map(|c| c.count);
                if before.as_ref().map_or(false, |b| n(b) == n(&r)) { i.hist_load_now(id, ch, Go::Again).await; }
                else { i.history.shown.lock().unwrap().remove(&(id, ch)); }
            }
            i.emit(Event::Server(id));
        });
        true
    }
    pub(crate) fn on_history_head(self: &Arc<Self>, id: ServerId, h: HistoryHead) {
        if h.server == id && self.hist_adopt(h) { self.touch_pub(id); } // (and on to the members who don't have it yet)
    }
    /// After a sync with a member: the head, on a connection of its own (an app too old to know it
    /// just drops that one).
    pub(crate) fn hist_tell(self: &Arc<Self>, id: ServerId, m: &Member) {
        let Some(h) = self.hist_head(&id) else { return };
        let key = (id, m.id, h.version);
        if !self.history.head_sent.lock().unwrap().insert(key) { return; }
        let f = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| vec![s.file.seal(&Packet::HistoryHead(h)), s.file.seal(&Packet::Done)]) };
        let Some(f) = f else { return };
        let (i, m) = (self.clone(), m.clone());
        self.rt.spawn(async move { if !i.push_frames(id, &m, f).await { i.history.head_sent.lock().unwrap().remove(&key); } });
    }
    /// All my servers' heads, for my other devices.
    pub(crate) fn hist_heads(st: &crate::state::State) -> Vec<HistoryHead> {
        st.servers.iter().filter(|s| !s.left).filter_map(|s| st.ext7.get(&head_key(&s.file.id()))).collect()
    }
    /// Drop the pages of servers I'm not in any more.
    pub(crate) fn hist_sweep(&self) {
        let Ok(rd) = std::fs::read_dir(self.dir.join("history")) else { return };
        let ids: HashSet<String> = self.st().servers.iter().filter(|s| !s.left).map(|s| hexs(&s.file.id())).collect();
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.len() == 32 && !ids.contains(&n) {
                let _ = std::fs::remove_dir_all(e.path());
                self.st().ext7.kv.remove(&format!("history:{n}"));
                self.history.heads.lock().unwrap().clear();
            }
        }
    }

    // ---------------- blobs from members ----------------
    /// Make sure these blobs are on this device. False if some can't be had right now.
    pub(crate) async fn hist_need(self: &Arc<Self>, id: ServerId, want: &[BlobId]) -> bool {
        let missing = || want.iter().filter(|b| !self.hist_path(&id, b).exists()).copied().collect::<Vec<BlobId>>();
        if missing().is_empty() { return true; }
        { let mut a = self.history.asked.lock().unwrap(); for b in want { *a.entry(*b).or_insert(0) += 1; } }
        let siblings = self.hist_ask_siblings(id, &missing());
        let mut who = self.hist_sources(id);
        who.reverse();
        let mut set = tokio::task::JoinSet::new();
        let mut asked = 0;
        loop {
            let miss = missing();
            if miss.is_empty() || self.stopping() { break; }
            while set.len() < ASK_AT_ONCE && asked < ASK {
                let Some(m) = who.pop() else { break };
                asked += 1;
                let f = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| vec![s.file.seal(&Packet::HistoryReq(miss.iter().take(WANT).copied().collect())), s.file.seal(&Packet::Done)]) };
                let Some(f) = f else { break };
                let (i, miss) = (self.clone(), miss.clone());
                set.spawn(async move {
                    let count = |i: &Inner| miss.iter().filter(|b| !i.hist_path(&id, b).exists()).count();
                    let before = count(&i);
                    let ok = i.push_frames(id, &m, f).await;
                    // Sent some of them (an answer only holds so much): the same member has the rest too.
                    let more = ok && count(&i) < before;
                    (m, more)
                });
            }
            match set.join_next().await {
                Some(Ok((m, true))) => { who.push(m); asked -= 1; }
                Some(_) => {}
                None => {
                    // My own other devices answer on their own line: a moment for that.
                    if siblings { for _ in 0..60 { if missing().is_empty() || self.stopping() { break; } tokio::time::sleep(Duration::from_millis(500)).await; } }
                    break;
                }
            }
        }
        { let mut a = self.history.asked.lock().unwrap(); for b in want { if let Some(n) = a.get_mut(b) { *n -= 1; if *n == 0 { a.remove(b); } } } }
        missing().is_empty()
    }
    /// Who could have imported pages and files: the owner (who has everything), then whoever was
    /// heard from last.
    fn hist_sources(&self, id: ServerId) -> Vec<Member> {
        let me = self.identity.public();
        let seen = self.servers_rt.seen.lock().unwrap().clone();
        let st = self.st();
        let Some(s) = st.servers.iter().find(|s| s.file.id() == id) else { return vec![] };
        let owner = s.file.meta.owner;
        let mut v: Vec<Member> = s.file.members().into_iter().filter(|m| m.id != me && !m.onion.is_empty() && !s.file.is_banned(&m.id)).collect();
        v.sort_by_key(|m| (m.id != owner, std::cmp::Reverse(seen.get(&m.id).copied().unwrap_or(0))));
        v
    }
    pub(crate) fn hist_answer(&self, id: ServerId, want: &[BlobId]) -> Vec<Vec<u8>> {
        {
            let t = now();
            let mut a = self.history.answered.lock().unwrap();
            a.retain(|at| t.saturating_sub(*at) < 60);
            if a.len() >= ANSWERS_PER_MIN { return vec![]; }
            a.push(t);
        }
        self.hist_read(id, want, ANSWER_BYTES)
    }
    pub(crate) fn hist_read(&self, id: ServerId, want: &[BlobId], max: usize) -> Vec<Vec<u8>> {
        let (mut out, mut n) = (vec![], 0);
        for b in want.iter().take(WANT) {
            let Ok(d) = std::fs::read(self.hist_path(&id, b)) else { continue };
            if n + d.len() > max && !out.is_empty() { break; }
            n += d.len();
            out.push(d);
        }
        out
    }
    pub(crate) fn on_history_data(&self, id: ServerId, blobs: Vec<Vec<u8>>) {
        let dir = self.hist_dir(&id);
        if std::fs::create_dir_all(&dir).is_err() { return; }
        for d in blobs {
            let b = blob_id(&d);
            if d.len() > history::MAX_BLOB || !self.history.asked.lock().unwrap().contains_key(&b) { continue; }
            let p = dir.join(hexs(&b));
            if p.exists() { continue; }
            let t = dir.join(format!("{}.{:08x}.part", hexs(&b), rand::random::<u32>()));
            if std::fs::write(&t, &d).is_ok() && std::fs::rename(&t, &p).is_err() { let _ = std::fs::remove_file(&t); }
        }
    }

    // ---------------- showing ----------------
    fn hist_load(self: &Arc<Self>, id: ServerId, ch: ChannelId, go: Go) {
        if self.hist_head(&id).is_none() { return; }
        if self.history.state.lock().unwrap().insert((id, ch), OldHist::Loading) == Some(OldHist::Loading) { return; }
        let i = self.clone();
        self.rt.spawn(async move {
            let ok = i.hist_load_now(id, ch, go).await;
            i.history.state.lock().unwrap().insert((id, ch), if ok { OldHist::More } else { OldHist::Nobody });
            i.emit(Event::Server(id));
        });
    }
    async fn hist_load_now(self: &Arc<Self>, id: ServerId, ch: ChannelId, go: Go) -> bool {
        let Some(root) = self.hist_root_wait(id).await else { return false };
        let Some(c) = root.channels.iter().find(|c| c.id == ch).cloned() else { return true };
        if !self.hist_need(id, &[c.pages]).await { return false; }
        let Some(list) = self.hist_open::<Vec<PageRef>>(&id, &c.pages) else { return false };
        let total = list.len();
        if total == 0 { return true; }
        let at = self.history.shown.lock().unwrap().get(&(id, ch)).map(|s| (s.lo, s.hi));
        // Which pages, and is it a new place (the first look, or a jump)?
        let (want, fresh): (Vec<usize>, bool) = match (go, at) {
            (Go::Up, None) => (vec![total - 1], true),
            (Go::Up, Some((0, _))) => return true,
            (Go::Up, Some((lo, _))) => (vec![lo - 1], false),
            (Go::Down, Some((_, hi))) if hi < total => (vec![hi], false),
            (Go::Down, _) | (Go::Again, None) => return true,
            (Go::Again, Some((lo, hi))) => ((lo..hi.min(total)).collect(), true),
            (Go::To(m), _) => {
                let k = list.iter().position(|p| m <= p.last).unwrap_or(total - 1);
                ((k.saturating_sub(1)..(k + 2).min(total)).collect(), true)
            }
        };
        if !self.hist_need(id, &want.iter().map(|k| list[*k].blob).collect::<Vec<_>>()).await { return false; }
        self.hist_index(&id, |_| ());
        let gone = self.hist_deleted(&id);
        let mut pages = vec![];
        for k in &want {
            let Some(p) = self.hist_open::<Page>(&id, &list[*k].blob) else { return false };
            { let mut x = self.history.people.lock().unwrap(); for w in &p.people {
                let k = history::person_id(w.id);
                // (The same person can be there without their picture, from an older export.)
                if w.avatar.is_none() && x.get(&k).map_or(false, |o| o.0 == id && o.1.avatar.is_some()) { continue; }
                x.insert(k, (id, w.clone()));
            } }
            {
                let mut f = self.history.files.lock().unwrap();
                let mut e = self.history.extras.lock().unwrap();
                for m in &p.msgs {
                    for x in &m.files { f.insert(x.att().id, (id, x.clone())); }
                    if !m.reactions.is_empty() || m.pinned || m.edited { e.insert(history::msg_id(m.id), Arc::new(Extra { reactions: m.reactions.clone(), pinned: m.pinned, edited: m.edited })); }
                }
            }
            let mut v = history::to_msgs(&p, ch);
            v.retain(|m| !gone.contains(&m.id));
            pages.push((*k, v));
        }
        let mut shown = self.history.shown.lock().unwrap();
        // Only the channel on screen keeps its old pages in memory.
        shown.retain(|k, _| *k == (id, ch));
        let s = shown.entry((id, ch)).or_insert(Shown { lo: 0, hi: 0, total, pages: vec![] });
        if fresh { s.pages.clear(); }
        for (k, v) in pages { if !s.pages.iter().any(|p| p.0 == k) { s.pages.push((k, v)); } }
        s.pages.sort_by_key(|p| p.0);
        s.total = total;
        s.lo = s.pages[0].0;
        s.hi = s.pages[s.pages.len() - 1].0 + 1;
        true
    }
    /// The channel's messages with the loaded history before them.
    pub(crate) fn hist_merge(&self, id: ServerId, ch: ChannelId, live: Vec<ServerMsg>) -> Vec<ServerMsg> {
        let shown = self.history.shown.lock().unwrap();
        let Some(s) = shown.get(&(id, ch)) else { return live };
        let mut v: Vec<ServerMsg> = s.pages.iter().flat_map(|p| p.1.iter().cloned()).collect();
        if s.hi < s.total { return v; }
        let sorted = v.last().map_or(true, |a| live.first().map_or(true, |b| a.sent_at <= b.sent_at));
        v.extend(live);
        if !sorted { v.sort_by_key(|m| m.sent_at); }
        v
    }

    // ---------------- files ----------------
    fn hist_index<T>(&self, id: &ServerId, f: impl FnOnce(&mut Index) -> T) -> T {
        if !self.history.index.lock().unwrap().contains_key(id) {
            let key = self.hist_head(id).map(|h| h.key);
            let v: Index = key.and_then(|k| history::open(&k, &std::fs::read(self.hist_dir(id).join("files")).ok()?).ok()).unwrap_or_default();
            self.history.index.lock().unwrap().entry(*id).or_insert(v);
        }
        f(self.history.index.lock().unwrap().entry(*id).or_default())
    }
    fn hist_write_index(&self, id: &ServerId) {
        let Some(key) = self.hist_head(id).map(|h| h.key) else { return };
        let b = self.hist_index(id, |x| history::seal(&key, x));
        let p = self.hist_dir(id).join("files");
        let t = p.with_extension("part");
        if std::fs::write(&t, b).is_ok() { let _ = std::fs::rename(&t, &p); }
    }
    /// Where an imported file is on this device.
    pub(crate) fn hist_file_path(&self, att: &[u8; 16]) -> Option<PathBuf> {
        self.history.index.lock().unwrap().values().find_map(|x| x.get(att).map(|f| f.0.clone())).filter(|p| p.exists())
    }
    /// For serving to a member: the file and its description (only files with a known content hash).
    pub(crate) fn hist_serve(&self, id: &ServerId, att: &[u8; 16]) -> Option<(PathBuf, ServerAtt)> {
        self.hist_head(id)?;
        self.hist_index(id, |x| x.get(att).filter(|f| f.1.hash.is_some()).map(|f| (f.0.clone(), f.1.att())))
    }
    pub(crate) fn hist_is_file(&self, att: &[u8; 16]) -> Option<(ServerId, OldFile)> { self.history.files.lock().unwrap().get(att).cloned() }
    /// An imported file: from the members who have it; from its link if none of them answers in time.
    pub(crate) async fn hist_fetch_file(self: &Arc<Self>, id: ServerId, f: OldFile) -> Result<(), NodeError> {
        let a = f.att();
        let name = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.meta.name.clone()).unwrap_or_default() };
        let dir = self.st().settings.attachments_dir.join("Discord").join(safe_name(&name, "server"));
        std::fs::create_dir_all(&dir)?;
        self.files.progress.lock().unwrap().insert(a.id, (0, a.size));
        let (pa, pb) = (dir.join(format!("{}.p2p.part", hexs(&a.id))), dir.join(format!("{}.web.part", hexs(&a.id))));
        let members = async {
            if f.hash.is_none() { return Err(NodeError::other("nobody here saved this file")); }
            self.hist_from_members(id, &a, &pa).await.map(|_| pa.clone())
        };
        let link = async {
            if f.url.is_none() { return Err(NodeError::other("it had no link")); }
            if !f.link_alive(now()) { return Err(NodeError::other("its Discord link has expired")); }
            if f.hash.is_some() && !self.fast() { tokio::time::sleep(LINK_AFTER).await; }
            let (h, _) = self.web_file(f.url.as_deref().unwrap_or_default(), &pb, a.size, |n| {
                self.files.progress.lock().unwrap().insert(a.id, (n, a.size.max(n)));
                self.emit(Event::Server(id));
            }).await?;
            if f.hash.map_or(false, |want| want != h) { return Err(NodeError::other("the file behind its Discord link has changed")); }
            Ok(pb.clone())
        };
        let both = |a: NodeError, b: NodeError| NodeError::other(format!("{a}; {b}"));
        let got = {
            tokio::pin!(members, link);
            tokio::select! {
                r = &mut members => match r { Ok(p) => Ok(p), Err(a) => link.await.map_err(|b| both(a, b)) },
                r = &mut link => match r { Ok(p) => Ok(p), Err(b) => members.await.map_err(|a| both(a, b)) },
            }
        };
        let got = match got { Ok(p) => p, Err(e) => { let _ = std::fs::remove_file(&pa); let _ = std::fs::remove_file(&pb); return Err(e); } };
        let target = crate::files::unique_path(&dir, &safe_name(&a.name, "file"));
        std::fs::rename(&got, &target)?;
        let _ = std::fs::remove_file(if got == pa { &pb } else { &pa });
        // (In the index too: that's how I can send it on to other members.)
        self.hist_index(&id, |x| x.insert(a.id, (target.clone(), f)));
        self.hist_write_index(&id);
        self.st().ext6.got_atts.insert(a.id, target);
        self.save();
        Ok(())
    }
    async fn hist_from_members(self: &Arc<Self>, id: ServerId, a: &ServerAtt, part: &Path) -> Result<(), NodeError> {
        let me = self.identity.public();
        let (proof, req) = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| (s.file.proof(&me), s.file.seal(&Packet::FileReq { att: a.id, start: 0 }))) }.ok_or(NodeError::other("no such server"))?;
        let mut left = self.hist_sources(id);
        left.truncate(ASK);
        // My own other devices first.
        let mine = self.my_devices();
        if mine.devs.len() > 1 { if let Some(mut m) = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == id).and_then(|s| s.file.member(&me)) } {
            let here = [self.own_onion(), self.transport.onion()];
            let own = crate::devices::my_dev(&self.st());
            m.onion = mine.devs.iter().filter(|d| d.dev != own && !d.onion.is_empty() && !here.contains(&d.onion)).map(|d| d.onion.clone()).collect::<Vec<_>>().join(" ");
            if !m.onion.is_empty() { left.insert(0, m); }
        } }
        while !left.is_empty() {
            let some: Vec<Member> = left.drain(..left.len().min(4)).collect();
            let to = some.iter().flat_map(|m| m.onion.split_whitespace().map(|o| (o.to_string(), m.id))).collect();
            let Some((_conn, mut rd, first)) = self.race_file_source(id, to, proof, req.clone()).await else { continue };
            if self.recv_server_file(id, a, &mut rd, first, part).await.is_ok() && file_hash(part).map_or(false, |h| h[..16] == a.id) { return Ok(()); }
        }
        Err(NodeError::other("nobody who has this file is online"))
    }
    async fn save_one(self: &Arc<Self>, f: &OldFile, dir: &Path) -> Result<([u8; 32], u64, PathBuf), NodeError> {
        std::fs::create_dir_all(dir)?;
        let t = dir.join(format!("{:x}.part", f.src));
        let mut last = NodeError::other("no link");
        for k in 0..3u32 {
            match self.web_file(f.url.as_deref().unwrap_or_default(), &t, f.size, |_| ()).await {
                Ok((h, n)) => {
                    let p = crate::files::unique_path(dir, &safe_name(&f.name, "file"));
                    std::fs::rename(&t, &p)?;
                    return Ok((h, n, p));
                }
                Err(e) => last = e,
            }
            let _ = std::fs::remove_file(&t);
            if self.stopping() || self.fast() || last.to_string().contains("404") { break; }
            tokio::time::sleep(Duration::from_secs(2 << k)).await;
        }
        Err(last)
    }

    // ---------------- the web (over Tor) ----------------
    pub(crate) async fn web_bytes(&self, url: &str, max: usize) -> Result<Vec<u8>, NodeError> {
        let r = self.web_get(url, None, max).await?;
        if !r.ok() { return Err(NodeError::other(format!("the website answered {}", r.status))); }
        Ok(r.body)
    }
    async fn web_get(&self, url: &str, range: Option<(u64, u64)>, max: usize) -> Result<crate::backup::HttpResponse, NodeError> {
        let web = self.cfg.web.clone().ok_or(NodeError::other("no web access in this build"))?;
        let mut cur = url.to_string();
        for _ in 0..4 {
            reaper_core::linkpreview::check_public_url(&cur)?;
            let mut headers = vec![("User-Agent".to_string(), "Mozilla/5.0".to_string()), ("Accept".to_string(), "*/*".to_string())];
            if let Some((a, b)) = range { headers.push(("Range".into(), format!("bytes={a}-{b}"))); }
            let r = web.send(crate::backup::HttpRequest { method: "GET".into(), url: cur.clone(), headers, body: vec![] }, max).await?;
            if (300..400).contains(&r.status) {
                let Some(l) = r.header("location") else { break };
                cur = reaper_core::linkpreview::resolve(&cur, l);
                continue;
            }
            return Ok(r);
        }
        Err(NodeError::other("too many redirects"))
    }
    /// Download a file piece by piece; its hash and size.
    async fn web_file(&self, url: &str, to: &Path, expect: u64, progress: impl Fn(u64)) -> Result<([u8; 32], u64), NodeError> {
        use std::io::Write;
        const PIECE: u64 = 1 << 20;
        const MAX: u64 = 2 << 30;
        let mut out = std::fs::File::create(to)?;
        let mut h = blake3::Hasher::new();
        let mut at = 0u64;
        loop {
            let mut r = self.web_get(url, Some((at, at + PIECE - 1)), PIECE as usize + 1).await?;
            let total = match r.status {
                206 => r.header("content-range").and_then(|c| c.rsplit('/').next()).and_then(|n| n.trim().parse::<u64>().ok()),
                // It doesn't do pieces: the whole thing at once (smaller files only).
                200 if at == 0 => {
                    let max = expect.saturating_mul(2).clamp(8 << 20, 64 << 20) as usize;
                    if r.body.len() as u64 > PIECE { r = self.web_get(url, None, max).await?; }
                    let cut = r.header("content-length").and_then(|n| n.parse::<usize>().ok()).map_or(r.body.len() >= max, |l| l != r.body.len());
                    if cut { return Err(NodeError::other("the download was cut off")); }
                    Some(r.body.len() as u64)
                }
                s => return Err(NodeError::other(format!("the website answered {s}"))),
            };
            if r.body.is_empty() { return Err(NodeError::other("the download stopped")); }
            let rate = self.st().ext6.down_kbps;
            self.limits.down.take(r.body.len(), rate).await;
            h.update(&r.body);
            out.write_all(&r.body)?;
            at += r.body.len() as u64;
            progress(at);
            if total.map_or(true, |t| at >= t) { break; }
            if at > MAX { return Err(NodeError::other("that file is too big")); }
        }
        Ok((*h.finalize().as_bytes(), at))
    }
}
pub(crate) fn file_hash(p: &Path) -> std::io::Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    let mut f = std::fs::File::open(p)?;
    let mut buf = vec![0u8; 256 * 1024];
    loop { let n = std::io::Read::read(&mut f, &mut buf)?; if n == 0 { break; } h.update(&buf[..n]); }
    Ok(*h.finalize().as_bytes())
}
