//! Link previews (title / description / thumbnail / playable video) built from
//! page metadata (OpenGraph, Twitter cards, `<title>`).
//!
//! Privacy model: the SENDER builds the preview (over Tor, via a `HttpFetcher`)
//! and ships it inside the E2E message as `Payload::LinkPreview`. The receiver
//! never contacts the linked site just to render a card. A preview is small
//! (thumbnail <= `MAX_THUMB`) so it always fits a mailbox `SealedMessage`.
//! Actual video bytes are only ever fetched when the user presses play.
//!
//! This module is pure (no sockets, no UI): parsing, classification, URL safety.
use crate::{Error, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub const MAX_THUMB: usize = 24 * 1024;
pub const MAX_HTML: usize = 512 * 1024; // only the <head> matters; never read more
const MAX_FIELD: usize = 300;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub enum MediaKind {
    None,
    Image,
    /// Directly playable file (mp4/webm/...). `src` is what the player streams.
    Video { src: String, mime: String, width: Option<u32>, height: Option<u32> },
    /// Provider embed (YouTube etc.). Needs an embedded web view to play inline.
    Embed { player_url: String, width: Option<u32>, height: Option<u32> },
    Audio { src: String, mime: String },
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct LinkPreview {
    pub url: String,
    pub site: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    /// Absolute URL of the thumbnail, for display/debug only.
    pub image_url: Option<String>,
    /// Re-encoded thumbnail (JPEG/PNG/WebP/GIF), already size-capped.
    pub thumb: Option<Vec<u8>>,
    pub media: MediaKind,
}

impl LinkPreview {
    pub fn is_video(&self) -> bool { matches!(self.media, MediaKind::Video { .. } | MediaKind::Embed { .. }) }
    pub fn validate(&self) -> Result<()> {
        if self.thumb.as_ref().map_or(false, |t| t.len() > MAX_THUMB) { return Err(Error::Image("thumbnail too large")); }
        check_public_url(&self.url)?;
        Ok(())
    }
}

/// Network access is injected so the same code runs over Tor (reaper-tor),
/// a test double, or a direct connection if the user opted in.
#[async_trait]
pub trait HttpFetcher: Send + Sync {
    /// GET `url`, follow at most a few redirects (re-checking `check_public_url`
    /// on each hop), and return `(content_type, body)` truncated to `max_bytes`.
    async fn get(&self, url: &str, max_bytes: usize) -> Result<(String, Vec<u8>)>;
}

/// Find http(s) URLs in message text. Trailing punctuation is trimmed.
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for tok in text.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"') {
        let Some(start) = tok.find("http://").or_else(|| tok.find("https://")) else { continue };
        let mut u = &tok[start..];
        while let Some(c) = u.chars().last() {
            let unbalanced_paren = c == ')' && u.matches(')').count() > u.matches('(').count();
            if matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | ']' | '}') || unbalanced_paren { u = &u[..u.len() - 1]; } else { break; }
        }
        if u.len() > "https://x".len() && !out.iter().any(|x| x == u) { out.push(u.to_string()); }
    }
    out
}

/// Refuse anything that could make the fetcher hit local/private services
/// (SSRF) or leak credentials. Hostnames are checked here; the fetcher must
/// also re-check resolved IPs, and every redirect hop.
pub fn check_public_url(url: &str) -> Result<()> {
    let bad = |m: &'static str| Error::FriendString(m);
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).ok_or(bad("not an http(s) url"))?;
    let authority = rest.split(|c| c == '/' || c == '?' || c == '#').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') { return Err(bad("credentials or empty host in url")); }
    let host = if let Some(h) = authority.strip_prefix('[') { h.split(']').next().unwrap_or("") } else { authority.rsplit_once(':').map_or(authority, |(h, p)| if p.chars().all(|c| c.is_ascii_digit()) { h } else { authority }) };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") || !host.contains(|c: char| c == '.' || c == ':') {
        return Err(bad("local host not allowed"));
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() { if !is_public_ip(&ip) { return Err(bad("private address not allowed")); } }
    else if host.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'x') { return Err(bad("numeric host not allowed")); } // 2130706433, 0x7f.1 tricks
    Ok(())
}

pub fn is_public_ip(ip: &std::net::IpAddr) -> bool {
    use std::net::IpAddr::*;
    match ip {
        V4(a) => !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_broadcast() || a.is_unspecified() || a.is_documentation()
            || a.octets()[0] == 0 || (a.octets()[0] == 100 && (a.octets()[1] & 0xc0) == 64) || a.octets()[0] >= 224),
        V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() { return is_public_ip(&V4(v4)); }
            let s = a.segments();
            !(a.is_loopback() || a.is_unspecified() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80 || a.is_multicast())
        }
    }
}

/// Classify a URL on its own (no network): direct media file or known provider.
pub fn classify_url(url: &str) -> MediaKind {
    let path = url.split(|c| c == '?' || c == '#').next().unwrap_or(url).to_ascii_lowercase();
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "mp4" | "m4v" => MediaKind::Video { src: url.into(), mime: "video/mp4".into(), width: None, height: None },
        "webm" => MediaKind::Video { src: url.into(), mime: "video/webm".into(), width: None, height: None },
        "mov" => MediaKind::Video { src: url.into(), mime: "video/quicktime".into(), width: None, height: None },
        "mkv" => MediaKind::Video { src: url.into(), mime: "video/x-matroska".into(), width: None, height: None },
        "mp3" => MediaKind::Audio { src: url.into(), mime: "audio/mpeg".into() },
        "ogg" | "opus" => MediaKind::Audio { src: url.into(), mime: "audio/ogg".into() },
        "wav" => MediaKind::Audio { src: url.into(), mime: "audio/wav".into() },
        "png" | "jpg" | "jpeg" | "gif" | "webp" => MediaKind::Image,
        _ => youtube_id(url).map_or(MediaKind::None, |id| MediaKind::Embed { player_url: format!("https://www.youtube-nocookie.com/embed/{id}"), width: Some(1280), height: Some(720) }),
    }
}

fn youtube_id(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    let ok = |s: &str| (s.len() == 11 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then(|| s.to_string());
    match host {
        "youtu.be" => ok(tail.split(|c| c == '?' || c == '#' || c == '/').next()?),
        "youtube.com" | "music.youtube.com" => {
            if let Some(r) = tail.strip_prefix("shorts/").or_else(|| tail.strip_prefix("embed/")).or_else(|| tail.strip_prefix("live/")) { return ok(r.split(|c| c == '?' || c == '#' || c == '/').next()?); }
            let q = tail.strip_prefix("watch?")?.split('#').next()?;
            q.split('&').find_map(|kv| kv.strip_prefix("v=")).and_then(ok)
        }
        _ => None,
    }
}

/// Build a preview from fetched HTML. `thumb` is filled by the caller (fetch
/// `image_url`, re-encode small, <= MAX_THUMB). Only `<head>` is inspected.
pub fn parse_html(page_url: &str, html: &str) -> LinkPreview {
    let head_end = html.to_ascii_lowercase().find("</head>").unwrap_or(html.len().min(MAX_HTML));
    let head = &html[..floor_boundary(html, head_end)];
    let lower = head.to_ascii_lowercase();
    let mut metas: Vec<(String, String)> = vec![];
    let mut i = 0;
    while let Some(p) = lower[i..].find("<meta") {
        let s = i + p;
        let Some(e) = lower[s..].find('>') else { break };
        let tag = &head[s..s + e];
        let key = attr(tag, "property").or_else(|| attr(tag, "name")).map(|k| k.to_ascii_lowercase());
        if let (Some(k), Some(v)) = (key, attr(tag, "content")) {
            let v = decode_entities(v.trim());
            if !v.is_empty() { metas.push((k, v)); }
        }
        i = s + e;
    }
    // First match in priority order wins (og:* before twitter:* before plain).
    let get = |keys: &[&str]| keys.iter().find_map(|k| metas.iter().find(|(mk, _)| mk == k).map(|(_, v)| v.clone()));
    let title = get(&["og:title", "twitter:title"]).or_else(|| {
        let (a, b) = (lower.find("<title")?, lower.find("</title>")?);
        let gt = lower[a..b].find('>')?;
        Some(decode_entities(head[a + gt + 1..b].trim())).filter(|t| !t.is_empty())
    });
    let description = get(&["og:description", "twitter:description", "description"]);
    let image_url = get(&["og:image", "og:image:url", "og:image:secure_url", "twitter:image", "twitter:image:src"]).map(|u| resolve(page_url, &u));
    let dim = |keys: &[&str]| get(keys).and_then(|v| v.parse::<u32>().ok());
    let (vw, vh) = (dim(&["og:video:width", "twitter:player:width"]), dim(&["og:video:height", "twitter:player:height"]));

    let mut media = classify_url(page_url);
    if matches!(media, MediaKind::None) {
        if let Some(v) = get(&["og:video:secure_url", "og:video:url", "og:video", "twitter:player:stream"]).map(|u| resolve(page_url, &u)) {
            let declared = get(&["og:video:type"]).unwrap_or_default();
            match classify_url(&v) {
                MediaKind::Video { src, mime, .. } => media = MediaKind::Video { src, mime: if declared.starts_with("video/") { declared } else { mime }, width: vw, height: vh },
                _ if declared.starts_with("video/") => media = MediaKind::Video { src: v, mime: declared, width: vw, height: vh },
                _ => media = MediaKind::Embed { player_url: v, width: vw, height: vh }, // text/html player page
            }
        } else if let Some(p) = get(&["twitter:player"]).map(|u| resolve(page_url, &u)) {
            if p.starts_with("https://") { media = MediaKind::Embed { player_url: p, width: vw, height: vh }; }
        }
    }
    LinkPreview { url: page_url.into(), site: get(&["og:site_name"]).or_else(|| host_of(page_url)), title: title.map(clip), description: description.map(clip), image_url, thumb: None, media }
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(p) = lower[from..].find(name) {
        let s = from + p;
        let before_ok = s == 0 || lower.as_bytes()[s - 1].is_ascii_whitespace();
        let after = tag[s + name.len()..].trim_start();
        if before_ok && after.starts_with('=') {
            let v = after[1..].trim_start();
            let (q, body) = match v.chars().next()? { c @ ('"' | '\'') => (Some(c), &v[1..]), _ => (None, v) };
            let end = match q { Some(c) => body.find(c)?, None => body.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(body.len()) };
            return Some(body[..end].to_string());
        }
        from = s + name.len();
    }
    None
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else { out.push('&'); rest = &rest[1..]; continue };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'), "quot" => Some('"'), "apos" | "#39" => Some('\''), "nbsp" => Some(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch { Some(c) => { out.push(c); rest = &rest[end + 1..]; } None => { out.push('&'); rest = &rest[1..]; } }
    }
    out.push_str(rest);
    out
}

fn clip(s: String) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= MAX_FIELD { s } else { s.chars().take(MAX_FIELD - 1).collect::<String>() + "…" }
}
fn floor_boundary(s: &str, mut i: usize) -> usize { i = i.min(s.len()); while !s.is_char_boundary(i) { i -= 1; } i }

fn host_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    Some(rest.split(|c| c == '/' || c == '?' || c == '#').next()?.trim_start_matches("www.").to_string())
}

/// Resolve a possibly relative/protocol-relative URL against the page URL.
pub fn resolve(base: &str, u: &str) -> String {
    let u = u.trim();
    if u.starts_with("http://") || u.starts_with("https://") { return u.into(); }
    let scheme = if base.starts_with("http://") { "http:" } else { "https:" };
    if u.starts_with("//") { return format!("{scheme}{u}"); }
    let after = &base[scheme.len() + 2..];
    let host_end = after.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(after.len());
    let origin = format!("{scheme}//{}", &after[..host_end]);
    if u.starts_with('/') { return format!("{origin}{u}"); }
    let path = after[host_end..].split(|c| c == '?' || c == '#').next().unwrap_or("");
    let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
    format!("{origin}{dir}{u}")
}

/// Fetch + parse. Thumbnail fetching/re-encoding is left to the caller
/// (reaper-media has the image codecs): fill `preview.thumb` afterwards.
pub async fn fetch_preview(f: &dyn HttpFetcher, url: &str) -> Result<LinkPreview> {
    check_public_url(url)?;
    // Opening an onion page is something people are asked about first, so nothing visits it on its own.
    if host_of(url).map_or(false, |h| h.split(':').next().unwrap_or("").trim_end_matches('.').to_ascii_lowercase().ends_with(".onion")) { return Err(Error::FriendString("no previews for onion pages")); }
    match classify_url(url) {
        // A bare media/image URL has no metadata page; don't download the file itself.
        k @ (MediaKind::Image | MediaKind::Video { .. } | MediaKind::Audio { .. }) => {
            return Ok(LinkPreview { url: url.into(), site: host_of(url), title: url.rsplit('/').next().map(|s| s.split('?').next().unwrap_or(s).to_string()).filter(|s| !s.is_empty()), description: None, image_url: matches!(k, MediaKind::Image).then(|| url.to_string()), thumb: None, media: k });
        }
        _ => {}
    }
    let (ctype, body) = f.get(url, MAX_HTML).await?;
    if !ctype.to_ascii_lowercase().contains("html") { return Err(Error::Image("not an html page")); }
    Ok(parse_html(url, &String::from_utf8_lossy(&body)))
}
