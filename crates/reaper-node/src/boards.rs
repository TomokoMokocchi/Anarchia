//! Comment boards (Google Drive): a community host's notices are spread over several small files.
//!
//! Members leave "I'm here" and new-thread notices as comments on the host's files. One file with
//! every member's comment on it gets slow for Google and for everyone reading it, so the host
//! keeps `BOARDS_START` (10) commentable "board" files in the server's own folder, each linking to
//! the next, and lists them in the (signed) bulletin. When a board gets crowded (`GROW_AT` kept
//! notices on it), the host doubles the number of boards, up to `BOARDS_MAX`. That board stays
//! crowded, so the next doubling waits until one of the NEW boards is crowded too.
//!
//! Members comment on the emptiest board they can use (they compare a few at random); for a
//! host without boards (an older app, or not Google Drive) they use the bulletin as before.
//! Dropbox and the others have no comments, so none of this applies there.
use crate::node::{Inner, Node};
use reaper_core::mailbox::Endpoint;
use reaper_core::server::{ServerId, BOARDS_MAX, BOARDS_START};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A board with this many kept notices is crowded: the host makes more.
pub(crate) const GROW_AT: usize = 100;
/// Members avoid a board with this many comments (unless every board they can use has as many).
const FULL_AT: usize = 200;
/// How many boards a member compares before commenting.
const SAMPLE: usize = 3;
/// A board's comment count is asked again after this long.
const COUNT_FOR_SECS: u64 = 600;
/// How many boards a member asks Google's picker for at once.
pub(crate) const GRANT_BOARDS: usize = 5;

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn boards_key(id: &ServerId) -> String { format!("boards:{}", hex(id)) }
fn target_key(id: &ServerId) -> String { format!("boards_target:{}", hex(id)) }
/// How many boards there were when the host last made more.
fn grown_key(id: &ServerId) -> String { format!("boards_grown:{}", hex(id)) }
fn known_key(id: &ServerId) -> String { format!("hboards:{}", hex(id)) }
/// The server's folder on Google Drive (hex, like every name there).
pub(crate) fn folder_of(id: &ServerId) -> String { hex(id) }

/// What a board file says: which server, which board, and where the next one is.
fn board_text(id: &ServerId, i: usize, next: Option<&Endpoint>) -> Vec<u8> {
    let next = next.map_or(String::new(), |e| format!("{}:{}", e.provider, e.locator));
    format!("anarchia comment board {i} of server {}\nnext: {next}\n", hex(id)).into_bytes()
}

/// Members: how many comments a board had when last counted (locator -> (count, when)).
static COUNTS: Mutex<Option<HashMap<String, (usize, u64)>>> = Mutex::new(None);

/// One at a time: two rounds making the same boards would make them twice.
static MAKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Inner {
    fn board_name(&self, id: &ServerId, i: usize) -> String {
        let h = blake3::keyed_hash(&self.st().identity_secret, &[b"reaper/comment-board/".as_slice(), id, &(i as u32).to_le_bytes()].concat());
        h.to_hex()[..32].to_string()
    }
    /// Host: my boards for server `id`, in order: (file name, link).
    pub(crate) fn host_boards(&self, id: &ServerId) -> Vec<(String, Endpoint)> { self.st().ext7.get(&boards_key(id)).unwrap_or_default() }
    /// Does my cloud take comments (Google Drive; "mem" in tests) AND is the master comment switch on?
    fn commentable_cloud(&self) -> bool { self.comments_allowed() && self.store.read().unwrap().as_ref().map_or(false, |s| s.provider() == "gdrive" || s.provider() == "mem") }

    /// Host: make sure server `id` has as many boards as it should (10 at first). New ones are
    /// shared for comments, and the one before each gets its link. True if any were made.
    pub(crate) async fn ensure_boards(self: &Arc<Self>, id: ServerId) -> bool {
        if !self.commentable_cloud() { return false; }
        let Some(store) = self.store.read().unwrap().clone() else { return false };
        // (Communities, and anarchy servers: members' "joined" / "new channel" notices go there.)
        let is_host_community = { let st = self.st(); st.servers.iter().any(|s| s.file.id() == id && !s.left && (s.file.is_community() || s.file.is_anarchy()) && s.file.meta.owner == self.identity.public()) };
        if !is_host_community { return false; }
        let target = self.st().ext7.get::<usize>(&target_key(&id)).unwrap_or(BOARDS_START).clamp(BOARDS_START, BOARDS_MAX);
        if self.host_boards(&id).len() >= target { return false; }
        let _one = MAKING.lock().await;
        let mut boards = self.host_boards(&id);
        let mut made = false;
        let folder = folder_of(&id);
        while boards.len() < target {
            let i = boards.len();
            let name = self.board_name(&id, i);
            if store.put_text_in(&folder, &name, &board_text(&id, i, None)).await.is_err() { break; }
            let Ok(ep) = store.share_commentable(&name).await else { break };
            // The one before now points here.
            if let Some((prev, _)) = boards.last() { let _ = store.put_text_in(&folder, prev, &board_text(&id, i - 1, Some(&ep))).await; }
            boards.push((name, ep));
            made = true;
            // (Saved as it goes: a failure halfway keeps what's there.)
            self.st().ext7.set(&boards_key(&id), &boards);
            self.save();
        }
        made
    }
    /// Host: these boards (file names) are crowded. Twice as many boards (up to the maximum), then a
    /// new bulletin, unless more were already made for them.
    pub(crate) async fn grow_boards(self: &Arc<Self>, id: ServerId, crowded: Vec<String>) {
        let boards = self.host_boards(&id);
        let have = boards.len();
        if have >= BOARDS_MAX { return; }
        let target = (have * 2).clamp(BOARDS_START, BOARDS_MAX);
        {
            let mut st = self.st();
            let grown = st.ext7.get::<usize>(&grown_key(&id)).unwrap_or(0);
            if !boards.iter().skip(grown).any(|b| crowded.contains(&b.0)) { return; }
            st.ext7.set(&grown_key(&id), &have);
            st.ext7.set(&target_key(&id), &target);
        }
        self.save();
        tracing::info!("comment boards for a server are getting full: {have} -> {target}");
        if self.ensure_boards(id).await { let _ = self.publish_bulletin(id).await; }
    }

    /// Member: the boards the host's bulletin lists.
    pub(crate) fn known_boards(&self, id: &ServerId) -> Vec<Endpoint> { self.st().ext7.get(&known_key(id)).unwrap_or_default() }
    pub(crate) fn set_known_boards(&self, id: ServerId, boards: Vec<Endpoint>) {
        let changed = { let mut st = self.st(); if st.ext7.get::<Vec<Endpoint>>(&known_key(&id)).as_ref() != Some(&boards) { st.ext7.set(&known_key(&id), &boards); true } else { false } };
        if changed { self.save(); }
    }
    /// May my app use this file of someone else's (picked in Google's picker, or full Drive access)?
    pub(crate) fn may_use_file(&self, ep: &Endpoint) -> bool {
        let st = self.st();
        st.ext6.drive_notices.unwrap_or(false) || st.ext7.get::<Vec<String>>("picked_files").unwrap_or_default().iter().any(|x| *x == ep.locator)
    }
    /// Member: the boards I can comment on / read.
    pub(crate) fn usable_boards(&self, id: &ServerId) -> Vec<Endpoint> { self.known_boards(id).into_iter().filter(|b| self.may_use_file(b)).collect() }

    /// Member: the best board to comment on (the emptiest of a few, at random), or None (the host
    /// has none, or I can't use any): then the bulletin.
    pub(crate) async fn pick_board(self: &Arc<Self>, id: ServerId) -> Option<Endpoint> {
        use rand::seq::SliceRandom;
        let mut usable = self.usable_boards(&id);
        if usable.is_empty() { return None; }
        let store = self.store.read().unwrap().clone()?;
        usable.shuffle(&mut rand::rngs::OsRng);
        let t = crate::node::now();
        let mut best: Option<(usize, Endpoint)> = None;
        for ep in usable.into_iter().take(SAMPLE) {
            let cached = COUNTS.lock().unwrap().as_ref().and_then(|m| m.get(&ep.locator).copied()).filter(|(_, at)| t.saturating_sub(*at) < COUNT_FOR_SECS).map(|x| x.0);
            let n = match cached {
                Some(n) => n,
                None => match store.comments_on(&ep, None).await {
                    Ok(l) => { let n = l.len(); COUNTS.lock().unwrap().get_or_insert_with(HashMap::new).insert(ep.locator.clone(), (n, t)); n }
                    Err(_) => FULL_AT, // couldn't tell: only if nothing better
                },
            };
            if best.as_ref().map_or(true, |(b, _)| n < *b) { best = Some((n, ep)); }
            if best.as_ref().map_or(false, |(b, _)| *b == 0) { break; }
        }
        let (n, ep) = best?;
        // This one now has one more.
        COUNTS.lock().unwrap().get_or_insert_with(HashMap::new).insert(ep.locator.clone(), (n + 1, t));
        Some(ep)
    }
}

impl Node {
    /// Google's picker: the host's files my app should be given access to for server `id` (the
    /// bulletin, and a few of its comment boards if I can't use any yet). Empty = nothing to ask.
    pub fn notice_files(&self, id: ServerId) -> Vec<String> {
        let i = &self.inner;
        let (bulletin, gdrive, mine, all, granted) = {
            let st = i.st();
            let gdrive = st.cloud.as_ref().map_or(false, |c| c.provider == "gdrive");
            let mine = st.servers.iter().find(|s| s.file.id() == id && !s.left).map(|s| s.file.meta.owner == i.identity.public());
            let b = st.ext.server_keys.get(&id).and_then(|k| k.bulletin.as_ref().map(|b| b.0.clone())).filter(|e| e.provider == "gdrive");
            (b, gdrive, mine, st.ext6.drive_notices.unwrap_or(false), st.ext6.notice_ok.contains(&id))
        };
        if !gdrive || all || mine != Some(false) { return vec![]; }
        let mut v = vec![];
        if let Some(b) = bulletin { if !self.picked(&b.locator) && !granted { v.push(b.locator); } }
        let boards = i.known_boards(&id);
        if !boards.iter().any(|b| self.picked(&b.locator)) {
            use rand::seq::SliceRandom;
            let mut b: Vec<String> = boards.into_iter().filter(|b| b.provider == "gdrive").map(|b| b.locator).collect();
            b.shuffle(&mut rand::rngs::OsRng);
            v.extend(b.into_iter().take(GRANT_BOARDS));
        }
        v
    }
    /// Host: how many comment boards server `id` has (0 = none, e.g. not Google Drive).
    pub fn comment_boards(&self, id: ServerId) -> usize { self.inner.host_boards(&id).len() }
    /// Member: the host's comment boards for server `id` (from its bulletin).
    pub fn known_comment_boards(&self, id: ServerId) -> Vec<Endpoint> { self.inner.known_boards(&id) }
}
