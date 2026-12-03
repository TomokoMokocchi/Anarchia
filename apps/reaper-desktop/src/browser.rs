//! The in-app media browser tab (homescreen). A real web view that routes EVERY request through
//! Tor (via the SOCKS5 bridge in `reaper-tor`), so the live-USB user can search for and download
//! profile pictures / GIFs — and browse `.onion` sites — without a separate browser or leaving
//! Anarchia. Bookmarks DuckDuckGo (clearnet) and Torch (onion). Cookies and JavaScript can be turned
//! off (like Tor Browser's safest mode). Downloads land in the user's Downloads folder so the
//! picture picker can reach them.
//!
//! Like the embedded player (`embed.rs`) it's a native child web view placed over an egui rect; it's
//! desktop-only (phones use the system browser), so the phone build gets a stub.

/// Start page and the two bookmarks.
pub const HOME_URL: &str = "https://duckduckgo.com/";
pub const DUCKDUCKGO_URL: &str = "https://duckduckgo.com/";
// Torch, one of the oldest onion search engines (v3 address). Only reachable over Tor.
pub const TORCH_URL: &str = "http://torchdeedp3i2jigzjdmfpn5ttjhthh5wbmda2rr3jvqjg5p77c54dqd.onion/";

/// Turn what the user typed in the address bar into a URL: keep a full URL as-is, treat a bare host
/// as a site (`.onion` over http, everything else https), and send anything else to a DuckDuckGo
/// search. Keeps the browser usable as both an address bar and a search box.
pub fn normalize_browser_input(q: &str) -> String {
    let q = q.trim();
    if q.starts_with("http://") || q.starts_with("https://") { return q.to_string(); }
    let host = q.split('/').next().unwrap_or(q);
    let looks_host = !q.contains(' ') && host.contains('.');
    if host.ends_with(".onion") { return format!("http://{q}"); }
    if looks_host { return format!("https://{q}"); }
    let enc: String = q.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("https://duckduckgo.com/?q={enc}")
}

/// A short label for a tab: the host of its current URL (`duckduckgo.com`, a shortened `.onion`),
/// or "New tab" when there's nothing yet.
pub fn tab_label(url: Option<&str>) -> String {
    let Some(u) = url else { return "New tab".into() };
    let after = u.split("://").nth(1).unwrap_or(u);
    let host = after.split('/').next().unwrap_or(after);
    if host.is_empty() { return "New tab".into(); }
    if host.ends_with(".onion") {
        let stem = host.strip_suffix(".onion").unwrap_or(host);
        if stem.len() > 10 { return format!("{}….onion", &stem[..8]); }
    }
    host.to_string()
}

/// Where downloads go: the user's ~/Downloads (created if missing), so the pfp/GIF file picker,
/// which opens there, finds them. Falls back to the data dir.
pub fn downloads_dir(data_dir: &std::path::Path) -> std::path::PathBuf {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dir = home.map(|h| h.join("Downloads")).unwrap_or_else(|| data_dir.join("downloads"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub use self::phone::*;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod phone {
    use eframe::egui;
    pub struct MediaBrowser;
    impl MediaBrowser {
        pub fn new<W>(_w: &W, _p: Option<u16>, _url: &str, _data: &std::path::Path, _cookies: bool, _js: bool, _ctx: egui::Context) -> Result<MediaBrowser, String> {
            Err("The media browser is only on the desktop/live-USB build.".into())
        }
        pub fn load(&self, _url: &str) {}
        pub fn back(&self) {} pub fn forward(&self) {} pub fn reload(&self) {}
        pub fn set_cookies(&self, _on: bool) {} pub fn set_js(&self, _on: bool) {}
        pub fn current(&self) -> Option<String> { None }
        pub fn take_new_tabs(&self) -> Vec<String> { Vec::new() }
        pub fn place(&mut self, _rect: egui::Rect, _ppp: f32) {}
        pub fn park(&mut self) {}
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use self::desktop::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod desktop {
    use super::*;
    use eframe::egui;
    use std::sync::{Arc, Mutex};

    pub struct MediaBrowser {
        view: wry::WebView,
        _ctx: Box<wry::WebContext>,
        /// Last URL the view navigated to (drives the address bar).
        current: Arc<Mutex<Option<String>>>,
        /// Links that asked to open in a new window/tab; the app drains these and opens real tabs.
        new_tabs: Arc<Mutex<Vec<String>>>,
        /// Visible (on-screen or parked off-screen) vs. hidden.
        shown: bool,
    }

    impl MediaBrowser {
        pub fn new(
            window: &impl wry::raw_window_handle::HasWindowHandle,
            proxy_port: Option<u16>,
            start_url: &str,
            data_dir: &std::path::Path,
            cookies: bool,
            js: bool,
            ctx: egui::Context,
        ) -> Result<MediaBrowser, String> {
            let current: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(Some(start_url.to_string())));
            let new_tabs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let dl = downloads_dir(data_dir);

            // Cookies persist (when enabled) so a sign-in sticks; its own dir, away from the app's.
            let mut web_ctx = Box::new(wry::WebContext::new(Some(data_dir.join("media-browser"))));
            let (cur_nav, ctx_nav) = (current.clone(), ctx.clone());
            let (tabs_new, ctx_new) = (new_tabs.clone(), ctx.clone());

            let mut builder = wry::WebViewBuilder::new_with_web_context(&mut web_ctx)
                .with_url(start_url)
                .with_bounds(wry::Rect { position: wry::dpi::LogicalPosition::new(0, 0).into(), size: wry::dpi::LogicalSize::new(1, 1).into() })
                .with_visible(false)
                .with_download_started_handler(move |_url, path| {
                    // Save straight into Downloads (no dialog — kiosk-friendly), with a unique name so a
                    // second "Save image" never clobbers the first. This is how right-click > Save Image
                    // lands a pfp/GIF where the app's picture picker can find it.
                    let _ = std::fs::create_dir_all(&dl);
                    let raw = path.file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| "download".into());
                    let (stem, ext) = match raw.rsplit_once('.') { Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")), _ => (raw.clone(), String::new()) };
                    let mut dest = dl.join(&raw);
                    let mut n = 1;
                    while dest.exists() { dest = dl.join(format!("{stem} ({n}){ext}")); n += 1; }
                    *path = dest;
                    true
                })
                .with_navigation_handler(move |url| {
                    *cur_nav.lock().unwrap() = Some(url);
                    ctx_nav.request_repaint();
                    true
                })
                .with_new_window_req_handler(move |url, _| {
                    // "Open in new window/tab" → queue it so the app opens a real new tab.
                    tabs_new.lock().unwrap().push(url);
                    ctx_new.request_repaint();
                    wry::NewWindowResponse::Deny
                });
            if let Some(port) = proxy_port {
                builder = builder.with_proxy_config(wry::ProxyConfig::Socks5(wry::ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: port.to_string(),
                }));
            }
            let view = builder.build_as_child(window).map_err(|e| format!("couldn't open the browser: {e}"))?;
            let b = MediaBrowser { view, _ctx: web_ctx, current, new_tabs, shown: false };
            b.set_cookies(cookies);
            b.set_js(js);
            Ok(b)
        }

        pub fn load(&self, url: &str) {
            *self.current.lock().unwrap() = Some(url.to_string());
            let _ = self.view.load_url(url);
        }
        pub fn back(&self) { let _ = self.view.evaluate_script("history.back()"); }
        pub fn forward(&self) { let _ = self.view.evaluate_script("history.forward()"); }
        pub fn reload(&self) { let _ = self.view.evaluate_script("location.reload()"); }

        /// Turn cookies on/off (Tor-Browser-safest style). Linux: WebKit's cookie accept policy.
        pub fn set_cookies(&self, on: bool) {
            #[cfg(target_os = "linux")]
            {
                use webkit2gtk::{CookieManagerExt, WebContextExt, WebViewExt, WebsiteDataManagerExt};
                use wry::WebViewExtUnix;
                if let Some(cm) = self.view.webview().context().and_then(|c| c.website_data_manager()).and_then(|dm| dm.cookie_manager()) {
                    cm.set_accept_policy(if on { webkit2gtk::CookieAcceptPolicy::Always } else { webkit2gtk::CookieAcceptPolicy::Never });
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = on;
        }
        /// Turn JavaScript on/off. Linux: WebKit settings.
        pub fn set_js(&self, on: bool) {
            #[cfg(target_os = "linux")]
            {
                use webkit2gtk::{SettingsExt, WebViewExt};
                use wry::WebViewExtUnix;
                if let Some(s) = self.view.webview().settings() { s.set_enable_javascript(on); }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = on;
        }

        /// The URL now in the address bar.
        pub fn current(&self) -> Option<String> { self.current.lock().unwrap().clone() }

        /// Drain any "open in new window/tab" links this view asked for (call once per frame on the
        /// active tab). The app turns each into a real new tab.
        pub fn take_new_tabs(&self) -> Vec<String> { std::mem::take(&mut *self.new_tabs.lock().unwrap()) }

        /// Put the browser over `rect` (egui points) and show it.
        pub fn place(&mut self, rect: egui::Rect, ppp: f32) {
            let pos = wry::dpi::PhysicalPosition::new((rect.min.x * ppp).round() as i32, (rect.min.y * ppp).round() as i32);
            let size = wry::dpi::PhysicalSize::new((rect.width() * ppp).round().max(1.0) as u32, (rect.height() * ppp).round().max(1.0) as u32);
            let _ = self.view.set_bounds(wry::Rect { position: pos.into(), size: size.into() });
            if !self.shown { let _ = self.view.set_visible(true); self.shown = true; }
        }

        /// Move the view off-screen but keep it VISIBLE and alive, so a background tab (or the whole
        /// browser when the user switches to another part of the app) keeps playing its audio/video.
        /// Parked at a large negative offset, it's clipped away by the parent window.
        pub fn park(&mut self) {
            let _ = self.view.set_bounds(wry::Rect {
                position: wry::dpi::PhysicalPosition::new(-20000, -20000).into(),
                size: wry::dpi::PhysicalSize::new(1, 1).into(),
            });
            if !self.shown { let _ = self.view.set_visible(true); self.shown = true; }
        }
    }
}
