//! A repository channel's local copy: one bare git repository per channel, read with gix.
use std::path::Path;

pub type Repo = gix::Repository;

/// A branch: (name without refs/heads/, commit id as hex).
pub type Branch = (String, String);

#[derive(Clone, Debug, PartialEq)]
pub struct CommitInfo { pub id: String, pub author: String, pub time: i64, pub summary: String, pub message: String, pub parents: Vec<String> }

#[derive(Clone, Debug, PartialEq)]
pub struct TreeEntry { pub name: String, pub dir: bool, pub size: u64, pub id: String }

/// The bare repository at `dir` (made the first time).
pub fn open_or_init(dir: &Path) -> Result<Repo, String> {
    if dir.join("HEAD").is_file() { return gix::open(dir).map_err(|e| e.to_string()); }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    gix::init_bare(dir).map_err(|e| e.to_string())
}

/// Branches, the default one (HEAD's) first.
pub fn branches(r: &Repo) -> Vec<Branch> {
    let head = r.head_name().ok().flatten().map(|n| n.shorten().to_string());
    let mut v: Vec<Branch> = vec![];
    let Ok(refs) = r.references() else { return v };
    let Ok(all) = refs.local_branches() else { return v };
    for mut rf in all.flatten() {
        let name = rf.name().shorten().to_string();
        if let Ok(id) = rf.peel_to_id() { v.push((name, id.to_string())); }
    }
    v.sort_by_key(|(n, _)| (Some(n.clone()) != head, n.clone()));
    v
}

fn oid(s: &str) -> Option<gix::ObjectId> { gix::ObjectId::from_hex(s.as_bytes()).ok() }

/// The newest `max` commits reachable from `tip`.
pub fn log(r: &Repo, tip: &str, max: usize) -> Vec<CommitInfo> {
    let Some(id) = oid(tip) else { return vec![] };
    let Ok(walk) = r.rev_walk([id]).all() else { return vec![] };
    let mut out = vec![];
    for info in walk.take(max).flatten() {
        let Ok(c) = r.find_commit(info.id) else { continue };
        let Ok(c) = c.decode() else { continue };
        let message = String::from_utf8_lossy(c.message).to_string();
        let summary = message.lines().next().unwrap_or("").to_string();
        let (author, time) = c.author().map(|a| (a.name.to_string(), a.time().map(|t| t.seconds).unwrap_or(0))).unwrap_or_default();
        out.push(CommitInfo { id: info.id.to_string(), author, time, summary, message, parents: c.parents().map(|p| p.to_string()).collect() });
    }
    out
}

/// The tree at `path` ("" = root) in commit `tip`: directories first.
pub fn tree(r: &Repo, tip: &str, path: &str) -> Option<Vec<TreeEntry>> {
    let commit = r.find_commit(oid(tip)?).ok()?;
    let mut t = commit.tree().ok()?;
    if !path.is_empty() {
        let e = t.peel_to_entry_by_path(path).ok()??;
        t = e.object().ok()?.try_into_tree().ok()?;
    }
    let mut v: Vec<TreeEntry> = vec![];
    for e in t.iter().flatten() {
        let dir = e.mode().is_tree();
        let size = if dir { 0 } else { r.find_header(e.oid()).map(|h| h.size()).unwrap_or(0) };
        v.push(TreeEntry { name: e.filename().to_string(), dir, size, id: e.oid().to_string() });
    }
    v.sort_by_key(|e| (!e.dir, e.name.to_lowercase()));
    Some(v)
}

/// A file's bytes at `path` in commit `tip`.
pub fn file(r: &Repo, tip: &str, path: &str) -> Option<Vec<u8>> {
    let commit = r.find_commit(oid(tip)?).ok()?;
    let mut t = commit.tree().ok()?;
    let e = t.peel_to_entry_by_path(path).ok()??;
    let o = e.object().ok()?;
    if !o.kind.is_blob() { return None; }
    Some(o.data.clone())
}

// ---------------- phase 2: moving objects between copies ----------------

/// Do I have this object?
pub fn has(r: &Repo, id: &str) -> bool { oid(id).map_or(false, |i| r.has_object(i)) }

/// Every object reachable from `wants` that isn't reachable from `haves` (what the other copy
/// lacks): (kind 1 commit / 2 tree / 3 blob / 4 tag, raw data). Commits first, oldest first, so the
/// receiver can store them in any order anyway.
pub fn objects_for(r: &Repo, wants: &[String], haves: &[String], max_bytes: usize) -> Vec<(u8, Vec<u8>)> {
    use std::collections::HashSet;
    let have_ids: Vec<gix::ObjectId> = haves.iter().filter_map(|h| oid(h)).filter(|h| r.has_object(*h)).collect();
    let mut known: HashSet<gix::ObjectId> = HashSet::new();
    // Everything the other side already has (reachable from its tips).
    if !have_ids.is_empty() {
        if let Ok(walk) = r.rev_walk(have_ids.clone()).all() {
            for c in walk.flatten() { known.insert(c.id); if let Ok(cm) = r.find_commit(c.id) { if let Ok(t) = cm.tree_id() { collect_tree(r, t.detach(), &mut known, &mut None); } } }
        }
    }
    let want_ids: Vec<gix::ObjectId> = wants.iter().filter_map(|w| oid(w)).collect();
    let mut out: Vec<(u8, Vec<u8>)> = vec![];
    let mut size = 0usize;
    let Ok(walk) = r.rev_walk(want_ids).all() else { return out };
    let mut commits = vec![];
    for c in walk.flatten() { if !known.contains(&c.id) { commits.push(c.id); } }
    commits.reverse();
    let mut bag = Some(&mut out);
    for c in commits {
        if !known.insert(c) { continue; }
        let Ok(o) = r.find_object(c) else { continue };
        size += o.data.len();
        if let Some(b) = bag.as_deref_mut() { b.push((1, o.data.clone())); }
        let tree = r.find_commit(c).ok().and_then(|cm| cm.tree_id().ok()).map(|t| t.detach());
        if let Some(t) = tree { collect_tree(r, t, &mut known, &mut bag); }
        if size > max_bytes { break; }
    }
    out
}
fn collect_tree(r: &Repo, t: gix::ObjectId, known: &mut std::collections::HashSet<gix::ObjectId>, out: &mut Option<&mut Vec<(u8, Vec<u8>)>>) {
    if !known.insert(t) { return; }
    let Ok(o) = r.find_object(t) else { return };
    let entries: Vec<(bool, gix::ObjectId)> = o.clone().try_into_tree().ok().map(|tr| tr.iter().flatten().map(|e| (e.mode().is_tree(), e.oid().to_owned())).collect()).unwrap_or_default();
    if let Some(b) = out.as_deref_mut() { b.push((2, o.data.clone())); }
    for (dir, id) in entries {
        if dir { collect_tree(r, id, known, out); }
        else if known.insert(id) {
            if let Some(b) = out.as_deref_mut() { if let Ok(blob) = r.find_object(id) { b.push((3, blob.data.clone())); } }
        }
    }
}
/// Store objects that came from another copy (their ids are recomputed from the data).
pub fn write_objects(r: &Repo, objs: &[(u8, Vec<u8>)]) -> usize {
    let mut n = 0;
    for (k, data) in objs {
        let kind = match k { 1 => gix::object::Kind::Commit, 2 => gix::object::Kind::Tree, 3 => gix::object::Kind::Blob, 4 => gix::object::Kind::Tag, _ => continue };
        if gix::prelude::Write::write_buf(&r.objects, kind, data).is_ok() { n += 1; }
    }
    n
}
/// Is `anc` an ancestor of (or the same as) `desc`?
pub fn is_ancestor(r: &Repo, anc: &str, desc: &str) -> bool {
    let (Some(a), Some(d)) = (oid(anc), oid(desc)) else { return false };
    if a == d { return true; }
    let Ok(walk) = r.rev_walk([d]).all() else { return false };
    walk.flatten().any(|c| c.id == a)
}
/// Point `refs/<name>` (e.g. "heads/main") at `id` (made if missing).
pub fn set_branch(r: &Repo, name: &str, id: &str) -> Result<(), String> {
    let id = oid(id).ok_or("bad id")?;
    r.reference(format!("refs/{name}"), id, gix::refs::transaction::PreviousValue::Any, "anarchia: from another copy").map_err(|e| e.to_string())?;
    // A new copy's HEAD names a branch that doesn't exist: point it at the first one that does, so
    // `git clone` checks something out.
    if let Some(b) = name.strip_prefix("heads/") {
        let head_ok = r.head_id().is_ok();
        if !head_ok { let _ = std::fs::write(r.path().join("HEAD"), format!("ref: refs/heads/{b}\n")); }
    }
    Ok(())
}

/// Commit one file at `path` (folders made as needed; everything else kept) on `branch`, as `who`.
/// For phones and the VM (no git there) and tests. Returns the new commit id.
pub fn commit_file(r: &Repo, branch: &str, path: &str, content: &[u8], message: &str, who: &str) -> Result<String, String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|p| *p == "." || *p == ".." || *p == ".git") { return Err("bad file name".into()); }
    let parent = r.find_reference(format!("refs/heads/{branch}").as_str()).ok().and_then(|mut rf| rf.peel_to_id().ok()).map(|i| i.detach());
    let root = match parent { Some(p) => Some(r.find_commit(p).map_err(|e| e.to_string())?.tree_id().map_err(|e| e.to_string())?.detach()), None => None };
    let blob = r.write_blob(content).map_err(|e| e.to_string())?.detach();
    let tree = put_path(r, root, &parts, blob)?;
    let sig = gix::actor::Signature { name: who.into(), email: "anarchia@localhost".into(), time: gix::date::Time::now_utc() };
    let mut buf = gix::date::parse::TimeBuf::default();
    let s = sig.to_ref(&mut buf);
    let id = r.commit_as(s, s, format!("refs/heads/{branch}").as_str(), message, tree, parent).map_err(|e| e.to_string())?;
    if r.head_id().is_err() { let _ = std::fs::write(r.path().join("HEAD"), format!("ref: refs/heads/{branch}\n")); }
    Ok(id.to_string())
}
/// The tree `tree` with `blob` at `parts` (sub-trees written as needed): the new tree's id.
fn put_path(r: &Repo, tree: Option<gix::ObjectId>, parts: &[&str], blob: gix::ObjectId) -> Result<gix::ObjectId, String> {
    use gix::objs::tree::{Entry, EntryKind};
    let mut entries: Vec<Entry> = match tree {
        Some(t) => r.find_object(t).map_err(|e| e.to_string())?.try_into_tree().map_err(|e| e.to_string())?.decode().map_err(|e| e.to_string())?.entries.iter().map(|e| Entry { mode: e.mode, filename: e.filename.to_owned(), oid: e.oid.to_owned() }).collect(),
        None => vec![],
    };
    let name = parts[0];
    let (mode, oid) = if parts.len() == 1 { (EntryKind::Blob.into(), blob) } else {
        let sub = entries.iter().find(|e| e.filename == name && e.mode.is_tree()).map(|e| e.oid);
        (EntryKind::Tree.into(), put_path(r, sub, &parts[1..], blob)?)
    };
    entries.retain(|e| e.filename != name);
    entries.push(Entry { mode, filename: name.into(), oid });
    // Git's order: by name, with folders compared as "name/".
    entries.sort_by(|a, b| { let k = |e: &Entry| { let mut v = e.filename.to_vec(); if e.mode.is_tree() { v.push(b'/'); } v }; k(a).cmp(&k(b)) });
    Ok(r.write_object(&gix::objs::Tree { entries }).map_err(|e| e.to_string())?.detach())
}

/// What merging a branch into another did.
#[derive(Clone, Debug, PartialEq)]
pub enum Merged {
    /// Nothing to do: it's already in.
    AlreadyIn,
    /// The branch moved forward to it (no merge commit needed).
    FastForward(String),
    /// A merge commit (its id).
    Commit(String),
    /// Files changed on both sides in ways that clash: merge those with git.
    Conflicts(Vec<String>),
}
/// Merge commit `theirs` into branch `branch` (like `git merge`, no working copy needed). Nothing
/// is written when files conflict.
pub fn merge_into(r: &Repo, branch: &str, theirs: &str, message: &str, who: &str) -> Result<Merged, String> {
    let ours = r.find_reference(format!("refs/heads/{branch}").as_str()).map_err(|e| e.to_string())?.peel_to_id().map_err(|e| e.to_string())?.detach();
    let their = oid(theirs).ok_or("bad commit id")?;
    let (o, t) = (ours.to_string(), their.to_string());
    if o == t || is_ancestor(r, &t, &o) { return Ok(Merged::AlreadyIn); }
    if is_ancestor(r, &o, &t) { set_branch(r, &format!("heads/{branch}"), &t)?; return Ok(Merged::FastForward(t)); }
    let labels = gix::merge::blob::builtin_driver::text::Labels { ancestor: Some("base".into()), current: Some(branch.into()), other: Some("theirs".into()) };
    let opts: gix::merge::commit::Options = r.tree_merge_options().map_err(|e| e.to_string())?.into();
    let mut out = r.merge_commits(ours, their, labels, opts).map_err(|e| e.to_string())?;
    let how = gix::merge::tree::TreatAsUnresolved::git();
    if out.tree_merge.has_unresolved_conflicts(how) {
        let mut files: Vec<String> = out.tree_merge.conflicts.iter().filter(|c| c.is_unresolved(how)).map(|c| c.ours.location().to_string()).collect();
        files.sort(); files.dedup();
        return Ok(Merged::Conflicts(files));
    }
    let tree = out.tree_merge.tree.write().map_err(|e| e.to_string())?.detach();
    let sig = gix::actor::Signature { name: who.into(), email: "anarchia@localhost".into(), time: gix::date::Time::now_utc() };
    let mut buf = gix::date::parse::TimeBuf::default();
    let s = sig.to_ref(&mut buf);
    let id = r.commit_as(s, s, format!("refs/heads/{branch}").as_str(), message, tree, [ours, their]).map_err(|e| e.to_string())?;
    Ok(Merged::Commit(id.to_string()))
}

/// The all-zero id: a deleted branch.
pub const ZERO: &str = "0000000000000000000000000000000000000000";
/// Remove `refs/<name>` (e.g. "heads/old").
pub fn delete_branch(r: &Repo, name: &str) -> Result<(), String> {
    let rf = r.find_reference(format!("refs/{name}").as_str()).map_err(|e| e.to_string())?;
    rf.delete().map_err(|e| e.to_string())
}
/// Conflict branches kept from pushes that clashed: (who's prefix / branch, commit).
pub fn conflicts(r: &Repo) -> Vec<(String, String)> {
    let mut v = vec![];
    let Ok(refs) = r.references() else { return v };
    let Ok(all) = refs.prefixed("refs/anarchia/conflicts/") else { return v };
    for mut rf in all.flatten() {
        let name = rf.name().as_bstr().to_string().trim_start_matches("refs/anarchia/conflicts/").to_string();
        if let Ok(id) = rf.peel_to_id() { v.push((name, id.to_string())); }
    }
    v
}
/// Size of the copy on disk (bytes).
pub fn size_on_disk(dir: &std::path::Path) -> u64 {
    fn walk(d: &std::path::Path) -> u64 { std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| { let p = e.path(); if p.is_dir() { walk(&p) } else { e.metadata().map(|m| m.len()).unwrap_or(0) } }).sum() }
    walk(dir)
}

#[cfg(test)]
mod merge_tests {
    use super::*;
    #[test]
    fn merges_like_git() {
        let dir = tempfile::tempdir().unwrap();
        let r = open_or_init(&dir.path().join("t.git")).unwrap();
        let base = commit_file(&r, "main", "a.txt", b"one\ntwo\nthree\n", "base", "Ann").unwrap();
        // Already in.
        set_branch(&r, "heads/old", &base).unwrap();
        assert_eq!(merge_into(&r, "main", &base, "m", "Ann").unwrap(), Merged::AlreadyIn);
        // Fast-forward: main hasn't moved since the other branch started.
        let ahead = commit_file(&r, "old", "b.txt", b"new file\n", "add b", "Ben").unwrap();
        assert_eq!(merge_into(&r, "main", &ahead, "m", "Ann").unwrap(), Merged::FastForward(ahead.clone()));
        // Both moved, different files: a merge commit with both changes.
        set_branch(&r, "heads/side", &ahead).unwrap();
        commit_file(&r, "main", "a.txt", b"one\nTWO\nthree\n", "main edits a", "Ann").unwrap();
        let side = commit_file(&r, "side", "c.txt", b"side file\n", "side adds c", "Ben").unwrap();
        let Merged::Commit(m) = merge_into(&r, "main", &side, "merge side", "Ann").unwrap() else { panic!("expected a merge commit") };
        assert_eq!(file(&r, &m, "a.txt").unwrap(), b"one\nTWO\nthree\n");
        assert_eq!(file(&r, &m, "c.txt").unwrap(), b"side file\n");
        assert_eq!(log(&r, &m, 1)[0].parents.len(), 2);
        // Same lines changed on both sides: conflicts, nothing written.
        set_branch(&r, "heads/clash", &m).unwrap();
        let before = commit_file(&r, "main", "a.txt", b"one\nMAIN\nthree\n", "main again", "Ann").unwrap();
        let clash = commit_file(&r, "clash", "a.txt", b"one\nCLASH\nthree\n", "clash", "Ben").unwrap();
        assert_eq!(merge_into(&r, "main", &clash, "m", "Ann").unwrap(), Merged::Conflicts(vec!["a.txt".into()]));
        assert_eq!(branches(&r).iter().find(|b| b.0 == "main").unwrap().1, before, "main unchanged");
    }
}
