//! The in-app media browser tab (homescreen). A real web view that routes EVERY request through
//! Tor (via the SOCKS5 bridge in `reaper-tor`), so the live-USB user can search for and download
//! profile pictures / GIFs — and browse `.onion` sites — without a separate browser or leaving
//! Anarchia. Bookmarks DuckDuckGo (clearnet) and Torch (onion). Cookies and JavaScript can be turned
//! off (like Tor Browser's safest mode). Downloads land in the user's Downloads folder so the
//! picture picker can reach them.
//!
//! Like the embedded player (`embed.rs`) it's a native child web view placed over an egui rect; it's
//! desktop-only (phones use the system browser), so the phone build gets a stub.

/// The two starter bookmarks / default engines.
pub const DUCKDUCKGO_URL: &str = "https://duckduckgo.com/";
// Torch, one of the oldest onion search engines (v3 address). Only reachable over Tor.
pub const TORCH_URL: &str = "http://torchdeedp3i2jigzjdmfpn5ttjhthh5wbmda2rr3jvqjg5p77c54dqd.onion/";

/// Turn what the user typed in the address bar into a URL: keep a full URL as-is, treat a bare host
/// as a site (`.onion` over http, everything else https), and send anything else to a search on the
/// user's chosen engine (`search` = a template with `%s`). Keeps the bar usable as address and search.
pub fn normalize_browser_input(q: &str, search: &str) -> String {
    let q = q.trim();
    if q.starts_with("http://") || q.starts_with("https://") { return q.to_string(); }
    let host = q.split('/').next().unwrap_or(q);
    let looks_host = !q.contains(' ') && host.contains('.');
    if host.ends_with(".onion") { return format!("http://{q}"); }
    if looks_host { return format!("https://{q}"); }
    let tmpl = if search.contains("%s") { search } else { SEARCH_ENGINES[0].2 };
    tmpl.replace("%s", &enc(q))
}

/// A short label for a tab: the host of its current URL (`duckduckgo.com`, a shortened `.onion`),
/// or "New tab" when there's nothing yet.
/// The label shown on a tab chip: the page's own <title> when it has reported one
/// (truncated), otherwise the host from the URL. So a YouTube tab reads "YouTube", not
/// "www.youtube.com".
pub fn tab_display(title: Option<&str>, url: Option<&str>) -> String {
    if let Some(t) = title {
        let t = t.trim();
        if !t.is_empty() {
            let mut s: String = t.chars().take(24).collect();
            if t.chars().count() > 24 { s.push('…'); }
            return s;
        }
    }
    tab_label(url)
}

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

fn yes() -> bool { true }
fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

/// A saved bookmark (title + address).
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Debug)]
pub struct Bookmark { pub title: String, pub url: String }
/// A page the user visited (address + when), for the back-through-time history list.
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Debug)]
pub struct Visit { pub url: String, pub at: u64 }
/// A file the user downloaded (name + where it landed + when).
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Debug)]
pub struct Download { pub name: String, pub path: String, pub at: u64 }

const HISTORY_MAX: usize = 1000;
const DOWNLOADS_MAX: usize = 500;

/// Built-in search engines: (name, start page, search template with `%s` for the query). The user
/// can pick one of these or enter their own template (any URL with a `%s` where the query goes).
pub const SEARCH_ENGINES: &[(&str, &str, &str)] = &[
    ("DuckDuckGo", "https://duckduckgo.com/", "https://duckduckgo.com/?q=%s"),
    ("Startpage", "https://www.startpage.com/", "https://www.startpage.com/sp/search?query=%s"),
    ("Brave Search", "https://search.brave.com/", "https://search.brave.com/search?q=%s"),
    ("SearXNG (searx.be)", "https://searx.be/", "https://searx.be/search?q=%s"),
    ("Torch (onion)", TORCH_URL, "http://torchdeedp3i2jigzjdmfpn5ttjhthh5wbmda2rr3jvqjg5p77c54dqd.onion/search?query=%s"),
];
fn ddg_search() -> String { SEARCH_ENGINES[0].2.into() }
fn ddg_home() -> String { SEARCH_ENGINES[0].1.into() }

/// Percent-encode a search query for a URL.
fn enc(q: &str) -> String {
    q.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The browser's own saved data: bookmarks, history and downloads, plus the two "remember this"
/// toggles. Plain JSON next to the UI prefs (no more sensitive than the web-view cache already there).
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Debug)]
pub struct BrowserStore {
    #[serde(default)] pub bookmarks: Vec<Bookmark>,
    #[serde(default)] pub history: Vec<Visit>,
    #[serde(default)] pub downloads: Vec<Download>,
    /// Record pages I visit. On by default; off = don't log, and the list stays empty.
    #[serde(default = "yes")] pub keep_history: bool,
    /// Record files I download. On by default.
    #[serde(default = "yes")] pub keep_downloads: bool,
    /// The chosen search engine's query template (a URL with `%s` for the query).
    #[serde(default = "ddg_search")] pub search: String,
    /// The chosen search engine's start page (used for Home / new tabs).
    #[serde(default = "ddg_home")] pub home: String,
}

impl Default for BrowserStore {
    fn default() -> Self {
        BrowserStore {
            bookmarks: vec![
                Bookmark { title: "DuckDuckGo".into(), url: DUCKDUCKGO_URL.into() },
                Bookmark { title: "Torch (onion)".into(), url: TORCH_URL.into() },
            ],
            history: vec![], downloads: vec![], keep_history: true, keep_downloads: true,
            search: ddg_search(), home: ddg_home(),
        }
    }
}

impl BrowserStore {
    pub fn load(dir: &std::path::Path) -> BrowserStore { std::fs::read(dir.join("browser.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default() }
    pub fn save(&self, dir: &std::path::Path) {
        let _ = std::fs::create_dir_all(dir);
        if let Ok(b) = serde_json::to_vec_pretty(self) { let _ = std::fs::write(dir.join("browser.json"), b); }
    }
    pub fn is_bookmarked(&self, url: &str) -> bool { self.bookmarks.iter().any(|b| b.url == url) }
    /// Add the current page as a bookmark (ignored if already saved). Title = the page's host.
    pub fn add_bookmark(&mut self, url: &str) {
        if url.trim().is_empty() || self.is_bookmarked(url) { return; }
        self.bookmarks.push(Bookmark { title: tab_label(Some(url)), url: url.to_string() });
    }
    pub fn remove_bookmark(&mut self, url: &str) { self.bookmarks.retain(|b| b.url != url); }
    /// Remember a visit (no-op when history is off, or the same page as last time, e.g. a repaint).
    pub fn record_visit(&mut self, url: &str) {
        if !self.keep_history || url.trim().is_empty() || url == "about:blank" { return; }
        if self.history.last().map(|v| v.url.as_str()) == Some(url) { return; }
        self.history.push(Visit { url: url.to_string(), at: now() });
        let n = self.history.len();
        if n > HISTORY_MAX { self.history.drain(0..n - HISTORY_MAX); }
    }
    /// Remember a download (no-op when download history is off).
    pub fn record_download(&mut self, name: String, path: String) {
        if !self.keep_downloads { return; }
        self.downloads.push(Download { name, path, at: now() });
        let n = self.downloads.len();
        if n > DOWNLOADS_MAX { self.downloads.drain(0..n - DOWNLOADS_MAX); }
    }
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
        pub fn is_loading(&self) -> bool { false }
        pub fn title(&self) -> Option<String> { None }
        pub fn take_focus_request(&self) -> bool { false }
        pub fn take_downloads(&self) -> Vec<(String, String)> { Vec::new() }
        pub fn release_focus(&self) {}
        pub fn place(&mut self, _rect: egui::Rect, _ppp: f32) {}
        pub fn hide(&mut self) {}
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
        /// Files this view downloaded (name, saved path); the app drains these into the history list.
        got_downloads: Arc<Mutex<Vec<(String, String)>>>,
        /// True while a page is loading (drives the loading animation); cleared when the page finishes.
        loading: Arc<Mutex<bool>>,
        /// The page's <title> (reported from the page), used for the tab label instead of the bare host.
        title: Arc<Mutex<Option<String>>>,
        /// Set true when the page reports a click/focus of its own, so the app can drop the address
        /// bar's keyboard focus (otherwise we'd keep yanking focus off the page every frame).
        wants_focus: Arc<Mutex<bool>>,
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
            let got_downloads: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
            let loading: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));
            let title: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let wants_focus: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
            let dl = downloads_dir(data_dir);

            // Cookies persist (when enabled) so a sign-in sticks; its own dir, away from the app's.
            let mut web_ctx = Box::new(wry::WebContext::new(Some(data_dir.join("media-browser"))));
            let (cur_nav, ctx_nav, load_nav) = (current.clone(), ctx.clone(), loading.clone());
            let (tabs_new, ctx_new) = (new_tabs.clone(), ctx.clone());
            let (got_dl, ctx_dl) = (got_downloads.clone(), ctx.clone());
            let (load_ipc, title_ipc, focus_ipc, ctx_ipc, cur_ipc) = (loading.clone(), title.clone(), wants_focus.clone(), ctx.clone(), current.clone());

            let mut builder = wry::WebViewBuilder::new_with_web_context(&mut web_ctx)
                .with_url(start_url)
                .with_bounds(wry::Rect { position: wry::dpi::LogicalPosition::new(0, 0).into(), size: wry::dpi::LogicalSize::new(1, 1).into() })
                .with_visible(false)
                // Report load-finished (stops the loading animation) and the page <title> (tab label),
                // watching for later title changes too (single-page apps swap the title without a reload).
                .with_initialization_script("(function(){function t(){try{window.ipc.postMessage('title:'+(document.title||''))}catch(e){}}function f(){try{window.ipc.postMessage('focus')}catch(e){}}window.addEventListener('load',function(){try{window.ipc.postMessage('loaded')}catch(e){}t();});document.addEventListener('DOMContentLoaded',t);document.addEventListener('mousedown',f,true);window.addEventListener('focus',f,true);t();try{var h=document.querySelector('head')||document.documentElement;new MutationObserver(t).observe(h,{subtree:true,childList:true,characterData:true});}catch(e){}if(window.top!==window)return;var lu='',lt='';function u(){try{var x=location.href;if(x!==lu){lu=x;window.ipc.postMessage('url:'+x);}var y=document.title||'';if(y!==lt){lt=y;t();}}catch(e){}}try{['pushState','replaceState'].forEach(function(k){var o=history[k];history[k]=function(){var r=o.apply(this,arguments);setTimeout(u,0);setTimeout(u,300);return r;};});}catch(e){}window.addEventListener('popstate',u);window.addEventListener('hashchange',u);setInterval(u,1000);u();})();")

                .with_ipc_handler(move |req| {
                    let body = req.body();
                    if body == "loaded" { *load_ipc.lock().unwrap() = false; ctx_ipc.request_repaint(); }
                    else if body == "focus" { *focus_ipc.lock().unwrap() = true; ctx_ipc.request_repaint(); }
                    // The page changed its URL without loading (single-page apps: YouTube switching
                    // videos, history.pushState, back/forward): keep the address bar in step.
                    else if let Some(u) = body.strip_prefix("url:") {
                        let u = u.trim();
                        if (u.starts_with("https://") || u.starts_with("http://")) && u.len() <= 4096 {
                            let mut c = cur_ipc.lock().unwrap();
                            if c.as_deref() != Some(u) { *c = Some(u.to_string()); ctx_ipc.request_repaint(); }
                        }
                    }
                    else if let Some(t) = body.strip_prefix("title:") {
                        let t = t.trim();
                        *title_ipc.lock().unwrap() = (!t.is_empty()).then(|| t.chars().take(200).collect());
                        ctx_ipc.request_repaint();
                    }
                })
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
                    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| raw.clone());
                    let full = dest.to_string_lossy().into_owned();
                    *path = dest;
                    got_dl.lock().unwrap().push((name, full));
                    ctx_dl.request_repaint();
                    true
                })
                .with_navigation_handler(move |url| {
                    *cur_nav.lock().unwrap() = Some(url);
                    *load_nav.lock().unwrap() = true; // a new page started: show the loading animation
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
            let b = MediaBrowser { view, _ctx: web_ctx, current, new_tabs, got_downloads, loading, title, wants_focus, shown: false };
            b.set_cookies(cookies);
            b.set_js(js);
            Ok(b)
        }

        pub fn load(&self, url: &str) {
            *self.current.lock().unwrap() = Some(url.to_string());
            *self.loading.lock().unwrap() = true;
            *self.title.lock().unwrap() = None; // drop the old page's title until the new one reports
            let _ = self.view.load_url(url);
        }
        /// Whether a page is loading right now (drives the loading animation).
        pub fn is_loading(&self) -> bool { *self.loading.lock().unwrap() }
        /// The page's <title>, if it has reported one (used for the tab label).
        pub fn title(&self) -> Option<String> { self.title.lock().unwrap().clone() }
        /// Whether the page reported a click/focus of its own since last asked (true once, then clears).
        /// The app uses this to drop the address bar's keyboard focus when the user clicks the page.
        pub fn take_focus_request(&self) -> bool { std::mem::replace(&mut *self.wants_focus.lock().unwrap(), false) }
        /// Drain files this view downloaded (name, saved path), so the app can log them.
        pub fn take_downloads(&self) -> Vec<(String, String)> { std::mem::take(&mut *self.got_downloads.lock().unwrap()) }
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

        /// Take keyboard focus away from the web view (without hiding or moving it), so the app's own
        /// address bar receives typing, Ctrl+A, etc. while the page stays visible. Called each frame the
        /// address bar is focused. `focus_parent` is cross-platform (Windows SetFocus to the parent HWND,
        /// Linux GTK, macOS first-responder) — the earlier Linux-only version was a no-op on Windows.
        pub fn release_focus(&self) {
            let _ = self.view.focus_parent();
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

        /// Fully hide the view (not just off-screen): this hands keyboard focus back to the app, so the
        /// egui address bar can be typed into and menus/lists draw on top instead of under the page.
        pub fn hide(&mut self) {
            if self.shown { let _ = self.view.set_visible(false); self.shown = false; }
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
