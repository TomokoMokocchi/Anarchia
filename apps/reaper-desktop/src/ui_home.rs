//! Home: the rail (DMs with unread + servers), the left sidebar (Friends / Blocked / Direct
//! Messages), the user panel, the Friends screen (Online / All / Pending / Add Friend), Blocked,
//! and Active Now.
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
                ui.painter().rect_filled(r, Rounding::same(if home || resp.hovered() { 16.0 } else { 24.0 }), if home || resp.hovered() { accent() } else { ACTIVE });
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, "A", egui::FontId::proportional(24.0), Color32::WHITE);
                if home { pill(ui, r, 40.0); }
                let req = self.contacts.iter().filter(|c| c.request == FriendState::Incoming && !c.blocked).count();
                if req > 0 { badge_at(ui.painter(), r.right_bottom() - Vec2::new(6.0, 6.0), req, RAIL); }
                if resp.on_hover_text(tr("Direct Messages")).clicked() { self.view = View::Friends; }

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

                let servers = self.servers.clone();
                for s in servers {
                    ui.add_space(8.0);
                    let selected = matches!(self.view, View::Server(id, _) if id == s.id);
                    let tex = s.icon.as_ref().and_then(|b| self.server_tex(ui.ctx(), &s.id, b));
                    let resp = widgets::server_icon(ui, tex.as_ref(), &s.name, 48.0, selected);
                    if selected { pill(ui, resp.rect, 40.0); } else if !s.muted && s.unread > 0 { pill(ui, resp.rect, 8.0); }
                    if s.mentions > 0 { badge_at(ui.painter(), resp.rect.right_bottom() - Vec2::new(6.0, 6.0), s.mentions, RAIL); }
                    if resp.on_hover_text(&s.name).clicked() {
                        let ch = s.channels.first().map(|c| c.0.id).unwrap_or_default();
                        self.view = View::Server(s.id, ch);
                        self.dirty = true;
                    }
                }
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

    pub fn home_sidebar(&mut self, ui: &mut egui::Ui, node: &Node) {
        egui::Frame::none().inner_margin(egui::Margin::symmetric(8.0, 10.0)).show(ui, |ui| {
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text(tr("Find or start a conversation")).desired_width(f32::INFINITY));
            ui.add_space(8.0);
            let requests = self.contacts.iter().filter(|c| c.request == FriendState::Incoming && !c.blocked).count();
            if nav_item(ui, "👥", tr("Friends"), matches!(self.view, View::Friends), requests) { self.view = View::Friends; }
            let blocked = self.contacts.iter().filter(|c| c.blocked).count();
            if nav_item(ui, "🚫", tr("Blocked"), self.view == View::Blocked, 0) { self.view = View::Blocked; }
            if blocked > 0 { ui.label(egui::RichText::new(trf("{n} blocked", &[("n", &blocked.to_string())])).small().color(DIM)); }
            ui.add_space(12.0);
            ui.label(egui::RichText::new(tr("DIRECT MESSAGES")).small().strong().color(MUTED));
            ui.add_space(4.0);
            let q = self.search.to_lowercase();
            let mut dms: Vec<ContactView> = self.contacts.iter()
                .filter(|c| !c.blocked && c.request != FriendState::Incoming && (q.is_empty() || c.name.to_lowercase().contains(&q))).cloned().collect();
            dms.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
            egui::ScrollArea::vertical().id_source("dms").show(ui, |ui| {
                if dms.is_empty() { ui.label(egui::RichText::new(tr("No conversations yet.")).small().color(DIM)); }
                for c in dms { self.dm_row(ui, node, &c); }
            });
        });
    }

    /// One DM in the sidebar: unread = bright + bold + badge; muted = dimmed, badge only for pings.
    fn dm_row(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        let selected = self.view == View::Dm(c.id);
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

    /// Right-click / ••• menu for a friend.
    pub fn contact_menu(&mut self, ui: &mut egui::Ui, node: &Node, c: &ContactView) {
        if ui.button(tr("Profile")).clicked() { let at = ui.min_rect().right_top(); self.open_profile(c.id, at); ui.close_menu(); }
        if c.request == FriendState::Accepted {
            if ui.button(tr("Message")).clicked() { self.open_dm(c.id); ui.close_menu(); }
            if ui.button(tr("Call")).clicked() { self.start_call(node, c.id); ui.close_menu(); }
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
        if ui.button(if c.muted { tr("Unmute conversation") } else { tr("Mute conversation") }).clicked() { node.set_muted(c.id, !c.muted); self.dirty = true; ui.close_menu(); }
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
        if ui.button(egui::RichText::new(tr("Delete conversation")).color(DND)).on_hover_text(tr("Deletes your copy of the messages. A friend stays your friend.")).clicked() {
            self.confirm_delete = Some(c.id); ui.close_menu();
        }
    }

    /// "Delete conversation?" confirmation.
    pub fn delete_conversation_window(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(id) = self.confirm_delete else { return };
        let Some(c) = self.contacts.iter().find(|c| c.id == id).cloned() else { self.confirm_delete = None; return };
        let mut open = true;
        egui::Window::new(tr("Delete conversation")).open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            ui.label(trf("Delete all messages with {name} from this computer? This can't be undone. They keep their copy.", &[("name", &c.name)]));
            if c.request != FriendState::Accepted { ui.label(egui::RichText::new(tr("They aren't your friend, so they're removed from your list too.")).small().color(MUTED)); }
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(tr("Delete")).color(Color32::WHITE)).fill(DND)).clicked() {
                    let n = node.clone();
                    self.rt.spawn(async move { n.delete_conversation(id).await; });
                    if c.request != FriendState::Accepted && self.view == View::Dm(id) { self.view = View::Friends; }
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
                let resp = widgets::row_behind(ui, egui::Id::new(("friend-row", c.id.0)), |ui| { ui.horizontal(|ui| {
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
                        if ui.button(format!("📋 {}", tr("Copy"))).clicked() { ui.ctx().copy_text(self.invite_str.clone()); self.toast(tr("Copied.")); }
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
            ui.label(egui::RichText::new(tr("Have someone's friend string?")).strong().color(BRIGHT));
            ui.add(egui::TextEdit::multiline(&mut self.paste).desired_rows(3).hint_text("reaper1:…").desired_width(f32::INFINITY));
            if Invite::needs_passphrase(&self.paste) {
                ui.add(egui::TextEdit::singleline(&mut self.paste_pass).password(true).hint_text(tr("Passphrase for this friend string")));
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.adding && !self.paste.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Send Friend Request")).color(Color32::WHITE)).fill(accent())).clicked() {
                    self.adding = true;
                    self.paste_msg = tr("Connecting over Tor… this can take a little while.").into();
                    let (n, s, p, slot, ctx) = (node.clone(), self.paste.clone(), self.paste_pass.clone(), self.add_result.clone(), self.ctx.clone());
                    self.rt.spawn(async move {
                        let r = n.add_friend(&s, (!p.is_empty()).then_some(p.as_str())).await
                            .map(|id| n.contacts().into_iter().find(|c| c.id == id).map(|c| c.name).unwrap_or_else(|| "friend".into()))
                            .map_err(|e| e.to_string());
                        *slot.lock().unwrap() = Some(r);
                        ctx.request_repaint();
                    });
                }
                if self.adding { ui.spinner(); }
            });
            ui.label(&self.paste_msg);
        });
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
        egui::Window::new(trf("Safety number with {name}", &[("name", &c.name)])).open(&mut open).collapsible(false).show(ctx, |ui| {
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

