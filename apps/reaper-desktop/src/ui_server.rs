//! Servers (max 5 members): channel list, channel chat, members, and the create / import / export /
//! settings popups. Also the generic popups (image viewer, share picker, account transfer).
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::{self, badge};
use crate::{App, Modal, View};
use eframe::egui::{self, Color32, Sense, Vec2};
use reaper_core::server::{ChannelId, ServerFile, ServerId, MAX_MEMBERS};
use reaper_node::{Node, ServerView};

/// Shrink any image to a 128x128 PNG server icon.
pub fn icon_from_file(p: &std::path::Path) -> Result<Vec<u8>, String> {
    let img = image::open(p).map_err(|e| e.to_string())?;
    let img = img.resize_to_fill(128, 128, image::imageops::FilterType::Lanczos3);
    let mut png = vec![];
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(png)
}

impl App {
    pub fn server_tex(&mut self, ctx: &egui::Context, id: &ServerId, bytes: &[u8]) -> Option<egui::TextureHandle> {
        let h = bytes.iter().fold(7u64, |a, b| a.wrapping_mul(31).wrapping_add(*b as u64));
        if let Some((hh, t)) = self.srv_tex.get(id) { if *hh == h { return Some(t.clone()); } }
        let img = image::load_from_memory(bytes).ok()?.to_rgba8();
        let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
        let t = ctx.load_texture(format!("srv{}", h), ci, egui::TextureOptions::LINEAR);
        self.srv_tex.insert(*id, (h, t.clone()));
        Some(t)
    }
    fn server(&self, id: ServerId) -> Option<ServerView> { self.servers.iter().find(|s| s.id == id).cloned() }

    pub fn server_sidebar(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, cur: ChannelId) {
        let Some(s) = self.server(sid) else { return };
        let owner = s.owner == node.my_id();
        egui::Frame::none().inner_margin(egui::Margin::symmetric(10.0, 10.0)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&s.name).strong().size(16.0).color(BRIGHT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.menu_button("⏷", |ui| {
                        if ui.button(format!("➕ {}", tr("Invite people / export"))).clicked() { self.modal = Modal::ExportServer(sid); self.srv_export.clear(); self.srv_pass.clear(); ui.close_menu(); }
                        if owner && ui.button(format!("⚙ {}", tr("Server settings"))).clicked() { self.modal = Modal::ServerSettings(sid); self.srv_name = s.name.clone(); self.srv_icon = s.icon.clone(); self.srv_msg.clear(); ui.close_menu(); }
                        if ui.button(if s.muted { format!("🔔 {}", tr("Unmute server")) } else { format!("🔕 {}", tr("Mute server (pings still notify)")) }).clicked() { node.set_server_muted(sid, !s.muted); ui.close_menu(); }
                        ui.separator();
                        if ui.button(egui::RichText::new(tr("Leave server")).color(DND)).clicked() { self.modal = Modal::LeaveServer(sid); ui.close_menu(); }
                    });
                });
            });
            ui.label(egui::RichText::new(trf("{n} of {max} members", &[("n", &s.members.len().to_string()), ("max", &MAX_MEMBERS.to_string())])).small().color(DIM));
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tr("TEXT CHANNELS")).small().strong().color(MUTED));
                if owner { ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.small_button("+").on_hover_text(tr("Create channel")).clicked() { self.modal = Modal::ServerSettings(sid); self.srv_name = s.name.clone(); self.srv_icon = s.icon.clone(); } }); }
            });
            let mentions = node.server_mentions(sid);
            for (ch, unread) in s.channels.iter().filter(|c| !reaper_core::server::is_voice_channel(&c.0.name)) {
                let sel = ch.id == cur;
                let ch_mentions = if mentions.is_empty() { 0 } else { node.server_messages(sid, ch.id).iter().filter(|m| mentions.contains(&m.id)).count() };
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
                if sel { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
                let bright = sel || (*unread > 0 && !s.muted) || ch_mentions > 0;
                if bright && !sel { ui.painter().rect_filled(egui::Rect::from_center_size(rect.left_center() - Vec2::new(10.0, 0.0), Vec2::new(4.0, 8.0)), 2.0, BRIGHT); }
                let font = egui::FontId::proportional(15.0);
                ui.painter().text(rect.left_center() + Vec2::new(8.0, 0.0), egui::Align2::LEFT_CENTER, format!("#  {}", ch.name), font, if bright { BRIGHT } else { MUTED });
                if ch_mentions > 0 { widgets::badge_at(ui.painter(), rect.right_center() - Vec2::new(16.0, 0.0), ch_mentions, SIDEBAR); }
                if resp.clicked() { self.view = View::Server(sid, ch.id); self.dirty = true; }
            }
            // Voice channels: click to join; who's in each is listed under it.
            let voice: Vec<_> = s.channels.iter().filter(|c| reaper_core::server::is_voice_channel(&c.0.name)).map(|c| c.0.clone()).collect();
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tr("VOICE CHANNELS")).small().strong().color(MUTED));
                if owner { ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.small_button("+").on_hover_text(tr("Create voice channel")).clicked() { self.modal = Modal::ServerSettings(sid); self.srv_name = s.name.clone(); self.srv_icon = s.icon.clone(); self.new_channel_voice = true; } }); }
            });
            if voice.is_empty() { ui.label(egui::RichText::new(if owner { tr("None yet. Use + to make one.") } else { tr("None yet.") }).small().color(DIM)); }
            let mine = node.voice_channel();
            for ch in voice {
                let here = mine == Some((sid, ch.id));
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
                if here { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
                let name = ch.name.trim_start_matches(reaper_core::server::VOICE_PREFIX);
                ui.painter().text(rect.left_center() + Vec2::new(8.0, 0.0), egui::Align2::LEFT_CENTER, format!("🔊  {name}"), egui::FontId::proportional(15.0), if here { BRIGHT } else { MUTED });
                if resp.on_hover_text(if here { tr("You're in this channel") } else { tr("Join voice") }).clicked() {
                    self.view = View::Server(sid, ch.id);
                    if !here { if let Err(e) = node.join_voice(sid, ch.id) { self.toast(e.to_string()); } }
                    self.dirty = true;
                }
                let people = node.voice_participants(sid, ch.id);
                for id in people {
                    let name = s.members.iter().find(|(m, _)| m.id == id).map(|(m, _)| m.name.clone()).unwrap_or_else(|| if id == node.my_id() { self.my_name.clone() } else { "?".into() });
                    let speaking = self.speaking(node, id);
                    ui.horizontal(|ui| {
                        ui.add_space(26.0);
                        let r = self.face_plain(ui, node, id, &name, 20.0, None, SIDEBAR);
                        if speaking { ui.painter().circle_stroke(r.rect.center(), 11.5, egui::Stroke::new(2.0_f32, GREEN)); }
                        let lr = ui.add(egui::Label::new(egui::RichText::new(&name).small().color(if speaking { BRIGHT } else { MUTED })).sense(Sense::click()));
                        let r = r.union(lr);
                        if r.clicked() { self.open_profile(id, r.rect.right_top()); }
                        if id != node.my_id() { r.context_menu(|ui| self.volume_menu(ui, id, &name)); }
                    });
                }
            }
        });
    }

    /// Right-click a person in a voice channel: their volume (just for me).
    pub fn volume_menu(&mut self, ui: &mut egui::Ui, id: reaper_core::identity::PublicId, name: &str) {
        ui.label(egui::RichText::new(trf("{name}'s volume", &[("name", name)])).small().strong());
        let key = crate::hexid(&id);
        let mut v = self.settings.user_volume(&key);
        if ui.add(egui::Slider::new(&mut v, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0))).changed() { self.settings.voice.user_volume.insert(key.clone(), v); }
        if ui.button(tr("Reset to 100%")).clicked() { self.settings.voice.user_volume.remove(&key); ui.close_menu(); }
    }

    /// Is this person talking right now (in my voice channel)?
    pub fn speaking(&self, node: &Node, id: reaper_core::identity::PublicId) -> bool {
        let Some(g) = &self.group_audio else { return false };
        if id == node.my_id() { return !g.knobs.muted.load(std::sync::atomic::Ordering::Relaxed) && g.knobs.mic_level.get() >= g.knobs.gate.get().max(0.005); }
        g.mixer.lock().unwrap().levels.get(&id).map_or(false, |l| *l > 0.01)
    }

    /// A voice channel's page: everyone in it as a tile, join/leave.
    fn voice_room(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: &reaper_core::server::Channel) {
        let name = ch.name.trim_start_matches(reaper_core::server::VOICE_PREFIX).to_string();
        let here = node.voice_channel() == Some((sid, ch.id));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("🔊  {name}")).strong().size(16.0).color(BRIGHT));
            ui.label(egui::RichText::new(trf("Voice goes straight to each person in the channel over Tor (up to {n} people).", &[("n", &reaper_core::server::MAX_VOICE.to_string())])).small().color(DIM));
        });
        ui.separator();
        let people = node.voice_participants(sid, ch.id);
        let members = self.server(sid).map(|s| s.members).unwrap_or_default();
        ui.add_space(20.0);
        ui.horizontal_wrapped(|ui| {
            for id in &people {
                let pname = members.iter().find(|(m, _)| m.id == *id).map(|(m, _)| m.name.clone()).unwrap_or_else(|| self.my_name.clone());
                let speaking = self.speaking(node, *id);
                egui::Frame::none().fill(RAIL).rounding(10.0).inner_margin(16.0).stroke(egui::Stroke::new(2.0_f32, if speaking { GREEN } else { RAIL })).show(ui, |ui| {
                    ui.set_width(150.0);
                    ui.vertical_centered(|ui| {
                        let r = self.face_plain(ui, node, *id, &pname, 72.0, None, RAIL);
                        if r.clicked() { self.open_profile(*id, r.rect.right_top()); }
                        ui.label(egui::RichText::new(&pname).strong().color(BRIGHT));
                        if *id != node.my_id() {
                            let key = crate::hexid(id);
                            let mut v = self.settings.user_volume(&key);
                            if ui.add(egui::Slider::new(&mut v, 0.0..=2.0).show_value(false)).on_hover_text(tr("Volume (just for you)")).changed() { self.settings.voice.user_volume.insert(key, v); }
                        } else { ui.label(egui::RichText::new(tr("You")).small().color(MUTED)); }
                    });
                });
            }
        });
        if people.is_empty() { ui.label(egui::RichText::new(tr("Nobody is here yet.")).color(MUTED)); }
        ui.add_space(16.0);
        if here {
            if ui.add(egui::Button::new(egui::RichText::new(format!("📵 {}", tr("Leave voice"))).color(Color32::WHITE)).fill(DND)).clicked() { node.leave_voice(); self.dirty = true; }
        } else if ui.add(egui::Button::new(egui::RichText::new(format!("🔊 {}", tr("Join voice"))).color(Color32::WHITE)).fill(GREEN)).clicked() {
            if let Err(e) = node.join_voice(sid, ch.id) { self.toast(e.to_string()); }
            self.dirty = true;
        }
    }

    pub fn channel_view(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: ChannelId) {
        let Some(s) = self.server(sid) else { return };
        let Some(chan) = s.channels.iter().find(|c| c.0.id == ch).map(|c| c.0.clone()).or_else(|| s.channels.first().map(|c| c.0.clone())) else { return };
        if chan.id != ch { self.view = View::Server(sid, chan.id); }
        if reaper_core::server::is_voice_channel(&chan.name) { return self.voice_room(ui, node, sid, &chan); }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("#  {}", chan.name)).strong().size(16.0).color(BRIGHT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.selectable_label(self.search_open, "🔍").on_hover_text(tr("Search messages (Ctrl+F)")).clicked() { self.search_open = !self.search_open; }
            });
            ui.label(egui::RichText::new(tr("Messages go straight to the other members over Tor. The newest 100 per channel are kept.")).small().color(DIM));
        });
        ui.separator();
        let me = node.my_id();
        let blocked: Vec<reaper_core::identity::PublicId> = self.contacts.iter().filter(|c| c.blocked).map(|c| c.id).collect();
        egui::TopBottomPanel::bottom("srv-composer").frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(0.0, 6.0))).show_separator_line(false).show_inside(ui, |ui| {
            egui::Frame::none().fill(ACTIVE).rounding(8.0).inner_margin(egui::Margin::symmetric(10.0, 8.0)).show(ui, |ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.input).hint_text(trf("Message #{channel}", &[("channel", &chan.name)])).frame(false).desired_width(f32::INFINITY));
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.input.trim().is_empty() {
                    let text = std::mem::take(&mut self.input);
                    if let Err(e) = node.send_server_message(sid, chan.id, &text) { self.toast(e.to_string()); }
                    r.request_focus();
                }
            });
        });
        let msgs = node.server_messages(sid, chan.id);
        let pinged = node.server_mentions(sid);
        if self.last_channel != Some((sid, chan.id)) { self.last_channel = Some((sid, chan.id)); self.msg_window = crate::MSG_PAGE; self.scroll_fix = None; self.pending_offset = None; }
        let runs = widgets::runs(msgs.len(), |a, b| msgs[a].author == msgs[b].author && msgs[a].body == msgs[b].body);
        let (start, scroll) = self.visible_from(runs.len(), runs.iter().position(|r| self.jump_to.map_or(false, |j| (r.0..r.0 + r.1).any(|k| msgs[k].id == j))));
        let out = scroll.id_source(("srv-scroll", sid, chan.id)).show(ui, |ui| {
            if start > 0 { ui.vertical_centered(|ui| { ui.spinner(); ui.label(egui::RichText::new(tr("Loading older messages…")).small().color(DIM)); }); }
            if msgs.is_empty() {
                ui.add_space(20.0);
                ui.label(egui::RichText::new(trf("Welcome to #{channel}!", &[("channel", &chan.name)])).size(24.0).strong().color(BRIGHT));
                ui.label(egui::RichText::new(tr("This is the start of the channel.")).color(MUTED));
            }
            let mut prev: Option<(reaper_core::identity::PublicId, u64)> = None;
            for &(first, count) in &runs[start..] {
                let m = &msgs[first + count - 1];
                let all_ids: Vec<[u8; 16]> = msgs[first..first + count].iter().map(|x| x.id).collect();
                if blocked.contains(&m.author) {
                    ui.label(egui::RichText::new(tr("Blocked message")).small().italics().color(DIM));
                    prev = None;
                    continue;
                }
                let grouped = prev.map_or(false, |(a, t)| a == m.author && m.sent_at.saturating_sub(t) < 420);
                prev = Some((m.author, m.sent_at));
                let lit = self.highlight.map_or(false, |(h, t)| all_ids.contains(&h) && t.elapsed() < std::time::Duration::from_secs(3));
                let bg = if lit { Color32::from_rgba_unmultiplied(0x58, 0x65, 0xf2, 0x40) } else if pinged.contains(&m.id) || (m.author != me && crate::is_ping(&m.body, &self.my_name)) { MENTION_BG } else { Color32::TRANSPARENT };
                let resp = widgets::row_behind(ui, egui::Id::new(("srv-msg", m.id)), |ui| { egui::Frame::none().fill(bg).inner_margin(egui::Margin::symmetric(4.0, if grouped { 1.0 } else { 4.0 })).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if grouped { ui.add_space(44.0); } else { self.face(ui, node, m.author, &m.author_name, 40.0, None, CHAT); }
                        ui.vertical(|ui| {
                            if !grouped {
                                ui.horizontal(|ui| {
                                    let card = if m.author == me { self.my_card.clone() } else { self.contacts.iter().find(|c| c.id == m.author).map(|c| c.card.clone()).unwrap_or_default() };
                                    let nr = ui.add(egui::Label::new(crate::ui_profile::styled_name(&m.author_name, &card, 15.0, BRIGHT).strong()).sense(Sense::click()));
                                    if nr.clicked() || nr.secondary_clicked() { self.open_profile(m.author, nr.rect.right_top()); }
                                    if m.author == s.owner { ui.label(egui::RichText::new("👑").small()).on_hover_text(tr("Server owner")); }
                                    ui.label(egui::RichText::new(widgets::when(m.sent_at)).small().color(DIM)).on_hover_text(widgets::when_full(m.sent_at));
                                });
                            }
                            if count > 1 {
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| self.message_body(ui, m.id, &m.body, m.author != me));
                                    widgets::repeat_badge(ui, count, msgs[first].sent_at, m.sent_at);
                                });
                            } else { self.message_body(ui, m.id, &m.body, m.author != me); }
                        });
                    });
                }); });
                if lit && self.jump_to.is_some() { resp.scroll_to_me(Some(egui::Align::Center)); self.jump_to = None; }
                let (mine, body) = (m.author == me, m.body.clone());
                resp.context_menu(|ui| {
                    if ui.button(tr("Copy text")).clicked() { ui.ctx().copy_text(body.clone()); ui.close_menu(); }
                    let label = if count > 1 { trf("Delete all {n} for everyone", &[("n", &count.to_string())]) } else { tr("Delete for everyone").to_string() };
                    if mine && ui.button(egui::RichText::new(label).color(DND)).clicked() { for mid in &all_ids { node.delete_server_message(sid, *mid); } ui.close_menu(); }
                });
            }
        });
        self.after_scroll(&out, start);
    }

    pub fn member_list(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId) {
        let Some(s) = self.server(sid) else { return };
        let me = node.my_id();
        let owner = s.owner == me;
        let (on, off): (Vec<_>, Vec<_>) = s.members.iter().cloned().partition(|(_, online)| *online);
        for (title, list) in [(tr("ONLINE"), on), (tr("OFFLINE"), off)] {
            if list.is_empty() { continue; }
            ui.label(egui::RichText::new(format!("{title} — {}", list.len())).small().strong().color(MUTED));
            for (m, online) in list {
                let r = widgets::row_behind(ui, egui::Id::new(("member", m.id.0)), |ui| { ui.horizontal(|ui| {
                    self.face(ui, node, m.id, &m.name, 32.0, Some(if online { reaper_core::presence::Status::Online } else { reaper_core::presence::Status::Offline }), SIDEBAR);
                    let card = if m.id == me { self.my_card.clone() } else { self.contacts.iter().find(|c| c.id == m.id).map(|c| c.card.clone()).unwrap_or_default() };
                    ui.vertical(|ui| {
                        ui.label(crate::ui_profile::styled_name(&m.name, &card, 14.0, if online { BRIGHT } else { DIM }));
                        if !card.status_text.is_empty() { ui.label(egui::RichText::new(&card.status_text).small().color(DIM)); }
                    });
                    if m.id == s.owner { ui.label("👑").on_hover_text(tr("Server owner")); }
                }); });
                let (mid, name) = (m.id, m.name.clone());
                r.context_menu(|ui| {
                    ui.label(egui::RichText::new(format!("{}#{}", name, mid.discriminator())).small().color(MUTED));
                    if mid != me && self.contacts.iter().any(|c| c.id == mid) && ui.button(tr("Message")).clicked() { self.open_dm(mid); ui.close_menu(); }
                    if owner && mid != me && ui.button(egui::RichText::new(tr("Remove and ban")).color(DND)).on_hover_text(tr("Bans them and changes the server key, so their copy of the server file can't read new messages. Members who are offline get the new key from your cloud bulletin.")).clicked() {
                        if let Err(e) = node.kick_member(sid, mid) { self.toast(e.to_string()); }
                        ui.close_menu();
                    }
                });
            }
            ui.add_space(8.0);
        }
    }

    pub fn modals(&mut self, ctx: &egui::Context, node: &Node) {
        match self.modal.clone() {
            Modal::None => {}
            Modal::AddServer => self.add_server_modal(ctx, node),
            Modal::ExportServer(id) => self.export_modal(ctx, node, id),
            Modal::ServerSettings(id) => self.server_settings_modal(ctx, node, id),
            Modal::LeaveServer(id) => {
                let name = self.server(id).map(|s| s.name).unwrap_or_default();
                let mut open = true;
                egui::Window::new(trf("Leave '{name}'", &[("name", &name)])).open(&mut open).collapsible(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
                    ui.label(tr("You won't get its messages any more. You can come back with the server file or string if you still have it (unless you were banned)."));
                    if ui.add(egui::Button::new(egui::RichText::new(tr("Leave server")).color(Color32::WHITE)).fill(DND)).clicked() {
                        let n = node.clone(); self.rt.spawn(async move { n.leave_server(id).await; });
                        self.view = View::Friends; self.modal = Modal::None;
                    }
                });
                if !open { self.modal = Modal::None; }
            }
            Modal::SharePicker => self.share_picker(ctx, node),
            Modal::Transfer => self.transfer_modal(ctx, node),
            Modal::Image(p) => self.image_viewer(ctx, &p),
        }
    }

    fn add_server_modal(&mut self, ctx: &egui::Context, node: &Node) {
        let mut open = true;
        egui::Window::new(tr("Add a Server")).open(&mut open).collapsible(false).default_width(460.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            ui.label(egui::RichText::new(tr("Create your own")).strong().color(BRIGHT));
            ui.label(egui::RichText::new(trf("Servers hold up to {max} people. They live on members' computers, not on any company's server.", &[("max", &MAX_MEMBERS.to_string())])).small().color(MUTED));
            ui.horizontal(|ui| {
                let tex = self.srv_icon.clone().and_then(|b| self.server_tex(ctx, &[0xffu8; 16], &b));
                if widgets::server_icon(ui, tex.as_ref(), if self.srv_name.is_empty() { "?" } else { &self.srv_name }, 56.0, false).on_hover_text(tr("Choose an icon")).clicked() { self.pick_icon(); }
                ui.vertical(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.srv_name).hint_text(tr("Server name")).desired_width(260.0));
                    if ui.small_button(tr("Choose an icon")).clicked() { self.pick_icon(); }
                });
            });
            let can_host = node.can_host_servers();
            if !can_host {
                ui.colored_label(IDLE, tr("To host a server, link a cloud account first (Settings > Cloud backups). The server keeps its settings and keys there, so members who were offline still get changes, like a new key after you remove someone."));
                if ui.button(tr("Open settings")).clicked() { self.show_settings = true; self.settings_tab = crate::ui_settings::STab::Cloud; }
            }
            if ui.add_enabled(can_host && !self.srv_name.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Create")).color(Color32::WHITE)).fill(accent())).clicked() {
                match node.create_server(&self.srv_name, self.srv_icon.take()) {
                    Ok(id) => { let ch = node.servers().into_iter().find(|s| s.id == id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default(); self.view = View::Server(id, ch); self.modal = Modal::None; self.srv_name.clear(); self.dirty = true; }
                    Err(e) => self.srv_msg = e.to_string(),
                }
            }
            ui.separator();
            ui.label(egui::RichText::new(tr("Join with a server file or string")).strong().color(BRIGHT));
            ui.add(egui::TextEdit::multiline(&mut self.srv_import).desired_rows(3).hint_text("reaper-srv1:…").desired_width(f32::INFINITY));
            ui.add(egui::TextEdit::singleline(&mut self.srv_pass).password(true).hint_text(tr("Passphrase (if it has one)")).desired_width(260.0));
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.srv_import.trim().is_empty(), egui::Button::new(tr("Join with string"))).clicked() {
                    let pass = (!self.srv_pass.is_empty()).then_some(self.srv_pass.as_str());
                    match node.import_server_string(&self.srv_import, pass) { Ok(id) => self.joined(node, id), Err(e) => self.srv_msg = e.to_string() }
                }
                if ui.button(format!("📂 {}", tr("Open server file…"))).clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("Anarchia server", &["reaperserver"]).pick_file() {
                        match std::fs::read(&p) {
                            Ok(data) => {
                                let pass = (!self.srv_pass.is_empty()).then_some(self.srv_pass.as_str());
                                if ServerFile::file_needs_passphrase(&data) && pass.is_none() { self.srv_msg = tr("This file is protected: type its passphrase above, then open it again.").into(); }
                                else { match node.import_server_file(&data, pass) { Ok(id) => self.joined(node, id), Err(e) => self.srv_msg = e.to_string() } }
                            }
                            Err(e) => self.srv_msg = e.to_string(),
                        }
                    }
                }
            });
            if !self.srv_msg.is_empty() { ui.colored_label(DND, &self.srv_msg); }
        });
        if !open { self.modal = Modal::None; }
    }

    fn joined(&mut self, node: &Node, id: ServerId) {
        let ch = node.servers().into_iter().find(|s| s.id == id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default();
        self.view = View::Server(id, ch); self.modal = Modal::None; self.srv_import.clear(); self.srv_pass.clear(); self.dirty = true;
    }

    fn pick_icon(&mut self) {
        if let Some(p) = rfd::FileDialog::new().add_filter(tr("Images"), &["png", "jpg", "jpeg", "gif", "webp", "bmp"]).pick_file() {
            match icon_from_file(&p) { Ok(b) => self.srv_icon = Some(b), Err(e) => self.srv_msg = e }
        }
    }

    fn export_modal(&mut self, ctx: &egui::Context, node: &Node, id: ServerId) {
        let Some(s) = self.server(id) else { self.modal = Modal::None; return };
        let mut open = true;
        egui::Window::new(trf("Invite people to {name}", &[("name", &s.name)])).open(&mut open).collapsible(false).default_width(520.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            ui.label(tr("Whoever has this file or string can join (while there's room) and read the channels. Share it only with people you want in. A passphrase keeps it safe if it leaks."));
            if s.members.len() >= MAX_MEMBERS { ui.colored_label(IDLE, tr("The server is full right now.")); }
            ui.add(egui::TextEdit::singleline(&mut self.srv_pass).password(true).hint_text(tr("Optional passphrase")).desired_width(260.0));
            ui.checkbox(&mut self.srv_history, tr("Include message history in the string (it gets much longer)"));
            ui.horizontal(|ui| {
                let pass = (!self.srv_pass.is_empty()).then_some(self.srv_pass.clone());
                if ui.button(tr("Make string")).clicked() { self.srv_export = node.export_server_string(id, pass.as_deref(), self.srv_history).unwrap_or_default(); }
                if ui.button(format!("💾 {}", tr("Save server file…"))).clicked() {
                    let fname: String = s.name.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect();
                    if let Some(p) = rfd::FileDialog::new().set_file_name(format!("{fname}.reaperserver")).add_filter("Anarchia server", &["reaperserver"]).save_file() {
                        match node.export_server_file(id, pass.as_deref()).map(|b| std::fs::write(&p, b)) { Some(Ok(())) => self.toast(trf("Saved {file}", &[("file", &p.display().to_string())])), Some(Err(e)) => self.toast(e.to_string()), None => {} }
                    }
                }
            });
            ui.label(egui::RichText::new(tr("The file also carries the server's name, icon, channels and the last 100 messages of each channel.")).small().color(MUTED));
            if !self.srv_export.is_empty() {
                ui.add(egui::TextEdit::multiline(&mut self.srv_export.clone()).desired_rows(4).desired_width(f32::INFINITY));
                if ui.button(format!("📋 {}", tr("Copy"))).clicked() { ui.ctx().copy_text(self.srv_export.clone()); self.toast(tr("Copied.")); }
            }
        });
        if !open { self.modal = Modal::None; }
    }

    fn server_settings_modal(&mut self, ctx: &egui::Context, node: &Node, id: ServerId) {
        let Some(s) = self.server(id) else { self.modal = Modal::None; return };
        let mut open = true;
        egui::Window::new(tr("Server settings")).open(&mut open).collapsible(false).default_width(480.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let tex = self.srv_icon.clone().and_then(|b| self.server_tex(ctx, &[0xfeu8; 16], &b));
                if widgets::server_icon(ui, tex.as_ref(), &self.srv_name, 56.0, false).clicked() { self.pick_icon(); }
                ui.vertical(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.srv_name).desired_width(260.0));
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("Choose an icon")).clicked() { self.pick_icon(); }
                        if self.srv_icon.is_some() && ui.small_button(tr("Remove icon")).clicked() { self.srv_icon = None; }
                    });
                });
            });
            if ui.add(egui::Button::new(egui::RichText::new(tr("Save")).color(Color32::WHITE)).fill(accent())).clicked() {
                let (name, icon) = (self.srv_name.trim().to_string(), self.srv_icon.clone());
                self.srv_msg = match node.edit_server(id, |m| { m.name = name; m.icon = icon; }) { Ok(()) => tr("Saved.").into(), Err(e) => e.to_string() };
            }
            ui.separator();
            ui.label(egui::RichText::new(tr("CHANNELS")).small().strong().color(MUTED));
            for (c, _) in &s.channels {
                ui.horizontal(|ui| {
                    ui.label(format!("# {}", c.name));
                    if s.channels.len() > 1 && ui.small_button("🗑").on_hover_text(tr("Delete channel (and its messages)")).clicked() {
                        let cid = c.id;
                        if let Err(e) = node.edit_server(id, |m| m.channels.retain(|x| x.id != cid)) { self.srv_msg = e.to_string(); }
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.new_channel).hint_text(tr("new-channel")).desired_width(200.0));
                ui.checkbox(&mut self.new_channel_voice, tr("Voice channel"));
                if ui.add_enabled(!self.new_channel.trim().is_empty(), egui::Button::new(tr("Create channel"))).clicked() {
                    let name = if self.new_channel_voice { format!("{}{}", reaper_core::server::VOICE_PREFIX, self.new_channel.trim()) } else { self.new_channel.clone() };
                    match node.add_channel(id, &name) { Ok(()) => { self.new_channel.clear(); self.new_channel_voice = false; } Err(e) => self.srv_msg = e.to_string() }
                }
            });
            ui.separator();
            ui.label(egui::RichText::new(tr("BANNED")).small().strong().color(MUTED));
            if s.banned.is_empty() { ui.label(egui::RichText::new(tr("Nobody.")).small().color(DIM)); }
            for b in &s.banned {
                ui.horizontal(|ui| {
                    ui.label(format!("#{}", b.discriminator()));
                    if ui.small_button(tr("Unban")).clicked() { if let Err(e) = node.unban_member(id, *b) { self.srv_msg = e.to_string(); } }
                });
            }
            if !self.srv_msg.is_empty() { ui.label(&self.srv_msg); }
        });
        if !open { self.modal = Modal::None; }
    }

    #[allow(dead_code)]
    fn _badge(ui: &mut egui::Ui, n: usize) { badge(ui, n) }
}
