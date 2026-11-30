//! Discord-style dark palette. The accent colour and the chat background come from Settings > Appearance.
use eframe::egui::{self, Color32, Rounding, Stroke};
use std::sync::atomic::{AtomicU32, Ordering};

pub const RAIL: Color32 = Color32::from_rgb(0x1e, 0x1f, 0x22);
pub const SIDEBAR: Color32 = Color32::from_rgb(0x2b, 0x2d, 0x31);
pub const CHAT: Color32 = Color32::from_rgb(0x31, 0x33, 0x38);
pub const HOVER: Color32 = Color32::from_rgb(0x35, 0x37, 0x3c);
pub const ACTIVE: Color32 = Color32::from_rgb(0x40, 0x42, 0x49);
pub const TEXT: Color32 = Color32::from_rgb(0xdb, 0xde, 0xe1);
pub const BRIGHT: Color32 = Color32::from_rgb(0xf2, 0xf3, 0xf5);
pub const MUTED: Color32 = Color32::from_rgb(0x94, 0x9b, 0xa4);
pub const DIM: Color32 = Color32::from_rgb(0x6d, 0x6f, 0x78);
pub const GREEN: Color32 = Color32::from_rgb(0x23, 0xa5, 0x5a);
pub const IDLE: Color32 = Color32::from_rgb(0xf0, 0xb2, 0x32);
pub const DND: Color32 = Color32::from_rgb(0xf2, 0x3f, 0x43);
pub const OFFLINE: Color32 = Color32::from_rgb(0x80, 0x84, 0x8e);
pub const LINK: Color32 = Color32::from_rgb(0x00, 0xa8, 0xfc);
pub const MENTION_BG: Color32 = Color32::from_rgba_premultiplied(0x44, 0x3a, 0x1c, 0x60);

static ACCENT: AtomicU32 = AtomicU32::new(0x5865f2);

pub fn accent() -> Color32 { let v = ACCENT.load(Ordering::Relaxed); Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8) }

pub fn apply(ctx: &egui::Context, accent_rgb: [u8; 3], scale: f32) {
    ACCENT.store(((accent_rgb[0] as u32) << 16) | ((accent_rgb[1] as u32) << 8) | accent_rgb[2] as u32, Ordering::Relaxed);
    let a = accent();
    let mut v = egui::Visuals::dark();
    v.panel_fill = CHAT;
    v.window_fill = SIDEBAR;
    v.extreme_bg_color = RAIL; // text inputs
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = a;
    v.hyperlink_color = Color32::from_rgb(0x00, 0xa8, 0xfc);
    v.window_stroke = Stroke::new(1.0_f32, RAIL);
    v.window_rounding = Rounding::same(8.0);
    v.widgets.noninteractive.bg_fill = SIDEBAR;
    v.widgets.inactive.bg_fill = ACTIVE;
    v.widgets.inactive.weak_bg_fill = ACTIVE;
    v.widgets.hovered.bg_fill = HOVER;
    v.widgets.hovered.weak_bg_fill = HOVER;
    v.widgets.active.bg_fill = a;
    v.widgets.active.weak_bg_fill = a;
    for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.noninteractive] {
        w.rounding = Rounding::same(4.0);
    }
    ctx.set_visuals(v);
    let s = scale.clamp(0.75, 1.75);
    if (ctx.zoom_factor() - s).abs() > 0.01 { ctx.set_zoom_factor(s); }
}

pub fn status_color(s: reaper_core::presence::Status) -> Color32 {
    use reaper_core::presence::Status;
    match s { Status::Online => GREEN, Status::Idle => IDLE, Status::DoNotDisturb => DND, _ => OFFLINE }
}

pub fn hex(c: [u8; 3]) -> Color32 { Color32::from_rgb(c[0], c[1], c[2]) }
