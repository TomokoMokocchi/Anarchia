//! Bringing in Discord channels from files the user exported themself (DiscordChatExporter, JSON).
//!
//! This app never talks to Discord's API: no login, no token, no reading along. Discord forbids
//! apps asking for those (Developer Policy), and a user's account may not be automated. A channel
//! export is one `.json` file per channel or thread (big ones come in parts); with "download
//! assets" its pictures and files sit next to it in `<name>.json_Files`.
//!
//! An export can come from anyone, so it's not trusted: paths in it only count when they lead into
//! such a `_Files` folder next to it (or one the user picked), or it could make someone share their
//! own private files with a server.
use crate::history::{file_hash, safe_name, HistoryWriter, Small};
use crate::node::{Node, NodeError};
use reaper_core::history::{self, OldFile, OldMsg, Person};
use reaper_core::server::{self, Channel, ChannelId, ServerId};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

// ---------------- the file format ----------------
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JGuild { id: String, name: String, icon_url: Option<String> }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JChannel { id: String, #[serde(rename = "type")] kind: String, category_id: Option<String>, category: Option<String>, name: String }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JMsg {
    id: String,
    #[serde(rename = "type")] kind: String,
    timestamp_edited: Option<String>,
    is_pinned: bool,
    content: Option<String>,
    author: JAuthor,
    attachments: Vec<JAtt>,
    embeds: Vec<JEmbed>,
    stickers: Vec<JSticker>,
    reactions: Vec<JReaction>,
    mentions: Vec<JAuthor>,
    reference: Option<JRef>,
    forwarded_message: Option<JForward>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JAuthor { id: String, name: String, nickname: Option<String>, color: Option<String>, is_bot: bool, avatar_url: Option<String> }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JAtt { id: String, url: String, file_name: String, file_size_bytes: u64 }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JEmbed { title: Option<String>, url: Option<String>, description: Option<String>, author: Option<JNamed>, thumbnail: Option<JPic>, image: Option<JPic>, video: Option<JPic>, images: Vec<JPic>, fields: Vec<JField>, footer: Option<JText> }
#[derive(Deserialize, Default)]
#[serde(default)]
struct JNamed { name: Option<String> }
#[derive(Deserialize, Default)]
#[serde(default)]
struct JText { text: Option<String> }
#[derive(Deserialize, Default)]
#[serde(default)]
struct JField { name: String, value: String }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JPic { url: Option<String>, canonical_url: Option<String> }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JSticker { id: String, name: String, format: String, source_url: Option<String> }
#[derive(Deserialize, Default)]
#[serde(default)]
struct JReaction { emoji: JEmoji, count: u32 }
#[derive(Deserialize, Default)]
#[serde(default)]
struct JEmoji { id: Option<String>, name: Option<String> }
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JRef { message_id: Option<String> }
#[derive(Deserialize, Default)]
#[serde(default)]
struct JForward { content: Option<String>, attachments: Vec<JAtt>, embeds: Vec<JEmbed>, stickers: Vec<JSticker> }

/// Reads a file of any size: each message is handed on as it's read.
struct FileSeed<'a> { head: &'a mut (JGuild, JChannel), each: &'a mut dyn FnMut(&(JGuild, JChannel), JMsg) -> bool }
impl<'de, 'a> DeserializeSeed<'de> for FileSeed<'a> {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> { d.deserialize_map(self) }
}
impl<'de, 'a> Visitor<'de> for FileSeed<'a> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a Discord channel export") }
    fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<bool, A::Error> {
        let mut any = false;
        while let Some(k) = m.next_key::<String>()? {
            match k.as_str() {
                "guild" => self.head.0 = m.next_value()?,
                "channel" => self.head.1 = m.next_value()?,
                "messages" => { any = true; m.next_value_seed(MsgsSeed { head: &*self.head, each: &mut *self.each })?; }
                _ => { m.next_value::<IgnoredAny>()?; }
            }
        }
        Ok(any)
    }
}
struct MsgsSeed<'a> { head: &'a (JGuild, JChannel), each: &'a mut dyn FnMut(&(JGuild, JChannel), JMsg) -> bool }
impl<'de, 'a> DeserializeSeed<'de> for MsgsSeed<'a> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> { d.deserialize_seq(self) }
}
impl<'de, 'a> Visitor<'de> for MsgsSeed<'a> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a list of messages") }
    fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<(), A::Error> {
        while let Some(m) = s.next_element::<JMsg>()? { if !(self.each)(self.head, m) { return Err(serde::de::Error::custom("stopped")); } }
        Ok(())
    }
}
/// `each` returns false to stop.
fn read(path: &Path, each: &mut dyn FnMut(&(JGuild, JChannel), JMsg) -> bool) -> Result<(JGuild, JChannel), String> {
    let mut f = std::io::BufReader::with_capacity(1 << 18, std::fs::File::open(path).map_err(|e| e.to_string())?);
    // (Some tools put a byte order mark in front.)
    if std::io::BufRead::fill_buf(&mut f).map_err(|e| e.to_string())?.starts_with(&[0xef, 0xbb, 0xbf]) { std::io::BufRead::consume(&mut f, 3); }
    let mut head = Default::default();
    let mut d = serde_json::Deserializer::from_reader(f);
    let ok = FileSeed { head: &mut head, each }.deserialize(&mut d).map_err(|e| if e.is_eof() { "the file is cut off (was the export finished?)".to_string() } else if e.to_string().starts_with("stopped") { "stopped".into() } else { format!("not a channel export in JSON format ({e})") })?;
    if !ok || num(&head.1.id) == 0 { return Err("not a channel export in JSON format".into()); }
    Ok(head)
}

// ---------------- looking at the files ----------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Text, Voice, Thread }
/// One exported channel (its parts and repeated exports together).
#[derive(Clone, Debug)]
pub struct Found {
    pub discord: u64,
    pub guild: u64,
    pub guild_name: String,
    pub name: String,
    pub kind: Kind,
    pub category: String,
    /// A thread: the channel it's in.
    pub parent: Option<(u64, String)>,
    pub files: Vec<PathBuf>,
    pub msgs: u64,
    pub first: u64,
    pub last: u64,
    /// Files: on this computer (with the export), only as a link that works, and lost (dead link, or
    /// missing from the export's folder). With their sizes.
    pub local: (u64, u64),
    pub web: (u64, u64),
    pub lost: u64,
    /// The server's picture: a file of the export or a link.
    pub icon: Option<String>,
}
#[derive(Default)]
pub struct Progress { pub msgs: AtomicU64, pub files: AtomicU64, pub stop: AtomicBool }

#[derive(Clone, Default, Debug)]
pub struct Scan { pub channels: Vec<Found>, /// Files that couldn't be read, and why.
    pub bad: Vec<(PathBuf, String)> }

/// Every `.json` in these files and folders.
fn jsons(paths: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(p: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        if out.len() >= 20_000 { return; }
        if p.is_dir() {
            if depth > 4 || is_media_dir(p) { return; }
            let Ok(rd) = std::fs::read_dir(p) else { return };
            let mut v: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            v.sort();
            for e in v { if e.is_dir() || e.extension().map_or(false, |x| x.eq_ignore_ascii_case("json")) { walk(&e, depth + 1, out); } }
        } else { out.push(p.to_path_buf()); }
    }
    let mut out = vec![];
    for p in paths { walk(p, 0, &mut out); }
    let mut seen = HashSet::new();
    out.retain(|p| seen.insert(p.canonicalize().unwrap_or_else(|_| p.clone())));
    out
}
fn is_media_dir(p: &Path) -> bool { p.file_name().map_or(false, |n| n.to_string_lossy().ends_with("_Files")) }

/// What's in these exports. Reads them completely: not from the UI thread.
pub fn scan(paths: &[PathBuf], media: &[PathBuf], now: u64, pr: &Progress) -> Scan {
    let mut out = Scan::default();
    let mut at: HashMap<u64, usize> = HashMap::new();
    // (The same message can be in two exports of a channel.)
    let mut seen: HashMap<u64, HashSet<u64>> = HashMap::new();
    for p in jsons(paths) {
        let places = Places::of(&p, media);
        let mut f = Found { discord: 0, guild: 0, guild_name: String::new(), name: String::new(), kind: Kind::Text, category: String::new(), parent: None, files: vec![p.clone()], msgs: 0, first: u64::MAX, last: 0, local: (0, 0), web: (0, 0), lost: 0, icon: None };
        let r = read(&p, &mut |h, m| {
            let cid = num(&h.1.id);
            let Some((_, m)) = convert(m, &places, &HashMap::new()) else { return !pr.stop.load(Relaxed) };
            if !seen.entry(cid).or_default().insert(m.id) { return !pr.stop.load(Relaxed); }
            f.msgs += 1;
            let t = history::discord_time(m.id);
            f.first = f.first.min(t); f.last = f.last.max(t);
            for x in &m.files {
                match x.url.as_deref().and_then(local_mark) {
                    Some(l) => { let n = std::fs::metadata(l).map_or(x.size, |m| m.len()); f.local.0 += 1; f.local.1 += n; }
                    None if x.link_alive(now) => { f.web.0 += 1; f.web.1 += x.size; }
                    None => f.lost += 1,
                }
            }
            pr.msgs.fetch_add(1, Relaxed);
            !pr.stop.load(Relaxed)
        });
        match r {
            Err(e) if e == "stopped" => return out,
            Err(e) => out.bad.push((p, e)),
            Ok((g, c)) => {
                f.discord = num(&c.id); f.guild = num(&g.id);
                f.icon = g.icon_url.as_deref().and_then(|u| source(u, None, &places));
                f.guild_name = clean_text(&g.name, 48);
                f.name = clean_text(&c.name, 100);
                f.kind = if c.kind.contains("Thread") { Kind::Thread } else if c.kind.contains("Voice") { Kind::Voice } else { Kind::Text };
                let cat = clean_text(c.category.as_deref().unwrap_or(""), 48);
                if f.kind == Kind::Thread { f.parent = Some((num(c.category_id.as_deref().unwrap_or("")), cat)); } else { f.category = cat; }
                match at.get(&f.discord) {
                    Some(k) => { let o = &mut out.channels[*k]; o.files.extend(f.files); o.msgs += f.msgs; o.first = o.first.min(f.first); o.last = o.last.max(f.last); o.local.0 += f.local.0; o.local.1 += f.local.1; o.web.0 += f.web.0; o.web.1 += f.web.1; o.lost += f.lost; }
                    None => { at.insert(f.discord, out.channels.len()); out.channels.push(f); }
                }
            }
        }
    }
    for c in &mut out.channels { if c.msgs == 0 { c.first = 0; } }
    // As they were in Discord: by category, text before voice, threads after everything.
    out.channels.sort_by_key(|c| (c.kind == Kind::Thread, !c.category.is_empty(), c.category.clone(), c.kind == Kind::Voice));
    out
}

// ---------------- converting ----------------
fn num(s: &str) -> u64 { s.trim().parse().unwrap_or(0) }
/// No characters that mean something to this app (its own markers) or mess with the line.
fn clean(s: &str) -> String { s.chars().filter(|c| *c != '\u{2063}' && *c != '\u{202e}' && *c != '\r' && (*c == '\n' || *c == '\t' || !c.is_control())).collect() }
fn clean_text(s: &str, max: usize) -> String { clean(s).replace('\n', " ").trim().chars().take(max).collect() }
fn web(u: &str) -> bool { u.starts_with("https://") || u.starts_with("http://") }

/// Where an export's own files may be.
struct Places { parent: PathBuf, ok: Vec<PathBuf> }
impl Places {
    fn of(json: &Path, media: &[PathBuf]) -> Places {
        let parent = json.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let mut ok: Vec<PathBuf> = std::fs::read_dir(&parent).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir() && is_media_dir(p)).filter_map(|p| p.canonicalize().ok()).collect();
        // (A link named `x_Files` that leads somewhere else doesn't count.)
        if let Ok(c) = parent.canonicalize() { ok.retain(|p| p.starts_with(&c)); }
        ok.extend(media.iter().filter_map(|p| p.canonicalize().ok()));
        Places { parent, ok }
    }
    fn find(&self, rel: &str) -> Option<PathBuf> {
        let rel = rel.replace('\\', "/");
        let name = rel.rsplit('/').next()?;
        // As written; or by its name in one of the folders (the export was moved).
        let mut tries = vec![self.parent.join(&rel)];
        tries.extend(self.ok.iter().map(|d| d.join(name)));
        tries.into_iter().filter_map(|p| p.canonicalize().ok()).find(|p| p.is_file() && self.ok.iter().any(|d| p.starts_with(d)))
    }
}
const LOCAL: &str = "local:";
fn local_mark(u: &str) -> Option<&str> { u.strip_prefix(LOCAL) }
/// The link of a file for later: `local:<path>` while importing (never stored), a web link, or none.
fn source(url: &str, canonical: Option<&str>, p: &Places) -> Option<String> {
    if web(url) { return Some(url.replacen("http://", "https://", 1)); }
    if let Some(f) = p.find(url).and_then(|f| f.to_str().map(String::from)) { return Some(format!("{LOCAL}{f}")); }
    canonical.filter(|c| web(c)).map(String::from)
}
fn src_id(id: &str, url: &str) -> u64 {
    let n = num(id);
    if n != 0 { return n; }
    u64::from_le_bytes(blake3::hash(url.split('?').next().unwrap_or(url).as_bytes()).as_bytes()[..8].try_into().unwrap())
}
fn mime_of(name: &str) -> String { crate::files::mime_for(Path::new(name)).to_string() }
fn name_of_url(u: &str) -> String { clean_text(u.split(['?', '#']).next().unwrap_or("").rsplit(['/', '\\']).next().unwrap_or(""), 100) }

fn add_atts(v: Vec<JAtt>, p: &Places, out: &mut Vec<OldFile>) {
    for a in v {
        let name = clean_text(if a.file_name.is_empty() { "file" } else { &a.file_name }, 160);
        out.push(OldFile { src: src_id(&a.id, &a.url), mime: mime_of(&name), name, size: a.file_size_bytes, hash: None, url: source(&a.url, None, p) });
    }
}
fn add_pic(x: &JPic, p: &Places, out: &mut Vec<OldFile>) {
    let Some(u) = &x.url else { return };
    let Some(s) = source(u, x.canonical_url.as_deref(), p) else { return };
    let mut name = name_of_url(x.canonical_url.as_deref().unwrap_or(u));
    if !mime_of(&name).starts_with("image/") { name = format!("{}.png", if name.is_empty() { "picture" } else { &name }); }
    let key = x.canonical_url.as_deref().unwrap_or(u);
    let f = OldFile { src: src_id("", key), mime: mime_of(&name), name, size: 0, hash: None, url: Some(s) };
    if !out.iter().any(|o| o.src == f.src) { out.push(f); }
}
fn add_stickers(v: Vec<JSticker>, p: &Places, text: &mut String, out: &mut Vec<OldFile>) {
    for s in v {
        let n = clean_text(&s.name, 60);
        let src = s.source_url.as_deref().and_then(|u| source(u, None, p));
        // (Lottie stickers are animations as text: no picture to show.)
        if s.format.eq_ignore_ascii_case("lottie") || src.is_none() { line(text, &format!("[sticker: {n}]")); continue; }
        let ext = if s.format.eq_ignore_ascii_case("gif") { "gif" } else { "png" };
        out.push(OldFile { src: src_id(&s.id, ""), name: format!("{}.{ext}", if n.is_empty() { "sticker" } else { &n }), mime: format!("image/{ext}"), size: 0, hash: None, url: src });
    }
}
fn line(t: &mut String, s: &str) { if s.trim().is_empty() { return; } if !t.is_empty() { t.push('\n'); } t.push_str(s.trim_end()); }
fn add_embeds(v: Vec<JEmbed>, p: &Places, text: &mut String, out: &mut Vec<OldFile>) {
    for e in v {
        let said = e.url.as_deref().map_or(false, |u| text.contains(u));
        let has_text = e.title.as_deref().map_or(false, |t| !t.is_empty()) || e.description.as_deref().map_or(false, |t| !t.is_empty());
        let pic = e.image.as_ref().or(e.images.first()).or(e.thumbnail.as_ref());
        if said {
            // Made by Discord from a link in the message: only worth keeping when the link IS a picture.
            let gif = e.video.is_some() && e.url.as_deref().map_or(false, |u| u.contains("tenor.com/") || u.contains("giphy.com/"));
            if gif || !has_text { if let Some(x) = pic { add_pic(x, p, out); } }
            continue;
        }
        // Written by a bot: its text belongs to the message.
        if let Some(a) = e.author.as_ref().and_then(|a| a.name.as_deref()).filter(|a| !a.is_empty()) { line(text, &clean_text(a, 200)); }
        match (e.title.as_deref().filter(|t| !t.is_empty()), e.url.as_deref().filter(|u| web(u))) {
            (Some(t), u) => { line(text, &clean_text(t, 300)); if let Some(u) = u { line(text, u); } }
            (None, Some(u)) if pic.is_none() => line(text, u),
            _ => {}
        }
        if let Some(d) = &e.description { line(text, &clean(d)); }
        for f in &e.fields { line(text, &format!("{}: {}", clean_text(&f.name, 200), clean(&f.value))); }
        if let Some(f) = e.footer.as_ref().and_then(|f| f.text.as_deref()) { line(text, &clean_text(f, 300)); }
        if e.images.is_empty() { if let Some(x) = pic { add_pic(x, p, out); } } else { for x in &e.images { add_pic(x, p, out); } }
    }
}
/// `<@id>`, `<#id>`, `<:name:id>` (exports made without formatting) as names.
fn plain_marks(s: &str, who: &[JAuthor], chans: &HashMap<u64, String>) -> String {
    if !s.contains('<') { return s.to_string(); }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('<') {
        out.push_str(&rest[..a]);
        rest = &rest[a..];
        let done = rest.find('>').and_then(|b| {
            let t = &rest[1..b];
            let r = if let Some(id) = t.strip_prefix("@!").or(t.strip_prefix("@")) {
                let id = num(id.trim_start_matches('&'));
                (id != 0).then(|| who.iter().find(|w| num(&w.id) == id).map_or("@someone".into(), |w| format!("@{}", show_name(w))))
            } else if let Some(id) = t.strip_prefix('#') { let id = num(id); (id != 0).then(|| format!("#{}", chans.get(&id).map_or("channel", |n| n.as_str()))) }
            else { let mut x = t.split(':'); match (x.next(), x.next(), x.next(), x.next()) { (Some("" | "a"), Some(n), Some(id), None) if num(id) != 0 => Some(format!(":{n}:")), _ => None } };
            r.map(|r| (r, b + 1))
        });
        match done { Some((r, n)) => { out.push_str(&r); rest = &rest[n..]; } None => { out.push('<'); rest = &rest[1..]; } }
    }
    out.push_str(rest);
    out
}
fn show_name(a: &JAuthor) -> String { let n = clean_text(a.nickname.as_deref().filter(|n| !n.trim().is_empty()).unwrap_or(&a.name), 48); if n.is_empty() { "someone".into() } else { n } }

fn convert(m: JMsg, p: &Places, chans: &HashMap<u64, String>) -> Option<(Person, OldMsg)> {
    let id = num(&m.id);
    if id == 0 { return None; }
    let a = &m.author;
    let person = Person {
        id: num(&a.id), name: show_name(a), bot: a.is_bot, avatar: None,
        color: a.color.as_deref().and_then(|c| c.strip_prefix('#')).filter(|c| c.len() == 6).and_then(|c| u32::from_str_radix(c, 16).ok()).map(|c| [(c >> 16) as u8, (c >> 8) as u8, c as u8]),
        avatar_url: a.avatar_url.as_deref().and_then(|u| source(u, None, p)),
    };
    let mut text = plain_marks(&clean(m.content.as_deref().unwrap_or("")), &m.mentions, chans).trim_end().to_string();
    let said = matches!(m.kind.as_str(), "" | "Default" | "Reply" | "0" | "19" | "20" | "23");
    if !said && !text.is_empty() { text = format!("→ {}", text.replace('\n', " ")); }
    let mut files = vec![];
    add_atts(m.attachments, p, &mut files);
    add_embeds(m.embeds, p, &mut text, &mut files);
    add_stickers(m.stickers, p, &mut text, &mut files);
    if let Some(f) = m.forwarded_message {
        line(&mut text, "Forwarded:");
        let mut t = plain_marks(&clean(f.content.as_deref().unwrap_or("")), &m.mentions, chans);
        add_embeds(f.embeds, p, &mut t, &mut files);
        add_stickers(f.stickers, p, &mut t, &mut files);
        add_atts(f.attachments, p, &mut files);
        for l in t.lines() { line(&mut text, &format!("> {l}")); }
    }
    if text.trim().is_empty() && files.is_empty() { return None; }
    let reactions = m.reactions.into_iter().filter_map(|r| {
        let n = clean_text(&r.emoji.name?, 32);
        Some((if r.emoji.id.map_or(false, |i| num(&i) != 0) { format!(":{n}:") } else { n }, r.count))
    }).take(40).collect();
    let reply = if m.kind == "Reply" || m.kind == "19" { m.reference.and_then(|r| r.message_id).map(|i| num(&i)).filter(|i| *i != 0) } else { None };
    Some((person, OldMsg { id, by: 0, edited: m.timestamp_edited.is_some(), pinned: m.is_pinned, text, reply, files, reactions }))
}

// ---------------- importing ----------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Into_ { /// A channel of its own (or the one it already went to before).
    New, Channel(ChannelId) }
#[derive(Clone)]
pub struct Plan {
    /// None: make a new server (with this name).
    pub server: Option<ServerId>,
    pub new_name: String,
    pub channels: Vec<(Found, Into_)>,
    /// Folders the user picked that hold the exports' files.
    pub media: Vec<PathBuf>,
    /// Links may be opened (a new server's picture).
    pub web: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Imported { pub server: ServerId, pub channels: usize, pub threads: usize, pub msgs: u64, pub files: u64 }

fn channel_name(name: &str, voice: bool) -> String {
    let mut n = name.trim().trim_start_matches('#').trim().to_string();
    // A leading icon that has a meaning here would make it another kind of channel.
    for p in [server::VOICE_PREFIX, server::REPO_PREFIX, server::THREAD_PREFIX] { if let Some(r) = n.strip_prefix(p).or(n.strip_prefix(p.trim())) { n = r.trim().to_string(); } }
    if n.is_empty() { n = "channel".into(); }
    if voice { n = format!("{}{n}", server::VOICE_PREFIX); }
    n.chars().take(48).collect::<String>().trim_end().to_string()
}

/// (The same for a server: some leading signs make it a community, a group or anarchy.)
fn server_name(name: &str) -> String {
    let mut n = clean_text(name, 48);
    while let Some(r) = [server::COMMUNITY_PREFIX, server::GROUP_PREFIX, server::ANARCHY_PREFIX].iter().find_map(|p| n.strip_prefix(p).or(n.strip_prefix(p.trim()))).map(|r| r.trim().to_string()) { n = r; }
    if n.is_empty() { "Imported server".into() } else { n }
}

impl Node {
    /// Bring exported channels into a server I own. Blocking and long: on a thread of its own.
    pub fn import_discord(&self, plan: &Plan, small: &Small, pr: &Progress) -> Result<Imported, NodeError> {
        let _rt = self.inner.rt.enter();
        let stop = || if pr.stop.load(Relaxed) { Err(NodeError::other("stopped")) } else { Ok(()) };
        if plan.channels.is_empty() { return Err(NodeError::other("pick at least one channel")); }
        let (id, fresh) = match plan.server { Some(id) => (id, false), None => (self.create_server(&server_name(&plan.new_name), None, Some(0))?, true) };
        let r = self.import_into(id, fresh, plan, small, pr, &stop);
        if r.is_err() && fresh { self.inner.rt.block_on(self.leave_server(id)); }
        r
    }
    fn import_into(&self, id: ServerId, fresh: bool, plan: &Plan, small: &Small, pr: &Progress, stop: &dyn Fn() -> Result<(), NodeError>) -> Result<Imported, NodeError> {
        let mut w = self.history_writer(id)?;
        let places = self.import_places(id, fresh, plan, &w)?;
        let server_name = self.servers().into_iter().find(|s| s.id == id).map(|s| s.name).unwrap_or_default();
        let dir = self.history_files_dir(&server_name);
        if let Some((f, _)) = plan.channels.first() { if w.root.guild == 0 { w.root.guild = f.guild; w.root.name = f.guild_name.clone(); } }
        let names: HashMap<u64, String> = plan.channels.iter().map(|c| (c.0.discord, c.0.name.clone())).collect();
        if let Some(i) = plan.channels.iter().find_map(|c| c.0.icon.clone()).filter(|_| fresh) {
            let b = match local_mark(&i) {
                Some(l) => std::fs::read(l).ok(),
                None if plan.web => self.inner.rt.block_on(async { tokio::time::timeout(std::time::Duration::from_secs(25), self.inner.web_bytes(&i, 4 << 20)).await }).ok().and_then(|r| r.ok()),
                None => None,
            };
            if let Some(b) = b.and_then(|b| small(&b)) { let _ = self.edit_server(id, |m| m.icon = Some(b)); }
        }
        let mut pics: HashMap<String, Option<history::BlobId>> = HashMap::new();
        let mut out = Imported { server: id, ..Default::default() };
        for (f, _) in &plan.channels {
            let (ch, parent) = places[&f.discord];
            // (Forums have no messages of their own, only threads: the channel must be known all the same.)
            if let (Some(p), Some((pd, pname))) = (parent, &f.parent) { if *pd != 0 && !w.root.channels.iter().any(|c| c.discord == *pd) && !plan.channels.iter().any(|c| c.0.discord == *pd) { w.set_channel(p, *pd, pname, None, vec![])?; } }
            // What's already here, with the new export over it.
            let mut all: BTreeMap<u64, (Person, OldMsg)> = w.read_channel(f.discord)?.into_iter().map(|m| (m.1.id, m)).collect();
            let mut err = None;
            for path in &f.files {
                let places = Places::of(path, &plan.media);
                let r = read(path, &mut |_, m| {
                    if pr.stop.load(Relaxed) { return false; }
                    let Some((mut who, mut m)) = convert(m, &places, &names) else { return true };
                    pr.msgs.fetch_add(1, Relaxed);
                    let old = all.get(&m.id);
                    if let Some(u) = who.avatar_url.as_deref().and_then(local_mark).map(String::from) {
                        who.avatar = *pics.entry(u.clone()).or_insert_with(|| std::fs::read(&u).ok().and_then(|b| small(&b)).and_then(|b| w.put_bytes(&b).ok()));
                        who.avatar_url = None;
                    }
                    if let Some(o) = old { if who.avatar.is_none() { who.avatar = o.0.avatar; } }
                    for x in m.files.iter_mut() {
                        let o = old.and_then(|o| o.1.files.iter().find(|y| y.src == x.src));
                        let mark = x.url.as_deref().and_then(local_mark).map(PathBuf::from);
                        if let Some(l) = mark {
                            x.url = o.and_then(|o| o.url.clone());
                            match take_file(&l, x, &dir.join(safe_name(&f.name, "channel")), &mut w) {
                                Ok(()) => { pr.files.fetch_add(1, Relaxed); out.files += 1; }
                                Err(e) => { err = Some(e); return false; }
                            }
                        } else if let Some(o) = o {
                            if o.hash.is_some() { x.hash = o.hash; x.size = o.size; }
                            if x.url.is_none() { x.url = o.url.clone(); }
                        }
                    }
                    all.insert(m.id, (who, m));
                    true
                });
                if let Some(e) = err.take() { return Err(NodeError::other(format!("a file couldn't be copied: {e}"))); }
                stop()?;
                r.map_err(|e| NodeError::other(format!("{}: {e}", path.file_name().unwrap_or_default().to_string_lossy())))?;
            }
            // One picture of someone is enough for all their messages.
            let faces: HashMap<u64, history::BlobId> = all.values().filter_map(|m| Some((m.0.id, m.0.avatar?))).collect();
            for (who, _) in all.values_mut() { if who.avatar.is_none() { who.avatar = faces.get(&who.id).copied(); } }
            out.msgs += all.len() as u64;
            if parent.is_some() { out.threads += 1; } else { out.channels += 1; }
            w.set_channel(ch, f.discord, &f.name, parent, all.into_values().collect())?;
        }
        stop()?;
        self.history_commit(&w)?;
        Ok(out)
    }
    /// The channel for each export (made here if needed), and for a thread the one it's under.
    fn import_places(&self, id: ServerId, fresh: bool, plan: &Plan, w: &HistoryWriter) -> Result<HashMap<u64, (ChannelId, Option<ChannelId>)>, NodeError> {
        let have: HashSet<ChannelId> = { let st = self.inner.st(); st.servers.iter().find(|s| s.file.id() == id).map(|s| s.file.channels().into_iter().map(|c| c.id).collect()).unwrap_or_default() };
        let before = |d: u64| w.root.channels.iter().find(|c| c.discord == d).filter(|c| c.parent.is_some() || have.contains(&c.id)).map(|c| (c.id, c.parent));
        let mut out: HashMap<u64, (ChannelId, Option<ChannelId>)> = HashMap::new();
        let mut new: Vec<(Channel, String)> = vec![];
        for (f, to) in &plan.channels {
            if let Into_::Channel(c) = to {
                if !have.contains(c) { return Err(NodeError::other("that channel isn't there any more")); }
                // One channel holds one export: two would be mixed up.
                if w.root.channels.iter().any(|x| x.id == *c && x.discord != f.discord && x.count > 0) || out.values().any(|x| x.0 == *c) { return Err(NodeError::other(format!("another Discord channel is already in the one picked for #{}", f.name))); }
                out.insert(f.discord, (*c, None));
            } else if let Some(p) = before(f.discord) { out.insert(f.discord, p); }
            else if f.kind != Kind::Thread {
                let c = Channel { id: server::new_channel_id(), name: channel_name(&f.name, f.kind == Kind::Voice) };
                out.insert(f.discord, (c.id, None));
                new.push((c, f.category.clone()));
            }
        }
        let mut made: HashMap<u64, ChannelId> = HashMap::new();
        for (f, _) in &plan.channels {
            if out.contains_key(&f.discord) { continue; }
            let (pd, pname) = f.parent.clone().unwrap_or_default();
            let p = match out.get(&pd).map(|x| x.0).or_else(|| made.get(&pd).copied()).or_else(|| before(pd).map(|x| x.0)) {
                Some(p) => p,
                None => { let c = Channel { id: server::new_channel_id(), name: channel_name(if pname.is_empty() { "threads" } else { &pname }, false) }; let cid = c.id; new.push((c, String::new())); made.insert(pd, cid); cid }
            };
            out.insert(f.discord, (history::thread_id(&id, f.discord), Some(p)));
        }
        if new.is_empty() { return Ok(out); }
        // The server's own list holds 20 (older versions read that one); the rest go in the layout.
        let room = if fresh { server::MAX_CHANNELS } else { { let st = self.inner.st(); server::MAX_CHANNELS.saturating_sub(st.servers.iter().find(|s| s.file.id() == id).map_or(0, |s| s.file.meta.channels.len())) } };
        let l = self.server_layout(id).ok_or(NodeError::other("no such server"))?;
        if new.len() > room + 200usize.saturating_sub(l.channels.len()) { return Err(NodeError::other("a server holds up to 220 channels: pick fewer, or split them over two servers")); }
        let (first, rest) = new.split_at(new.len().min(room));
        if !first.is_empty() { self.edit_server(id, |m| { if fresh { m.channels.clear(); } m.channels.extend(first.iter().map(|c| c.0.clone())); })?; }
        self.edit_layout(id, |l| {
            l.channels.extend(rest.iter().map(|c| c.0.clone()));
            for (c, cat) in new.iter().filter(|c| !c.1.is_empty()) {
                let k = l.categories.iter().position(|x| &x.name == cat && x.channels.len() < 264);
                if let Some(k) = k { l.categories[k].channels.push(c.id); }
                else if l.categories.len() < 64 { l.categories.push(server::Category { id: server::new_channel_id(), name: cat.clone(), channels: vec![c.id] }); }
            }
        })?;
        Ok(out)
    }
}
/// A file that came with the export: hashed, and kept with this app's files (a second name for the
/// same file where the disk allows it, so it takes no extra room).
fn take_file(from: &Path, x: &mut OldFile, dir: &Path, w: &mut HistoryWriter) -> std::io::Result<()> {
    x.hash = Some(file_hash(from)?);
    x.size = std::fs::metadata(from)?.len();
    let id = x.att().id;
    if w.files.get(&id).map_or(false, |f| f.0.exists()) { return Ok(()); }
    std::fs::create_dir_all(dir)?;
    let to = crate::files::unique_path(dir, &safe_name(&x.name, "file"));
    if std::fs::hard_link(from, &to).is_err() { std::fs::copy(from, &to)?; }
    w.files.insert(id, (to, x.clone()));
    Ok(())
}
