//! Inline video playback (video attachments, direct video links, YouTube-style pages).
//! egui has no video decoder, so this pipes frames from `ffmpeg` (next to anarchia.exe or on PATH)
//! into a texture, and sound from a second ffmpeg into cpal. Pages like YouTube are first turned
//! into a direct stream URL with `yt-dlp` (same places).
//!
//! Pause / seek are done by restarting ffmpeg at the wanted position (`-ss`), which works the same
//! for local files and network streams. Position = start offset + frames received / FPS.
//!
//! PRIVACY: links are fetched straight from the site (ffmpeg / yt-dlp can't use Tor), so the site
//! sees your IP. The UI asks before the first play. Local files never touch the network.
use crate::media::AtomicF32;
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use std::io::{BufRead, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const FPS: f64 = 24.0;

/// What to play.
#[derive(Clone, Debug)]
pub enum MediaSrc {
    /// A file on this computer.
    File(String),
    /// A direct media URL ffmpeg can open.
    Url(String),
    /// A web page (YouTube, Vimeo, ...) that yt-dlp turns into a stream URL.
    Page(String),
}

fn tool(name: &str) -> Option<std::path::PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    if let Ok(me) = std::env::current_exe() {
        for dir in [me.parent().map(|p| p.to_path_buf()), me.parent().map(|p| p.join("tools"))].into_iter().flatten() {
            let c = dir.join(&exe);
            if c.exists() { return Some(c); }
        }
    }
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(&exe)).find(|c| c.exists()))
}
pub fn ffmpeg_path() -> Option<std::path::PathBuf> { tool("ffmpeg") }
pub fn ytdlp_path() -> Option<std::path::PathBuf> { tool("yt-dlp") }

fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)] { use std::os::windows::process::CommandExt; cmd.creation_flags(0x0800_0000); } // CREATE_NO_WINDOW
    cmd
}

/// Filled by a background thread: the stream URL(s) and the length.
#[derive(Default)]
struct Resolved { video: String, audio: Option<String>, duration: Option<f64> }

struct Shared {
    frame: Mutex<Option<ColorImage>>,
    frames: AtomicU64,
    err: Mutex<Option<String>>,
    resolved: Mutex<Option<Resolved>>,
    /// Set by the reader when ffmpeg's output ends (end of the video, or killed).
    eof: AtomicBool,
}

/// The ffmpeg processes for one run (killed on drop).
struct Run { video: Child, audio: Option<Child>, _stream: Option<cpal::Stream>, eof: Arc<AtomicBool> }
impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.video.kill(); let _ = self.video.wait();
        if let Some(c) = self.audio.as_mut() { let _ = c.kill(); let _ = c.wait(); }
    }
}

pub struct Player {
    pub src: MediaSrc,
    shared: Arc<Shared>,
    tex: Option<TextureHandle>,
    run: Option<Run>,
    /// Seconds into the video where the current run started.
    start_at: f64,
    pub paused: bool,
    /// What the audio callback multiplies by (0 while muted).
    volume: Arc<AtomicF32>,
    pub muted: bool,
    /// The volume slider (1.0 = 100 %).
    pub level: f32,
    pub size: [usize; 2],
    /// `None` = no sound. `Some(None)` = default output device.
    audio_dev: Option<Option<String>>,
    finished: bool,
    ctx: egui::Context,
}

impl Player {
    /// `w` x `h` is the on-screen size; frames are scaled by ffmpeg to match.
    pub fn start(ctx: &egui::Context, src: MediaSrc, w: usize, h: usize, audio: Option<Option<String>>) -> Result<Player, String> {
        let ff = ffmpeg_path().ok_or("ffmpeg not found (put ffmpeg.exe next to anarchia.exe, or install it: winget install Gyan.FFmpeg)")?;
        if matches!(src, MediaSrc::Page(_)) && ytdlp_path().is_none() {
            return Err("yt-dlp not found (put yt-dlp.exe next to anarchia.exe, or install it: winget install yt-dlp)".into());
        }
        let shared = Arc::new(Shared { frame: Mutex::new(None), frames: AtomicU64::new(0), err: Mutex::new(None), resolved: Mutex::new(None), eof: AtomicBool::new(false) });
        {
            let (sh, src, ctx) = (shared.clone(), src.clone(), ctx.clone());
            std::thread::Builder::new().name("video-resolve".into()).spawn(move || {
                let r = match &src {
                    MediaSrc::Page(url) => resolve_page(url),
                    MediaSrc::File(s) | MediaSrc::Url(s) => Ok(Resolved { video: s.clone(), audio: None, duration: probe_duration(&ff, s) }),
                };
                match r { Ok(r) => *sh.resolved.lock().unwrap() = Some(r), Err(e) => *sh.err.lock().unwrap() = Some(e) }
                ctx.request_repaint();
            }).map_err(|e| e.to_string())?;
        }
        Ok(Player { src, shared, tex: None, run: None, start_at: 0.0, paused: false, volume: Arc::new(AtomicF32::new(1.0)), muted: false, level: 1.0,
            size: [w & !1, h & !1], audio_dev: audio, finished: false, ctx: ctx.clone() })
    }

    pub fn duration(&self) -> Option<f64> { self.shared.resolved.lock().unwrap().as_ref().and_then(|r| r.duration) }
    pub fn ready(&self) -> bool { self.shared.resolved.lock().unwrap().is_some() }
    /// Current position in seconds.
    pub fn position(&self) -> f64 {
        let p = self.start_at + if self.run.is_some() { self.shared.frames.load(Ordering::Relaxed) as f64 / FPS } else { 0.0 };
        self.duration().map_or(p, |d| p.min(d))
    }
    pub fn finished(&self) -> bool { self.finished }

    fn spawn_run(&mut self, at: f64) {
        self.run = None;
        let Some((video, audio_url)) = self.shared.resolved.lock().unwrap().as_ref().map(|r| (r.video.clone(), r.audio.clone())) else { return };
        let Some(ff) = ffmpeg_path() else { return };
        let [w, h] = self.size;
        self.shared.frames.store(0, Ordering::Relaxed);
        let eof = Arc::new(AtomicBool::new(false));
        self.shared.eof.store(false, Ordering::Relaxed);
        self.start_at = at;
        let ss = format!("{at:.3}");
        let mut cmd = Command::new(&ff);
        cmd.args(["-hide_banner", "-loglevel", "error", "-re", "-ss", &ss, "-i", &video, "-vf", &format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2"), "-r", "24", "-f", "rawvideo", "-pix_fmt", "rgba", "-an", "-"])
            .stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
        let mut child = match quiet(&mut cmd).spawn() { Ok(c) => c, Err(e) => { *self.shared.err.lock().unwrap() = Some(e.to_string()); return; } };
        let (mut out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        {
            let (sh, ctx, eof2) = (self.shared.clone(), self.ctx.clone(), eof.clone());
            std::thread::spawn(move || {
                let mut buf = vec![0u8; w * h * 4];
                while out.read_exact(&mut buf).is_ok() {
                    *sh.frame.lock().unwrap() = Some(ColorImage::from_rgba_unmultiplied([w, h], &buf));
                    sh.frames.fetch_add(1, Ordering::Relaxed);
                    ctx.request_repaint();
                }
                eof2.store(true, Ordering::Relaxed);
                sh.eof.store(true, Ordering::Relaxed);
                ctx.request_repaint();
            });
        }
        {
            let (sh, eof2) = (self.shared.clone(), eof.clone());
            std::thread::spawn(move || {
                // Only report errors if no frame ever arrived (ffmpeg also complains when killed).
                let mut last = String::new();
                for line in std::io::BufReader::new(err).lines().map_while(Result::ok) { if !line.trim().is_empty() { last = line; } }
                let _ = &eof2;
                if !last.is_empty() && sh.frames.load(Ordering::Relaxed) == 0 { *sh.err.lock().unwrap() = Some(last); }
            });
        }
        let (audio, stream) = match &self.audio_dev {
            Some(dev) => start_audio(&ff, audio_url.as_deref().unwrap_or(&video), &ss, dev.as_deref(), self.volume.clone()).map(|(c, s)| (Some(c), Some(s))).unwrap_or((None, None)),
            None => (None, None),
        };
        self.run = Some(Run { video: child, audio, _stream: stream, eof });
    }

    /// Latest frame as a texture, or the error ffmpeg/yt-dlp reported. Starts playback once the source is resolved.
    pub fn poll(&mut self, ctx: &egui::Context) -> Result<Option<&TextureHandle>, String> {
        if let Some(e) = self.shared.err.lock().unwrap().take() { self.run = None; return Err(e); }
        if self.run.is_none() && !self.paused && !self.finished && self.ready() { let at = self.start_at; self.spawn_run(at); }
        if let Some(img) = self.shared.frame.lock().unwrap().take() {
            match &mut self.tex { Some(t) => t.set(img, TextureOptions::LINEAR), None => self.tex = Some(ctx.load_texture("anarchia-video", img, TextureOptions::LINEAR)) }
        }
        if self.run.as_ref().map_or(false, |r| r.eof.load(Ordering::Relaxed)) && self.shared.frames.load(Ordering::Relaxed) > 0 {
            self.start_at = self.position();
            self.run = None;
            self.finished = true;
        }
        Ok(self.tex.as_ref())
    }

    pub fn pause(&mut self) { if !self.paused { self.start_at = self.position(); self.run = None; self.paused = true; } }
    pub fn resume(&mut self) {
        if self.finished { self.finished = false; self.start_at = 0.0; }
        if self.paused { self.paused = false; }
    }
    pub fn toggle(&mut self) { if self.paused || self.finished { self.resume() } else { self.pause() } }
    pub fn seek(&mut self, t: f64) {
        let t = self.duration().map_or(t, |d| t.clamp(0.0, (d - 0.5).max(0.0))).max(0.0);
        self.finished = false;
        self.start_at = t;
        self.run = None;
        if !self.paused { self.spawn_run(t); }
    }
    /// Re-render at a different size (fullscreen), keeping the position.
    pub fn resize(&mut self, w: usize, h: usize) {
        let (w, h) = (w.max(64) & !1, h.max(36) & !1);
        if self.size == [w, h] { return; }
        let at = self.position();
        self.size = [w, h];
        self.run = None;
        self.start_at = at;
        if !self.paused && !self.finished { self.spawn_run(at); }
    }
}

/// yt-dlp: page URL -> (video URL, optional separate audio URL, duration).
fn resolve_page(url: &str) -> Result<Resolved, String> {
    let yt = ytdlp_path().ok_or("yt-dlp not found")?;
    let mut cmd = Command::new(yt);
    // A single file with both picture and sound if there is one (<= 720p), else the best pair.
    cmd.args(["--no-warnings", "--no-playlist", "--no-progress", "-f", "best[height<=720][vcodec!=none][acodec!=none]/18/bv*[height<=720]+ba/b", "--print", "duration", "--print", "urls", url])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    let out = quiet(&mut cmd).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr);
        return Err(e.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("yt-dlp failed").to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let duration = lines.next().and_then(|d| d.parse::<f64>().ok());
    let urls: Vec<String> = lines.flat_map(|l| l.split('\n')).filter(|l| l.starts_with("http")).map(String::from).collect();
    let video = urls.first().cloned().ok_or("yt-dlp found no playable stream")?;
    Ok(Resolved { video, audio: urls.get(1).cloned(), duration })
}

/// Length in seconds, from ffmpeg's "Duration: 00:01:23.45".
fn probe_duration(ff: &std::path::Path, src: &str) -> Option<f64> {
    let mut cmd = Command::new(ff);
    cmd.args(["-hide_banner", "-i", src]).stdout(Stdio::null()).stderr(Stdio::piped()).stdin(Stdio::null());
    let out = quiet(&mut cmd).output().ok()?;
    let s = String::from_utf8_lossy(&out.stderr);
    let d = s.split("Duration: ").nth(1)?.split(',').next()?.trim();
    let p: Vec<f64> = d.split(':').map(|x| x.parse::<f64>().unwrap_or(0.0)).collect();
    (p.len() == 3).then(|| p[0] * 3600.0 + p[1] * 60.0 + p[2]).filter(|x| *x > 0.0)
}

/// Second ffmpeg decoding the sound to stereo f32 PCM at the device rate, played with cpal.
fn start_audio(ff: &std::path::Path, src: &str, ss: &str, device: Option<&str>, volume: Arc<AtomicF32>) -> Option<(Child, cpal::Stream)> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let dev = device.and_then(|n| host.output_devices().ok()?.find(|d| d.description().map(|x| x.name() == n).unwrap_or(false))).or_else(|| host.default_output_device())?;
    let cfg = dev.default_output_config().ok()?;
    let (ch, rate, fmt) = (cfg.channels().max(1) as usize, cfg.sample_rate(), cfg.sample_format());
    let mut cmd = Command::new(ff);
    cmd.args(["-hide_banner", "-loglevel", "error", "-re", "-ss", ss, "-i", src, "-vn", "-f", "f32le", "-ac", "2", "-ar", &rate.to_string(), "-"]).stdout(Stdio::piped()).stderr(Stdio::null()).stdin(Stdio::null());
    let mut child = quiet(&mut cmd).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let q = Arc::new(Mutex::new(std::collections::VecDeque::<f32>::new()));
    let q2 = q.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 8192];
        loop {
            let n = match out.read(&mut buf) { Ok(0) | Err(_) => break, Ok(n) => n & !3 };
            let mut g = q2.lock().unwrap();
            g.extend(buf[..n].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            while g.len() > rate as usize * 4 { g.pop_front(); } // never lag more than ~2 s
        }
    });
    let next = move || -> (f32, f32) {
        let mut g = q.lock().unwrap();
        let v = volume.get();
        (g.pop_front().unwrap_or(0.0) * v, g.pop_front().unwrap_or(0.0) * v)
    };
    let stream = match fmt {
        cpal::SampleFormat::F32 => dev.build_output_stream(cfg.config(), move |d: &mut [f32], _: &_| {
            for f in d.chunks_mut(ch) { let (l, r) = next(); for (i, s) in f.iter_mut().enumerate() { *s = if i % 2 == 0 { l } else { r }; } }
        }, |_| {}, None),
        cpal::SampleFormat::I16 => dev.build_output_stream(cfg.config(), move |d: &mut [i16], _: &_| {
            for f in d.chunks_mut(ch) { let (l, r) = next(); for (i, s) in f.iter_mut().enumerate() { *s = ((if i % 2 == 0 { l } else { r }).clamp(-1.0, 1.0) * 32767.0) as i16; } }
        }, |_| {}, None),
        _ => return None,
    }.ok()?;
    stream.play().ok()?;
    Some((child, stream))
}

/// "1:05" / "1:02:03".
pub fn clock(t: f64) -> String {
    let s = t.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// Player controls under a video: play/pause, seek bar, time, volume, fullscreen.
/// Returns (fullscreen clicked, stop clicked).
pub fn controls(ui: &mut egui::Ui, p: &mut Player, width: f32) -> (bool, bool) {
    use crate::i18n::tr;
    let (mut full, mut stop) = (false, false);
    ui.horizontal(|ui| {
        ui.set_width(width);
        let playing = !p.paused && !p.finished();
        if ui.button(if playing { "⏸" } else { "▶" }).on_hover_text(if playing { tr("Pause") } else { tr("Play") }).clicked() { p.toggle(); }
        let dur = p.duration();
        let pos = p.position();
        ui.label(egui::RichText::new(format!("{} / {}", clock(pos), dur.map(clock).unwrap_or_else(|| "–:––".into()))).small().monospace());
        if let Some(d) = dur {
            let mut t = pos as f32;
            let r = ui.add(egui::Slider::new(&mut t, 0.0..=d as f32).show_value(false).trailing_fill(true));
            if r.drag_stopped() || (r.changed() && !r.dragged()) { p.seek(t as f64); }
        }
        let icon = if p.muted || p.level == 0.0 { "🔇" } else { "🔊" };
        if ui.small_button(icon).on_hover_text(tr("Mute")).clicked() { p.muted = !p.muted; if !p.muted && p.level == 0.0 { p.level = 1.0; } }
        if ui.add(egui::Slider::new(&mut p.level, 0.0..=2.0).show_value(false)).on_hover_text(tr("Volume")).changed() { p.muted = false; }
        if ui.small_button("⛶").on_hover_text(tr("Fullscreen")).clicked() { full = true; }
        if ui.small_button("⏹").on_hover_text(tr("Stop")).clicked() { stop = true; }
    });
    p.volume.set(if p.muted { 0.0 } else { p.level });
    (full, stop)
}

