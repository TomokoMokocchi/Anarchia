//! Webcams on Linux, straight from the kernel's video interface (V4L2).
//!
//! A webcam shows up as several /dev/video* entries with the same name, and only one of them gives
//! pictures (the others carry its measurements). So: only entries that give pictures are listed, and
//! opening one tries its formats until a picture really arrives.
use image::RgbaImage;
use std::time::Duration;
use v4l::buffer::Type;
use v4l::capability::Flags;
use v4l::framesize::FrameSizeEnum;
use v4l::io::traits::CaptureStream;
use v4l::prelude::MmapStream;
use v4l::video::{capture::Parameters, Capture};
use v4l::{Device, Format, FourCC};

/// What `decode` reads, best first (compressed needs the least from the USB port).
const FORMATS: [&[u8; 4]; 9] = [b"MJPG", b"JPEG", b"YUYV", b"NV12", b"UYVY", b"YU12", b"RGB3", b"BGR3", b"GREY"];
const WANT: (u32, u32) = (640, 480);

/// (number of /dev/videoN, name), only those that give pictures Anarchia can read.
pub fn list() -> Vec<(usize, String)> {
    let mut all: Vec<(usize, String)> = v4l::context::enum_devices().iter().filter_map(|n| {
        // (A name cut off in the middle of a letter makes the library panic.)
        let i = std::panic::catch_unwind(|| n.index()).ok()?;
        usable(i).then(|| (i, n.name().unwrap_or_else(|| format!("Camera {i}"))))
    }).collect();
    all.sort();
    // Two of the same model: tell them apart.
    let names: Vec<String> = all.iter().map(|c| c.1.clone()).collect();
    for (i, c) in all.iter_mut().enumerate() {
        let before = names[..i].iter().filter(|n| **n == c.1).count();
        if before > 0 { c.1 = format!("{} ({})", c.1, before + 1); }
    }
    all
}
fn usable(i: usize) -> bool {
    std::panic::catch_unwind(|| {
        let Ok(d) = Device::new(i) else { return false };
        d.query_caps().map_or(false, |c| c.capabilities.contains(Flags::VIDEO_CAPTURE | Flags::STREAMING)) && !formats(&d).is_empty()
    }).unwrap_or(false)
}
fn formats(d: &Device) -> Vec<FourCC> {
    let has: Vec<[u8; 4]> = d.enum_formats().unwrap_or_default().iter().map(|f| f.fourcc.repr).collect();
    FORMATS.iter().filter(|f| has.contains(*f)).map(|f| FourCC::new(f)).collect()
}
/// The size nearest to what we send; smaller ones only when there's nothing else.
fn best_size(sizes: impl Iterator<Item = (u32, u32)>) -> Option<(u32, u32)> {
    sizes.min_by_key(|(w, h)| ((*w < 320 || *h < 240) as u64, (*w as i64 * *h as i64 - WANT.0 as i64 * WANT.1 as i64).unsigned_abs()))
}

pub struct Cam { stream: MmapStream<'static>, _dev: Device, fmt: Format }

impl Cam {
    pub fn open(index: usize) -> Result<Cam, String> {
        let mut err = String::from("it offers no pictures Anarchia can read");
        let dev = Device::new(index).map_err(|e| e.to_string())?;
        let fmts = formats(&dev);
        drop(dev);
        // (Still held by the preview that was just closed: give it a moment.)
        for _ in 0..6 {
            for f in &fmts {
                match Self::open_as(index, *f) { Ok(c) => return Ok(c), Err(e) => err = format!("{f}: {e}") }
                if err.contains("(os error 16)") { break; }
            }
            if !err.contains("(os error 16)") { break; }
            std::thread::sleep(Duration::from_millis(400));
        }
        Err(err)
    }
    fn open_as(index: usize, f: FourCC) -> Result<Cam, String> {
        let dev = Device::new(index).map_err(|e| e.to_string())?;
        let sizes = dev.enum_framesizes(f).unwrap_or_default();
        let (w, h) = best_size(sizes.iter().map(|s| match &s.size {
            FrameSizeEnum::Discrete(d) => (d.width, d.height),
            FrameSizeEnum::Stepwise(s) => (WANT.0.clamp(s.min_width, s.max_width.max(s.min_width)), WANT.1.clamp(s.min_height, s.max_height.max(s.min_height))),
        })).unwrap_or(WANT);
        // (The camera answers with what it really does.)
        let fmt = dev.set_format(&Format::new(w, h, f)).map_err(|e| e.to_string())?;
        if fmt.fourcc != f { return Err(format!("it switched to {}", fmt.fourcc)); }
        let _ = dev.set_params(&Parameters::with_fps(30)); // some can't be told: their own rate is fine
        let mut stream = MmapStream::with_buffers(&dev, Type::VideoCapture, 4).map_err(|e| e.to_string())?;
        stream.set_timeout(Duration::from_secs(4));
        let mut c = Cam { stream, _dev: dev, fmt };
        // The first few may be empty or cut off.
        for _ in 0..20 { if c.next(true)?.is_some() { return Ok(c); } }
        Err("its pictures can't be read".into())
    }
    /// The next picture (None: skipped, or damaged on the way).
    pub fn next(&mut self, wanted: bool) -> Result<Option<RgbaImage>, String> {
        let f = self.fmt;
        let (b, meta) = self.stream.next().map_err(|e| if e.kind() == std::io::ErrorKind::TimedOut { "no picture arrives".to_string() } else { e.to_string() })?;
        if !wanted { return Ok(None); }
        let n = if meta.bytesused > 0 { (meta.bytesused as usize).min(b.len()) } else { b.len() };
        Ok(decode(&f.fourcc.repr, f.width as usize, f.height as usize, f.stride as usize, &b[..n]))
    }
}

fn decode(f: &[u8; 4], w: usize, h: usize, stride: usize, b: &[u8]) -> Option<RgbaImage> {
    use super::media::yuv;
    if matches!(f, b"MJPG" | b"JPEG") { return image::load_from_memory_with_format(b, image::ImageFormat::Jpeg).ok().map(|i| i.to_rgba8()); }
    let per = match f { b"YUYV" | b"UYVY" => 2, b"RGB3" | b"BGR3" => 3, _ => 1 };
    let st = stride.max(w * per);
    let need = match f { b"NV12" => st * h + st * (h / 2), b"YU12" => st * h + 2 * (st / 2) * (h / 2), _ => st * (h - 1) + w * per };
    if w < 2 || h < 2 || w % 2 == 1 || b.len() < need { return None; }
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = &b[y * st..];
        let cy = (y / 2).min(h / 2 - 1);
        for x in 0..w {
            let p = x & !1;
            let px = match f {
                b"YUYV" => yuv(row[x * 2], row[p * 2 + 1], row[p * 2 + 3]),
                b"UYVY" => yuv(row[x * 2 + 1], row[p * 2], row[p * 2 + 2]),
                b"NV12" => { let c = &b[st * h + cy * st + p..]; yuv(row[x], c[0], c[1]) }
                b"YU12" => { let (c, s) = (st * h, st / 2); let at = cy * s + x / 2; yuv(row[x], b[c + at], b[c + s * (h / 2) + at]) }
                b"RGB3" => [row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 255],
                b"BGR3" => [row[x * 3 + 2], row[x * 3 + 1], row[x * 3], 255],
                _ => [row[x], row[x], row[x], 255],
            };
            out.extend_from_slice(&px);
        }
    }
    RgbaImage::from_raw(w as u32, h as u32, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_format_gives_the_same_grey() {
        // 4x2, with rows padded to 8 (or 16) bytes.
        let grey = |i: Option<RgbaImage>| { let i = i.expect("decoded"); assert_eq!((i.width(), i.height()), (4, 2)); for p in i.pixels() { assert!((125..=132).contains(&p[0]) && p[0].abs_diff(p[2]) < 3, "{p:?}"); } };
        grey(decode(b"YUYV", 4, 2, 16, &[126, 128].repeat(16)));
        grey(decode(b"UYVY", 4, 2, 16, &[128, 126].repeat(16)));
        grey(decode(b"NV12", 4, 2, 8, &[vec![126; 16], vec![128; 8]].concat()));
        grey(decode(b"YU12", 4, 2, 8, &[vec![126; 16], vec![128; 8]].concat()));
        grey(decode(b"RGB3", 4, 2, 12, &[128; 24]));
        grey(decode(b"GREY", 4, 2, 8, &[128; 16]));
        assert!(decode(b"YUYV", 4, 2, 16, &[0; 10]).is_none(), "cut off");
    }
    #[test]
    fn sizes() {
        assert_eq!(best_size([(1920, 1080), (640, 480), (160, 120)].into_iter()), Some((640, 480)));
        assert_eq!(best_size([(1920, 1080), (1280, 720)].into_iter()), Some((1280, 720)));
        assert_eq!(best_size([(160, 120), (1920, 1080)].into_iter()), Some((1920, 1080)));
    }
}
