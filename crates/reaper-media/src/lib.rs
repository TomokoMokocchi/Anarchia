//! Codecs for calls. Capture (cpal mic, nokhwa camera, xcap screen) and playback
//! live in the app layer per platform; this crate is "pixels/PCM in, bytes out".
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use reaper_core::media::VideoTier;

pub struct Frame { pub w: u32, pub h: u32, pub rgb: Vec<u8> }

impl Frame {
    /// Box-average downscale to the tier's size (never upscales).
    pub fn fit(&self, tier: VideoTier) -> Frame {
        let (tw, th) = (tier.width().min(self.w) & !1, tier.height.min(self.h) & !1);
        if (tw, th) == (self.w, self.h) { return Frame { w: self.w, h: self.h, rgb: self.rgb.clone() }; }
        let mut out = vec![0u8; (tw * th * 3) as usize];
        for y in 0..th {
            let (y0, y1) = (y * self.h / th, ((y + 1) * self.h / th).max(y * self.h / th + 1));
            for x in 0..tw {
                let (x0, x1) = (x * self.w / tw, ((x + 1) * self.w / tw).max(x * self.w / tw + 1));
                let mut acc = [0u32; 3];
                for yy in y0..y1 { for xx in x0..x1 { let i = ((yy * self.w + xx) * 3) as usize; for c in 0..3 { acc[c] += self.rgb[i + c] as u32; } } }
                let n = (y1 - y0) * (x1 - x0);
                let o = ((y * tw + x) * 3) as usize;
                for c in 0..3 { out[o + c] = (acc[c] / n) as u8; }
            }
        }
        Frame { w: tw, h: th, rgb: out }
    }
}

/// Every frame is a standalone JPEG with 4:2:0 chroma: a lost/late frame can't
/// corrupt the next, which suits Tor's stalls and our drop-to-latest policy.
pub fn encode_video(f: &Frame, tier: VideoTier) -> Result<Vec<u8>, String> {
    let f = f.fit(tier);
    let mut out = Vec::with_capacity(32 * 1024);
    let mut enc = Encoder::new(&mut out, tier.quality);
    enc.set_sampling_factor(SamplingFactor::F_2_2); // 4:2:0
    enc.encode(&f.rgb, f.w as u16, f.h as u16, ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn decode_video(b: &[u8]) -> Result<Frame, String> {
    let mut d = jpeg_decoder::Decoder::new(b);
    let px = d.decode().map_err(|e| e.to_string())?;
    let i = d.info().ok_or("no info")?;
    if i.pixel_format != jpeg_decoder::PixelFormat::RGB24 { return Err("unexpected pixel format".into()); }
    if i.width as u32 > 4096 || i.height as u32 > 4096 { return Err("frame too large".into()); }
    Ok(Frame { w: i.width as u32, h: i.height as u32, rgb: px })
}

/// Voice codec seam. Real impl (feature `opus`): 48 kHz mono, 20 ms (960 samples),
/// Application::Voip, 24 kbps, DTX + in-band FEC, expected_packet_loss ~5%.
pub trait AudioCodec {
    fn encode(&mut self, pcm20ms: &[i16]) -> Result<Vec<u8>, String>;
    /// `None` = packet lost: run Opus PLC.
    fn decode(&mut self, packet: Option<&[u8]>) -> Result<Vec<i16>, String>;
}

// ---------------- screenshare frames ----------------

impl Frame {
    /// Box-average scale to exactly `tw` x `th` (callers keep it a downscale).
    pub fn scale_to(&self, tw: u32, th: u32) -> Frame {
        let (tw, th) = (tw.max(2) & !1, th.max(2) & !1);
        if (tw, th) == (self.w, self.h) { return Frame { w: self.w, h: self.h, rgb: self.rgb.clone() }; }
        let mut out = vec![0u8; (tw * th * 3) as usize];
        for y in 0..th {
            let (y0, y1) = (y * self.h / th, ((y + 1) * self.h / th).max(y * self.h / th + 1).min(self.h));
            for x in 0..tw {
                let (x0, x1) = (x * self.w / tw, ((x + 1) * self.w / tw).max(x * self.w / tw + 1).min(self.w));
                let mut acc = [0u32; 3];
                for yy in y0..y1 { for xx in x0..x1 { let i = ((yy * self.w + xx) * 3) as usize; for c in 0..3 { acc[c] += self.rgb[i + c] as u32; } } }
                let n = ((y1 - y0) * (x1 - x0)).max(1);
                let o = ((y * tw + x) * 3) as usize;
                for c in 0..3 { out[o + c] = (acc[c] / n) as u8; }
            }
        }
        Frame { w: tw, h: th, rgb: out }
    }
    /// From RGBA (what screen capture gives) to RGB.
    pub fn from_rgba(w: u32, h: u32, rgba: &[u8]) -> Frame {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in rgba.chunks_exact(4) { rgb.extend_from_slice(&px[..3]); }
        Frame { w, h, rgb }
    }
}

/// Size for a screenshare at `height` lines, keeping the source's aspect ratio, never upscaling,
/// even dimensions (4:2:0), width capped at 3840.
pub fn screen_size(src_w: u32, src_h: u32, height: u32) -> (u32, u32) {
    let h = height.min(src_h).max(2);
    let w = ((src_w as u64 * h as u64 / src_h.max(1) as u64) as u32).min(3840).max(2);
    (w & !1, h & !1)
}

/// One screenshare frame: scaled to `height` lines (aspect kept) and JPEG 4:2:0 at `quality`.
pub fn encode_screen(f: &Frame, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let (w, h) = screen_size(f.w, f.h, height);
    let f = if (w, h) == (f.w, f.h) && f.w % 2 == 0 && f.h % 2 == 0 { Frame { w: f.w, h: f.h, rgb: f.rgb.clone() } } else { f.scale_to(w, h) };
    let mut out = Vec::with_capacity(64 * 1024);
    let mut enc = Encoder::new(&mut out, quality.clamp(10, 95));
    enc.set_sampling_factor(SamplingFactor::F_2_2);
    enc.encode(&f.rgb, f.w as u16, f.h as u16, ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

// ---------------- voice/screen audio: IMA ADPCM ----------------

/// Sample rate used for call audio on the wire (mono). 20 ms = 480 samples.
pub const WIRE_RATE: u32 = 24_000;
pub const WIRE_FRAME: usize = (WIRE_RATE / 50) as usize;

/// Pure-Rust 4:1 IMA ADPCM, ~12 KB/s at 24 kHz mono: fine for Tor, no C toolchain needed
/// (Opus is available behind the `opus` feature). Every packet carries its own predictor state,
/// so a lost packet never corrupts the next one.
#[derive(Default)]
pub struct Adpcm;

const STEPS: [i32; 89] = [7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767];
const IDX: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

impl Adpcm {
    pub fn encode(pcm: &[i16]) -> Vec<u8> {
        let first = *pcm.first().unwrap_or(&0);
        let mut pred = first as i32;
        // Start at a step that suits the signal, so loud packets don't clip at the beginning.
        let peak = pcm.iter().take(8).map(|s| (*s as i32 - first as i32).abs()).max().unwrap_or(0);
        let mut idx: i32 = STEPS.iter().position(|s| *s * 4 >= peak).unwrap_or(88) as i32;
        let mut out = Vec::with_capacity(4 + pcm.len() / 2 + 1);
        out.extend_from_slice(&first.to_le_bytes());
        out.push(idx as u8);
        out.push(0);
        let mut nib = None::<u8>;
        for &s in pcm.iter().skip(1) {
            let step = STEPS[idx as usize];
            let mut diff = s as i32 - pred;
            let mut code = 0u8;
            if diff < 0 { code = 8; diff = -diff; }
            let mut delta = step >> 3;
            if diff >= step { code |= 4; diff -= step; delta += step; }
            if diff >= step >> 1 { code |= 2; diff -= step >> 1; delta += step >> 1; }
            if diff >= step >> 2 { code |= 1; delta += step >> 2; }
            pred = if code & 8 != 0 { pred - delta } else { pred + delta }.clamp(-32768, 32767);
            idx = (idx + IDX[code as usize]).clamp(0, 88);
            match nib.take() { None => nib = Some(code), Some(lo) => out.push(lo | (code << 4)) }
        }
        if let Some(lo) = nib { out.push(lo); }
        out
    }
    /// `samples` = how many to produce (packets don't store it; frames are fixed size).
    pub fn decode(b: &[u8], samples: usize) -> Vec<i16> {
        if b.len() < 4 || samples == 0 { return vec![0; samples]; }
        let mut pred = i16::from_le_bytes([b[0], b[1]]) as i32;
        let mut idx = (b[2] as i32).clamp(0, 88);
        let mut out = Vec::with_capacity(samples);
        out.push(pred as i16);
        'outer: for byte in &b[4..] {
            for code in [byte & 0x0f, byte >> 4] {
                if out.len() >= samples { break 'outer; }
                let step = STEPS[idx as usize];
                let mut delta = step >> 3;
                if code & 4 != 0 { delta += step; }
                if code & 2 != 0 { delta += step >> 1; }
                if code & 1 != 0 { delta += step >> 2; }
                pred = if code & 8 != 0 { pred - delta } else { pred + delta }.clamp(-32768, 32767);
                idx = (idx + IDX[code as usize]).clamp(0, 88);
                out.push(pred as i16);
            }
        }
        out.resize(samples, *out.last().unwrap_or(&0));
        out
    }
}

/// Wire codec for 20 ms mono frames at `WIRE_RATE`.
pub struct AdpcmVoice { last: Vec<i16> }
impl AdpcmVoice { pub fn new() -> Self { Self { last: vec![0; WIRE_FRAME] } } }
impl Default for AdpcmVoice { fn default() -> Self { Self::new() } }
impl AudioCodec for AdpcmVoice {
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> { Ok(Adpcm::encode(pcm)) }
    fn decode(&mut self, p: Option<&[u8]>) -> Result<Vec<i16>, String> {
        match p {
            Some(b) => { self.last = Adpcm::decode(b, WIRE_FRAME); Ok(self.last.clone()) }
            // Lost: fade the previous frame out instead of a hard gap.
            None => { let n = self.last.len().max(1) as f32; self.last = self.last.iter().enumerate().map(|(i, s)| (*s as f32 * 0.5 * (1.0 - i as f32 / n)) as i16).collect(); Ok(self.last.clone()) }
        }
    }
}

/// Multiply by `gain` with clipping.
pub fn apply_gain(pcm: &mut [i16], gain: f32) {
    if (gain - 1.0).abs() < 1e-3 { return; }
    for s in pcm.iter_mut() { *s = (*s as f32 * gain).clamp(-32768.0, 32767.0) as i16; }
}
/// RMS level 0..1.
pub fn level(pcm: &[i16]) -> f32 {
    if pcm.is_empty() { return 0.0; }
    (pcm.iter().map(|s| (*s as f64 / 32768.0).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt() as f32
}

/// Simple linear resampler (good enough for voice; keeps fractional position across calls).
pub struct Resampler { from: u32, to: u32, pos: f64, last: f32 }
impl Resampler {
    pub fn new(from: u32, to: u32) -> Self { Self { from: from.max(1), to: to.max(1), pos: 0.0, last: 0.0 } }
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.from == self.to { out.extend_from_slice(input); return; }
        let step = self.from as f64 / self.to as f64;
        while self.pos < input.len() as f64 {
            let i = self.pos.floor() as isize;
            let frac = (self.pos - i as f64) as f32;
            let a = if i - 1 < 0 { self.last } else { input[(i - 1) as usize] };
            let b = input[i as usize];
            out.push(a + (b - a) * frac);
            self.pos += step;
        }
        self.pos -= input.len() as f64;
        if let Some(l) = input.last() { self.last = *l; }
    }
}

#[cfg(feature = "opus")]
pub mod opus_codec {
    use super::AudioCodec;
    use audiopus::{coder::{Decoder, Encoder}, Application, Bitrate, Channels, SampleRate};
    pub struct OpusVoice { enc: Encoder, dec: Decoder }
    impl OpusVoice {
        pub fn new() -> Result<Self, String> {
            let mut enc = Encoder::new(SampleRate::Hz48000, Channels::Mono, Application::Voip).map_err(|e| e.to_string())?;
            enc.set_bitrate(Bitrate::BitsPerSecond(reaper_core::media::AUDIO_BITRATE_BPS as i32)).map_err(|e| e.to_string())?;
            enc.set_inband_fec(true).map_err(|e| e.to_string())?;
            Ok(Self { enc, dec: Decoder::new(SampleRate::Hz48000, Channels::Mono).map_err(|e| e.to_string())? })
        }
    }
    impl AudioCodec for OpusVoice {
        fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
            let mut out = vec![0u8; 400];
            let n = self.enc.encode(pcm, &mut out).map_err(|e| e.to_string())?;
            out.truncate(n); Ok(out)
        }
        fn decode(&mut self, p: Option<&[u8]>) -> Result<Vec<i16>, String> {
            let mut pcm = vec![0i16; 960];
            let n = self.dec.decode(p.map(|b| b.try_into().unwrap()), (&mut pcm[..]).try_into().unwrap(), false).map_err(|e| e.to_string())?;
            pcm.truncate(n); Ok(pcm)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reaper_core::media::LADDER;
    fn synthetic(w: u32, h: u32) -> Frame {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h { for x in 0..w { rgb.extend([(x * 255 / w) as u8, (y * 255 / h) as u8, ((x ^ y) & 0xff) as u8 / 2 + 60]); } }
        Frame { w, h, rgb }
    }
    #[test] fn tier0_is_420_lines_and_small_enough_for_tor() {
        let src = synthetic(1280, 720);
        let jpg = encode_video(&src, LADDER[0]).unwrap();
        let back = decode_video(&jpg).unwrap();
        assert_eq!((back.w, back.h), (746, 420));
        eprintln!("tier0 frame: {} bytes -> {} KB/s at 20 fps", jpg.len(), jpg.len() * 20 / 1024);
        let low = encode_video(&src, LADDER[4]).unwrap();
        assert!(low.len() < jpg.len()); // lower tier really is cheaper
        assert_eq!(decode_video(&low).unwrap().h, 240);
    }
    #[test] fn never_upscales() {
        let f = synthetic(320, 180).fit(LADDER[0]);
        assert_eq!((f.w, f.h), (320, 180));
    }
    #[test] fn garbage_is_rejected() { assert!(decode_video(&[1, 2, 3, 4]).is_err()); }

    #[test] fn screenshare_default_420p_keeps_aspect() {
        let src = synthetic(1920, 1080);
        let jpg = encode_screen(&src, 420, 60).unwrap();
        let back = decode_video(&jpg).unwrap();
        assert_eq!((back.w, back.h), (746, 420));
        let ultrawide = synthetic(2560, 1080);
        assert_eq!(screen_size(ultrawide.w, ultrawide.h, 420), (994, 420));
        assert_eq!(screen_size(800, 600, 1080), (800, 600), "never upscales");
        eprintln!("screen 420p frame: {} bytes", jpg.len());
    }

    #[test] fn adpcm_roundtrip_is_close_and_small() {
        let pcm: Vec<i16> = (0..WIRE_FRAME).map(|i| ((i as f32 * 0.07).sin() * 12000.0 + (i as f32 * 0.31).sin() * 3000.0) as i16).collect();
        let enc = Adpcm::encode(&pcm);
        assert!(enc.len() <= 4 + WIRE_FRAME / 2, "4:1");
        let dec = Adpcm::decode(&enc, WIRE_FRAME);
        assert_eq!(dec.len(), WIRE_FRAME);
        let err: f64 = pcm.iter().zip(&dec).map(|(a, b)| ((*a as f64) - (*b as f64)).powi(2)).sum::<f64>() / pcm.len() as f64;
        let sig: f64 = pcm.iter().map(|a| (*a as f64).powi(2)).sum::<f64>() / pcm.len() as f64;
        let snr = 10.0 * (sig / err.max(1.0)).log10();
        assert!(snr > 20.0, "SNR {snr:.1} dB");
        assert_eq!(Adpcm::decode(&[1, 2], WIRE_FRAME).len(), WIRE_FRAME, "garbage doesn't panic");
    }

    #[test] fn gain_clips_and_resampler_rates() {
        let mut p = vec![20000i16, -20000, 100];
        apply_gain(&mut p, 2.0);
        assert_eq!(p, vec![32767, -32768, 200]);
        let mut r = Resampler::new(48_000, WIRE_RATE);
        let mut out = vec![];
        for _ in 0..10 { r.process(&vec![0.5; 960], &mut out); }
        assert!((out.len() as i32 - 4800).abs() <= 1, "{}", out.len());
    }
}
