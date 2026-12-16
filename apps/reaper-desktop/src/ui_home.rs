//! Home: the rail (DMs with unread + servers), the left sidebar (Friends / Blocked / Direct
//! Messages), the user panel, the Friends screen (Online / All / Pending / Add Friend), Blocked,
//! and Active Now.
use std::time::Duration;
use std::sync::{Arc, Mutex};
use crate::Fit;
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::{self, avatar, badge, badge_at, status_label};
use crate::{color_for, App, Modal, Tab, TorStatus, View};
use eframe::egui::{self, Color32, Rounding, Sense, Vec2};
use reaper_core::friend::Invite;
use reaper_core::presence::Status;
use reaper_node::{ContactView, FriendState, Node};

impl App {
    pub fn rail(&mut self, ui: &mut egui::Ui, node: &Node) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(12.0);
            ui.vertical_centered(|ui| {
                let home = !matches!(self.view, View::Server(..));
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::click());
                // The app's own icon (round), with an accent ring when Home is open or hovered.
                if self.home_icon.is_none() {
                    if let Ok(img) = image::load_from_memory(include_bytes!("../assets/icon.png")) {
                        let img = img.resize(128, 128, image::imageops::FilterType::Lanczos3).to_rgba8();
                        let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
                        self.home_icon = Some(ui.ctx().load_texture("home-icon", ci, egui::TextureOptions::LINEAR));
                    }
                }
                match &self.home_icon {
                    Some(t) => { egui::Image::new(t).paint_at(ui, r.shrink(if home || resp.hovered() { 1.0 } else { 3.0 })); }
                    None => { ui.painter().rect_filled(r, Rounding::same(24.0), ACTIVE); ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, "A", egui::FontId::proportional(24.0), Color32::WHITE); }
                }
                if home || resp.hovered() { ui.painter().circle_stroke(r.center(), 24.5, egui::Stroke::new(2.0_f32, accent())); }
                if home { pill(ui, r, 40.0); }
                let req = self.contacts.iter().filter(|c| c.request == FriendState::Incoming && !c.blocked).count();
                if req > 0 { badge_at(ui.painter(), r.right_bottom() - Vec2::new(6.0, 6.0), req, RAIL); }
                if resp.on_hover_text(tr("Direct Messages")).clicked() { self.view = View::Friends; }

                // Inbox: replies in my threads and pings, with a count.
                ui.add_space(8.0);
                let unread = node.inbox_unread();
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::click());
                ui.painter().rect_filled(r, Rounding::same(if resp.hovered() { 16.0 } else { 24.0 }), if resp.hovered() { accent() } else { ACTIVE });
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, "🔔", egui::FontId::proportional(22.0), Color32::WHITE);
                if unread > 0 { badge_at(ui.painter(), r.right_bottom() - Vec2::new(6.0, 6.0), unread, RAIL); }
                if resp.on_hover_text(tr("Inbox: replies in your threads and mentions")).clicked() { self.modal = Modal::Inbox; }

                // DMs with unread messages float up here, like Discord.
                let unread: Vec<ContactView> = self.contacts.iter().filter(|c| !c.blocked && (if c.muted { c.mentions > 0 } else { c.unread > 0 })).cloned().collect();
                for c in unread {
                    ui.add_space(8.0);
                    let resp = self.face_plain(ui, node, c.id, &c.name, 48.0, None, RAIL);
                    pill(ui, resp.rect, 8.0);
                    badge_at(ui.painter(), resp.rect.right_bottom() - Vec2::new(6.0, 6.0), if c.muted { c.mentions } else { c.unread }, RAIL);
                    if resp.on_hover_text(&c.name).clicked() { self.open_dm(c.id); }
                }
                ui.add_space(8.0);
                let (sep, _) = ui.allocate_exact_size(Vec2::new(32.0, 2.0), Sense::hover());
                ui.painter().rect_filled(sep, 1.0, ACTIVE);

                // Show servers in the saved rail order; any not in it fall to the end in natural order.
                let order = node.server_order();
                let mut servers: Vec<_> = self.servers.iter().filter(|s| !s.is_group).cloned().collect();
                servers.sort_by_key(|s| order.iter().position(|x| x == &s.id).unwrap_or(usize::MAX));
                let ids_now: Vec<reaper_core::server::ServerId> = servers.iter().map(|s| s.id).collect();
                // A reorder requested this frame (drag-drop or the Move up/down menu), applied after the loop.
                let mut reorder: Option<Vec<reaper_core::server::ServerId>> = None;
                let dragging = egui::DragAndDrop::has_payload_of_type::<reaper_core::server::ServerId>(ui.ctx());
                for s in servers {
                    ui.add_space(8.0);
                    let selected = matches!(self.view, View::Server(id, _) if id == s.id);
                    let tex = s.icon.as_ref().and_then(|b| self.server_tex(ui.ctx(), &s.id, b));
                    let resp = widgets::server_icon(ui, tex.as_ref(), &s.name, 48.0, selected);
                    // Drag this icon to reorder the rail (the payload is the server id).
                    resp.dnd_set_drag_payload(s.id);
                    if selected { pill(ui, resp.rect, 40.0); } else if !s.muted && s.unread > 0 { pill(ui, resp.rect, 8.0); }
                    if s.mentions > 0 { badge_at(ui.painter(), resp.rect.right_bottom() - Vec2::new(6.0, 6.0), s.mentions, RAIL); }
                    let resp = resp.on_hover_text(&s.name);
                    // While something is being dragged, show where it would land and take the drop.
                    if dragging {
                        if resp.dnd_hover_payload::<reaper_core::server::ServerId>().is_some() {
                            let y = resp.rect.top() - 4.0;
                            ui.painter().hline(resp.rect.x_range(), y, egui::Stroke::new(2.0_f32, accent()));
                        }
                        if let Some(dragged) = resp.dnd_release_payload::<reaper_core::server::ServerId>() {
                            if *dragged != s.id {
                                let mut ids = ids_now.clone();
                                if let Some(from) = ids.iter().position(|x| x == &*dragged) {
                                    let d = ids.remove(from);
                                    let to = ids.iter().position(|x| x == &s.id).unwrap_or(ids.len());
                                    ids.insert(to, d);
                                    reorder = Some(ids);
                                }
                            }
                        }
                    }
                    if resp.clicked() {
                        let ch = s.channels.first().map(|c| c.0.id).unwrap_or_default();
                        self.view = View::Server(s.id, ch);
                        self.dirty = true;
                    }
                    // Right-click: the server's menu, without opening it.
                    let sid = s.id;
                    resp.context_menu(|ui| {
                        ui.label(egui::RichText::new(&s.name).small().strong().color(MUTED));
                        if (s.unread > 0 || s.mentions > 0) && ui.button(format!("✔ {}", tr("Mark as read"))).clicked() {
                            for (c, _) in &s.channels { node.mark_channel_read(sid, c.id); }
                            self.dirty = true; ui.close_menu();
                        }
                        if ui.button(format!("➕ {}", tr("Invite people / export"))).clicked() { self.modal = Modal::ExportServer(sid); self.srv_export.clear(); self.srv_pass.clear(); ui.close_menu(); }
                        if ui.button(if s.muted { format!("🔔 {}", tr("Unmute server")) } else { format!("🔕 {}", tr("Mute server (pings still notify)")) }).clicked() { node.set_server_muted(sid, !s.muted); self.dirty = true; ui.close_menu(); }
                        if ui.button(format!("👤 {}", tr("Edit my server profile"))).clicked() { self.open_server_profile(node, sid); ui.close_menu(); }
                        if !self.is_group(sid) {
                            ui.menu_button(format!("👁 {}", tr("Friends can see this server")), |ui| {
                                let (v, j) = node.server_share(sid);
                                let label = |x: reaper_node::Share, g: bool| match x { reaper_node::Share::Default => if g { tr("Default (yes)") } else { tr("Default (no)") }, reaper_node::Share::On => tr("Yes"), reaper_node::Share::Off => tr("No") };
                                ui.label(egui::RichText::new(tr("See it in my server list")).small().color(MUTED));
                                for x in [reaper_node::Share::Default, reaper_node::Share::On, reaper_node::Share::Off] {
                                    if ui.radio(v == x, label(x, node.servers_visible())).clicked() { node.set_server_share(sid, x, j); }
                                }
                                ui.separator();
                                ui.label(egui::RichText::new(tr("Join it from my list")).small().color(MUTED));
                                for x in [reaper_node::Share::Default, reaper_node::Share::On, reaper_node::Share::Off] {
                                    if ui.radio(j == x, label(x, node.servers_joinable())).clicked() { node.set_server_share(sid, v, x); }
                                }
                                ui.label(egui::RichText::new(tr("Default follows Settings > Privacy & Safety (off unless you turned it on).")).small().color(DIM));
                            });
                        }
                        let tm = node.threads_muted(sid);
                        if ui.button(if tm { format!("🧵 {}", tr("Unmute threads")) } else { format!("🧵 {}", tr("Mute threads (pings still show up)")) }).clicked() { node.set_threads_muted(sid, !tm); ui.close_menu(); }
                        let owner = s.owner == node.my_id();
                        let manage = s.anarchy.is_none() && (owner || s.my_perms & (reaper_core::server::perm::MANAGE_CHANNELS | reaper_core::server::perm::MANAGE_ROLES | reaper_core::server::perm::BAN) != 0);
                        if manage && ui.button(format!("⚙ {}", tr("Server settings"))).clicked() { self.modal = Modal::ServerSettings(sid); self.srv_tab = if owner { 0 } else { 1 }; self.srv_name = s.name.clone(); self.srv_icon = s.icon.clone(); self.srv_msg.clear(); ui.close_menu(); }
                        if s.my_perms & reaper_core::server::perm::MANAGE_CHANNELS != 0 || s.anarchy.is_some() {
                            if ui.button(format!("➕ {}", tr("Create channel"))).clicked() { self.new_channel.clear(); self.modal = Modal::NewChannel(sid, None); ui.close_menu(); }
                            if ui.button(format!("📁 {}", tr("Create category"))).clicked() { self.cat_name.clear(); self.modal = Modal::NewCategory(sid); ui.close_menu(); }
                        }
                        // Reorder the rail (also draggable). Keyboard/menu fallback for the drag.
                        if let Some(p) = ids_now.iter().position(|x| x == &sid) {
                            if p > 0 || p + 1 < ids_now.len() { ui.separator(); }
                            if p > 0 && ui.button(format!("⬆ {}", tr("Move up"))).clicked() { let mut ids = ids_now.clone(); ids.swap(p, p - 1); reorder = Some(ids); ui.close_menu(); }
                            if p + 1 < ids_now.len() && ui.button(format!("⬇ {}", tr("Move down"))).clicked() { let mut ids = ids_now.clone(); ids.swap(p, p + 1); reorder = Some(ids); ui.close_menu(); }
                        }
                        ui.separator();
                        if ui.button(egui::RichText::new(tr("Leave server")).color(DND)).clicked() { self.modal = Modal::LeaveServer(sid); ui.close_menu(); }
                    });
                }
                if let Some(ord) = reorder { node.set_server_order(ord); self.dirty = true; }
                ui.add_space(8.0);
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::click());
                ui.painter().rect_filled(r, Rounding::same(if resp.hovered() { 16.0 } else { 24.0 }), if resp.hovered() { GREEN } else { ACTIVE });
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, "+", egui::FontId::proportional(26.0), if resp.hovered() { Color32::WHITE } else { GREEN });
                if resp.on_hover_text(tr("Add a Server")).clicked() { self.modal = Modal::AddServer; self.srv_msg.clear(); }
                let _ = node;
            });
        });
    }

    pub fn user_panel(&mut self, ui: &mut egui::Ui, node: &Node) {
        egui::Frame::none().fill(Color32::from_rgb(0x23, 0x24, 0x28)).inner_margin(8.0).show(ui, |ui| {
            ui.vertical(|ui| {
                self.call_strip(ui, node);
                self.voice_strip(ui, node);
                ui.horizontal(|ui| {
                    match self.tor_status() {
                        TorStatus::Starting => { ui.spinner(); ui.label(egui::RichText::new(tr("Connecting to Tor…")).small().color(IDLE)); }
                        TorStatus::Ready(o) => { ui.label(egui::RichText::new(format!("● {}", tr("Tor connected"))).small().color(GREEN)).on_hover_text(trf("Your address: {addr}", &[("addr", &o)])); }
                        TorStatus::Failed(e) => { ui.label(egui::RichText::new(format!("● {}", tr("Tor failed (hover for details)"))).small().color(DND)).on_hover_text(e); }
                    }
                    if ui.small_button("📜").on_hover_text(tr("Tor log: connection events and errors")).clicked() { self.show_tor_log = !self.show_tor_log; }
                });
                // Storage: what my downloads use and what's free, with a click to manage it. Throttled
                // (the downloads folder is walked, not per frame).
                {
                    let t = ui.input(|i| i.time);
                    let id = egui::Id::new("storage-line");
                    let cached: Option<(f64, u64, Option<u64>)> = ui.ctx().data(|d| d.get_temp(id));
                    let (used, free) = match cached { Some((at, u, f)) if t - at < 10.0 => (u, f), _ => { let (u, f) = (node.downloads_size(), node.free_space()); ui.ctx().data_mut(|d| d.insert_temp(id, (t, u, f))); (u, f) } };
                    if let Some(f) = free {
                        let small = node.is_small_device();
                        let txt = format!("💾 {} · {} {}", widgets::human_size(used), widgets::human_size(f), tr("free"));
                        let r = ui.add(egui::Label::new(egui::RichText::new(txt).small().color(if small { DND } else { MUTED })).sense(Sense::click())).on_hover_text(tr("Storage used by downloads, and free space. Click to manage."));
                        if r.clicked() { self.show_settings = true; self.settings_tab = crate::ui_settings::STab::Storage; self.settings_page_open = true; }
                    }
                }
                ui.horizontal(|ui| {
                    let me = node.my_id();
                    let name = self.my_name.clone();
                    let r = self.face_plain(ui, node, me, &name, 32.0, Some(self.my_status), Color32::from_rgb(0x23, 0x24, 0x28)).on_hover_text(tr("Your profile"));
                    if r.clicked() || r.secondary_clicked() { self.open_profile(me, r.rect.right_top() + Vec2::new(0.0, -300.0)); }
                    ui.vertical(|ui| {
                        let nr = ui.add(egui::Label::new(crate::ui_profile::styled_name(&name, &self.my_card, 14.0, BRIGHT).strong()).sense(Sense::click()));
                        if nr.clicked() { self.open_profile(me, nr.rect.right_top() + Vec2::new(0.0, -300.0)); }
                        if !self.my_card.status_text.is_empty() { ui.label(egui::RichText::new(&self.my_card.status_text).small().color(MUTED)).on_hover_text(&self.my_card.status_text); }
                        let cur = status_label(self.my_status);
                        egui::ComboBox::from_id_source("st").selected_text(egui::RichText::new(cur).small()).width(110.0).show_ui(ui, |ui| {
                            for s in [Status::Online, Status::Idle, Status::DoNotDisturb, Status::Invisible] {
                                let label = egui::RichText::new(format!("● {}", status_label(s))).color(status_color(s));
                                if ui.selectable_value(&mut self.my_status, s, label).clicked() { node.set_status(s); }
                            }
                        });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("⚙").on_hover_text(tr("User Settings")).clicked() { self.show_settings = true; }
                        if let Some(c) = &self.call_audio {
                            let deaf = c.knobs.deafened.load(std::sync::atomic::Ordering::Relaxed);
                            if ui.selectable_label(deaf, "🎧").on_hover_text(if deaf { tr("Undeafen") } else { tr("Deafen") }).clicked() { c.knobs.deafened.store(!deaf, std::sync::atomic::Ordering::Relaxed); }
                            let muted = c.knobs.muted.load(std::sync::atomic::Ordering::Relaxed);
                            if ui.selectable_label(muted, if muted { "🔇" } else { "🎤" }).on_hover_text(if muted { tr("Unmute") } else { tr("Mute") }).clicked() { c.knobs.muted.store(!muted, std::sync::atomic::Ordering::Relaxed); }
                        }
                    });
                });
            });
        });
    }

    /// My pinned channels and threads (one click to open; right-click to move or unpin).
    fn pinned_section(&mut self, ui: &mut egui::Ui, node: &Node, phone: bool) {
        let pins = node.pins();
        if pins.is_empty() { return; }
        ui.label(egui::RichText::new(format!("📌 {}", tr("PINNED"))).small().strong().color(MUTED));
        ui.add_space(2.0);
        let n = pins.len();
        for (i, p) in pins.into_iter().enumerate() {
            let srv = self.servers.iter().find(|s| s.id == p.server);
            let server = srv.map(|s| s.name.clone());
            // Its current name (renamed since?), else the one it had when pinned.
            let name = match p.thread {
                Some(_) => p.label.clone(), // (a thread's title is its first line, which doesn't change)
                None => srv.and_then(|s| s.channels.iter().find(|c| c.0.id == p.channel).map(|c| c.0.name.clone())).unwrap_or_else(|| p.label.clone()),
            };
            let icon = if p.thread.is_some() { "🧵" } else if reaper_core::server::is_voice_channel(&name) { "🔊" } else { "#" };
            let gone = server.is_none();
            let text = format!("{icon} {}  ·  {}", name.trim_start_matches(reaper_core::server::VOICE_PREFIX), server.unwrap_or_else(|| tr("server you left").to_string()));
            let sel = !phone && self.view == View::Server(p.server, p.channel);
            let r = ui.add_sized([ui.available_width(), 28.0], egui::SelectableLabel::new(sel, egui::RichText::new(text).color(if gone { DIM } else { TEXT })));
            if r.clicked() && !gone { self.view = View::Server(p.server, p.channel); self.dirty = true; }
            r.context_menu(|ui| {
                if i > 0 && ui.button(format!("⬆ {}", tr("Move up"))).clicked() { node.move_pin(p.server, p.channel, -1); ui.close_menu(); }
                if i + 1 < n && ui.button(format!("⬇ {}", tr("Move down"))).clicked() { node.move_pin(p.server, p.channel, 1); ui.close_menu(); }
                if ui.button(format!("📌 {}", tr("Unpin"))).clicked() { node.unpin(p.server, p.channel); ui.close_menu(); }
            });
        }
        ui.add_space(10.0);
    }

    pub fn home_sidebar(&mut self, ui: &mut egui::Ui, node: &Node) {
        egui::Frame::none().inner_margin(egui::Margin::symmetric(8.0, 10.0)).show(ui, |ui| {
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text(tr("Find or start a conversation")).desired_width(f32::INFINITY));
            ui.add_space(8.0);
            let requests = self.contacts.iter().filter(|c| c.request == FriendState::Incoming && !c.blocked).count();
            // Phones: nothing shows as selected on the list screen, and a tap always opens it.
            let phone = ui.ctx().screen_rect().width() < crate::COMPACT_W;
            if nav_item(ui, "👥", tr("Friends"), matches!(self.view, View::Friends) && !phone, requests) { self.view = View::Friends; self.dirty = true; }
            let blocked = self.contacts.iter().filter(|c| c.blocked).count();
            if nav_item(ui, "🚫", tr("Blocked"), self.view == View::Blocked && !phone, 0) { self.view = View::Blocked; self.dirty = true; }
            if blocked > 0 { ui.label(egui::RichText::new(trf("{n} blocked", &[("n", &blocked.to_string())])).small().color(DIM)); }
            if nav_item(ui, "☁", tr("Cloud"), self.view == View::Cloud && !phone, 0) { self.view = View::Cloud; self.dirty = true; }
            if !node.social_hidden() && nav_item(ui, "🎬", tr("Media"), self.view == View::Media && !phone, 0) { self.view = View::Media; self.dirty = true; }
            // Media browser: a Tor-routed web view for grabbing profile pictures / GIFs and browsing
            // onion sites. Native child window, desktop/live-USB only (phones use the system browser).
            if !phone && nav_item(ui, "🌐", tr("Browser"), self.view == View::Browser, 0) { self.view = View::Browser; self.dirty = true; }
            ui.add_space(12.0);
            self.pinned_section(ui, node, phone);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tr("DIRECT MESSAGES")).small().strong().color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("+").on_hover_text(tr("New group")).clicked() { self.modal = Modal::NewGroup; self.group_pick.clear(); self.group_name.clear(); }
                });
            });
            ui.add_space(4.0);
            let q = self.search.to_lowercase();
            // DMs and group DMs together, newest first.
            enum Row { Dm(ContactView), Group(reaper_node::ServerView) }
            let mut rows: Vec<(u64, Row)> = self.contacts.iter()
                .filter(|c| !c.blocked && !c.hidden && c.request != FriendState::Incoming && (q.is_empty() || c.name.to_lowercase().contains(&q)))
                .map(|c| (c.last_activity, Row::Dm(c.clone()))).collect();
            rows.extend(self.servers.iter().filter(|s| s.is_group && (q.is_empty() || s.name.to_lowercase().contains(&q))).map(|s| (s.last_activity, Row::Group(s.clone()))));
            rows.sort_by(|a, b| b.0.cmp(&a.0));
            egui::ScrollArea::vertical().id_source("dms").show(ui, |ui| {
                if rows.is_empty() { ui.label(egui::RichText::new(tr("No conversations yet.")).small().color(DIM)); }
                for (_, r) in rows { match r { Row::Dm(c) => self.dm_row(ui, node, &c), Row::Group(g) => self.group_row(ui, node, &g) } }
            });
        });
    }

    /// One DM in the sidebar: unread = bright + bold + badge; muted = dimmed, badge only for pings.
    fn dm_row(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        let selected = self.view == View::Dm(c.id) && !crate::phone(ui.ctx());
        let unread = if c.muted { 0 } else { c.unread };
        let highlight = unread > 0 || c.mentions > 0;
        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 42.0), Sense::click());
        if selected { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
        if highlight && !selected {
            let p = rect.left_center() - Vec2::new(8.0, 0.0);
            ui.painter().rect_filled(egui::Rect::from_center_size(p, Vec2::new(4.0, 8.0)), 2.0, BRIGHT);
        }
        let mut child = ui.child_ui(rect.shrink2(Vec2::new(6.0, 3.0)), egui::Layout::left_to_right(egui::Align::Center));
        let st = (c.request == FriendState::Accepted).then_some(c.status);
        let fr = self.face_plain(&mut child, node, c.id, &c.name, 32.0, st, if selected { ACTIVE } else { SIDEBAR });
        if fr.secondary_clicked() { self.open_profile(c.id, fr.rect.right_top()); }
        child.add_space(6.0);
        child.vertical(|ui| {
            let col = if highlight || selected { BRIGHT } else if c.muted { DIM } else { MUTED };
            let mut name = crate::ui_profile::styled_name(&c.name, &c.card, 14.0, col);
            if c.card.color.is_some() && c.muted { name = name.color(DIM); }
            if highlight { name = name.strong(); }
            ui.label(name);
            let sub = match (&c.activity, c.request) {
                (_, FriendState::Outgoing) => Some(tr("Request sent").to_string()),
                (_, FriendState::Removed) => Some(tr("Not friends").to_string()),
                (Some(a), _) => Some(trf("Playing {game}", &[("game", &a.name)])),
                _ if !c.card.status_text.is_empty() => Some(c.card.status_text.chars().take(40).collect()),
                _ => None,
            };
            if let Some(s) = sub { ui.label(egui::RichText::new(s).small().color(DIM)); }
        });
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let n = if c.muted { c.mentions } else { c.unread };
            if n > 0 { badge(ui, n); }
            if c.muted { ui.label(egui::RichText::new("🔕").small().color(DIM)); }
        });
        if resp.clicked() { self.open_dm(c.id); }
        resp.context_menu(|ui| self.contact_menu(ui, node, c));
    }

    /// One group DM in the sidebar.
    fn group_row(&mut self, ui: &mut egui::Ui, node: &Node, g: &reaper_node::ServerView) {
        let selected = matches!(self.view, View::Server(id, _) if id == g.id) && !crate::phone(ui.ctx());
        let n = if g.muted { g.mentions } else { g.unread.max(g.mentions) };
        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 42.0), Sense::click());
        if selected { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
        if n > 0 && !selected { ui.painter().rect_filled(egui::Rect::from_center_size(rect.left_center() - Vec2::new(8.0, 0.0), Vec2::new(4.0, 8.0)), 2.0, BRIGHT); }
        let mut child = ui.child_ui(rect.shrink2(Vec2::new(6.0, 3.0)), egui::Layout::left_to_right(egui::Align::Center));
        let (ir, _) = child.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
        child.painter().circle_filled(ir.center(), 16.0, Color32::from_rgb(0x5b, 0x6e, 0xae));
        child.painter().text(ir.center(), egui::Align2::CENTER_CENTER, "👥", egui::FontId::proportional(16.0), Color32::WHITE);
        child.add_space(6.0);
        let name = group_title(&g.name);
        child.vertical(|ui| {
            let mut t = egui::RichText::new(&name).color(if n > 0 || selected { BRIGHT } else if g.muted { DIM } else { MUTED });
            if n > 0 { t = t.strong(); }
            ui.label(t);
            ui.label(egui::RichText::new(trf("{n} members", &[("n", &g.members.len().to_string())])).small().color(DIM));
        });
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if n > 0 { badge(ui, n); } });
        if resp.clicked() {
            let ch = g.channels.iter().find(|c| !reaper_core::server::is_voice_channel(&c.0.name)).map(|c| c.0.id).unwrap_or_default();
            self.view = View::Server(g.id, ch); self.dirty = true;
        }
        let (gid, muted) = (g.id, g.muted);
        resp.context_menu(|ui| {
            if ui.button(tr("Add friends")).clicked() { self.modal = Modal::AddToGroup(gid); self.group_pick.clear(); ui.close_menu(); }
            if ui.button(if muted { tr("Unmute conversation") } else { tr("Mute conversation") }).clicked() { node.set_server_muted(gid, !muted); ui.close_menu(); }
            if ui.button(egui::RichText::new(tr("Leave group")).color(DND)).clicked() {
                let n2 = node.clone(); self.rt.spawn(async move { n2.leave_server(gid).await; });
                if matches!(self.view, View::Server(id, _) if id == gid) { self.view = View::Friends; }
                ui.close_menu();
            }
        });
    }

    /// New group / add friends to a group: tick friends.
    pub fn group_modal(&mut self, ctx: &egui::Context, node: &Node, add_to: Option<reaper_core::server::ServerId>) {
        let mut open = true;
        let max = reaper_core::server::MAX_GROUP_MEMBERS;
        let existing: Vec<reaper_core::identity::PublicId> = add_to.and_then(|g| self.servers.iter().find(|s| s.id == g)).map(|s| s.members.iter().map(|m| m.0.id).collect()).unwrap_or_default();
        let room = max.saturating_sub(existing.len().max(1));
        let title = if add_to.is_some() { tr("Add friends to the group") } else { tr("New group") };
        egui::Window::new(title).open(&mut open).collapsible(false).resizable(false).default_width(380.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            if add_to.is_none() {
                ui.add(egui::TextEdit::singleline(&mut self.group_name).hint_text(tr("Group name (optional)")).desired_width(f32::INFINITY));
                ui.add_space(4.0);
            }
            ui.label(egui::RichText::new(trf("Pick friends: {n} more can join (up to {max} people).", &[("n", &room.saturating_sub(self.group_pick.len()).to_string()), ("max", &max.to_string())])).small().color(MUTED));
            let friends: Vec<ContactView> = self.contacts.iter().filter(|c| c.request == FriendState::Accepted && !c.blocked && !existing.contains(&c.id)).cloned().collect();
            if friends.is_empty() { ui.label(egui::RichText::new(tr("No friends to add.")).color(DIM)); }
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for c in friends {
                    let mut on = self.group_pick.contains(&c.id);
                    ui.horizontal(|ui| {
                        let _ = self.face_plain(ui, node, c.id, &c.name, 24.0, Some(c.status), SIDEBAR);
                        if ui.add_enabled(on || self.group_pick.len() < room, egui::Checkbox::new(&mut on, &c.name)).changed() {
                            if on { self.group_pick.insert(c.id); } else { self.group_pick.remove(&c.id); }
                        }
                    });
                }
            });
            ui.add_space(6.0);
            ui.label(egui::RichText::new(tr("Everyone in the group can add their own friends. Messages go straight between members over Tor, end-to-end encrypted.")).small().color(DIM));
            let label = if add_to.is_some() { tr("Add") } else { tr("Create group") };
            if ui.add_enabled(!self.group_pick.is_empty(), egui::Button::new(egui::RichText::new(label).color(Color32::WHITE)).fill(accent())).clicked() {
                let picked: Vec<_> = self.group_pick.iter().copied().collect();
                let res = match add_to { Some(g) => node.add_to_group(g, &picked).map(|_| g), None => node.create_group(&self.group_name, &picked) };
                match res {
                    Ok(g) => {
                        let ch = node.servers().into_iter().find(|s| s.id == g).and_then(|s| s.channels.iter().find(|c| !reaper_core::server::is_voice_channel(&c.0.name)).map(|c| c.0.id)).unwrap_or_default();
                        self.view = View::Server(g, ch); self.modal = Modal::None; self.dirty = true;
                    }
                    Err(e) => self.toast(e.to_string()),
                }
            }
        });
        if !open { self.modal = Modal::None; }
    }

    /// Right-click / ••• menu for a friend.
    /// "Notification sound" for one friend: the usual sound, none, or a sound file.
    pub fn sound_menu(&mut self, ui: &mut egui::Ui, node: &Node, id: reaper_core::identity::PublicId, name: &str) {
        use reaper_node::PingSound;
        ui.menu_button(tr("Notification sound"), |ui| {
            let cur = node.ping_sound(id);
            let dev = self.settings.voice.output_device.clone();
            if ui.radio(cur == PingSound::Default, tr("Usual sound")).clicked() { let _ = node.set_ping_sound(id, PingSound::Default); ui.close_menu(); }
            if ui.radio(cur == PingSound::Off, tr("No sound (pings off)")).on_hover_text(tr("Their messages and pings still show, without a sound or a taskbar flash.")).clicked() { let _ = node.set_ping_sound(id, PingSound::Off); ui.close_menu(); }
            if let PingSound::Custom { name: file, data } = &cur {
                let _ = ui.radio(true, format!("🎵 {file}"));
                if ui.button(format!("▶ {}", tr("Play it"))).clicked() { if let Ok(c) = crate::media::decode_clip(data) { crate::media::play_clip(dev.clone(), c); } }
            }
            // Phones have no file chooser here: the usual sound or none.
            if !cfg!(any(target_os = "android", target_os = "ios")) && ui.button(format!("📂 {}", tr("Choose a sound file…"))).clicked() {
                ui.close_menu();
                if let Some(p) = crate::platform::FileDialog::new().set_title(tr("Notification sound")).add_filter(tr("Sounds"), &["mp3", "ogg", "wav", "flac", "oga", "opus"]).pick_file() {
                    let res = std::fs::read(&p).map_err(|e| e.to_string()).and_then(|data| {
                        if data.len() > reaper_node::ping_sounds::MAX_SOUND_BYTES { return Err(tr("That file is too big (the limit is 1 MB). A short sound works best.").to_string()); }
                        let clip = crate::media::decode_clip(&data)?;
                        let file = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        node.set_ping_sound(id, PingSound::Custom { name: file, data })?;
                        crate::media::play_clip(dev.clone(), clip);
                        Ok(())
                    });
                    match res { Ok(()) => self.toast(trf("{name} now has their own sound.", &[("name", name)])), Err(e) => self.toast(e) }
                }
            }
            ui.label(egui::RichText::new(trf("Just for you, on this device: plays when {name} messages, calls or pings you.", &[("name", name)])).small().color(DIM));
        });
    }

    pub fn contact_menu(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        if ui.button(tr("Profile")).clicked() { let at = ui.min_rect().right_top(); self.open_profile(c.id, at); ui.close_menu(); }
        if c.request == FriendState::Accepted {
            if ui.button(tr("Message")).clicked() { self.open_dm(c.id); ui.close_menu(); }
            if ui.button(tr("Call")).clicked() { self.start_call(node, c.id); ui.close_menu(); }
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            self.world_menu(ui, node, c);
        }
        if c.request == FriendState::Removed && !c.blocked && ui.button(egui::RichText::new(format!("➕ {}", tr("Add friend again"))).color(GREEN)).clicked() {
            match node.add_friend_again(c.id) { Ok(()) => self.toast(trf("Friend request sent to {name}. You can chat once they accept.", &[("name", &c.name)])), Err(e) => self.toast(e.to_string()) }
            self.dirty = true; ui.close_menu();
        }
        ui.menu_button(tr("Auto-delete messages"), |ui| {
            let cur = c.retention;
            let opts: [(Option<Option<u32>>, &str); 7] = [(None, tr("Use my default")), (Some(None), tr("Keep forever")), (Some(Some(1)), tr("After 1 day")), (Some(Some(7)), tr("After 1 week")), (Some(Some(30)), tr("After 1 month")), (Some(Some(90)), tr("After 3 months")), (Some(Some(365)), tr("After 1 year"))];
            for (v, label) in opts {
                if ui.radio(cur == v, label).clicked() { node.set_retention(c.id, v); self.dirty = true; ui.close_menu(); }
            }
            ui.label(egui::RichText::new(tr("Deletes your copy only, like a timer on this chat.")).small().color(DIM));
        });
        ui.menu_button(tr("Clear old history (this device)"), |ui| {
            ui.label(egui::RichText::new(tr("Deletes older messages here and keeps them from coming back on this device. Never syncs to your other devices.")).small().color(DIM));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let set = node.history_cutoff(c.id).is_some();
            for (days, label) in [(30u64, tr("Older than 1 month")), (90, tr("Older than 3 months")), (180, tr("Older than 6 months")), (365, tr("Older than 1 year"))] {
                if ui.button(label).clicked() { node.set_history_cutoff(c.id, Some(now.saturating_sub(days * 86_400))); self.dirty = true; ui.close_menu(); }
            }
            if set && ui.button(tr("Keep everything (clear this)")).clicked() { node.set_history_cutoff(c.id, None); self.dirty = true; ui.close_menu(); }
        });
        if ui.button(if c.muted { tr("Unmute conversation") } else { tr("Mute conversation") }).clicked() { node.set_muted(c.id, !c.muted); self.dirty = true; ui.close_menu(); }
        self.sound_menu(ui, node, c.id, &c.name);
        if c.request == FriendState::Accepted {
            if ui.button(tr("Safety number")).clicked() { self.safety_for = Some(c.id); ui.close_menu(); }
            if ui.button(if c.backup_mine { tr("☁ Cloud backup: on…") } else { tr("☁ Cloud backup: off…") }).clicked() { self.backup_confirm = Some(c.id); self.backup_ack = false; self.backup_msg.lock().unwrap().clear(); ui.close_menu(); }
        }
        ui.separator();
        if ui.button(if c.blocked { tr("Unblock") } else { tr("Block") }).clicked() { node.set_blocked(c.id, !c.blocked); self.dirty = true; ui.close_menu(); }
        match c.request {
            FriendState::Accepted => {
                if ui.button(egui::RichText::new(tr("Remove friend")).color(DND)).on_hover_text(tr("You stop being friends. The conversation stays; delete it separately if you want.")).clicked() {
                    let (n, id) = (node.clone(), c.id);
                    self.rt.spawn(async move { n.remove_friend(id).await; });
                    self.dirty = true; ui.close_menu();
                }
            }
            FriendState::Incoming | FriendState::Outgoing => {
                let label = if c.request == FriendState::Incoming { tr("Ignore request") } else { tr("Cancel request") };
                if ui.button(egui::RichText::new(label).color(DND)).clicked() {
                    let (n, id) = (node.clone(), c.id);
                    self.rt.spawn(async move { n.remove_contact(id).await; });
                    if self.view == View::Dm(id) { self.view = View::Friends; }
                    self.dirty = true; ui.close_menu();
                }
            }
            FriendState::Removed => {}
        }
        if ui.button(egui::RichText::new(tr("Delete conversation")).color(DND)).on_hover_text(tr("Deletes your copy of the messages and removes it from your DM list (a friend stays your friend; it comes back when one of you sends a new message).")).clicked() {
            self.confirm_delete = Some(c.id); ui.close_menu();
        }
    }

    /// "Delete conversation?" confirmation.
    pub fn delete_conversation_window(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(id) = self.confirm_delete else { return };
        let Some(c) = self.contacts.iter().find(|c| c.id == id).cloned() else { self.confirm_delete = None; return };
        let mut open = true;
        egui::Window::new(tr("Delete conversation")).open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.label(trf("Delete all messages with {name} from this device and remove the conversation from your DM list? This can't be undone. They keep their copy; it comes back if one of you sends a new message.", &[("name", &c.name)]));
            if c.request != FriendState::Accepted { ui.label(egui::RichText::new(tr("They aren't your friend, so they're removed from your list too.")).small().color(MUTED)); }
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(tr("Delete")).color(Color32::WHITE)).fill(DND)).clicked() {
                    let n = node.clone();
                    self.rt.spawn(async move { n.delete_conversation(id).await; });
                    if self.view == View::Dm(id) { self.view = View::Friends; }
                    self.chat.clear(); self.cards.clear(); self.dirty = true; self.confirm_delete = None;
                }
                if ui.button(tr("Cancel")).clicked() { self.confirm_delete = None; }
            });
        });
        if !open { self.confirm_delete = None; }
    }

    pub fn friends_view(&mut self, ui: &mut egui::Ui, node: &Node) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("👥 {}", tr("Friends"))).strong().size(16.0).color(BRIGHT));
            ui.add_space(12.0);
            let pending = self.contacts.iter().filter(|c| c.request == FriendState::Incoming && !c.blocked).count();
            for (t, l) in [(Tab::Online, tr("Online")), (Tab::All, tr("All"))] { ui.selectable_value(&mut self.tab, t, l); }
            let pl = if pending > 0 { format!("{} ({pending})", tr("Pending")) } else { tr("Pending").to_string() };
            ui.selectable_value(&mut self.tab, Tab::Pending, pl);
            let add = egui::Button::new(egui::RichText::new(tr("Add Friend")).color(if self.tab == Tab::AddFriend { GREEN } else { Color32::WHITE })).fill(if self.tab == Tab::AddFriend { Color32::TRANSPARENT } else { GREEN });
            if ui.add(add).clicked() { self.tab = Tab::AddFriend; }
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if self.my_world_running() && ui.button(format!("🌍 {}", tr("Play in my world"))).clicked() { self.play_world(None); }
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if self.my_world_running() && ui.button(tr("Server console")).clicked() { self.world_ui.console = true; }
        });
        ui.separator();
        match self.tab {
            Tab::AddFriend => return self.add_friend(ui, node),
            Tab::Pending => return self.pending(ui, node),
            _ => {}
        }
        ui.add(egui::TextEdit::singleline(&mut self.search).hint_text(tr("Search")).desired_width(f32::INFINITY));
        let q = self.search.to_lowercase();
        let list: Vec<ContactView> = self.contacts.iter()
            .filter(|c| !c.blocked && c.request == FriendState::Accepted && (self.tab == Tab::All || c.online) && (q.is_empty() || c.name.to_lowercase().contains(&q))).cloned().collect();
        ui.add_space(6.0);
        if list.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| ui.label(egui::RichText::new(if self.tab == Tab::Online { tr("Nobody is online right now.") } else { tr("No friends yet. Use Add Friend to swap friend strings or QR codes.") }).color(MUTED)));
            return;
        }
        ui.label(egui::RichText::new(format!("{} — {}", if self.tab == Tab::Online { tr("ONLINE") } else { tr("ALL FRIENDS") }, list.len())).small().strong().color(MUTED));
        egui::ScrollArea::vertical().show(ui, |ui| {
            for c in list {
                ui.separator();
                let resp = widgets::row_behind_menu(ui, egui::Id::new(("friend-row", c.id.0)), |ui| { ui.horizontal(|ui| {
                    self.face(ui, node, c.id, &c.name, 36.0, Some(c.status), CHAT);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(crate::ui_profile::styled_name(&c.name, &c.card, 14.0, BRIGHT).strong());
                            ui.label(egui::RichText::new(format!("#{}", c.tag)).small().color(DIM));
                            if c.verified { ui.label(egui::RichText::new("✔").small().color(GREEN)).on_hover_text(tr("Safety number verified")); }
                            backup_badges(ui, &c);
                        });
                        let blurb = match &c.activity {
                            Some(a) => format!("🎮 {}", trf("Playing {game}", &[("game", &a.name)])),
                            None if !c.card.status_text.is_empty() => c.card.status_text.clone(),
                            None if c.queued > 0 => trf("{n} message(s) waiting to be delivered", &[("n", &c.queued.to_string())]),
                            None if !c.bio.is_empty() => c.bio.clone(),
                            None => status_label(c.status).to_string(),
                        };
                        ui.label(egui::RichText::new(blurb).small().color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.menu_button("•••", |ui| self.contact_menu(ui, node, &c));
                        if ui.button("📞").on_hover_text(tr("Call")).clicked() { self.start_call(node, c.id); }
                        if ui.button("💬").on_hover_text(tr("Message")).clicked() { self.open_dm(c.id); }
                    });
                }); });
                if resp.double_clicked() { self.open_dm(c.id); }
                resp.context_menu(|ui| self.contact_menu(ui, node, &c));
            }
        });
    }

    fn pending(&mut self, ui: &mut egui::Ui, node: &Node) {
        let incoming: Vec<ContactView> = self.contacts.iter().filter(|c| c.request == FriendState::Incoming && !c.blocked).cloned().collect();
        let outgoing: Vec<ContactView> = self.contacts.iter().filter(|c| c.request == FriendState::Outgoing && !c.blocked).cloned().collect();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.label(egui::RichText::new(format!("{} — {}", tr("INCOMING"), incoming.len())).small().strong().color(MUTED));
            if incoming.is_empty() { ui.label(egui::RichText::new(tr("No friend requests.")).color(DIM)); }
            for c in incoming {
                ui.separator();
                ui.horizontal(|ui| {
                    self.face(ui, node, c.id, &c.name, 36.0, None, CHAT);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(format!("{}#{}", c.name, c.tag)).strong().color(BRIGHT));
                        ui.label(egui::RichText::new(tr("Incoming friend request")).small().color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("🚫").on_hover_text(tr("Block")).clicked() { node.set_blocked(c.id, true); self.dirty = true; }
                        if ui.button("✖").on_hover_text(tr("Ignore")).clicked() { let (n, id) = (node.clone(), c.id); self.rt.spawn(async move { n.remove_contact(id).await; }); }
                        if ui.add(egui::Button::new(egui::RichText::new(format!("✔ {}", tr("Accept"))).color(Color32::WHITE)).fill(GREEN)).clicked() {
                            if let Err(e) = node.accept_friend(c.id) { self.toast(e.to_string()); }
                            self.dirty = true;
                        }
                    });
                });
            }
            ui.add_space(14.0);
            ui.label(egui::RichText::new(format!("{} — {}", tr("OUTGOING"), outgoing.len())).small().strong().color(MUTED));
            for c in outgoing {
                ui.separator();
                ui.horizontal(|ui| {
                    self.face(ui, node, c.id, &c.name, 36.0, None, CHAT);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(format!("{}#{}", c.name, c.tag)).strong().color(BRIGHT));
                        ui.label(egui::RichText::new(tr("Waiting for them to accept")).small().color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("Cancel")).clicked() { let (n, id) = (node.clone(), c.id); self.rt.spawn(async move { n.remove_contact(id).await; }); }
                    });
                });
            }
            ui.add_space(14.0);
            self.my_codes(ui, node);
        });
    }

    pub fn add_friend(&mut self, ui: &mut egui::Ui, node: &Node) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.label(egui::RichText::new(tr("ADD FRIEND")).strong().color(BRIGHT));
            ui.label(egui::RichText::new(tr("Share your friend string or QR code. It carries your name and Tor address. Whoever uses it sends you a request; nothing gets through until you accept it.")).color(MUTED));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.invite_pass).password(true).hint_text(tr("Optional passphrase (encrypts the string)")).desired_width(260.0));
                egui::ComboBox::from_id_source("ttl").selected_text(ttl_label(self.invite_ttl)).show_ui(ui, |ui| {
                    for t in [15 * 60, 3600, 86_400, 7 * 86_400, 30 * 86_400, 0] { ui.selectable_value(&mut self.invite_ttl, t, ttl_label(t)); }
                });
                let permanent = self.invite_ttl == 0;
                if permanent { self.invite_reusable = true; }
                ui.add_enabled(!permanent, egui::Checkbox::new(&mut self.invite_reusable, tr("Can be used by more than one person")));
            });
            if self.invite_ttl == 0 {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.invite_label).hint_text(tr("Label (only you see it), e.g. \"for my website\"")).desired_width(260.0));
                });
                ui.label(egui::RichText::new(tr("A permanent code never expires and works for anyone who has it, until you revoke it below. Everyone who uses it still needs your OK.")).small().color(MUTED));
            }
            if ui.add(egui::Button::new(egui::RichText::new(tr("Generate friend string")).color(Color32::WHITE)).fill(accent())).clicked() {
                let pass = (!self.invite_pass.is_empty()).then_some(self.invite_pass.as_str());
                let permanent = self.invite_ttl == 0;
                match node.create_invite_full(pass, self.invite_ttl, self.invite_reusable, permanent, &self.invite_label) { Ok(s) => { self.invite_str = s; self.invite_err.clear(); self.invite_label.clear(); } Err(e) => self.invite_err = e.to_string() }
            }
            if !self.invite_err.is_empty() { ui.colored_label(DND, &self.invite_err); }
            if !self.invite_str.is_empty() {
                ui.horizontal(|ui| {
                    if let Some(m) = Invite::qr_matrix(&self.invite_str) { widgets::qr(ui, &m, 3.0); }
                    ui.vertical(|ui| {
                        ui.add(egui::TextEdit::multiline(&mut self.invite_str.clone()).desired_rows(5).desired_width(f32::INFINITY));
                        ui.horizontal(|ui| {
                            if ui.button(format!("📋 {}", tr("Copy"))).clicked() { ui.ctx().copy_text(self.invite_str.clone()); self.toast(tr("Copied.")); }
                            if ui.button(format!("💾 {}", tr("Save QR image"))).on_hover_text(tr("Save the QR code as a picture to send; your friend can open it with \"Read a QR image\".")).clicked() { let s = self.invite_str.clone(); self.save_qr(&s, "anarchia-friend-code"); }
                        });
                        if self.invite_ttl == 0 { ui.label(egui::RichText::new(tr("Never expires. Anarchia has to be running for someone to use it.")).small().color(MUTED)); }
                        else { ui.label(egui::RichText::new(trf("Expires: {t}. Keep Anarchia open until your friend has used it.", &[("t", ttl_label(self.invite_ttl))])).small().color(MUTED)); }
                        if !self.invite_pass.is_empty() { ui.label(egui::RichText::new(tr("Tell your friend the passphrase some other way.")).small().color(IDLE)); }
                    });
                });
            }
            ui.add_space(8.0);
            self.my_codes(ui, node);
            ui.add_space(10.0);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if node.friend_inbox().is_some() { ui.label(egui::RichText::new(format!("☁ {}", tr("Your new friend strings include your cloud inbox: requests reach you even while you're offline."))).small().color(MUTED)); }
            else if node.cloud_link().map_or(true, |l| l.provider != "gdrive") { ui.label(egui::RichText::new(tr("Link Google Drive so friend requests can reach you while you're offline.")).small().color(DIM)); }
            ui.label(egui::RichText::new(tr("Have someone's friend string?")).strong().color(BRIGHT));
                self.qr_buttons(ui, node);
            });
            ui.add(egui::TextEdit::multiline(&mut self.paste).desired_rows(3).hint_text("anarchia1:…").desired_width(f32::INFINITY));
            if Invite::needs_passphrase(&self.paste) {
                ui.add(egui::TextEdit::singleline(&mut self.paste_pass).password(true).hint_text(tr("Passphrase for this friend string")));
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.adding && !self.paste.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Send Friend Request")).color(Color32::WHITE)).fill(accent())).clicked() {
                    self.adding = true;
                    self.paste_msg = tr("Connecting over Tor… this can take a little while.").into();
                    let (n, s, p, slot, ctx) = (node.clone(), self.paste.clone(), self.paste_pass.clone(), self.add_result.clone(), self.ctx.clone());
                    self.rt.spawn(async move {
                        let pass = (!p.is_empty()).then_some(p.as_str());
                        let r = match n.add_friend(&s, pass).await {
                            // They're offline: the request is kept and sent as soon as they're online
                            // (and, with a cloud inbox, can be left there too).
                            Ok(id) if n.request_waiting(id) && !n.connected_to(id) => {
                                let _ = n.queue_friend_request(&s, pass);
                                Err(tr("They're offline right now. Your request is saved: it's sent as soon as they're online, or left in their cloud (see Waiting requests below).").to_string())
                            }
                            Ok(id) => Ok(n.contacts().into_iter().find(|c| c.id == id).map(|c| c.name).unwrap_or_else(|| "friend".into())),
                            // They can't be reached right now: keep the request and keep trying.
                            Err(reaper_node::NodeError::Transport(_) | reaper_node::NodeError::NotReady) if n.queue_friend_request(&s, pass).is_ok() =>
                                Err(tr("They're offline right now. Your request is saved: it's sent as soon as they're online, or left in their cloud (see Waiting requests below).").to_string()),
                            Err(e) => Err(e.to_string()),
                        };
                        *slot.lock().unwrap() = Some(r);
                        ctx.request_repaint();
                    });
                }
                if self.adding { ui.spinner(); }
            });
            ui.label(&self.paste_msg);
            self.waiting_requests(ui, node);
            // They're offline, but their code has a cloud inbox: leave the request there.
            let failed = !self.adding && !self.paste_msg.is_empty() && !self.paste.trim().is_empty() && !self.paste_msg.starts_with(&*tr("Connecting over Tor"));
            let pass = (!self.paste_pass.is_empty()).then(|| self.paste_pass.clone());
            if failed {
                if let Some(ep) = node.friend_inbox_of(&self.paste, pass.as_deref()) {
                    egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                        ui.label(egui::RichText::new(tr("They can't be reached right now, but their friend string has a cloud inbox: leave your request there and they'll get it next time they open Anarchia.")).small());
                        let gdrive = node.cloud_link().map_or(false, |l| l.provider == "gdrive");
                        if !gdrive { ui.label(egui::RichText::new(tr("Link Google Drive first (Settings > Cloud backups): the request is left as a comment on their file.")).small().color(IDLE)); }
                        else if ui.add(egui::Button::new(egui::RichText::new(format!("☁ {}", tr("Leave my request in their cloud"))).color(Color32::WHITE)).fill(accent())).clicked() {
                            self.leave_request_in_cloud(node, self.paste.clone(), pass.clone(), ep.locator.clone());
                        }
                        if !node.picked(&ep.locator) { ui.label(egui::RichText::new(tr("Google asks you once to pick their file (it's already selected): that lets Anarchia comment on it, nothing else.")).small().color(DIM)); }
                    });
                }
            }
        });
    }

    /// Leave a friend request as a comment on their inbox file. The file is picked with Google's
    /// Picker the first time only (remembered); if Google says access is gone, pick it again.
    fn leave_request_in_cloud(&mut self, node: &Node, code: String, pass: Option<String>, locator: String) {
        self.adding = true;
        self.paste_msg = tr("Leaving your request in their cloud…").into();
        let (n, keys, slot, ctx, web) = (node.clone(), self.keys.clone(), self.add_result.clone(), self.ctx.clone(), self.web_cmd.clone());
        self.rt.spawn(async move {
            let pick = |n: Node, keys: reaper_cloud::AppKeys, ctx: egui::Context, web: Arc<Mutex<Option<Option<String>>>>, locator: String| async move {
                let store = crate::STORE.lock().unwrap().clone().ok_or_else(|| tr("Link Google Drive first.").to_string())?;
                let token = store.fresh_token().await.map_err(|e| e.to_string())?;
                let p = reaper_cloud::picker::begin_pick(&keys, &token, &locator).await.map_err(|e| e.to_string())?;
                if crate::vm_no_browser() { *web.lock().unwrap() = Some(Some(p.url.clone())); } else { crate::platform::open_sign_in(&ctx, &p.url); }
                let r = p.finish(Duration::from_secs(300)).await;
                crate::platform::close_sign_in();
                if crate::vm_no_browser() { *web.lock().unwrap() = Some(None); }
                r.map_err(|e| e.to_string())?;
                n.remember_pick(&locator);
                Ok::<(), String>(())
            };
            let name_of = |n: &Node, id| n.contacts().into_iter().find(|c| c.id == id).map(|c| c.name).unwrap_or_else(|| "friend".into());
            let mut r = Err(String::new());
            if !n.picked(&locator) { if let Err(e) = pick(n.clone(), keys.clone(), ctx.clone(), web.clone(), locator.clone()).await { *slot.lock().unwrap() = Some(Err(e)); ctx.request_repaint(); return; } }
            for attempt in 0..2 {
                match n.request_via_cloud(&code, pass.as_deref()).await {
                    Ok(id) => { r = Ok(name_of(&n, id)); break; }
                    Err(e) => {
                        let msg = e.to_string();
                        // Google no longer lets us at that file: forget it and pick it once more.
                        if attempt == 0 && (msg.contains("403") || msg.contains("404") || msg.to_lowercase().contains("permission")) {
                            n.forget_pick(&locator);
                            if let Err(e) = pick(n.clone(), keys.clone(), ctx.clone(), web.clone(), locator.clone()).await { r = Err(e); break; }
                            continue;
                        }
                        r = Err(msg); break;
                    }
                }
            }
            *slot.lock().unwrap() = Some(r.map(|name| format!("{name} ({})", tr("left in their cloud"))));
            ctx.request_repaint();
        });
    }

    /// Friend requests waiting to get through (they were offline).
    fn waiting_requests(&mut self, ui: &mut egui::Ui, node: &Node) {
        let q = node.queued_requests();
        if q.is_empty() { return; }
        ui.add_space(8.0);
        ui.label(egui::RichText::new(format!("{} — {}", tr("WAITING REQUESTS"), q.len())).small().strong().color(MUTED));
        let gdrive = node.cloud_link().map_or(false, |l| l.provider == "gdrive");
        for r in q {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(&r.name).color(BRIGHT));
                let status = if r.left_in_cloud { tr("left in their cloud; waiting for them") } else { tr("retrying over Tor every minute") };
                ui.label(egui::RichText::new(status).small().color(DIM));
                if let (false, Some(ep)) = (r.left_in_cloud, r.inbox.clone()) {
                    if gdrive && ui.small_button(format!("☁ {}", tr("Leave in their cloud"))).clicked() { self.leave_request_in_cloud(node, r.code.clone(), r.passphrase.clone(), ep.locator.clone()); }
                    else if !gdrive { ui.label(egui::RichText::new(tr("(link Google Drive to leave it in their cloud)")).small().color(DIM)); }
                }
                if ui.small_button(tr("Remove")).clicked() { node.remove_queued_request(r.id); }
            });
        }
    }

    /// The friend strings I made that still work, with Copy / Revoke for each.
    pub fn my_codes(&mut self, ui: &mut egui::Ui, node: &Node) {
        let list = node.invites();
        ui.label(egui::RichText::new(format!("{} — {}", tr("YOUR FRIEND STRINGS"), list.len())).small().strong().color(MUTED));
        if list.is_empty() { ui.label(egui::RichText::new(tr("No unused friend strings.")).small().color(DIM)); return; }
        let t = now();
        for inv in list {
            ui.horizontal(|ui| {
                let kind = if inv.permanent { format!("♾ {}", tr("Permanent")) } else if inv.reusable { tr("Reusable").to_string() } else { tr("One-time").to_string() };
                ui.label(egui::RichText::new(kind).small().color(if inv.permanent { accent() } else { MUTED }));
                if !inv.label.is_empty() { ui.label(egui::RichText::new(&inv.label).small().strong()); }
                let left = if inv.permanent { tr("never expires").to_string() } else { let s = inv.expires_at.saturating_sub(t); if s > 86_400 { trf("{n} days left", &[("n", &(s / 86_400).to_string())]) } else if s > 3600 { trf("{n} h left", &[("n", &(s / 3600).to_string())]) } else { trf("{n} min left", &[("n", &(s / 60).max(1).to_string())]) } };
                ui.label(egui::RichText::new(left).small().color(DIM));
                if inv.uses > 0 { ui.label(egui::RichText::new(trf("used {n}×", &[("n", &inv.uses.to_string())])).small().color(DIM)); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(egui::RichText::new(tr("Revoke")).color(DND)).clicked() { node.revoke_invite(inv.key); if self.invite_str == inv.code { self.invite_str.clear(); } }
                    if !inv.code.is_empty() && ui.small_button(format!("📋 {}", tr("Copy"))).clicked() { ui.ctx().copy_text(inv.code.clone()); self.toast(tr("Copied.")); }
                    if !inv.code.is_empty() && ui.small_button(tr("Show")).clicked() { self.invite_str = inv.code.clone(); self.invite_ttl = if inv.permanent { 0 } else { self.invite_ttl }; }
                });
            });
        }
        if ui.small_button(tr("Revoke all of them")).clicked() { node.revoke_invites(); self.invite_str.clear(); }
    }

    pub fn blocked_view(&mut self, ui: &mut egui::Ui, node: &Node) {
        ui.label(egui::RichText::new(format!("🚫 {}", tr("Blocked"))).strong().size(16.0).color(BRIGHT));
        ui.label(egui::RichText::new(tr("Blocked people can't message you, call you, see you online or read your cloud backup. They aren't told.")).small().color(MUTED));
        ui.separator();
        let list: Vec<ContactView> = self.contacts.iter().filter(|c| c.blocked).cloned().collect();
        if list.is_empty() { ui.add_space(30.0); ui.vertical_centered(|ui| ui.label(egui::RichText::new(tr("You haven't blocked anyone.")).color(MUTED))); return; }
        ui.label(egui::RichText::new(format!("{} — {}", tr("BLOCKED"), list.len())).small().strong().color(MUTED));
        for c in list {
            ui.separator();
            ui.horizontal(|ui| {
                avatar(ui, 36.0, &c.name, color_for(&c.id), None, CHAT);
                ui.label(egui::RichText::new(format!("{}#{}", c.name, c.tag)).strong().color(BRIGHT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(tr("Remove")).clicked() { let (n, id) = (node.clone(), c.id); self.rt.spawn(async move { n.remove_contact(id).await; }); }
                    if ui.button(tr("Unblock")).clicked() { node.set_blocked(c.id, false); self.dirty = true; }
                });
            });
        }
    }

    /// Right column on the Friends screen: who is playing what.
    pub fn active_now(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new(tr("Active Now")).strong().size(18.0).color(BRIGHT));
        ui.add_space(8.0);
        let active: Vec<ContactView> = self.contacts.iter().filter(|c| c.online && !c.blocked && c.activity.is_some()).cloned().collect();
        if active.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(10.0);
                ui.label(egui::RichText::new(tr("It's quiet for now...")).strong());
                ui.label(egui::RichText::new(tr("When a friend starts an activity, like playing a game, it shows here (if they share it).")).small().color(MUTED));
            });
        }
        for c in active {
            let a = c.activity.clone().unwrap();
            egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(10.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    avatar(ui, 32.0, &c.name, color_for(&c.id), Some(c.status), SIDEBAR);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(&c.name).strong().color(BRIGHT));
                        let mins = (now() .saturating_sub(a.since)) / 60;
                        let dur = if mins >= 60 { format!("{}h", mins / 60) } else { format!("{mins}m") };
                        ui.label(egui::RichText::new(format!("{} – {dur}", a.name)).small().color(MUTED));
                    });
                });
            });
            ui.add_space(6.0);
        }
        ui.add_space(10.0);
        if !self.settings.activity_sharing {
            ui.label(egui::RichText::new(tr("You aren't sharing your activity. Turn it on in Settings > Activity Privacy.")).small().color(DIM));
        }
    }

    pub fn safety_window(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(id) = self.safety_for else { return };
        let Some(c) = self.contacts.iter().find(|c| c.id == id).cloned() else { self.safety_for = None; return };
        let mut open = true;
        egui::Window::new(trf("Safety number with {name}", &[("name", &c.name)])).open(&mut open).collapsible(false).fit(ctx).show(ctx, |ui| {
            ui.label(tr("Compare this number with your friend in person or over a call you trust. If it matches on both sides, nobody is in the middle."));
            ui.add_space(6.0);
            ui.label(egui::RichText::new(node.safety_number(id)).monospace().size(18.0));
            ui.add_space(6.0);
            let mut v = c.verified;
            if ui.checkbox(&mut v, tr("I've checked: mark as verified")).changed() { node.set_verified(id, v); self.dirty = true; }
        });
        if !open { self.safety_for = None; }
    }
}

pub fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

fn ttl_label(t: u64) -> &'static str {
    match t { 0 => tr("Never (permanent)"), x if x <= 900 => tr("15 minutes"), x if x <= 3600 => tr("1 hour"), x if x <= 86_400 => tr("1 day"), x if x <= 7 * 86_400 => tr("7 days"), _ => tr("30 days") }
}

/// The white pill left of a rail icon (selected / unread).
fn pill(ui: &egui::Ui, icon: egui::Rect, h: f32) {
    let x = ui.max_rect().left();
    let r = egui::Rect::from_min_size(egui::pos2(x - 4.0, icon.center().y - h / 2.0), Vec2::new(8.0, h));
    ui.painter().rect_filled(r, 4.0, BRIGHT);
}

fn nav_item(ui: &mut egui::Ui, icon: &str, label: &str, selected: bool, count: usize) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::click());
    if selected { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
    let col = if selected || resp.hovered() { BRIGHT } else { MUTED };
    ui.painter().text(rect.left_center() + Vec2::new(12.0, 0.0), egui::Align2::LEFT_CENTER, icon, egui::FontId::proportional(18.0), col);
    ui.painter().text(rect.left_center() + Vec2::new(44.0, 0.0), egui::Align2::LEFT_CENTER, label, egui::FontId::proportional(15.0), col);
    if count > 0 { badge_at(ui.painter(), rect.right_center() - Vec2::new(18.0, 0.0), count, if selected { ACTIVE } else { SIDEBAR }); }
    resp.clicked()
}

pub fn backup_badges(ui: &mut egui::Ui, c: &ContactView) {
    if c.backup_mine { ui.label(egui::RichText::new("☁").small().color(accent())).on_hover_text(tr("You keep undelivered text for them in your cloud outbox")); }
    if c.backup_theirs { ui.label(egui::RichText::new("☁").small().color(MUTED)).on_hover_text(tr("They keep undelivered text for you in their cloud outbox")); }
    if let Some(e) = &c.backup_error { ui.label(egui::RichText::new(format!("☁ {}", tr("backup error"))).small().color(DND)).on_hover_text(e); }
}


/// A group's name without the group marker.
pub fn group_title(name: &str) -> String { name.trim_start_matches(reaper_core::server::GROUP_PREFIX).to_string() }
