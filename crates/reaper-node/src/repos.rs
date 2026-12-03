//! Repository channels (📦, see docs/git-channels.md). Phase 1: following a repository keeps a bare
//! git repository for it on this device (`<data>/git/<server>/<channel>.git`), which the user's own
//! git can clone from and push to; the app reads it to show branches, files and commits.
use crate::git_local::{self, CommitInfo, TreeEntry};
use crate::node::{now, Event, Inner, Node, NodeError, DIAL_TIMEOUT};
use reaper_core::identity::PublicId;
use reaper_core::server::{Member, Packet, RefUpdate};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time::timeout;
use reaper_core::server::{self, ChannelId, ServerId};
use std::collections::HashSet;
use std::path::PathBuf;

const FOLLOW: &str = "repo_follow";
/// ext7 per repository: the branches as I last announced them (signed updates), name -> update.
fn refs_key(sid: &ServerId, ch: &ChannelId) -> String { format!("repo_refs:{}", key(sid, ch)) }
/// Objects per `GitObjects` packet (well under a frame's limit).
const OBJ_BYTES: usize = 512 * 1024;
/// Most objects sent for one `GitWant` (the rest follow on the next round).
const WANT_BYTES: usize = 24 * 1024 * 1024;
/// How many other followers I keep in touch with per repository.
const FOLLOWERS: usize = 30;
/// A copy stops fetching past this size (the repository's own limit is phase 4's job).
const MAX_COPY: u64 = 200 * 1024 * 1024;

/// Who follows which repository (heard lately), and repositories whose branches changed.
#[derive(Default)]
pub(crate) struct Repos {
    followers: std::sync::Mutex<HashMap<(ServerId, ChannelId), HashMap<PublicId, u64>>>,
    announced: std::sync::Mutex<HashMap<(ServerId, ChannelId), u64>>,
}

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn key(sid: &ServerId, ch: &ChannelId) -> String { format!("{}/{}", hex(sid), hex(ch)) }

impl Node {
    /// Where this device keeps the repository channel's copy.
    pub fn repo_path(&self, sid: ServerId, ch: ChannelId) -> PathBuf { self.inner.dir.join("git").join(hex(&sid)).join(format!("{}.git", hex(&ch))) }
    pub fn repo_following(&self, sid: ServerId, ch: ChannelId) -> bool {
        self.inner.st().ext7.get::<HashSet<String>>(FOLLOW).unwrap_or_default().contains(&key(&sid, &ch))
    }
    /// Follow (keep a copy of) a repository channel, or stop (the copy on this device is deleted).
    pub fn repo_follow(&self, sid: ServerId, ch: ChannelId, on: bool) -> Result<(), NodeError> {
        let ok = { let st = self.inner.st(); st.servers.iter().any(|s| s.file.id() == sid && !s.left && s.file.channels().iter().any(|c| c.id == ch && server::is_repo_channel(&c.name))) };
        if !ok { return Err(NodeError::other("that isn't a repository channel")); }
        let path = self.repo_path(sid, ch);
        if on { git_local::open_or_init(&path).map_err(NodeError::other)?; } else { let _ = std::fs::remove_dir_all(&path); self.inner.st().ext7.kv.remove(&refs_key(&sid, &ch)); }
        {
            let mut st = self.inner.st();
            let mut f: HashSet<String> = st.ext7.get(FOLLOW).unwrap_or_default();
            if on { f.insert(key(&sid, &ch)); } else { f.remove(&key(&sid, &ch)); }
            st.ext7.set(FOLLOW, &f);
        }
        self.inner.save();
        self.inner.emit(Event::Server(sid));
        // Tell members (and find the other followers); they answer with what they have.
        let i = self.inner.clone();
        tokio::spawn(async move { i.repo_hello(sid, ch, on).await; });
        Ok(())
    }
    /// Edit-and-commit from the app (phones, the VM: no git there). The other followers get it like
    /// any push. Returns the new commit id.
    pub fn repo_commit(&self, sid: ServerId, ch: ChannelId, branch: &str, path: &str, content: &[u8], message: &str) -> Result<String, NodeError> {
        if !self.may_post(sid, ch) { return Err(NodeError::other("you can't push to this repository")); }
        if content.len() > 50 * 1024 * 1024 { return Err(NodeError::other("files are limited to 50 MB")); }
        let r = self.repo(sid, ch).ok_or(NodeError::other("follow the repository first"))?;
        let branch = if branch.trim().is_empty() { "main" } else { branch.trim() };
        let msg = if message.trim().is_empty() { format!("Update {path}") } else { message.trim().to_string() };
        git_local::commit_file(&r, branch, path, content, &msg, &self.inner.my_name()).map_err(NodeError::other)
    }
    /// Merge a conflict branch (`name` as `repo_conflicts` lists it: "who/branch") into its branch,
    /// in the app (no git needed). The result goes to the other followers like any push; the
    /// conflict branch is removed from my copy once it's merged. Files that clash: nothing changes,
    /// and the result names them (merge those with git).
    pub fn repo_merge_conflict(&self, sid: ServerId, ch: ChannelId, name: &str) -> Result<git_local::Merged, NodeError> {
        if !self.may_post(sid, ch) { return Err(NodeError::other("you can't push to this repository")); }
        let r = self.repo(sid, ch).ok_or(NodeError::other("follow the repository first"))?;
        let (_, commit) = git_local::conflicts(&r).into_iter().find(|(n, _)| n == name).ok_or(NodeError::other("that conflict branch is gone"))?;
        let branch = name.split_once('/').map(|x| x.1).filter(|b| !b.is_empty()).ok_or(NodeError::other("bad conflict branch name"))?;
        let res = git_local::merge_into(&r, branch, &commit, &format!("Merge conflicting changes into {branch}"), &self.inner.my_name()).map_err(NodeError::other)?;
        if !matches!(res, git_local::Merged::Conflicts(_)) { let _ = git_local::delete_branch(&r, &format!("anarchia/conflicts/{name}")); }
        Ok(res)
    }
    /// Conflict branches in my copy (pushes that clashed): (who / branch, commit).
    pub fn repo_conflicts(&self, sid: ServerId, ch: ChannelId) -> Vec<(String, String)> { self.repo(sid, ch).map(|r| git_local::conflicts(&r)).unwrap_or_default() }
    /// How big my copy is (bytes), and whether it stopped fetching (over 200 MB).
    pub fn repo_size(&self, sid: ServerId, ch: ChannelId) -> (u64, bool) { let n = git_local::size_on_disk(&self.repo_path(sid, ch)); (n, n > MAX_COPY) }
    /// People I know follow this repository (heard from lately).
    pub fn repo_followers(&self, sid: ServerId, ch: ChannelId) -> Vec<PublicId> { self.inner.repos.followers.lock().unwrap().get(&(sid, ch)).map(|m| m.keys().copied().collect()).unwrap_or_default() }
    fn repo(&self, sid: ServerId, ch: ChannelId) -> Option<git_local::Repo> {
        if !self.repo_following(sid, ch) { return None; }
        git_local::open_or_init(&self.repo_path(sid, ch)).ok()
    }
    /// Branches (name, commit id), the default one first.
    pub fn repo_branches(&self, sid: ServerId, ch: ChannelId) -> Vec<(String, String)> { self.repo(sid, ch).map(|r| git_local::branches(&r)).unwrap_or_default() }
    pub fn repo_log(&self, sid: ServerId, ch: ChannelId, tip: &str, max: usize) -> Vec<CommitInfo> { self.repo(sid, ch).map(|r| git_local::log(&r, tip, max)).unwrap_or_default() }
    pub fn repo_tree(&self, sid: ServerId, ch: ChannelId, tip: &str, path: &str) -> Option<Vec<TreeEntry>> { self.repo(sid, ch).and_then(|r| git_local::tree(&r, tip, path)) }
    pub fn repo_file(&self, sid: ServerId, ch: ChannelId, tip: &str, path: &str) -> Option<Vec<u8>> { self.repo(sid, ch).and_then(|r| git_local::file(&r, tip, path)) }
}

// ---------------- phase 2: copies stay in step, member to member ----------------

impl Inner {
    fn followed(&self) -> Vec<(ServerId, ChannelId)> {
        let f: HashSet<String> = self.st().ext7.get(FOLLOW).unwrap_or_default();
        let st = self.st();
        st.servers.iter().filter(|s| !s.left).flat_map(|s| s.file.channels().into_iter().filter(|c| server::is_repo_channel(&c.name)).map(move |c| (s.file.id(), c.id))).filter(|(sid, ch)| f.contains(&key(sid, ch))).collect()
    }
    fn repo_open(&self, sid: ServerId, ch: ChannelId) -> Option<git_local::Repo> {
        let f: HashSet<String> = self.st().ext7.get(FOLLOW).unwrap_or_default();
        if !f.contains(&key(&sid, &ch)) { return None; }
        let path = self.dir.join("git").join(hex(&sid)).join(format!("{}.git", hex(&ch)));
        git_local::open_or_init(&path).ok()
    }
    fn member_of(&self, sid: ServerId, who: PublicId) -> Option<Member> {
        self.st().servers.iter().find(|s| s.file.id() == sid).and_then(|s| s.file.member(&who)).filter(|m| !m.onion.is_empty())
    }
    async fn repo_push(self: &Arc<Self>, sid: ServerId, to: &Member, pkts: Vec<Packet>) -> bool {
        let frames: Vec<Vec<u8>> = { let st = self.st(); let Some(s) = st.servers.iter().find(|s| s.file.id() == sid) else { return false }; pkts.iter().map(|p| s.file.seal(p)).collect() };
        timeout(DIAL_TIMEOUT, self.push_frames(sid, to, frames)).await.unwrap_or(false)
    }
    /// "I follow (or stopped following) this repository": to the owner and members heard from lately.
    pub(crate) async fn repo_hello(self: &Arc<Self>, sid: ServerId, ch: ChannelId, on: bool) {
        let me = self.identity.public();
        let seen = self.servers_rt.seen.lock().unwrap().clone();
        let mut targets: Vec<Member> = { let st = self.st(); let Some(s) = st.servers.iter().find(|s| s.file.id() == sid) else { return }; let owner = s.file.meta.owner; let mut m: Vec<Member> = s.file.members().into_iter().filter(|m| m.id != me && !m.onion.is_empty()).collect(); m.sort_by_key(|x| (x.id != owner, std::cmp::Reverse(seen.get(&x.id).copied().unwrap_or(0)))); m };
        // Followers I already know first.
        let known: Vec<PublicId> = self.repos.followers.lock().unwrap().get(&(sid, ch)).map(|m| m.keys().copied().collect()).unwrap_or_default();
        targets.sort_by_key(|m| !known.contains(&m.id));
        targets.truncate(FOLLOWERS);
        let refs = self.my_refs(sid, ch);
        for m in targets {
            let mut pkts = vec![Packet::GitFollow { channel: ch, on }];
            if on && !refs.is_empty() { pkts.push(Packet::GitRefs { channel: ch, refs: refs.clone() }); }
            pkts.push(Packet::Done);
            let i = self.clone();
            tokio::spawn(async move { i.repo_push(sid, &m, pkts).await; });
        }
    }
    fn my_refs(&self, sid: ServerId, ch: ChannelId) -> Vec<RefUpdate> { self.st().ext7.get::<HashMap<String, RefUpdate>>(&refs_key(&sid, &ch)).unwrap_or_default().into_values().collect() }

    /// Called from the background loop: notice pushes into my copies (the user's own git), and keep
    /// the other followers up to date.
    pub(crate) async fn repos_tick(self: &Arc<Self>, t: u64) {
        for (sid, ch) in self.followed() {
            let Some(r) = self.repo_open(sid, ch) else { continue };
            let now_b = git_local::branches(&r);
            let mut mine: HashMap<String, RefUpdate> = self.st().ext7.get(&refs_key(&sid, &ch)).unwrap_or_default();
            let mut changed = false;
            let mut posts: Vec<String> = vec![];
            for (b, oid) in &now_b {
                let name = format!("heads/{b}");
                let prev = mine.get(&name).map(|u| u.oid.clone()).unwrap_or_default();
                if prev == *oid { continue; }
                // Moved here (pushed by the user to this copy): sign it as mine. May I push here?
                let may = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == sid).map_or(false, |s| s.file.may_post(&self.identity.public(), &ch)) };
                if !may { continue; }
                mine.insert(name.clone(), RefUpdate::new(&self.identity, &sid, &ch, &name, oid, &prev, t));
                changed = true;
                // A post in the channel, so people see the activity: "pushed 3 commits to main: …".
                let new: Vec<git_local::CommitInfo> = git_local::log(&r, oid, 500).into_iter().take_while(|c| c.id != prev).collect();
                if let Some(top) = new.first() {
                    let n = new.len();
                    posts.push(if n == 1 { format!("⬆ pushed to {b}: {}", top.summary) } else { format!("⬆ pushed {n} commits to {b}: {}", top.summary) });
                }
            }
            // Branches deleted in my copy: the owner / "Manage channels" delete them everywhere; for
            // anyone else the branch is put back (only they may remove branches).
            let gone: Vec<(String, String)> = mine.iter().filter(|(n, u)| u.oid != git_local::ZERO && !now_b.iter().any(|(b, _)| format!("heads/{b}") == **n)).map(|(n, u)| (n.clone(), u.oid.clone())).collect();
            if !gone.is_empty() {
                let may_force = { let st = self.st(); st.servers.iter().find(|s| s.file.id() == sid).map_or(false, |s| s.file.meta.owner == self.identity.public() || s.file.perms_of(&self.identity.public()) & server::perm::MANAGE_CHANNELS != 0) };
                for (n, oid) in gone {
                    if may_force { mine.insert(n.clone(), RefUpdate::new(&self.identity, &sid, &ch, &n, git_local::ZERO, &oid, t)); changed = true; posts.push(format!("🗑 deleted branch {}", n.trim_start_matches("heads/"))); }
                    else { let _ = git_local::set_branch(&r, &n, &oid); }
                }
            }
            if changed { self.st().ext7.set(&refs_key(&sid, &ch), &mine); self.save(); self.emit(Event::Server(sid)); }
            let node = Node { inner: self.clone() };
            for p in posts { let _ = node.post(sid, ch, &p); }
            let last = self.repos.announced.lock().unwrap().get(&(sid, ch)).copied().unwrap_or(0);
            let every = if self.fast() { 2 } else { 120 };
            if changed || t.saturating_sub(last) >= every {
                self.repos.announced.lock().unwrap().insert((sid, ch), t);
                let i = self.clone();
                tokio::spawn(async move { i.repo_hello(sid, ch, true).await; });
            }
        }
    }

    pub(crate) async fn on_git_follow(self: &Arc<Self>, sid: ServerId, from: PublicId, ch: ChannelId, on: bool) {
        {
            let mut f = self.repos.followers.lock().unwrap();
            let e = f.entry((sid, ch)).or_default();
            if on { e.insert(from, now()); } else { e.remove(&from); }
        }
        // I follow it too: tell them what I have (they ask for what they lack).
        if on && self.repo_open(sid, ch).is_some() {
            let refs = self.my_refs(sid, ch);
            if refs.is_empty() { return; }
            let Some(m) = self.member_of(sid, from) else { return };
            let i = self.clone();
            tokio::spawn(async move { i.repo_push(sid, &m, vec![Packet::GitRefs { channel: ch, refs }, Packet::Done]).await; });
        }
    }

    /// Their branches: ask for what I lack; move mine where theirs are newer (fast-forward), keep
    /// what can't be merged as a conflict branch.
    pub(crate) async fn on_git_refs(self: &Arc<Self>, sid: ServerId, from: PublicId, ch: ChannelId, refs: Vec<RefUpdate>) {
        self.repos.followers.lock().unwrap().entry((sid, ch)).or_default().insert(from, now());
        let Some(r) = self.repo_open(sid, ch) else { return };
        // Who may push here (anyone who may post in the channel), and who may force-push (the owner,
        // or "Manage channels").
        let (may, force_ok) = {
            let st = self.st();
            let Some(s) = st.servers.iter().find(|s| s.file.id() == sid) else { return };
            let f = &s.file;
            (refs.iter().map(|u| f.may_post(&u.pusher, &ch)).collect::<Vec<_>>(), refs.iter().map(|u| u.pusher == f.meta.owner || f.perms_of(&u.pusher) & server::perm::MANAGE_CHANNELS != 0).collect::<Vec<_>>())
        };
        let mut mine: HashMap<String, RefUpdate> = self.st().ext7.get(&refs_key(&sid, &ch)).unwrap_or_default();
        let mut wants = vec![];
        let mut changed = false;
        for (k, u) in refs.into_iter().take(500).enumerate() {
            if !may[k] || !u.verify(&sid, &ch) { continue; }
            let cur = mine.get(&u.name).cloned();
            if cur.as_ref().map_or(false, |c| c.oid == u.oid) { continue; }
            if u.oid == git_local::ZERO {
                // A deleted branch: only from the owner / "Manage channels", and only if it's newer.
                if force_ok[k] && cur.as_ref().map_or(true, |c| u.at >= c.at) {
                    let _ = git_local::delete_branch(&r, &u.name);
                    mine.insert(u.name.clone(), u);
                    changed = true;
                }
                continue;
            }
            if !git_local::has(&r, &u.oid) { wants.push(u.oid.clone()); continue; }
            let ff = cur.as_ref().map_or(true, |c| git_local::is_ancestor(&r, &c.oid, &u.oid));
            let behind = cur.as_ref().map_or(false, |c| git_local::is_ancestor(&r, &u.oid, &c.oid));
            if behind { continue; } // mine is newer: they'll catch up from me
            if ff || (force_ok[k] && cur.as_ref().map_or(true, |c| (u.at, u.pusher.0) > (c.at, c.pusher.0))) {
                if git_local::set_branch(&r, &u.name, &u.oid).is_ok() { mine.insert(u.name.clone(), u); changed = true; }
            } else {
                // Two pushes from the same start: keep theirs as a conflict branch (nothing is lost).
                let pusher: String = hex(&u.pusher.0)[..8].to_string();
                let conflict = format!("anarchia/conflicts/{pusher}/{}", u.name.trim_start_matches("heads/"));
                let _ = git_local::set_branch(&r, &conflict, &u.oid);
            }
        }
        if changed { self.st().ext7.set(&refs_key(&sid, &ch), &mine); self.save(); self.emit(Event::Server(sid)); }
        if !wants.is_empty() && git_local::size_on_disk(r.path()) > MAX_COPY { tracing::warn!("repository copy is over 200 MB: not fetching more"); wants.clear(); }
        if !wants.is_empty() {
            let haves: Vec<String> = git_local::branches(&r).into_iter().map(|b| b.1).collect();
            let Some(m) = self.member_of(sid, from) else { return };
            let i = self.clone();
            tokio::spawn(async move { i.repo_push(sid, &m, vec![Packet::GitWant { channel: ch, wants, haves }, Packet::Done]).await; });
        }
    }

    /// They lack these commits: send the objects (in parts), then my branches again so they move.
    pub(crate) async fn on_git_want(self: &Arc<Self>, sid: ServerId, from: PublicId, ch: ChannelId, wants: Vec<String>, haves: Vec<String>) {
        let Some(r) = self.repo_open(sid, ch) else { return };
        let wants: Vec<String> = wants.into_iter().take(100).filter(|w| git_local::has(&r, w)).collect();
        if wants.is_empty() { return; }
        let objs = git_local::objects_for(&r, &wants, &haves.into_iter().take(100).collect::<Vec<_>>(), WANT_BYTES);
        let Some(m) = self.member_of(sid, from) else { return };
        let mut pkts = vec![];
        let mut part: Vec<(u8, Vec<u8>)> = vec![];
        let mut size = 0;
        for o in objs {
            if size + o.1.len() > OBJ_BYTES && !part.is_empty() { pkts.push(Packet::GitObjects { channel: ch, objs: std::mem::take(&mut part) }); size = 0; }
            if o.1.len() > 50 * 1024 * 1024 { continue; } // over the per-file limit
            size += o.1.len();
            part.push(o);
        }
        if !part.is_empty() { pkts.push(Packet::GitObjects { channel: ch, objs: part }); }
        pkts.push(Packet::GitRefs { channel: ch, refs: self.my_refs(sid, ch) });
        pkts.push(Packet::Done);
        let i = self.clone();
        tokio::spawn(async move { i.repo_push(sid, &m, pkts).await; });
    }
    /// For my server's bulletin (I'm the host): the branches of the repositories I follow there.
    pub(crate) fn repo_refs_for_bulletin(&self, sid: ServerId) -> Vec<(ChannelId, Vec<RefUpdate>)> {
        self.followed().into_iter().filter(|(s, _)| *s == sid).map(|(_, ch)| (ch, self.my_refs(sid, ch))).filter(|(_, r)| !r.is_empty()).collect()
    }
    /// The host's bulletin lists newer branches than my copy has: say hello to the followers (they
    /// answer with their branches, and I fetch what I lack from whoever is online).
    pub(crate) fn repo_refs_from_bulletin(self: &Arc<Self>, sid: ServerId, ch: ChannelId, refs: Vec<RefUpdate>) {
        let Some(r) = self.repo_open(sid, ch) else { return };
        if refs.iter().all(|u| git_local::has(&r, &u.oid)) { return; }
        let i = self.clone();
        tokio::spawn(async move { i.repo_hello(sid, ch, true).await; });
    }
    pub(crate) fn on_git_objects(&self, sid: ServerId, _from: PublicId, ch: ChannelId, objs: Vec<(u8, Vec<u8>)>) {
        let Some(r) = self.repo_open(sid, ch) else { return };
        // Over the copy's limit: nothing more is stored. At most 4 MB from one packet.
        if git_local::size_on_disk(r.path()) > MAX_COPY { return; }
        let mut total = 0usize;
        let objs: Vec<(u8, Vec<u8>)> = objs.into_iter().take_while(|o| { total += o.1.len(); total <= 4 * 1024 * 1024 }).collect();
        git_local::write_objects(&r, &objs);
    }
}
