//! The GIF button by the message box: my GIF library (imported GIFs, kept in my cloud too).
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::App;
use eframe::egui::{self, Sense, Vec2};
use reaper_node::Node;
use std::path::{Path, PathBuf};

impl App {
    /// The GIF button and its library popup. Returns the GIF picked to send.
    pub(crate) fn gif_button(&mut self, ui: &mut egui::Ui, node: &Node, id: &str) -> Option<PathBuf> {
        let popup = ui.make_persistent_id(id);
        let btn = ui.add(egui::Button::new(egui::RichText::new("GIF").strong().size(12.0)).frame(false)).on_hover_text(tr("Your GIFs"));
        if btn.clicked() { ui.memory_mut(|m| m.toggle_popup(popup)); }
        let mut picked = None;
        let play = self.settings.gif_autoplay != reaper_core::settings::GifAutoplay::Never;
        if !ui.memory(|m| m.is_popup_open(popup)) { return None; }
        // Opens up and to the left of the button (it sits at the right end of the message box).
        let area = egui::Area::new(popup).order(egui::Order::Foreground).constrain(true)
            .fixed_pos(btn.rect.right_top() - Vec2::new(0.0, 4.0)).pivot(egui::Align2::RIGHT_BOTTOM)
            .show(ui.ctx(), |ui| egui::Frame::popup(ui.style()).show(ui, |ui| {
            ui.set_width(360.0_f32.min(ui.ctx().screen_rect().width() - 24.0));
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tr("YOUR GIFS")).small().strong().color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(format!("➕ {}", tr("Import GIFs…"))).clicked() { self.pick_gifs(node); }
                });
            });
            let gifs = node.gifs();
            if gifs.is_empty() {
                ui.label(egui::RichText::new(tr("Import GIFs to send them in any chat. They're saved in your cloud too (encrypted), so they come with your account to other devices.")).small().color(DIM));
            }
            let waiting = gifs.iter().filter(|g| !g.in_cloud).count();
            if !gifs.is_empty() {
                let status = if !node.has_backup_store() { tr("Only on this device: link a cloud (Settings > Cloud backups) to keep them there too.").to_string() }
                    else if waiting > 0 { trf("Saving {n} to your cloud…", &[("n", &waiting.to_string())]) }
                    else { tr("All saved in your cloud.").to_string() };
                ui.label(egui::RichText::new(status).small().color(DIM));
            }
            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::splat(4.0);
                    for g in &gifs {
                        let size = Vec2::new(112.0, 84.0);
                        let Some(path) = g.path.clone() else {
                            ui.add_sized(size, egui::Label::new(egui::RichText::new(tr("from your cloud…")).small().color(DIM)));
                            continue;
                        };
                        let resp = match self.images.get(ui.ctx(), &path) {
                            Some(m) => {
                                let tex = m.texture(ui.ctx(), play);
                                let s = tex.size_vec2();
                                let k = (size.x / s.x).min(size.y / s.y);
                                let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                                let img = egui::Rect::from_center_size(rect.center(), s * k);
                                ui.painter().rect_filled(rect, 4.0, RAIL);
                                egui::Image::new((tex.id(), s * k)).rounding(4.0).paint_at(ui, img);
                                if resp.hovered() { ui.painter().rect_stroke(rect, 4.0, egui::Stroke::new(2.0_f32, accent())); }
                                resp
                            }
                            None => ui.add_sized(size, egui::Button::new(egui::RichText::new(&g.name).small())),
                        };
                        let resp = resp.on_hover_text(format!("{}  ({})", g.name, crate::widgets::human_size(g.size)));
                        if resp.clicked() { picked = Some(path.clone()); }
                        let gid = g.id.clone();
                        resp.context_menu(|ui| {
                            if ui.button(tr("Remove from my GIFs")).clicked() { node.remove_gif(&gid); self.images.forget(&path); ui.close_menu(); }
                        });
                    }
                });
            });
        }));
        let away = (area.response.clicked_elsewhere() && !btn.clicked()) || ui.input(|i| i.key_pressed(egui::Key::Escape));
        if picked.is_some() || away { ui.memory_mut(|m| m.close_popup()); }
        picked
    }

    /// Pick GIF files to import (several at once on desktop; one at a time on phones).
    fn pick_gifs(&mut self, node: &Node) {
        #[cfg(not(target_os = "android"))]
        {
            if let Some(files) = crate::platform::FileDialog::new().set_title(tr("Import GIFs")).add_filter("GIF", &["gif"]).pick_files() {
                for p in files { self.import_gif_file(node, &p); }
            }
        }
        #[cfg(target_os = "android")]
        {
            match crate::platform::start_pick(crate::platform::PickKind::Image, &tr("Import GIFs")) {
                Some(Some(p)) => self.import_gif_file(node, &p),
                Some(None) => {}
                None => self.picking = Some(crate::account_ui::PickFor::Gif),
            }
        }
    }

    pub(crate) fn import_gif_file(&mut self, node: &Node, p: &Path) {
        let name = p.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match std::fs::read(p).map_err(|e| e.to_string()).and_then(|b| node.import_gif(&name, &b).map_err(|e| e.to_string())) {
            Ok(_) => {}
            Err(e) => self.toast(format!("{name}: {e}")),
        }
    }
}
