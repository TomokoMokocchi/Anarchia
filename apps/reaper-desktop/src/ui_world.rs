//! Minecraft (Eaglercraft) worlds: Settings > Game world, and "Join world" on a friend.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::world::{self, Stage};
use crate::{ui_settings::STab, App};
use eframe::egui;
use reaper_core::identity::PublicId;
use reaper_node::{ContactView, FriendState, Node};

impl App {
    /// Play in a friend's world (None = my own).
    pub fn play_world(&mut self, peer: Option<(PublicId, String)>) {
        let Some(w) = self.world.clone() else { return };
        if !w.has_game() {
            self.show_settings = true; self.settings_tab = STab::World; self.settings_page_open = true;
            self.toast(tr("First choose your Eaglercraft game file here."));
            return;
        }
        let (title, id) = match peer { Some((id, name)) => (trf("{name}'s world", &[("name", &name)]), Some(id)), None => (tr("My world").to_string(), None) };
        self.toast(tr("Opening the world…"));
        let (flash, ctx) = (self.flash.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let r = w.play(id, title).await;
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
        ui.label(small(tr("Worlds are played with Eaglercraft 26.2. Choose its .html file; Anarchia keeps a copy. Friends need the file too.")));
        ui.horizontal(|ui| {
            if w.has_game() { ui.colored_label(GREEN, format!("✔ {}", tr("Ready"))); }
            if ui.button(tr("Choose game file…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("Eaglercraft", &["html", "htm"]).pick_file() { if let Err(e) = w.set_game(&p) { self.toast(e); } }
            }
        });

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
            Stage::NoJava => {
                ui.colored_label(IDLE, tr("The Minecraft server needs Java 25 or newer."));
                ui.horizontal(|ui| {
                    if ui.button(tr("Get Java")).clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(world::JAVA_URL)); }
                    if ui.button(tr("Choose Java…")).clicked() {
                        if let Some(p) = rfd::FileDialog::new().set_title(if cfg!(windows) { "java.exe" } else { "java" }).pick_file() {
                            if world::good_java(&p) { w.set_cfg(|c| c.java = Some(p)); w.start(); } else { self.toast(tr("That isn't Java 25 or newer.")); }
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
            if ui.button(tr("Open world folder")).clicked() { crate::ui_chat::open_path(&w.server_dir()); }
            let log = w.log_tail();
            if !log.is_empty() {
                egui::CollapsingHeader::new(tr("Server log")).show(ui, |ui| egui::ScrollArea::vertical().id_source("world-log").max_height(160.0).stick_to_bottom(true).show(ui, |ui| for l in &log { ui.label(egui::RichText::new(l).small().monospace()); }));
            }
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
