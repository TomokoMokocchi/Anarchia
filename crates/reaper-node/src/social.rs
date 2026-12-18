//! Media: short posts (a picture or a video of up to a minute) that spread from app to app until
//! everyone has them. No server: every device keeps the recent posts and hands them on.
//!
//! Each device regularly asks some of the people it knows (friends, and members of its servers)
//! "what's new since I last asked?" and takes the posts and comments it doesn't have. They are asked
//! by others in turn, so a post reaches everybody who is connected through any chain of people.
//! It is only ever asking, never being sent to: nobody can push anything at me, and I ask only people
//! I know. What others serve is checked here before it's kept: signature, a proof of work (so
//! flooding costs something), sizes, and limits per author and per person asked.
//!
//! Posts are signed, either with my identity (then my name is shown) or with a key made up for that
//! one post. The second kind carries nothing about me, and two of them can't be linked. Since
//! everyone hands on everybody's posts, the person I'm directly connected to can't be sure mine isn't
//! one I'm passing on; a random wait before it goes out blurs the time too.
//!
//! Nobody has to take part. Media is off until it's switched on: an app with it off asks for nothing,
//! keeps nothing and answers nobody. Passing on what OTHERS post is a choice of its own
//! (`SocialCfg::share`): without it this device hands out only what its user posted by name, and
//! never fetches anything for somebody else.
//!
//! A heart is signed with a key only its giver can work out, a different one for every post: it counts
//! once per person and can be taken back, but says nothing about who gave it.
//!
//! Catching up: whoever comes online asks the people they know for everything new since last time, and
//! says "I'm here" (`Msg::Here`), so those ask back at once. The same goes to people who answered
//! lately whenever there's something new here. Nobody has to be connected for anything else.
//!
//! Everything is counted against a daily data allowance, both directions together.
use crate::node::{now, Conn, Event, Inner, Kind, Node, NodeError, DIAL_TIMEOUT};
use crate::transport::read_wire;
use chacha20poly1305::{aead::{Aead, KeyInit}, XChaCha20Poly1305, XNonce};
use rand::{seq::SliceRandom, Rng, RngCore};
use reaper_core::identity::{clip_name, Identity, PublicId};
use reaper_core::protocol::Wire;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::timeout;

pub type PostId = [u8; 16];
type Hash = [u8; 32];

pub const MAX_POST_TEXT: usize = 500;
pub const MAX_COMMENT: usize = 300;
pub const MAX_SECS: u16 = 60;
pub const MAX_VIDEO: usize = 20 * 1024 * 1024;
pub const MAX_PICTURE: usize = 1536 * 1024;
pub const MAX_THUMB: usize = 24 * 1024;
/// Posts (and their comments) are kept and handed on this long.
pub const KEEP_SECS: u64 = 30 * 86_400;
const MAX_ITEM: usize = 40 * 1024;
const MAX_POSTS: usize = 2000;
const MAX_OTHERS: usize = 12_000;
const MAX_COMMENTS_PER_POST: usize = 500;
const MAX_HEARTS: usize = 20_000;
const MAX_HEARTS_PER_POST: usize = 2000;
/// Per key and day.
const POSTS_A_DAY: usize = 20;
const COMMENTS_A_DAY: usize = 200;
/// New posts and comments without a name taken from one person in a day (their keys say nothing).
const NAMELESS_PER_PEER: usize = 1000;
const HEARTS_PER_PEER: usize = 20_000;
/// Leading zero bits of the proof of work.
const WORK: u32 = if cfg!(debug_assertions) { 10 } else { 21 };
const CHUNK: usize = 128 * 1024;
/// One request for a file brings at most this much.
const PER_ASK: usize = 2 * 1024 * 1024;
const MAX_SERVING: usize = 12;
const PEERS_PER_ROUND: usize = 8;
/// Devices asked at the same time.
const MAX_ASKING: usize = 24;
/// Comments and hearts that came before their post.
const MAX_EARLY: usize = 5000;
/// A request for a file nobody nearby has travels at most this many people.
const MAX_HOPS: u8 = 6;
const PHONE: bool = cfg!(any(target_os = "android", target_os = "ios"));

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum MediaKind { Picture, Mp4, Webm }
impl MediaKind {
    pub fn is_video(self) -> bool { self != MediaKind::Picture }
    fn ext(self) -> &'static str { match self { MediaKind::Picture => "jpg", MediaKind::Mp4 => "mp4", MediaKind::Webm => "webm" } }
    fn fits(self, b: &[u8]) -> bool {
        match self {
            MediaKind::Picture => b.starts_with(&[0xff, 0xd8]),
            MediaKind::Mp4 => b.get(4..8) == Some(b"ftyp"),
            MediaKind::Webm => b.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        }
    }
}
/// The picture or video of a post. The file itself travels separately; `thumb` (a small JPEG) comes along.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct MediaInfo { pub hash: [u8; 32], pub size: u32, pub kind: MediaKind, pub w: u16, pub h: u16, pub secs: u16, pub thumb: Vec<u8> }

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
enum What {
    Post { text: String, media: MediaInfo },
    Comment { post: PostId, text: String },
    /// Taken back by whoever wrote it (signed with the same key).
    Delete { id: PostId },
    Heart { post: PostId },
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
struct Body { key: PublicId, name: Option<String>, at: u64, salt: [u8; 8], what: What }
impl Body {
    fn is_post(&self) -> bool { matches!(self.what, What::Post { .. }) }
    fn is_heart(&self) -> bool { matches!(self.what, What::Heart { .. }) }
    /// What it's trimmed and counted with.
    fn sort(&self) -> u8 { match self.what { What::Post { .. } => 0, What::Heart { .. } => 2, _ => 1 } }
}
#[derive(Serialize, Deserialize)]
struct Signed { body: Vec<u8>, sig: Vec<u8>, nonce: u64 }

/// Inside `Wire::Social`. The side that opened the stream asks, the other one answers.
#[derive(Serialize, Deserialize)]
enum Msg {
    /// What's new after `seq` of your list `epoch`?
    Since { epoch: u64, seq: u64 },
    News { epoch: u64, seq: u64, ids: Vec<PostId> },
    Get(Vec<PostId>),
    Items(Vec<Vec<u8>>),
    File { hash: Hash, from: u32, hops: u8 },
    Part(Vec<u8>),
    /// I don't have it (`soon`: but I'm getting it).
    NoFile { soon: bool },
    /// I'm online at these addresses and have something you haven't heard about: ask me. (Only ever
    /// makes them ask an address they know already.) Answered with an empty one.
    Here(Vec<String>),
}

pub fn unix_now() -> u64 { now() }
fn body_hash(body: &[u8]) -> Hash { *blake3::Hasher::new_derive_key("anarchia media post v1").update(body).finalize().as_bytes() }
fn zeros(h: &Hash, nonce: u64) -> u32 {
    let mut b = [0u8; 40];
    b[..32].copy_from_slice(h); b[32..].copy_from_slice(&nonce.to_le_bytes());
    u64::from_be_bytes(blake3::hash(&b).as_bytes()[..8].try_into().unwrap()).leading_zeros()
}
fn id_of(h: &Hash) -> PostId { h[..16].try_into().unwrap() }
/// Sign and do the work (takes a moment).
fn sign(body: &Body, key: &Identity) -> (PostId, Vec<u8>) {
    let b = postcard::to_allocvec(body).unwrap();
    let h = body_hash(&b);
    let nonce = (0u64..).find(|n| zeros(&h, *n) >= WORK).unwrap();
    (id_of(&h), postcard::to_allocvec(&Signed { sig: key.sign(&h), body: b, nonce }).unwrap())
}
/// The key for my heart on a post: always the same one for me, and nothing anyone else can link to me.
fn heart_key(secret: &[u8; 32], post: &PostId) -> Identity {
    Identity::from_secret_bytes(blake3::derive_key("anarchia media heart v1", &[&secret[..], post].concat()))
}
fn clean(s: &str, max: usize) -> String {
    let t: String = s.chars().filter(|c| !c.is_control() || *c == '\n').filter(|c| !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(max).collect();
    t.trim().to_string()
}
/// Is this item well-formed, signed and worked for?
fn open(raw: &[u8]) -> Option<(PostId, Body)> {
    if raw.len() > MAX_ITEM { return None; }
    let (s, rest) = postcard::take_from_bytes::<Signed>(raw).ok()?;
    if !rest.is_empty() { return None; }
    let h = body_hash(&s.body);
    if zeros(&h, s.nonce) < WORK { return None; }
    let (b, rest) = postcard::take_from_bytes::<Body>(&s.body).ok()?;
    if !rest.is_empty() || b.key.verify(&h, &s.sig).is_err() { return None; }
    if b.name.as_ref().map_or(false, |n| n.is_empty() || n.contains('\n') || *n != clip_name(&clean(n, 64))) { return None; }
    let ok = match &b.what {
        What::Post { text, media: m } => *text == clean(text, MAX_POST_TEXT) && m.w > 0 && m.h > 0 && m.w <= 8192 && m.h <= 8192 && m.secs <= MAX_SECS
            && m.size > 0 && m.size as usize <= (if m.kind.is_video() { MAX_VIDEO } else { MAX_PICTURE }) && m.thumb.len() <= MAX_THUMB && (m.thumb.is_empty() || m.thumb.starts_with(&[0xff, 0xd8])),
        What::Comment { text, .. } => !text.is_empty() && *text == clean(text, MAX_COMMENT),
        What::Delete { .. } => true,
        What::Heart { .. } => b.name.is_none(),
    };
    ok.then(|| (id_of(&h), b))
}

/// This device's choices for Media.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct SocialCfg {
    pub on: bool,
    /// Hand on what other people post. Off: only my own posts, made by name, leave this device.
    pub share: bool,
    /// No "Media" in the sidebar.
    pub hide_tab: bool,
    /// Data allowance per day, both directions together (MB).
    pub daily_mb: u32,
    /// Room for pictures and videos on this device (MB).
    pub disk_mb: u32,
}
impl Default for SocialCfg {
    fn default() -> Self { let (daily_mb, disk_mb) = if PHONE { (150, 300) } else { (500, 1000) }; SocialCfg { on: false, share: false, hide_tab: false, daily_mb, disk_mb } }
}

#[derive(Clone, Serialize, Deserialize)]
struct Item {
    raw: Vec<u8>,
    /// Not handed on before this (my own nameless ones wait a little).
    hold: u64,
    /// The key I made for it, if it's a nameless one of mine.
    secret: Option<[u8; 32]>,
    #[serde(skip, default = "no_body")]
    body: Arc<Body>,
    /// Place in my list (0 = not in it yet).
    #[serde(skip)]
    seq: u64,
    /// Who gave it to me (best person to ask for the file).
    #[serde(skip)]
    from: Option<String>,
}
fn no_body() -> Arc<Body> { Arc::new(Body { key: PublicId([0; 32]), name: None, at: 0, salt: [0; 8], what: What::Delete { id: [0; 16] } }) }

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    cfg: SocialCfg,
    items: Vec<Item>,
    hidden: HashSet<PostId>,
    hidden_authors: HashMap<PublicId, String>,
    seen: HashSet<PostId>,
    day: u64,
    used: u64,
}
#[derive(Default)]
struct Store {
    s: Saved,
    items: HashMap<PostId, Item>,
    /// Deleted item -> the keys that asked for it.
    gone: HashMap<PostId, Vec<PublicId>>,
    comments: HashMap<PostId, Vec<PostId>>,
    /// Post -> who (the key made for it) -> the heart.
    hearts: HashMap<PostId, HashMap<PublicId, PostId>>,
    /// What came before the post it belongs to: post -> (id, item, who from).
    early: HashMap<PostId, Vec<(PostId, Body, Vec<u8>, String)>>,
    epoch: u64,
    seq: u64,
    /// Place of the newest post or comment in my list (hearts aren't worth telling people about).
    news: u64,
    dirty: bool,
}

#[derive(Clone)]
struct Peer { key: String, onions: Vec<String>, known: bool, friend: bool }
/// How getting a file is going.
#[derive(Clone, Debug, PartialEq)]
pub enum Fetch { Asking, Getting { have: u32 }, Failed(String) }

#[derive(Default)]
pub(crate) struct Social {
    st: Mutex<Store>,
    version: AtomicU64,
    serving: AtomicUsize,
    /// Files being written whose post isn't there yet.
    posting: AtomicUsize,
    ahead: AtomicBool,
    watching: AtomicBool,
    /// Devices being asked right now (true = they said there's more meanwhile: ask again).
    asking: Mutex<HashMap<String, bool>>,
    /// Who was there at the last look.
    there: Mutex<HashSet<String>>,
    /// How far my list was when I last told each device about it.
    told: Mutex<HashMap<String, u64>>,
    telling: AtomicBool,
    /// Devices that answered, and when.
    answered: Mutex<HashMap<String, u64>>,
    /// Where I am in each device's list: (epoch, seq).
    cursors: Mutex<HashMap<String, (u64, u64)>>,
    /// People who didn't answer: (times, not before).
    retry: Mutex<HashMap<String, (u32, u64)>>,
    reached: Mutex<HashMap<String, u64>>,
    nameless: Mutex<(u64, HashMap<String, usize>)>,
    fetches: Mutex<HashMap<Hash, Fetch>>,
    /// Files nobody had lately: not looked for again before this.
    missing: Mutex<HashMap<Hash, u64>>,
    last: AtomicU64,
    saved_at: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct PostView {
    pub id: PostId,
    /// None = posted without a name.
    pub author: Option<(PublicId, String)>,
    pub mine: bool, pub text: String, pub at: u64, pub media: MediaInfo, pub comments: usize, pub seen: bool,
    pub hearts: usize,
    /// I gave it one.
    pub hearted: bool,
    /// Mine, and still waiting to go out (until then).
    pub waits: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct CommentView { pub id: PostId, pub author: Option<(PublicId, String)>, pub mine: bool, pub by_poster: bool, pub text: String, pub at: u64 }
#[derive(Clone, Debug, PartialEq)]
pub struct SocialInfo { pub cfg: SocialCfg, pub used_today: u64, pub on_disk: u64, pub people: usize, pub hidden_authors: Vec<(PublicId, String)> }

impl Store {
    fn today(&mut self) -> u64 { let d = now() / 86_400; if self.s.day != d { self.s.day = d; self.s.used = 0; } self.s.used }
    fn left(&mut self) -> u64 { (self.s.cfg.daily_mb as u64 * 1024 * 1024).saturating_sub(self.today()) }
    fn spend(&mut self, n: usize) { self.today(); self.s.used += n as u64; self.dirty = true; }

    /// May this go to someone who asks? Without passing things on, whatever I hand out must be mine, so
    /// only what carries my name anyway (a nameless one would give me away).
    fn serves(&self, me: &PublicId, x: &Item) -> bool { x.seq > 0 && (self.s.cfg.share || x.body.key == *me || (x.body.is_heart() && x.secret.is_some())) }

    /// Check an item against what's here and keep it. Already checked by `open`.
    fn admit(&mut self, id: PostId, body: Body, raw: Vec<u8>, hold: u64, secret: Option<[u8; 32]>, from: Option<String>) -> bool {
        let t = now();
        if self.items.contains_key(&id) || self.s.hidden.contains(&id) || self.s.hidden_authors.contains_key(&body.key) { return false; }
        if body.at > t + 1800 || body.at.saturating_add(KEEP_SECS) < t { return false; }
        if self.gone.get(&id).map_or(false, |k| k.contains(&body.key)) { return false; }
        // (A heart has a key of its own: one per post, counted below.)
        let that_day = if body.is_heart() { 0 } else { self.items.values().filter(|x| x.body.key == body.key && x.body.at / 86_400 == body.at / 86_400 && x.body.is_post() == body.is_post()).count() };
        if that_day >= if body.is_post() { POSTS_A_DAY } else { COMMENTS_A_DAY } { return false; }
        if let (What::Comment { post, .. } | What::Heart { post }, Some(from)) = (&body.what, &from) {
            // Its post may still come (from somebody else).
            if !self.items.contains_key(post) && !self.s.hidden.contains(post) && !self.gone.contains_key(post) {
                let post = *post;
                if self.early.values().map(|v| v.len()).sum::<usize>() < MAX_EARLY && !self.early.get(&post).map_or(false, |v| v.iter().any(|x| x.0 == id)) { self.early.entry(post).or_default().push((id, body, raw, from.clone())); }
                return false;
            }
        }
        match &body.what {
            What::Post { .. } => {}
            What::Comment { post, .. } => {
                if !self.items.get(post).map_or(false, |p| p.body.is_post()) { return false; }
                if self.comments.get(post).map_or(0, |c| c.len()) >= MAX_COMMENTS_PER_POST { return false; }
            }
            What::Heart { post } => {
                if !self.items.get(post).map_or(false, |p| p.body.is_post()) { return false; }
                if self.hearts.get(post).map_or(false, |h| h.len() >= MAX_HEARTS_PER_POST || h.contains_key(&body.key)) { return false; }
            }
            What::Delete { id: target } => {
                if self.items.get(target).map_or(false, |x| x.body.key != body.key) { return false; }
                let target = *target;
                self.remove(&target);
            }
        }
        self.insert(id, Item { raw, hold, secret, body: Arc::new(body), seq: 0, from });
        for (c, b, raw, from) in self.early.remove(&id).unwrap_or_default() { self.admit(c, b, raw, 0, None, Some(from)); }
        self.release();
        if self.items.len() > MAX_POSTS + MAX_OTHERS + MAX_HEARTS { self.trim(); }
        self.dirty = true;
        true
    }
    fn insert(&mut self, id: PostId, it: Item) {
        match &it.body.what {
            What::Comment { post, .. } => self.comments.entry(*post).or_default().push(id),
            What::Delete { id: target } => self.gone.entry(*target).or_default().push(it.body.key),
            What::Heart { post } => { self.hearts.entry(*post).or_default().insert(it.body.key, id); }
            _ => {}
        }
        self.items.insert(id, it);
    }
    fn remove(&mut self, id: &PostId) {
        let Some(it) = self.items.remove(id) else { return };
        self.dirty = true;
        match &it.body.what {
            What::Post { .. } => for c in self.comments.remove(id).unwrap_or_default().into_iter().chain(self.hearts.remove(id).unwrap_or_default().into_values()) { self.items.remove(&c); },
            What::Heart { post } => if let Some(h) = self.hearts.get_mut(post) { if h.get(&it.body.key) == Some(id) { h.remove(&it.body.key); } },
            What::Comment { post, .. } => if let Some(v) = self.comments.get_mut(post) { v.retain(|x| x != id); },
            What::Delete { id: target } => if let Some(v) = self.gone.get_mut(target) { v.retain(|k| *k != it.body.key); if v.is_empty() { self.gone.remove(target); } },
        }
    }
    /// Give what may go out now its place in my list (posts before their comments). True = something did.
    fn release(&mut self) -> bool {
        let t = now();
        let mut due: Vec<(bool, u64, PostId)> = self.items.iter().filter(|(_, x)| x.seq == 0 && x.hold <= t)
            .filter(|(_, x)| match &x.body.what { What::Comment { post, .. } | What::Heart { post } => self.items.get(post).map_or(false, |p| p.hold <= t), _ => true })
            .map(|(id, x)| (!x.body.is_post(), x.body.at, *id)).collect();
        due.sort();
        for (_, _, id) in &due { self.seq += 1; let x = self.items.get_mut(id).unwrap(); x.seq = self.seq; if !x.body.is_heart() { self.news = self.seq; } }
        !due.is_empty()
    }
    fn trim(&mut self) {
        let t = now();
        let old: Vec<PostId> = self.items.iter().filter(|(_, x)| x.body.at + KEEP_SECS < t).map(|(id, _)| *id).collect();
        for id in old { self.remove(&id); }
        for (sort, max) in [(0, MAX_POSTS), (1, MAX_OTHERS), (2, MAX_HEARTS)] {
            let mut v: Vec<(u64, PostId)> = self.items.iter().filter(|(_, x)| x.body.sort() == sort).map(|(id, x)| (x.body.at, *id)).collect();
            if v.len() > max { v.sort(); for (_, id) in &v[..v.len() - max] { self.remove(id); } }
        }
        self.early.retain(|_, v| { v.retain(|x| x.1.at + KEEP_SECS >= t); !v.is_empty() });
        let Store { s, items, .. } = self;
        s.seen.retain(|x| items.contains_key(x));
    }
    fn media_of(&self, hash: &Hash) -> Option<(PostId, MediaInfo)> {
        self.items.iter().find_map(|(id, x)| match &x.body.what { What::Post { media, .. } if media.hash == *hash => Some((*id, media.clone())), _ => None })
    }
}

impl Node {
    /// Goes up whenever the feed, comments, files or settings changed.
    pub fn social_version(&self) -> u64 { self.inner.social.version.load(SeqCst) }
    pub fn social_info(&self) -> SocialInfo {
        let i = &self.inner;
        let on_disk = std::fs::read_dir(i.social_dir()).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
        let t = now();
        let people = i.social.reached.lock().unwrap().values().filter(|at| t.saturating_sub(**at) < 3600).count();
        let mut st = i.social.st.lock().unwrap();
        SocialInfo { used_today: st.today(), on_disk, people, cfg: st.s.cfg.clone(), hidden_authors: st.s.hidden_authors.iter().map(|(k, n)| (*k, n.clone())).collect() }
    }
    pub fn social_cfg(&self) -> SocialCfg { self.inner.social.st.lock().unwrap().s.cfg.clone() }
    /// No Media in the sidebar.
    pub fn social_hidden(&self) -> bool { self.inner.social.st.lock().unwrap().s.cfg.hide_tab }
    /// Tests: an account from before Media's settings were kept in it.
    #[doc(hidden)]
    pub fn forget_account_media_settings(&self) { self.inner.st().ext7.kv.remove(SETTINGS); self.inner.save(); }
    #[doc(hidden)]
    pub fn account_has_media_settings(&self) -> bool { self.inner.st().ext7.kv.contains_key(SETTINGS) }
    pub fn social_on(&self) -> bool { self.inner.social.st.lock().unwrap().s.cfg.on }
    pub fn set_social_cfg(&self, cfg: SocialCfg) {
        { let mut st = self.inner.social.st.lock().unwrap(); if st.s.cfg == cfg { return; }
            // Passing on again: those who asked meanwhile start from the beginning of the list.
            if st.s.cfg.share != cfg.share { st.epoch = rand::random::<u64>() | 1; }
            // Off: other people's posts leave this device. Not passing on: only their files do (they
            // come back when looked at).
            let me = self.inner.identity.public();
            let drop_files = !cfg.share && st.s.cfg.share;
            if !cfg.on { let v: Vec<PostId> = st.items.iter().filter(|(_, x)| x.secret.is_none() && x.body.key != me).map(|(id, _)| *id).collect(); for id in v { st.remove(&id); } st.early.clear(); self.inner.social.cursors.lock().unwrap().clear(); }
            if drop_files { for x in st.items.values().filter(|x| x.secret.is_none() && x.body.key != me) { if let What::Post { media, .. } = &x.body.what { let _ = std::fs::remove_file(self.inner.social_file(media)); } } }
            st.s.cfg = cfg;
            st.dirty = true; }
        self.inner.social_settings_out();
        self.inner.social_sweep();
        self.inner.social_changed();
        self.inner.social_save();
        // (Everyone hears about it again.)
        self.inner.social.told.lock().unwrap().clear();
        self.social_look();
    }
    /// The feed is on screen (it's kept fresher then).
    pub fn set_social_open(&self, on: bool) { if self.inner.social.watching.swap(on, SeqCst) != on && on { self.social_look(); } }
    /// Ask around now instead of at the next turn.
    pub fn social_look(&self) { self.inner.social.last.store(0, SeqCst); let i = self.inner.clone(); self.inner.rt.spawn(async move { i.social_tick(now()).await }); }

    /// Newest first.
    pub fn social_posts(&self) -> Vec<PostView> { self.social_list(usize::MAX, true) }
    /// The newest `max`; without `thumbs` the little pictures are left out (see `social_thumb`).
    pub fn social_list(&self, max: usize, thumbs: bool) -> Vec<PostView> {
        let secret = self.inner.identity.secret_bytes();
        let (me, t) = (self.inner.identity.public(), now());
        let st = self.inner.social.st.lock().unwrap();
        let mut ids: Vec<(std::cmp::Reverse<u64>, PostId)> = st.items.iter().filter(|(_, x)| x.body.is_post()).map(|(id, x)| (std::cmp::Reverse(x.body.at), *id)).collect();
        ids.sort();
        ids.truncate(max);
        ids.iter().filter_map(|(_, id)| st.items.get(id).map(|x| (id, x))).filter_map(|(id, x)| match &x.body.what {
            What::Post { text, media } => Some(PostView {
                id: *id, author: x.body.name.clone().map(|n| (x.body.key, n)), mine: x.secret.is_some() || x.body.key == me, text: text.clone(), at: x.body.at,
                media: MediaInfo { thumb: if thumbs { media.thumb.clone() } else { vec![] }, ..*media },
                hearts: st.hearts.get(id).map_or(0, |h| h.len()), hearted: st.hearts.get(id).map_or(false, |h| h.contains_key(&heart_key(&secret, id).public())),
                comments: st.comments.get(id).map_or(0, |c| c.len()), seen: st.s.seen.contains(id), waits: Some(x.hold).filter(|h| *h > t),
            }),
            _ => None,
        }).collect()
    }
    pub fn social_thumb(&self, post: PostId) -> Option<Vec<u8>> { match &self.inner.social.st.lock().unwrap().items.get(&post)?.body.what { What::Post { media, .. } => Some(media.thumb.clone()), _ => None } }
    /// The file that goes with a post (without its little picture).
    pub fn social_media(&self, post: PostId) -> Option<MediaInfo> { match &self.inner.social.st.lock().unwrap().items.get(&post)?.body.what { What::Post { media, .. } => Some(MediaInfo { thumb: vec![], ..*media }), _ => None } }
    /// Give a post a heart, or take it back. Nobody is told whose it is. Takes a moment (proof of work).
    pub fn social_heart(&self, post: PostId, on: bool) -> Result<(), NodeError> {
        let i = &self.inner;
        if !self.social_on() { return Err(NodeError::other("Media is switched off")); }
        let key = heart_key(&i.identity.secret_bytes(), &post);
        let (old, out) = { let st = i.social.st.lock().unwrap(); let h = st.hearts.get(&post).and_then(|h| h.get(&key.public())).copied(); (h, h.and_then(|h| st.items.get(&h)).map_or(false, |x| x.seq > 0)) };
        if old.is_some() == on { return Ok(()); }
        let t = now();
        let what = match old { None => What::Heart { post }, Some(id) => What::Delete { id } };
        // (One that hasn't gone out yet just disappears.)
        if let (Some(id), false) = (old, out) { i.social.st.lock().unwrap().remove(&id); }
        else {
            let body = Body { key: key.public(), name: None, at: if on { t / 600 * 600 } else { t }, salt: rand::random(), what };
            let wait = if !on { 0 } else if i.fast() { 1 } else { rand::thread_rng().gen_range(10..120) };
            let (id, raw) = sign(&body, &key);
            if !i.social.st.lock().unwrap().admit(id, body, raw, if on { t + wait } else { 0 }, Some(key.secret_bytes()), None) { return Err(NodeError::other("that didn't work (the post may be gone)")); }
        }
        i.social_changed(); i.social_save();
        Ok(())
    }
    pub fn social_comments(&self, post: PostId) -> Vec<CommentView> {
        let me = self.inner.identity.public();
        let st = self.inner.social.st.lock().unwrap();
        let Some(poster) = st.items.get(&post).map(|p| p.body.key) else { return vec![] };
        let mut v: Vec<CommentView> = st.comments.get(&post).into_iter().flatten().filter_map(|id| {
            let x = st.items.get(id)?;
            let What::Comment { text, .. } = &x.body.what else { return None };
            Some(CommentView { id: *id, author: x.body.name.clone().map(|n| (x.body.key, n)), mine: x.secret.is_some() || x.body.key == me, by_poster: x.body.key == poster, text: text.clone(), at: x.body.at })
        }).collect();
        v.sort_by_key(|c| (c.at, c.id));
        v
    }
    pub fn social_seen(&self, post: PostId) { let mut st = self.inner.social.st.lock().unwrap(); if st.items.contains_key(&post) && st.s.seen.insert(post) { st.dirty = true; } }

    /// Post a picture (JPEG) or video. `info.hash` and `size` are filled in here. Takes a moment
    /// (proof of work): call it off the UI thread.
    pub fn social_post(&self, text: &str, mut info: MediaInfo, file: &[u8], nameless: bool) -> Result<PostId, NodeError> {
        let i = &self.inner;
        if !self.social_on() { return Err(NodeError::other("Media is switched off")); }
        if file.len() > if info.kind.is_video() { MAX_VIDEO } else { MAX_PICTURE } { return Err(NodeError::other("that file is too big to post")); }
        if !info.kind.fits(file) { return Err(NodeError::other("that isn't a picture or video Anarchia can post")); }
        info.hash = *blake3::hash(file).as_bytes();
        info.size = file.len() as u32;
        std::fs::create_dir_all(i.social_dir())?;
        i.social.posting.fetch_add(1, SeqCst);
        let r = std::fs::write(i.social_file(&info), file).map_err(NodeError::from).and_then(|_| i.social_say(What::Post { text: clean(text, MAX_POST_TEXT), media: info }, nameless));
        i.social.posting.fetch_sub(1, SeqCst);
        if r.is_err() { i.social_sweep(); }
        r
    }
    /// Takes a moment too (see `social_post`).
    pub fn social_comment(&self, post: PostId, text: &str, nameless: bool) -> Result<PostId, NodeError> {
        self.inner.social_say(What::Comment { post, text: clean(text, MAX_COMMENT) }, nameless)
    }
    /// Take back something of mine, on every device it has reached. One that hasn't gone out yet just
    /// disappears. Takes a moment too.
    pub fn social_delete(&self, id: PostId) -> Result<(), NodeError> {
        let i = &self.inner;
        let (secret, out) = {
            let mut st = i.social.st.lock().unwrap();
            let x = st.items.get(&id).ok_or_else(|| NodeError::other("it's already gone"))?;
            if x.secret.is_none() && x.body.key != i.identity.public() { return Err(NodeError::other("that isn't yours")); }
            let r = (x.secret, x.seq > 0);
            if !r.1 { st.remove(&id); }
            r
        };
        if out {
            let k = secret.map(Identity::from_secret_bytes);
            let key = k.as_ref().unwrap_or(&i.identity);
            let body = Body { key: key.public(), name: None, at: now(), salt: rand::random(), what: What::Delete { id } };
            let (did, raw) = sign(&body, key);
            if !i.social.st.lock().unwrap().admit(did, body, raw, 0, None, None) { return Err(NodeError::other("you've deleted a lot today: try again tomorrow")); }
        }
        i.social_sweep(); i.social_changed(); i.social_save();
        Ok(())
    }
    /// Never show this post again, and don't hand it on.
    pub fn social_hide(&self, id: PostId) {
        { let mut st = self.inner.social.st.lock().unwrap(); st.s.hidden.insert(id); st.remove(&id); st.dirty = true; }
        self.inner.social_settings_out();
        self.inner.social_sweep(); self.inner.social_changed(); self.inner.social_save();
    }
    /// Nothing from this author any more (`on` = false: allow them again).
    pub fn social_hide_author(&self, who: PublicId, name: &str, on: bool) {
        {
            let mut st = self.inner.social.st.lock().unwrap();
            if on {
                st.s.hidden_authors.insert(who, name.to_string());
                let v: Vec<PostId> = st.items.iter().filter(|(_, x)| x.body.key == who).map(|(id, _)| *id).collect();
                for id in v { st.remove(&id); }
            } else {
                st.s.hidden_authors.remove(&who);
                // What was refused meanwhile is worth asking for again.
                self.inner.social.cursors.lock().unwrap().clear();
            }
            st.dirty = true;
        }
        self.inner.social_settings_out(); self.inner.social_sweep(); self.inner.social_changed(); self.inner.social_save();
    }
    /// The post's picture or video, if it's on this device.
    pub fn social_path(&self, m: &MediaInfo) -> Option<PathBuf> { let p = self.inner.social_file(m); p.is_file().then_some(p) }
    /// Get the post's picture or video (it's being looked at). Progress: `social_fetching`.
    pub fn social_get(&self, m: &MediaInfo) {
        if let Some(p) = self.social_path(m) { let _ = std::fs::File::options().write(true).open(p).and_then(|f| f.set_modified(std::time::SystemTime::now())); return; }
        let (i, h) = (self.inner.clone(), m.hash);
        self.inner.rt.spawn(async move { i.social_fetch(h, MAX_HOPS, true).await; });
    }
    pub fn social_fetching(&self, m: &MediaInfo) -> Option<Fetch> { self.inner.social.fetches.lock().unwrap().get(&m.hash).cloned() }
}

/// Media's settings, kept in the account too (ext7), so they come along to the copy in my cloud, an
/// account file and a new device. (The rest of Media stays in its own file, on this device only.)
const SETTINGS: &str = "media_settings";
#[derive(Serialize, Deserialize)]
struct Settings { cfg: SocialCfg, phone: bool, hidden: HashSet<PostId>, hidden_authors: HashMap<PublicId, String> }

impl Inner {
    /// Copy Media's settings into the account (saved with it).
    fn social_settings_out(&self) {
        let v = { let st = self.social.st.lock().unwrap(); Settings { cfg: st.s.cfg.clone(), phone: PHONE, hidden: st.s.hidden.clone(), hidden_authors: st.s.hidden_authors.clone() } };
        let changed = { let mut st = self.st(); let old = st.ext7.kv.get(SETTINGS).cloned(); st.ext7.set(SETTINGS, &v); old != st.ext7.kv.get(SETTINGS).cloned() };
        if changed { self.save(); }
    }
    fn social_dir(&self) -> PathBuf { self.dir.join("media") }
    fn social_file(&self, m: &MediaInfo) -> PathBuf { self.social_dir().join(format!("{}.{}", blake3::Hash::from(m.hash).to_hex(), m.kind.ext())) }
    fn social_index(&self) -> PathBuf { self.dir.join("media.dat") }
    fn social_key(&self) -> [u8; 32] { blake3::derive_key("anarchia media index v1", &self.identity.secret_bytes()) }
    fn social_changed(&self) { self.social.version.fetch_add(1, SeqCst); self.emit(Event::Social); }

    pub(crate) fn social_load(&self) {
        let mut st = Store { epoch: rand::random::<u64>() | 1, ..Default::default() };
        let saved = std::fs::read(self.social_index()).ok().filter(|b| b.len() > 24)
            .and_then(|b| XChaCha20Poly1305::new((&self.social_key()).into()).decrypt(XNonce::from_slice(&b[..24]), &b[24..]).ok())
            .and_then(|b| postcard::from_bytes::<Saved>(&b).ok());
        let known = saved.is_some();
        if let Some(s) = saved {
            st.s = s;
            for mut it in std::mem::take(&mut st.s.items) {
                // (Checked when it came in; only read here.)
                let Ok(s) = postcard::from_bytes::<Signed>(&it.raw) else { continue };
                let Ok(b) = postcard::from_bytes::<Body>(&s.body) else { continue };
                it.body = Arc::new(b);
                st.insert(id_of(&body_hash(&s.body)), it);
            }
            st.trim();
            st.release();
        } else if let Some(v) = self.st().ext7.get::<Settings>(SETTINGS) {
            // A new device of this account (from my cloud, an account file or another device): Media
            // as I had it. How much room and data it may use belongs to the kind of device.
            let own = SocialCfg::default();
            let same = v.phone == PHONE;
            st.s.cfg = SocialCfg { daily_mb: if same { v.cfg.daily_mb } else { own.daily_mb }, disk_mb: if same { v.cfg.disk_mb } else { own.disk_mb }, ..v.cfg };
            st.s.hidden = v.hidden;
            st.s.hidden_authors = v.hidden_authors;
            st.dirty = true;
        }
        *self.social.st.lock().unwrap() = st;
        // (Settings made by a version that didn't keep them in the account yet.)
        if known { self.social_settings_out(); }
    }
    pub(crate) fn social_save(&self) {
        let b = {
            let mut st = self.social.st.lock().unwrap();
            if !st.dirty { return; }
            st.dirty = false;
            st.s.items = st.items.values().cloned().collect();
            let b = postcard::to_allocvec(&st.s);
            st.s.items = vec![];
            b
        };
        self.social.saved_at.store(now(), SeqCst);
        let mut n = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut n);
        let Some(ct) = b.ok().and_then(|b| XChaCha20Poly1305::new((&self.social_key()).into()).encrypt(XNonce::from_slice(&n), &b[..]).ok()) else { return };
        let tmp = self.social_index().with_extension(format!("tmp{}", rand::random::<u16>()));
        if std::fs::write(&tmp, [&n[..], &ct].concat()).is_err() || std::fs::rename(&tmp, self.social_index()).is_err() { let _ = std::fs::remove_file(tmp); }
    }

    fn social_say(&self, what: What, nameless: bool) -> Result<PostId, NodeError> {
        if !self.social.st.lock().unwrap().s.cfg.on { return Err(NodeError::other("Media is switched off")); }
        if nameless && !self.social.st.lock().unwrap().s.cfg.share { return Err(NodeError::other("posting without your name only works while you pass on other people's posts too: otherwise everyone who gets it from you knows it's yours")); }
        let t = now();
        // Only the ten minutes it was made in: the exact second would say more than it should.
        let mut at = if nameless { t / 600 * 600 } else { t };
        // (But not before the post it's about.)
        if let What::Comment { post, .. } = &what { at = at.max(self.social.st.lock().unwrap().items.get(post).map_or(0, |p| p.body.at)); }
        let one = nameless.then(Identity::generate);
        let key = one.as_ref().unwrap_or(&self.identity);
        let name = if nameless { None } else { Some(clip_name(&clean(&self.my_name().replace('\n', " "), 64))).filter(|n| !n.is_empty()) };
        if !nameless && name.is_none() { return Err(NodeError::other("pick a name in your profile first")); }
        let is_post = matches!(what, What::Post { .. });
        let wait = if !nameless { 0 } else if self.fast() { 2 } else { rand::thread_rng().gen_range(if is_post { 60..900 } else { 20..300 }) };
        let body = Body { key: key.public(), name, at, salt: rand::random(), what };
        let (id, raw) = sign(&body, key);
        if open(&raw).is_none() { return Err(NodeError::other("that can't be posted")); }
        let ok = self.social.st.lock().unwrap().admit(id, body, raw, if nameless { t + wait } else { 0 }, one.as_ref().map(|k| k.secret_bytes()), None);
        if !ok { return Err(NodeError::other(if is_post { "you've posted a lot today: try again tomorrow" } else { "that comment can't be added (the post is gone, or there are too many)" })); }
        self.social_changed(); self.social_save();
        Ok(id)
    }

    /// Files no post needs, and the least used ones beyond the room there is.
    fn social_sweep(&self) {
        let me = self.identity.public();
        let (mut want, max): (HashMap<String, bool>, u64) = {
            let st = self.social.st.lock().unwrap();
            (st.items.values().filter_map(|x| match &x.body.what { What::Post { media, .. } => Some((self.social_file(media).file_name()?.to_str()?.to_string(), x.secret.is_some() || x.body.key == me)), _ => None }).collect(),
             st.s.cfg.disk_mb as u64 * 1024 * 1024)
        };
        let mut files: Vec<(bool, std::time::SystemTime, u64, PathBuf)> = vec![];
        for e in std::fs::read_dir(self.social_dir()).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            let mine = e.file_name().to_str().and_then(|n| want.remove(n));
            let at = m.modified().unwrap_or(std::time::UNIX_EPOCH);
            match mine {
                Some(mine) => files.push((mine, at, m.len(), e.path())),
                // (Not one that's just being posted.)
                None => if self.social.posting.load(SeqCst) == 0 && (self.fast() || at.elapsed().map_or(false, |d| d > Duration::from_secs(120))) { let _ = std::fs::remove_file(e.path()); },
            }
        }
        let mut total: u64 = files.iter().map(|f| f.2).sum();
        files.sort();
        for (mine, _, n, p) in files { if total <= max || mine { break; } if std::fs::remove_file(p).is_ok() { total -= n; } }
    }

    /// Everyone I could ask: friends, my other devices, and members of my servers.
    fn social_peers(&self) -> Vec<Peer> {
        let me = self.identity.public();
        let friends: Vec<PublicId> = self.st().contacts.values().filter(|c| c.accepted() && !c.blocked).map(|c| c.id).collect();
        let mut v: Vec<Peer> = friends.iter().map(|id| Peer { key: crate::node::conv_key(id), onions: self.dial_targets(*id), known: self.conn_for(*id).is_some(), friend: true }).collect();
        let mut done: HashSet<PublicId> = friends.into_iter().collect();
        done.insert(me);
        let seen = self.servers_rt.seen.lock().unwrap().clone();
        let own = self.own_onion();
        for d in self.my_devices().devs { if !d.onion.is_empty() && d.onion != own { v.push(Peer { key: d.onion.clone(), onions: vec![d.onion], known: true, friend: true }); } }
        let t = now();
        let st = self.st();
        done.extend(st.contacts.values().filter(|c| c.blocked).map(|c| c.id));
        for s in st.servers.iter().filter(|s| !s.left) {
            for m in s.file.members() {
                if m.onion.is_empty() || s.file.is_banned(&m.id) || !done.insert(m.id) { continue; }
                v.push(Peer { key: crate::node::conv_key(&m.id), onions: m.onion.split_whitespace().map(String::from).collect(), known: seen.get(&m.id).map_or(false, |at| t.saturating_sub(*at) < 600), friend: false });
            }
        }
        v
    }

    /// Runs with the maintenance loop.
    pub(crate) async fn social_tick(self: &Arc<Self>, t: u64) {
        if self.social.st.lock().unwrap().release() { self.social_changed(); }
        if t.saturating_sub(self.social.saved_at.load(SeqCst)) >= 15 { self.social_save(); }
        // (Also while the app is in the background or the feed is closed: what's new keeps coming, and
        // mine keeps going out, within the allowance.)
        if !self.social.st.lock().unwrap().s.cfg.on || self.transport.onion().is_empty() { self.social.there.lock().unwrap().clear(); return; }
        let mut peers = self.social_peers();
        // Somebody came online (or I did): catch up with them now, whatever happened before.
        let there: HashSet<String> = peers.iter().filter(|p| p.known && !p.onions.is_empty()).map(|p| p.key.clone()).collect();
        let back: HashSet<String> = { let mut w = self.social.there.lock().unwrap(); let b = there.difference(&w).cloned().collect(); *w = there; b };
        if !back.is_empty() {
            self.social.missing.lock().unwrap().clear();
            self.social.retry.lock().unwrap().retain(|k, _| !back.contains(k));
            for p in peers.iter().filter(|p| back.contains(&p.key)) { tokio::spawn(self.clone().social_meet(p.clone(), true)); }
        }
        self.social_tell(&peers);
        let open = self.social.watching.load(SeqCst);
        let every = if self.fast() { 1 } else if open { 20 } else if crate::node::in_foreground() { 75 } else { 180 };
        // (Right after starting there's the most to catch up with.)
        let first = t.saturating_sub(self.started_at) < 180;
        if t.saturating_sub(self.social.last.load(SeqCst)) < if first { every.min(15) } else { every } { return; }
        self.social.last.store(t, SeqCst);
        // People who are there first, then anyone, in a new order each time: that is what mixes the
        // whole network. Half of the places are for whoever comes up.
        {
            let r = self.social.retry.lock().unwrap();
            peers.retain(|p| !p.onions.is_empty() && !back.contains(&p.key) && r.get(&p.key).map_or(true, |(_, at)| *at <= t));
            peers.shuffle(&mut rand::thread_rng());
            // Who hasn't been asked at all yet comes first, friends before others.
            let c = self.social.cursors.lock().unwrap();
            peers.sort_by_key(|p| if p.onions.iter().any(|o| c.contains_key(o)) || r.contains_key(&p.key) { 2 } else if p.friend { 0 } else { 1 });
        }
        let (mut up, mut rest): (Vec<Peer>, Vec<Peer>) = peers.into_iter().partition(|p| p.known);
        let keep = (PEERS_PER_ROUND / 2).max(PEERS_PER_ROUND.saturating_sub(rest.len()));
        if up.len() > keep { rest.extend(up.split_off(keep)); }
        rest.truncate(PEERS_PER_ROUND - up.len());
        // (Nobody waits for the slowest one.)
        for p in up.into_iter().chain(rest) { let i = self.clone(); tokio::spawn(async move { if i.social_ask(&p, true).await == Asked::Yes { i.social_get_ahead(); } }); }
        self.social_get_ahead();
    }
    /// Files for what's new, and tidying up. One at a time.
    fn social_get_ahead(self: &Arc<Self>) {
        if self.social.ahead.swap(true, SeqCst) { return; }
        let i = self.clone();
        tokio::spawn(async move {
            i.social_ahead(i.social.watching.load(SeqCst)).await;
            i.social.st.lock().unwrap().trim();
            i.social_sweep();
            i.social.ahead.store(false, SeqCst);
        });
    }
    /// Something new here: tell people who answered lately and haven't heard (friends first), so they
    /// don't have to find out at their next turn.
    fn social_tell(self: &Arc<Self>, peers: &[Peer]) {
        let news = self.social.st.lock().unwrap().news;
        if news == 0 || self.social.telling.load(SeqCst) { return; }
        let t = now();
        let mut v: Vec<(bool, String)> = {
            let (a, told) = (self.social.answered.lock().unwrap(), self.social.told.lock().unwrap());
            peers.iter().flat_map(|p| p.onions.iter().map(move |o| (!p.friend, o.clone())))
                .filter(|(_, o)| a.get(o).map_or(false, |at| t.saturating_sub(*at) < 3600) && told.get(o) != Some(&news)).collect()
        };
        if v.is_empty() { return; }
        v.shuffle(&mut rand::thread_rng());
        v.sort_by_key(|x| x.0);
        v.truncate(PEERS_PER_ROUND);
        self.social.telling.store(true, SeqCst);
        let i = self.clone();
        tokio::spawn(async move {
            let mut set = tokio::task::JoinSet::new();
            for (_, o) in v { let i = i.clone(); set.spawn(async move {
                let ok = match i.social_dial(&o, false).await { Some(mut s) => i.social_here(&mut s, &o).await, None => false };
                let ok = ok || match i.social_dial(&o, true).await { Some(mut s) => i.social_here(&mut s, &o).await, None => false };
                if !ok { i.social.answered.lock().unwrap().remove(&o); }
            }); }
            // (A slow one doesn't hold up the next news.)
            let _ = timeout(Duration::from_secs(10), async { while set.join_next().await.is_some() {} }).await;
            set.detach_all();
            i.social.telling.store(false, SeqCst);
        });
    }
    async fn social_here(self: &Arc<Self>, s: &mut SocialStream, onion: &str) -> bool {
        let news = self.social.st.lock().unwrap().news;
        if self.social.told.lock().unwrap().get(onion) == Some(&news) { return true; }
        let mut at = vec![self.own_onion()];
        let main = self.transport.onion();
        if !at.contains(&main) { at.push(main); }
        let ok = matches!(s.ask(&Msg::Here(at)).await, Some(Msg::Here(_)));
        if ok { self.social.told.lock().unwrap().insert(onion.to_string(), news); }
        ok
    }
    /// Somebody is there: catch up with them, and don't give up at the first failure (right after
    /// starting, Tor often needs a few tries).
    async fn social_meet(self: Arc<Self>, p: Peer, say: bool) {
        for wait in [0u64, 2, 5, 10, 20, 40] {
            tokio::time::sleep(if self.fast() { Duration::from_millis(wait * 100) } else { Duration::from_secs(wait) }).await;
            if self.stopping() || !self.social.st.lock().unwrap().s.cfg.on { return; }
            match self.social_ask(&p, say).await { Asked::Yes => { self.social_get_ahead(); return; } Asked::NotThere => {} Asked::No => return }
        }
    }

    /// Open a stream to one device.
    /// `fresh`: not over a line that's already open to it.
    async fn social_dial(self: &Arc<Self>, onion: &str, fresh: bool) -> Option<SocialStream> {
        // One try can hang for a minute and a half while another gets through in seconds. For people
        // worth it (friends, and who answered before), a slow one gets company.
        let worth = fresh || self.social.cursors.lock().unwrap().contains_key(onion) || self.social_friend_at(onion);
        let mut set = tokio::task::JoinSet::new();
        let (mut n, until) = (0, tokio::time::Instant::now() + DIAL_TIMEOUT);
        let io = loop {
            if n == 0 || (worth && n < 4) {
                let (t, o, new) = (self.transport.clone(), onion.to_string(), fresh || n > 0);
                set.spawn(async move { if new { t.connect_fresh(&o).await } else { t.connect(&o).await } });
                n += 1;
            }
            let next = if worth && n < 4 { until.min(tokio::time::Instant::now() + Duration::from_secs(12)) } else { until };
            match tokio::time::timeout_at(next, set.join_next()).await {
                Ok(Some(Ok(Ok(io)))) => break io,
                // (That one failed: wait for the others, if there are any.)
                Ok(Some(_)) => if set.is_empty() { return None },
                Ok(None) => return None,
                Err(_) => if tokio::time::Instant::now() >= until { return None },
            }
        };
        set.abort_all();
        let (conn, rd) = self.new_conn(io);
        Some(SocialStream { i: self.clone(), conn, rd })
    }
    fn social_friend_at(&self, onion: &str) -> bool {
        let ids: Vec<PublicId> = self.st().contacts.values().filter(|c| c.accepted() && !c.blocked).map(|c| c.id).collect();
        ids.into_iter().any(|id| self.dial_targets(id).iter().any(|o| o == onion))
    }
    fn social_failed(&self, p: &Peer, there: bool) {
        let mut r = self.social.retry.lock().unwrap();
        let e = r.entry(p.key.clone()).or_insert((0, 0));
        e.0 = (e.0 + 1).min(4);
        e.1 = now() + if self.fast() { 1 } else if p.known && !there { 20 } else if p.friend && !there { 30u64 << e.0.min(3) } else { 60u64 << e.0 };
    }

    /// Ask every device somebody has (each keeps its own list).
    async fn social_ask(self: &Arc<Self>, p: &Peer, say: bool) -> Asked {
        let mut set = tokio::task::JoinSet::new();
        for o in p.onions.clone() { let (i, key, known) = (self.clone(), p.key.clone(), p.known); set.spawn(async move { i.social_ask_device(&key, &o, known, say).await }); }
        // (No from all of them, or is one that couldn't be reached worth another try?)
        let mut best = if p.onions.is_empty() { Asked::NotThere } else { Asked::No };
        while let Some(r) = set.join_next().await {
            match r {
                // (The others go on by themselves.)
                Ok(Asked::Yes) => { set.detach_all(); self.social.retry.lock().unwrap().remove(&p.key); return Asked::Yes; }
                Ok(Asked::No) => {}
                _ => best = Asked::NotThere,
            }
        }
        self.social_failed(p, best == Asked::No);
        best
    }
    async fn social_ask_device(self: &Arc<Self>, key: &str, onion: &str, known: bool, say: bool) -> Asked {
        {
            let mut a = self.social.asking.lock().unwrap();
            if let Some(again) = a.get_mut(onion) { *again = true; return Asked::Yes; }
            if a.len() >= if known { MAX_ASKING } else { MAX_ASKING / 2 } { return Asked::NotThere; }
            a.insert(onion.to_string(), false);
        }
        loop {
            tracing::debug!("Media: {} asks {}", self.my_name(), onion.get(..6).unwrap_or_default());
            let r = self.social_take(key, onion, say).await;
            tracing::debug!("Media: {} asked {}: {r:?}", self.my_name(), onion.get(..6).unwrap_or_default());
            let mut a = self.social.asking.lock().unwrap();
            if r == Asked::Yes && a.get(onion) == Some(&true) { a.insert(onion.to_string(), false); continue; }
            a.remove(onion);
            return r;
        }
    }

    /// Take what one device has and I don't.
    async fn social_take(self: &Arc<Self>, key: &str, onion: &str, say: bool) -> Asked {
        let since = || { let (epoch, seq) = self.social.cursors.lock().unwrap().get(onion).copied().unwrap_or((0, 0)); Msg::Since { epoch, seq } };
        let mut s = self.social_dial(onion, false).await;
        let mut r = match &mut s { Some(s) => s.ask(&since()).await, None => None };
        // It answered before, or has just said it's there: this may be a line from before one of us was
        // away, which looks the same. A new one settles it.
        if r.is_none() && (!say || self.social.cursors.lock().unwrap().contains_key(onion)) {
            s = self.social_dial(onion, true).await;
            r = match &mut s { Some(s) => s.ask(&since()).await, None => None };
            if r.is_none() { self.social.answered.lock().unwrap().remove(onion); return Asked::NotThere; }
        }
        let Some(mut s) = s else { return Asked::NotThere };
        // (No answer: an older Anarchia, or Media is off there.)
        let Some(Msg::News { epoch, seq, ids }) = r else { return Asked::No };
        self.social.reached.lock().unwrap().insert(key.to_string(), now());
        self.social.answered.lock().unwrap().insert(onion.to_string(), now());
        tracing::debug!("Media: {} is offered {} things", self.my_name(), ids.len());
        let want: Vec<PostId> = { let st = self.social.st.lock().unwrap(); ids.into_iter().take(MAX_POSTS + MAX_OTHERS + MAX_HEARTS).filter(|id| !st.items.contains_key(id) && !st.s.hidden.contains(id)).collect() };
        let mut at = 0;
        while at < want.len() {
            if self.social.st.lock().unwrap().left() == 0 { return Asked::No; }
            let batch = &want[at..want.len().min(at + 60)];
            let Some(Msg::Items(v)) = s.ask(&Msg::Get(batch.to_vec())).await else { return Asked::NotThere };
            if v.is_empty() || v.len() > batch.len() { return Asked::No; }
            // They answer in order, as many as fit: an empty one is one they don't have any more.
            at += v.len();
            // Checking signatures is work too: not on the network threads.
            let opened = tokio::task::spawn_blocking(move || v.into_iter().filter_map(|raw| open(&raw).map(|(id, b)| (id, b, raw))).collect::<Vec<_>>()).await.unwrap_or_default();
            let mut new = false;
            for (id, b, raw) in opened {
                if !batch.contains(&id) || self.st().contacts.get(&b.key).map_or(false, |c| c.blocked) { continue; }
                if b.name.is_none() && !self.social_nameless_ok(key, b.is_heart()) { continue; }
                new |= self.social.st.lock().unwrap().admit(id, b, raw, 0, None, Some(key.to_string()));
            }
            if new { self.social_changed(); }
        }
        // Everything up to there was looked at (only now: a stream that broke starts over).
        self.social.cursors.lock().unwrap().insert(onion.to_string(), (epoch, seq));
        // My turn to be asked.
        if say { self.social_here(&mut s, onion).await; }
        Asked::Yes
    }
    fn social_nameless_ok(&self, key: &str, heart: bool) -> bool {
        let mut n = self.social.nameless.lock().unwrap();
        let d = now() / 86_400;
        if n.0 != d { *n = (d, HashMap::new()); }
        let c = n.1.entry(if heart { format!("h{key}") } else { key.to_string() }).or_default();
        *c += 1;
        *c <= if heart { HEARTS_PER_PEER } else { NAMELESS_PER_PEER }
    }

    /// Fetch files before they're looked at, newest first, so the feed is quick and posts outlive their
    /// author being online. Whether the feed is open or not, as long as today's allowance and the room
    /// on this device last: a tenth of each is kept for what I open myself.
    async fn social_ahead(self: &Arc<Self>, _open: bool) {
        let t = now();
        let me = self.identity.public();
        let (mut v, room) = {
            let mut st = self.social.st.lock().unwrap();
            if !st.s.cfg.on || st.today() > st.s.cfg.daily_mb as u64 * 1024 * 1024 / 10 * 9 { return; }
            let v: Vec<(u64, MediaInfo)> = st.items.values().filter(|x| x.body.key != me).filter_map(|x| match &x.body.what { What::Post { media, .. } => Some((x.body.at, media.clone())), _ => None }).collect();
            (v, st.s.cfg.disk_mb as u64 * 1024 * 1024 / 10 * 9)
        };
        v.sort_by_key(|x| std::cmp::Reverse(x.0));
        let miss = self.social.missing.lock().unwrap().clone();
        let mut used: u64 = std::fs::read_dir(self.social_dir()).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
        let mut want = vec![];
        for (_, m) in v {
            if self.social_file(&m).is_file() || miss.get(&m.hash).map_or(false, |at| *at > t) { continue; }
            // (Room for it, or the oldest ones would be thrown out to make room for older still.)
            if used + m.size as u64 > room { break; }
            used += m.size as u64;
            want.push(m);
            if want.len() == 4 { break; }
        }
        let mut set = tokio::task::JoinSet::new();
        for m in want { let i = self.clone(); set.spawn(async move { i.social_fetch(m.hash, MAX_HOPS, false).await; }); }
        while set.join_next().await.is_some() {}
    }

    /// Find a file and bring it here: whoever gave me the post first, then others. (Boxed: serving
    /// somebody can start one.)
    fn social_fetch(self: &Arc<Self>, hash: Hash, hops: u8, asked: bool) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let i = self.clone();
        Box::pin(async move {
            let Some((id, m)) = i.social.st.lock().unwrap().media_of(&hash) else { return };
            if i.social_file(&m).is_file() { return; }
            {
                let mut f = i.social.fetches.lock().unwrap();
                if matches!(f.get(&hash), Some(Fetch::Asking | Fetch::Getting { .. })) { return; }
                f.insert(hash, Fetch::Asking);
            }
            i.social_changed();
            let r = i.social_fetch_from(id, &m, hops, asked).await;
            {
                let mut f = i.social.fetches.lock().unwrap();
                match r {
                    Ok(()) => { f.remove(&hash); i.social.missing.lock().unwrap().remove(&hash); }
                    Err(e) => { f.insert(hash, Fetch::Failed(e)); i.social.missing.lock().unwrap().insert(hash, now() + if i.fast() { 2 } else { 600 }); }
                }
            }
            i.social_changed();
        })
    }
    async fn social_fetch_from(self: &Arc<Self>, id: PostId, m: &MediaInfo, hops: u8, asked: bool) -> Result<(), String> {
        let mut got: Vec<u8> = vec![];
        let until = tokio::time::Instant::now() + Duration::from_secs(if asked { 240 } else { 90 });
        let mut soon: HashSet<String> = HashSet::new();
        let mut turn = 0;
        loop {
            let source = self.social.st.lock().unwrap().items.get(&id).and_then(|x| x.from.clone());
            let reached = self.social.reached.lock().unwrap().clone();
            let mut peers: Vec<Peer> = self.social_peers().into_iter().filter(|p| reached.is_empty() || reached.contains_key(&p.key)).collect();
            peers.shuffle(&mut rand::thread_rng());
            // After the first turn, those who said they're getting it.
            peers.sort_by_key(|p| (!soon.contains(&p.key), Some(&p.key) != source.as_ref()));
            peers.truncate(if turn == 0 { 8 } else { 4 });
            // Their devices; those that answered lately first.
            let mut at: Vec<(&Peer, String)> = peers.iter().flat_map(|p| p.onions.iter().map(move |o| (p, o.clone()))).collect();
            { let a = self.social.answered.lock().unwrap(); let t = now(); at.sort_by_key(|(_, o)| a.get(o).map_or(true, |x| t.saturating_sub(*x) > 600)); }
            for (p, onion) in at {
                let Some(mut s) = self.social_dial(&onion, false).await else { continue };
                loop {
                    if self.social.st.lock().unwrap().left() == 0 { return Err("today's data allowance for Media is used up".into()); }
                    if self.stopping() { return Err("closing".into()); }
                    if !s.send(&Msg::File { hash: m.hash, from: got.len() as u32, hops }).await { break; }
                    let mut part = 0;
                    let fine = loop {
                        match s.read().await {
                            Some(Msg::Part(d)) if d.is_empty() => break part > 0, // that's all for this request
                            Some(Msg::Part(d)) => {
                                if d.len() > CHUNK || got.len() + d.len() > m.size as usize { got.clear(); break false; }
                                if self.social.st.lock().unwrap().left() == 0 { return Err("today's data allowance for Media is used up".into()); }
                                let rate = self.social_rate(false);
                                self.limits.down.take(d.len(), rate).await;
                                part += d.len();
                                got.extend(d);
                                self.social.fetches.lock().unwrap().insert(m.hash, Fetch::Getting { have: got.len() as u32 });
                                if let Some(f) = &self.cfg.on_event { f(); }
                                if got.len() == m.size as usize { break true; }
                            }
                            Some(Msg::NoFile { soon: yes }) => { if yes { soon.insert(p.key.clone()); } else { soon.remove(&p.key); } break false; }
                            _ => break false,
                        }
                    };
                    if got.len() == m.size as usize {
                        if blake3::hash(&got).as_bytes() != &m.hash || !m.kind.fits(&got) { got.clear(); break; } // someone sent rubbish
                        std::fs::create_dir_all(self.social_dir()).map_err(|e| e.to_string())?;
                        let (p, tmp) = (self.social_file(m), self.social_file(m).with_extension("part"));
                        return std::fs::write(&tmp, &got).and_then(|_| std::fs::rename(tmp, p)).map_err(|e| e.to_string());
                    }
                    if !fine { break; }
                }
            }
            turn += 1;
            if (soon.is_empty() && turn >= if asked { 3 } else { 1 }) || tokio::time::Instant::now() > until { return Err("nobody who has it is online right now".into()); }
            tokio::time::sleep(if self.fast() { Duration::from_millis(300) } else { Duration::from_secs(6) }).await;
        }
    }

    /// Somebody asks (the first frame opened the stream for it). False = close the stream.
    pub(crate) async fn on_social(self: &Arc<Self>, data: Vec<u8>, conn: &Arc<Conn>, kind: &mut Kind) -> bool {
        if matches!(kind, Kind::Unknown) {
            if self.social.serving.load(SeqCst) >= MAX_SERVING { return false; }
            *kind = Kind::Social(Serving::new(self));
        }
        let Ok(m) = postcard::from_bytes::<Msg>(&data) else { return false };
        {
            let mut st = self.social.st.lock().unwrap();
            if !st.s.cfg.on || st.left() == 0 { return false; }
            st.spend(data.len());
        }
        let me = self.identity.public();
        match m {
            Msg::Since { epoch, seq } => {
                let m = {
                    let st = self.social.st.lock().unwrap();
                    let from = if epoch == st.epoch { seq } else { 0 };
                    let mut v: Vec<(u64, PostId)> = st.items.iter().filter(|(_, x)| x.seq > from && st.serves(&me, x)).map(|(id, x)| (x.seq, *id)).collect();
                    v.sort();
                    Msg::News { epoch: st.epoch, seq: st.seq, ids: v.into_iter().map(|x| x.1).collect() }
                };
                self.social_send(conn, &m).await
            }
            Msg::Get(ids) => {
                let mut v: Vec<Vec<u8>> = vec![];
                {
                    let st = self.social.st.lock().unwrap();
                    let mut n = 0;
                    for id in ids.iter().take(200) {
                        let raw = st.items.get(id).filter(|x| st.serves(&me, x)).map(|x| x.raw.clone()).unwrap_or_default();
                        n += raw.len();
                        v.push(raw);
                        if n > 600 * 1024 { break; }
                    }
                }
                self.social_send(conn, &Msg::Items(v)).await
            }
            Msg::File { hash, from, hops } => {
                // Only files of posts I hand on: nobody learns that one of mine is waiting.
                let m = { let st = self.social.st.lock().unwrap(); st.items.values().filter(|x| st.serves(&me, x)).find_map(|x| match &x.body.what { What::Post { media, .. } if media.hash == hash => Some(media.clone()), _ => None }) };
                let Some(m) = m else { return self.social_send(conn, &Msg::NoFile { soon: false }).await };
                let Ok(b) = std::fs::read(self.social_file(&m)) else {
                    let busy = matches!(self.social.fetches.lock().unwrap().get(&hash), Some(Fetch::Asking | Fetch::Getting { .. }));
                    let soon = busy || (self.social.st.lock().unwrap().s.cfg.share && hops > 0 && self.social.missing.lock().unwrap().get(&hash).map_or(true, |at| *at <= now()));
                    if soon && !busy { tokio::spawn(self.social_fetch(hash, hops.min(MAX_HOPS) - 1, false)); }
                    return self.social_send(conn, &Msg::NoFile { soon }).await;
                };
                let mut at = from as usize;
                let end = b.len().min(at.saturating_add(PER_ASK));
                while at < end {
                    if self.stopping() || self.social.st.lock().unwrap().left() == 0 { return false; }
                    let n = CHUNK.min(end - at);
                    let rate = self.social_rate(true);
                    self.limits.up.take(n, rate).await;
                    if !self.social_send(conn, &Msg::Part(b[at..at + n].to_vec())).await { return false; }
                    at += n;
                }
                self.social_send(conn, &Msg::Part(vec![])).await
            }
            Msg::Here(at) => {
                // Only somebody I know, at an address I know.
                let p = self.social_peers().into_iter().find_map(|p| { let o = at.iter().take(4).find(|o| p.onions.contains(o))?.clone(); Some(Peer { onions: vec![o], known: true, ..p }) });
                if let Some(p) = p { self.social.retry.lock().unwrap().remove(&p.key); tokio::spawn(self.clone().social_meet(p, false)); }
                self.social_send(conn, &Msg::Here(vec![])).await
            }
            _ => false,
        }
    }
    fn social_rate(&self, up: bool) -> u32 { let st = self.st(); if up { st.ext6.up_kbps } else { st.ext6.down_kbps } }
    async fn social_send(&self, conn: &Conn, m: &Msg) -> bool {
        let Ok(b) = postcard::to_allocvec(m) else { return false };
        self.social.st.lock().unwrap().spend(b.len());
        self.send_wire(conn, &Wire::Social(b)).await
    }
}

/// What came of asking somebody.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Asked { Yes, /** Reached, but no answer. */ No, NotThere }

/// One stream I answer on (counted, so there are never too many).
pub(crate) struct Serving(Arc<Inner>);
impl Serving { fn new(i: &Arc<Inner>) -> Serving { i.social.serving.fetch_add(1, SeqCst); Serving(i.clone()) } }
impl Drop for Serving { fn drop(&mut self) { self.0.social.serving.fetch_sub(1, SeqCst); } }

/// A stream I ask on.
struct SocialStream { i: Arc<Inner>, conn: Arc<Conn>, rd: tokio::io::ReadHalf<crate::transport::BoxIo> }
impl SocialStream {
    async fn send(&mut self, m: &Msg) -> bool { self.i.social_send(&self.conn, m).await }
    async fn read(&mut self) -> Option<Msg> {
        let Ok(Ok(Some(Wire::Social(b)))) = timeout(Duration::from_secs(60), read_wire(&mut self.rd)).await else { return None };
        self.i.social.st.lock().unwrap().spend(b.len());
        postcard::from_bytes(&b).ok()
    }
    async fn ask(&mut self, m: &Msg) -> Option<Msg> { if self.send(m).await { self.read().await } else { None } }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn post(key: &Identity, name: Option<&str>, text: &str, at: u64) -> (PostId, Body, Vec<u8>) {
        let media = MediaInfo { hash: [1; 32], size: 10, kind: MediaKind::Picture, w: 4, h: 4, secs: 0, thumb: vec![] };
        let b = Body { key: key.public(), name: name.map(String::from), at, salt: rand::random(), what: What::Post { text: text.into(), media } };
        let (id, raw) = sign(&b, key);
        (id, b, raw)
    }
    #[test]
    fn forged_or_changed_posts_are_refused() {
        let k = Identity::generate();
        let (id, b, raw) = post(&k, Some("Ray"), "hi", now());
        assert_eq!(open(&raw), Some((id, b.clone())));
        // Any changed byte: refused, or (the proof of work alone) still the same post.
        for at in 0..raw.len() { let mut r = raw.clone(); r[at] ^= 1; assert!(open(&r).map_or(true, |x| x == (id, b.clone())), "{at}"); }
        // Signed by someone else.
        let mut s: Signed = postcard::from_bytes(&raw).unwrap();
        s.sig = Identity::generate().sign(&body_hash(&s.body));
        assert!(open(&postcard::to_allocvec(&s).unwrap()).is_none());
        // No work done.
        let mut s: Signed = postcard::from_bytes(&raw).unwrap();
        s.nonce = (0..).find(|n| zeros(&body_hash(&s.body), *n) < WORK).unwrap();
        assert!(open(&postcard::to_allocvec(&s).unwrap()).is_none());
        // Text and names that aren't plain.
        assert!(open(&post(&k, Some("Ray"), &"x".repeat(MAX_POST_TEXT + 1), now()).2).is_none());
        assert!(open(&post(&k, Some("a name that is too long"), "hi", now()).2).is_none());
        assert!(open(&post(&k, Some("R\u{202e}ay"), "hi", now()).2).is_none());
    }
    #[test]
    fn limits_and_deleting() {
        let mut st = Store::default();
        let (k, other) = (Identity::generate(), Identity::generate());
        let t = now();
        let mut ids = vec![];
        for n in 0..POSTS_A_DAY + 3 { let (id, b, raw) = post(&k, Some("Ray"), "hi", t); ids.push(id); assert_eq!(st.admit(id, b, raw, 0, None, None), n < POSTS_A_DAY); }
        let (id, b, raw) = post(&k, None, "old", now() - KEEP_SECS - 10);
        assert!(!st.admit(id, b, raw, 0, None, None));
        // A comment needs its post; only the author's key deletes, and it stays deleted.
        let say = |key: &Identity, what: What| { let b = Body { key: key.public(), name: None, at: now(), salt: rand::random(), what }; let (id, raw) = sign(&b, key); (id, b, raw) };
        let (c, b, raw) = say(&other, What::Comment { post: [9; 16], text: "x".into() });
        assert!(!st.admit(c, b, raw, 0, None, None));
        let (c, b, raw) = say(&other, What::Comment { post: ids[0], text: "x".into() });
        assert!(st.admit(c, b, raw, 0, None, None));
        let (d, b, raw) = say(&other, What::Delete { id: ids[0] });
        assert!(!st.admit(d, b, raw, 0, None, None));
        let back = st.items[&ids[0]].clone();
        let (d, b, raw) = say(&k, What::Delete { id: ids[0] });
        assert!(st.admit(d, b, raw, 0, None, None));
        assert!(!st.items.contains_key(&ids[0]) && !st.items.contains_key(&c));
        assert!(!st.admit(ids[0], (*back.body).clone(), back.raw, 0, None, None));
        // A comment that comes before its post waits for it.
        let (late, b, raw) = post(&other, Some("Kim"), "late", now());
        let (c, cb, craw) = say(&k, What::Comment { post: late, text: "first".into() });
        assert!(!st.admit(c, cb, craw, 0, None, Some("x".into())) && !st.items.contains_key(&c));
        assert!(st.admit(late, b, raw, 0, None, Some("y".into())) && st.items.contains_key(&c) && st.early.is_empty());
        // What waits isn't in the list yet.
        let (w, b, raw) = post(&other, None, "wait", now());
        assert!(st.admit(w, b, raw, now() + 100, None, None));
        assert_eq!(st.items[&w].seq, 0);
        assert!(st.items[&ids[1]].seq > 0);
    }
}
