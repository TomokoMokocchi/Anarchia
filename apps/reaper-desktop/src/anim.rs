//! Animated avatars/banners. GIF (and animated WebP/APNG via `image`) are free
//! for everyone. Respects the user's `GifAutoplay` setting.
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::{codecs::gif::GifDecoder, AnimationDecoder};
use std::io::Cursor;
use std::time::Duration;

pub struct Media {
    frames: Vec<(TextureHandle, Duration)>,
    total: Duration,
}

impl Media {
    pub fn load(ctx: &egui::Context, name: &str, bytes: &[u8]) -> Option<Media> {
        let mut frames = vec![];
        if bytes.starts_with(b"GIF") {
            let dec = GifDecoder::new(Cursor::new(bytes)).ok()?;
            for (i, f) in dec.into_frames().enumerate().take(600) {
                let f = f.ok()?;
                let (n, d) = f.delay().numer_denom_ms();
                let ms = (n / d.max(1)).max(20) as u64; // browsers clamp tiny delays too
                frames.push((tex(ctx, &format!("{name}{i}"), f.into_buffer()), Duration::from_millis(ms)));
            }
        } else {
            let img = image::load_from_memory(bytes).ok()?.to_rgba8();
            frames.push((tex(ctx, name, img), Duration::from_secs(3600)));
        }
        let total = frames.iter().map(|f| f.1).sum();
        (!frames.is_empty()).then_some(Media { frames, total })
    }
    pub fn is_animated(&self) -> bool { self.frames.len() > 1 }
    /// `play=false` shows the first frame (setting = Never, or OnHover and not hovered).
    pub fn texture(&self, ctx: &egui::Context, play: bool) -> &TextureHandle {
        if !play || !self.is_animated() { return &self.frames[0].0; }
        let t = ctx.input(|i| i.time);
        let mut at = Duration::from_secs_f64(t % self.total.as_secs_f64().max(0.001));
        for (tex, d) in &self.frames {
            if at < *d { ctx.request_repaint_after(*d - at); return tex; }
            at -= *d;
        }
        &self.frames[0].0
    }
}

fn tex(ctx: &egui::Context, name: &str, img: image::RgbaImage) -> TextureHandle {
    let size = [img.width() as usize, img.height() as usize];
    ctx.load_texture(name, ColorImage::from_rgba_unmultiplied(size, img.as_raw()), TextureOptions::LINEAR)
}
