//! Small reusable pieces: avatars, badges, QR codes, link text, link-preview cards, inline images.
use crate::i18n::{tr, trf};
use crate::{anim, player, theme::*};
use eframe::egui::{self, Align2, Color32, FontId, Rounding, Sense, Stroke, Vec2};
use reaper_core::linkpreview::{self, LinkPreview, MediaKind};
use reaper_core::presence::Status;
use reaper_core::settings::Settings;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Round avatar with an optional status dot. Falls back to a coloured initial.
pub fn avatar(ui: &mut egui::Ui, size: f32, name: &str, color: Color32, status: Option<Status>, ring: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let p = ui.painter();
    p.circle_filled(rect.center(), size / 2.0, color);
    p.text(rect.center(), Align2::CENTER_CENTER, name.chars().next().unwrap_or('?').to_uppercase().to_string(), FontId::proportional(size * 0.45), Color32::WHITE);
    if let Some(s) = status { status_dot(p, rect, size, s, ring); }
    resp
}

/// The little presence dot at the bottom-right of an avatar.
pub fn status_dot(p: &egui::Painter, rect: egui::Rect, size: f32, s: Status, ring: Color32) {
    let c = rect.right_bottom() - Vec2::splat(size * 0.14);
    p.circle_filled(c, size * 0.2, ring);
    match s {
        Status::Idle => { p.circle_filled(c, size * 0.14, IDLE); p.circle_filled(c - Vec2::new(size * 0.06, size * 0.06), size * 0.08, ring); }
        Status::DoNotDisturb => { p.circle_filled(c, size * 0.14, DND); p.rect_filled(egui::Rect::from_center_size(c, Vec2::new(size * 0.16, size * 0.05)), 1.0, ring); }
        Status::Online => { p.circle_filled(c, size * 0.14, GREEN); }
        _ => { p.circle_filled(c, size * 0.14, OFFLINE); p.circle_filled(c, size * 0.07, ring); }
    }
}

/// Red pill with a number (Discord's unread/mention badge).
pub fn badge(ui: &mut egui::Ui, n: usize) {
    let txt = if n > 99 { "99+".to_string() } else { n.to_string() };
    let w = 8.0 + 7.0 * txt.len() as f32;
    let (r, _) = ui.allocate_exact_size(Vec2::new(w.max(18.0), 16.0), Sense::hover());
    ui.painter().rect_filled(r, Rounding::same(8.0), DND);
    ui.painter().text(r.center(), Align2::CENTER_CENTER, txt, FontId::proportional(11.0), Color32::WHITE);
}
pub fn badge_at(p: &egui::Painter, at: egui::Pos2, n: usize, ring: Color32) {
    let txt = if n > 99 { "99+".to_string() } else { n.to_string() };
    let w = (8.0 + 7.0 * txt.len() as f32).max(18.0);
    let r = egui::Rect::from_center_size(at, Vec2::new(w, 16.0));
    p.rect_filled(r.expand(3.0), Rounding::same(11.0), ring);
    p.rect_filled(r, Rounding::same(8.0), DND);
    p.text(r.center(), Align2::CENTER_CENTER, txt, FontId::proportional(11.0), Color32::WHITE);
}

pub fn status_label(s: Status) -> &'static str {
    match s { Status::Online => tr("Online"), Status::Idle => tr("Idle"), Status::DoNotDisturb => tr("Do Not Disturb"), Status::Invisible => tr("Invisible"), Status::Offline => tr("Offline") }
}

pub fn qr(ui: &mut egui::Ui, m: &[Vec<bool>], px: f32) {
    let n = m.len() as f32;
    let (r, _) = ui.allocate_exact_size(Vec2::splat((n + 8.0) * px), Sense::hover());
    ui.painter().rect_filled(r, 4.0, Color32::WHITE);
    for (y, row) in m.iter().enumerate() { for (x, &d) in row.iter().enumerate() {
        if d { ui.painter().rect_filled(egui::Rect::from_min_size(r.min + Vec2::new((x as f32 + 4.0) * px, (y as f32 + 4.0) * px), Vec2::splat(px)), 0.0, Color32::BLACK); }
    } }
}

/// Links in message text: `http(s)://...` plus bare `www.example.com/...`. Returns (text as written, URL to open).
pub fn find_links(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = linkpreview::extract_urls(text).into_iter().map(|u| (u.clone(), u)).collect();
    for tok in text.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"' || c == '(' || c == ')') {
        let lower = tok.to_ascii_lowercase();
        // A bare onion address (without a port: those are for other programs).
        let site = tok.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | ']' | '}'));
        if let Some(host) = site.split('/').next().and_then(|h| h.strip_suffix(".onion")) {
            let host = host.rsplit('.').next().unwrap_or("");
            if host.len() == 56 && host.chars().all(|c| c.is_ascii_alphanumeric()) && !out.iter().any(|(t, _)| t == site) { out.push((site.to_string(), format!("http://{site}"))); }
            continue;
        }
        let Some(start) = lower.find("www.") else { continue };
        if lower[..start].contains("://") || (start > 0 && !tok[..start].ends_with(|c: char| !c.is_alphanumeric())) { continue; }
        let mut u = &tok[start..];
        while let Some(c) = u.chars().last() { if matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | ']' | '}') { u = &u[..u.len() - c.len_utf8()]; } else { break; } }
        let host = u.split('/').next().unwrap_or("");
        if host.len() > 6 && host[4..].contains('.') && !out.iter().any(|(t, _)| t == u) { out.push((u.to_string(), format!("https://{u}"))); }
    }
    out
}

/// Message text with clickable links (open in the browser) and highlighted @mentions.
pub fn rich_text(ui: &mut egui::Ui, text: &str) {
    let links = find_links(text);
    let has_at = text.contains('@');
    if links.is_empty() && !has_at { ui.add(egui::Label::new(egui::RichText::new(text).color(TEXT)).wrap(true)); return; }
    // Split the text into (piece, Some(url) if it's a link), in order.
    let mut pieces: Vec<(&str, Option<&str>)> = vec![];
    let mut rest = text;
    loop {
        let next = links.iter().filter_map(|(t, u)| rest.find(t.as_str()).map(|i| (i, t, u))).min_by_key(|x| x.0);
        let Some((i, t, u)) = next else { break };
        if i > 0 { pieces.push((&rest[..i], None)); }
        pieces.push((&rest[i..i + t.len()], Some(u.as_str())));
        rest = &rest[i + t.len()..];
    }
    if !rest.is_empty() { pieces.push((rest, None)); }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (piece, url) in pieces {
            if let Some(url) = url {
                let r = ui.add(egui::Label::new(egui::RichText::new(piece).color(LINK).underline()).sense(Sense::click())).on_hover_text(url);
                if r.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
                if r.clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(url)); }
                if r.middle_clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(url)); }
                r.context_menu(|ui| {
                    if ui.button(tr("Open link")).clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(url)); ui.close_menu(); }
                    if ui.button(tr("Copy link")).clicked() { ui.ctx().copy_text(url.to_string()); ui.close_menu(); }
                });
                continue;
            }
            // @words get a highlight; everything else keeps its spacing and line breaks.
            let mut first = true;
            for word in piece.split(' ') {
                if !first { ui.label(" "); }
                first = false;
                if word.starts_with('@') && word.chars().count() > 1 {
                    ui.label(egui::RichText::new(word).color(Color32::from_rgb(0xc9, 0xcd, 0xfb)).background_color(Color32::from_rgba_unmultiplied(0x58, 0x65, 0xf2, 0x50)));
                } else if !word.is_empty() { ui.label(egui::RichText::new(word).color(TEXT)); }
            }
        }
    });
}

/// Group consecutive items that `same(previous, next)` says are repeats: (first index, how many).
pub fn runs(len: usize, same: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(len);
    for i in 0..len {
        match out.last_mut() { Some((f, n)) if same(*f + *n - 1, i) => *n += 1, _ => out.push((i, 1)) }
    }
    out
}

/// "*12" next to a message that was sent 12 times in a row (hover: when).
pub fn repeat_badge(ui: &mut egui::Ui, n: usize, first: u64, last: u64) {
    ui.label(egui::RichText::new(format!("*{n}")).small().strong().color(Color32::WHITE).background_color(ACTIVE))
        .on_hover_text(trf("Sent {n} times in a row ({first} – {last})", &[("n", &n.to_string()), ("first", &when(first)), ("last", &when(last))]));
}

/// Run `add` with a click-sensing background behind it (for right-click menus on a whole row).
/// The background is registered BEFORE the contents, so links, buttons and images inside stay
/// clickable (egui gives clicks to whatever was added last). Uses last frame's size.
pub fn row_behind(ui: &mut egui::Ui, id: egui::Id, add: impl FnOnce(&mut egui::Ui)) -> egui::Response { row_impl(ui, id, add, false) }
/// A row whose right-click menu opens anywhere on it, names and labels included (selectable
/// labels would otherwise take the click). For user lists.
pub fn row_behind_menu(ui: &mut egui::Ui, id: egui::Id, add: impl FnOnce(&mut egui::Ui)) -> egui::Response { row_impl(ui, id, add, true) }
fn row_impl(ui: &mut egui::Ui, id: egui::Id, add: impl FnOnce(&mut egui::Ui), menu_anywhere: bool) -> egui::Response {
    let key = id.with("row-rect");
    let prev: Option<egui::Rect> = ui.ctx().data(|d| d.get_temp(key));
    let top = ui.next_widget_position();
    // The row spans the whole list width (highlight and click area), not just its contents.
    let full = |r: egui::Rect, ui: &egui::Ui| egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), r.y_range());
    let bg = prev.map(|r| ui.interact(full(egui::Rect::from_min_size(top, r.size()), ui), id, Sense::click()));
    // Hover highlight, like Discord: a slot reserved BEFORE the row (so it's behind it), filled in
    // after with the row's real size this frame (last frame's size is wrong when a row grows).
    let slot = ui.painter().add(egui::Shape::Noop);
    let r = ui.scope(add).response;
    let row = full(r.rect, ui);
    if ui.rect_contains_pointer(row) { ui.painter().set(slot, egui::Shape::rect_filled(row, 4.0, Color32::from_white_alpha(9))); }
    ui.ctx().data_mut(|d| d.insert_temp(key, r.rect));
    let mut out = bg.unwrap_or(r);
    if menu_anywhere && ui.rect_contains_pointer(row) && ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Secondary)) { out.clicked = true; }
    out
}

pub fn language_picker(ui: &mut egui::Ui, code: &mut String, on_change: impl FnOnce(&str)) {
    let cur = crate::i18n::LANGS.iter().find(|l| l.code == code.as_str()).map(|l| l.label()).unwrap_or("English".into());
    let mut changed = None;
    egui::ComboBox::from_id_source("lang-pick").selected_text(format!("🌐 {cur}")).show_ui(ui, |ui| {
        for l in crate::i18n::LANGS { if ui.selectable_label(code.as_str() == l.code, l.label()).clicked() { changed = Some(l.code); } }
    });
    if let Some(c) = changed { *code = c.to_string(); on_change(c); }
}

pub fn human_size(b: u64) -> String {
    let f = b as f64;
    if f >= 1e9 { format!("{:.2} GB", f / 1e9) } else if f >= 1e6 { format!("{:.1} MB", f / 1e6) } else if f >= 1e3 { format!("{:.0} KB", f / 1e3) } else { format!("{b} B") }
}

/// Message time in this PC's local time zone, Discord-style: "Today at 14:05", "Yesterday at 09:12", "2026-11-03 18:40".
pub fn when(ts: u64) -> String {
    use chrono::{Local, TimeZone};
    let Some(t) = Local.timestamp_opt(ts as i64, 0).single() else { return String::new() };
    let today = Local::now().date_naive();
    let clock = t.format("%H:%M").to_string();
    let d = t.date_naive();
    if d == today { trf("Today at {time}", &[("time", &clock)]) }
    else if today.pred_opt() == Some(d) { trf("Yesterday at {time}", &[("time", &clock)]) }
    else { t.format("%Y-%m-%d %H:%M").to_string() }
}
/// Full local date and time, for hover text.
pub fn when_full(ts: u64) -> String {
    use chrono::{Local, TimeZone};
    Local.timestamp_opt(ts as i64, 0).single().map(|t| t.format("%A %Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

// ---------------- inline images (attachments) ----------------

/// Textures for images on disk, loaded once and shrunk for display.
#[derive(Default)]
pub struct ImageCache { map: HashMap<PathBuf, Option<anim::Media>> }
impl ImageCache {
    pub fn get(&mut self, ctx: &egui::Context, p: &Path) -> Option<&anim::Media> {
        if !self.map.contains_key(p) {
            let m = std::fs::metadata(p).ok().filter(|m| m.len() <= 40 * 1024 * 1024).and_then(|_| std::fs::read(p).ok()).and_then(|b| {
                if b.starts_with(b"GIF") { return anim::Media::load(ctx, &p.display().to_string(), &b); }
                let img = image::load_from_memory(&b).ok()?.thumbnail(1280, 1280);
                let mut png = vec![];
                img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
                anim::Media::load(ctx, &p.display().to_string(), &png)
            });
            self.map.insert(p.to_path_buf(), m);
        }
        self.map.get(p).and_then(|m| m.as_ref())
    }
    pub fn forget(&mut self, p: &Path) { self.map.remove(p); }
}

// ---------------- link-preview cards ----------------

pub struct Card { pub p: LinkPreview, pub thumb: Option<anim::Media>, pub player: Option<player::Player>, pub err: String, pub asked: bool }

pub fn card_from(ctx: &egui::Context, p: &LinkPreview) -> Card {
    let seed = p.url.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let thumb = p.thumb.as_ref().and_then(|b| anim::Media::load(ctx, &format!("pv{seed}"), b))
        .or_else(|| (!matches!(p.media, MediaKind::None | MediaKind::Audio { .. })).then(|| placeholder_thumb(ctx, &p.url)).flatten());
    Card { p: p.clone(), thumb, player: None, err: String::new(), asked: false }
}

fn placeholder_thumb(ctx: &egui::Context, seed: &str) -> Option<anim::Media> {
    let h = seed.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let (w, ht) = (320u32, 180u32);
    let img = image::RgbaImage::from_fn(w, ht, |x, y| image::Rgba([(40 + (h & 0x3f) + x * 60 / w) as u8, (40 + ((h >> 6) & 0x3f) + y * 60 / ht) as u8, (90 + ((h >> 12) & 0x5f)) as u8, 255]));
    let mut png = vec![]; img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    anim::Media::load(ctx, &format!("thumb{h}"), &png)
}

/// A link-preview card. Returns true when the user asked for fullscreen video.
/// `fullscreen`: this card's video is showing fullscreen right now (don't draw it here).
pub fn card_ui(ui: &mut egui::Ui, c: &mut Card, settings: &Settings, fullscreen: bool) -> bool {
    let ctx = ui.ctx().clone();
    let width = ui.available_width().min(420.0);
    let mut want_full = false;
    egui::Frame::none().fill(SIDEBAR).rounding(Rounding::same(6.0)).inner_margin(egui::Margin { left: 12.0, right: 12.0, top: 8.0, bottom: 10.0 })
        .stroke(Stroke::new(1.0_f32, RAIL)).show(ui, |ui| {
            ui.set_width(width - 24.0);
            if let Some(site) = &c.p.site { ui.label(egui::RichText::new(site).small().color(MUTED)); }
            if let Some(t) = &c.p.title { ui.hyperlink_to(egui::RichText::new(t).strong().color(LINK), &c.p.url); }
            if let Some(d) = &c.p.description { ui.label(egui::RichText::new(d).small()); }
            let (w, h) = (((width - 24.0) as usize) & !1, (((width - 24.0) * 9.0 / 16.0) as usize) & !1);
            match c.p.media.clone() {
                MediaKind::Video { src, .. } if settings.link_previews.inline_video => {
                    want_full = remote_video_box(ui, &ctx, c, player::MediaSrc::Url(src), w, h, fullscreen);
                }
                MediaKind::Embed { .. } if settings.link_previews.inline_video => {
                    let page = c.p.url.clone();
                    want_full = remote_video_box(ui, &ctx, c, player::MediaSrc::Page(page), w, h, fullscreen);
                }
                MediaKind::Audio { .. } | MediaKind::None => {}
                other => {
                    if let Some(t) = &c.thumb {
                        let tex = t.texture(&ctx, settings.gif_autoplay != reaper_core::settings::GifAutoplay::Never);
                        let sz = tex.size_vec2(); let k = ((width - 24.0) / sz.x).min(1.0);
                        let resp = ui.add(egui::Image::new((tex.id(), sz * k)).rounding(4.0).sense(Sense::click()));
                        if matches!(other, MediaKind::Embed { .. }) {
                            play_badge(ui, resp.rect);
                            if resp.on_hover_text(tr("Opens in your browser")).clicked() { ctx.open_url(egui::OpenUrl::new_tab(&c.p.url)); }
                        } else if resp.clicked() { ctx.open_url(egui::OpenUrl::new_tab(&c.p.url)); }
                    }
                }
            }
        });
    ui.add_space(4.0);
    want_full
}

pub fn play_badge(ui: &egui::Ui, r: egui::Rect) {
    ui.painter().circle_filled(r.center(), 26.0, Color32::from_black_alpha(170));
    ui.painter().text(r.center() + Vec2::new(2.0, 0.0), Align2::CENTER_CENTER, "▶", FontId::proportional(26.0), Color32::WHITE);
}

/// A playing video inline: picture (click = pause, double-click = fullscreen) and controls.
/// Ok((fullscreen wanted, stop wanted)) or the player's error.
pub fn player_ui(ui: &mut egui::Ui, pl: &mut player::Player, w: usize, h: usize) -> Result<(bool, bool), String> {
    let ctx = ui.ctx().clone();
    pl.resize(w, h);
    let mut full = false;
    let size = Vec2::new(w as f32, h as f32);
    let (paused, ready) = (pl.paused || pl.finished(), pl.ready());
    match pl.poll(&ctx)? {
        Some(tex) => {
            let r = ui.add(egui::Image::new((tex.id(), size)).rounding(6.0).sense(Sense::click()));
            if r.double_clicked() { full = true; } else if r.clicked() { pl.toggle(); }
            if paused { play_badge(ui, r.rect); }
        }
        None => {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(rect, 6.0, Color32::BLACK);
            ui.put(egui::Rect::from_center_size(rect.center(), Vec2::splat(32.0)), egui::Spinner::new());
            ui.painter().text(rect.center() + Vec2::new(0.0, 30.0), Align2::CENTER_CENTER, if ready { tr("Starting…") } else { tr("Loading video…") }, FontId::proportional(12.0), MUTED);
        }
    }
    ctx.request_repaint_after(std::time::Duration::from_millis(33));
    let (f, stop) = player::controls(ui, pl, w as f32);
    Ok((full || f, stop))
}

/// Video from a website (link preview). Asks first, because it isn't fetched over Tor.
/// Returns true when fullscreen was requested.
fn remote_video_box(ui: &mut egui::Ui, ctx: &egui::Context, c: &mut Card, src: player::MediaSrc, w: usize, h: usize, fullscreen: bool) -> bool {
    if fullscreen && c.player.is_some() {
        ui.label(egui::RichText::new(tr("Playing fullscreen (Esc to exit)")).small().color(MUTED));
        return false;
    }
    if let Some(p) = c.player.as_mut() {
        match player_ui(ui, p, w, h) {
            Ok((full, stop)) => { if stop { c.player = None; } return full; }
            Err(e) => { c.err = e; c.player = None; }
        }
        return false;
    }
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w as f32, h as f32), Sense::click());
    match &c.thumb { Some(t) => { ui.painter().image(t.texture(ctx, false).id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE); } None => { ui.painter().rect_filled(rect, 4.0, RAIL); } }
    play_badge(ui, rect);
    let resp = resp.on_hover_text(tr("Play here"));
    if resp.hovered() { ctx.set_cursor_icon(egui::CursorIcon::PointingHand); }
    if !c.err.is_empty() {
        ui.colored_label(DND, format!("{}: {}", tr("Can't play inline"), c.err));
        if ui.link(tr("Open in browser")).clicked() { ctx.open_url(egui::OpenUrl::new_tab(&c.p.url)); }
    }
    if resp.clicked() { c.asked = true; c.err.clear(); }
    if c.asked {
        ui.label(egui::RichText::new(trf("This plays straight from {site}, so that site will see your IP address.", &[("site", c.p.site.as_deref().unwrap_or("the website"))])).small().color(IDLE));
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new(egui::RichText::new(tr("Play")).color(Color32::WHITE)).fill(accent())).clicked() {
                match player::Player::start(ctx, src.clone(), w, h, Some(None)) { Ok(p) => { c.player = Some(p); c.asked = false; } Err(e) => { c.err = e; c.asked = false; } }
            }
            if ui.button(tr("Cancel")).clicked() { c.asked = false; }
            if ui.link(tr("Open in browser")).clicked() { ctx.open_url(egui::OpenUrl::new_tab(&c.p.url)); c.asked = false; }
        });
    }
    false
}

/// Server icon (image, or initials on a rounded square).
pub fn server_icon(ui: &mut egui::Ui, tex: Option<&egui::TextureHandle>, name: &str, size: f32, selected: bool) -> egui::Response {
    // click_and_drag so the rail can drag icons to reorder them (clicks still open the server).
    let (r, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click_and_drag());
    let round = if selected || resp.hovered() { size * 0.3 } else { size / 2.0 };
    match tex {
        Some(t) => { let mut shape = egui::epaint::RectShape::filled(r, Rounding::same(round), Color32::WHITE); shape.fill_texture_id = t.id(); shape.uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)); ui.painter().add(shape); }
        None => {
            ui.painter().rect_filled(r, Rounding::same(round), if selected || resp.hovered() { accent() } else { ACTIVE });
            let initials: String = name.split_whitespace().filter_map(|w| w.chars().next()).take(3).collect();
            ui.painter().text(r.center(), Align2::CENTER_CENTER, initials, FontId::proportional(size * 0.34), BRIGHT);
        }
    }
    resp
}
