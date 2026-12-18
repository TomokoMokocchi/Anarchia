//! A DM: header, call panel, messages (inline images/videos, files), composer with attach/paste/drop.
//! Also the call controls, the incoming-call popup and the per-friend cloud backup dialog.
use crate::Fit;
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::{self, human_size, status_label};
use crate::{hexid, media, player, App, Modal, View};
use eframe::egui::{self, Color32, Sense, Vec2};
use reaper_cloud::Provider;
use reaper_core::call::Track;
use reaper_core::identity::PublicId;
use reaper_node::{CallStage, ChatAttachment, ChatMsg, ContactView, FileState, FriendState, MsgState, Node};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// How long the "Call: ended" note stays after a call.
const CALL_NOTE_SECS: f32 = 8.0;

fn state_label(s: MsgState) -> (&'static str, Color32) {
    match s {
        MsgState::Queued => (tr("waiting to send"), IDLE),
        MsgState::Sent => (tr("sent"), DIM),
        MsgState::Delivered => (tr("delivered"), DIM),
        MsgState::Read => (tr("read"), GREEN),
    }
}

/// Open a file or folder with the OS.
pub fn open_path(p: &Path) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::ui_files::built_in() { crate::ui_files::ask(p); return; }
    #[cfg(windows)] { let _ = std::process::Command::new("explorer").arg(p).spawn(); }
    #[cfg(target_os = "macos")] { let _ = std::process::Command::new("open").arg(p).spawn(); }
    #[cfg(all(unix, not(target_os = "macos")))] { let _ = std::process::Command::new("xdg-open").arg(p).spawn(); }
}
pub fn show_in_folder(p: &Path) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::ui_files::built_in() { crate::ui_files::ask(p); return; }
    #[cfg(windows)] { let _ = std::process::Command::new("explorer").arg(format!("/select,{}", p.display())).spawn(); }
    #[cfg(not(windows))] { if let Some(d) = p.parent() { open_path(d); } }
}

impl App {
    pub fn start_call(&mut self, node: &Node, id: PublicId) {
        self.open_dm(id);
        // Ask for the microphone now (phones prompt on this), so the caller isn't silently muted —
        // previously the prompt only appeared for the person being called.
        let _ = crate::platform::mic_allowed(true);
        self.set_call_msg(tr("Calling…").into());
        let (n, flash) = (node.clone(), self.flash.clone());
        self.rt.spawn(async move { if let Err(e) = n.start_call(id).await { *flash.lock().unwrap() = e.to_string(); } });
    }

    /// "Voice Connected" strip for a server voice channel.
    pub fn voice_strip(&mut self, ui: &mut egui::Ui, node: &Node) {
        let Some((sid, ch)) = node.voice_channel() else { return };
        let s = self.servers.iter().find(|s| s.id == sid).cloned();
        let chan = s.as_ref().and_then(|s| s.channels.iter().find(|c| c.0.id == ch)).map(|c| c.0.name.trim_start_matches(reaper_core::server::VOICE_PREFIX).to_string()).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(format!("📶 {}", tr("Voice Connected"))).strong().color(GREEN));
                let label = match &s { Some(s) if s.is_group => crate::ui_home::group_title(&s.name), Some(s) => format!("{chan} / {}", s.name), None => chan.clone() };
                if ui.link(egui::RichText::new(label).small().color(MUTED)).clicked() { self.view = View::Server(sid, ch); }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new("📵").fill(DND)).on_hover_text(tr("Disconnect")).clicked() { node.leave_voice(); self.dirty = true; }
                if let Some(g) = &self.group_audio {
                    let deaf = g.knobs.deafened.load(Ordering::Relaxed);
                    if ui.selectable_label(deaf, "🎧").on_hover_text(if deaf { tr("Undeafen") } else { tr("Deafen") }).clicked() { g.knobs.deafened.store(!deaf, Ordering::Relaxed); }
                    let muted = g.knobs.muted.load(Ordering::Relaxed);
                    if ui.selectable_label(muted, if muted { "🔇" } else { "🎤" }).on_hover_text(if muted { tr("Unmute") } else { tr("Mute") }).clicked() { g.knobs.muted.store(!muted, Ordering::Relaxed); }
                }
            });
        });
        if let Some(e) = self.group_audio.as_ref().and_then(|g| g.error.clone()) { ui.label(egui::RichText::new(e).small().color(DND)); }
        ui.separator();
    }

    /// Small "Voice Connected" strip above the user panel while in a call.
    pub fn call_strip(&mut self, ui: &mut egui::Ui, node: &Node) {
        let Some(info) = node.call_info() else { return };
        let name = self.contacts.iter().find(|c| c.id == info.peer).map(|c| c.name.clone()).unwrap_or_default();
        let (label, col) = match info.stage { CallStage::Active => (tr("Voice Connected"), GREEN), CallStage::Ringing { incoming: true } => (tr("Incoming call"), IDLE), _ => (tr("Calling…"), IDLE) };
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(format!("📶 {label}")).strong().color(col));
                if ui.link(egui::RichText::new(&name).small().color(MUTED)).clicked() { self.open_dm(info.peer); }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new("📵").fill(DND)).on_hover_text(tr("Disconnect")).clicked() { let n = node.clone(); self.rt.spawn(async move { n.end_call().await; }); }
                if info.stage == CallStage::Active {
                    let sharing = self.share.is_some();
                    if ui.selectable_label(sharing, "🖥").on_hover_text(if sharing { tr("Stop sharing") } else { tr("Share your screen") }).clicked() { self.toggle_share(node); }
                }
            });
        });
        ui.separator();
    }

    pub fn toggle_share(&mut self, node: &Node) {
        if self.share.take().is_some() {
            let n = node.clone();
            self.rt.spawn(async move { n.set_sharing(Track::Screen, false).await; n.set_sharing(Track::ScreenAudio, false).await; });
        } else {
            self.share_sources = media::list_sources();
            self.modal = Modal::SharePicker;
        }
    }

    pub fn incoming_call_window(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(info) = node.call_info() else { return };
        if info.stage != (CallStage::Ringing { incoming: true }) { return; }
        let name = self.contacts.iter().find(|c| c.id == info.peer).map(|c| c.name.clone()).unwrap_or_default();
        egui::Window::new(tr("Incoming call")).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                let _ = self.face_plain(ui, node, info.peer, &name, 72.0, None, SIDEBAR);
                ui.label(egui::RichText::new(&name).strong().size(18.0).color(BRIGHT));
                ui.label(egui::RichText::new(tr("is calling you")).color(MUTED));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(egui::RichText::new(format!("📞 {}", tr("Accept"))).color(Color32::WHITE)).fill(GREEN)).clicked() {
                        let (n, flash) = (node.clone(), self.flash.clone());
                        self.rt.spawn(async move { if let Err(e) = n.accept_call().await { *flash.lock().unwrap() = e.to_string(); } });
                        self.open_dm(info.peer);
                    }
                    if ui.add(egui::Button::new(egui::RichText::new(format!("📵 {}", tr("Decline"))).color(Color32::WHITE)).fill(DND)).clicked() {
                        let n = node.clone(); self.rt.spawn(async move { n.end_call().await; });
                    }
                });
            });
        });
    }

    /// Call area at the top of the DM: their screen, levels, controls.
    fn call_panel(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        let Some(info) = node.call_info().filter(|i| i.peer == c.id) else {
            if !self.call_msg.is_empty() && node.call_info().is_none() {
                // A leftover "Call: ended" note fades out by itself after a few seconds.
                let age = self.call_msg_at.elapsed().as_secs_f32();
                if age > CALL_NOTE_SECS { self.call_msg.clear(); return; }
                let alpha = ((CALL_NOTE_SECS - age) / 1.5).clamp(0.0, 1.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("{}: {}", tr("Call"), self.call_msg)).small().color(MUTED.gamma_multiply(alpha)));
                    if ui.small_button("✖").clicked() { self.call_msg.clear(); }
                });
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
            return;
        };
        egui::Frame::none().fill(Color32::from_rgb(0x1a, 0x1b, 0x1e)).rounding(8.0).inner_margin(12.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            match info.stage {
                CallStage::Ringing { incoming: false } => { ui.horizontal(|ui| { ui.spinner(); ui.label(trf("Calling {name}…", &[("name", &c.name)])); }); }
                CallStage::Ringing { incoming: true } => { ui.label(trf("{name} is calling you", &[("name", &c.name)])); }
                CallStage::Active => {
                    // Their camera and my self-view, side by side.
                    let cam_remote = info.remote_tracks.contains(&Track::Video);
                    if cam_remote || self.camera.is_some() {
                        ui.horizontal(|ui| {
                            if cam_remote {
                                if let Some(img) = self.remote_cam.frame.lock().unwrap().take() {
                                    match &mut self.cam_tex { Some(t) => t.set(img, egui::TextureOptions::LINEAR), None => self.cam_tex = Some(ui.ctx().load_texture("remote-cam", img, egui::TextureOptions::LINEAR)) }
                                }
                                match &self.cam_tex {
                                    Some(t) => { let w = (ui.available_width() * 0.62).min(480.0); if ui.add(egui::Image::new((t.id(), Vec2::new(w, w * 9.0 / 16.0))).rounding(6.0).sense(Sense::click())).on_hover_text(tr("Tap to view full screen")).clicked() { ui.ctx().memory_mut(|m| m.data.insert_temp(egui::Id::new("call-fs"), 1u8)); } }
                                    None => { ui.spinner(); ui.label(tr("Waiting for their camera…")); }
                                }
                            }
                            if let Some(cam) = &self.camera {
                                if let Some(img) = cam.preview.lock().unwrap().take() {
                                    match &mut self.cam_preview_tex { Some(t) => t.set(img, egui::TextureOptions::LINEAR), None => self.cam_preview_tex = Some(ui.ctx().load_texture("my-cam", img, egui::TextureOptions::LINEAR)) }
                                }
                                ui.vertical(|ui| {
                                    if let Some(t) = &self.cam_preview_tex { ui.add(egui::Image::new((t.id(), Vec2::new(176.0, 99.0))).rounding(6.0)); } else { ui.spinner(); }
                                    ui.label(egui::RichText::new(tr("You")).small().color(MUTED));
                                });
                            }
                        });
                        if let Some(e) = self.camera.as_ref().and_then(|c| c.error.lock().unwrap().clone()) { ui.label(egui::RichText::new(format!("{}: {e}", tr("Camera"))).small().color(DND)); }
                        // Your outgoing camera quality (live, like the screenshare controls).
                        if let Some(cam) = &self.camera {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(egui::RichText::new(format!("📷 {}", tr("Your camera"))).small().color(MUTED));
                                let mut q = cam.knobs.quality.load(Ordering::Relaxed);
                                let mut fps = cam.knobs.fps.load(Ordering::Relaxed);
                                egui::ComboBox::from_id_source("cam-q").selected_text(match q { 0..=39 => tr("Low"), 40..=69 => tr("Medium"), _ => tr("High") }).show_ui(ui, |ui| {
                                    for (v, name) in [(30u32, tr("Low")), (55, tr("Medium")), (80, tr("High"))] { if ui.selectable_label(q == v, name).clicked() { q = v; } }
                                });
                                egui::ComboBox::from_id_source("cam-fps").selected_text(format!("{fps} FPS")).show_ui(ui, |ui| {
                                    for v in [5u32, 10, 15, 20, 30] { if ui.selectable_label(fps == v, format!("{v} FPS")).clicked() { fps = v; } }
                                });
                                cam.knobs.quality.store(q, Ordering::Relaxed);
                                cam.knobs.fps.store(fps, Ordering::Relaxed);
                            });
                        }
                        ui.add_space(6.0);
                    }
                    // Their screen, if they're sharing.
                    let sharing_remote = info.remote_tracks.contains(&Track::Screen);
                    if sharing_remote {
                        if let Some(img) = self.remote_screen.frame.lock().unwrap().take() {
                            match &mut self.screen_tex { Some(t) => t.set(img, egui::TextureOptions::LINEAR), None => self.screen_tex = Some(ui.ctx().load_texture("remote-screen", img, egui::TextureOptions::LINEAR)) }
                        }
                        if let Some(t) = &self.screen_tex {
                            let sz = t.size_vec2();
                            let k = (ui.available_width() / sz.x).min(420.0 / sz.y);
                            if ui.add(egui::Image::new((t.id(), sz * k)).rounding(4.0).sense(Sense::click())).on_hover_text(tr("Tap to view full screen")).clicked() { ui.ctx().memory_mut(|m| m.data.insert_temp(egui::Id::new("call-fs"), 2u8)); }
                            let stale = self.remote_screen.updated.lock().unwrap().map_or(true, |u| u.elapsed() > Duration::from_secs(3));
                            ui.label(egui::RichText::new(if stale { tr("Waiting for their screen…") } else { tr("Their screen") }).small().color(MUTED));
                        } else { ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Waiting for their screen…")); }); }
                        ui.add_space(6.0);
                    }
                    ui.horizontal(|ui| {
                        let secs = crate::ui_home::now().saturating_sub(info.since);
                        ui.label(egui::RichText::new(format!("🔊 {} · {:02}:{:02}", tr("In call"), secs / 60, secs % 60)).color(GREEN));
                        if let Some(a) = &self.call_audio {
                            meter(ui, tr("You"), a.knobs.mic_level.get());
                            meter(ui, &c.name, a.knobs.peer_level.get());
                        }
                    });
                    // This friend's volume (remembered), mine, theirs.
                    ui.horizontal(|ui| {
                        let key = hexid(&c.id);
                        let mut v = self.settings.user_volume(&key);
                        if ui.add(egui::Slider::new(&mut v, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(trf("{name}'s volume", &[("name", &c.name)]))).changed() { self.settings.voice.user_volume.insert(key, v); }
                    });
                    if sharing_remote {
                        ui.horizontal(|ui| { ui.add(egui::Slider::new(&mut self.settings.screenshare.incoming_audio_volume, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("Their screen audio"))); });
                    }
                    if let Some(sh) = &self.share {
                        ui.separator();
                        ui.label(egui::RichText::new(format!("🖥 {} · {} {}", tr("You're sharing"), sh.knobs.sent.load(Ordering::Relaxed), tr("frames sent"))).color(accent()));
                        let ss = &mut self.settings.screenshare;
                        ui.horizontal_wrapped(|ui| {
                            egui::ComboBox::from_id_source("q-res").selected_text(format!("{}p", ss.height)).show_ui(ui, |ui| { for h in [240, 360, 420, 480, 720, 1080, 1440] { ui.selectable_value(&mut ss.height, h, format!("{h}p")); } });
                            egui::ComboBox::from_id_source("q-fps").selected_text(format!("{} FPS", ss.fps)).show_ui(ui, |ui| { for f in [5, 10, 15, 20, 30, 60] { ui.selectable_value(&mut ss.fps, f, format!("{f} FPS")); } });
                            ui.add(egui::Slider::new(&mut ss.quality, 10..=95).text(tr("quality")));
                            if sh.has_audio() { ui.add(egui::Slider::new(&mut ss.audio_volume, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("shared audio volume"))); }
                        });
                        if let Some(e) = &sh.audio_error { ui.label(egui::RichText::new(format!("{}: {e}", tr("No audio"))).small().color(IDLE)); }
                    }
                    if !self.call_msg.is_empty() && self.call_msg != tr("Calling…") { ui.label(egui::RichText::new(&self.call_msg).small().color(IDLE)); }
                }
            }
            ui.horizontal_wrapped(|ui| {
                if let Some(a) = &self.call_audio {
                    let muted = a.knobs.muted.load(Ordering::Relaxed);
                    if ui.selectable_label(muted, if muted { format!("🔇 {}", tr("Unmute")) } else { format!("🎤 {}", tr("Mute")) }).clicked() { a.knobs.muted.store(!muted, Ordering::Relaxed); }
                    let deaf = a.knobs.deafened.load(Ordering::Relaxed);
                    if ui.selectable_label(deaf, format!("🎧 {}", if deaf { tr("Undeafen") } else { tr("Deafen") })).clicked() { a.knobs.deafened.store(!deaf, Ordering::Relaxed); }
                }
                if info.stage == CallStage::Active {
                    let cam = self.camera.is_some();
                    if ui.selectable_label(cam, format!("📷 {}", if cam { tr("Camera off") } else { tr("Camera on") })).clicked() { self.toggle_camera(node); }
                    let sharing = self.share.is_some();
                    if ui.selectable_label(sharing, format!("🖥 {}", if sharing { tr("Stop sharing") } else { tr("Share screen") })).clicked() { self.toggle_share(node); }
                }
                if ui.add(egui::Button::new(egui::RichText::new(format!("📵 {}", tr("Hang up"))).color(Color32::WHITE)).fill(DND)).clicked() { let n = node.clone(); self.rt.spawn(async move { n.end_call().await; }); }
            });
        });
        ui.add_space(6.0);
    }

    pub fn share_picker(&mut self, ctx: &egui::Context, node: &Node) {
        let mut open = true;
        let mut chosen = None;
        egui::Window::new(tr("Share your screen")).open(&mut open).collapsible(false).default_width(520.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            let ss = &mut self.settings.screenshare;
            ui.horizontal_wrapped(|ui| {
                ui.label(tr("Resolution"));
                egui::ComboBox::from_id_source("p-res").selected_text(format!("{}p", ss.height)).show_ui(ui, |ui| { for h in [240, 360, 420, 480, 720, 1080, 1440] { ui.selectable_value(&mut ss.height, h, format!("{h}p")); } });
                ui.label(tr("Frame rate"));
                egui::ComboBox::from_id_source("p-fps").selected_text(format!("{} FPS", ss.fps)).show_ui(ui, |ui| { for f in [5, 10, 15, 20, 30, 60] { ui.selectable_value(&mut ss.fps, f, format!("{f} FPS")); } });
            });
            ui.add(egui::Slider::new(&mut ss.quality, 10..=95).text(tr("Image quality")));
            let android = cfg!(target_os = "android");
            if !android {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut ss.audio, tr("Include sound"));
                    if ss.audio { ui.add(egui::Slider::new(&mut ss.audio_volume, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("volume"))); }
                });
            }
            ui.label(egui::RichText::new(if android { tr("Higher resolution and frame rate need a faster Tor connection. 420p at 20 FPS is the default. Android asks you once before sharing starts.") } else { tr("Higher resolution and frame rate need a faster Tor connection. 420p at 20 FPS is the default. The sound is everything your computer plays.") }).small().color(MUTED));
            ui.separator();
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                ui.label(egui::RichText::new(tr("SCREENS")).small().strong().color(MUTED));
                for s in self.share_sources.iter().filter(|s| matches!(s.source, media::Source::Monitor(_))) { if ui.button(format!("🖥 {}", s.label)).clicked() { chosen = Some(s.source.clone()); } }
                let wins: Vec<&media::SourceInfo> = self.share_sources.iter().filter(|s| matches!(s.source, media::Source::Window(_))).collect();
                if !android {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(tr("PROGRAMS")).small().strong().color(MUTED));
                    if wins.is_empty() { ui.label(egui::RichText::new(tr("No program windows found.")).small().color(DIM)); }
                }
                for s in wins {
                    let label = if s.app.is_empty() { s.label.clone() } else { format!("{}  —  {}", s.label, s.app) };
                    if ui.button(format!("🗔 {}", label.chars().take(80).collect::<String>())).clicked() { chosen = Some(s.source.clone()); }
                }
            });
            if !android && ui.button(format!("🔄 {}", tr("Refresh list"))).clicked() { self.share_sources = media::list_sources(); }
        });
        if let Some(src) = chosen {
            let sh = media::ScreenShare::start(node, src, &self.settings.screenshare, self.settings.voice.output_device.as_deref());
            let audio = sh.has_audio();
            self.share = Some(sh);
            let n = node.clone();
            self.rt.spawn(async move { n.set_sharing(Track::Screen, true).await; if audio { n.set_sharing(Track::ScreenAudio, true).await; } });
            open = false;
        }
        if !open { self.modal = Modal::None; }
    }

    pub fn dm_view(&mut self, ui: &mut egui::Ui, node: &Node, id: PublicId) {
        let Some(c) = self.contacts.iter().find(|c| c.id == id).cloned() else {
            ui.label(tr("This person is no longer in your list."));
            if ui.button(tr("Back")).clicked() { self.view = View::Friends; }
            return;
        };
        // Header
        ui.horizontal(|ui| {
            self.face(ui, node, c.id, &c.name, 24.0, (c.request == FriendState::Accepted).then_some(c.status), CHAT);
            let nr = ui.add(egui::Label::new(crate::ui_profile::styled_name(&c.name, &c.card, 16.0, BRIGHT).strong()).sense(Sense::click()));
            if nr.clicked() || nr.secondary_clicked() { self.open_profile(c.id, nr.rect.left_bottom() + Vec2::new(0.0, 6.0)); }
            ui.label(egui::RichText::new(match &c.activity { Some(a) => trf("Playing {game}", &[("game", &a.name)]), None => status_label(c.status).to_string() }).small().color(status_color(c.status)));
            if !c.card.status_text.is_empty() { ui.label(egui::RichText::new(format!("· {}", c.card.status_text)).small().color(MUTED)); }
            crate::ui_home::backup_badges(ui, &c);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("•••", |ui| self.contact_menu(ui, node, &c));
                if ui.selectable_label(self.search_open, "🔍").on_hover_text(tr("Search messages (Ctrl+F)")).clicked() { self.search_open = !self.search_open; }
                if ui.selectable_label(c.muted, if c.muted { "🔕" } else { "🔔" }).on_hover_text(if c.muted { tr("Unmute conversation (you'll still be notified when they ping you)") } else { tr("Mute conversation (you'll still be notified when they ping you)") }).clicked() { node.set_muted(id, !c.muted); self.dirty = true; }
                let can_call = c.request == FriendState::Accepted && !c.blocked && node.call_info().is_none();
                if ui.add_enabled(can_call, egui::Button::new("📞")).on_hover_text(tr("Start a voice call")).clicked() { self.start_call(node, id); }
                if ui.small_button("☁").on_hover_text(tr("Cloud backup settings for this friend")).clicked() { self.backup_confirm = Some(id); self.backup_ack = false; self.backup_msg.lock().unwrap().clear(); }
            });
        });
        ui.separator();
        self.call_panel(ui, node, &c);

        // Composer (bottom) first so the message list fills the rest.
        egui::TopBottomPanel::bottom("composer").frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(0.0, 6.0))).show_separator_line(false).show_inside(ui, |ui| self.composer(ui, node, &c));

        // They deleted their identity: say when their messages here go.
        if let Some(when) = node.deleted_friends().get(&id).copied() {
            let left = when.saturating_sub(crate::ui_home::now());
            let t = if left < 3600 { tr("within the hour").to_string() } else if left < 2 * 86_400 { trf("in {n} hours", &[("n", &(left / 3600).to_string())]) } else { trf("in {n} days", &[("n", &(left / 86_400).to_string())]) };
            banner(ui, &trf("This person deleted their identity. Their messages here are wiped {when}.", &[("when", &t)]), IDLE);
        }
        // Banners for requests / blocked / removed.
        match (c.request, c.blocked) {
            (_, true) => { banner(ui, tr("You blocked this person. Unblock them to talk again."), DND); }
            (FriendState::Incoming, _) => {
                egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(10.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(trf("{name} wants to be your friend. Nothing they send reaches you until you accept.", &[("name", &c.name)])).color(BRIGHT));
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new(egui::RichText::new(tr("Accept")).color(Color32::WHITE)).fill(GREEN)).clicked() { let _ = node.accept_friend(id); self.dirty = true; }
                        if ui.button(tr("Ignore")).clicked() { let n = node.clone(); self.rt.spawn(async move { n.remove_contact(id).await; }); self.view = View::Friends; }
                        if ui.button(tr("Block")).clicked() { node.set_blocked(id, true); self.dirty = true; }
                    });
                });
            }
            (FriendState::Outgoing, _) => banner(ui, &trf("Friend request sent. You can message {name} once they accept.", &[("name", &c.name)]), MUTED),
            (FriendState::Removed, _) => {
                egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(10.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let why = match c.removed_at {
                        Some(t) => trf("{name} removed the friendship ({when}). The history stays here; new messages can't be sent.", &[("name", &c.name), ("when", &widgets::when_full(t))]),
                        None => tr("You're not friends any more. The history stays here; new messages can't be sent.").to_string(),
                    };
                    ui.label(egui::RichText::new(why).color(MUTED));
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new(egui::RichText::new(format!("➕ {}", tr("Add friend again"))).color(Color32::WHITE)).fill(GREEN)).on_hover_text(tr("Sends a friend request over this conversation. If they still have you as a friend, it's fixed right away.")).clicked() {
                            match node.add_friend_again(id) { Ok(()) => self.toast(trf("Friend request sent to {name}. You can chat once they accept.", &[("name", &c.name)])), Err(e) => self.toast(e.to_string()) }
                            self.dirty = true;
                        }
                        if ui.button(tr("Delete conversation")).clicked() { self.confirm_delete = Some(id); }
                    });
                });
            }
            _ => {}
        }

        let me = node.my_id();
        // Minigames: their moves are hidden messages; the game's card shows where it started.
        let games = crate::ui_games::games_in(self.chat.iter().map(|m| (if m.outgoing { me } else { id }, m.sent_at, m.id, m.body.as_str())));
        let names: std::collections::HashMap<PublicId, String> = [(id, c.name.clone())].into_iter().collect();
        let shown = reaper_core::games::shown_steps(&games); // games whose start is gone show at their newest move
        let msgs: Vec<ChatMsg> = self.chat.iter().filter(|m| !reaper_core::games::is_step(&m.body) || shown.contains(&m.id)).cloned().collect();
        let ctx = ui.ctx().clone();
        let online = c.online;
        // The same text sent again and again shows once, with *N.
        let runs = widgets::runs(msgs.len(), |a, b| {
            let (x, y) = (&msgs[a], &msgs[b]);
            x.outgoing == y.outgoing && !x.body.is_empty() && x.body == y.body && x.attachments.is_empty() && y.attachments.is_empty()
        });
        let (start, scroll) = self.visible_from(runs.len(), runs.iter().position(|r| self.jump_to.map_or(false, |j| (r.0..r.0 + r.1).any(|k| msgs[k].id == j))));
        let out = scroll.id_source(("dm-scroll", id.0)).show(ui, |ui| {
            if start > 0 { ui.vertical_centered(|ui| { ui.spinner(); ui.label(egui::RichText::new(tr("Loading older messages…")).small().color(DIM)); }); }
            if msgs.is_empty() {
                ui.add_space(20.0);
                self.face(ui, node, c.id, &c.name, 72.0, None, CHAT);
                ui.label(egui::RichText::new(&c.name).size(24.0).strong().color(BRIGHT));
                ui.label(egui::RichText::new(trf("This is the beginning of your direct message history with {name}.", &[("name", &c.name)])).color(MUTED));
            }
            let mut prev: Option<&ChatMsg> = if start > 0 { Some(&msgs[runs[start - 1].0 + runs[start - 1].1 - 1]) } else { None };
            for &(first, count) in &runs[start..] {
                let m = &msgs[first + count - 1]; // the newest of the run carries the state
                let all_ids: Vec<reaper_core::protocol::MsgId> = msgs[first..first + count].iter().map(|x| x.id).collect();
                let grouped = prev.map_or(false, |p| p.outgoing == m.outgoing && msgs[first].sent_at.saturating_sub(p.sent_at) < 420);
                prev = Some(m);
                let who = if m.outgoing { self.my_name.clone() } else { c.name.clone() };
                let lit = self.highlight.map_or(false, |(h, t)| all_ids.contains(&h) && t.elapsed() < Duration::from_secs(3));
                let bg = if lit { Some(Color32::from_rgba_unmultiplied(0x58, 0x65, 0xf2, 0x40)) } else if m.mentions_me { Some(MENTION_BG) } else { None };
                let frame = egui::Frame::none().fill(bg.unwrap_or(Color32::TRANSPARENT)).inner_margin(egui::Margin::symmetric(4.0, if grouped { 1.0 } else { 4.0 }));
                let resp = widgets::row_behind(ui, egui::Id::new(("dm-msg", m.id)), |ui| { frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (who_id, who_card) = if m.outgoing { (me, self.my_card.clone()) } else { (id, c.card.clone()) };
                        if grouped { ui.add_space(44.0); } else { self.face(ui, node, who_id, &who, 40.0, None, CHAT); }
                        ui.vertical(|ui| {
                            if !grouped {
                                ui.horizontal(|ui| {
                                    let nr = ui.add(egui::Label::new(crate::ui_profile::styled_name(&who, &who_card, 15.0, BRIGHT).strong()).sense(Sense::click()));
                                    crate::ui_roles::underline_on_hover(ui, &nr, BRIGHT);
                                    if nr.clicked() || nr.secondary_clicked() { self.open_profile(who_id, nr.rect.right_top()); }
                                    ui.label(egui::RichText::new(widgets::when(m.sent_at)).small().color(DIM)).on_hover_text(widgets::when_full(m.sent_at));
                                });
                            }
                            if let Some(to) = m.reply_to {
                                let target = msgs.iter().find(|x| x.id == to);
                                let (n, t) = match target { Some(x) => (if x.outgoing { self.my_name.clone() } else { c.name.clone() }, x.body.clone()), None => (String::new(), tr("(a message that's no longer here)").to_string()) };
                                if crate::ui_roles::quote_line(ui, &n, &t).clicked() { self.jump_to = Some(to); self.highlight = Some((to, std::time::Instant::now())); }
                            }
                            if let Some(gm) = reaper_core::games::GameMsg::find(&m.body) {
                                if let Some(steps) = games.get(&gm.game) { self.game_card(ui, node, crate::ui_games::GameWhere::Dm(id), &gm.game, steps, &names); }
                            } else if let Some(card) = reaper_core::server::InviteCard::find(&m.body) {
                                self.invite_card_ui(ui, node, &card, if m.outgoing { None } else { Some(id) });
                            } else if !m.body.is_empty() {
                                if count > 1 {
                                    ui.horizontal_top(|ui| {
                                        ui.vertical(|ui| self.message_body(ui, m.id, &m.body, !m.outgoing));
                                        widgets::repeat_badge(ui, count, msgs[first].sent_at, m.sent_at);
                                    });
                                } else { self.message_body(ui, m.id, &m.body, !m.outgoing); }
                            }
                            if node.is_edited(&m.id) { ui.label(egui::RichText::new(tr("(edited)")).small().color(DIM)); }
                            for a in &m.attachments { self.attachment_ui(ui, node, &c, m, a, online); }
                            if self.settings.link_previews.show {
                                for (i, p) in m.previews.iter().enumerate() {
                                    // Trusted sites' players, and any page that declares a video or audio
                                    // (og:video / twitter:player): played in the built-in web view.
                                    let inline = if !self.settings.link_previews.inline_video { None } else if let Some((site, embed)) = crate::embed::trusted_embed(&p.url) {
                                        Some((site.to_string(), crate::embed::Content::Embed(embed)))
                                    } else {
                                        let site = p.site.clone().unwrap_or_else(|| tr("Website").to_string());
                                        match &p.media {
                                            reaper_core::linkpreview::MediaKind::Video { src, .. } if src.starts_with("https://") => Some((site, crate::embed::Content::Remote { url: src.clone(), audio: false })),
                                            reaper_core::linkpreview::MediaKind::Audio { src, .. } if src.starts_with("https://") => Some((site, crate::embed::Content::Remote { url: src.clone(), audio: true })),
                                            reaper_core::linkpreview::MediaKind::Embed { player_url, .. } if player_url.starts_with("https://") => Some((site, crate::embed::Content::Embed(player_url.clone()))),
                                            _ => None,
                                        }
                                    };
                                    if let Some((site, content)) = inline {
                                        let card = self.cards.entry((m.id, i)).or_insert_with(|| widgets::card_from(&ctx, p));
                                        let thumb = card.thumb.as_ref().map(|t| t.texture(&ctx, false).clone());
                                        let (url, title) = (p.url.clone(), p.title.clone());
                                        self.video_embed_card(ui, crate::FsKey::Card(m.id, i), &url, &site, content, title.as_deref(), thumb);
                                        continue;
                                    }
                                    let card = self.cards.entry((m.id, i)).or_insert_with(|| widgets::card_from(&ctx, p));
                                    let fs = self.fullscreen == Some(crate::FsKey::Card(m.id, i));
                                    if widgets::card_ui(ui, card, &self.settings, fs) { self.fullscreen = Some(crate::FsKey::Card(m.id, i)); }
                                }
                            }
                            self.local_video_cards(ui, m.id, &m.body, &m.previews);
                            // Already in my cloud outbox (they'll get it from there): "sent", not "waiting
                            // to send". Display only; delivery itself is unchanged.
                            let in_cloud = m.backed_up && m.state == MsgState::Queued;
                            if m.outgoing && msgs.last().map(|l| l.id) == Some(m.id) {
                                let (t, col) = if in_cloud { (tr("sent"), DIM) } else { state_label(m.state) };
                                let r = ui.label(egui::RichText::new(t).small().color(col));
                                if in_cloud { r.on_hover_text(tr("Waiting in your cloud outbox: they get it from there, or over Tor when you're both online.")); }
                            } else if m.outgoing && m.state == MsgState::Queued && !in_cloud { ui.label(egui::RichText::new(tr("waiting to send")).small().color(IDLE)); }
                        });
                    });
                }); });
                if lit && self.jump_to.is_some() { resp.scroll_to_me(Some(egui::Align::Center)); self.jump_to = None; }
                let out = m.outgoing;
                let label = match (out, count > 1) {
                    (true, false) => tr("Delete for everyone").to_string(), (false, false) => tr("Delete for me").to_string(),
                    (true, true) => trf("Delete all {n} for everyone", &[("n", &count.to_string())]), (false, true) => trf("Delete all {n} for me", &[("n", &count.to_string())]),
                };
                let can_edit = out && !m.body.is_empty() && reaper_core::games::GameMsg::find(&m.body).is_none();
                let can_reply = c.request == FriendState::Accepted && !c.blocked;
                let mut act = None;
                if let Some(a) = crate::ui_roles::more_button(ui, &resp, egui::Id::new(("dm-more", m.id)), can_reply, can_edit, true, count, &label) { act = Some(a); }
                match act {
                    Some(crate::ui_roles::MsgAction::Reply) => { self.reply_to = Some((m.id, who.clone(), m.body.clone())); self.editing = None; ui.ctx().memory_mut(|x| x.request_focus(egui::Id::new("dm-input"))); }
                    Some(crate::ui_roles::MsgAction::Edit) => { self.editing = Some(m.id); self.reply_to = None; self.input = m.body.clone(); ui.ctx().memory_mut(|x| x.request_focus(egui::Id::new("dm-input"))); }
                    Some(crate::ui_roles::MsgAction::Copy) => ui.ctx().copy_text(m.body.clone()),
                    Some(crate::ui_roles::MsgAction::Delete) => { let n = node.clone(); let ids = all_ids.clone(); self.rt.spawn(async move { for mid in ids { let _ = n.delete_message(id, mid).await; } }); }
                    None => {}
                }
            }
        });
        self.after_scroll(&out, start);
    }

    fn attachment_ui(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView, m: &ChatMsg, a: &ChatAttachment, online: bool) {
        let ctx = ui.ctx().clone();
        let path = a.path.clone().filter(|_| a.available());
        let max_w = ui.available_width().min(400.0);
        // A server file (anarchy / peer-to-peer invite): show a proper "join" card with a Join button
        // right away — the same experience as a community invite — instead of making the person
        // download the file first. The file is tiny, so fetch it automatically in the background.
        let lower = a.offer.safe_name().to_lowercase();
        if lower.ends_with(".anarchiaserver") || lower.ends_with(".reaperserver") {
            let can_fetch = online && c.request == FriendState::Accepted && !c.blocked;
            // Auto-download the small server file so Join works without a manual Download step.
            if path.is_none() && a.offer.size <= 1024 * 1024 && !node.is_downloading(&a.offer.id) && can_fetch && self.auto_fetched.insert(a.offer.id) {
                node.download(c.id, m.id, a.offer.id);
            }
            let pretty = a.offer.safe_name();
            let pretty = pretty.trim_end_matches(".anarchiaserver").trim_end_matches(".reaperserver");
            // Peek the downloaded file (tiny, no network) to label it correctly — a community server
            // or a peer-to-peer one, with its member count — instead of always saying "peer-to-peer".
            // Cached in egui temp memory per file id so we read the disk only once, not every frame.
            let peek_key = egui::Id::new(("srv-peek", a.offer.id));
            let peek: Option<(bool, u32)> = ctx.memory_mut(|mem| {
                if let Some(v) = mem.data.get_temp::<Option<(bool, u32)>>(peek_key) { return v; }
                let v = path.as_ref().and_then(|p| std::fs::read(p).ok())
                    .filter(|d| !reaper_core::server::ServerFile::file_needs_passphrase(d))
                    .and_then(|d| reaper_core::server::ServerFile::import_file(&d, None).ok())
                    .map(|f| (f.is_community(), f.members().len() as u32));
                if path.is_some() { mem.data.insert_temp(peek_key, v); }
                v
            });
            let subtitle = match peek {
                Some((true, n)) => trf("Community server · {n} members", &[("n", &n.to_string())]),
                Some((false, n)) => trf("Peer-to-peer server · {n} members", &[("n", &n.to_string())]),
                None => tr("Server invite").to_string(),
            };
            egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(10.0).show(ui, |ui| {
                ui.set_width(ui.available_width().min(380.0));
                ui.label(egui::RichText::new(tr("YOU'VE BEEN INVITED TO JOIN A SERVER")).small().strong().color(MUTED));
                ui.horizontal(|ui| {
                    widgets::server_icon(ui, None, pretty, 44.0, false);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(pretty).strong().size(16.0).color(BRIGHT));
                        ui.label(egui::RichText::new(&subtitle).small().color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(p) = path.as_ref() {
                            if ui.add(egui::Button::new(egui::RichText::new(tr("Join")).color(Color32::WHITE)).fill(GREEN)).clicked() {
                                match std::fs::read(p) {
                                    Ok(data) if reaper_core::server::ServerFile::file_needs_passphrase(&data) => { self.toast(tr("This server file has a passphrase: open it from \"Join a server\" and type the passphrase.").to_string()); }
                                    Ok(data) => match node.import_server_file(&data, None) { Ok(id) => { if !m.outgoing { let n = node.clone(); let f = c.id; let _g = self.rt.enter(); n.hello_friend_in(id, f); } let ch = node.servers().into_iter().find(|s| s.id == id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default(); self.view = View::Server(id, ch); self.dirty = true; self.open_server_profile(node, id); } Err(e) => self.toast(e.to_string()) },
                                    Err(e) => self.toast(e.to_string()),
                                }
                            }
                        } else if node.is_downloading(&a.offer.id) || self.auto_fetched.contains(&a.offer.id) {
                            ui.add_enabled(false, egui::Button::new(tr("Join"))); ui.spinner();
                        } else if can_fetch {
                            if ui.add(egui::Button::new(egui::RichText::new(tr("Join")).color(Color32::WHITE)).fill(GREEN)).clicked() { node.download(c.id, m.id, a.offer.id); self.auto_fetched.insert(a.offer.id); }
                        } else {
                            ui.label(egui::RichText::new(trf("Can join while {name} is online", &[("name", &c.name)])).small().color(MUTED));
                        }
                    });
                });
            });
            return;
        }
        // Inline image
        if let (true, Some(p)) = (a.is_image(), path.as_ref()) {
            let play = self.settings.gif_autoplay != reaper_core::settings::GifAutoplay::Never;
            if let Some(img) = self.images.get(&ctx, p) {
                let tex = img.texture(&ctx, play);
                let sz = tex.size_vec2();
                let k = (max_w / sz.x).min(300.0 / sz.y).min(1.0);
                let r = ui.add(egui::Image::new((tex.id(), sz * k)).rounding(6.0).sense(Sense::click())).on_hover_text(a.offer.safe_name());
                if r.clicked() { self.modal = Modal::Image(p.clone()); }
                r.context_menu(|ui| { if ui.button(tr("Open")).clicked() { open_path(p); ui.close_menu(); } if ui.button(tr("Show in folder")).clicked() { show_in_folder(p); ui.close_menu(); } });
                return;
            }
        }
        // Video and audio files: the built-in web view plays them (mp4, webm, mp3, m4a, ogg, wav, ...).
        if let (Some((_, audio)), Some(p)) = (crate::embed::media_mime(&a.offer.safe_name()), path.as_ref()) {
            let name = a.offer.safe_name();
            let sub = format!("{} · {}", name, human_size(a.offer.size));
            self.video_embed_card(ui, crate::FsKey::File(a.offer.id), "", &sub, crate::embed::Content::File { path: p.clone(), audio }, None, None);
            ui.horizontal(|ui| { if ui.small_button(tr("Open")).clicked() { open_path(p); } if ui.small_button(tr("Show in folder")).clicked() { show_in_folder(p); } });
            return;
        }
        // Inline video (other formats): the ffmpeg player, if ffmpeg is installed.
        if let (true, Some(p)) = (a.is_video(), path.as_ref()) {
            let (w, h) = ((max_w as usize) & !1, ((max_w * 9.0 / 16.0) as usize) & !1);
            let key = a.offer.id;
            let fs = self.fullscreen == Some(crate::FsKey::File(key));
            if let Some(pl) = self.videos.get_mut(&key) {
                if fs { ui.label(egui::RichText::new(tr("Playing fullscreen (Esc to exit)")).small().color(MUTED)); return; }
                match widgets::player_ui(ui, pl, w, h) {
                    Ok((full, stop)) => {
                        if full { self.fullscreen = Some(crate::FsKey::File(key)); }
                        if stop { self.videos.remove(&key); }
                    }
                    Err(e) => { self.videos.remove(&key); self.toast(format!("{}: {e}", tr("Can't play this video"))); }
                }
            } else {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w as f32, h as f32), Sense::click());
                ui.painter().rect_filled(rect, 6.0, RAIL);
                ui.painter().text(rect.left_top() + Vec2::new(10.0, 10.0), egui::Align2::LEFT_TOP, a.offer.safe_name(), egui::FontId::proportional(13.0), MUTED);
                ui.painter().text(rect.left_bottom() + Vec2::new(10.0, -10.0), egui::Align2::LEFT_BOTTOM, human_size(a.offer.size), egui::FontId::proportional(12.0), DIM);
                widgets::play_badge(ui, rect);
                if resp.hovered() { ctx.set_cursor_icon(egui::CursorIcon::PointingHand); }
                if resp.on_hover_text(tr("Play")).clicked() {
                    match player::Player::start(&ctx, player::MediaSrc::File(p.display().to_string()), w, h, Some(self.settings.voice.output_device.clone())) {
                        Ok(pl) => { self.videos.insert(key, pl); }
                        Err(e) => self.toast(e),
                    }
                }
                ui.horizontal(|ui| { if ui.small_button(tr("Open")).clicked() { open_path(p); } if ui.small_button(tr("Show in folder")).clicked() { show_in_folder(p); } });
            }
            return;
        }
        // File card
        egui::Frame::none().fill(SIDEBAR).rounding(6.0).stroke(egui::Stroke::new(1.0_f32, RAIL)).inner_margin(10.0).show(ui, |ui| {
            ui.set_width(max_w);
            ui.horizontal(|ui| {
                let icon = if a.is_image() { "🖼" } else if a.is_video() { "🎞" } else if a.offer.mime.starts_with("audio/") { "🎵" } else { "📄" };
                ui.label(egui::RichText::new(icon).size(26.0));
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(a.offer.safe_name()).color(Color32::from_rgb(0x00, 0xa8, 0xfc)));
                    ui.label(egui::RichText::new(human_size(a.offer.size)).small().color(DIM));
                    match a.state {
                        FileState::Local if a.available() => { ui.horizontal(|ui| { ui.label(egui::RichText::new(tr("Sent from your PC (not copied)")).small().color(MUTED)); if ui.small_button(tr("Show in folder")).clicked() { show_in_folder(a.path.as_ref().unwrap()); } }); }
                        FileState::Local | FileState::Missing => { ui.label(egui::RichText::new(tr("Missing from your PC: it was moved or deleted")).small().color(DND)); }
                        FileState::Gone => { ui.label(egui::RichText::new(trf("Missing from {name}'s PC", &[("name", &c.name)])).small().color(DND)); }
                        FileState::Done if a.available() => {
                            ui.horizontal(|ui| { let p = a.path.clone().unwrap(); if ui.small_button(tr("Open")).clicked() { open_path(&p); } if ui.small_button(tr("Show in folder")).clicked() { show_in_folder(&p); }
                                #[cfg(not(any(target_os = "android", target_os = "ios")))] self.extract_button(ui, &p); });
                        }
                        _ => {
                            if let Some((got, total)) = node.file_progress(&a.offer.id) {
                                ui.add(egui::ProgressBar::new(got as f32 / total.max(1) as f32).desired_width(220.0).text(format!("{} / {}", human_size(got), human_size(total))));
                            } else if node.is_downloading(&a.offer.id) { ui.spinner(); }
                            else if online && c.request == FriendState::Accepted && !c.blocked {
                                if ui.add(egui::Button::new(egui::RichText::new(format!("⬇ {} ({})", tr("Download"), human_size(a.offer.size))).color(Color32::WHITE)).fill(accent())).clicked() { node.download(c.id, m.id, a.offer.id); }
                                if a.state == FileState::Partial { ui.label(egui::RichText::new(tr("Paused: continues where it stopped")).small().color(MUTED)); }
                            } else { ui.label(egui::RichText::new(trf("Can be downloaded while {name} is online", &[("name", &c.name)])).small().color(MUTED)); }
                        }
                    }
                });
            });
        });
    }

    fn composer(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        let id = c.id;
        let can_send = c.request == FriendState::Accepted && !c.blocked;
        if self.typing.get(&id).map_or(false, |t| t.elapsed() < Duration::from_secs(5)) {
            ui.label(egui::RichText::new(trf("{name} is typing…", &[("name", &c.name)])).small().color(MUTED));
        } else if can_send && !c.online {
            let how = if c.backup_mine { tr("They'll get text from your cloud outbox, or over Tor when you're both online.") } else { tr("They'll get it over Tor when you're both online.") };
            ui.label(egui::RichText::new(format!("{} {how}", trf("{name} is offline.", &[("name", &c.name)]))).small().color(MUTED));
        }
        // (Files dropped onto the window are handled in one place: `App::drop_files`.)
        self.compose_bar(ui);
        egui::Frame::none().fill(ACTIVE).rounding(8.0).inner_margin(egui::Margin::symmetric(8.0, 6.0)).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.add_enabled(can_send, egui::Button::new(egui::RichText::new("➕").size(16.0)).frame(false)).on_hover_text(tr("Attach a file (sent straight from where it is, peer-to-peer)")).clicked() {
                    if let Some(files) = crate::platform::FileDialog::new().set_title(tr("Attach files")).pick_files() { for p in files { self.send_file(node, id, p); } }
                }
                let hint = if can_send { trf("Message @{name}", &[("name", &c.name)]) } else { tr("You can't send messages here").to_string() };
                let emoji_w = 100.0;
                // Enter sends, Shift+Enter starts a new line (taken before the box sees it).
                let send = ui.ctx().memory(|m| m.has_focus(egui::Id::new("dm-input"))) && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let r = ui.add_enabled(can_send, egui::TextEdit::multiline(&mut self.input).id(egui::Id::new("dm-input")).hint_text(hint).frame(false).desired_rows(1).desired_width(ui.available_width() - emoji_w));
                if can_send { if let Some(e) = crate::emoji::picker_button(ui, "dm-emoji") { crate::emoji::insert_at_cursor(ui.ctx(), egui::Id::new("dm-input"), &mut self.input, e); } }
                if can_send { if let Some(p) = self.gif_button(ui, node, "dm-gif") { self.send_file(node, id, p); } }
                if can_send { self.game_button(ui, node, crate::ui_games::GameWhere::Dm(id)); }
                if r.changed() && !self.input.is_empty() { let n = node.clone(); self.rt.spawn(async move { n.send_typing(id).await; }); }
                // Ctrl+V with files (copied in the file manager) or an image on the clipboard sends them.
                if can_send && r.has_focus() && paste_pressed(ui) {
                    match clipboard_paste() {
                        Some(Pasted::Files(files)) => { for p in files { self.send_file(node, id, p); } }
                        Some(Pasted::Png(png)) => {
                            let (n, flash) = (node.clone(), self.flash.clone());
                            self.rt.spawn(async move { if let Err(e) = n.send_pasted_image(id, &png).await { *flash.lock().unwrap() = e.to_string(); } });
                        }
                        None => {}
                    }
                }
                if send && can_send && !self.input.trim().is_empty() {
                    let text = std::mem::take(&mut self.input);
                    let (n, ctx, flash) = (node.clone(), self.ctx.clone(), self.flash.clone());
                    if let Some(e) = self.editing.take() {
                        if let Err(err) = node.edit_message(id, e, &text) { self.toast(err.to_string()); }
                    } else {
                        let reply = self.reply_to.take().map(|r| r.0);
                        self.rt.spawn(async move { if let Err(e) = n.send_text(id, &text, reply).await { *flash.lock().unwrap() = e.to_string(); } ctx.request_repaint(); });
                    }
                    r.request_focus();
                }
            });
        });
    }

    pub(crate) fn send_file(&mut self, node: &Node, to: PublicId, p: PathBuf) {
        let (n, flash) = (node.clone(), self.flash.clone());
        self.rt.spawn(async move { if let Err(e) = n.send_file(to, &p).await { *flash.lock().unwrap() = format!("{}: {e}", p.display()); } });
    }

    /// Per-friend backup toggle, with the trade-offs spelled out before turning it on.
    pub fn backup_window(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(id) = self.backup_confirm else { return };
        let Some(c) = self.contacts.iter().find(|c| c.id == id).cloned() else { self.backup_confirm = None; return };
        let linked = node.cloud_link().and_then(|l| Provider::from_id(&l.provider)).map(|p| p.label());
        let provider = linked.unwrap_or(tr("your cloud provider"));
        let days = self.settings.outbox_retention_days.unwrap_or(14);
        let mut open = true;
        egui::Window::new(trf("Cloud backup for {name}", &[("name", &c.name)])).open(&mut open).default_width(540.0).collapsible(false).fit(ctx).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr("Your side:")); ui.label(egui::RichText::new(if c.backup_mine { tr("ON") } else { tr("off") }).strong().color(if c.backup_mine { accent() } else { MUTED }));
                ui.add_space(16.0);
                ui.label(trf("{name}'s side:", &[("name", &c.name)])); ui.label(egui::RichText::new(if c.backup_theirs { tr("ON") } else { tr("off") }).strong().color(if c.backup_theirs { accent() } else { MUTED }));
            });
            ui.label(egui::RichText::new(trf("These are independent. Your switch only covers messages YOU send to {name}.", &[("name", &c.name)])).small().color(MUTED));
            ui.separator();
            if c.backup_mine {
                ui.label(trf("Turning it off removes {name}'s messages from your outbox file and tells them. Anything not received yet waits for Tor.", &[("name", &c.name)]));
                if ui.add(egui::Button::new(egui::RichText::new(tr("Turn off cloud backup")).color(Color32::WHITE)).fill(DND)).clicked() { self.run_set_backup(node, id, false); }
            } else {
                ui.label(egui::RichText::new(tr("How it works")).strong().color(BRIGHT));
                for b in [
                    tr("The cloud is only a fallback: messages go over Tor first. Text still undelivered after ~20 seconds is put in ONE shared outbox file in your own cloud storage."),
                    tr("Everyone you turn this on for can download that file, but each person can only open their own messages (end-to-end encrypted). Others see unreadable data."),
                    tr("As soon as a friend receives a message, it's deleted from the file."),
                    tr("Only text. Files, images, voice and calls never go to the cloud: they're peer-to-peer only."),
                    tr("Uploads and downloads go through Tor, so the provider never sees your IP address or theirs."),
                ] { ui.label(format!("✔ {b}")); }
                ui.add_space(6.0);
                ui.label(egui::RichText::new(tr("Risks")).strong().color(DND));
                for r in [
                    trf("{provider} can see that the file exists, its size and when it changes and is read. That's tied to your account.", &[("provider", provider)]),
                    tr("Friends who can read the file can see roughly how many others have undelivered messages in it (not who, not what).").to_string(),
                    trf("Undelivered text stays in the file for up to {days} days.", &[("days", &days.to_string())]),
                    trf("{name} gets the link the next time you're both online.", &[("name", &c.name)]),
                ] { ui.label(format!("⚠ {r}")); }
                ui.add_space(6.0);
                if node.cloud_link().is_none() {
                    ui.colored_label(IDLE, tr("Link a cloud account first: Settings > Cloud backups."));
                    if ui.button(tr("Open settings")).clicked() { self.show_settings = true; self.settings_tab = crate::ui_settings::STab::Cloud; }
                } else if !self.settings.mailbox_enabled {
                    ui.colored_label(IDLE, tr("Cloud backups are switched off in Settings > Cloud backups."));
                } else if c.request != FriendState::Accepted {
                    ui.colored_label(IDLE, tr("Only for accepted friends."));
                } else {
                    ui.checkbox(&mut self.backup_ack, tr("I understand the risks"));
                    if ui.add_enabled(self.backup_ack, egui::Button::new(egui::RichText::new(trf("Turn on for {name}", &[("name", &c.name)])).color(Color32::WHITE)).fill(accent())).clicked() { self.run_set_backup(node, id, true); }
                }
            }
            let m = self.backup_msg.lock().unwrap().clone();
            if !m.is_empty() { ui.label(m); }
        });
        if !open { self.backup_confirm = None; }
    }

    fn run_set_backup(&mut self, node: &Node, id: PublicId, on: bool) {
        *self.backup_msg.lock().unwrap() = if on { tr("Setting up your outbox file…").into() } else { tr("Removing…").into() };
        let (n, msg, ctx) = (node.clone(), self.backup_msg.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            *msg.lock().unwrap() = match n.set_backup_choice(id, on).await {
                Ok(()) if on => tr("On. They'll get the link the next time you're both online.").into(),
                Ok(()) => tr("Off.").into(),
                Err(e) => format!("{}: {e}", tr("Couldn't change it")),
            };
            ctx.request_repaint();
        });
        self.dirty = true;
    }
}

fn banner(ui: &mut egui::Ui, text: &str, col: Color32) {
    egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(8.0).show(ui, |ui| { ui.set_width(ui.available_width()); ui.label(egui::RichText::new(text).color(col)); });
    ui.add_space(4.0);
}

fn meter(ui: &mut egui::Ui, who: &str, level: f32) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(60.0, 8.0), Sense::hover());
    ui.painter().rect_filled(r, 3.0, RAIL);
    let w = (level * 6.0).clamp(0.0, 1.0) * r.width();
    ui.painter().rect_filled(egui::Rect::from_min_size(r.min, Vec2::new(w, r.height())), 3.0, GREEN);
    ui.label(egui::RichText::new(who).small().color(MUTED));
}

/// Ctrl+V (or the paste key) this frame. With text on the clipboard egui sends a Paste event (the
/// text box takes the text); with an image or copied files it's a plain key press (patched egui-winit).
pub(crate) fn paste_pressed(ui: &egui::Ui) -> bool {
    ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::V, pressed: true, modifiers, .. } if modifiers.command) || matches!(e, egui::Event::Key { key: egui::Key::Paste, pressed: true, .. })))
}
/// What a paste can attach: files copied in the file manager, or an image (a screenshot, an image
/// copied in a browser).
pub(crate) enum Pasted { Files(Vec<std::path::PathBuf>), Png(Vec<u8>) }
pub(crate) fn clipboard_paste() -> Option<Pasted> {
    if let Some(f) = clipboard_files() { return Some(Pasted::Files(f)); }
    clipboard_png().map(Pasted::Png)
}
#[cfg(any(target_os = "android", target_os = "ios"))]
fn clipboard_files() -> Option<Vec<std::path::PathBuf>> { None }
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn clipboard_files() -> Option<Vec<std::path::PathBuf>> {
    let mut cb = arboard::Clipboard::new().ok()?;
    let f: Vec<std::path::PathBuf> = cb.get().file_list().ok()?.into_iter().filter(|p| p.is_file()).collect();
    (!f.is_empty()).then_some(f)
}
/// A pasted image saved as a file (named by its content, so pasting it again reuses the file).
pub(crate) fn pasted_png_file(node: &Node, png: &[u8]) -> Option<std::path::PathBuf> {
    let dir = node.image_cache_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let p = dir.join(format!("pasted-{}.png", &blake3::hash(png).to_hex()[..20]));
    if std::fs::metadata(&p).map_or(true, |m| m.len() != png.len() as u64) { std::fs::write(&p, png).ok()?; }
    Some(p)
}

/// An image on the clipboard, as PNG (desktop only for now).
#[cfg(any(target_os = "android", target_os = "ios"))]
fn clipboard_png() -> Option<Vec<u8>> { None }
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn clipboard_png() -> Option<Vec<u8>> {
    let mut cb = arboard::Clipboard::new().ok()?;
    let img = cb.get_image().ok()?;
    let buf = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())?;
    let mut png = vec![];
    buf.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(png)
}
