//! Servers (max 20 members): channel list, channel chat, members, and the create / import / export /
//! settings popups. Also the generic popups (image viewer, share picker, account transfer).
use crate::Fit;
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::{self, badge};
use crate::{App, Modal, View};
use crate::ui_roles::{more_button, quote_line, MsgAction};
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
    pub fn server(&self, id: ServerId) -> Option<ServerView> { self.servers.iter().find(|s| s.id == id).cloned() }
    pub fn is_group(&self, id: ServerId) -> bool { self.servers.iter().any(|s| s.id == id && s.is_group) }

    /// Header of a thread: back to the list, title, and whether I'm connected (max 30 people).
    /// 📌: pin / unpin this channel or thread on my home screen (only for me and my devices).
    pub fn pin_toggle(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: reaper_core::server::ChannelId, thread: Option<[u8; 16]>, label: &str) {
        let pinned = node.is_pinned(sid, ch);
        let tip = if pinned { tr("Unpin from your home screen") } else { tr("Pin to your home screen (only you see it, on all your devices)") };
        if ui.selectable_label(pinned, "📌").on_hover_text(tip).clicked() {
            if pinned { node.unpin(sid, ch); } else { node.pin(sid, ch, thread, label); }
        }
    }
    fn thread_header(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, starter: &reaper_core::server::ServerMsg, live: &reaper_node::ThreadLive) {
        ui.horizontal(|ui| {
            if ui.button(format!("← {}", tr("Threads"))).clicked() { self.view = View::Server(sid, starter.channel); }
            let can_del = starter.author == node.my_id() || self.server(sid).map_or(false, |s| s.my_perms & reaper_core::server::perm::MANAGE_MESSAGES != 0);
            if can_del && ui.small_button("🗑").on_hover_text(tr("Delete this thread (and its replies) for everyone")).clicked() { node.delete_server_message(sid, starter.id); self.view = View::Server(sid, starter.channel); }
            ui.label(egui::RichText::new(format!("💬 {}", starter.body.lines().next().unwrap_or(""))).strong().size(16.0).color(BRIGHT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.selectable_label(self.search_open, "🔍").on_hover_text(tr("Search messages (Ctrl+F)")).clicked() { self.search_open = !self.search_open; }
                let tch = reaper_core::server::thread_channel(&starter.id);
                let title = starter.body.lines().next().unwrap_or("").to_string();
                self.pin_toggle(ui, node, sid, tch, Some(starter.id), &title);
                let max = reaper_core::server::MAX_THREAD_LIVE;
                match live {
                    reaper_node::ThreadLive::Live(n) => { ui.label(egui::RichText::new(trf("● Connected · {n} of {max} here", &[("n", &n.to_string()), ("max", &max.to_string())])).small().color(GREEN)); }
                    reaper_node::ThreadLive::Connecting => { ui.spinner(); ui.label(egui::RichText::new(tr("Connecting to the people in this thread…")).small().color(MUTED)); }
                    reaper_node::ThreadLive::Full => { ui.label(egui::RichText::new(trf("Full ({max}/{max})", &[("max", &max.to_string())])).small().color(IDLE)); }
                    reaper_node::ThreadLive::Closed => {}
                }
            });
        });
        // A call in this thread (communities): up to 5 people, only the people in the thread hear about it.
        let ch = reaper_core::server::thread_channel(&starter.id);
        // Locked out (key-locked and not unlocked, or no access): no call bar.
        if matches!(node.thread_lock(sid, starter.id), reaper_core::server::ThreadLock::Key { .. }) && !node.thread_unlocked(starter.id) { return; }
        if !node.may_post(sid, ch) { return; }
        let in_call = node.voice_channel() == Some((sid, ch));
        let people = node.voice_participants(sid, ch);
        let community = self.server(sid).map_or(false, |s| s.is_community);
        if !community { return; }
        ui.horizontal(|ui| {
            if in_call {
                if ui.add(egui::Button::new(egui::RichText::new(format!("📞 {}", tr("Leave call"))).color(Color32::WHITE)).fill(DND)).clicked() { node.leave_voice(); }
            } else if people.len() < reaper_core::server::MAX_VOICE {
                let label = if people.is_empty() { tr("Start a call").to_string() } else { trf("Join call ({n}/{max})", &[("n", &people.len().to_string()), ("max", &reaper_core::server::MAX_VOICE.to_string())]) };
                if ui.add(egui::Button::new(egui::RichText::new(format!("📞 {label}")).color(Color32::WHITE)).fill(GREEN)).on_hover_text(tr("Voice goes straight to each person in the call over Tor.")).clicked() {
                    if let Err(e) = node.join_voice(sid, ch) { self.toast(e.to_string()); }
                }
            } else { ui.label(egui::RichText::new(trf("Call full ({max}/{max})", &[("max", &reaper_core::server::MAX_VOICE.to_string())])).small().color(IDLE)); }
            let members = self.server(sid).map(|s| s.members).unwrap_or_default();
            for id in &people {
                let name = members.iter().find(|(m, _)| m.id == *id).map(|(m, _)| m.name.clone()).unwrap_or_else(|| if *id == node.my_id() { self.my_name.clone() } else { "?".into() });
                let speaking = self.speaking(node, *id);
                let r = self.face_plain(ui, node, *id, &name, 24.0, None, CHAT);
                if speaking { ui.painter().circle_stroke(r.rect.center(), 13.5, egui::Stroke::new(2.0_f32, GREEN)); }
                r.on_hover_text(&name);
            }
        });
        if in_call { self.group_video(ui, node, sid, ch); }
    }

    /// Camera / screen-share buttons and everyone's video in a voice channel or thread call.
    fn group_video(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: ChannelId) {
        ui.horizontal(|ui| {
            let cam = self.camera.is_some();
            if ui.selectable_label(cam, format!("📷 {}", if cam { tr("Stop camera") } else { tr("Camera") })).clicked() { self.toggle_camera(node); }
            let sharing = self.share.is_some();
            if ui.selectable_label(sharing, format!("🖥 {}", if sharing { tr("Stop sharing") } else { tr("Share screen") })).clicked() { self.toggle_share(node); }
        });
        let ctx = ui.ctx().clone();
        let frames = node.group_frames(sid, ch);
        let members = self.server(sid).map(|s| s.members).unwrap_or_default();
        let mut tiles: Vec<(String, egui::TextureHandle)> = vec![];
        // My own camera, as a preview.
        if let Some(img) = self.camera.as_ref().and_then(|c| c.preview.lock().unwrap().clone()) {
            let t = ctx.load_texture("my-cam", img, egui::TextureOptions::LINEAR);
            tiles.push((tr("You").to_string(), t));
        }
        for (who, track, seq, jpg) in frames {
            let key = (who, track);
            let fresh = self.group_tex.get(&key).map_or(true, |(s, _)| *s != seq);
            if fresh {
                if let Ok(im) = image::load_from_memory(&jpg) {
                    let im = im.to_rgba8();
                    let ci = egui::ColorImage::from_rgba_unmultiplied([im.width() as usize, im.height() as usize], im.as_raw());
                    let t = ctx.load_texture(format!("gv-{}-{track}", crate::hexid(&who)), ci, egui::TextureOptions::LINEAR);
                    self.group_tex.insert(key, (seq, t));
                }
            }
            if let Some((_, t)) = self.group_tex.get(&key) {
                let name = members.iter().find(|(m, _)| m.id == who).map(|(m, _)| m.name.clone()).unwrap_or_else(|| "?".into());
                tiles.push((if track == 2 { format!("🖥 {name}") } else { name }, t.clone()));
            }
        }
        if tiles.is_empty() { return; }
        let w = ((ui.available_width() - 16.0) / 2.0).clamp(160.0, 480.0);
        ui.horizontal_wrapped(|ui| {
            for (name, t) in tiles {
                ui.vertical(|ui| {
                    let sz = t.size_vec2();
                    let k = (w / sz.x).min(1.0);
                    ui.add(egui::Image::new((t.id(), sz * k)).rounding(6.0));
                    ui.label(egui::RichText::new(name).small().color(MUTED));
                });
            }
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }

    /// A thread channel: its threads as cards (newest activity first) and "New Post".
    fn forum_view(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView, chan: &reaper_core::server::Channel) {
        let name = chan.name.trim_start_matches(reaper_core::server::THREAD_PREFIX);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("💬 {name}")).strong().size(16.0).color(BRIGHT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new(egui::RichText::new(format!("💬 {}", tr("New Post"))).color(Color32::WHITE)).fill(accent())).clicked() { self.new_thread = !self.new_thread; }
                ui.add(egui::TextEdit::singleline(&mut self.search).hint_text(tr("Search")).desired_width(220.0));
            });
        });
        ui.separator();
        if self.new_thread {
            egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(10.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(egui::TextEdit::singleline(&mut self.thread_title).hint_text(tr("Title")).desired_width(f32::INFINITY).char_limit(100));
                ui.add(egui::TextEdit::multiline(&mut self.thread_body).hint_text(tr("What's it about?")).desired_rows(3).desired_width(f32::INFINITY));
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.thread_lock_kind, 0, tr("Open"));
                    ui.radio_value(&mut self.thread_lock_kind, 1, format!("🔒 {}", tr("Key"))).on_hover_text(tr("People need the key to read it. The title stays visible; the post and replies are encrypted and replies only go directly between the people in the thread."));
                    ui.radio_value(&mut self.thread_lock_kind, 2, format!("👥 {}", tr("Friends only"))).on_hover_text(tr("Only your friends see this thread at all. It never goes through anyone's cloud, the host's included: it goes directly to your friends."));
                    if self.thread_lock_kind == 1 { ui.add(egui::TextEdit::singleline(&mut self.thread_pass).password(true).hint_text(tr("Key")).desired_width(160.0)); }
                });
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.thread_title.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Post")).color(Color32::WHITE)).fill(accent())).clicked() {
                        let lock = match self.thread_lock_kind { 1 => Some(reaper_node::ThreadLockChoice::Key(self.thread_pass.clone())), 2 => Some(reaper_node::ThreadLockChoice::Friends), _ => None };
                        match node.start_thread_locked(s.id, chan.id, &self.thread_title, &self.thread_body, lock) {
                            Ok(t) => { self.thread_title.clear(); self.thread_body.clear(); self.thread_pass.clear(); self.thread_lock_kind = 0; self.new_thread = false; self.view = View::Server(s.id, reaper_core::server::thread_channel(&t)); self.dirty = true; }
                            Err(e) => self.toast(e.to_string()),
                        }
                    }
                    if ui.button(tr("Cancel")).clicked() { self.new_thread = false; }
                });
            });
            ui.add_space(6.0);
        }
        let q = self.search.to_lowercase();
        let threads: Vec<_> = node.threads(s.id, chan.id).into_iter().filter(|t| q.is_empty() || t.0.body.to_lowercase().contains(&q)).collect();
        let any = !threads.is_empty();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if threads.is_empty() { ui.add_space(20.0); ui.label(egui::RichText::new(tr("No threads yet. Start one with New Post.")).color(MUTED)); }
            for (m, replies, last) in threads {
                let badge = match node.thread_lock(s.id, m.id) { reaper_core::server::ThreadLock::Key { .. } => if node.thread_unlocked(m.id) { "🔓 " } else { "🔒 " }, reaper_core::server::ThreadLock::Friends => "👥 ", reaper_core::server::ThreadLock::Open => "" };
                let title = format!("{badge}{}", m.body.lines().next().unwrap_or(""));
                let preview: String = m.body.lines().skip(1).collect::<Vec<_>>().join(" ").chars().take(180).collect();
                let resp = widgets::row_behind(ui, egui::Id::new(("thread", m.id)), |ui| {
                    egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(12.0).stroke(egui::Stroke::new(1.0_f32, RAIL)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(egui::RichText::new(&title).strong().size(17.0).color(BRIGHT));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(format!("{}:", m.author_name)).small().color(accent()));
                            ui.label(egui::RichText::new(if preview.is_empty() { title.clone() } else { preview.clone() }).small().color(TEXT));
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(format!("💬 {replies}")).small().color(MUTED));
                            ui.label(egui::RichText::new(widgets::when(last)).small().color(DIM));
                        });
                    });
                });
                if resp.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
                if resp.clicked() { self.view = View::Server(s.id, reaper_core::server::thread_channel(&m.id)); self.dirty = true; }
                ui.add_space(6.0);
            }
            if any { older_button(ui, node, s.id, chan.id, false); }
        });
    }

    /// Header of a group DM: name, people, call (max 5), add friends, leave.
    fn group_header(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView) {
        let call = s.channels.iter().find(|c| reaper_core::server::is_voice_channel(&c.0.name)).map(|c| c.0.id);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("👥  {}", crate::ui_home::group_title(&s.name))).strong().size(16.0).color(BRIGHT));
            ui.label(egui::RichText::new(trf("{n} members", &[("n", &s.members.len().to_string())])).small().color(DIM));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.selectable_label(self.search_open, "🔍").on_hover_text(tr("Search messages (Ctrl+F)")).clicked() { self.search_open = !self.search_open; }
                ui.menu_button("•••", |ui| {
                    if ui.button(if s.muted { tr("Unmute conversation") } else { tr("Mute conversation") }).clicked() { node.set_server_muted(s.id, !s.muted); ui.close_menu(); }
                    if ui.button(egui::RichText::new(tr("Leave group")).color(DND)).clicked() {
                        let (n, id) = (node.clone(), s.id); self.rt.spawn(async move { n.leave_server(id).await; });
                        self.view = View::Friends; ui.close_menu();
                    }
                });
                if ui.button("➕").on_hover_text(tr("Add friends")).clicked() { self.modal = Modal::AddToGroup(s.id); self.group_pick.clear(); }
                if let Some(ch) = call {
                    let inside = node.voice_channel() == Some((s.id, ch));
                    if inside {
                        if ui.add(egui::Button::new(egui::RichText::new(format!("📵 {}", tr("Leave call"))).color(Color32::WHITE)).fill(DND)).clicked() { node.leave_voice(); }
                    } else if ui.button("📞").on_hover_text(trf("Start or join the group call (up to {n} people)", &[("n", &reaper_core::server::MAX_VOICE.to_string())])).clicked() {
                        if let Err(e) = node.join_voice(s.id, ch) { self.toast(e.to_string()); }
                    }
                }
            });
        });
        // Who's in the call right now.
        if let Some(ch) = call {
            let people = node.voice_participants(s.id, ch);
            if !people.is_empty() {
                egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(format!("🔊 {}", tr("In the call:"))).small().color(GREEN));
                        for id in people {
                            let name = s.members.iter().find(|(m, _)| m.id == id).map(|(m, _)| m.name.clone()).unwrap_or_else(|| self.my_name.clone());
                            let r = self.face_plain(ui, node, id, &name, 22.0, None, RAIL);
                            if self.speaking(node, id) { ui.painter().circle_stroke(r.rect.center(), 12.5, egui::Stroke::new(2.0_f32, GREEN)); }
                            let r = r.union(ui.label(egui::RichText::new(&name).small()));
                            if id != node.my_id() { r.context_menu(|ui| self.volume_menu(ui, id, &name)); }
                        }
                        if node.voice_channel() != Some((s.id, ch)) && ui.small_button(tr("Join")).clicked() { if let Err(e) = node.join_voice(s.id, ch) { self.toast(e.to_string()); } }
                    });
                });
            }
        }
    }

    pub fn server_sidebar(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, cur: ChannelId) {
        let Some(s) = self.server(sid) else { return };
        let owner = s.owner == node.my_id();
        egui::Frame::none().inner_margin(egui::Margin::symmetric(10.0, 10.0)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&s.name).strong().size(16.0).color(BRIGHT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.menu_button("⏷", |ui| {
                        if ui.button(format!("➕ {}", tr("Invite people / export"))).clicked() { self.modal = Modal::ExportServer(sid); self.srv_export.clear(); self.srv_pass.clear(); ui.close_menu(); }
                        // (Anarchy: nobody manages anything, the creator neither.)
                        let manage = s.anarchy.is_none() && (owner || s.my_perms & (reaper_core::server::perm::MANAGE_CHANNELS | reaper_core::server::perm::MANAGE_ROLES | reaper_core::server::perm::BAN) != 0);
                        if manage && ui.button(format!("⚙ {}", tr("Server settings"))).clicked() { self.modal = Modal::ServerSettings(sid); self.srv_tab = if owner { 0 } else { 1 }; self.srv_name = s.name.clone(); self.srv_icon = s.icon.clone(); self.srv_msg.clear(); ui.close_menu(); }
                        if s.anarchy.is_some() || s.my_perms & reaper_core::server::perm::MANAGE_CHANNELS != 0 {
                            if ui.button(format!("➕ {}", tr("Create channel"))).clicked() { self.new_channel.clear(); self.modal = Modal::NewChannel(sid, None); ui.close_menu(); }
                            if ui.button(format!("📁 {}", tr("Create category"))).clicked() { self.cat_name.clear(); self.modal = Modal::NewCategory(sid); ui.close_menu(); }
                        }
                        if ui.button(format!("👤 {}", tr("Edit my server profile"))).clicked() { self.open_server_profile(node, sid); ui.close_menu(); }
                        let tm = node.threads_muted(sid);
                        if ui.button(if tm { format!("💬 {}", tr("Unmute threads")) } else { format!("💬 {}", tr("Mute threads (pings still show up)")) }).clicked() { node.set_threads_muted(sid, !tm); ui.close_menu(); }
                        if ui.button(if s.muted { format!("🔔 {}", tr("Unmute server")) } else { format!("🔕 {}", tr("Mute server (pings still notify)")) }).clicked() { node.set_server_muted(sid, !s.muted); ui.close_menu(); }
                        ui.separator();
                        if ui.button(egui::RichText::new(tr("Leave server")).color(DND)).clicked() { self.modal = Modal::LeaveServer(sid); ui.close_menu(); }
                    });
                });
            });
            // Community, or a server with an explicit "no limit" (0): just the count, no "of N".
            if s.is_community || s.member_limit == Some(0) { ui.label(egui::RichText::new(trf("{n} members", &[("n", &s.members.len().to_string())])).small().color(DIM)); }
            else {
                // Host/anarchy servers carry their own limit in the id; everything else uses MAX_MEMBERS.
                let max = s.member_limit.unwrap_or(MAX_MEMBERS as u32);
                ui.label(egui::RichText::new(trf("{n} of {max} members", &[("n", &s.members.len().to_string()), ("max", &max.to_string())])).small().color(DIM));
            }
            ui.separator();
            let news: Vec<reaper_node::InboxItem> = node.inbox().into_iter().filter(|x| x.server == sid && !x.read).collect();
            if !news.is_empty() {
                let pings = news.iter().filter(|x| x.ping).count();
                let label = if pings > 0 { trf("📍 {n} mentions / new in your threads", &[("n", &news.len().to_string())]) } else { trf("🔔 {n} new in your threads", &[("n", &news.len().to_string())]) };
                if ui.add(egui::Button::new(egui::RichText::new(label).color(Color32::WHITE)).fill(if pings > 0 { DND } else { accent() })).clicked() {
                    let it = &news[0];
                    node.inbox_read(it.msg);
                    self.view = View::Server(sid, it.channel); self.jump_to = Some(it.msg); self.highlight = Some((it.msg, std::time::Instant::now())); self.dirty = true;
                }
                ui.add_space(4.0);
            }
            self.channel_tree(ui, node, &s, cur);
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

    /// The top of a voice channel's page: everyone in it as a tile, join/leave (its chat is below).
    fn voice_room(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: &reaper_core::server::Channel) {
        let name = ch.name.trim_start_matches(reaper_core::server::VOICE_PREFIX).to_string();
        let here = node.voice_channel() == Some((sid, ch.id));
        let people = node.voice_participants(sid, ch.id);
        let members = self.server(sid).map(|s| s.members).unwrap_or_default();
        let most = (ui.available_height() * 0.6).max(140.0);
        egui::TopBottomPanel::top("voice-room").resizable(here).max_height(most).frame(egui::Frame::none().inner_margin(egui::Margin { left: 0.0, right: 0.0, top: 0.0, bottom: 8.0 })).show_inside(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(format!("🔊  {name}")).strong().size(16.0).color(BRIGHT));
                if here {
                    if ui.add(egui::Button::new(egui::RichText::new(format!("📵 {}", tr("Leave voice"))).color(Color32::WHITE)).fill(DND)).clicked() { node.leave_voice(); self.dirty = true; }
                } else if !node.may_post(sid, ch.id) {
                    ui.label(egui::RichText::new(tr("Only some roles can join this voice channel.")).color(MUTED));
                } else if ui.add(egui::Button::new(egui::RichText::new(format!("🔊 {}", tr("Join voice"))).color(Color32::WHITE)).fill(GREEN)).clicked() {
                    if let Err(e) = node.join_voice(sid, ch.id) { self.toast(e.to_string()); }
                    self.dirty = true;
                }
            });
            ui.label(egui::RichText::new(trf("Voice goes straight to each person in the channel over Tor (up to {n} people).", &[("n", &reaper_core::server::MAX_VOICE.to_string())])).small().color(DIM));
            if people.is_empty() { ui.label(egui::RichText::new(tr("Nobody is here yet.")).color(MUTED)); return; }
            egui::ScrollArea::vertical().id_source("voice-people").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for id in &people {
                        let pname = members.iter().find(|(m, _)| m.id == *id).map(|(m, _)| m.name.clone()).unwrap_or_else(|| self.my_name.clone());
                        let speaking = self.speaking(node, *id);
                        egui::Frame::none().fill(RAIL).rounding(10.0).inner_margin(10.0).stroke(egui::Stroke::new(2.0_f32, if speaking { GREEN } else { RAIL })).show(ui, |ui| {
                            ui.set_width(130.0);
                            ui.vertical_centered(|ui| {
                                let r = self.face_plain(ui, node, *id, &pname, 48.0, None, RAIL);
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
                if here { self.group_video(ui, node, sid, ch.id); }
            });
        });
    }

    pub fn channel_view(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: ChannelId) {
        let Some(s) = self.server(sid) else { return };
        // A thread isn't a real channel: it's derived from the post that started it.
        let starter = node.thread_starter(sid, ch);
        let chan = match &starter {
            // (An old thread from Discord: only in the imported history.)
            None if node.history_thread(sid, ch).is_some() => reaper_core::server::Channel { id: ch, name: node.history_thread(sid, ch).map(|t| t.name).unwrap_or_default() },
            Some(m) => reaper_core::server::Channel { id: ch, name: m.body.lines().next().unwrap_or("").chars().take(48).collect() },
            None => { let Some(c) = s.channels.iter().find(|c| c.0.id == ch).map(|c| c.0.clone()).or_else(|| s.channels.first().map(|c| c.0.clone())) else { return }; c }
        };
        if starter.is_none() && chan.id != ch { self.view = View::Server(sid, chan.id); }
        if starter.is_none() && reaper_core::server::is_thread_channel(&chan.name) { return self.forum_view(ui, node, &s, &chan); }
        if starter.is_none() && reaper_core::server::is_repo_channel(&chan.name) { return self.repo_view(ui, node, sid, &chan); }
        let old_thread = node.history_thread(sid, chan.id);
        let can_post = node.may_post(sid, chan.id) && old_thread.is_none();
        let live = starter.as_ref().map(|m| node.thread_live(sid, m.id));
        // A voice channel: the people in it on top, its own text chat below.
        let voice = reaper_core::server::is_voice_channel(&chan.name) && !s.is_group;
        if voice { self.voice_room(ui, node, sid, &chan); }
        let group = s.is_group;
        if group { self.group_header(ui, node, &s); }
        if let (Some(m), Some(lv)) = (&starter, &live) {
            self.thread_header(ui, node, sid, m, lv);
            // Key-locked and not unlocked yet: ask for the key instead of showing it.
            if matches!(node.thread_lock(sid, m.id), reaper_core::server::ThreadLock::Key { .. }) && !node.thread_unlocked(m.id) {
                ui.separator();
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new("🔒").size(40.0));
                    ui.label(egui::RichText::new(tr("This thread is locked. Enter its key to read and reply.")).color(MUTED));
                    let r = ui.add(egui::TextEdit::singleline(&mut self.unlock_pass).password(true).hint_text(tr("Key")).desired_width(220.0));
                    let go = ui.button(tr("Unlock")).clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                    if go {
                        if node.unlock_thread(sid, m.id, &self.unlock_pass) { self.unlock_pass.clear(); } else { self.toast(tr("That key doesn't open this thread.").to_string()); }
                    }
                });
                return;
            }
        }
        else if !group { ui.horizontal(|ui| {
            if let Some(t) = &old_thread {
                if ui.button("←").on_hover_text(tr("Back to the channel")).clicked() { if let Some(p) = t.parent { self.view = View::Server(sid, p); } }
                ui.label(egui::RichText::new(format!("💬  {}", t.name)).strong().size(16.0).color(BRIGHT));
            } else if voice { ui.label(egui::RichText::new(format!("💬  {}", tr("Chat"))).strong().color(BRIGHT)); }
            else { ui.label(egui::RichText::new(format!("#  {}", chan.name)).strong().size(16.0).color(BRIGHT)); }
            self.discord_threads(ui, node, sid, chan.id);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.selectable_label(self.search_open, "🔍").on_hover_text(tr("Search messages (Ctrl+F)")).clicked() { self.search_open = !self.search_open; }
                self.pin_toggle(ui, node, sid, chan.id, None, &chan.name);
            });
        });
        // On its own line (after a right-to-left area there's no room left: it would run off-screen).
        let info = if let Some(limit) = s.anarchy {
            let cap = if limit == 0 { tr("no member limit").to_string() } else { trf("{n} members at most", &[("n", &limit.to_string())]) };
            trf("Ⓐ Anarchy: no rules, no moderators, anyone makes channels ({cap}). Messages hop from member to member over Tor, and every member's device keeps the whole history.", &[("cap", &cap)])
        } else if s.is_community { tr("Announcements reach members through the host's cloud (it holds the newest 100 per channel; your device keeps the whole history).").to_string() } else { tr("Messages go straight to the other members over Tor, and every member's device keeps the whole history.").to_string() };
        if !voice && old_thread.is_none() { ui.add(egui::Label::new(egui::RichText::new(info).small().color(DIM)).truncate(true)); } }
        self.discord_banner(ui, node, sid);
        self.notice_banner(ui, node, sid);
        self.ping_retry_banner(ui, node, sid);
        ui.separator();
        let me = node.my_id();
        let blocked: Vec<reaper_core::identity::PublicId> = self.contacts.iter().filter(|c| c.blocked).map(|c| c.id).collect();
        let thread_full = matches!(live, Some(reaper_node::ThreadLive::Full));
        egui::TopBottomPanel::bottom("srv-composer").frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(0.0, 6.0))).show_separator_line(false).show_inside(ui, |ui| {
            self.discord_newer(ui, node, sid, chan.id);
            if old_thread.is_some() { ui.label(egui::RichText::new(tr("An old thread from Discord: you can read it, not add to it.")).color(MUTED)); return; }
            if !can_post { ui.label(egui::RichText::new(if s.is_community { tr("Only the host and people with the right role post in this channel. Talk in the threads.") } else { tr("Only some roles can post in this channel.") }).color(MUTED)); return; }
            if thread_full { ui.label(egui::RichText::new(trf("This thread is full ({n} people). You can read it; you'll be able to join when someone leaves.", &[("n", &reaper_core::server::MAX_THREAD_LIVE.to_string())])).color(IDLE)); return; }
            self.compose_bar(ui);
            // Images/GIFs queued to send with the next message (up to 5), shown as removable thumbnails.
            if !self.srv_tray.is_empty() {
                egui::Frame::none().fill(ACTIVE).rounding(8.0).inner_margin(egui::Margin::symmetric(8.0, 6.0)).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let mut remove = None;
                        for (idx, p) in self.srv_tray.clone().iter().enumerate() {
                            let r = match self.images.get(ui.ctx(), p) {
                                Some(m) => { let tex = m.texture(ui.ctx(), false); let s = tex.size_vec2(); let k = (56.0 / s.x).min(56.0 / s.y).min(1.0); ui.add(egui::Image::new((tex.id(), s * k)).rounding(4.0).sense(egui::Sense::click())) }
                                None => ui.add_sized(egui::Vec2::splat(56.0), egui::Label::new(egui::RichText::new(p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).small())),
                            };
                            if r.on_hover_text(tr("Click to remove")).clicked() { remove = Some(idx); }
                        }
                        if let Some(i) = remove { self.srv_tray.remove(i); }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.checkbox(&mut self.srv_file_cloud, tr("Store in cloud")).on_hover_text(tr("Members get them from your cloud even while you're offline."));
                            ui.label(egui::RichText::new(trf("{n}/5", &[("n", &self.srv_tray.len().to_string())])).small().color(DIM));
                        });
                    });
                });
            }
            egui::Frame::none().fill(ACTIVE).rounding(8.0).inner_margin(egui::Margin::symmetric(10.0, 8.0)).show(ui, |ui| { ui.horizontal(|ui| {
                if ui.button("📎").on_hover_text(tr("Attach a file")).clicked() { self.pick_server_file(node, sid, chan.id); }
                self.game_button(ui, node, crate::ui_games::GameWhere::Server(sid, chan.id));
                if let Some(p) = self.gif_button(ui, node, "srv-gif") {
                    if self.srv_tray.len() < reaper_core::server::SERVER_CLOUD_ATTS { self.srv_tray.push(p); }
                    else { self.srv_file = Some((sid, chan.id, p)); self.srv_file_cloud = true; self.modal = crate::Modal::PostFile; }
                }
                // Enter sends, Shift+Enter starts a new line (taken before the box sees it).
                let send = ui.ctx().memory(|m| m.has_focus(egui::Id::new("srv-input"))) && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let hint = if !self.srv_tray.is_empty() { tr("Add a message (optional)…").to_string() }
                    else if group { trf("Message {group}", &[("group", &crate::ui_home::group_title(&s.name))]) } else { trf("Message #{channel}", &[("channel", chan.name.trim_start_matches(reaper_core::server::VOICE_PREFIX))]) };
                let r = ui.add(egui::TextEdit::multiline(&mut self.input).id(egui::Id::new("srv-input")).desired_rows(1).hint_text(hint).frame(false).desired_width(f32::INFINITY));
                // Ctrl+V with files or an image on the clipboard: into the tray, sent with the next message.
                if r.has_focus() && crate::ui_chat::paste_pressed(ui) {
                    let files = match crate::ui_chat::clipboard_paste() {
                        Some(crate::ui_chat::Pasted::Files(f)) => f,
                        Some(crate::ui_chat::Pasted::Png(png)) => crate::ui_chat::pasted_png_file(node, &png).into_iter().collect(),
                        None => vec![],
                    };
                    for p in files {
                        if self.srv_tray.len() < reaper_core::server::SERVER_CLOUD_ATTS { if !self.srv_tray.contains(&p) { self.srv_tray.push(p); } }
                        else { self.toast(trf("{n} files at most per message", &[("n", &reaper_core::server::SERVER_CLOUD_ATTS.to_string())])); break; }
                    }
                }
                let has_tray = !self.srv_tray.is_empty();
                if send && (!self.input.trim().is_empty() || has_tray) {
                    let text = std::mem::take(&mut self.input);
                    if node.history_detached(sid, chan.id) { node.history_latest(sid, chan.id); }
                    if has_tray {
                        // Send the queued images/GIFs together with the typed text in one message.
                        let paths = std::mem::take(&mut self.srv_tray);
                        let cloud = self.srv_file_cloud;
                        let (n, flash) = (node.clone(), self.flash.clone());
                        let ch_id = chan.id;
                        self.rt.spawn(async move { match n.post_server_files(sid, ch_id, paths, &text, cloud).await {
                            Err(e) => *flash.lock().unwrap() = e.to_string(),
                            Ok(true) => *flash.lock().unwrap() = tr("Posted — uploading to your server's cloud…").to_string(),
                            Ok(false) => {}
                        } });
                    } else {
                        let res = if let Some(e) = self.editing.take() { node.edit_server_message(sid, e, &text) }
                            else if let Some((to, _, _)) = self.reply_to.take() { node.reply_server_message(sid, chan.id, to, &text) }
                            else { node.send_server_message(sid, chan.id, &text) };
                        if let Err(e) = res { self.toast(e.to_string()); }
                    }
                    r.request_focus();
                }
            }); });
        });
        let mut msgs = node.server_messages(sid, chan.id);
        if let Some(m) = &starter { msgs.insert(0, m.clone()); } // the opening post first
        // Minigames: their moves are hidden messages; the game's card shows where it started.
        let games = crate::ui_games::games_in(msgs.iter().map(|m| (m.author, m.sent_at, m.id, m.body.as_str())));
        let names: std::collections::HashMap<reaper_core::identity::PublicId, String> = msgs.iter().map(|m| (m.author, m.author_name.clone())).collect();
        let shown = reaper_core::games::shown_steps(&games); // games whose start is gone show at their newest move
        msgs.retain(|m| !reaper_core::games::is_step(&m.body) || shown.contains(&m.id));
        let pinged = node.server_mentions(sid);
        let edited = node.edited_server_messages(sid, chan.id);
        let by_id: std::collections::HashMap<[u8; 16], (String, String)> = msgs.iter().map(|m| (m.id, (m.author_name.clone(), reaper_core::server::split_reply(&m.body).1))).collect();
        if self.last_channel != Some((sid, chan.id)) { self.last_channel = Some((sid, chan.id)); self.msg_window = crate::MSG_PAGE; self.scroll_fix = None; self.pending_offset = None; self.srv_tray.clear(); }
        let runs = widgets::runs(msgs.len(), |a, b| msgs[a].author == msgs[b].author && msgs[a].body == msgs[b].body);
        let (start, scroll) = self.visible_from(runs.len(), runs.iter().position(|r| self.jump_to.map_or(false, |j| (r.0..r.0 + r.1).any(|k| msgs[k].id == j))));
        let out = scroll.id_source(("srv-scroll", sid, chan.id)).show(ui, |ui| {
            if start > 0 { ui.vertical_centered(|ui| { ui.spinner(); ui.label(egui::RichText::new(tr("Loading older messages…")).small().color(DIM)); }); }
            else if !msgs.is_empty() || node.history_state(sid, chan.id) != reaper_node::history::OldHist::No { older_button(ui, node, sid, chan.id, old_thread.is_some() || msgs.is_empty()); }
            if msgs.is_empty() && node.history_state(sid, chan.id) == reaper_node::history::OldHist::No {
                ui.add_space(20.0);
                if group {
                    ui.label(egui::RichText::new(crate::ui_home::group_title(&s.name)).size(24.0).strong().color(BRIGHT));
                    ui.label(egui::RichText::new(tr("This is the start of the group.")).color(MUTED));
                } else {
                    ui.label(egui::RichText::new(trf("Welcome to #{channel}!", &[("channel", chan.name.trim_start_matches(reaper_core::server::VOICE_PREFIX))])).size(24.0).strong().color(BRIGHT));
                    ui.label(egui::RichText::new(tr("This is the start of the channel.")).color(MUTED));
                }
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
                                    let card = if m.author == me { self.my_card.clone() } else { self.contacts.iter().find(|c| c.id == m.author).map(|c| c.card.clone()).or_else(|| node.member_card(m.author)).unwrap_or_default() };
                                    let old = node.history_person(&m.author);
                                    let rc = crate::ui_roles::role_color(&s.layout, &m.author).or_else(|| old.as_ref().and_then(|p| p.color).map(crate::ui_discord::readable)).unwrap_or(BRIGHT);
                                    let nr = ui.add(egui::Label::new(crate::ui_profile::styled_name(&m.author_name, &card, 15.0, rc).strong()).sense(Sense::click()));
                                    crate::ui_roles::underline_on_hover(ui, &nr, rc);
                                    if nr.clicked() || nr.secondary_clicked() { self.open_profile(m.author, nr.rect.right_top()); }
                                    if let Some(p) = &old { ui.label(egui::RichText::new(if p.bot { tr("Discord bot") } else { tr("Discord") }).small().color(DIM)).on_hover_text(tr("An old message from Discord, brought here by the server's owner. Its author isn't here, and only the owner vouches for what it says.")); }
                                    if m.author == s.owner { ui.label(egui::RichText::new("👑").small()).on_hover_text(tr("Server owner")); }
                                    else if let Some(r) = crate::ui_roles::top_role(&s.layout, &m.author) { ui.label(egui::RichText::new(&r.name).small().color(Color32::from_rgb(r.color[0], r.color[1], r.color[2]))); }
                                    ui.label(egui::RichText::new(widgets::when(m.sent_at)).small().color(DIM)).on_hover_text(widgets::when_full(m.sent_at));
                                });
                            }
                            // A reply: "↩ name: text" first (click to jump there).
                            let (reply_to, text) = reaper_core::server::split_reply(&m.body);
                            if let Some(to) = reply_to {
                                let (n, t) = by_id.get(&to).cloned().unwrap_or_else(|| (String::new(), tr("(a message that's no longer here)").to_string()));
                                if quote_line(ui, &n, &t).clicked() { self.jump_to = Some(to); self.highlight = Some((to, std::time::Instant::now())); node.history_jump(sid, chan.id, to); }
                            }
                            if let Some(gm) = reaper_core::games::GameMsg::find(&text) {
                                if let Some(steps) = games.get(&gm.game) { self.game_card(ui, node, crate::ui_games::GameWhere::Server(sid, chan.id), &gm.game, steps, &names); }
                            } else if count > 1 {
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| self.server_body(ui, node, sid, m.author, m.id, &text, m.author != me));
                                    widgets::repeat_badge(ui, count, msgs[first].sent_at, m.sent_at);
                                });
                            } else { self.server_body(ui, node, sid, m.author, m.id, &text, m.author != me); }
                            if edited.contains(&m.id) { ui.label(egui::RichText::new(tr("(edited)")).small().color(DIM)); }
                            if let Some(x) = node.history_extra(&m.id) { crate::ui_discord::extras(ui, &x); }
                            self.local_video_cards(ui, m.id, &m.body, &[]);
                        });
                    });
                }); });
                if lit && self.jump_to.is_some() { resp.scroll_to_me(Some(egui::Align::Center)); self.jump_to = None; }
                let mine = m.author == me;
                let text_only = reaper_core::server::split_reply(&m.body).1;
                let can_del = mine || s.my_perms & reaper_core::server::perm::MANAGE_MESSAGES != 0;
                let label = if count > 1 { trf("Delete all {n} for everyone", &[("n", &count.to_string())]) } else { tr("Delete for everyone").to_string() };
                let mut act = None;
                let is_game = reaper_core::games::GameMsg::find(&m.body).is_some();
                if let Some(a) = more_button(ui, &resp, egui::Id::new(("srv-more", m.id)), can_post, mine && !is_game, can_del, count, &label) { act = Some(a); }
                match act {
                    Some(MsgAction::Reply) => { self.reply_to = Some((m.id, m.author_name.clone(), text_only.clone())); self.editing = None; ui.ctx().memory_mut(|x| x.request_focus(egui::Id::new("srv-input"))); }
                    Some(MsgAction::Edit) => { self.editing = Some(m.id); self.reply_to = None; self.input = text_only.clone(); ui.ctx().memory_mut(|x| x.request_focus(egui::Id::new("srv-input"))); }
                    Some(MsgAction::Copy) => ui.ctx().copy_text(text_only.clone()),
                    Some(MsgAction::Delete) => { for mid in &all_ids { node.delete_server_message(sid, *mid); } }
                    None => {}
                }
            }
        });
        self.after_scroll(&out, start);
    }

    pub fn member_list(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId) {
        let Some(s) = self.server(sid) else { return };
        let me = node.my_id();
        let owner = s.owner == me;
        let _ = owner;
        let (on, mut off): (Vec<_>, Vec<_>) = s.members.iter().cloned().partition(|(_, online)| *online);
        // Big communities: show who's around and the first few hundred, not thousands of rows.
        let more = off.len().saturating_sub(200);
        off.truncate(200);
        if more > 0 { ui.label(egui::RichText::new(trf("{n} members", &[("n", &s.members.len().to_string())])).small().strong().color(MUTED)); }
        // "Connected" = data exchanged with them in the last 3 minutes (or a friend who's online):
        // in servers you don't connect to everyone, so "online" would be a guess.
        for (title, list) in [(tr("CONNECTED"), on), (tr("DISCONNECTED"), off)] {
            if list.is_empty() { continue; }
            ui.label(egui::RichText::new(format!("{title} — {}", list.len())).small().strong().color(MUTED));
            for (m, online) in list {
                let r = widgets::row_behind_menu(ui, egui::Id::new(("member", m.id.0)), |ui| { ui.horizontal(|ui| {
                    self.face(ui, node, m.id, &m.name, 32.0, Some(if online { reaper_core::presence::Status::Online } else { reaper_core::presence::Status::Offline }), SIDEBAR);
                    let card = if m.id == me { self.my_card.clone() } else { self.contacts.iter().find(|c| c.id == m.id).map(|c| c.card.clone()).or_else(|| node.member_card(m.id)).unwrap_or_default() };
                    ui.vertical(|ui| {
                        let rc = crate::ui_roles::role_color(&s.layout, &m.id).unwrap_or(BRIGHT);
                        ui.label(crate::ui_profile::styled_name(&m.name, &card, 14.0, if online { rc } else { DIM }));
                        if !card.status_text.is_empty() { ui.label(egui::RichText::new(&card.status_text).small().color(DIM)); }
                    });
                    if m.id == s.owner { ui.label("👑").on_hover_text(tr("Server owner")); }
                }); });
                let (mid, name) = (m.id, m.name.clone());
                r.context_menu(|ui| {
                    ui.label(egui::RichText::new(format!("{}#{}", name, mid.discriminator())).small().color(MUTED));
                    if mid != me && self.contacts.iter().any(|c| c.id == mid) && ui.button(tr("Message")).clicked() { self.open_dm(mid); ui.close_menu(); }
                    self.member_mod_menu(ui, node, &s, mid);
                });
            }
            ui.add_space(8.0);
        }
    }

    /// Roles and ban, for the owner and moderators who outrank this member.
    pub fn member_mod_menu(&mut self, ui: &mut egui::Ui, node: &Node, s: &ServerView, mid: reaper_core::identity::PublicId) {
        let me = node.my_id();
        if mid == me { self.member_roles_menu(ui, node, s, mid); return; }
        self.member_roles_menu(ui, node, s, mid);
        // (Anarchy: nobody can ban anyone.)
        let outranks = s.anarchy.is_none() && (s.owner == me || (s.my_perms & reaper_core::server::perm::BAN != 0 && mid != s.owner && s.layout.top_rank(&me) < s.layout.top_rank(&mid)));
        if !outranks { return; }
        ui.separator();
        let why = if s.is_community { tr("Bans them: it goes on the ban list in the server's cloud bulletin, everyone refuses them and their app removes the server. (No key change: that would need a key per member.)") } else { tr("Bans them and changes the server key, so their copy of the server file can't read new messages. Members who are offline get the new key from your cloud bulletin.") };
        if ui.button(egui::RichText::new(format!("⛔ {}", tr("Remove and ban"))).color(DND)).on_hover_text(why).clicked() {
            match node.kick_member(s.id, mid) { Ok(()) => self.toast(tr("Banned.").to_string()), Err(e) => self.toast(e.to_string()) }
            ui.close_menu();
        }
    }

    pub fn modals(&mut self, ctx: &egui::Context, node: &Node) {
        self.poll_qr_join(node);
        match self.modal.clone() {
            Modal::None => {}
            Modal::AddServer => self.add_server_modal(ctx, node),
            Modal::ImportDiscord => self.discord_modal(ctx, node),
            Modal::ExportServer(id) => self.export_modal(ctx, node, id),
            Modal::ServerSettings(id) => self.server_settings_modal(ctx, node, id),
            Modal::LeaveServer(id) => {
                let name = self.server(id).map(|s| s.name).unwrap_or_default();
                let mut open = true;
                egui::Window::new(trf("Leave '{name}'", &[("name", &name)])).open(&mut open).collapsible(false).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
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
            Modal::NewGroup => self.group_modal(ctx, node, None),
            Modal::AddToGroup(g) => self.group_modal(ctx, node, Some(g)),
            Modal::NewChannel(id, cat) => self.new_channel_modal(ctx, node, id, cat),
            Modal::NewCategory(id) => self.new_category_modal(ctx, node, id),
            Modal::PostFile => self.post_file_modal(ctx, node),
            Modal::ServerProfile(id) => self.server_profile_modal(ctx, node, id),
            Modal::Inbox => self.inbox_modal(ctx, node),
        }
    }

    fn add_server_modal(&mut self, ctx: &egui::Context, node: &Node) {
        let mut open = true;
        egui::Window::new(tr("Add a Server")).open(&mut open).collapsible(false).default_width(460.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            // Servers my friends are in (only what they chose to show).
            let found = node.discover_servers();
            if !found.is_empty() {
                ui.label(egui::RichText::new(tr("Your friends' servers")).strong().color(BRIGHT));
                egui::ScrollArea::vertical().id_source("discover").max_height(220.0).show(ui, |ui| {
                    for d in found {
                        ui.horizontal(|ui| {
                            let tex = d.server.icon.as_ref().and_then(|b| self.server_tex(ctx, &d.server.id, b));
                            widgets::server_icon(ui, tex.as_ref(), &d.server.name, 36.0, false);
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new(&d.server.name).strong().color(BRIGHT));
                                let who: Vec<&str> = d.friends.iter().map(|f| f.1.as_str()).take(3).collect();
                                ui.label(egui::RichText::new(trf("{n} members · {who}", &[("n", &d.server.members.to_string()), ("who", &who.join(", "))])).small().color(MUTED));
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                match d.joinable_via {
                                    Some(f) => if ui.add(egui::Button::new(egui::RichText::new(tr("Join")).color(Color32::WHITE)).fill(GREEN)).clicked() {
                                        self.toast(tr("Joining…").to_string());
                                        let (n, slot, c, sid) = (node.clone(), self.qr_join.clone(), ctx.clone(), d.server.id);
                                        self.rt.spawn(async move { let r = n.join_friend_server(f, sid).await.map_err(|e| e.to_string()); *slot.lock().unwrap() = Some(r); c.request_repaint(); });
                                        self.modal = Modal::None;
                                    },
                                    None => { ui.label(egui::RichText::new(tr("Ask them for an invite")).small().color(DIM)); }
                                }
                            });
                        });
                        ui.add_space(4.0);
                    }
                });
                ui.separator();
            }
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
                if self.srv_community {
                    ui.colored_label(IDLE, tr("A community needs a linked cloud account (Settings > Cloud backups): its settings, keys and posts live there."));
                    if ui.button(tr("Open settings")).clicked() { self.show_settings = true; self.settings_tab = crate::ui_settings::STab::Cloud; }
                } else {
                    ui.label(egui::RichText::new(trf("No cloud linked: the server runs fully peer to peer (up to {max} people). Members keep each other up to date whenever they're online together, so changes reach someone who was offline once any member is online with them. Invite with the server file or string (QR invites need a cloud).", &[("max", &MAX_MEMBERS.to_string())])).small().color(MUTED));
                }
            }
            ui.label(egui::RichText::new(tr("Google Drive is recommended for hosting: members can leave notices on your server's bulletin, so new threads and members are found without connecting to anyone. Dropbox works too (members then find each other through other members).")).small().color(DIM));
            // Three types. The default (neither box) is a HOST server: you moderate it, it keeps
            // roles/permissions, needs no cloud account, and you choose the member limit yourself.
            ui.label(egui::RichText::new(tr("Type: Host (you moderate, peer-to-peer, no cloud needed) · Community (announcement-style, needs a cloud) · Anarchy (no rules at all)")).small().color(DIM));
            if ui.checkbox(&mut self.srv_community, tr("Community (announcement-style, no member limit)"))
                .on_hover_text(tr("Only you (and roles you allow) post in its channels; everyone else talks in threads. Each thread connects at most 30 people at a time and everything else goes through cloud storage, so it stays fast however big the community gets.")).changed() && self.srv_community { self.srv_anarchy = false; }
            if ui.checkbox(&mut self.srv_anarchy, tr("Ⓐ Anarchy (no rules, no moderators)"))
                .on_hover_text(tr("Nobody has any permissions, you included: no roles, bans, kicks or mutes, and anyone can post and make channels. Members pass messages along to each other (each connects to at most 30 others), so it can grow without limit. The only setting is the member limit below, and it can never be changed.")).changed() && self.srv_anarchy { self.srv_community = false; }
            let is_host = !self.srv_community && !self.srv_anarchy;
            // Member limit (fixed forever once made). Host: empty = the default of 20, 0 = no limit,
            // otherwise 2+. Anarchy: empty = no limit, otherwise 2+. Community is always unlimited.
            let raw = self.srv_limit.trim().to_string();
            let parsed = raw.parse::<u32>().ok();
            let limit_bad = !raw.is_empty() && !(parsed == Some(0) || parsed.is_some_and(|n| n >= 2));
            if !self.srv_community {
                ui.horizontal(|ui| {
                    ui.label(tr("Member limit"));
                    ui.add(egui::TextEdit::singleline(&mut self.srv_limit).hint_text(if is_host { tr("default 20") } else { tr("no limit") }).desired_width(90.0));
                    let note = if raw.is_empty() {
                        if is_host { trf("Default: {max} people", &[("max", &MAX_MEMBERS.to_string())]) } else { tr("No limit").to_string() }
                    } else if parsed == Some(0) { tr("No limit, forever").to_string() }
                    else if parsed.is_some_and(|n| n >= 2) { trf("{n} people, forever", &[("n", &parsed.unwrap().to_string())]) }
                    else { tr("Type 0 for no limit, or 2 or more").to_string() };
                    ui.label(egui::RichText::new(note).small().color(if limit_bad { DND } else { MUTED }));
                });
                if is_host { ui.label(egui::RichText::new(tr("A host server runs peer to peer with no cloud account — members keep each other up to date when they're online together. Pick any size you want (even no limit): this is anarchy, run it your way.")).small().color(DIM)); }
            }
            // Resolve the chosen limit for each type.
            let host_limit: Option<u32> = if raw.is_empty() { None } else { parsed }; // None = the default cap
            let anarchy_limit: u32 = if raw.is_empty() { 0 } else { parsed.unwrap_or(0) };
            let ok_limit = self.srv_community || !limit_bad;
            if ui.add_enabled((can_host || !self.srv_community) && ok_limit && !self.srv_name.trim().is_empty(), egui::Button::new(egui::RichText::new(tr("Create")).color(Color32::WHITE)).fill(accent())).clicked() {
                let made = if self.srv_anarchy { node.create_anarchy(&self.srv_name, self.srv_icon.take(), anarchy_limit) } else if self.srv_community { node.create_community(&self.srv_name, self.srv_icon.take()) } else { node.create_server(&self.srv_name, self.srv_icon.take(), host_limit) };
                match made {
                    Ok(id) => { let ch = node.servers().into_iter().find(|s| s.id == id).and_then(|s| s.channels.first().map(|c| c.0.id)).unwrap_or_default(); self.view = View::Server(id, ch); self.modal = Modal::None; self.srv_name.clear(); self.dirty = true; }
                    Err(e) => self.srv_msg = e.to_string(),
                }
            }
            if ui.button(format!("📥 {}", tr("Import channels from Discord…"))).clicked() { self.open_discord(None, None); }
            ui.separator();
            ui.label(egui::RichText::new(tr("Join with a server file or string")).strong().color(BRIGHT));
            ui.add(egui::TextEdit::multiline(&mut self.srv_import).desired_rows(3).hint_text("anarchia-srv1:…").desired_width(f32::INFINITY));
            ui.add(egui::TextEdit::singleline(&mut self.srv_pass).password(true).hint_text(tr("Passphrase (if it has one)")).desired_width(260.0));
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.srv_import.trim().is_empty(), egui::Button::new(tr("Join with string"))).clicked() {
                    let pass = (!self.srv_pass.is_empty()).then_some(self.srv_pass.as_str());
                    if reaper_core::server::QrInvite::is(&self.srv_import) {
                        let (n, t, slot, c) = (node.clone(), self.srv_import.clone(), self.qr_join.clone(), self.ctx.clone());
                        self.rt.spawn(async move { let r = n.import_server_qr(&t).await.map_err(|e| e.to_string()); *slot.lock().unwrap() = Some(r); c.request_repaint(); });
                        self.modal = Modal::None;
                    } else {
                        match node.import_server_string(&self.srv_import, pass) { Ok(id) => self.joined(node, id), Err(e) => self.srv_msg = e.to_string() }
                    }
                }
                self.qr_buttons(ui, node);
                if ui.button(format!("📂 {}", tr("Open server file…"))).clicked() {
                    if let Some(p) = crate::platform::FileDialog::new().add_filter("Anarchia server", &["anarchiaserver", "reaperserver"]).pick_file() {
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
        self.view = View::Server(id, ch); self.srv_import.clear(); self.srv_pass.clear(); self.dirty = true;
        // Ask whether they want a different name / picture just for this server.
        self.open_server_profile(node, id);
    }
    /// A ping in a thread couldn't reach someone: leave it on their Google Drive (a comment on their
    /// member file) so they see it when they're back? Needs access to that file the first time
    /// (Google's picker).
    fn ping_retry_banner(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId) {
        let busy = self.ping_busy.lock().unwrap().clone();
        let p = match &busy { Some((p, _, _)) if p.server == sid => p.clone(), _ => match node.undelivered_pings().into_iter().rev().find(|p| p.server == sid) { Some(p) => p, None => return } };
        egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(trf("Couldn't reach {name} (offline, or not looking at this server). Leave your ping as a comment on their Google Drive so they see it when they're back?", &[("name", &p.name)])).small());
                match &busy {
                    Some((_, msg, false)) => { ui.label(egui::RichText::new(msg).small().color(MUTED)); }
                    Some((_, msg, true)) => {
                        // Failed: probably no access to their file yet.
                        ui.label(egui::RichText::new(msg).small().color(DND));
                        if reaper_cloud::picker::available(&self.keys) && ui.button(tr("Allow access and try again")).clicked() { self.ping_comment(node, p.clone(), true); }
                        if ui.small_button(tr("Don't")).clicked() { node.drop_undelivered(p.server, p.to, p.msg); *self.ping_busy.lock().unwrap() = None; }
                    }
                    None => {
                        if ui.button(tr("Leave it on their Drive")).clicked() { self.ping_comment(node, p.clone(), false); }
                        if ui.small_button(tr("Don't")).clicked() { node.drop_undelivered(p.server, p.to, p.msg); }
                    }
                }
            });
        });
    }
    fn ping_comment(&mut self, node: &Node, p: reaper_node::PingRetry, pick: bool) {
        let (n, keys, busy, ctx, web) = (node.clone(), self.keys.clone(), self.ping_busy.clone(), self.ctx.clone(), self.web_cmd.clone());
        *busy.lock().unwrap() = Some((p.clone(), tr(if pick { "Waiting for you in the browser…" } else { "Sending…" }).into(), false));
        self.rt.spawn(async move {
            if pick {
                let res = async {
                    let store = crate::STORE.lock().unwrap().clone().ok_or(reaper_node::backup::BackupError::NotLinked)?;
                    let token = store.fresh_token().await?;
                    let pp = reaper_cloud::picker::begin_pick(&keys, &token, &p.file).await?;
                    if crate::vm_no_browser() { *web.lock().unwrap() = Some(Some(pp.url.clone())); ctx.request_repaint(); } else { crate::platform::open_sign_in(&ctx, &pp.url); }
                    let r = pp.finish(std::time::Duration::from_secs(300)).await;
                    crate::platform::close_sign_in();
                    r
                }.await;
                if crate::vm_no_browser() { *web.lock().unwrap() = Some(None); }
                if let Err(e) = res { *busy.lock().unwrap() = Some((p.clone(), format!("{}: {e}", tr("Didn't work")), true)); ctx.request_repaint(); return; }
                n.remember_pick(&p.file);
            }
            match n.send_ping_comment(p.server, p.to, p.msg).await {
                Ok(()) => { *busy.lock().unwrap() = None; }
                Err(e) => { *busy.lock().unwrap() = Some((p.clone(), format!("{}: {e}", tr("Didn't work")), true)); }
            }
            ctx.request_repaint();
        });
    }
    /// Community on Google Drive: one click (Google's picker) so my app can leave "I'm here"
    /// notices on the host's file instead of connecting to people.
    fn notice_banner(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId) {
        if self.notice_skip.contains(&sid) || !reaper_cloud::picker::available(&self.keys) { return; }
        // The host's file, and a few of its comment boards (notices are spread over them).
        let files = node.notice_files(sid);
        if files.is_empty() { return; }
        let status = self.notice_busy.lock().unwrap().clone();
        egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(tr("One click lets your app tell this server you're here (and where your posts are) through the host's Google Drive, instead of connecting to people.")).small());
                match status.as_deref() {
                    Some(s) => { ui.label(egui::RichText::new(s).small().color(MUTED)); }
                    None => {
                        if ui.button(tr("Connect")).clicked() {
                            let (n, keys, busy, ctx, web, files2) = (node.clone(), self.keys.clone(), self.notice_busy.clone(), ui.ctx().clone(), self.web_cmd.clone(), files.clone());
                            *busy.lock().unwrap() = Some(tr("Waiting for you in the browser…").into());
                            self.rt.spawn(async move {
                                let res = async {
                                    let store = crate::STORE.lock().unwrap().clone().ok_or(reaper_node::backup::BackupError::NotLinked)?;
                                    let token = store.fresh_token().await?;
                                    let p = reaper_cloud::picker::begin_pick_many(&keys, &token, &files2).await?;
                                    // No browser (the VM): Google's picker opens inside Anarchia.
                                    if crate::vm_no_browser() { *web.lock().unwrap() = Some(Some(p.url.clone())); *busy.lock().unwrap() = Some(tr("Pick the files in the window…").into()); ctx.request_repaint(); }
                                    else { crate::platform::open_sign_in(&ctx, &p.url); }
                                    let r = p.finish_many(std::time::Duration::from_secs(300)).await;
                                    crate::platform::close_sign_in();
                                    r
                                }.await;
                                if crate::vm_no_browser() { *web.lock().unwrap() = Some(None); }
                                match res {
                                    Ok(got) if !got.is_empty() => { for f in &got { n.remember_pick(f); } n.notice_granted(sid); *busy.lock().unwrap() = None; }
                                    Ok(_) => { *busy.lock().unwrap() = Some(format!("{}: {}", tr("Didn't work"), tr("nothing was selected"))); }
                                    Err(e) => { *busy.lock().unwrap() = Some(format!("{}: {e}", tr("Didn't work"))); }
                                }
                                ctx.request_repaint();
                            });
                        }
                        if ui.small_button(tr("Not now")).clicked() { self.notice_skip.insert(sid); }
                    }
                }
                if status.as_deref().map_or(false, |s| s.starts_with(&*tr("Didn't work"))) && ui.small_button(tr("Not now")).clicked() { self.notice_skip.insert(sid); *self.notice_busy.lock().unwrap() = None; }
            });
        });
    }
    /// Replies in my threads and pings: click one to go there.
    fn inbox_modal(&mut self, ctx: &egui::Context, node: &Node) {
        let mut open = true;
        egui::Window::new(format!("🔔 {}", tr("Inbox"))).open(&mut open).collapsible(false).default_width(460.0).default_height(480.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.inbox_pings_only, false, tr("All"));
                ui.selectable_value(&mut self.inbox_pings_only, true, format!("📍 {}", tr("Mentions")));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.small_button(tr("Mark all read")).clicked() { node.inbox_read_all(); } });
            });
            ui.separator();
            let items: Vec<reaper_node::InboxItem> = node.inbox().into_iter().filter(|x| !self.inbox_pings_only || x.ping).collect();
            if items.is_empty() { ui.label(egui::RichText::new(tr("Nothing here. Replies in threads you started or wrote in, and messages that mention you, show up here.")).color(MUTED)); return; }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for it in items {
                    let place = {
                        let sv = self.servers.iter().find(|s| s.id == it.server);
                        let where_ = node.thread_starter(it.server, it.channel).map(|m| format!("💬 {}", m.body.lines().next().unwrap_or(""))).or_else(|| sv.and_then(|s| s.channels.iter().find(|c| c.0.id == it.channel)).map(|c| format!("#{}", c.0.name))).unwrap_or_default();
                        format!("{} · {where_}", sv.map(|s| s.name.clone()).unwrap_or_default())
                    };
                    let resp = widgets::row_behind(ui, egui::Id::new(("inbox", it.msg)), |ui| {
                        egui::Frame::none().inner_margin(6.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if it.ping { ui.label(egui::RichText::new("📍").color(DND)).on_hover_text(tr("You were mentioned")); }
                                else if !it.read { ui.label(egui::RichText::new("●").color(accent())); }
                                ui.label(egui::RichText::new(&it.name).strong().color(if it.read { MUTED } else { BRIGHT }));
                                ui.label(egui::RichText::new(widgets::when(it.at)).small().color(DIM));
                            });
                            ui.label(egui::RichText::new(&place).small().color(DIM));
                            ui.label(egui::RichText::new(&it.snippet).color(if it.read { MUTED } else { BRIGHT }));
                        });
                    });
                    if resp.clicked() {
                        node.inbox_read(it.msg);
                        self.view = View::Server(it.server, it.channel);
                        self.jump_to = Some(it.msg);
                        self.highlight = Some((it.msg, std::time::Instant::now()));
                        self.modal = Modal::None;
                        self.dirty = true;
                    }
                }
            });
        });
        if !open { self.modal = Modal::None; }
    }
    pub fn open_server_profile(&mut self, node: &Node, id: ServerId) {
        let (name, pic) = node.server_profile(id);
        self.sp_name = name.unwrap_or_default();
        self.sp_pic = pic;
        self.modal = Modal::ServerProfile(id);
    }
    fn server_profile_modal(&mut self, ctx: &egui::Context, node: &Node, id: ServerId) {
        let sname = self.server(id).map(|s| s.name).unwrap_or_default();
        let mut open = true;
        egui::Window::new(trf("Your profile in {server}", &[("server", &sname)])).open(&mut open).collapsible(false).default_width(380.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.label(egui::RichText::new(tr("Want a different name or picture just for this server? Leave them empty to use your usual ones.")).small().color(MUTED));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let tex = self.sp_pic.clone().and_then(|b| self.server_tex(ctx, &[0xfdu8; 16], &b));
                if widgets::server_icon(ui, tex.as_ref(), if self.sp_name.is_empty() { &self.my_name } else { &self.sp_name }, 56.0, false).clicked() { self.pick_sp_pic(); }
                ui.vertical(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.sp_name).hint_text(self.my_name.clone()).desired_width(220.0).char_limit(reaper_core::identity::MAX_NAME));
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("Choose a picture")).clicked() { self.pick_sp_pic(); }
                        if self.sp_pic.is_some() && ui.small_button(tr("Use my usual picture")).clicked() { self.sp_pic = None; }
                    });
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(tr("Save")).color(Color32::WHITE)).fill(accent())).clicked() {
                    let name = Some(self.sp_name.trim().to_string()).filter(|n| !n.is_empty());
                    match node.set_server_profile(id, name, self.sp_pic.clone()) { Ok(()) => self.modal = Modal::None, Err(e) => self.toast(e.to_string()) }
                }
                if ui.button(tr("Keep my usual profile")).clicked() { let _ = node.set_server_profile(id, None, None); self.modal = Modal::None; }
            });
        });
        if !open { self.modal = Modal::None; }
    }
    fn pick_sp_pic(&mut self) {
        if let Some(p) = crate::platform::FileDialog::new().add_filter(tr("Images"), &["png", "jpg", "jpeg", "gif", "webp"]).pick_file() {
            match std::fs::read(&p) {
                Ok(b) if b.len() <= reaper_core::protocol::MAX_CARD_IMAGE => self.sp_pic = Some(b),
                Ok(_) => self.toast(tr("That image is too big").to_string()),
                Err(e) => self.toast(e.to_string()),
            }
        }
    }

    fn pick_icon(&mut self) {
        if let Some(p) = crate::platform::FileDialog::new().add_filter(tr("Images"), &["png", "jpg", "jpeg", "gif", "webp", "bmp"]).pick_file() {
            match icon_from_file(&p) { Ok(b) => self.srv_icon = Some(b), Err(e) => self.srv_msg = e }
        }
    }

    fn export_modal(&mut self, ctx: &egui::Context, node: &Node, id: ServerId) {
        let Some(s) = self.server(id) else { self.modal = Modal::None; return };
        let mut open = true;
        egui::Window::new(trf("Invite people to {name}", &[("name", &s.name)])).open(&mut open).collapsible(false).default_width(480.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            if s.members.len() >= MAX_MEMBERS && !s.is_community { ui.colored_label(IDLE, tr("The server is full right now.")); }
            // Send it to friends: they get an invite with a Join button in their DMs.
            ui.label(egui::RichText::new(tr("SEND INVITE TO A FRIEND")).small().strong().color(MUTED));
            let friends: Vec<(reaper_core::identity::PublicId, String)> = self.contacts.iter().filter(|c| c.request == reaper_node::FriendState::Accepted && !c.blocked && !s.members.iter().any(|(m, _)| m.id == c.id)).map(|c| (c.id, c.name.clone())).collect();
            if friends.is_empty() { ui.label(egui::RichText::new(tr("All your friends are in it already (or you have none yet).")).small().color(DIM)); }
            egui::ScrollArea::vertical().max_height(200.0).id_source("invite-friends").show(ui, |ui| {
                for (fid, name) in &friends {
                    ui.horizontal(|ui| {
                        let r = self.face_plain(ui, node, *fid, name, 24.0, None, CHAT);
                        let _ = r;
                        ui.label(name);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let sent = self.invite_pick.contains(fid);
                            if ui.add_enabled(!sent, egui::Button::new(egui::RichText::new(if sent { tr("Sent") } else { tr("Invite") }).color(Color32::WHITE)).fill(if sent { ACTIVE } else { GREEN })).clicked() {
                                self.send_server_invite(node, id, *fid);
                                self.invite_pick.insert(*fid);
                            }
                        });
                    });
                }
            });
            ui.separator();
            // Other ways: a QR code (screenshot it) or the server file.
            if let Some(code) = node.export_server_qr(id) {
                ui.horizontal(|ui| {
                    if let Some(m) = reaper_core::friend::Invite::qr_matrix(&code) { widgets::qr(ui, &m, 2.5); }
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(tr("Or share this QR code (a screenshot works). Whoever opens it with \"Read a QR image\" joins.")).small().color(MUTED));
                        if ui.button(format!("💾 {}", tr("Save QR image"))).clicked() { let n: String = s.name.chars().filter(|c| c.is_alphanumeric()).collect(); self.save_qr(&code, &format!("{n}-invite")); }
                    });
                });
                ui.separator();
            }
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.srv_pass).password(true).hint_text(tr("Optional passphrase for the file")).desired_width(220.0));
                if ui.button(format!("💾 {}", tr("Save server file…"))).clicked() {
                    let pass = (!self.srv_pass.is_empty()).then_some(self.srv_pass.clone());
                    let fname: String = s.name.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect();
                    if let Some(p) = crate::platform::FileDialog::new().set_file_name(format!("{fname}.anarchiaserver")).add_filter("Anarchia server", &["anarchiaserver"]).save_file() {
                        match node.export_server_file(id, pass.as_deref()).map(|b| std::fs::write(&p, b)) { Some(Ok(())) => self.toast(trf("Saved {file}", &[("file", &p.display().to_string())])), Some(Err(e)) => self.toast(e.to_string()), None => {} }
                    }
                }
            });
            ui.label(egui::RichText::new(tr("Whoever has an invite can join. Share it only with people you want in.")).small().color(DIM));
        });
        if !open { self.modal = Modal::None; self.invite_pick.clear(); }
    }

    /// Invite one friend: an invite card with a Join button in their DMs. Cloud servers embed a small
    /// QR code; peer-to-peer ones (anarchy) embed a compact server string, so both show the same card.
    fn send_server_invite(&mut self, node: &Node, id: ServerId, to: reaper_core::identity::PublicId) {
        if let Some(card) = self.invite_card_text(node, id) {
            let (nd, flash) = (node.clone(), self.flash.clone());
            self.rt.spawn(async move { if let Err(e) = nd.send_text(to, &card, None).await { *flash.lock().unwrap() = e.to_string(); } });
        }
    }

    fn server_settings_modal(&mut self, ctx: &egui::Context, node: &Node, id: ServerId) {
        let Some(s) = self.server(id) else { self.modal = Modal::None; return };
        let mut open = true;
        let is_owner = s.owner == node.my_id();
        egui::Window::new(tr("Server settings")).open(&mut open).collapsible(false).default_width(520.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.horizontal(|ui| {
                if is_owner && ui.selectable_label(self.srv_tab == 0, tr("Overview")).clicked() { self.srv_tab = 0; }
                if ui.selectable_label(self.srv_tab == 1, tr("Roles")).clicked() { self.srv_tab = 1; }
                if ui.selectable_label(self.srv_tab == 2, tr("Bans")).clicked() { self.srv_tab = 2; }
            });
            ui.separator();
            if self.srv_tab == 1 { egui::ScrollArea::vertical().max_height(460.0).show(ui, |ui| self.roles_tab(ui, node, &s)); if !self.srv_msg.is_empty() { ui.label(&self.srv_msg); } return; }
            if self.srv_tab == 2 {
                if s.banned.is_empty() { ui.label(egui::RichText::new(tr("Nobody.")).small().color(DIM)); }
                for b in &s.banned {
                    ui.horizontal(|ui| {
                        let name = node.banned_name(*b).unwrap_or_else(|| tr("(unknown name)").to_string());
                        let key: String = b.0.iter().take(8).map(|x| format!("{x:02x}")).collect();
                        ui.label(egui::RichText::new(format!("{name}#{}", b.discriminator())).color(BRIGHT));
                        ui.label(egui::RichText::new(format!("ID {key}…")).small().monospace().color(DIM)).on_hover_text(tr("Bans are by identity (their key), not by name: changing their name doesn't get them back in."));
                        if ui.small_button(tr("Unban")).clicked() { if let Err(e) = node.unban_member(id, *b) { self.srv_msg = e.to_string(); } }
                    });
                }
                if !self.srv_msg.is_empty() { ui.label(&self.srv_msg); }
                return;
            }
            if !is_owner { self.srv_tab = 1; return; }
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
            ui.label(egui::RichText::new(tr("Channels and categories: use + in the channel list, right-click a channel or category to rename, move or delete it.")).small().color(DIM));
            if !self.srv_msg.is_empty() { ui.label(&self.srv_msg); }
        });
        if !open { self.modal = Modal::None; }
    }

    #[allow(dead_code)]
    fn _badge(ui: &mut egui::Ui, n: usize) { badge(ui, n) }
}

/// Above the oldest message I have: get the ones before it from other members.
/// Then (once nobody has older ones) what was imported from Discord, by itself as you scroll up.
fn older_button(ui: &mut egui::Ui, node: &Node, sid: reaper_core::server::ServerId, ch: reaper_core::server::ChannelId, only_old: bool) {
    use reaper_node::history::OldHist;
    use reaper_node::older::Older;
    let state = node.older_state(sid, ch);
    let hist = node.history_state(sid, ch);
    if hist != OldHist::No || node.history_detached(sid, ch) {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 2.0), Sense::hover());
        let seen = ui.is_rect_visible(rect);
        if !only_old && state.is_none() { if seen { node.ask_older(sid, ch); } }
        if only_old || state != Some(Older::Asking) {
            if hist == OldHist::No { return; }
            ui.vertical_centered(|ui| {
                ui.add_space(6.0);
                if hist == OldHist::Nobody {
                    ui.label(egui::RichText::new(tr("There are older messages from Discord, but nobody who has them is online right now.")).small().color(MUTED));
                    if ui.button(tr("Try again")).clicked() { node.history_more(sid, ch); }
                } else {
                    if seen && hist == OldHist::More { node.history_more(sid, ch); }
                    ui.spinner();
                    ui.label(egui::RichText::new(tr("Loading older messages…")).small().color(DIM));
                }
                ui.add_space(6.0);
            });
            return;
        }
    }
    if state == Some(Older::Start) { return; }
    ui.vertical_centered(|ui| {
        ui.add_space(6.0);
        if state == Some(Older::Asking) { ui.spinner(); ui.label(egui::RichText::new(tr("Asking other members for older messages…")).small().color(DIM)); ui.ctx().request_repaint_after(std::time::Duration::from_millis(500)); }
        else {
            if state == Some(Older::Nobody) { ui.label(egui::RichText::new(tr("Nobody who could have them is online right now.")).small().color(MUTED)); }
            if ui.button(tr("Load older messages")).on_hover_text(tr("You have the newest messages. Older ones are sent by other members only when you ask, 100 at a time.")).clicked() { node.ask_older(sid, ch); }
        }
        ui.add_space(6.0);
    });
}
