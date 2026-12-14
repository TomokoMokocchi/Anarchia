//! Profiles: pictures (incl. GIF) everywhere, styled names, custom status, the profile pop-out
//! (click or right-click anyone, or your own avatar bottom-left), and the profile editor.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::status_label;
use crate::{anim, color_for, App, View};
use eframe::egui::{self, Align2, Color32, FontFamily, FontId, Sense, Vec2};
use reaper_core::identity::PublicId;
use reaper_core::presence::Status;
use reaper_core::protocol::CardInfo;
use reaper_node::{ContactView, FriendState, Node};

/// Display-name fonts (index = `CardInfo::font`). Fonts come from the system; a missing one falls
/// back to the normal font, so everyone can see every name.
// Each style lists candidate font files, tried in order: Windows names (resolved under %WINDIR%\Fonts),
// then Android `/system/fonts/`, then common Linux paths. The first that exists wins; a style with no
// match falls back to the normal font. Listing all three platforms is what lets a name's chosen font
// actually show on Android and the Linux VM too, not just Windows.
pub const NAME_FONTS: &[(&str, &[&str])] = &[
    ("Default", &[]),
    ("Serif", &["georgia.ttf", "times.ttf",
        "/system/fonts/NotoSerif-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf", "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf", "/usr/share/fonts/truetype/noto/NotoSerif-Regular.ttf", "/usr/share/fonts/TTF/DejaVuSerif.ttf"]),
    ("Mono", &["consola.ttf", "cour.ttf",
        "/system/fonts/DroidSansMono.ttf", "/system/fonts/RobotoMono-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf", "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf", "/usr/share/fonts/TTF/DejaVuSansMono.ttf"]),
    ("Script", &["segoesc.ttf",
        "/system/fonts/ComingSoon.ttf", "/system/fonts/DancingScript-Regular.ttf",
        "/usr/share/fonts/truetype/urw-base35/Z003-MediumItalic.otf", "/usr/share/fonts/opentype/urw-base35/Z003-MediumItalic.otf"]),
    ("Handwritten", &["Inkfree.ttf", "segoepr.ttf",
        "/system/fonts/ComingSoon.ttf", "/system/fonts/DancingScript-Regular.ttf",
        "/usr/share/fonts/truetype/tlwg/Purisa.ttf"]),
    ("Comic", &["comic.ttf",
        "/system/fonts/ComingSoon.ttf",
        "/usr/share/fonts/truetype/tlwg/Purisa.ttf"]),
    ("Bold", &["impact.ttf", "ariblk.ttf",
        "/system/fonts/Roboto-Black.ttf", "/system/fonts/Roboto-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf"]),
    ("Elegant", &["pala.ttf", "Gabriola.ttf",
        "/system/fonts/NotoSerif-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf", "/usr/share/fonts/truetype/noto/NotoSerif-Regular.ttf"]),
];

pub fn name_family(font: u8) -> FontFamily {
    if font == 0 || font as usize >= NAME_FONTS.len() { FontFamily::Proportional } else { FontFamily::Name(format!("name{font}").into()) }
}

/// A display name in the person's chosen font and colour.
pub fn styled_name(name: &str, card: &CardInfo, size: f32, fallback: Color32) -> egui::RichText {
    egui::RichText::new(name).font(FontId::new(size, name_family(card.font))).color(card.color.map(hex).unwrap_or(fallback))
}

/// Who a pop-out is for, and where it opens.
#[derive(Clone, Copy, PartialEq)]
pub struct Pop { pub id: PublicId, pub at: egui::Pos2, pub opened: f64 }

impl App {
    /// Avatar or banner texture for someone (me included), loaded once per picture version.
    pub fn pic(&mut self, ctx: &egui::Context, node: &Node, id: PublicId, banner: bool, key: Option<u64>) -> Option<&anim::Media> {
        let key = key?;
        let k = (id, banner);
        if self.pics.get(&k).map_or(true, |(v, _)| *v != key) {
            // In a server: their picture just for that server, if they set one.
            let srv = match self.view { crate::View::Server(s, _) if !banner && node.server_pic_key(s, id) == Some(key) => Some(s), _ => None };
            let bytes = match srv { Some(s) => node.server_pic(s, id), None => node.picture(id, banner) };
            let m = bytes.and_then(|b| anim::Media::load(ctx, &format!("pic-{}-{banner}-{key}", crate::hexid(&id)), &b));
            self.pics.insert(k, (key, m));
        }
        self.pics.get(&k).and_then(|(_, m)| m.as_ref())
    }

    fn my_pic_key(&self, banner: bool) -> Option<u64> { if banner { self.my_banner_key } else { self.my_avatar_key } }
    /// Picture key for anyone (me or a friend).
    fn key_for(&self, id: PublicId, banner: bool, me: PublicId) -> Option<u64> {
        if id == me { return self.my_pic_key(banner); }
        self.contacts.iter().find(|c| c.id == id).and_then(|c| if banner { c.banner_key } else { c.avatar_key })
    }

    /// Round avatar (picture or coloured initial) with an optional status dot. Click = open the profile.
    pub fn face(&mut self, ui: &mut egui::Ui, node: &Node, id: PublicId, name: &str, size: f32, status: Option<Status>, ring: Color32) -> egui::Response {
        let me = node.my_id();
        let key = self.face_key(node, id, me);
        let ctx = ui.ctx().clone();
        let play = self.settings.gif_autoplay == reaper_core::settings::GifAutoplay::Always;
        let tex = self.pic(&ctx, node, id, false, key).map(|m| m.texture(&ctx, play).clone());
        let base = if id == me { accent() } else { color_for(&id) };
        let resp = match tex {
            Some(t) => {
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
                let hover_play = resp.hovered() && self.settings.gif_autoplay == reaper_core::settings::GifAutoplay::OnHover;
                let t = if hover_play { self.pic(&ctx, node, id, false, key).map(|m| m.texture(&ctx, true).clone()).unwrap_or(t) } else { t };
                egui::Image::new((t.id(), Vec2::splat(size))).rounding(size / 2.0).paint_at(ui, rect);
                if let Some(s) = status { crate::widgets::status_dot(ui.painter(), rect, size, s, ring); }
                resp
            }
            None => crate::widgets::avatar(ui, size, name, base, status, ring),
        };
        if resp.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
        if resp.clicked() || resp.secondary_clicked() { self.open_profile(id, resp.rect.right_top() + Vec2::new(8.0, 0.0)); }
        resp
    }

    pub fn open_profile(&mut self, id: PublicId, at: egui::Pos2) {
        let t = self.ctx.input(|i| i.time);
        self.pop = Some(Pop { id, at, opened: t });
    }

    /// The profile pop-out card.
    pub fn profile_popup(&mut self, ctx: &egui::Context, node: &Node) {
        let Some(pop) = self.pop else { return };
        let me = node.my_id();
        let mine = pop.id == me;
        let c: Option<ContactView> = self.contacts.iter().find(|c| c.id == pop.id).cloned();
        // Someone from a server who isn't a friend: only what the server knows.
        let srv_name = self.servers.iter().flat_map(|s| s.members.iter()).find(|(m, _)| m.id == pop.id).map(|(m, _)| m.name.clone());
        let (name, card, bio, status) = if mine {
            (self.my_name.clone(), self.my_card.clone(), self.my_bio.clone(), Some(self.my_status))
        } else if let Some(c) = &c {
            (c.name.clone(), c.card.clone(), c.bio.clone(), Some(c.status))
        } else if let Some(n) = srv_name {
            (n, node.member_card(pop.id).unwrap_or_default(), node.member_bio(pop.id).unwrap_or_default(), None)
        } else { self.pop = None; return };
        let tag = pop.id.discriminator();
        let w = 320.0;
        let screen = ctx.screen_rect();
        let mut at = pop.at;
        at.x = at.x.min(screen.right() - w - 8.0).max(screen.left() + 8.0);
        at.y = at.y.min(screen.bottom() - 460.0).max(screen.top() + 8.0);
        let mutual: Vec<String> = self.servers.iter().filter(|s| s.members.iter().any(|(m, _)| m.id == pop.id) && !mine).map(|s| s.name.clone()).collect();
        let banner_key = self.key_for(pop.id, true, me).or_else(|| if mine || c.is_some() { None } else { node.member_banner_key(pop.id) });
        let mut close = false;
        let area = egui::Area::new(egui::Id::new("profile-pop")).order(egui::Order::Foreground).fixed_pos(at).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).fill(RAIL).rounding(10.0).inner_margin(0.0).show(ui, |ui| {
                ui.set_width(w);
                // Banner: their picture, or their name colour / avatar colour.
                let (brect, _) = ui.allocate_exact_size(Vec2::new(w, 106.0), Sense::hover());
                let bcol = card.color.map(hex).unwrap_or(if mine { accent() } else { color_for(&pop.id) });
                let play = self.settings.gif_autoplay != reaper_core::settings::GifAutoplay::Never;
                match self.pic(ctx, node, pop.id, true, banner_key).map(|m| m.texture(ctx, play).clone()) {
                    Some(t) => {
                        let sz = t.size_vec2();
                        let k = (w / sz.x).max(106.0 / sz.y);
                        let (uw, uh) = (w / (sz.x * k), 106.0 / (sz.y * k));
                        let uv = egui::Rect::from_min_max(egui::pos2((1.0 - uw) / 2.0, (1.0 - uh) / 2.0), egui::pos2((1.0 + uw) / 2.0, (1.0 + uh) / 2.0));
                        let mut shape = egui::epaint::RectShape::filled(brect, egui::Rounding { nw: 10.0, ne: 10.0, sw: 0.0, se: 0.0 }, Color32::WHITE);
                        shape.fill_texture_id = t.id(); shape.uv = uv;
                        ui.painter().add(shape);
                    }
                    None => { ui.painter().rect_filled(brect, egui::Rounding { nw: 10.0, ne: 10.0, sw: 0.0, se: 0.0 }, bcol.gamma_multiply(0.8)); }
                }
                // Avatar overlapping the banner.
                let av = 84.0;
                let center = brect.left_bottom() + Vec2::new(18.0 + av / 2.0, 0.0);
                ui.painter().circle_filled(center, av / 2.0 + 6.0, RAIL);
                let mut child = ui.child_ui(egui::Rect::from_center_size(center, Vec2::splat(av)), egui::Layout::left_to_right(egui::Align::Center));
                let st = if mine || c.as_ref().map_or(false, |c| c.request == FriendState::Accepted) { status } else { None };
                let _ = self.face_plain(&mut child, node, pop.id, &name, av, st, RAIL);
                ui.add_space(av / 2.0 + 6.0);
                egui::Frame::none().inner_margin(egui::Margin { left: 16.0, right: 16.0, top: 0.0, bottom: 14.0 }).show(ui, |ui| {
                    ui.set_width(w - 32.0);
                    ui.label(styled_name(&name, &card, 21.0, BRIGHT).strong());
                    ui.label(egui::RichText::new(format!("{name}#{tag}")).small().color(MUTED));
                    let pr = if mine { self.my_pronouns.clone() } else { node.pronouns(pop.id) };
                    if !pr.trim().is_empty() { ui.label(egui::RichText::new(pr).small().color(TEXT)); }
                    if !card.status_text.is_empty() { ui.label(egui::RichText::new(&card.status_text).color(TEXT)); }
                    if let Some(c) = &c { if let Some(a) = &c.activity { ui.label(egui::RichText::new(format!("🎮 {}", trf("Playing {game}", &[("game", &a.name)]))).small().color(GREEN)); } }
                    if let Some(s) = st { ui.label(egui::RichText::new(format!("● {}", status_label(s))).small().color(status_color(s))); }
                    ui.add_space(6.0);
                    egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(10.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if !bio.trim().is_empty() {
                            ui.label(egui::RichText::new(tr("ABOUT ME")).small().strong().color(MUTED));
                            crate::widgets::rich_text(ui, &bio);
                            ui.add_space(6.0);
                        }
                        if !mine {
                            ui.label(egui::RichText::new(trf("MUTUAL SERVERS — {n}", &[("n", &mutual.len().to_string())])).small().strong().color(MUTED));
                            if mutual.is_empty() { ui.label(egui::RichText::new(tr("None")).small().color(DIM)); }
                            for s in &mutual { ui.label(egui::RichText::new(format!("• {s}")).small()); }
                        }
                        if let Some(c) = &c {
                            match c.request {
                                FriendState::Removed => { ui.add_space(4.0); ui.label(egui::RichText::new(tr("Not your friend any more")).small().color(IDLE)); }
                                FriendState::Outgoing => { ui.add_space(4.0); ui.label(egui::RichText::new(tr("Friend request sent")).small().color(MUTED)); }
                                FriendState::Incoming => { ui.add_space(4.0); ui.label(egui::RichText::new(tr("Wants to be your friend")).small().color(MUTED)); }
                                FriendState::Accepted => {}
                            }
                        }
                    });
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if mine {
                            if ui.button(format!("✏ {}", tr("Edit profile"))).clicked() { self.show_settings = true; self.settings_tab = crate::ui_settings::STab::Profile; close = true; }
                        } else if let Some(c) = c.clone() {
                            if ui.button(format!("💬 {}", tr("Message"))).clicked() { self.open_dm(c.id); close = true; }
                            if c.request == FriendState::Accepted && !c.blocked && node.call_info().is_none() && ui.button(format!("📞 {}", tr("Call"))).clicked() { self.start_call(node, c.id); close = true; }
                            if c.request == FriendState::Removed && !c.blocked && ui.button(format!("➕ {}", tr("Add friend again"))).clicked() {
                                match node.add_friend_again(c.id) { Ok(()) => self.toast(trf("Friend request sent to {name}. You can chat once they accept.", &[("name", &c.name)])), Err(e) => self.toast(e.to_string()) }
                                self.dirty = true;
                            }
                            if c.request == FriendState::Incoming && ui.button(format!("✔ {}", tr("Accept"))).clicked() { if let Err(e) = node.accept_friend(c.id) { self.toast(e.to_string()); } self.dirty = true; }
                        }
                    });
                });
            });
        });
        // Close on Escape or a click outside (not the click that opened it).
        let t = ctx.input(|i| i.time);
        let outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().map_or(false, |p| !area.response.rect.contains(p)));
        if close || ctx.input(|i| i.key_pressed(egui::Key::Escape)) || (outside && t - pop.opened > 0.15) { self.pop = None; }
        if let (View::Dm(_), true) = (self.view, close) {}
    }

    /// Like `face` but clicking it doesn't open the profile (the caller decides what a click does).
    /// Picture key for a face: in a server view, their picture for that server first; then a
    /// friend's (or mine); then a server member's usual one.
    fn face_key(&self, node: &Node, id: PublicId, me: PublicId) -> Option<u64> {
        if let crate::View::Server(s, _) = self.view { if let Some(k) = node.server_pic_key(s, id) { return Some(k); } }
        self.key_for(id, false, me).or_else(|| if id == me || self.contacts.iter().any(|c| c.id == id) { None } else { node.member_pic_key(id) })
    }
    pub fn face_plain(&mut self, ui: &mut egui::Ui, node: &Node, id: PublicId, name: &str, size: f32, status: Option<Status>, ring: Color32) -> egui::Response {
        let me = node.my_id();
        let key = self.face_key(node, id, me);
        let ctx = ui.ctx().clone();
        let play = self.settings.gif_autoplay != reaper_core::settings::GifAutoplay::Never;
        let tex = self.pic(&ctx, node, id, false, key).map(|m| m.texture(&ctx, play).clone());
        match tex {
            Some(t) => {
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
                egui::Image::new((t.id(), Vec2::splat(size))).rounding(size / 2.0).paint_at(ui, rect);
                if let Some(s) = status { crate::widgets::status_dot(ui.painter(), rect, size, s, ring); }
                resp
            }
            None => crate::widgets::avatar(ui, size, name, if id == me { accent() } else { color_for(&id) }, status, ring),
        }
    }

    /// Settings > Profile: pictures, status, name style, about me, with a live preview.
    pub fn s_profile(&mut self, ui: &mut egui::Ui, node: &Node) {
        ui.label(egui::RichText::new(tr("Profile")).strong().size(17.0).color(BRIGHT));
        ui.label(egui::RichText::new(tr("Friends see this, also while you're offline if you back up for them (it goes into your cloud outbox, encrypted).")).small().color(MUTED));
        ui.add_space(6.0);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(300.0);
                ui.label(egui::RichText::new(tr("DISPLAY NAME")).small().strong().color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.my_name).char_limit(reaper_core::identity::MAX_NAME));
                ui.add_space(4.0);
                ui.label(egui::RichText::new(tr("CUSTOM STATUS")).small().strong().color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.my_card_edit.status_text).hint_text(tr("What's up?")).char_limit(128));
                ui.add_space(4.0);
                ui.label(egui::RichText::new(tr("ABOUT ME")).small().strong().color(MUTED));
                ui.add(egui::TextEdit::multiline(&mut self.my_bio).desired_rows(3).char_limit(500).desired_width(f32::INFINITY));
                ui.add_space(4.0);
                ui.label(egui::RichText::new(tr("PRONOUNS")).small().strong().color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.my_pronouns).hint_text(tr("e.g. she/her, they/them")).char_limit(40).desired_width(220.0));
                ui.add_space(4.0);
                ui.label(egui::RichText::new(tr("NAME STYLE")).small().strong().color(MUTED));
                egui::ComboBox::from_id_source("name-font").selected_text(tr_font(self.my_card_edit.font)).show_ui(ui, |ui| {
                    for (i, _) in NAME_FONTS.iter().enumerate() {
                        let probe = CardInfo { font: i as u8, ..Default::default() };
                        ui.selectable_value(&mut self.my_card_edit.font, i as u8, styled_name(tr_font(i as u8), &probe, 15.0, TEXT));
                    }
                });
                ui.horizontal(|ui| {
                    let mut on = self.my_card_edit.color.is_some();
                    if ui.checkbox(&mut on, tr("Name colour")).changed() { self.my_card_edit.color = on.then_some([0xf0, 0xb2, 0x32]); }
                    if let Some(c) = &mut self.my_card_edit.color { ui.color_edit_button_srgb(c); }
                    for preset in [[0xf2, 0x3f, 0x43], [0xf0, 0xb2, 0x32], [0x23, 0xa5, 0x5a], [0x00, 0xa8, 0xfc], [0x9b, 0x59, 0xb6], [0xeb, 0x45, 0x9e]] {
                        let (r, resp) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                        ui.painter().circle_filled(r.center(), 8.0, hex(preset));
                        if resp.clicked() { self.my_card_edit.color = Some(preset); }
                    }
                });
                ui.add_space(6.0);
                ui.label(egui::RichText::new(tr("PICTURES")).small().strong().color(MUTED));
                ui.label(egui::RichText::new(trf("PNG, JPEG, WebP or animated GIF, up to {kb} KB each. Big still images are shrunk for you.", &[("kb", &(reaper_core::protocol::MAX_CARD_IMAGE / 1024).to_string())])).small().color(DIM));
                for (banner, label) in [(false, tr("Profile picture")), (true, tr("Banner"))] {
                    ui.horizontal(|ui| {
                        ui.label(label);
                        if ui.button(tr("Choose…")).clicked() {
                            // Desktop answers right away; phones open their own picker and the result
                            // arrives later via poll_picks (PickFor::Avatar / Banner).
                            match crate::platform::start_pick(crate::platform::PickKind::Image, &tr("Choose an image")) {
                                Some(Some(p)) => self.apply_profile_pic(node, banner, &p),
                                Some(None) => {}
                                None => self.picking = Some(if banner { crate::account_ui::PickFor::Banner } else { crate::account_ui::PickFor::Avatar }),
                            }
                        }
                        let has = if banner { self.my_banner_key.is_some() } else { self.my_avatar_key.is_some() };
                        if has && ui.button(tr("Remove")).clicked() { let _ = node.set_picture(banner, None); self.refresh_my_pics(node); }
                    });
                }
                // Small device: having just set a picture from a downloaded file, offer to delete that
                // source to save space (or keep it).
                let erase_id = egui::Id::new("erase-pic");
                if let Some(path) = ui.ctx().data(|d| d.get_temp::<std::path::PathBuf>(erase_id)) {
                    egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                        ui.label(egui::RichText::new(trf("Free up space by erasing \"{name}\" from your downloads?", &[("name", &path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())])).small());
                        ui.horizontal(|ui| {
                            if ui.button(tr("Erase it")).clicked() { let _ = std::fs::remove_file(&path); ui.ctx().data_mut(|d| d.remove::<std::path::PathBuf>(erase_id)); }
                            if ui.button(tr("Keep it")).clicked() { ui.ctx().data_mut(|d| d.remove::<std::path::PathBuf>(erase_id)); }
                        });
                    });
                }
                ui.add_space(8.0);
                if ui.add(egui::Button::new(egui::RichText::new(tr("Save profile")).color(Color32::WHITE)).fill(accent())).clicked() {
                    self.profile_msg = match node.update_profile(&self.my_name, &self.my_bio) {
                        Ok(()) => { node.set_pronouns(&self.my_pronouns); node.set_card(self.my_card_edit.clone()); self.my_card = node.my_card(); self.my_card_edit = self.my_card.clone(); self.my_tag = node.my_tag(); tr("Saved and sent to your friends.").into() }
                        Err(e) => e.to_string(),
                    };
                }
                if !self.profile_msg.is_empty() { ui.label(egui::RichText::new(&self.profile_msg).small()); }
            });
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(tr("PREVIEW")).small().strong().color(MUTED));
                egui::Frame::none().fill(RAIL).rounding(10.0).inner_margin(12.0).show(ui, |ui| {
                    ui.set_width(220.0);
                    let me = node.my_id();
                    let name = self.my_name.clone();
                    ui.horizontal(|ui| {
                        let _ = self.face_plain(ui, node, me, &name, 56.0, Some(self.my_status), RAIL);
                        ui.vertical(|ui| {
                            ui.label(styled_name(&name, &self.my_card_edit, 18.0, BRIGHT).strong());
                            if !self.my_card_edit.status_text.is_empty() { ui.label(egui::RichText::new(&self.my_card_edit.status_text).small().color(TEXT)); }
                        });
                    });
                    if ui.link(tr("Open my profile card")).clicked() { let at = ui.min_rect().right_top(); self.open_profile(me, at); }
                });
            });
        });
    }

    pub fn refresh_my_pics(&mut self, node: &Node) {
        let me = node.my_id();
        self.my_avatar_key = node.picture(me, false).map(|b| reaper_node::image_key(&b));
        self.my_banner_key = node.picture(me, true).map(|b| reaper_node::image_key(&b));
        self.pics.retain(|(id, _), _| *id != me);
    }

    /// A chosen profile picture/banner (from the desktop dialog or a phone's picker): shrink it, set
    /// it, and offer to free the source on small devices. Shared by the button and the phone poll.
    pub(crate) fn apply_profile_pic(&mut self, node: &Node, banner: bool, p: &std::path::Path) {
        match prepare_picture(p, banner) {
            Ok(b) => match node.set_picture(banner, Some(b)) {
                Ok(()) => {
                    self.refresh_my_pics(node);
                    self.profile_msg = tr("Saved and sent to your friends.").into();
                    // Small device: offer to free the source image if it's in downloads.
                    if node.is_small_device() && in_downloads(node, p) { self.ctx.data_mut(|d| d.insert_temp(egui::Id::new("erase-pic"), p.to_path_buf())); }
                }
                Err(e) => self.profile_msg = e.to_string(),
            },
            Err(e) => self.profile_msg = e,
        }
    }
}

/// Is this file inside my downloads folder? (So erasing it just reclaims a downloaded copy.)
fn in_downloads(node: &Node, p: &std::path::Path) -> bool {
    let dl = node.settings().attachments_dir;
    match (p.canonicalize(), dl.canonicalize()) { (Ok(p), Ok(d)) => p.starts_with(d), _ => false }
}

fn tr_font(i: u8) -> &'static str {
    match NAME_FONTS.get(i as usize).map(|f| f.0).unwrap_or("Default") {
        "Serif" => tr("Serif"), "Mono" => tr("Mono"), "Script" => tr("Script"), "Handwritten" => tr("Handwritten"),
        "Comic" => tr("Comic"), "Bold" => tr("Bold"), "Elegant" => tr("Elegant"), _ => tr("Default"),
    }
}

/// Read a picture for the profile. GIFs are kept as they are (animation); other images are shrunk
/// to a sensible size and re-encoded so they fit.
pub fn prepare_picture(path: &std::path::Path, banner: bool) -> Result<Vec<u8>, String> {
    let max = reaper_core::protocol::MAX_CARD_IMAGE;
    let raw = std::fs::read(path).map_err(|e| e.to_string())?;
    if raw.starts_with(b"GIF") {
        if raw.len() > max { return Err(trf("That GIF is too big ({size}). The limit is {max} KB.", &[("size", &crate::widgets::human_size(raw.len() as u64)), ("max", &(max / 1024).to_string())])); }
        return Ok(raw);
    }
    let img = image::load_from_memory(&raw).map_err(|e| e.to_string())?;
    let (w, h) = if banner { (960, 384) } else { (512, 512) };
    let img = if img.width() > w || img.height() > h { img.thumbnail(w, h) } else { img };
    for q in [90u8, 80, 70, 55, 40] {
        let mut out = vec![];
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q);
        if img.to_rgb8().write_with_encoder(enc).is_ok() && out.len() <= max { return Ok(out); }
    }
    Err(tr("Couldn't make that picture small enough.").into())
}

#[allow(dead_code)]
fn _u(_: Align2) {}
