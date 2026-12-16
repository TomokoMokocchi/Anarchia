//! Minecraft (Eaglercraft) worlds: Settings > Game world, and "Join world" on a friend.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::world::{self, Found, Stage, World};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use crate::App;
use eframe::egui;
use reaper_core::identity::PublicId;
use reaper_node::{ContactView, FriendState, Node};

/// Eaglercraft files found on this computer (None = still looking).
type Finds = Arc<Mutex<Option<Vec<Found>>>>;
/// What the world's windows remember.
#[derive(Default)]
pub struct WorldUi {
    pub console: bool,
    line: String,
    said: Vec<String>,
    /// Where the arrow keys are in what was typed before.
    back: usize,
    /// "This world needs Eaglercraft 26.2": which world waits for it (None inside = mine).
    need: Option<(Option<(PublicId, String)>, String)>,
    finds: Option<Finds>,
    asked_versions: bool,
}

/// Where downloads end up.
fn places(app: &App) -> Vec<PathBuf> {
    let mut d = vec![app.settings.attachments_dir.clone(), crate::browser::downloads_dir(&app.data_dir)];
    for v in ["USERPROFILE", "HOME", "OneDrive"] { if let Some(h) = std::env::var_os(v) { for n in ["Downloads", "Desktop", "Documents"] { d.push(PathBuf::from(&h).join(n)); } } }
    d.sort(); d.dedup();
    d
}

impl WorldUi { pub fn window_open(&self) -> bool { self.console || self.need.is_some() } }

impl App {
    fn look_for_games(&mut self) -> Finds {
        if let Some(f) = &self.world_ui.finds { return f.clone(); }
        let f = Finds::default();
        self.world_ui.finds = Some(f.clone());
        let (f2, dirs, ctx) = (f.clone(), places(self), self.ctx.clone());
        let _ = std::thread::Builder::new().name("find-games".into()).spawn(move || { let r = world::find_games(&dirs); *f2.lock().unwrap() = Some(r); ctx.request_repaint(); });
        f
    }
    /// Files that were found, each with a "Use this one". `only` = just this version. True = one was taken.
    fn found_games(&mut self, ui: &mut egui::Ui, w: &World, only: Option<&str>) -> bool {
        let finds = self.look_for_games();
        let found = finds.lock().unwrap().clone();
        let mut took = false;
        match found {
            None => { ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Looking for Eaglercraft files on this computer…")); }); }
            Some(all) => {
                let new: Vec<Found> = all.into_iter().filter(|f| !w.has_game(&f.version) && only.map_or(true, |v| v == f.version)).collect();
                for f in &new {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(trf("Found Eaglercraft {version}:", &[("version", &f.version)]));
                        ui.label(egui::RichText::new(f.path.display().to_string()).small().color(MUTED));
                        if ui.button(tr("Use this one")).clicked() { match w.set_game(&f.path) { Ok(_) => took = true, Err(e) => self.toast(e) } }
                    });
                }
                if new.is_empty() && only.is_some() { ui.label(tr("No such file in your Downloads, Desktop or Documents.")); }
            }
        }
        took
    }
    fn pick_game(&mut self, w: &World) -> Option<String> {
        let p = rfd::FileDialog::new().add_filter("Eaglercraft", &["html", "htm"]).pick_file()?;
        match w.set_game(&p) { Ok(v) => Some(v), Err(e) => { self.toast(e); None } }
    }

    /// The server console, and the question for a missing game file.
    pub fn world_windows(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(w) = self.world.clone() else { return };
        if let Some((peer, version)) = self.world_ui.need.clone() {
            let (mut open, mut go) = (true, false);
            egui::Window::new(trf("Eaglercraft {version} needed", &[("version", &version)])).open(&mut open).collapsible(false).default_width(460.0).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                ui.label(trf("This world is Minecraft {version}. To play in it you need the Eaglercraft {version} game file (one .html). You only choose it once.", &[("version", &version)]));
                ui.add_space(6.0);
                go |= self.found_games(ui, &w, Some(&version));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(tr("Choose game file…")).clicked() {
                        match self.pick_game(&w) { Some(v) if v == version => go = true, Some(v) => self.toast(trf("That is Eaglercraft {got}. This world needs {version}.", &[("got", &v), ("version", &version)])), None => {} }
                    }
                    if ui.button(tr("Look again")).clicked() { self.world_ui.finds = None; }
                });
            });
            if go { self.world_ui.need = None; self.play_world(peer); } else if !open { self.world_ui.need = None; }
        }
        if self.world_ui.console {
            let mut open = true;
            egui::Window::new(tr("Server console")).open(&mut open).default_size([720.0, 420.0]).resizable(true).show(ctx, |ui| self.console(ui, &w, node));
            self.world_ui.console = open;
        }
    }
    fn console(&mut self, ui: &mut egui::Ui, w: &Arc<World>, node: &Node) {
        let up = w.stage() == Stage::Running;
        ui.horizontal(|ui| {
            if up { ui.colored_label(GREEN, format!("● {} {}", tr("Running"), w.version())); } else { ui.colored_label(MUTED, tr("The server isn't running.")); }
            ui.label(egui::RichText::new(trf("{n} friends playing", &[("n", &node.world_players().len().to_string())])).small().color(MUTED));
        });
        let log = w.log_tail();
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::both().id_source("world-console").max_height((ui.available_height() - 64.0).max(80.0)).auto_shrink([false, false]).stick_to_bottom(true).show_rows(ui, row, log.len(), |ui, r| {
            for l in &log[r] {
                let c = if l.starts_with("> ") { accent() } else if l.contains("/ERROR]") || l.contains("/FATAL]") { DND } else if l.contains("/WARN]") { IDLE } else { TEXT };
                ui.add(egui::Label::new(egui::RichText::new(l).monospace().color(c)).wrap(false));
            }
        });
        ui.horizontal(|ui| {
            let s = &mut self.world_ui;
            let r = ui.add_enabled(up, egui::TextEdit::singleline(&mut s.line).id(egui::Id::new("world-cmd")).font(egui::TextStyle::Monospace).hint_text(tr("A command, like: list   or   gamemode creative Ray")).desired_width(ui.available_width() - 70.0));
            if r.has_focus() && !s.said.is_empty() {
                let (older, newer) = ui.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown)));
                if older { s.back = (s.back + 1).min(s.said.len()); }
                if newer { s.back = s.back.saturating_sub(1); }
                if older || newer { s.line = if s.back == 0 { String::new() } else { s.said[s.said.len() - s.back].clone() }; }
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.add_enabled(up, egui::Button::new(tr("Run"))).clicked() || enter) && !s.line.trim().is_empty() {
                let line = std::mem::take(&mut s.line);
                w.command(&line);
                if s.said.last() != Some(&line) { s.said.push(line); }
                s.back = 0;
                r.request_focus();
            }
        });
        ui.label(egui::RichText::new(tr("Commands run as the server itself, so they can do anything in your world. Only you have this console.")).small().color(MUTED));
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
    }

    /// Play in a friend's world (None = my own).
    pub fn play_world(&mut self, peer: Option<(PublicId, String)>) {
        let Some(w) = self.world.clone() else { return };
        // (Closed worlds have no version: then the engine says why it can't be joined.)
        let version = match &peer { Some((id, _)) => self.node().and_then(|n| n.friend_world_version(*id)), None => Some(w.version()) };
        if let Some(v) = version.filter(|v| !w.has_game(v)) { self.world_ui.finds = None; self.world_ui.need = Some((peer, v)); return; }
        let id = peer.map(|p| p.0);
        self.toast(match world::memory_gb() {
            Some(gb) if gb < 5.3 => trf("Opening the world… The game needs about 5 GB of memory and this computer has {n} GB. If it closes by itself, give the virtual machine more memory.", &[("n", &format!("{gb:.1}"))]),
            _ => tr("Opening the world…").to_string(),
        });
        let (flash, ctx) = (self.flash.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let r = w.play(id).await;
            *flash.lock().unwrap() = r.err().unwrap_or_default();
            ctx.request_repaint();
        });
    }
    /// My own world is up (for the button next to my friends).
    pub fn my_world_running(&self) -> bool { self.world.as_ref().map_or(false, |w| w.stage() == Stage::Running) }

    /// The world entries in a friend's menu.
    pub fn world_menu(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        let open = node.friend_world_open(c.id);
        let label = egui::RichText::new(format!("🌍 {}", tr("Join world")));
        if ui.button(if open { label.color(GREEN) } else { label }).on_hover_text(if open { tr("Their Minecraft world is open.") } else { tr("Works while they're hosting their Minecraft world.") }).clicked() {
            self.play_world(Some((c.id, c.name.clone())));
            ui.close_menu();
        }
        if self.world.as_ref().map_or(false, |w| w.cfg().host) {
            let ok = node.world_allowed(c.id);
            if ui.button(if ok { tr("Keep out of my world") } else { tr("Let into my world") }).clicked() { node.set_world_allowed(c.id, !ok); ui.close_menu(); }
        }
    }

    pub fn s_world(&mut self, ui: &mut egui::Ui, node: &Node) {
        let Some(w) = self.world.clone() else { return };
        let cfg = w.cfg();
        let small = |s: &str| egui::RichText::new(s).small().color(MUTED);
        let h = |ui: &mut egui::Ui, s: &str| { ui.add_space(10.0); ui.label(egui::RichText::new(s).strong().size(16.0).color(BRIGHT)); };

        h(ui, tr("Game file"));
        ui.label(small(tr("Worlds are played with Eaglercraft, one .html file for each Minecraft version. Anarchia keeps a copy and opens the right one for each world. Friends need the file too.")));
        let have = w.game_versions();
        ui.horizontal_wrapped(|ui| {
            for v in &have { ui.colored_label(GREEN, format!("✔ {v}")); }
            if ui.button(tr("Choose game file…")).clicked() { self.pick_game(&w); }
            if ui.button(tr("Look again")).clicked() { self.world_ui.finds = None; }
        });
        self.found_games(ui, &w, None);

        h(ui, tr("My skin"));
        if self.skin_tex.is_none() {
            // `None` inside = looked, there is none.
            self.skin_tex = Some(w.skin().map(|i| ui.ctx().load_texture("my-skin", front(&i, cfg.slim), egui::TextureOptions::NEAREST)));
        }
        ui.horizontal(|ui| {
            let tex = self.skin_tex.clone().flatten();
            if let Some(t) = &tex { ui.image((t.id(), egui::vec2(48.0, 96.0))); }
            ui.vertical(|ui| {
                if ui.button(tr("Choose skin…")).clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("PNG", &["png"]).pick_file() { if let Err(e) = w.set_skin(Some(&p)) { self.toast(e); } self.skin_tex = None; }
                }
                let mut slim = cfg.slim;
                if ui.checkbox(&mut slim, tr("Slim arms")).changed() { w.set_cfg(|c| c.slim = slim); self.skin_tex = None; }
                if tex.is_some() && ui.button(tr("Remove")).clicked() { let _ = w.set_skin(None); self.skin_tex = None; }
            });
        });
        ui.label(small(tr("Used when you join a world. For now other players see a default skin.")));

        h(ui, tr("Host my world"));
        ui.label(small(if cfg!(windows) { tr("Your own always-on Minecraft world. It keeps running when you leave the game or close Anarchia's window (it stays in the tray), until you exit Anarchia there or switch the world off here. Friends right-click your name to join, over Tor; it's never open to the internet.") }
            else { tr("Your own Minecraft world. It keeps running when you leave the game, until you close Anarchia or switch it off here. Friends right-click your name to join, over Tor; it's never open to the internet.") }));
        // Which Minecraft: chosen before anything is downloaded.
        if !self.world_ui.asked_versions { self.world_ui.asked_versions = true; w.load_versions(); }
        let now = w.version();
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Minecraft version"));
            let mark = |v: &str| if have.iter().any(|h| h == v) { format!("{v}  ✔") } else { v.to_string() };
            ui.add_enabled_ui(!cfg.host && matches!(w.stage(), Stage::Off | Stage::Failed(_) | Stage::NoJava(_)), |ui| {
                egui::ComboBox::from_id_source("world-version").selected_text(mark(&now)).show_ui(ui, |ui| {
                    let mut all = have.clone();
                    all.extend(w.versions().into_iter().map(|v| v.id).filter(|v| !have.contains(v)));
                    if !all.contains(&now) { all.push(now.clone()); }
                    for v in all { if ui.selectable_label(v == now, mark(&v)).clicked() { w.set_cfg(|c| c.version = Some(v)); } }
                });
            }).response.on_disabled_hover_text(tr("Switch hosting off first to change the version."));
            let (busy, err) = w.versions_state();
            if busy { ui.spinner(); ui.label(small(tr("Getting the list from Mojang over Tor…"))); }
            else if !err.is_empty() { ui.label(small(&err)); if ui.small_button(tr("Try again")).clicked() { w.load_versions(); } }
        });
        if !have.contains(&now) { ui.colored_label(IDLE, trf("You don't have Eaglercraft {version}. Nobody can play in a {version} world without that game file.", &[("version", &now)])); }
        ui.label(small(tr("✔ = you have the game for it. Each version has its own world.")));
        let mut eula = cfg.eula;
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!cfg.host, egui::Checkbox::new(&mut eula, tr("I accept the Minecraft EULA"))).changed() { w.set_cfg(|c| c.eula = eula); }
            if ui.link(tr("Read it")).clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(world::EULA_URL)); }
        });
        let mut on = cfg.host;
        if ui.add_enabled(eula, egui::Checkbox::new(&mut on, tr("Host my world"))).on_disabled_hover_text(tr("Accept the Minecraft EULA first.")).changed() { w.set_hosting(on); }
        match w.stage() {
            Stage::Off => {}
            Stage::Downloading(p) => { ui.label(trf("Downloading the Minecraft server from Mojang over Tor: {n}%", &[("n", &p.to_string())])); }
            Stage::Starting => { ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Starting…")); }); }
            Stage::Stopping => { ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Saving and stopping…")); }); }
            Stage::Running => {
                ui.horizontal(|ui| {
                    ui.colored_label(GREEN, format!("● {}", tr("Running")));
                    if ui.button(format!("▶ {}", tr("Play in my world"))).clicked() { self.play_world(None); }
                });
                let who: Vec<String> = node.world_players().iter().filter_map(|id| self.contacts.iter().find(|c| c.id == *id).map(|c| c.name.clone())).collect();
                if !who.is_empty() { ui.label(trf("Friends in your world: {names}", &[("names", &who.join(", "))])); }
            }
            Stage::NoJava(min) => {
                let n = min.to_string();
                ui.colored_label(IDLE, trf("The Minecraft server needs Java {n} or newer.", &[("n", &n)]));
                ui.horizontal(|ui| {
                    if ui.button(tr("Get Java")).clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(world::java_url(min))); }
                    if ui.button(tr("Choose Java…")).clicked() {
                        if let Some(p) = rfd::FileDialog::new().set_title(if cfg!(windows) { "java.exe" } else { "java" }).pick_file() {
                            if world::good_java(&p, min) { w.set_cfg(|c| c.java = Some(p)); w.start(); } else { self.toast(trf("That isn't Java {n} or newer.", &[("n", &n)])); }
                        }
                    }
                    if ui.button(tr("Try again")).clicked() { w.start(); }
                });
            }
            Stage::Failed(e) => { ui.colored_label(DND, e); if ui.button(tr("Try again")).clicked() { w.start(); } }
        }
        let out: Vec<(PublicId, String)> = self.contacts.iter().filter(|c| c.request == FriendState::Accepted && !c.blocked && !node.world_allowed(c.id)).map(|c| (c.id, c.name.clone())).collect();
        if cfg.host && !out.is_empty() {
            ui.label(tr("Kept out:"));
            for (id, name) in out { ui.horizontal(|ui| { ui.label(name); if ui.small_button(tr("Let into my world")).clicked() { node.set_world_allowed(id, true); } }); }
        }
        if w.server_dir().is_dir() {
            ui.horizontal(|ui| {
                if ui.button(tr("Server console")).clicked() { self.world_ui.console = true; }
                if ui.button(tr("Open world folder")).clicked() { crate::ui_chat::open_path(&w.server_dir()); }
            });
        }
    }
}

/// The skin as seen from the front (16×32), for the preview.
fn front(s: &image::RgbaImage, slim: bool) -> egui::ColorImage {
    let old = s.height() == 32;
    let arm = if slim { 3 } else { 4 };
    let mut o = egui::ColorImage::new([16, 32], egui::Color32::TRANSPARENT);
    // (from x, y, width, height) -> (to x, y), mirrored for old skins' left arm and leg.
    let mut put = |sx: u32, sy: u32, w: u32, h: u32, dx: u32, dy: u32, flip: bool| for y in 0..h { for x in 0..w {
        let p = s.get_pixel(sx + if flip { w - 1 - x } else { x }, sy + y).0;
        if p[3] > 127 { o.pixels[((dy + y) * 16 + dx + x) as usize] = egui::Color32::from_rgb(p[0], p[1], p[2]); }
    } };
    put(8, 8, 8, 8, 4, 0, false); put(20, 20, 8, 12, 4, 8, false);
    put(44, 20, arm, 12, 4 - arm, 8, false); put(4, 20, 4, 12, 4, 20, false);
    if old { put(44, 20, arm, 12, 12, 8, true); put(4, 20, 4, 12, 8, 20, true); } else { put(36, 52, arm, 12, 12, 8, false); put(20, 52, 4, 12, 8, 20, false); }
    // The second layer.
    put(40, 8, 8, 8, 4, 0, false);
    if !old { put(20, 36, 8, 12, 4, 8, false); put(44, 36, arm, 12, 4 - arm, 8, false); put(52, 52, arm, 12, 12, 8, false); put(4, 36, 4, 12, 4, 20, false); put(4, 52, 4, 12, 8, 20, false); }
    o
}
