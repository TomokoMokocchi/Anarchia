//! Embedded players for trusted video sites, like Discord does: the site's own player (YouTube,
//! Vimeo, ...) runs in a small web view placed over the link preview. No yt-dlp, no ffmpeg.
//!
//! The web view is the system's (Edge WebView2 on Windows, part of Windows 10/11). It loads only a
//! tiny local page (served by Anarchia itself on `https://anarchia.player/`) holding the site's
//! embed iframe; the site sees your IP address when it plays, same as watching it in a browser.
//! Anything the player tries to open (channel links, "watch on YouTube") goes to your real browser.
//! Untrusted sites never get here: they're previewed with ffmpeg after you OK it.
use eframe::egui;
use std::borrow::Cow;
use std::sync::Arc;

/// (site name, embed URL) for a page on a trusted video site; None = not trusted / not a video.
pub fn trusted_embed(page_url: &str) -> Option<(&'static str, String)> {
    let rest = page_url.strip_prefix("https://").or_else(|| page_url.strip_prefix("http://"))?;
    let (host, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.trim_start_matches("www.").trim_start_matches("m.").to_ascii_lowercase();
    let path = tail.split(['?', '#']).next().unwrap_or("");
    let query = tail.split_once('?').map(|(_, q)| q.split('#').next().unwrap_or("")).unwrap_or("");
    let param = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('='))).map(String::from);
    let id_ok = |s: &str| !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let seg = |n: usize| path.split('/').filter(|s| !s.is_empty()).nth(n).map(String::from);
    let t = param("t").or_else(|| param("start")).and_then(|t| t.trim_end_matches('s').parse::<u32>().ok());
    match host.as_str() {
        "youtube.com" | "music.youtube.com" | "youtu.be" | "youtube-nocookie.com" => {
            let id = if host == "youtu.be" { seg(0) }
                else if matches!(seg(0).as_deref(), Some("shorts" | "embed" | "live")) { seg(1) }
                else { param("v") };
            let id = id.filter(|i| i.len() == 11 && id_ok(i))?;
            let start = t.map(|s| format!("&start={s}")).unwrap_or_default();
            Some(("YouTube", format!("https://www.youtube-nocookie.com/embed/{id}?autoplay=1&rel=0&playsinline=1{start}")))
        }
        "vimeo.com" | "player.vimeo.com" => {
            let id = path.split('/').rev().find(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))?.to_string();
            Some(("Vimeo", format!("https://player.vimeo.com/video/{id}?autoplay=1")))
        }
        "dailymotion.com" | "dai.ly" => {
            let id = if host == "dai.ly" { seg(0) } else if seg(0).as_deref() == Some("video") { seg(1) } else { None };
            let id = id.map(|i| i.split('_').next().unwrap_or("").to_string()).filter(|i| id_ok(i))?;
            Some(("Dailymotion", format!("https://www.dailymotion.com/embed/video/{id}?autoplay=1")))
        }
        "streamable.com" => {
            let id = seg(0).filter(|i| id_ok(i) && i != "e")?;
            Some(("Streamable", format!("https://streamable.com/e/{id}?autoplay=1")))
        }
        "x.com" | "twitter.com" | "mobile.twitter.com" | "fxtwitter.com" | "vxtwitter.com" => {
            // /<user>/status/<id>
            let id = (seg(1).as_deref() == Some("status")).then(|| seg(2)).flatten().filter(|i| i.chars().all(|c| c.is_ascii_digit()) && i.len() <= 25)?;
            Some(("X", format!("https://platform.twitter.com/embed/Tweet.html?id={id}&theme=dark&dnt=true")))
        }
        "instagram.com" => {
            let kind = seg(0)?;
            let kind = match kind.as_str() { "p" => "p", "reel" | "reels" => "reel", "tv" => "tv", _ => return None };
            let code = seg(1).filter(|i| id_ok(i))?;
            Some(("Instagram", format!("https://www.instagram.com/{kind}/{code}/embed/")))
        }
        "tiktok.com" => {
            // /@user/video/<id>
            let id = (seg(1).as_deref() == Some("video")).then(|| seg(2)).flatten().filter(|i| i.chars().all(|c| c.is_ascii_digit()) && i.len() <= 25)?;
            Some(("TikTok", format!("https://www.tiktok.com/embed/v2/{id}")))
        }
        "facebook.com" | "fb.watch" => {
            let video = host == "fb.watch" || path.contains("/videos/") || path.starts_with("watch") || path.starts_with("reel/");
            if !video { return None; }
            let href: String = page_url.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
            Some(("Facebook", format!("https://www.facebook.com/plugins/video.php?href={href}&show_text=false&autoplay=true")))
        }
        "reddit.com" | "old.reddit.com" | "new.reddit.com" => {
            // /r/<sub>/comments/<id>/...
            let (sub, id) = match (seg(0), seg(1), seg(2), seg(3)) { (Some(r), Some(sub), Some(c), Some(id)) if r == "r" && c == "comments" && id_ok(&sub) && id_ok(&id) => (sub, id), _ => return None };
            Some(("Reddit", format!("https://embed.reddit.com/r/{sub}/comments/{id}/?embed=true&theme=dark")))
        }
        "twitch.tv" | "clips.twitch.tv" => {
            let p = "parent=anarchia.player";
            if host == "clips.twitch.tv" { return seg(0).filter(|i| id_ok(i)).map(|c| ("Twitch", format!("https://clips.twitch.tv/embed?clip={c}&{p}"))); }
            match (seg(0), seg(1), seg(2)) {
                (Some(v), Some(id), _) if v == "videos" && id_ok(&id) => Some(("Twitch", format!("https://player.twitch.tv/?video={id}&{p}"))),
                (Some(_), Some(c), Some(clip)) if c == "clip" && id_ok(&clip) => Some(("Twitch", format!("https://clips.twitch.tv/embed?clip={clip}&{p}"))),
                (Some(ch), None, _) if id_ok(&ch) => Some(("Twitch", format!("https://player.twitch.tv/?channel={ch}&{p}"))),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Hosts the player page may load (everything else opens in the real browser).
fn allowed(url: &str) -> bool {
    let host = url.split("://").nth(1).unwrap_or("").split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
    ["anarchia.player", "localhost", "youtube-nocookie.com", "youtube.com", "googlevideo.com", "ytimg.com", "google.com", "gstatic.com", "doubleclick.net", "vimeo.com", "vimeocdn.com",
     "dailymotion.com", "dmcdn.net", "streamable.com", "twitch.tv", "ttvnw.net", "jtvnw.net",
     "twitter.com", "x.com", "twimg.com", "instagram.com", "cdninstagram.com", "facebook.com", "facebook.net", "fbcdn.net",
     "tiktok.com", "tiktokcdn.com", "tiktokcdn-us.com", "tiktokv.com", "ttwstatic.com", "byteimg.com", "ibyteimg.com",
     "reddit.com", "redditmedia.com", "redditstatic.com", "redd.it"]
        .iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Portrait players (posts, reels, short videos) get a taller box.
pub fn tall_site(site: &str) -> bool { matches!(site, "X" | "Instagram" | "TikTok" | "Reddit") }

/// What the embedded player shows.
#[derive(Clone)]
pub enum Content {
    /// A site's own player page (iframe).
    Embed(String),
    /// A direct video/audio link (the system's web view decodes it: mp4, webm, mp3, ...).
    Remote { url: String, audio: bool },
    /// A file on this computer (an attachment), served to the player with seeking.
    File { path: std::path::PathBuf, audio: bool },
    /// The Media tab: a whole page that asks for what it shows.
    Feed(Arc<crate::ui_media::Feed>),
}

/// Audio files the player handles (by extension), and the type to serve them as.
pub fn media_mime(name: &str) -> Option<(&'static str, bool)> {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    Some(match ext.as_str() {
        "mp4" | "m4v" => ("video/mp4", false), "webm" => ("video/webm", false), "mov" => ("video/quicktime", false), "mkv" => ("video/x-matroska", false), "ogv" => ("video/ogg", false),
        "mp3" => ("audio/mpeg", true), "m4a" | "aac" => ("audio/mp4", true), "ogg" | "oga" | "opus" => ("audio/ogg", true), "wav" => ("audio/wav", true), "flac" => ("audio/flac", true),
        _ => return None,
    })
}

fn esc(s: &str) -> String { s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;") }

/// Custom audio player markup (play/pause, seek slider, time). `__SRC__` is replaced with the source.
const AUDIO_PLAYER: &str = r#"<!doctype html><html><head><meta charset="utf-8"><style>
html,body{margin:0;height:100%;background:#2b2d31;color:#dbdee1;font-family:sans-serif;overflow:hidden;display:flex;align-items:center;justify-content:center}
.p{display:flex;align-items:center;gap:10px;width:100%;box-sizing:border-box;padding:0 14px}
#pp{background:#5865f2;border:none;color:#fff;width:40px;height:40px;border-radius:50%;font-size:15px;cursor:pointer;flex:none}
#seek{flex:1;height:6px;accent-color:#5865f2;cursor:pointer}
#t{font-size:12px;color:#949ba4;flex:none;min-width:88px;text-align:right}
</style></head>
<body>
<div class="p"><button id="pp">&#9654;</button><input id="seek" type="range" min="0" max="1000" value="0"><span id="t">0:00 / 0:00</span></div>
<audio id="a" src="__SRC__" autoplay></audio>
<script>
var a=document.getElementById('a'),pp=document.getElementById('pp'),seek=document.getElementById('seek'),t=document.getElementById('t'),drag=false;
function fmt(s){s=Math.floor(s||0);return Math.floor(s/60)+':'+('0'+(s%60)).slice(-2);}
pp.onclick=function(){a.paused?a.play():a.pause();};
a.addEventListener('play',function(){pp.innerHTML='&#10073;&#10073;';});
a.addEventListener('pause',function(){pp.innerHTML='&#9654;';});
a.addEventListener('timeupdate',function(){if(!drag&&a.duration){seek.value=1000*a.currentTime/a.duration;}t.textContent=fmt(a.currentTime)+' / '+fmt(a.duration);});
seek.addEventListener('input',function(){drag=true;});
seek.addEventListener('change',function(){if(a.duration){a.currentTime=a.duration*seek.value/1000;}drag=false;});
</script>
</body></html>"#;

/// The player page for a direct video/audio source.
fn media_page(src: &str, audio: bool) -> String {
    let src = esc(src);
    if audio {
        // A custom audio player: WebView2 (Windows) and WebKitGTK (the Linux VM) render the native
        // <audio controls> bar inconsistently — Windows showed no controls at all, the VM only a
        // play button with no seek bar. This draws our own play/pause, seek slider and time so every
        // platform gets the same full controls.
        return AUDIO_PLAYER.replace("__SRC__", &src);
    }
    {
        format!(r#"<!doctype html><html><head><meta charset="utf-8"><style>html,body{{margin:0;height:100%;background:#000;overflow:hidden}}video{{width:100%;height:100%;background:#000}}</style></head>
<body><video src="{src}" controls autoplay playsinline></video></body></html>"#)
    }
}

/// Files the player may read, by number (only what was opened in the player).
static FILES: std::sync::Mutex<Vec<(u64, std::path::PathBuf)>> = std::sync::Mutex::new(Vec::new());
static FILE_NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
fn share_file(p: &std::path::Path) -> u64 {
    let n = FILE_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut f = FILES.lock().unwrap();
    if f.len() > 16 { f.remove(0); }
    f.push((n, p.to_path_buf()));
    n
}
/// Status, headers, body.
pub type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);
/// The Media feed on screen, for `/m/<its secret>/…`. Anything else on this computer can reach the
/// local page server, so without the secret there's nothing to see.
static FEED: std::sync::Mutex<Option<Arc<crate::ui_media::Feed>>> = std::sync::Mutex::new(None);
fn feed_response(target: &str, range: Option<&str>, body: &[u8]) -> Option<Answer> {
    let (key, rest) = target.strip_prefix("/m/")?.split_once('/')?;
    let f = FEED.lock().unwrap().clone().filter(|f| f.key == key)?;
    Some(f.answer(rest, range, body))
}

/// A served file: (status, headers, body). Range requests get one chunk at a time (seeking).
fn file_response(n: u64, range: Option<&str>) -> Answer {
    let Some(path) = FILES.lock().unwrap().iter().find(|(k, _)| *k == n).map(|(_, p)| p.clone()) else { return (404, vec![], vec![]) };
    serve_path(&path, range)
}
pub fn serve_path(path: &std::path::Path, range: Option<&str>) -> Answer {
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: u64 = 4 * 1024 * 1024;
    let Ok(mut f) = std::fs::File::open(&path) else { return (404, vec![], vec![]) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mime = media_mime(&path.to_string_lossy()).map(|m| m.0).unwrap_or("application/octet-stream");
    let (start, want_end) = range.and_then(|r| r.trim().strip_prefix("bytes=")).and_then(|r| r.split(',').next()).and_then(|r| {
        let (a, b) = r.split_once('-')?;
        let a: u64 = a.trim().parse().ok()?;
        Some((a, b.trim().parse::<u64>().ok()))
    }).unwrap_or((0, None));
    if len > 0 && start >= len { return (416, vec![("Content-Range", format!("bytes */{len}"))], vec![]); }
    let end = want_end.unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1)).min(start + CHUNK - 1);
    let mut buf = vec![0u8; (end + 1).saturating_sub(start) as usize];
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut buf).is_err() { return (500, vec![], vec![]); }
    let partial = range.is_some() || end + 1 < len;
    let mut h = vec![("Content-Type", mime.to_string()), ("Accept-Ranges", "bytes".to_string()), ("Cache-Control", "no-store".to_string())];
    if partial { h.push(("Content-Range", format!("bytes {start}-{end}/{len}"))); }
    (if partial { 206 } else { 200 }, h, buf)
}

fn page(embed: &str) -> String {
    let src = embed.replace('&', "&amp;").replace('"', "&quot;");
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="referrer" content="strict-origin-when-cross-origin">
<style>html,body{{margin:0;height:100%;background:#000;overflow:hidden}}iframe{{border:0;width:100%;height:100%}}</style></head>
<body><iframe src="{src}" allow="autoplay; encrypted-media; picture-in-picture; fullscreen" allowfullscreen referrerpolicy="strict-origin-when-cross-origin"></iframe></body></html>"#)
}

/// Serves player pages on http://localhost:<port>/p/<n> (started on first use, one thread).
fn local_page(html: String) -> Result<String, String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static PAGES: OnceLock<(u16, Mutex<HashMap<u64, String>>)> = OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let srv = match PAGES.get() {
        Some(s) => s,
        None => {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("player page server: {e}"))?;
            let port = l.local_addr().map_err(|e| e.to_string())?.port();
            let _ = PAGES.set((port, Mutex::new(HashMap::new())));
            std::thread::Builder::new().name("player-pages".into()).spawn(move || {
                // (A thread each: browsers open connections ahead of time and say nothing on them.)
                for c in l.incoming().flatten() { let _ = std::thread::Builder::new().name("player-page".into()).spawn(move || local_answer(c, |n| PAGES.get().and_then(|s| s.1.lock().unwrap().get(&n).cloned()))); }
            }).map_err(|e| e.to_string())?;
            PAGES.get().unwrap()
        }
    };
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut m = srv.1.lock().unwrap();
    if m.len() > 32 { m.clear(); }
    m.insert(n, html);
    Ok(format!("http://localhost:{}/p/{n}", srv.0))
}
fn local_answer(c: std::net::TcpStream, page: impl Fn(u64) -> Option<String>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(20)));
    let mut rd = BufReader::new((&c).take(256 * 1024));
    let mut line = String::new();
    if rd.read_line(&mut line).is_err() { return; }
    let (mut range, mut len) = (None, 0usize);
    loop {
        let mut h = String::new();
        if rd.read_line(&mut h).map_or(true, |n| n == 0) || h.trim().is_empty() { break; }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("range") { range = Some(v.trim().to_string()); }
            if k.trim().eq_ignore_ascii_case("content-length") { len = v.trim().parse().unwrap_or(0); }
        }
    }
    let mut sent = vec![0u8; len.min(64 * 1024)];
    if rd.read_exact(&mut sent).is_err() { return; }
    let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let (code, headers, body) = feed_response(&target, range.as_deref(), &sent)
        .or_else(|| target.strip_prefix("/f/").and_then(|x| x.parse::<u64>().ok()).map(|n| file_response(n, range.as_deref())))
        .or_else(|| target.strip_prefix("/p/").and_then(|x| x.parse().ok()).and_then(|n| page(n)).map(html_answer))
        .unwrap_or((404, vec![], vec![]));
    let mut c = &c;
    let mut head = format!("HTTP/1.1 {code} {}\r\nContent-Length: {}\r\nConnection: close\r\n", if code < 300 { "OK" } else { "Error" }, body.len());
    for (k, v) in headers { head.push_str(&format!("{k}: {v}\r\n")); }
    head.push_str("\r\n");
    let _ = c.write_all(head.as_bytes()).and_then(|_| c.write_all(&body));
}
pub fn html_answer(b: String) -> Answer { (200, vec![("Content-Type", "text/html; charset=utf-8".into()), ("Cache-Control", "no-store".into())], b.into_bytes()) }
/// Show this feed at its own address on the local page server.
fn local_feed(f: &Arc<crate::ui_media::Feed>) -> Result<String, String> {
    *FEED.lock().unwrap() = Some(f.clone());
    let any = local_page(String::new())?;
    Ok(format!("{}/m/{}/", any.split("/p/").next().unwrap_or(""), f.key))
}
/// Where the player reads a shared file: `/f/<n>` on the same origin as its page.
fn file_url(n: u64) -> String { format!("/f/{n}") }


// The phones (Android's WebView, iOS's WKWebView via AnarchiaGlue.m) open the player in Anarchia's
// own full-screen web window, driven through `platform::open_web`/`web_open`/`close_sign_in`. Cloud
// sign-in uses that same window via `platform::open_sign_in`, so the embedded `SignInView` (a child
// web view, desktop only) is never built here.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub use self::phone::*;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod phone {
    use eframe::egui;
    const NOT_YET: &str = "The embedded sign-in view isn't used on phones (the web window is).";
    pub struct SignInView { pub url: String }
    impl SignInView {
        pub fn new<W>(_w: &W, _url: &str, _data: &std::path::Path) -> Result<SignInView, String> { Err(NOT_YET.into()) }
        pub fn load(&self, _url: &str) {}
        pub fn place(&self, _r: egui::Rect, _ppp: f32) {}
    }
    /// Phones: the player opens in Anarchia's own web window (full screen, "Close" / back to leave),
    /// with the page from the local page server (a real origin, so YouTube's embeds play).
    pub struct WebPlayer { pub key: crate::FsKey, opened: std::time::Instant }
    impl WebPlayer {
        pub fn new<W>(_w: &W, key: crate::FsKey, content: super::Content, _ctx: egui::Context) -> Result<WebPlayer, String> {
            if let super::Content::Feed(f) = &content {
                crate::platform::open_web(&super::local_feed(f)?);
                return Ok(WebPlayer { key, opened: std::time::Instant::now() });
            }
            let html = match &content {
                super::Content::Embed(u) => super::page(&u.replace("parent=anarchia.player", "parent=localhost")),
                super::Content::Remote { url, audio } => super::media_page(url, *audio),
                super::Content::File { path, audio } => super::media_page(&super::file_url(super::share_file(path)), *audio),
                super::Content::Feed(_) => String::new(),
            };
            let url = super::local_page(html)?;
            crate::platform::open_web(&url);
            Ok(WebPlayer { key, opened: std::time::Instant::now() })
        }
        pub fn place(&mut self, _rect: Option<egui::Rect>, _ppp: f32) {}
        /// Still on screen (the user hasn't closed the window). The first moments count as open: the
        /// web window shows a little later.
        pub fn is_open(&self) -> bool { self.opened.elapsed() < std::time::Duration::from_secs(3) || crate::platform::web_open() }
    }
    impl Drop for WebPlayer { fn drop(&mut self) { crate::platform::close_sign_in(); } }
}
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use self::web::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod web {
use super::*;
/// A small browser inside Anarchia for cloud sign-in (the VM has no other browser). The provider's
/// redirect back to 127.0.0.1 then reaches Anarchia's own listener on this same machine.
pub struct SignInView { view: wry::WebView, pub url: String, _ctx: Box<wry::WebContext> }
impl SignInView {
    pub fn new(window: &impl wry::raw_window_handle::HasWindowHandle, url: &str, data: &std::path::Path) -> Result<SignInView, String> {
        // Kept on disk: a Google sign-in done here is still there next time.
        let mut ctx = Box::new(wry::WebContext::new(Some(data.to_path_buf())));
        // Opened blank: the page loads only after the cookie settings below are in place (it used
        // to start loading first, so Google's picker could come up before cookies were allowed).
        let view = wry::WebViewBuilder::new_with_web_context(&mut ctx)
            .with_url("about:blank")
            .with_bounds(wry::Rect { position: wry::dpi::LogicalPosition::new(0, 0).into(), size: wry::dpi::LogicalSize::new(1, 1).into() })
            .with_visible(false)
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .build_as_child(window).map_err(|e| format!("couldn't open the sign-in window: {e}"))?;
        // Google's picker is an iframe from Google inside a 127.0.0.1 page: it needs Google's
        // cookies there, which WebKit blocks by default (third-party cookies / tracking prevention).
        #[cfg(target_os = "linux")]
        {
            use webkit2gtk::{CookieManagerExt, WebContextExt, WebViewExt, WebsiteDataManagerExt};
            use wry::WebViewExtUnix;
            if let Some(dm) = view.webview().context().and_then(|c| c.website_data_manager()) {
                dm.set_itp_enabled(false);
                if let Some(cm) = dm.cookie_manager() { cm.set_accept_policy(webkit2gtk::CookieAcceptPolicy::Always); }
            }
        }
        view.load_url(url).map_err(|e| format!("couldn't open the sign-in window: {e}"))?;
        Ok(SignInView { view, url: url.to_string(), _ctx: ctx })
    }
    /// Go somewhere else in the same window (Google sign-in, then back).
    pub fn load(&self, url: &str) { let _ = self.view.load_url(url); }
    pub fn place(&self, r: egui::Rect, ppp: f32) {
        let pos = wry::dpi::PhysicalPosition::new((r.min.x * ppp).round() as i32, (r.min.y * ppp).round() as i32);
        let size = wry::dpi::PhysicalSize::new((r.width() * ppp).round().max(1.0) as u32, (r.height() * ppp).round().max(1.0) as u32);
        let _ = self.view.set_bounds(wry::Rect { position: pos.into(), size: size.into() });
        let _ = self.view.set_visible(true);
    }
}

/// A page of our own that works on one local file (`__SRC__` in it), to be built as a child web view.
#[cfg(any(windows, target_os = "macos"))]
pub fn page_with_file(html: String, file: &std::path::Path) -> Result<wry::WebViewBuilder<'static>, String> {
    let html = html.replace("__SRC__", &file_url(share_file(file)));
    let start = if cfg!(windows) { "https://anarchia.player/".to_string() } else { local_page(html.clone())? };
    let b = wry::WebViewBuilder::new()
        .with_custom_protocol("anarchia".into(), move |_id, req| {
            if let Some(n) = req.uri().path().strip_prefix("/f/").and_then(|x| x.parse::<u64>().ok()) {
                let range = req.headers().get("range").and_then(|v| v.to_str().ok()).map(String::from);
                let (code, headers, body) = file_response(n, range.as_deref());
                let mut b = wry::http::Response::builder().status(code);
                for (k, v) in headers { b = b.header(k, v); }
                return b.body(Cow::Owned(body)).unwrap();
            }
            wry::http::Response::builder().header("Content-Type", "text/html; charset=utf-8").body(Cow::Owned(html.clone().into_bytes())).unwrap()
        })
        .with_url(&start)
        .with_autoplay(true)
        .with_navigation_handler(|u| u.starts_with("https://anarchia.player") || u.starts_with("http://localhost:") || u.starts_with("anarchia:") || u.starts_with("about:") || u.starts_with("blob:"))
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny);
    #[cfg(windows)]
    let b = { use wry::WebViewBuilderExtWindows; b.with_https_scheme(true) };
    Ok(b)
}

/// One running embedded player.
pub struct WebPlayer { view: wry::WebView, pub key: crate::FsKey, shown: bool }

impl WebPlayer {
    pub fn new(window: &impl wry::raw_window_handle::HasWindowHandle, key: crate::FsKey, content: Content, ctx: egui::Context) -> Result<WebPlayer, String> {
        // Not Windows: the page comes from a small server on localhost (YouTube refuses embeds on a
        // page without a real http(s) origin: "Error 153"), and Twitch needs that host as `parent`.
        // The player's own site may load too (players from any site that declares one).
        let host_of = |u: &str| u.split("://").nth(1).unwrap_or("").split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
        let site_domain = |u: &str| { let h = host_of(u); let parts: Vec<&str> = h.split('.').collect(); if parts.len() >= 2 { parts[parts.len() - 2..].join(".") } else { h } };
        let (html, extra) = match &content {
            Content::Embed(u) => {
                let u = if cfg!(windows) { u.clone() } else { u.replace("parent=anarchia.player", "parent=localhost") };
                (page(&u), Some(site_domain(&u)))
            }
            Content::Remote { url, audio } => (media_page(url, *audio), Some(site_domain(url))),
            Content::File { path, audio } => (media_page(&file_url(share_file(path)), *audio), None),
            Content::Feed(_) => (String::new(), None),
        };
        let start = match &content {
            Content::Feed(f) => { let u = local_feed(f)?; if cfg!(windows) { format!("https://anarchia.player/m/{}/", f.key) } else { u } }
            _ => if cfg!(windows) { "https://anarchia.player/".to_string() } else { local_page(html.clone())? },
        };
        let (ctx2, ctx3) = (ctx.clone(), ctx.clone());
        let builder = wry::WebViewBuilder::new()
            .with_custom_protocol("anarchia".into(), move |_id, req| {
                // Windows: https://anarchia.player/ is the page, /f/<n> a shared file, /m/… the Media feed.
                let range = req.headers().get("range").and_then(|v| v.to_str().ok()).map(String::from);
                let target = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
                if let Some((code, headers, body)) = feed_response(&target, range.as_deref(), req.body()) {
                    let mut b = wry::http::Response::builder().status(code);
                    for (k, v) in headers { b = b.header(k, v); }
                    return b.body(Cow::Owned(body)).unwrap();
                }
                if let Some(n) = req.uri().path().strip_prefix("/f/").and_then(|x| x.parse::<u64>().ok()) {
                    let range = req.headers().get("range").and_then(|v| v.to_str().ok()).map(String::from);
                    let (code, headers, body) = file_response(n, range.as_deref());
                    let mut b = wry::http::Response::builder().status(code);
                    for (k, v) in headers { b = b.header(k, v); }
                    return b.body(Cow::Owned(body)).unwrap();
                }
                wry::http::Response::builder().header("Content-Type", "text/html; charset=utf-8").body(Cow::Owned(html.clone().into_bytes())).unwrap()
            })
            .with_url(&start)
            .with_autoplay(true)
            .with_bounds(wry::Rect { position: wry::dpi::LogicalPosition::new(0, 0).into(), size: wry::dpi::LogicalSize::new(1, 1).into() })
            .with_visible(false)
            .with_navigation_handler(move |url| {
                let h = url.split("://").nth(1).unwrap_or("").split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
                let own = extra.as_ref().map_or(false, |d| !d.is_empty() && (h == *d || h.ends_with(&format!(".{d}"))));
                if own || allowed(&url) || url.starts_with("anarchia:") || url.starts_with("about:") || url.starts_with("data:") || url.starts_with("blob:") { return true; }
                ctx2.open_url(egui::OpenUrl::new_tab(&url));
                false
            })
            .with_new_window_req_handler(move |url, _| { ctx3.open_url(egui::OpenUrl::new_tab(&url)); wry::NewWindowResponse::Deny });
        #[cfg(windows)]
        let builder = { use wry::WebViewBuilderExtWindows; builder.with_https_scheme(true) };
        let view = builder.build_as_child(window).map_err(|e| format!("couldn't start the web player: {e}"))?;
        Ok(WebPlayer { view, key, shown: false })
    }

    #[cfg(test)]
    pub fn script(&self, js: &str) { self.view.evaluate_script(js).unwrap(); }
    /// Put the player over `rect` (egui points), or hide it (None).
    pub fn place(&mut self, rect: Option<egui::Rect>, ppp: f32) {
        match rect {
            Some(r) => {
                let pos = wry::dpi::PhysicalPosition::new((r.min.x * ppp).round() as i32, (r.min.y * ppp).round() as i32);
                let size = wry::dpi::PhysicalSize::new((r.width() * ppp).round().max(1.0) as u32, (r.height() * ppp).round().max(1.0) as u32);
                let _ = self.view.set_bounds(wry::Rect { position: pos.into(), size: size.into() });
                if !self.shown { let _ = self.view.set_visible(true); self.shown = true; }
            }
            None => { if self.shown { let _ = self.view.set_visible(false); self.shown = false; } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::trusted_embed;
    #[test]
    fn trusted_sites() {
        assert_eq!(trusted_embed("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s").unwrap().1, "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?autoplay=1&rel=0&playsinline=1&start=42");
        assert!(trusted_embed("https://youtu.be/dQw4w9WgXcQ").is_some());
        assert!(trusted_embed("https://www.youtube.com/shorts/dQw4w9WgXcQ").is_some());
        assert_eq!(trusted_embed("https://vimeo.com/76979871").unwrap().1, "https://player.vimeo.com/video/76979871?autoplay=1");
        assert!(trusted_embed("https://www.twitch.tv/somechannel").unwrap().1.contains("parent=anarchia.player"));
        assert_eq!(trusted_embed("https://x.com/someone/status/1234567890123").unwrap().0, "X");
        assert!(trusted_embed("https://www.instagram.com/reel/AbC_123/").unwrap().1.ends_with("/reel/AbC_123/embed/"));
        assert!(trusted_embed("https://www.tiktok.com/@user/video/7300000000000000000").unwrap().1.contains("/embed/v2/7300000000000000000"));
        assert!(trusted_embed("https://www.reddit.com/r/rust/comments/abc123/title/").is_some());
        assert!(trusted_embed("https://x.com/someone").is_none());
        assert_eq!(super::media_mime("song.MP3"), Some(("audio/mpeg", true)));
        assert!(trusted_embed("https://evil.example/watch?v=dQw4w9WgXcQ").is_none());
        assert!(trusted_embed("https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ").is_none());
        assert!(trusted_embed("https://www.youtube.com/watch?v=bad\"quote").is_none());
    }
}

}
