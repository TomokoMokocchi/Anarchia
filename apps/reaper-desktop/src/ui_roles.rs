//! Server roles & permissions, channel categories, and files posted in servers.
use crate::Fit;
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets;
use crate::{App, Modal, View};
use eframe::egui::{self, Color32, Sense, Vec2};
use reaper_core::identity::PublicId;
use reaper_core::server::{perm, Channel, ChannelId, Layout, Role, RoleId, ServerAtt, ServerId};
use reaper_node::{Node, ServerView};

fn rand8() -> [u8; 8] { let mut b = [0u8; 8]; for x in b.iter_mut() { *x = rand_byte(); } b }

/// Is this a still/animated image we can queue in the composer tray?
pub(crate) fn is_image_file(p: &std::path::Path) -> bool {
    matches!(p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"))
}
fn rand_byte() -> u8 { (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) as u64).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(rand_ctr()) as u8 }
fn rand_ctr() -> u32 { use std::sync::atomic::{AtomicU32, Ordering}; static C: AtomicU32 = AtomicU32::new(7); C.fetch_add(13, Ordering::Relaxed) % 64 }

/// The colour of someone's highest role that has one (Discord-style name colour).
pub fn role_color(l: &Layout, who: &PublicId) -> Option<Color32> {
    let mine = l.roles_of(who);
    l.roles.iter().find(|r| mine.contains(&r.id) && r.color != [0, 0, 0]).map(|r| Color32::from_rgb(r.color[0], r.color[1], r.color[2]))
}
pub fn top_role<'a>(l: &'a Layout, who: &PublicId) -> Option<&'a Role> { let mine = l.roles_of(who); l.roles.iter().find(|r| mine.contains(&r.id)) }
fn fmt_size(n: u64) -> String { if n >= 1 << 30 { format!("{:.1} GB", n as f64 / (1u64 << 30) as f64) } else if n >= 1 << 20 { format!("{:.1} MB", n as f64 / (1u64 << 20) as f64) } else { format!("{:.0} KB", (n as f64 / 1024.0).max(1.0)) } }

impl App {
    // ---------------- sidebar: categories and channels ----------------
    pub fn channel_tree(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView, cur: ChannelId) {
        let sid = s.id;
        let can = s.my_perms & perm::MANAGE_CHANNELS != 0;
        // Anarchy: anyone makes channels (nothing else: no renaming, moving or deleting).
        let can_add = can || s.anarchy.is_some();
        let mentions = node.server_mentions(sid);
        let in_cat: std::collections::HashSet<ChannelId> = s.layout.categories.iter().flat_map(|c| c.channels.iter().copied()).collect();
        let loose: Vec<Channel> = s.channels.iter().map(|c| c.0.clone()).filter(|c| !in_cat.contains(&c.id)).collect();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr("CHANNELS")).small().strong().color(MUTED));
            if can_add { ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if (can || s.anarchy.is_some()) && ui.small_button("📁+").on_hover_text(tr("Create category")).clicked() { self.cat_name.clear(); self.modal = Modal::NewCategory(sid); }
                if ui.small_button("+").on_hover_text(tr("Create channel")).clicked() { self.new_channel.clear(); self.modal = Modal::NewChannel(sid, None); }
                if s.owner == node.my_id() && s.anarchy.is_none() && !s.is_community && !s.is_group && ui.small_button("📥").on_hover_text(tr("Import channels from Discord…")).clicked() { self.open_discord(Some(sid), None); }
            }); }
        });
        for ch in &loose { self.channel_row(ui, node, s, ch, cur, &mentions); }
        for cat in s.layout.categories.clone() {
            ui.add_space(8.0);
            let collapsed = self.collapsed_cats.contains(&cat.id);
            let r = ui.horizontal(|ui| {
                let h = ui.add(egui::Label::new(egui::RichText::new(format!("{} {}", cat.name, if collapsed { "›" } else { "⌄" })).small().strong().color(MUTED)).sense(Sense::click()));
                if h.clicked() { if collapsed { self.collapsed_cats.remove(&cat.id); } else { self.collapsed_cats.insert(cat.id); } }
                if can || s.anarchy.is_some() { ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("+").on_hover_text(trf("Create channel in {category}", &[("category", &cat.name)])).clicked() { self.new_channel.clear(); self.modal = Modal::NewChannel(sid, Some(cat.id)); }
                }); }
                h
            }).inner;
            // Host: full category management. Anarchy: the person who MADE the category may rename it
            // (categories are never deleted or reordered there).
            let cat_mine = s.anarchy.is_some() && node.category_creator(sid, cat.id) == Some(node.my_id());
            if can || cat_mine {
                let cid = cat.id;
                let host = can;
                r.context_menu(|ui| {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.cat_name).hint_text(&cat.name).desired_width(140.0));
                        if ui.button(tr("Rename")).clicked() && !self.cat_name.trim().is_empty() {
                            let n = self.cat_name.trim().to_string();
                            if let Err(e) = node.rename_category(sid, cid, &n) { self.toast(e.to_string()); }
                            self.cat_name.clear(); ui.close_menu();
                        }
                    });
                    if host {
                        if ui.button(tr("Move up")).clicked() { let _ = node.edit_layout(sid, |l| if let Some(i) = l.categories.iter().position(|c| c.id == cid) { if i > 0 { l.categories.swap(i, i - 1); } }); ui.close_menu(); }
                        if ui.button(tr("Move down")).clicked() { let _ = node.edit_layout(sid, |l| if let Some(i) = l.categories.iter().position(|c| c.id == cid) { if i + 1 < l.categories.len() { l.categories.swap(i, i + 1); } }); ui.close_menu(); }
                        if ui.button(egui::RichText::new(tr("Delete category (keeps its channels)")).color(DND)).clicked() { if let Err(e) = node.edit_layout(sid, |l| l.categories.retain(|c| c.id != cid)) { self.toast(e.to_string()); } ui.close_menu(); }
                    }
                });
            }
            if collapsed { continue; }
            for id in &cat.channels {
                if let Some(ch) = s.channels.iter().find(|c| c.0.id == *id).map(|c| c.0.clone()) { self.channel_row(ui, node, s, &ch, cur, &mentions); }
            }
        }
    }

    fn channel_row(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView, ch: &Channel, cur: ChannelId, mentions: &[[u8; 16]]) {
        let sid = s.id;
        let voice = reaper_core::server::is_voice_channel(&ch.name);
        let unread = s.channels.iter().find(|c| c.0.id == ch.id).map_or(0, |c| c.1);
        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
        let font = egui::FontId::proportional(15.0);
        if voice {
            let mine = node.voice_channel();
            let here = mine == Some((sid, ch.id));
            if here { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
            let name = ch.name.trim_start_matches(reaper_core::server::VOICE_PREFIX);
            ui.painter().text(rect.left_center() + Vec2::new(8.0, 0.0), egui::Align2::LEFT_CENTER, format!("🔊  {name}"), font, if here { BRIGHT } else { MUTED });
            // 💬 = its text chat, without joining the voice.
            let chat = egui::Rect::from_center_size(rect.right_center() - Vec2::new(18.0, 0.0), Vec2::splat(26.0));
            let over = ui.input(|i| i.pointer.interact_pos()).map_or(false, |p| chat.contains(p)) && resp.hovered();
            let pinged = if mentions.is_empty() { 0 } else { node.server_messages(sid, ch.id).iter().filter(|m| mentions.contains(&m.id)).count() };
            if pinged > 0 { widgets::badge_at(ui.painter(), chat.center(), pinged, SIDEBAR); }
            else { ui.painter().text(chat.center(), egui::Align2::CENTER_CENTER, "💬", egui::FontId::proportional(13.0), if over || (unread > 0 && !s.muted) { BRIGHT } else { DIM }); }
            if unread > 0 && !s.muted && !here { ui.painter().rect_filled(egui::Rect::from_center_size(rect.left_center() - Vec2::new(10.0, 0.0), Vec2::new(4.0, 8.0)), 2.0, BRIGHT); }
            let resp = resp.on_hover_text(if over { tr("Open its chat") } else if here { tr("You're in this channel") } else { tr("Join voice") });
            if resp.clicked() && over { self.view = View::Server(sid, ch.id); self.dirty = true; }
            else if resp.clicked() {
                self.view = View::Server(sid, ch.id);
                if !here && node.may_post(sid, ch.id) { if let Err(e) = node.join_voice(sid, ch.id) { self.toast(e.to_string()); } }
                self.dirty = true;
            }
            self.channel_menu(&resp, node, s, ch);
            for id in node.voice_participants(sid, ch.id) {
                let name = s.members.iter().find(|(m, _)| m.id == id).map(|(m, _)| m.name.clone()).unwrap_or_else(|| if id == node.my_id() { self.my_name.clone() } else { "?".into() });
                let speaking = self.speaking(node, id);
                ui.horizontal(|ui| {
                    ui.add_space(26.0);
                    let r = self.face_plain(ui, node, id, &name, 20.0, None, SIDEBAR);
                    if speaking { ui.painter().circle_stroke(r.rect.center(), 11.5, egui::Stroke::new(2.0_f32, GREEN)); }
                    let lr = ui.add(egui::Label::new(egui::RichText::new(&name).small().color(if speaking { BRIGHT } else { MUTED })).sense(Sense::click()));
                    let r = r.union(lr);
                    if r.clicked() { self.open_profile(id, r.rect.right_top()); }
                    if id != node.my_id() { r.context_menu(|ui| { self.volume_menu(ui, id, &name); self.member_mod_menu(ui, node, s, id); }); }
                });
            }
            return;
        }
        let ch_mentions = if mentions.is_empty() { 0 } else { node.server_messages(sid, ch.id).iter().filter(|m| mentions.contains(&m.id)).count() };
        // (Phones: nothing shows as selected on the list screen.)
        let sel = (ch.id == cur || matches!(self.view, View::Server(vs, vc) if vs == sid && node.thread_starter(sid, vc).map_or(false, |m| m.channel == ch.id))) && !crate::phone(ui.ctx());
        if sel { ui.painter().rect_filled(rect, 4.0, ACTIVE); } else if resp.hovered() { ui.painter().rect_filled(rect, 4.0, HOVER); }
        let bright = sel || (unread > 0 && !s.muted) || ch_mentions > 0;
        if bright && !sel { ui.painter().rect_filled(egui::Rect::from_center_size(rect.left_center() - Vec2::new(10.0, 0.0), Vec2::new(4.0, 8.0)), 2.0, BRIGHT); }
        // 📢 = only some people post here (announcements); 💬 = threads; # = everyone talks.
        let limited = !node.may_post(sid, ch.id) || s.layout.post_roles.iter().any(|(c, r)| *c == ch.id && !r.is_empty());
        let label = match ch.name.strip_prefix(reaper_core::server::THREAD_PREFIX) { Some(n) => format!("💬 {n}"), None if s.is_community || limited => format!("📢 {}", ch.name), None => format!("#  {}", ch.name) };
        ui.painter().text(rect.left_center() + Vec2::new(8.0, 0.0), egui::Align2::LEFT_CENTER, label, font, if bright { BRIGHT } else { MUTED });
        if ch_mentions > 0 { widgets::badge_at(ui.painter(), rect.right_center() - Vec2::new(16.0, 0.0), ch_mentions, SIDEBAR); }
        if resp.clicked() { self.view = View::Server(sid, ch.id); self.dirty = true; }
        self.channel_menu(&resp, node, s, ch);
    }

    /// Right-click a channel (people who may manage channels): rename, move, who may post, delete.
    fn channel_menu(&mut self, resp: &egui::Response, node: &Node, s: &ServerView, ch: &Channel) {
        let (sid, cid) = (s.id, ch.id);
        // Pin / unpin (anyone: it's only on my home screen).
        let pinned = node.is_pinned(sid, cid);
        let pin_item = |ui: &mut egui::Ui| {
            if ui.button(if pinned { format!("📌 {}", tr("Unpin")) } else { format!("📌 {}", tr("Pin to home screen")) }).clicked() {
                if pinned { node.unpin(sid, cid); } else { node.pin(sid, cid, None, &ch.name); }
                ui.close_menu();
            }
        };
        // Host servers gate every management action behind "Manage channels". Anarchy has no perms:
        // instead, the person who MADE a channel may rename or delete it (and nobody else).
        let can = s.my_perms & perm::MANAGE_CHANNELS != 0;
        let mine = s.anarchy.is_some() && node.channel_creator(sid, cid) == Some(node.my_id());
        if !can && !mine { resp.context_menu(|ui| pin_item(ui)); return; }
        resp.context_menu(|ui| {
            pin_item(ui);
            ui.separator();
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.cat_name).hint_text(&ch.name).desired_width(140.0));
                if ui.button(tr("Rename")).clicked() && !self.cat_name.trim().is_empty() {
                    let prefix = if reaper_core::server::is_voice_channel(&ch.name) { reaper_core::server::VOICE_PREFIX } else if reaper_core::server::is_thread_channel(&ch.name) { reaper_core::server::THREAD_PREFIX } else { "" };
                    if let Err(e) = node.rename_channel(sid, cid, &format!("{prefix}{}", self.cat_name.trim())) { self.toast(e.to_string()); }
                    self.cat_name.clear(); ui.close_menu();
                }
            });
            if s.owner == node.my_id() && s.anarchy.is_none() && !s.is_community && !s.is_group && !reaper_core::server::is_thread_channel(&ch.name) && !reaper_core::server::is_repo_channel(&ch.name) && ui.button(format!("📥 {}", tr("Import from Discord…"))).clicked() { self.open_discord(Some(sid), Some(cid)); ui.close_menu(); }
            if can {
            ui.menu_button(tr("Move to category"), |ui| {
                if ui.button(tr("(no category)")).clicked() { let _ = node.edit_layout(sid, |l| for c in l.categories.iter_mut() { c.channels.retain(|x| *x != cid); }); ui.close_menu(); }
                for cat in &s.layout.categories {
                    let k = cat.id;
                    if ui.button(&cat.name).clicked() { let _ = node.edit_layout(sid, |l| { for c in l.categories.iter_mut() { c.channels.retain(|x| *x != cid); } if let Some(c) = l.categories.iter_mut().find(|c| c.id == k) { c.channels.push(cid); } }); ui.close_menu(); }
                }
            });
            if !s.layout.roles.is_empty() && s.my_perms & perm::MANAGE_ROLES != 0 {
                ui.menu_button(tr("Who can post here"), |ui| {
                    let cur: Vec<RoleId> = s.layout.post_roles.iter().find(|(c, _)| *c == cid).map(|x| x.1.clone()).unwrap_or_default();
                    ui.label(egui::RichText::new(if cur.is_empty() { tr("Everyone (who may post in this kind of channel)") } else { tr("Only the ticked roles (and admins)") }).small().color(DIM));
                    for r in &s.layout.roles {
                        let mut on = cur.contains(&r.id);
                        if ui.checkbox(&mut on, &r.name).changed() {
                            let rid = r.id;
                            if let Err(e) = node.edit_layout(sid, |l| {
                                let e = match l.post_roles.iter_mut().find(|(c, _)| *c == cid) { Some(e) => e, None => { l.post_roles.push((cid, vec![])); l.post_roles.last_mut().unwrap() } };
                                if on { e.1.push(rid); } else { e.1.retain(|x| *x != rid); }
                                l.post_roles.retain(|(_, r)| !r.is_empty());
                            }) { self.toast(e.to_string()); }
                        }
                    }
                });
            }
            // Reorder in the list (host). A channel inside a category moves within it; a loose
            // channel moves among the loose channels of the same kind (the owner's, or the managers').
            let in_cat = s.layout.categories.iter().find(|c| c.channels.contains(&cid)).map(|c| c.id);
            let layout_ids: Vec<ChannelId> = s.layout.channels.iter().map(|c| c.id).collect();
            let owner = s.owner == node.my_id();
            let catted: std::collections::HashSet<ChannelId> = s.layout.categories.iter().flat_map(|c| c.channels.iter().copied()).collect();
            let ord: Vec<ChannelId> = if let Some(kid) = in_cat {
                s.layout.categories.iter().find(|c| c.id == kid).map(|c| c.channels.clone()).unwrap_or_default()
            } else if layout_ids.contains(&cid) {
                layout_ids.clone()
            } else if owner {
                s.channels.iter().map(|c| c.0.id).filter(|id| !catted.contains(id) && !layout_ids.contains(id)).collect()
            } else { Vec::new() };
            if let Some(pos) = ord.iter().position(|x| *x == cid) {
                let do_swap = |to: usize, app: &mut Self| {
                    let other = ord[to];
                    let r = if let Some(kid) = in_cat {
                        node.edit_layout(sid, |l| if let Some(c) = l.categories.iter_mut().find(|c| c.id == kid) {
                            if let (Some(a), Some(b)) = (c.channels.iter().position(|x| *x == cid), c.channels.iter().position(|x| *x == other)) { c.channels.swap(a, b); }
                        })
                    } else if layout_ids.contains(&cid) {
                        node.edit_layout(sid, |l| if let (Some(a), Some(b)) = (l.channels.iter().position(|x| x.id == cid), l.channels.iter().position(|x| x.id == other)) { l.channels.swap(a, b); })
                    } else {
                        node.edit_server(sid, |m| if let (Some(a), Some(b)) = (m.channels.iter().position(|x| x.id == cid), m.channels.iter().position(|x| x.id == other)) { m.channels.swap(a, b); })
                    };
                    if let Err(e) = r { app.toast(e.to_string()); }
                };
                if pos > 0 && ui.button(format!("⬆ {}", tr("Move up"))).clicked() { do_swap(pos - 1, self); ui.close_menu(); }
                if pos + 1 < ord.len() && ui.button(format!("⬇ {}", tr("Move down"))).clicked() { do_swap(pos + 1, self); ui.close_menu(); }
            }
            } // end host-only (Move to category / Who can post / reorder)
            if s.channels.len() > 1 && ui.button(egui::RichText::new(tr("Delete channel (and its messages)")).color(DND)).clicked() {
                if let Err(e) = node.delete_channel(sid, cid) { self.toast(e.to_string()); }
                ui.close_menu();
            }
        });
    }

    pub fn new_channel_modal(&mut self, ctx: &egui::Context, node: &Node, sid: ServerId, cat: Option<[u8; 8]>) {
        let mut open = true;
        egui::Window::new(tr("Create channel")).open(&mut open).collapsible(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.add(egui::TextEdit::singleline(&mut self.new_channel).hint_text(tr("new-channel")).desired_width(260.0));
            ui.horizontal(|ui| {
                if ui.radio(!self.new_channel_voice && !self.new_channel_thread && !self.new_channel_repo, tr("Text")).clicked() { self.new_channel_voice = false; self.new_channel_thread = false; self.new_channel_repo = false; }
                if ui.radio(self.new_channel_voice, tr("Voice")).clicked() { self.new_channel_voice = true; self.new_channel_thread = false; self.new_channel_repo = false; }
                if ui.radio(self.new_channel_thread, tr("Threads")).on_hover_text(tr("Everyone can start threads here; each thread only connects the people who have it open.")).clicked() { self.new_channel_thread = true; self.new_channel_voice = false; self.new_channel_repo = false; }
                if ui.radio(self.new_channel_repo, tr("Repository")).on_hover_text(tr("A git repository with no host: everyone who follows it keeps a copy, and pushes spread member to member over Tor.")).clicked() { self.new_channel_repo = true; self.new_channel_voice = false; self.new_channel_thread = false; }
            });
            if ui.add_enabled(!self.new_channel.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Create channel")).color(Color32::WHITE)).fill(accent())).clicked() {
                let name = if self.new_channel_voice { format!("{}{}", reaper_core::server::VOICE_PREFIX, self.new_channel.trim()) } else if self.new_channel_thread { format!("{}{}", reaper_core::server::THREAD_PREFIX, self.new_channel.trim()) } else if self.new_channel_repo { format!("{}{}", reaper_core::server::REPO_PREFIX, self.new_channel.trim()) } else { self.new_channel.trim().to_string() };
                match node.create_channel(sid, &name, cat) {
                    Ok(ch) => { self.new_channel.clear(); self.new_channel_voice = false; self.new_channel_thread = false; self.new_channel_repo = false; self.modal = Modal::None; if !name.starts_with(reaper_core::server::VOICE_PREFIX) { self.view = View::Server(sid, ch); } self.dirty = true; }
                    Err(e) => self.toast(e.to_string()),
                }
            }
        });
        if !open { self.modal = Modal::None; }
    }
    pub fn new_category_modal(&mut self, ctx: &egui::Context, node: &Node, sid: ServerId) {
        let mut open = true;
        egui::Window::new(tr("Create category")).open(&mut open).collapsible(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.add(egui::TextEdit::singleline(&mut self.cat_name).hint_text(tr("Main channels")).desired_width(260.0));
            if ui.add_enabled(!self.cat_name.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Create category")).color(Color32::WHITE)).fill(accent())).clicked() {
                let name: String = self.cat_name.trim().chars().take(48).collect();
                match node.create_category(sid, &name) {
                    Ok(_) => { self.cat_name.clear(); self.modal = Modal::None; }
                    Err(e) => self.toast(e.to_string()),
                }
            }
        });
        if !open { self.modal = Modal::None; }
    }

    // ---------------- roles ----------------
    /// The roles tab of server settings.
    pub fn roles_tab(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView) {
        let sid = s.id;
        let me = node.my_id();
        let can = s.my_perms & perm::MANAGE_ROLES != 0;
        let my_top = if me == s.owner { None } else { Some(s.layout.top_rank(&me)) };
        ui.label(egui::RichText::new(tr("Roles are ranked: higher roles come first. You can only edit and give roles below your own.")).small().color(DIM));
        ui.add_space(4.0);
        let roles = s.layout.roles.clone();
        for (i, r) in roles.iter().enumerate() {
            let editable = can && my_top.map_or(true, |t| i > t);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 6.0, Color32::from_rgb(r.color[0], r.color[1], r.color[2]));
                let count = s.layout.assigned.iter().filter(|(_, rs)| rs.contains(&r.id)).count();
                let sel = self.role_edit.as_ref().map_or(false, |e| e.id == r.id);
                if ui.selectable_label(sel, format!("{}  ({count})", r.name)).clicked() && editable { self.role_edit = Some(r.clone()); }
                if editable {
                    let rid = r.id;
                    if i > my_top.map_or(0, |t| t + 1) && ui.small_button("⬆").on_hover_text(tr("Rank higher")).clicked() { let _ = node.edit_layout(sid, |l| if let Some(i) = l.roles.iter().position(|x| x.id == rid) { l.roles.swap(i, i - 1); }); }
                    if i + 1 < roles.len() && ui.small_button("⬇").on_hover_text(tr("Rank lower")).clicked() { let _ = node.edit_layout(sid, |l| if let Some(i) = l.roles.iter().position(|x| x.id == rid) { l.roles.swap(i, i + 1); }); }
                    if ui.small_button("🗑").on_hover_text(tr("Delete role")).clicked() {
                        if let Err(e) = node.edit_layout(sid, |l| { l.roles.retain(|x| x.id != rid); for a in l.assigned.iter_mut() { a.1.retain(|x| *x != rid); } l.assigned.retain(|a| !a.1.is_empty()); for p in l.post_roles.iter_mut() { p.1.retain(|x| *x != rid); } l.post_roles.retain(|p| !p.1.is_empty()); }) { self.toast(e.to_string()); }
                        if sel { self.role_edit = None; }
                    }
                } else { ui.label(egui::RichText::new("🔒").small()).on_hover_text(tr("Ranked at or above your own role")); }
            });
        }
        if can && ui.button(format!("➕ {}", tr("New role"))).clicked() {
            let r = Role { id: rand8(), name: tr("new role").to_string(), color: [0x99, 0xaa, 0xb5], perms: 0 };
            match node.edit_layout(sid, |l| l.roles.push(r.clone())) { Ok(()) => self.role_edit = Some(r), Err(e) => self.toast(e.to_string()) }
        }
        let Some(mut r) = self.role_edit.clone() else { return };
        if !roles.iter().any(|x| x.id == r.id) { self.role_edit = None; return; }
        ui.separator();
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut r.name).desired_width(200.0));
            ui.color_edit_button_srgb(&mut r.color);
        });
        let mine = s.my_perms;
        for (bit, label) in perm::LIST {
            let mut on = r.perms & bit != 0;
            // Nobody hands out what they don't have themselves.
            if ui.add_enabled(mine & bit != 0, egui::Checkbox::new(&mut on, tr(label))).changed() { if on { r.perms |= bit; } else { r.perms &= !bit; } }
        }
        self.role_edit = Some(r.clone());
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new(egui::RichText::new(tr("Save role")).color(Color32::WHITE)).fill(accent())).clicked() {
                let name: String = r.name.trim().chars().take(48).collect();
                if name.is_empty() { self.toast(tr("Give the role a name").to_string()); return; }
                let r2 = Role { name, ..r.clone() };
                match node.edit_layout(sid, |l| if let Some(x) = l.roles.iter_mut().find(|x| x.id == r2.id) { *x = r2.clone(); }) { Ok(()) => self.srv_msg = tr("Saved.").into(), Err(e) => self.toast(e.to_string()) }
            }
            if ui.button(tr("Close")).clicked() { self.role_edit = None; }
        });
    }

    /// Right-click a member: tick their roles (if I may manage roles).
    pub fn member_roles_menu(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView, who: PublicId) {
        if s.my_perms & perm::MANAGE_ROLES == 0 || s.layout.roles.is_empty() || who == s.owner { return; }
        let me = node.my_id();
        let my_top = if me == s.owner { None } else { Some(s.layout.top_rank(&me)) };
        ui.menu_button(tr("Roles"), |ui| {
            let theirs = s.layout.roles_of(&who);
            for (i, r) in s.layout.roles.iter().enumerate() {
                let mut on = theirs.contains(&r.id);
                let allowed = my_top.map_or(true, |t| i > t);
                if ui.add_enabled(allowed, egui::Checkbox::new(&mut on, &r.name)).changed() {
                    let rid = r.id;
                    if let Err(e) = node.edit_layout(s.id, |l| {
                        let e = match l.assigned.iter_mut().find(|(m, _)| *m == who) { Some(e) => e, None => { l.assigned.push((who, vec![])); l.assigned.last_mut().unwrap() } };
                        if on { e.1.push(rid); } else { e.1.retain(|x| *x != rid); }
                        l.assigned.retain(|(_, r)| !r.is_empty());
                    }) { self.toast(e.to_string()); }
                }
            }
        });
    }

    // ---------------- files in servers ----------------
    pub fn pick_server_file(&mut self, _node: &Node, sid: ServerId, ch: ChannelId) {
        let Some(files) = crate::platform::FileDialog::new().set_title(tr("Attach files")).pick_files() else { return };
        for p in files {
            // Images/GIFs queue in the composer tray (send up to 5 together with a message); any other
            // file keeps the single-file dialog.
            if is_image_file(&p) && self.srv_tray.len() < reaper_core::server::SERVER_CLOUD_ATTS {
                self.srv_tray.push(p);
            } else {
                self.srv_file = Some((sid, ch, p));
                self.srv_file_cloud = true;
                self.modal = Modal::PostFile;
            }
        }
    }
    pub fn post_file_modal(&mut self, ctx: &egui::Context, node: &Node) {
        let Some((sid, ch, path)) = self.srv_file.clone() else { self.modal = Modal::None; return };
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let slot = node.server_cloud_slot(sid, ch, &path); // Some((used, max)) if this image/GIF can go in my cloud
        let can_cloud = matches!(slot, Some((u, m)) if u < m);
        let mut open = true;
        egui::Window::new(tr("Post a file")).open(&mut open).collapsible(false).default_width(420.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.label(egui::RichText::new(format!("📎 {}  ({})", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), fmt_size(size))).strong());
            ui.add(egui::TextEdit::singleline(&mut self.srv_caption).hint_text(tr("Add a message (optional)")).desired_width(f32::INFINITY));
            match slot {
                Some((used, max)) if used < max => {
                    ui.checkbox(&mut self.srv_file_cloud, tr("Store this in your server's cloud storage"));
                    ui.label(egui::RichText::new(if self.srv_file_cloud {
                        format!("{} — {}/{} {}. {}", tr("Goes in your cloud"), used, max, tr("cloud slots used"), tr("Members get it from your cloud without connecting to you, even while you're offline."))
                    } else {
                        tr("Stays on this device. Members download it from you over Tor while you're online (your upload limit applies).").to_string()
                    }).small().color(DIM));
                }
                Some((used, max)) => {
                    ui.label(egui::RichText::new(format!("{} ({}/{}). {}", tr("Your server's cloud storage is full"), used, max, tr("This stays on your device and members download it from you over Tor while you're online."))).small().color(DIM));
                }
                None => {
                    ui.label(egui::RichText::new(tr("The file stays on this device. People who want it download it from you over Tor while you're online (your upload limit applies).")).small().color(DIM));
                }
            }
            if ui.add(egui::Button::new(egui::RichText::new(tr("Post")).color(Color32::WHITE)).fill(accent())).clicked() {
                let cloud = can_cloud && self.srv_file_cloud;
                let (n, flash, caption) = (node.clone(), self.flash.clone(), std::mem::take(&mut self.srv_caption));
                let p = path.clone();
                self.rt.spawn(async move { match n.post_server_file(sid, ch, &p, &caption, cloud).await {
                    Err(e) => *flash.lock().unwrap() = format!("{}: {e}", p.display()),
                    Ok(true) => *flash.lock().unwrap() = tr("Posted — uploading it to your server's cloud…").to_string(),
                    Ok(false) => {}
                } });
                self.srv_file = None; self.modal = Modal::None;
            }
        });
        if !open { self.srv_file = None; self.modal = Modal::None; }
    }

    /// A server message's body: its text, then a card per attached file.
    pub fn server_body(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, author: PublicId, key: [u8; 16], body: &str, theirs: bool) {
        if let Some(card) = reaper_core::server::InviteCard::find(body) { return self.invite_card_ui(ui, node, &card, Some(author)); }
        let (text, atts) = ServerAtt::split(body);
        if atts.is_empty() { return self.message_body(ui, key, body, theirs); }
        if !text.trim().is_empty() { self.message_body(ui, key, &text, theirs); }
        for a in atts { self.server_att_card(ui, node, sid, author, &a); }
    }
    /// On-demand: an auto-fetched channel file is ephemeral, tied to the channel on screen, so it's
    /// swept a few minutes after the user leaves it. Explicit "Download" fetches are never tagged.
    fn tag_ephemeral_here(&self, node: &Node, att: [u8; 16]) {
        if !node.on_demand() { return; }
        if let View::Server(s, c) = self.view { node.note_ephemeral(att, Node::server_conv_key(s, c)); }
    }
    fn server_att_card(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, author: PublicId, a: &ServerAtt) {
        let ctx = ui.ctx().clone();
        let path = node.server_att_path(&a.id);
        // From Discord, never saved by anyone, and its link has ended: there's nothing to ask for.
        if path.is_none() && node.history_file(&a.id).map_or(false, |f| f.hash.is_none() && !f.link_alive(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()))) {
            ui.add(egui::Label::new(egui::RichText::new(format!("📄 {} · {}", a.name, tr("not saved before its Discord link ended"))).small().color(DIM)));
            return;
        }
        let image = a.mime.starts_with("image/");
        // Small images come down by themselves (from the cloud, or the poster while online).
        // (Not the host's images in a community's normal channels: those come with the cloud bulletin.)
        let me = node.my_id();
        let _ = me;
        // Posted straight into the poster's cloud (the host's "store in cloud" choice, up to 5
        // images/GIFs): everyone, the poster included, fetches it from there even while they're offline.
        let in_cloud = a.cloud_ready().is_some();
        // Still uploading to the poster's cloud: wait for it (the post updates itself), never dial them.
        let uploading = a.cloud_pending();
        // A community host's small image rides the host's cloud bulletin for free: give the bulletin a
        // few seconds to deliver it before fetching it ourselves (cloud/P2P). Everything else (cloud
        // files, and any file on a peer's device) we fetch straight away.
        let bulletin_candidate = a.cloud.is_none() && author != node.my_id() && self.server(sid).map_or(false, |s| s.is_community && s.owner == author) && image && a.size <= reaper_core::server::BULLETIN_IMAGE_MAX;
        let grace = bulletin_candidate && self.att_seen.entry(a.id).or_insert_with(std::time::Instant::now).elapsed() < std::time::Duration::from_secs(6);
        let from_bulletin = bulletin_candidate && grace;
        // Auto-download anything (any type) that's under the user's per-type auto-download limit, the
        // moment its channel is on screen - no 20 s wait, and not images-only any more.
        if path.is_none() && !grace && !uploading && node.auto_download_ok(&a.mime, a.size) && !node.is_downloading(&a.id) && self.auto_fetched.insert(a.id) {
            node.download_server_att(sid, author, a.clone());
            self.tag_ephemeral_here(node, a.id);
        }
        if path.is_none() && image && !from_bulletin && !uploading && a.size <= 8 * 1024 * 1024 && !node.is_downloading(&a.id) && self.auto_fetched.insert(a.id) { node.download_server_att(sid, author, a.clone()); self.tag_ephemeral_here(node, a.id); }
        // The post arrived before its cloud copy was ready, so the first try went P2P and failed (the
        // poster's device unreachable). Now the cloud locator is here: try once more, from the cloud,
        // by itself - the old P2P error otherwise stayed on screen next to "in the poster's cloud".
        if in_cloud && path.is_none() && node.server_att_error(&a.id).is_some() && !node.is_downloading(&a.id) && self.auto_fetched_cloud.insert(a.id) {
            node.download_server_att(sid, author, a.clone());
            self.tag_ephemeral_here(node, a.id);
        }
        if let (true, Some(p)) = (image, path.as_ref()) {
            if let Some(img) = self.images.get(&ctx, p) {
                let max_w = ui.available_width().min(400.0);
                let tex = img.texture(&ctx, self.settings.gif_autoplay != reaper_core::settings::GifAutoplay::Never);
                let sz = tex.size_vec2();
                let k = (max_w / sz.x).min(300.0 / sz.y).min(1.0);
                let r = ui.add(egui::Image::new((tex.id(), sz * k)).rounding(6.0).sense(Sense::click())).on_hover_text(&a.name);
                if r.clicked() { self.modal = Modal::Image(p.clone()); }
                return;
            }
        }
        // Video / audio once it's here: plays in the built-in web view.
        if let (Some((_, audio)), Some(p)) = (crate::embed::media_mime(&a.name), path.as_ref()) {
            let sub = format!("{} · {}", a.name, fmt_size(a.size));
            self.video_embed_card(ui, crate::FsKey::File(a.id), "", &sub, crate::embed::Content::File { path: p.clone(), audio }, None, None);
            return;
        }
        egui::Frame::none().fill(ACTIVE).rounding(6.0).inner_margin(egui::Margin::symmetric(10.0, 8.0)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("📄").size(22.0));
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(&a.name).strong().color(BRIGHT));
                    if let Some(err) = node.server_att_error(&a.id).filter(|_| path.is_none() && !uploading) { ui.label(egui::RichText::new(format!("{}: {err}", tr("Download failed"))).small().color(DND)); }
                    ui.label(egui::RichText::new(format!("{} · {}", fmt_size(a.size), if from_bulletin { tr("arrives with the server's cloud update") } else if uploading { tr("uploading to the poster's cloud…") } else if in_cloud { tr("in the poster's cloud") } else if reaper_core::history::discord_person(&author).is_some() { tr("from Discord") } else { tr("on the poster's device") })).small().color(DIM));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(p) = &path {
                        if ui.button(tr("Open")).clicked() { crate::ui_chat::open_path(p); }
                        if ui.button(tr("Show in folder")).clicked() { crate::ui_chat::show_in_folder(p); }
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        self.extract_button(ui, p);
                    } else if let Some((got, total)) = node.file_progress(&a.id) {
                        ui.add(egui::ProgressBar::new(got as f32 / total.max(1) as f32).desired_width(120.0).show_percentage());
                    } else if node.is_downloading(&a.id) || uploading { ui.spinner(); }
                    else if ui.button(if node.server_att_error(&a.id).is_some() { tr("Retry") } else { tr("Download") }).clicked() { node.download_server_att(sid, author, a.clone()); }
                });
            });
        });
    }
}

/// What the user picked in a message's menu.
#[derive(Clone, Copy, PartialEq)]
pub enum MsgAction { Reply, Edit, Copy, Delete }
/// A message's menu (right-click, or the ••• button).
pub fn msg_menu(ui: &mut egui::Ui, can_reply: bool, can_edit: bool, can_delete: bool, count: usize, delete_label: &str) -> Option<MsgAction> {
    let mut act = None;
    if can_reply && ui.button(format!("↩ {}", tr("Reply"))).clicked() { act = Some(MsgAction::Reply); }
    if can_edit && count == 1 && ui.button(format!("✏ {}", tr("Edit"))).clicked() { act = Some(MsgAction::Edit); }
    if ui.button(format!("📋 {}", tr("Copy text"))).clicked() { act = Some(MsgAction::Copy); }
    let _ = count;
    if can_delete && ui.button(egui::RichText::new(format!("🗑 {delete_label}")).color(DND)).clicked() { act = Some(MsgAction::Delete); }
    if act.is_some() { ui.close_menu(); }
    act
}
/// The ••• button on the right of a hovered message, with the same menu.
pub fn more_button(ui: &mut egui::Ui, row: &egui::Response, id: egui::Id, can_reply: bool, can_edit: bool, can_delete: bool, count: usize, delete_label: &str) -> Option<MsgAction> {
    // Right-click anywhere on the message, text included (labels swallow right-clicks): open the
    // menu next frame (this frame's click would close it again straight away).
    let flag = id.with("open-next");
    if ui.ctx().data_mut(|d| d.remove_temp::<bool>(flag)).unwrap_or(false) && !ui.input(|i| i.pointer.any_click()) { ui.memory_mut(|m| m.open_popup(id)); }
    else if ui.input(|i| i.pointer.secondary_clicked()) && ui.rect_contains_pointer(row.rect) { ui.ctx().data_mut(|d| d.insert_temp(flag, true)); }
    let open = ui.memory(|m| m.is_popup_open(id));
    // Phones have no hover: always show the ••• so messages can be acted on by tapping it.
    if !open && !ui.rect_contains_pointer(row.rect) && !crate::phone(ui.ctx()) { return None; }
    let r = egui::Rect::from_min_size(egui::pos2(row.rect.right() - 40.0, row.rect.top() + 2.0), Vec2::new(34.0, 22.0));
    // A child area on top of the row: it takes no space (`ui.put` would move the layout and pull
    // the next message up over this one).
    let mut over = ui.child_ui(r, egui::Layout::left_to_right(egui::Align::Center));
    let b = over.add(egui::Button::new(egui::RichText::new("•••").strong()).fill(SIDEBAR).rounding(6.0)).on_hover_text(tr("More"));
    if b.clicked() { ui.memory_mut(|m| m.toggle_popup(id)); }
    let mut act = None;
    egui::popup::popup_below_widget(ui, id, &b, |ui| { ui.set_min_width(170.0); act = msg_menu(ui, can_reply, can_edit, can_delete, count, delete_label); });
    if act.is_some() { ui.memory_mut(|m| m.close_popup()); }
    act
}
/// Underline a name while the pointer is over it.
pub fn underline_on_hover(ui: &egui::Ui, r: &egui::Response, color: Color32) {
    if r.hovered() { ui.painter().hline(r.rect.x_range(), r.rect.bottom() - 1.0, egui::Stroke::new(1.0_f32, color)); ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
}
/// "↩ name: text" above a reply (click to jump to it).
pub fn quote_line(ui: &mut egui::Ui, name: &str, text: &str) -> egui::Response {
    let snippet: String = text.lines().next().unwrap_or("").chars().take(90).collect();
    ui.add(egui::Label::new(egui::RichText::new(format!("↩ {name}: {snippet}")).small().color(MUTED)).sense(Sense::click())).on_hover_text(tr("Jump to the message"))
}

impl App {
    /// Pick a screenshot/photo of a QR code and use it: a friend code goes into the friend box,
    /// a server invite (QR or string) joins the server.
    pub fn read_qr_image(&mut self, node: &Node) {
        let Some(Some(p)) = crate::platform::start_pick(crate::platform::PickKind::Image, &tr("Choose a QR code image")) else { return };
        self.use_qr_image(node, &p);
    }
    /// A picture with a QR code in it (screenshot, photo): friend code, server invite...
    pub fn use_qr_image(&mut self, node: &Node, p: &std::path::Path) {
        let text = match crate::qr::read(p) { Ok(t) => t, Err(e) => { self.toast(e); return; } };
        if reaper_core::server::QrInvite::is(&text) {
            self.toast(tr("Joining the server… (reading its bulletin over Tor)").to_string());
            let (n, slot, ctx) = (node.clone(), self.qr_join.clone(), self.ctx.clone());
            self.rt.spawn(async move { let r = n.import_server_qr(&text).await.map_err(|e| e.to_string()); *slot.lock().unwrap() = Some(r); ctx.request_repaint(); });
        } else if text.starts_with("anarchia-srv1") || text.starts_with("reaper-srv1") {
            self.srv_import = text;
            self.modal = Modal::AddServer;
            self.toast(tr("Server invite read: press Join (add its passphrase if it has one).").to_string());
        } else {
            self.paste = text;
            self.view = View::Friends;
            self.toast(tr("Friend code read: press Send Friend Request.").to_string());
        }
    }
    /// A server joined from a QR invite (in the background) finished.
    pub fn poll_qr_join(&mut self, node: &Node) {
        let done = self.qr_join.lock().unwrap().take();
        match done {
            Some(Ok(id)) => { self.toast(tr("Joined.").to_string()); let ch = node.servers().into_iter().find(|s| s.id == id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default(); self.view = View::Server(id, ch); self.dirty = true; self.open_server_profile(node, id); }
            Some(Err(e)) => self.toast(e),
            None => {}
        }
    }
    /// Save a QR code as a PNG.
    pub fn save_qr(&mut self, text: &str, name: &str) {
        let Some(m) = reaper_core::friend::Invite::qr_matrix(text) else { self.toast(tr("Too long for a QR code").to_string()); return };
        // Phones: no save dialog; the picture goes to Downloads.
        if cfg!(target_os = "android") {
            let tmp = crate::data_dir().join(format!("{name}.png"));
            let r = crate::qr::save_png(&m, &tmp).and_then(|_| std::fs::read(&tmp).map_err(|e| e.to_string()))
                .and_then(|b| crate::platform::save_file_as(&format!("{name}.png"), &b, "PNG", "png"));
            let _ = std::fs::remove_file(&tmp);
            match r { Ok(Some(w)) => self.toast(trf("Saved {file}", &[("file", &w)])), Ok(None) => {}, Err(e) => self.toast(e) }
            return;
        }
        if let Some(p) = crate::platform::FileDialog::new().set_file_name(format!("{name}.png")).add_filter("PNG", &["png"]).save_file() {
            match crate::qr::save_png(&m, &p) { Ok(()) => self.toast(trf("Saved {file}", &[("file", &p.display().to_string())])), Err(e) => self.toast(e) }
        }
    }

    /// An invite card message for server `sid` (name, small icon, member count, the QR invite).
    pub fn invite_card_text(&self, node: &Node, sid: ServerId) -> Option<String> {
        let s = self.server(sid)?;
        // A small icon so the card fits in a message.
        let icon = s.icon.as_ref().and_then(|b| image::load_from_memory(b).ok()).and_then(|i| {
            let mut out = std::io::Cursor::new(Vec::new());
            i.resize(48, 48, image::imageops::FilterType::Triangle).write_to(&mut out, image::ImageFormat::Png).ok().map(|_| out.into_inner())
        });
        let name = s.name.trim_start_matches(reaper_core::server::COMMUNITY_PREFIX).trim_start_matches(reaper_core::server::GROUP_PREFIX).to_string();
        // A cloud server gives a small QR code; a peer-to-peer one (anarchy, no cloud) embeds a
        // compact history-less server string so it still shows a proper Join card.
        let (code, file) = match node.export_server_qr(sid) {
            Some(code) => (code, None),
            None => (String::new(), Some(node.export_server_string(sid, None, false)?)),
        };
        Some(reaper_core::server::InviteCard { name, icon, members: s.members.len() as u32, code, file }.encode())
    }
    /// A Discord-style invite card with a Join button (or Open, if I'm in it already).
    pub fn invite_card_ui(&mut self, ui: &mut egui::Ui, node: &Node, card: &reaper_core::server::InviteCard, from: Option<PublicId>) {
        let from = from.filter(|f| *f != node.my_id());
        let sid = card.server();
        let joined = sid.and_then(|id| self.servers.iter().find(|s| s.id == id).map(|s| s.id));
        let ctx = ui.ctx().clone();
        egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(10.0).show(ui, |ui| {
            ui.set_width(ui.available_width().min(380.0));
            ui.label(egui::RichText::new(tr("YOU'VE BEEN INVITED TO JOIN A SERVER")).small().strong().color(MUTED));
            ui.horizontal(|ui| {
                let tex = card.icon.as_ref().and_then(|b| sid.and_then(|id| self.server_tex(&ctx, &id, b)));
                widgets::server_icon(ui, tex.as_ref(), &card.name, 44.0, false);
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(&card.name).strong().size(16.0).color(BRIGHT));
                    ui.label(egui::RichText::new(trf("{n} members", &[("n", &card.members.to_string())])).small().color(MUTED));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    match joined {
                        Some(id) => { if ui.button(tr("Open")).clicked() { let ch = self.server(id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default(); self.view = View::Server(id, ch); self.dirty = true; } }
                        None => {
                            if ui.add(egui::Button::new(egui::RichText::new(tr("Join")).color(Color32::WHITE)).fill(GREEN)).clicked() {
                                if let Some(file) = card.file.clone() {
                                    // Peer-to-peer server (anarchy, no cloud): join straight from the
                                    // server string embedded in the card — no bulletin to read.
                                    let _g = self.rt.enter();
                                    match node.import_server_string(&file, None) {
                                        Ok(id) => {
                                            if let Some(f) = from { node.hello_friend_in(id, f); }
                                            let ch = node.servers().into_iter().find(|s| s.id == id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default();
                                            self.view = View::Server(id, ch); self.dirty = true; self.open_server_profile(node, id);
                                        }
                                        Err(e) => self.toast(e.to_string()),
                                    }
                                } else {
                                    self.toast(tr("Joining the server… (reading its bulletin over Tor)").to_string());
                                    let (n, code, slot, c) = (node.clone(), card.code.clone(), self.qr_join.clone(), ctx.clone());
                                    self.rt.spawn(async move { let r = n.import_server_qr_from(&code, from).await.map_err(|e| e.to_string()); *slot.lock().unwrap() = Some(r); c.request_repaint(); });
                                }
                            }
                        }
                    }
                });
            });
        });
    }

    /// "Replying to …" / "Editing" above the message box (Esc cancels).
    pub fn compose_bar(&mut self, ui: &mut egui::Ui) {
        if self.reply_to.is_none() && self.editing.is_none() { return; }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) { self.reply_to = None; if self.editing.take().is_some() { self.input.clear(); } return; }
        ui.horizontal(|ui| {
            let text = match (&self.reply_to, &self.editing) {
                (_, Some(_)) => tr("Editing message · Esc to cancel").to_string(),
                (Some((_, name, _)), None) => trf("Replying to {name}", &[("name", name)]),
                _ => String::new(),
            };
            ui.label(egui::RichText::new(text).small().color(MUTED));
            if ui.small_button("✖").clicked() { self.reply_to = None; if self.editing.take().is_some() { self.input.clear(); } }
        });
    }
}

#[allow(dead_code)]
fn _unused(_: &Layout) -> Option<Color32> { None }
