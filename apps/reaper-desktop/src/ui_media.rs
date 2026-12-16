//! The Media tab: short pictures and videos from everyone my friends and servers are connected to, in a
//! feed one scrolls through (`media_feed.html`), with hearts and comments. The spreading itself is in `reaper-node`'s `social.rs`.
use crate::account_ui::PickFor;
use crate::i18n::{tr, trf};
use crate::media_prep::{self, Prep, Ready};
use crate::theme::*;
use crate::widgets::{self, human_size};
use crate::{App, FsKey, STab};
use eframe::egui::{self, Color32, Vec2};
use crate::embed::Answer;
use reaper_core::identity::PublicId;
use reaper_node::social::{Fetch, PostId, SocialCfg, SocialInfo, MAX_COMMENT, MAX_POST_TEXT};
use reaper_node::{FriendState, Node};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct MediaUi {
    looked: Option<Instant>,
    info: Option<SocialInfo>,
    info_at: Option<Instant>,
    feed: Option<Arc<Feed>>,
    /// Phones: the feed opened by itself already (so closing it doesn't open it again).
    opened: bool,
    pub compose: Option<Compose>,
}
/// What the feed page asks the app for.
#[derive(Clone, Copy, PartialEq)]
enum Ask { NewPost, Settings }
/// The feed (`media_feed.html`) and what it shows. Its requests come from the web view (Windows: on the UI
/// thread) or over the local page server.
pub struct Feed {
    pub key: String,
    node: Node,
    html: String,
    ctx: egui::Context,
    at: Mutex<Option<PostId>>,
    jump: Mutex<Option<PostId>>,
    /// Out of sight: don't play.
    hold: AtomicBool,
    /// The last time the window was drawn (it isn't while it's minimised).
    beat: Mutex<Instant>,
    ask: Mutex<Option<Ask>>,
    done: Arc<Mutex<Vec<(u64, String)>>>,
    /// (Every app started right now has a different list version: start over for a new page.)
    friends: Mutex<HashSet<PublicId>>,
}
fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn unhex(s: &str) -> Option<PostId> { let b: Option<Vec<u8>> = (0..s.len()).step_by(2).map(|i| s.get(i..i + 2).and_then(|x| u8::from_str_radix(x, 16).ok())).collect(); b?.try_into().ok() }
/// Posts the page gets (the newest; the rest are still passed on).
const SHOWN: usize = 500;

impl Feed {
    fn new(node: &Node, ctx: &egui::Context, at: Option<PostId>) -> Arc<Feed> {
        let words = serde_json::json!({
            "today": tr("Today at {time}"), "yesterday": tr("Yesterday at {time}"), "heart": tr("Heart"), "comments": tr("Comments"), "more": tr("More"),
            "anon": tr("Anonymous"), "you": tr("(you)"), "friend": tr("friend"), "poster": tr("posted this"), "waits": tr("goes out in about {n} min"),
            "delpost": tr("Delete post"), "delcom": tr("Delete comment"), "hidepost": tr("Hide this post"), "hidecom": tr("Hide this comment"), "hideall": tr("Hide everything from {name}"),
            "cancel": tr("Cancel"), "del": tr("Delete"), "delinfo": tr("It's removed from every device it reached, as soon as each one is online and hears about it. Someone who saved a copy keeps it."),
            "again": tr("Try again"), "getting": tr("Getting it: {have} of {size}"), "looking": tr("Looking for someone who has it…"), "cant": tr("This can't be played here."),
            "ncom": tr("Comments ({n})"), "nocom": tr("No comments yet."), "send": tr("Comment"), "write": tr("Write a comment"), "nameless": tr("Without my name"),
            "needshare": tr("Needs \"Pass on other people's posts\" (Media settings): otherwise everyone who gets it from you knows it's yours."),
            "sound": tr("Sound"), "newpost": tr("New post"), "settings": tr("Media settings"),
            "none": tr("No posts yet"), "none2": tr("They arrive from friends and server members who have Media on. Yours can be the first."),
        });
        let html = include_str!("media_feed.html").replace("__NONCE__", &hex(&rand::random::<[u8; 16]>())).replace("__T__", &words.to_string().replace('<', "\\u003c"))
            .replace("__PHONE__", if cfg!(any(target_os = "android", target_os = "ios")) { "true" } else { "false" }).replace("__MAXC__", &MAX_COMMENT.to_string());
        Arc::new(Feed { key: hex(&rand::random::<[u8; 16]>()), node: node.clone(), html, ctx: ctx.clone(), at: Mutex::new(at), jump: Mutex::new(None), hold: AtomicBool::new(false), beat: Mutex::new(Instant::now()), ask: Mutex::new(None), done: Default::default(), friends: Default::default() })
    }
    pub fn answer(&self, what: &str, range: Option<&str>, body: &[u8]) -> Answer {
        let json = |v: serde_json::Value| (200, vec![("Content-Type", "application/json".to_string()), ("Cache-Control", "no-store".to_string())], v.to_string().into_bytes());
        let (what, query) = what.split_once('?').unwrap_or((what, ""));
        let none = || (404, vec![], vec![]);
        match what.split_once('/').unwrap_or((what, "")) {
            ("", _) => crate::embed::html_answer(self.html.clone()),
            ("s", _) => json(self.state(query.strip_prefix("v=").and_then(|v| v.parse().ok()))),
            ("a", _) => { self.act(&serde_json::from_slice(body).unwrap_or_default()); json(serde_json::json!({})) }
            ("t", id) => match unhex(id).and_then(|id| self.node.social_thumb(id)) { Some(b) => (200, vec![("Content-Type", "image/jpeg".into()), ("Cache-Control", "no-store".into())], b), None => none() },
            ("f", id) => match unhex(id).and_then(|id| self.node.social_media(id)).and_then(|m| self.node.social_path(&m)) { Some(p) => crate::embed::serve_path(&p, range), None => none() },
            ("c", id) => {
                let friends = self.friends.lock().unwrap();
                json(unhex(id).map(|id| self.node.social_comments(id)).unwrap_or_default().into_iter().map(|c| serde_json::json!({
                    "id": hex(&c.id), "a": c.author.as_ref().map(|a| &a.1), "n": c.author.as_ref().map(|a| a.0.discriminator()), "fr": c.author.as_ref().map_or(false, |a| friends.contains(&a.0)),
                    "me": c.mine, "by": c.by_poster, "x": c.text, "t": c.at })).collect())
            }
            _ => none(),
        }
    }
    /// What changed since version `have`, and how files are coming along.
    fn state(&self, have: Option<u64>) -> serde_json::Value {
        let n = &self.node;
        let v = n.social_version();
        let jump = { let mut j = self.jump.lock().unwrap(); if j.is_some() && have.is_some() { j.take() } else { None } };
        let mut out = serde_json::json!({ "hold": self.hold.load(Relaxed) || (!cfg!(any(target_os = "android", target_os = "ios")) && self.beat.lock().unwrap().elapsed() > Duration::from_secs(2)), "done": std::mem::take(&mut *self.done.lock().unwrap()), "jump": jump.map(|j| hex(&j)) });
        if let Some(m) = self.at.lock().unwrap().and_then(|id| Some((id, n.social_media(id)?))) {
            if let Some(f) = n.social_fetching(&m.1) { out["f"] = serde_json::json!({ hex(&m.0): match f { Fetch::Asking => serde_json::json!({}), Fetch::Getting { have } => serde_json::json!({ "h": have }), Fetch::Failed(e) => serde_json::json!({ "e": said(&e) }) } }); }
        }
        if have != Some(v) {
            let friends: HashSet<PublicId> = n.contacts().into_iter().filter(|c| c.request == FriendState::Accepted).map(|c| c.id).collect();
            let posts: Vec<_> = n.social_list(SHOWN, false).into_iter().map(|p| serde_json::json!({
                "id": hex(&p.id), "a": p.author.as_ref().map(|a| &a.1), "n": p.author.as_ref().map(|a| a.0.discriminator()), "fr": p.author.as_ref().map_or(false, |a| friends.contains(&a.0)),
                "me": p.mine, "x": p.text, "t": p.at, "k": p.media.kind.is_video(), "wd": p.media.w, "ht": p.media.h, "sz": p.media.size, "have": n.social_path(&p.media).is_some(),
                "hc": p.hearts, "hm": p.hearted, "cc": p.comments, "seen": p.seen, "w": p.waits })).collect();
            *self.friends.lock().unwrap() = friends;
            out["v"] = v.into();
            out["share"] = n.social_cfg().share.into();
            out["at"] = self.at.lock().unwrap().map(|a| hex(&a)).into();
            out["posts"] = posts.into();
        }
        out
    }
    /// Something was pressed.
    fn act(&self, o: &serde_json::Value) {
        let n = self.node.clone();
        let Some(what) = o["do"].as_str() else { return };
        match what { "new" => { *self.ask.lock().unwrap() = Some(Ask::NewPost); self.ctx.request_repaint(); return; } "settings" => { *self.ask.lock().unwrap() = Some(Ask::Settings); self.ctx.request_repaint(); return; } _ => {} }
        let Some(id) = o["id"].as_str().and_then(unhex) else { return };
        match what {
            "seen" => { *self.at.lock().unwrap() = Some(id); n.social_seen(id); return; }
            "get" => { if let Some(m) = n.social_media(id) { n.social_get(&m); } return; }
            _ => {}
        }
        // The rest takes a moment (proof of work, saving): not on this thread.
        let (what, text, nameless, on, job, done) = (what.to_string(), o["x"].as_str().unwrap_or("").to_string(), o["nn"] == true, o["on"] == true, o["j"].as_u64().unwrap_or(0), self.done.clone());
        std::thread::spawn(move || {
            let r = match what.as_str() {
                "heart" => n.social_heart(id, on),
                "comment" => n.social_comment(id, &text, nameless).map(|_| ()),
                "delete" => n.social_delete(id),
                "hide" => { n.social_hide(id); Ok(()) }
                "hideall" => {
                    let who = n.social_list(usize::MAX, false).into_iter().find(|p| p.id == id).map(|p| p.author)
                        .or_else(|| n.social_list(usize::MAX, false).into_iter().find_map(|p| n.social_comments(p.id).into_iter().find(|c| c.id == id)).map(|c| c.author)).flatten();
                    if let Some((who, name)) = who { n.social_hide_author(who, &name, true); }
                    Ok(())
                }
                _ => Ok(()),
            };
            done.lock().unwrap().push((job, r.err().map(|e| said(&e.to_string())).unwrap_or_default()));
        });
    }
}

/// The New post window.
pub struct Compose {
    stage: Stage,
    text: String,
    nameless: bool,
    preview: Option<egui::TextureHandle>,
    posting: Option<Receiver<Result<PostId, String>>>,
    path: Option<PathBuf>,
}
enum Stage {
    Pick(String),
    Working(Receiver<Result<Prep, String>>),
    #[cfg(any(windows, target_os = "macos"))]
    Web(Option<media_prep::Shrink>),
    Ready(Arc<Ready>),
}

fn texture(ctx: &egui::Context, name: &str, b: &[u8]) -> Option<egui::TextureHandle> {
    let img = media_prep::decode(b).filter(|i| i.width() <= 1000 && i.height() <= 1000)?.to_rgba8();
    Some(ctx.load_texture(name, egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw()), egui::TextureOptions::LINEAR))
}
fn fit(area: egui::Rect, w: f32, h: f32) -> egui::Rect {
    let k = (area.width() / w).min(area.height() / h).max(0.001);
    egui::Rect::from_center_size(area.center(), Vec2::new(w * k, h * k))
}
const FULL: egui::Rect = egui::Rect { min: egui::pos2(0.0, 0.0), max: egui::pos2(1.0, 1.0) };
/// What the engine said, with a capital letter.
fn said(e: &str) -> String { let mut c = e.chars(); c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default() }
fn small(s: impl Into<String>) -> egui::RichText { egui::RichText::new(s.into()).small().color(MUTED) }

impl App {
    /// The New post window covers web pages (they'd be drawn over it).
    pub fn media_window_open(&self) -> bool { self.media.compose.is_some() }

    pub fn media_info(&mut self, node: &Node) -> SocialInfo {
        let m = &mut self.media;
        if m.info.is_none() || m.info_at.map_or(true, |t| t.elapsed() > Duration::from_secs(2)) { m.info = Some(node.social_info()); m.info_at = Some(Instant::now()); }
        m.info.clone().unwrap()
    }
    fn set_media_cfg(&mut self, node: &Node, cfg: SocialCfg) { node.set_social_cfg(cfg); self.media.info = None; self.media.feed = None; self.web_player = None; }

    /// First visit: what this is, and whether to take part at all.
    fn media_intro(&mut self, ui: &mut egui::Ui, node: &Node, cfg: SocialCfg) {
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.set_max_width(ui.available_width().min(620.0));
            ui.add_space(12.0);
            ui.label(egui::RichText::new(format!("🎬 {}", tr("Media"))).strong().size(24.0).color(BRIGHT));
            ui.add_space(6.0);
            ui.label(tr("Short pictures and videos, up to a minute, that anyone can post. They travel from device to device through friends and servers until everyone has them. There is no company and no server in between, and your IP address stays hidden."));
            ui.add_space(6.0);
            ui.colored_label(IDLE, tr("That also means nobody checks what is posted. You may come across things that are disturbing or illegal. You can hide posts and people at any time."));
            ui.add_space(6.0);
            ui.label(tr("Media is off. While it's off, nothing is downloaded, stored or passed on. How do you want to use it?"));
            ui.add_space(12.0);
            let mut pick = None;
            let mut choice = |ui: &mut egui::Ui, title: &str, text: &str, c: SocialCfg| {
                egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(12.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if ui.button(egui::RichText::new(title).strong()).clicked() { pick = Some(c); }
                    ui.add_space(2.0);
                    ui.label(egui::RichText::new(text).color(TEXT));
                });
                ui.add_space(8.0);
            };
            choice(ui, &tr("Watch and post only"), &tr("You see posts and can post with your name. Only your own posts leave your device: nothing from other people is passed on."), SocialCfg { on: true, share: false, hide_tab: false, ..cfg.clone() });
            choice(ui, &tr("Take part and pass posts on"), &tr("Your device also keeps recent posts and hands them to friends and server members. This is how posts spread, and it lets you post without your name. It includes posts by strangers that you haven't looked at yourself, so choose this only if you're fine with that."), SocialCfg { on: true, share: true, hide_tab: false, ..cfg.clone() });
            choice(ui, &tr("No thanks, hide Media"), &tr("It stays off and disappears from the sidebar. Settings > Media brings it back."), SocialCfg { on: false, share: false, hide_tab: true, ..cfg.clone() });
            ui.label(small(tr("You can change this any time in Settings > Media.")));
            if let Some(c) = pick { if c.hide_tab { self.view = crate::View::Friends; self.dirty = true; } self.set_media_cfg(node, c); }
        });
    }

    pub fn s_media(&mut self, ui: &mut egui::Ui, node: &Node) {
        let info = self.media_info(node);
        let mut c = info.cfg.clone();
        ui.label(egui::RichText::new(tr("Media")).strong().size(16.0).color(BRIGHT));
        ui.label(tr("Short pictures and videos that travel from device to device through friends and servers. Nobody checks what is posted."));
        ui.add_space(8.0);
        ui.checkbox(&mut c.on, tr("Use Media on this device"));
        ui.label(small(tr("Off: nothing is downloaded, stored or passed on. Switching it off deletes other people's posts from this device.")));
        ui.add_space(6.0);
        ui.add_enabled_ui(c.on, |ui| {
            ui.checkbox(&mut c.share, tr("Pass on other people's posts"));
            ui.label(small(tr("On: your device keeps recent posts, including ones you haven't looked at, and hands them to friends and server members. Off: only what you post with your name leaves this device. Posting without your name needs this on, because otherwise everyone who gets such a post from you would know it's yours.")));
            ui.add_space(8.0);
            ui.add(egui::Slider::new(&mut c.daily_mb, 20..=10_000).logarithmic(true).suffix(" MB").text(tr("Data per day, sending and receiving")));
            ui.label(small(trf("Used today: {n}", &[("n", &human_size(info.used_today))])));
            ui.add(egui::Slider::new(&mut c.disk_mb, 50..=20_000).logarithmic(true).suffix(" MB").text(tr("Room on this device")));
            ui.label(small(trf("Used: {n}", &[("n", &human_size(info.on_disk))])));
        });
        ui.add_space(8.0);
        let mut tab = !c.hide_tab;
        if ui.checkbox(&mut tab, tr("Show Media in the sidebar")).changed() { c.hide_tab = !tab; }
        if c != info.cfg {
            // (A slider being dragged saves when it's let go.)
            let only_numbers = (c.on, c.share, c.hide_tab) == (info.cfg.on, info.cfg.share, info.cfg.hide_tab);
            if let Some(i) = &mut self.media.info { i.cfg = c.clone(); }
            self.media.info_at = Some(Instant::now());
            if !only_numbers || !ui.input(|i| i.pointer.any_down()) { self.set_media_cfg(node, c); }
        } else if !ui.input(|i| i.pointer.any_down()) && node.social_cfg() != c { self.set_media_cfg(node, c); }
        if !info.hidden_authors.is_empty() {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(tr("Hidden people")).strong());
            for (id, name) in &info.hidden_authors {
                ui.horizontal(|ui| {
                    ui.label(name); ui.label(small(format!("#{}", id.discriminator())));
                    if ui.small_button(tr("Show again")).clicked() { node.social_hide_author(*id, name, false); self.media.info = None; }
                });
            }
        }
    }

    fn new_post(&mut self) { self.media.compose = Some(Compose { stage: Stage::Pick(String::new()), text: String::new(), nameless: false, preview: None, posting: None, path: None }); }
    fn open_media_settings(&mut self) { self.show_settings = true; self.settings_tab = STab::Media; self.settings_page_open = true; }

    pub fn media_view(&mut self, ui: &mut egui::Ui, node: &Node) {
        let info = self.media_info(node);
        if !info.cfg.on { self.media_intro(ui, node, info.cfg); return; }
        let phone = cfg!(any(target_os = "android", target_os = "ios"));
        node.set_social_open(true);
        self.media.looked = Some(Instant::now());
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        ui.horizontal(|ui| {
            if ui.available_width() > 560.0 { ui.label(egui::RichText::new(format!("🎬 {}", tr("Media"))).strong().size(18.0).color(BRIGHT)); }
            if ui.add(egui::Button::new(egui::RichText::new(format!("＋ {}", tr("New post"))).color(Color32::WHITE)).fill(GREEN)).clicked() { self.new_post(); }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⚙").on_hover_text(tr("Media settings")).clicked() { self.open_media_settings(); }
                ui.label(small(if info.people == 0 { tr("Looking for people who have Media on…").to_string() } else { trf("Getting posts from {n} people", &[("n", &info.people.to_string())]) }));
            });
        });
        ui.add_space(4.0);
        let area = ui.available_rect_before_wrap();
        ui.allocate_rect(area, egui::Sense::hover());
        let active = self.web_player.as_ref().map_or(false, |w| w.key == FsKey::Media) || self.web_request.as_ref().map_or(false, |w| w.0 == FsKey::Media);
        let mut start = !active && !phone;
        if phone && !active {
            // Full screen there: it opens by itself once, then with the button.
            if !self.media.opened { self.media.opened = true; start = self.media.compose.is_none(); }
            if ui.put(egui::Rect::from_center_size(area.center(), Vec2::new(220.0, 48.0)), egui::Button::new(egui::RichText::new(format!("▶ {}", tr("Watch"))).size(18.0).color(Color32::WHITE)).fill(GREEN)).clicked() { start = true; }
        }
        if active && !phone { self.web_rect = Some(area); self.web_seen = Instant::now(); }
        if start {
            let at = self.media.feed.as_ref().and_then(|f| *f.at.lock().unwrap());
            let jump = self.media.feed.as_ref().and_then(|f| *f.jump.lock().unwrap());
            let f = Feed::new(node, ui.ctx(), jump.or(at));
            self.media.feed = Some(f.clone());
            self.web_player = None;
            self.web_request = Some((FsKey::Media, crate::embed::Content::Feed(f)));
        }
    }

    /// A file was chosen for the New post window.
    pub fn media_picked(&mut self, p: PathBuf) {
        let tmp = self.data_dir.join("cache");
        let _ = std::fs::create_dir_all(&tmp);
        let ctx = self.ctx.clone();
        let Some(c) = &mut self.media.compose else { return };
        let (tx, rx) = channel();
        c.path = Some(p.clone());
        c.preview = None;
        c.stage = Stage::Working(rx);
        std::thread::spawn(move || { let _ = tx.send(media_prep::prepare(&p, &tmp)); ctx.request_repaint(); });
    }

    #[cfg(test)]
    pub fn media_test_open(&mut self) { self.new_post(); }
    #[cfg(test)]
    pub fn media_test_js(&self, js: &str) { self.web_player.as_ref().expect("the feed isn't there").script(js); }
    #[cfg(test)]
    pub fn media_test_close(&mut self) { self.media.compose = None; }
    #[cfg(test)]
    pub fn media_test_ready(&mut self, text: &str) -> Option<Result<String, String>> {
        let c = self.media.compose.as_mut()?;
        match &c.stage {
            Stage::Ready(r) => { c.text = text.into(); Some(Ok(format!("{:?} {}x{} {} s, {} KB, still {} KB, cut: {}", r.info.kind, r.info.w, r.info.h, r.info.secs, r.file.len() / 1024, r.info.thumb.len() / 1024, r.cut))) }
            Stage::Pick(e) if !e.is_empty() => Some(Err(e.clone())),
            _ => None,
        }
    }
    #[cfg(test)]
    pub fn media_test_error(&self) -> Option<String> { TEST_ERROR.lock().unwrap().take() }
    /// Press Post (once).
    #[cfg(test)]
    pub fn media_test_post(&mut self) -> bool {
        let Some(n) = self.node() else { return false };
        let Some(c) = self.media.compose.as_mut() else { return false };
        let (Stage::Ready(x), None) = (&c.stage, &c.posting) else { return false };
        let (x, text) = (x.clone(), c.text.clone());
        let (tx, rx) = channel();
        c.posting = Some(rx);
        std::thread::spawn(move || { let _ = tx.send(n.social_post(&text, x.info.clone(), &x.file, false).map_err(|e| e.to_string())); });
        true
    }

    /// Windows of the Media tab (drawn over everything).
    pub fn media_windows(&mut self, ctx: &egui::Context, frame: &eframe::Frame, node: &Node) {
        let _ = frame;
        // Left the tab (a moment ago): back to the slower pace.
        if self.media.looked.map_or(false, |t| t.elapsed() > Duration::from_secs(5)) { self.media.looked = None; node.set_social_open(false); self.media.opened = false; }
        // The feed plays only while it's what one is looking at.
        if let Some(f) = &self.media.feed {
            *f.beat.lock().unwrap() = Instant::now();
            let phone = cfg!(any(target_os = "android", target_os = "ios"));
            let seen = self.media.looked.map_or(false, |t| t.elapsed() < Duration::from_millis(1500)) && self.view == crate::View::Media;
            f.hold.store(!phone && (!seen || self.show_settings || self.media.compose.is_some()), Relaxed);
            let ask = f.ask.lock().unwrap().take();
            if ask.is_some() && phone { self.web_player = None; }
            match ask { Some(Ask::NewPost) => self.new_post(), Some(Ask::Settings) => self.open_media_settings(), None => {} }
        }
        let Some(mut c) = self.media.compose.take() else { return };
        let share = self.media_info(node).cfg.share;
        // What the background work came to.
        if let Stage::Working(rx) = &c.stage {
            match rx.try_recv() {
                Ok(Ok(Prep::Ready(r))) => c.stage = Stage::Ready(Arc::new(r)),
                #[cfg(any(windows, target_os = "macos"))]
                Ok(Ok(Prep::NeedsWeb)) => c.stage = Stage::Web(None),
                #[cfg(not(any(windows, target_os = "macos")))]
                Ok(Ok(Prep::NeedsWeb)) => c.stage = Stage::Pick(tr("that isn't a picture or video Anarchia can post").into()),
                Ok(Err(e)) => c.stage = Stage::Pick(e),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => c.stage = Stage::Pick(tr("that isn't a picture or video Anarchia can post").into()),
                Err(_) => {}
            }
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            let mut to = None;
            if let Stage::Web(w) = &mut c.stage {
                if w.is_none() { match media_prep::Shrink::new(frame, c.path.as_deref().unwrap_or(std::path::Path::new("")), ctx.clone()) { Ok(s) => *w = Some(s), Err(e) => to = Some(Stage::Pick(e)) } }
                match w.as_ref().and_then(|w| w.result()) { Some(Ok(r)) => to = Some(Stage::Ready(Arc::new(r))), Some(Err(e)) => to = Some(Stage::Pick(e)), None => {} }
            }
            if let Some(t) = to { c.stage = t; }
        }
        let done = c.posting.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(r) = done {
            c.posting = None;
            match r {
                Ok(id) => {
                    self.toast(if c.nameless { tr("Posted without your name. It goes out in a few minutes: keep Anarchia open.") } else { tr("Posted. It's on its way.") });
                    // Be on it.
                    self.media.opened = false;
                    if let Some(f) = &self.media.feed { *f.jump.lock().unwrap() = Some(id); }
                    return;
                }
                Err(e) => { #[cfg(test)] { *TEST_ERROR.lock().unwrap() = Some(e.clone()); } self.toast(said(&e)) }
            }
        }
        let mut open = true;
        let mut pick = false;
        egui::Window::new(tr("New post")).open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            let w = (ctx.screen_rect().width() - 60.0).min(440.0);
            ui.set_width(w);
            let box_h = (ctx.screen_rect().height() - 380.0).clamp(140.0, 300.0);
            let (r, _) = ui.allocate_exact_size(Vec2::new(w, box_h), egui::Sense::hover());
            ui.painter().rect_filled(r, 8.0, Color32::BLACK);
            match &c.stage {
                Stage::Pick(err) => {
                    if ui.put(egui::Rect::from_center_size(r.center(), Vec2::new(240.0, 36.0)), egui::Button::new(format!("🖼 {}", tr("Choose a picture or video")))).clicked() { pick = true; }
                    let (s, col) = if err.is_empty() { (tr("Videos up to a minute").to_string(), MUTED) } else { (said(err), DND) };
                    ui.put(egui::Rect::from_center_size(r.center() + Vec2::new(0.0, 50.0), Vec2::new(w - 20.0, 44.0)), egui::Label::new(egui::RichText::new(s).color(col)).wrap(true));
                }
                Stage::Working(_) => {
                    ui.put(egui::Rect::from_center_size(r.center(), Vec2::splat(36.0)), egui::Spinner::new().size(36.0));
                    ui.put(egui::Rect::from_center_size(r.center() + Vec2::new(0.0, 40.0), Vec2::new(w, 20.0)), egui::Label::new(small(tr("Making it ready…"))));
                }
                #[cfg(any(windows, target_os = "macos"))]
                Stage::Web(s) => if let Some(s) = s {
                    s.place(r.shrink(4.0), ctx.pixels_per_point());
                    ui.add(egui::ProgressBar::new(s.progress()).desired_width(w).text(tr("Making the video smaller (takes as long as it plays)…")));
                    ctx.request_repaint_after(Duration::from_millis(300));
                },
                Stage::Ready(x) => {
                    if c.preview.is_none() { c.preview = texture(ctx, "media-preview", &x.info.thumb); }
                    if let Some(t) = &c.preview { ui.painter().image(t.id(), fit(r, x.info.w as f32, x.info.h as f32), FULL, Color32::WHITE); }
                    if x.info.kind.is_video() { widgets::play_badge(ui, r); }
                    ui.horizontal(|ui| {
                        let mut s = human_size(x.file.len() as u64);
                        if x.info.kind.is_video() { s = format!("{} s · {s}", x.info.secs); }
                        ui.label(small(s));
                        if x.cut { ui.label(egui::RichText::new(tr("Only the first minute is posted.")).small().color(IDLE)); }
                        if c.posting.is_none() && ui.small_button(tr("Choose another")).clicked() { pick = true; }
                    });
                }
            }
            ui.add_space(6.0);
            ui.add(egui::TextEdit::multiline(&mut c.text).hint_text(tr("Say something about it (optional)")).char_limit(MAX_POST_TEXT).desired_rows(2).desired_width(f32::INFINITY));
            ui.add_space(4.0);
            if !share { c.nameless = false; }
            ui.radio_value(&mut c.nameless, false, trf("As {name}", &[("name", &node.my_profile().username)]));
            ui.add_enabled_ui(share, |ui| { ui.radio_value(&mut c.nameless, true, tr("Without my name")); });
            ui.label(small(if !share { tr("Posting without your name needs \"Pass on other people's posts\" in Media settings: otherwise everyone who gets it from you would know it's yours.") }
                else if c.nameless { tr("Nothing in the post says who you are, and it goes out after a random wait of up to 15 minutes. People directly connected to you might still guess, for example if they know the picture.") }
                else { tr("Anyone on Anarchia can see it, with your name. Posts disappear after 30 days.") }));
            ui.label(small(tr("Place, time and camera details are removed from the file.")));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ready = if let Stage::Ready(x) = &c.stage { Some(x.clone()) } else { None };
                if ui.add_enabled(ready.is_some() && c.posting.is_none(), egui::Button::new(egui::RichText::new(tr("Post")).color(Color32::WHITE)).fill(GREEN)).clicked() {
                    let (n, text, nameless, x, ctx) = (node.clone(), c.text.clone(), c.nameless, ready.unwrap(), ctx.clone());
                    let (tx, rx) = channel();
                    c.posting = Some(rx);
                    std::thread::spawn(move || { let _ = tx.send(n.social_post(&text, x.info.clone(), &x.file, nameless).map_err(|e| e.to_string())); ctx.request_repaint(); });
                }
                if c.posting.is_some() { ui.spinner(); ui.label(tr("Posting…")); }
            });
        });
        if open { self.media.compose = Some(c); }
        if pick {
            use crate::platform::{start_pick, PickKind};
            match start_pick(PickKind::Media, &tr("Choose a picture or video")) { Some(Some(p)) => self.media_picked(p), Some(None) => {}, None => self.picking = Some(PickFor::Media) }
        }
    }
}
#[cfg(test)]
static TEST_ERROR: Mutex<Option<String>> = Mutex::new(None);
