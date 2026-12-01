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
    ["anarchia.player", "youtube-nocookie.com", "youtube.com", "googlevideo.com", "ytimg.com", "google.com", "gstatic.com", "doubleclick.net", "vimeo.com", "vimeocdn.com",
     "dailymotion.com", "dmcdn.net", "streamable.com", "twitch.tv", "ttvnw.net", "jtvnw.net"]
        .iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

fn page(embed: &str) -> String {
    let src = embed.replace('&', "&amp;").replace('"', "&quot;");
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="referrer" content="strict-origin-when-cross-origin">
<style>html,body{{margin:0;height:100%;background:#000;overflow:hidden}}iframe{{border:0;width:100%;height:100%}}</style></head>
<body><iframe src="{src}" allow="autoplay; encrypted-media; picture-in-picture; fullscreen" allowfullscreen referrerpolicy="strict-origin-when-cross-origin"></iframe></body></html>"#)
}

/// A small browser inside Anarchia for cloud sign-in (the VM has no other browser). The provider's
/// redirect back to 127.0.0.1 then reaches Anarchia's own listener on this same machine.
pub struct SignInView { view: wry::WebView, pub url: String, _ctx: Box<wry::WebContext> }
impl SignInView {
    pub fn new(window: &impl wry::raw_window_handle::HasWindowHandle, url: &str, data: &std::path::Path) -> Result<SignInView, String> {
        // Kept on disk: a Google sign-in done here is still there next time.
        let mut ctx = Box::new(wry::WebContext::new(Some(data.to_path_buf())));
        let view = wry::WebViewBuilder::new_with_web_context(&mut ctx)
            .with_url(url)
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

/// One running embedded player.
pub struct WebPlayer { view: wry::WebView, pub key: crate::FsKey, shown: bool }

impl WebPlayer {
    pub fn new(window: &impl wry::raw_window_handle::HasWindowHandle, key: crate::FsKey, embed_url: String, ctx: egui::Context) -> Result<WebPlayer, String> {
        let html = page(&embed_url);
        let (ctx2, ctx3) = (ctx.clone(), ctx.clone());
        let builder = wry::WebViewBuilder::new()
            .with_custom_protocol("anarchia".into(), move |_id, _req| {
                wry::http::Response::builder().header("Content-Type", "text/html; charset=utf-8").body(Cow::Owned(html.clone().into_bytes())).unwrap()
            })
            .with_url(if cfg!(windows) { "https://anarchia.player/" } else { "anarchia://player/" })
            .with_autoplay(true)
            .with_bounds(wry::Rect { position: wry::dpi::LogicalPosition::new(0, 0).into(), size: wry::dpi::LogicalSize::new(1, 1).into() })
            .with_visible(false)
            .with_navigation_handler(move |url| {
                if allowed(&url) || url.starts_with("anarchia:") || url.starts_with("about:") || url.starts_with("data:") { return true; }
                ctx2.open_url(egui::OpenUrl::new_tab(&url));
                false
            })
            .with_new_window_req_handler(move |url, _| { ctx3.open_url(egui::OpenUrl::new_tab(&url)); wry::NewWindowResponse::Deny });
        #[cfg(windows)]
        let builder = { use wry::WebViewBuilderExtWindows; builder.with_https_scheme(true) };
        let view = builder.build_as_child(window).map_err(|e| format!("couldn't start the web player: {e}"))?;
        Ok(WebPlayer { view, key, shown: false })
    }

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
        assert!(trusted_embed("https://evil.example/watch?v=dQw4w9WgXcQ").is_none());
        assert!(trusted_embed("https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ").is_none());
        assert!(trusted_embed("https://www.youtube.com/watch?v=bad\"quote").is_none());
    }
}
