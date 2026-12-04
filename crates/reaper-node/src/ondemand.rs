//! On-demand (ephemeral) downloads. With it on, a file that auto-downloads while you're viewing a
//! conversation is kept only while that conversation is open and for a short grace period after you
//! leave it — then it's swept off disk (it can always be fetched again). A file open in the
//! browser/player is never swept while open. Explicit "Download" fetches are permanent and never
//! tagged. Nothing here is synced to other devices: it's a pure local storage saver.
//!
//! The UI drives it: it tells the node which conversation is open (`note_open_conversation`), which
//! files are open in a player (`set_media_open`), and tags an auto-download as ephemeral
//! (`note_ephemeral`, done in-engine for DM auto-downloads). The 60s maintenance sweep evicts.
use crate::node::{now, Event, Inner, Node};
use crate::state::FileState;
use reaper_core::identity::PublicId;
use reaper_core::server::{ChannelId, ServerId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Keep an on-demand file this long after its conversation stops being the open one.
pub(crate) const KEEP_AFTER_LEAVE_SECS: u64 = 300;

fn hexs(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

type Ephemeral = HashMap<[u8; 16], (String, u64)>;

/// Should an on-demand file be deleted now? True = evict. Kept while open in a player, while its
/// conversation is the open one, and until the grace window after it was last open has passed. Pure
/// so the deletion rule is unit-tested without any disk or node setup.
pub(crate) fn evict_decision(open: Option<&str>, seen: &HashMap<String, u64>, media_open: bool, conv: &str, marked: u64, now: u64) -> bool {
    if media_open { return false; }
    if open == Some(conv) { return false; }
    let last = seen.get(conv).copied().unwrap_or(marked);
    now.saturating_sub(last) > KEEP_AFTER_LEAVE_SECS
}

impl Node {
    /// Is on-demand (ephemeral) downloading on?
    pub fn on_demand(&self) -> bool { self.inner.on_demand() }
    /// Turn on-demand on or off. Turning it off stops tagging and forgets the ephemeral set, so
    /// everything already on disk simply stays (it's no longer tracked for eviction).
    pub fn set_on_demand(&self, on: bool) {
        {
            let mut st = self.inner.st();
            st.ext7.set("on_demand_v1", &on);
            if !on { st.ext7.set("ephemeral_atts", &Ephemeral::new()); }
        }
        self.inner.save();
    }

    /// conv_key for a DM (the desktop passes these to `note_open_conversation`).
    pub fn dm_conv_key(id: PublicId) -> String { format!("dm:{}", hexs(&id.0)) }
    /// conv_key for a server channel.
    pub fn server_conv_key(sid: ServerId, ch: ChannelId) -> String { format!("srv:{}/{}", hexs(&sid), hexs(&ch)) }

    /// The UI moved to a conversation (None = none open, e.g. the home screen). The one you left
    /// starts its grace countdown from now.
    pub fn note_open_conversation(&self, conv: Option<String>) {
        let i = &self.inner;
        let t = now();
        let prev = { let mut g = i.open_conv.lock().unwrap(); std::mem::replace(&mut *g, conv.clone()) };
        let mut seen = i.conv_seen.lock().unwrap();
        if let Some(p) = prev { seen.insert(p, t); }
        if let Some(c) = conv { seen.insert(c, t); }
        if seen.len() > 512 { let cut = t.saturating_sub(KEEP_AFTER_LEAVE_SECS * 4); seen.retain(|_, v| *v >= cut); }
    }
    /// A file is (true) or is no longer (false) open in the browser/player. Never swept while open.
    pub fn set_media_open(&self, att: [u8; 16], open: bool) {
        let mut g = self.inner.media_open.lock().unwrap();
        if open { g.insert(att); } else { g.remove(&att); }
    }
    /// Replace the whole set of attachments open in a player/browser right now (the UI calls this each
    /// frame with its open players, so closed ones stop being protected).
    pub fn set_open_media(&self, atts: Vec<[u8; 16]>) {
        *self.inner.media_open.lock().unwrap() = atts.into_iter().collect();
    }
    /// Tag an auto-download as ephemeral for conversation `conv` (no-op unless on-demand is on). The
    /// desktop calls this after an automatic server-channel download; DM auto-downloads are tagged in
    /// the engine.
    pub fn note_ephemeral(&self, att: [u8; 16], conv: String) { self.inner.note_ephemeral(att, conv); }
}

impl Inner {
    pub(crate) fn on_demand(&self) -> bool { self.st().ext7.get::<bool>("on_demand_v1").unwrap_or(false) }

    /// Record that `att` was auto-downloaded while `conv` was open. Persisted (ext7) so a restart can
    /// still sweep it.
    pub(crate) fn note_ephemeral(self: &Arc<Self>, att: [u8; 16], conv: String) {
        if !self.on_demand() { return; }
        {
            let mut st = self.st();
            let mut m: Ephemeral = st.ext7.get("ephemeral_atts").unwrap_or_default();
            m.insert(att, (conv, now()));
            st.ext7.set("ephemeral_atts", &m);
        }
        self.save();
    }

    /// Where an attachment is on disk (server download, or a DM attachment), with which DM contact it
    /// belongs to (for resetting its state on eviction).
    fn ephemeral_path(&self, att: &[u8; 16]) -> Option<(PathBuf, Option<PublicId>)> {
        let st = self.st();
        if let Some(p) = st.ext6.got_atts.get(att) { return Some((p.clone(), None)); }
        for m in st.messages.iter() {
            for a in m.attachments.iter() {
                if &a.offer.id == att {
                    if let Some(p) = a.path.clone().filter(|p| p.exists()) { return Some((p, Some(m.contact))); }
                }
            }
        }
        None
    }

    /// Evict on-demand files whose conversation has been closed past the grace period and that aren't
    /// open in a player. Keeps the open conversation's files and anything explicitly downloaded.
    pub(crate) fn sweep_ephemeral(self: &Arc<Self>) {
        if !self.on_demand() { return; }
        let t = now();
        let m: Ephemeral = self.st().ext7.get("ephemeral_atts").unwrap_or_default();
        if m.is_empty() { return; }
        let open = self.open_conv.lock().unwrap().clone();
        let seen = self.conv_seen.lock().unwrap().clone();
        let media = self.media_open.lock().unwrap().clone();
        let mut evict: Vec<([u8; 16], PathBuf, Option<PublicId>)> = vec![];
        let mut drop_tag: Vec<[u8; 16]> = vec![]; // no longer on disk: just forget the tag
        for (att, (conv, marked)) in m.iter() {
            if !evict_decision(open.as_deref(), &seen, media.contains(att), conv, *marked, t) { continue; }
            match self.ephemeral_path(att) {
                Some((path, contact)) => evict.push((*att, path, contact)),
                None => drop_tag.push(*att),
            }
        }
        if evict.is_empty() && drop_tag.is_empty() { return; }
        // Delete off disk first (outside the state lock).
        for (_, path, _) in &evict { let _ = std::fs::remove_file(path); }
        let mut dm_changed: Vec<(PublicId, [u8; 16])> = vec![];
        let mut server_touched = false;
        {
            let mut st = self.st();
            let mut tags: Ephemeral = st.ext7.get("ephemeral_atts").unwrap_or_default();
            for att in &drop_tag { tags.remove(att); }
            for (att, _, contact) in &evict {
                tags.remove(att);
                match contact {
                    // A DM attachment: mark it fetchable again (like sweep_files does for Done -> Remote).
                    Some(cid) => {
                        if let Some(m) = st.messages.iter_mut().find(|m| m.contact == *cid && m.attachments.iter().any(|a| &a.offer.id == att)) {
                            if let Some(a) = m.attachments.iter_mut().find(|a| &a.offer.id == att) { a.state = FileState::Remote; a.path = None; a.cached = false; }
                        }
                        dm_changed.push((*cid, *att));
                    }
                    // A server download: drop the cached path so it re-fetches on demand next time.
                    None => { st.ext6.got_atts.remove(att); server_touched = true; }
                }
            }
            st.ext7.set("ephemeral_atts", &tags);
        }
        self.save();
        for (c, a) in dm_changed { self.emit(Event::File(c, a)); }
        if server_touched { self.emit(Event::Transfer); }
    }
}

#[cfg(test)]
mod tests {
    use super::{evict_decision, KEEP_AFTER_LEAVE_SECS};
    use std::collections::HashMap;

    const G: u64 = KEEP_AFTER_LEAVE_SECS;

    #[test]
    fn open_conversation_is_never_evicted() {
        let seen = HashMap::new();
        // Even if marked long ago, the conversation that's open now keeps its files.
        assert!(!evict_decision(Some("dm:aa"), &seen, false, "dm:aa", 0, 10_000));
    }

    #[test]
    fn open_in_player_is_never_evicted() {
        let seen = HashMap::new();
        // Left long ago, but open in the player -> keep.
        assert!(!evict_decision(Some("dm:bb"), &seen, true, "dm:aa", 0, 10_000));
    }

    #[test]
    fn kept_within_grace_then_evicted_after() {
        let mut seen = HashMap::new();
        seen.insert("dm:aa".to_string(), 1_000u64);
        // Within the grace window after leaving: keep.
        assert!(!evict_decision(Some("dm:bb"), &seen, false, "dm:aa", 0, 1_000 + G));
        // Past it: evict.
        assert!(evict_decision(Some("dm:bb"), &seen, false, "dm:aa", 0, 1_000 + G + 1));
    }

    #[test]
    fn falls_back_to_marked_time_when_conversation_never_opened_this_run() {
        let seen = HashMap::new(); // never recorded as opened (e.g. after a restart)
        // Marked recently: keep.
        assert!(!evict_decision(None, &seen, false, "dm:aa", 5_000, 5_000 + G));
        // Marked long ago: evict.
        assert!(evict_decision(None, &seen, false, "dm:aa", 5_000, 5_000 + G + 1));
    }

    #[test]
    fn nothing_open_evicts_a_stale_file() {
        let seen = HashMap::new();
        assert!(evict_decision(None, &seen, false, "srv:aa/bb", 0, 10_000));
    }
}
