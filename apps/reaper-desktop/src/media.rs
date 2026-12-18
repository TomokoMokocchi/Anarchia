//! Call audio, screenshare capture/playback, and game detection.
//!
//! * Voice: mic (chosen device) -> mono -> 24 kHz -> my input gain (BEFORE sending) -> noise gate
//!   -> ADPCM -> Tor. Incoming voice -> jitter buffer -> that friend's volume -> my output gain ->
//!   chosen output device.
//! * Screenshare: a monitor or ONE program's window, captured at the chosen FPS, scaled to the
//!   chosen height (420p / 20 FPS by default), JPEG. Shared audio is the computer's sound
//!   (Windows: loopback of the output device; elsewhere a "monitor" input), at its own volume.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::ColorImage;
use reaper_core::call::Track;
use reaper_core::media::{JitterBuffer, Playout, AUDIO_JITTER_MAX_FRAMES, AUDIO_JITTER_TARGET_FRAMES};
use reaper_media::{apply_gain, encode_screen, level, Adpcm, AdpcmVoice, AudioCodec, Frame, Resampler, WIRE_FRAME, WIRE_RATE};
use reaper_node::{MediaPacket, Node};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn dev_name(d: &cpal::Device) -> String { d.description().map(|x| x.name().to_string()).unwrap_or_else(|_| "Unknown device".into()) }

pub fn input_devices() -> Vec<String> {
    cpal::default_host().input_devices().map(|it| it.map(|d| dev_name(&d)).collect()).unwrap_or_default()
}
pub fn output_devices() -> Vec<String> {
    cpal::default_host().output_devices().map(|it| it.map(|d| dev_name(&d)).collect()).unwrap_or_default()
}
fn find_input(name: Option<&str>) -> Option<cpal::Device> {
    let h = cpal::default_host();
    name.and_then(|n| h.input_devices().ok()?.find(|d| dev_name(d) == n)).or_else(|| h.default_input_device())
}
fn find_output(name: Option<&str>) -> Option<cpal::Device> {
    let h = cpal::default_host();
    name.and_then(|n| h.output_devices().ok()?.find(|d| dev_name(d) == n)).or_else(|| h.default_output_device())
}

/// f32 bits in an atomic.
#[derive(Default)]
pub struct AtomicF32(AtomicU32);
impl AtomicF32 {
    pub fn new(v: f32) -> Self { Self(AtomicU32::new(v.to_bits())) }
    pub fn get(&self) -> f32 { f32::from_bits(self.0.load(Ordering::Relaxed)) }
    pub fn set(&self, v: f32) { self.0.store(v.to_bits(), Ordering::Relaxed) }
}

/// Live knobs the UI changes during a call.
pub struct Knobs {
    pub input_gain: AtomicF32,
    pub output_gain: AtomicF32,
    pub peer_volume: AtomicF32,
    pub share_in_volume: AtomicF32,
    pub gate: AtomicF32,
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub mic_level: AtomicF32,
    pub peer_level: AtomicF32,
}
impl Knobs {
    pub fn new(v: &reaper_core::settings::VoiceSettings, peer_vol: f32, share_vol: f32) -> Arc<Knobs> {
        Arc::new(Knobs {
            input_gain: AtomicF32::new(v.input_gain), output_gain: AtomicF32::new(v.output_gain), peer_volume: AtomicF32::new(peer_vol),
            share_in_volume: AtomicF32::new(share_vol), gate: AtomicF32::new(v.noise_gate), muted: AtomicBool::new(false), deafened: AtomicBool::new(false),
            mic_level: AtomicF32::new(0.0), peer_level: AtomicF32::new(0.0),
        })
    }
}

/// Incoming audio waiting to be played (filled by the receive task, drained by the output stream).
pub struct Playback { voice: JitterBuffer, share: JitterBuffer, vcodec: AdpcmVoice, scodec: AdpcmVoice, share_active: bool, last_share: Instant }
impl Playback {
    fn new() -> Self {
        Playback { voice: JitterBuffer::new(AUDIO_JITTER_TARGET_FRAMES, AUDIO_JITTER_MAX_FRAMES), share: JitterBuffer::new(AUDIO_JITTER_TARGET_FRAMES, AUDIO_JITTER_MAX_FRAMES),
            vcodec: AdpcmVoice::new(), scodec: AdpcmVoice::new(), share_active: false, last_share: Instant::now() }
    }
    /// Next 20 ms at WIRE_RATE, mixed and with volumes applied.
    fn next_frame(&mut self, k: &Knobs) -> Vec<f32> {
        let mut out = vec![0f32; WIRE_FRAME];
        let pv = k.peer_volume.get();
        let voice = match self.voice.pop() {
            Playout::Frame(d) => self.vcodec.decode(Some(&d)).ok(),
            Playout::Lost => self.vcodec.decode(None).ok(),
            Playout::NotReady => None,
        };
        if let Some(v) = voice {
            k.peer_level.set(level(&v));
            for (o, s) in out.iter_mut().zip(v) { *o += s as f32 / 32768.0 * pv; }
        } else { k.peer_level.set(0.0); }
        if self.share_active && self.last_share.elapsed() < Duration::from_secs(2) {
            let sv = k.share_in_volume.get();
            let s = match self.share.pop() { Playout::Frame(d) => self.scodec.decode(Some(&d)).ok(), Playout::Lost => self.scodec.decode(None).ok(), Playout::NotReady => None };
            if let Some(s) = s { for (o, x) in out.iter_mut().zip(s) { *o += x as f32 / 32768.0 * sv; } }
        }
        let g = if k.deafened.load(Ordering::Relaxed) { 0.0 } else { k.output_gain.get() };
        for o in out.iter_mut() { *o = (*o * g).clamp(-1.0, 1.0); }
        out
    }
}

/// Audio for one call. Must live on the UI thread (audio streams aren't Send on every OS).
pub struct CallAudio {
    _input: Option<cpal::Stream>,
    _output: Option<cpal::Stream>,
    pub knobs: Arc<Knobs>,
    play: Arc<Mutex<Playback>>,
    pub error: Option<String>,
}

/// Build a mic stream that hands 20 ms mono frames at WIRE_RATE (as i16) to `sink`.
fn capture_stream(dev: &cpal::Device, loopback: bool, mut sink: impl FnMut(Vec<i16>) + Send + 'static) -> Result<cpal::Stream, String> {
    let cfg = if loopback { dev.default_output_config() } else { dev.default_input_config() }.map_err(|e| e.to_string())?;
    let (ch, rate, fmt) = (cfg.channels().max(1) as usize, cfg.sample_rate(), cfg.sample_format());
    let mut rs = Resampler::new(rate, WIRE_RATE);
    let mut pending: Vec<f32> = Vec::with_capacity(WIRE_FRAME * 4);
    let mut mono = Vec::with_capacity(4096);
    let mut handle = move |samples: &mut dyn Iterator<Item = f32>| {
        mono.clear();
        let mut acc = 0.0; let mut n = 0;
        for s in samples { acc += s; n += 1; if n == ch { mono.push(acc / ch as f32); acc = 0.0; n = 0; } }
        rs.process(&mono, &mut pending);
        while pending.len() >= WIRE_FRAME {
            let f: Vec<i16> = pending.drain(..WIRE_FRAME).map(|x| (x.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
            sink(f);
        }
    };
    let err = |e| eprintln!("audio input error: {e}");
    let config = cfg.config();
    let s = match fmt {
        cpal::SampleFormat::F32 => dev.build_input_stream(config, move |d: &[f32], _: &_| handle(&mut d.iter().copied()), err, None),
        cpal::SampleFormat::I16 => dev.build_input_stream(config, move |d: &[i16], _: &_| handle(&mut d.iter().map(|x| *x as f32 / 32768.0)), err, None),
        cpal::SampleFormat::U16 => dev.build_input_stream(config, move |d: &[u16], _: &_| handle(&mut d.iter().map(|x| (*x as f32 - 32768.0) / 32768.0)), err, None),
        cpal::SampleFormat::I32 => dev.build_input_stream(config, move |d: &[i32], _: &_| handle(&mut d.iter().map(|x| *x as f32 / 2147483648.0)), err, None),
        other => return Err(format!("unsupported sample format {other:?}")),
    }.map_err(|e| e.to_string())?;
    s.play().map_err(|e| e.to_string())?;
    Ok(s)
}

/// Output stream pulling 20 ms frames from `next` (mono, WIRE_RATE) and resampling to the device.
fn playback_stream(dev: &cpal::Device, mut next: impl FnMut() -> Vec<f32> + Send + 'static) -> Result<cpal::Stream, String> {
    let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
    let (ch, rate, fmt) = (cfg.channels().max(1) as usize, cfg.sample_rate(), cfg.sample_format());
    let mut rs = Resampler::new(WIRE_RATE, rate);
    let mut q: VecDeque<f32> = VecDeque::with_capacity(rate as usize);
    let mut tmp = Vec::with_capacity(4096);
    let mut fill = move |frames: usize| -> Vec<f32> {
        while q.len() < frames { tmp.clear(); rs.process(&next(), &mut tmp); q.extend(tmp.iter()); }
        q.drain(..frames).collect()
    };
    let err = |e| eprintln!("audio output error: {e}");
    let config = cfg.config();
    let s = match fmt {
        cpal::SampleFormat::F32 => dev.build_output_stream(config, move |d: &mut [f32], _: &_| { let m = fill(d.len() / ch); for (i, f) in d.chunks_mut(ch).enumerate() { f.fill(m[i]); } }, err, None),
        cpal::SampleFormat::I16 => dev.build_output_stream(config, move |d: &mut [i16], _: &_| { let m = fill(d.len() / ch); for (i, f) in d.chunks_mut(ch).enumerate() { f.fill((m[i] * 32767.0) as i16); } }, err, None),
        cpal::SampleFormat::U16 => dev.build_output_stream(config, move |d: &mut [u16], _: &_| { let m = fill(d.len() / ch); for (i, f) in d.chunks_mut(ch).enumerate() { f.fill((m[i] * 32767.0 + 32768.0) as u16); } }, err, None),
        other => return Err(format!("unsupported sample format {other:?}")),
    }.map_err(|e| e.to_string())?;
    s.play().map_err(|e| e.to_string())?;
    Ok(s)
}

impl CallAudio {
    pub fn start(node: &Node, v: &reaper_core::settings::VoiceSettings, peer_vol: f32, share_vol: f32) -> CallAudio {
        let knobs = Knobs::new(v, peer_vol, share_vol);
        let play = Arc::new(Mutex::new(Playback::new()));
        let mut errors = vec![];
        let mic_ok = crate::platform::mic_allowed(true);
        let input = if !mic_ok { Err(crate::platform::MIC_WAIT.to_string()) } else { find_input(v.input_device.as_deref()).ok_or_else(|| "no microphone found".to_string()) }.and_then(|d| {
            let (k, n) = (knobs.clone(), node.clone());
            capture_stream(&d, false, move |mut pcm| {
                apply_gain(&mut pcm, k.input_gain.get()); // my mic boost happens before anything is sent
                let lv = level(&pcm);
                k.mic_level.set(lv);
                if k.muted.load(Ordering::Relaxed) || lv < k.gate.get() { return; }
                n.send_media(Track::Audio, Adpcm::encode(&pcm));
            })
        });
        let output = find_output(v.output_device.as_deref()).ok_or_else(|| "no speakers/headphones found".to_string()).and_then(|d| {
            let (k, p) = (knobs.clone(), play.clone());
            playback_stream(&d, move || p.lock().unwrap().next_frame(&k))
        });
        let input = input.map_err(|e| errors.push(format!("microphone: {e}"))).ok();
        let output = output.map_err(|e| errors.push(format!("output: {e}"))).ok();
        CallAudio { _input: input, _output: output, knobs, play, error: (!errors.is_empty()).then(|| errors.join("; ")) }
    }
    /// Feed a packet from the network.
    pub fn push(&self, track: Track, seq: u64, data: Vec<u8>) {
        let mut p = self.play.lock().unwrap();
        match track {
            Track::Audio => p.voice.push(seq, data),
            Track::ScreenAudio => { p.share_active = true; p.last_share = Instant::now(); p.share.push(seq, data) }
            _ => {}
        }
    }
}

/// Plays the newest frame of the other person's screen.
#[derive(Default)]
pub struct RemoteScreen { pub frame: Mutex<Option<ColorImage>>, pub size: Mutex<[usize; 2]>, pub updated: Mutex<Option<Instant>> }

/// Reads decrypted media from the engine: audio into `audio`, screen frames into `screen`.
pub fn spawn_receiver(rt: &tokio::runtime::Runtime, mut rx: tokio::sync::mpsc::Receiver<MediaPacket>, audio: Arc<Mutex<Option<Arc<Mutex<Playback>>>>>, screen: Arc<RemoteScreen>, cam: Arc<RemoteScreen>, ctx: eframe::egui::Context) {
    rt.spawn(async move {
        while let Some(p) = rx.recv().await {
            match p.track {
                Track::Audio | Track::ScreenAudio => {
                    if let Some(pb) = audio.lock().unwrap().clone() {
                        let mut pb = pb.lock().unwrap();
                        if p.track == Track::Audio { pb.voice.push(p.seq, p.data) } else { pb.share_active = true; pb.last_share = Instant::now(); pb.share.push(p.seq, p.data) }
                    }
                }
                Track::Screen | Track::Video => {
                    let screen = if p.track == Track::Video { cam.clone() } else { screen.clone() };
                    let img = tokio::task::spawn_blocking(move || reaper_media::decode_video(&p.data)).await.ok().and_then(|r| r.ok());
                    if let Some(f) = img {
                        let mut rgba = Vec::with_capacity((f.w * f.h * 4) as usize);
                        for px in f.rgb.chunks_exact(3) { rgba.extend_from_slice(px); rgba.push(255); }
                        *screen.size.lock().unwrap() = [f.w as usize, f.h as usize];
                        *screen.frame.lock().unwrap() = Some(ColorImage::from_rgba_unmultiplied([f.w as usize, f.h as usize], &rgba));
                        *screen.updated.lock().unwrap() = Some(Instant::now());
                        ctx.request_repaint();
                    }
                }
            }
        }
    });
}
impl CallAudio { pub fn playback(&self) -> Arc<Mutex<Playback>> { self.play.clone() } }

// ---------------- screenshare (sending) ----------------

#[derive(Clone, Debug, PartialEq)]
pub enum Source { Monitor(u32), Window(u32) }

#[derive(Clone, Debug)]
pub struct SourceInfo { pub source: Source, pub label: String, pub app: String }

/// Monitors first, then visible program windows.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn list_sources() -> Vec<SourceInfo> {
    let mut v = vec![];
    if let Ok(ms) = xcap::Monitor::all() {
        for (i, m) in ms.iter().enumerate() {
            let id = m.id().unwrap_or(i as u32);
            let name = m.friendly_name().or_else(|_| m.name()).unwrap_or_else(|_| format!("Screen {}", i + 1));
            let (w, h) = (m.width().unwrap_or(0), m.height().unwrap_or(0));
            v.push(SourceInfo { source: Source::Monitor(id), label: format!("{name} ({w}x{h})"), app: String::new() });
        }
    }
    if let Ok(ws) = xcap::Window::all() {
        for w in ws {
            if w.is_minimized().unwrap_or(false) { continue; }
            let (title, app) = (w.title().unwrap_or_default(), w.app_name().unwrap_or_default());
            if title.trim().is_empty() || w.width().unwrap_or(0) < 120 || w.height().unwrap_or(0) < 80 { continue; }
            if (app.to_lowercase().contains("anarchia") && title.starts_with("Anarchia")) || title.ends_with(") Anarchia") { continue; }
            if let Ok(id) = w.id() { v.push(SourceInfo { source: Source::Window(id), label: title, app }); }
        }
    }
    v
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn capture(src: &Source) -> Option<Frame> {
    let img = match src {
        Source::Monitor(id) => xcap::Monitor::all().ok()?.into_iter().find(|m| m.id().ok() == Some(*id))?.capture_image().ok()?,
        Source::Window(id) => xcap::Window::all().ok()?.into_iter().find(|w| w.id().ok() == Some(*id))?.capture_image().ok()?,
    };
    Some(Frame::from_rgba(img.width(), img.height(), img.as_raw()))
}

// iOS: screen sharing (ReplayKit, a broadcast extension) comes later; nothing to share for now.
#[cfg(target_os = "ios")]
pub fn list_sources() -> Vec<SourceInfo> { vec![] }
#[cfg(target_os = "ios")]
fn capture(_src: &Source) -> Option<Frame> { None }

/// Live screenshare settings (changeable while sharing).
/// Phones: the whole screen (Android asks the user when sharing starts).
#[cfg(target_os = "android")]
pub fn list_sources() -> Vec<SourceInfo> { vec![SourceInfo { source: Source::Monitor(0), label: "Phone screen".into(), app: String::new() }] }
#[cfg(target_os = "android")]
fn capture(_src: &Source) -> Option<Frame> {
    let jpg = crate::platform::screen_take()?;
    let img = image::load_from_memory(&jpg).ok()?.to_rgba8();
    Some(Frame::from_rgba(img.width(), img.height(), img.as_raw()))
}

pub struct ShareKnobs { pub fps: AtomicU32, pub height: AtomicU32, pub quality: AtomicU32, pub audio_volume: AtomicF32, pub stop: AtomicBool, pub sent: AtomicU32, pub error: Mutex<Option<String>> }

pub struct ScreenShare { pub knobs: Arc<ShareKnobs>, _audio: Option<cpal::Stream>, pub audio_error: Option<String> }

impl ScreenShare {
    pub fn start(node: &Node, src: Source, s: &reaper_core::settings::ScreenShareSettings, output_device: Option<&str>) -> ScreenShare {
        let knobs = Arc::new(ShareKnobs {
            fps: AtomicU32::new(s.fps.clamp(1, 60)), height: AtomicU32::new(s.height.clamp(144, 2160)), quality: AtomicU32::new(s.quality as u32),
            audio_volume: AtomicF32::new(s.audio_volume), stop: AtomicBool::new(false), sent: AtomicU32::new(0), error: Mutex::new(None),
        });
        let (k, n) = (knobs.clone(), node.clone());
        // Phones: Android asks the user first; frames start once they've said yes.
        #[cfg(target_os = "android")]
        crate::platform::screen_request();
        std::thread::Builder::new().name("screenshare".into()).spawn(move || {
            let mut fails = 0;
            while !k.stop.load(Ordering::Relaxed) {
                #[cfg(target_os = "android")]
                {
                    let s = crate::platform::screen_state();
                    if s == "asking" { std::thread::sleep(Duration::from_millis(200)); continue; }
                    if s == "denied" { *k.error.lock().unwrap() = Some("Screen sharing wasn't allowed.".into()); break; }
                    if let Some(e) = s.strip_prefix("error: ") { *k.error.lock().unwrap() = Some(format!("Screen sharing failed: {e}")); break; }
                    if s.is_empty() { *k.error.lock().unwrap() = Some("Screen sharing stopped.".into()); break; }
                }
                let t0 = Instant::now();
                let frame_time = Duration::from_secs_f64(1.0 / k.fps.load(Ordering::Relaxed).max(1) as f64);
                match capture(&src) {
                    Some(f) => {
                        fails = 0;
                        if let Ok(jpg) = encode_screen(&f, k.height.load(Ordering::Relaxed), k.quality.load(Ordering::Relaxed) as u8) {
                            if n.send_media(Track::Screen, jpg) { k.sent.fetch_add(1, Ordering::Relaxed); }
                        }
                    }
                    // (Phones: the screen only sends a frame when something on it changes.)
                    None => { fails += 1; if fails > 20 && !cfg!(target_os = "android") { *k.error.lock().unwrap() = Some("The window or screen can't be captured any more (closed?).".into()); break; } }
                }
                if let Some(rest) = frame_time.checked_sub(t0.elapsed()) { std::thread::sleep(rest); }
            }
        }).ok();
        let (audio, audio_error) = if s.audio && !cfg!(target_os = "android") { match share_audio(node, &knobs, output_device) { Ok(a) => (Some(a), None), Err(e) => (None, Some(e)) } } else { (None, None) };
        ScreenShare { knobs, _audio: audio, audio_error }
    }
    pub fn has_audio(&self) -> bool { self._audio.is_some() }
}
impl Drop for ScreenShare {
    fn drop(&mut self) {
        self.knobs.stop.store(true, Ordering::Relaxed);
        #[cfg(target_os = "android")]
        crate::platform::screen_stop();
    }
}

/// The computer's sound, for a screenshare.
fn share_audio(node: &Node, k: &Arc<ShareKnobs>, output_device: Option<&str>) -> Result<cpal::Stream, String> {
    // Windows (WASAPI): an output device opened for input = loopback of what it plays.
    let dev = if cfg!(windows) { find_output(output_device) } else {
        cpal::default_host().input_devices().ok().and_then(|mut it| it.find(|d| dev_name(d).to_lowercase().contains("monitor")))
    }.ok_or_else(|| "no way to capture this computer's sound was found".to_string())?;
    let (k, n) = (k.clone(), node.clone());
    capture_stream(&dev, cfg!(windows), move |mut pcm| {
        if k.stop.load(Ordering::Relaxed) { return; }
        apply_gain(&mut pcm, k.audio_volume.get());
        if level(&pcm) < 0.0005 { return; } // silence: send nothing
        n.send_media(Track::ScreenAudio, Adpcm::encode(&pcm));
    })
}

/// Mic test in Settings: shows the level with the current gain, no network.
pub struct MicTest { _s: cpal::Stream, pub level: Arc<AtomicF32> }
impl MicTest {
    pub fn start(device: Option<&str>, gain: Arc<AtomicF32>) -> Result<MicTest, String> {
        if !crate::platform::mic_allowed(true) { return Err(crate::platform::MIC_WAIT.into()); }
        let d = find_input(device).ok_or("no microphone found")?;
        let level_out = Arc::new(AtomicF32::new(0.0));
        let l2 = level_out.clone();
        let s = capture_stream(&d, false, move |mut pcm| { apply_gain(&mut pcm, gain.get()); l2.set(level(&pcm)); })?;
        Ok(MicTest { _s: s, level: level_out })
    }
}

// ---------------- voice channels (group) ----------------

/// Everyone I hear in a voice channel: a jitter buffer + decoder per person, mixed with their own volume.
#[derive(Default)]
pub struct Mixer {
    peers: std::collections::HashMap<reaper_core::identity::PublicId, (JitterBuffer, AdpcmVoice, Instant)>,
    pub volumes: std::collections::HashMap<reaper_core::identity::PublicId, f32>,
    pub levels: std::collections::HashMap<reaper_core::identity::PublicId, f32>,
}
impl Mixer {
    pub fn push(&mut self, from: reaper_core::identity::PublicId, seq: u64, data: Vec<u8>) {
        let e = self.peers.entry(from).or_insert_with(|| (JitterBuffer::new(AUDIO_JITTER_TARGET_FRAMES, AUDIO_JITTER_MAX_FRAMES), AdpcmVoice::new(), Instant::now()));
        e.0.push(seq, data);
        e.2 = Instant::now();
    }
    fn next_frame(&mut self, k: &Knobs) -> Vec<f32> {
        let mut out = vec![0f32; WIRE_FRAME];
        self.peers.retain(|_, p| p.2.elapsed() < Duration::from_secs(10));
        for (id, (jb, dec, _)) in self.peers.iter_mut() {
            let pcm = match jb.pop() { Playout::Frame(d) => dec.decode(Some(&d)).ok(), Playout::Lost => dec.decode(None).ok(), Playout::NotReady => None };
            let v = self.volumes.get(id).copied().unwrap_or(1.0);
            match pcm {
                Some(p) => { self.levels.insert(*id, level(&p)); for (o, s) in out.iter_mut().zip(p) { *o += s as f32 / 32768.0 * v; } }
                None => { self.levels.insert(*id, 0.0); }
            }
        }
        let g = if k.deafened.load(Ordering::Relaxed) { 0.0 } else { k.output_gain.get() };
        for o in out.iter_mut() { *o = (*o * g).clamp(-1.0, 1.0); }
        out
    }
}

/// Mic + speakers while I'm in a voice channel.
pub struct GroupAudio { _input: Option<cpal::Stream>, _output: Option<cpal::Stream>, pub knobs: Arc<Knobs>, pub mixer: Arc<Mutex<Mixer>>, pub error: Option<String> }
impl GroupAudio {
    pub fn start(node: &Node, v: &reaper_core::settings::VoiceSettings) -> GroupAudio {
        let knobs = Knobs::new(v, 1.0, 1.0);
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        let mut errors = vec![];
        let mic_ok = crate::platform::mic_allowed(true);
        let input = if !mic_ok { Err(crate::platform::MIC_WAIT.to_string()) } else { find_input(v.input_device.as_deref()).ok_or_else(|| "no microphone found".to_string()) }.and_then(|d| {
            let (k, n) = (knobs.clone(), node.clone());
            capture_stream(&d, false, move |mut pcm| {
                apply_gain(&mut pcm, k.input_gain.get());
                let lv = level(&pcm);
                k.mic_level.set(lv);
                if k.muted.load(Ordering::Relaxed) || lv < k.gate.get() { return; }
                n.send_voice(Adpcm::encode(&pcm));
            })
        });
        let output = find_output(v.output_device.as_deref()).ok_or_else(|| "no speakers/headphones found".to_string()).and_then(|d| {
            let (k, m) = (knobs.clone(), mixer.clone());
            playback_stream(&d, move || m.lock().unwrap().next_frame(&k))
        });
        let input = input.map_err(|e| errors.push(format!("microphone: {e}"))).ok();
        let output = output.map_err(|e| errors.push(format!("output: {e}"))).ok();
        GroupAudio { _input: input, _output: output, knobs, mixer, error: (!errors.is_empty()).then(|| errors.join("; ")) }
    }
}

/// Moves voice-channel frames from the engine into the mixer (if one is running).
pub fn spawn_voice_receiver(rt: &tokio::runtime::Runtime, mut rx: tokio::sync::mpsc::Receiver<reaper_node::VoicePacket>, slot: Arc<Mutex<Option<Arc<Mutex<Mixer>>>>>) {
    rt.spawn(async move {
        while let Some(p) = rx.recv().await {
            if let Some(m) = slot.lock().unwrap().clone() { m.lock().unwrap().push(p.from, p.seq, p.data); }
        }
    });
}

// ---------------- webcam ----------------
// Read straight from the OS camera API (Windows Media Foundation, Linux V4L2, macOS AVFoundation)
// through `nokhwa`: nothing extra to install. Frames come as MJPEG, YUYV or NV12 and are decoded here.

/// Cameras on this computer, by name.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn list_cameras() -> Vec<String> { crate::platform::cam_list().into_iter().map(|(_, n)| n).collect() }
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn list_cameras() -> Vec<String> {
    // macOS asks the user once for camera access; cameras can't be listed before that.
    #[cfg(target_os = "macos")]
    {
        static ASKED: std::sync::Once = std::sync::Once::new();
        ASKED.call_once(|| nokhwa::nokhwa_initialize(|_granted| {}));
        if !nokhwa::nokhwa_check() { return vec![]; }
    }
    #[cfg(target_os = "linux")] { crate::cam_linux::list().into_iter().map(|c| c.1).collect() }
    #[cfg(not(target_os = "linux"))] { nokhwa::query(nokhwa::utils::ApiBackend::Auto).map(|v| v.into_iter().map(|c| c.human_name()).collect()).unwrap_or_default() }
}

const CAM_W: u32 = 640;
const CAM_H: u32 = 360;

/// One camera frame -> RGBA at its own size.
#[cfg(any(windows, target_os = "macos"))]
fn decode_frame(f: &nokhwa::Buffer) -> Option<image::RgbaImage> {
    use nokhwa::utils::FrameFormat;
    let (w, h) = (f.resolution().width(), f.resolution().height());
    let b = f.buffer();
    let px = (w * h) as usize;
    match f.source_frame_format() {
        FrameFormat::MJPEG => image::load_from_memory_with_format(b, image::ImageFormat::Jpeg).ok().map(|i| i.to_rgba8()),
        FrameFormat::YUYV => {
            if b.len() < px * 2 { return None; }
            let mut out = Vec::with_capacity(px * 4);
            for c in b[..px * 2].chunks_exact(4) {
                let (y0, u, y1, v) = (c[0], c[1], c[2], c[3]);
                for y in [y0, y1] { out.extend_from_slice(&yuv(y, u, v)); }
            }
            image::RgbaImage::from_raw(w, h, out)
        }
        FrameFormat::NV12 => {
            if b.len() < px * 3 / 2 { return None; }
            let (yp, uv) = b.split_at(px);
            let mut out = Vec::with_capacity(px * 4);
            for row in 0..h as usize {
                for col in 0..w as usize {
                    let i = (row / 2) * w as usize + (col & !1);
                    out.extend_from_slice(&yuv(yp[row * w as usize + col], uv[i], uv[i + 1]));
                }
            }
            image::RgbaImage::from_raw(w, h, out)
        }
        FrameFormat::RAWRGB => image::RgbImage::from_raw(w, h, b.to_vec()).map(|i| image::DynamicImage::ImageRgb8(i).to_rgba8()),
        FrameFormat::RAWBGR => image::RgbImage::from_raw(w, h, b.chunks_exact(3).flat_map(|p| [p[2], p[1], p[0]]).collect()).map(|i| image::DynamicImage::ImageRgb8(i).to_rgba8()),
        FrameFormat::GRAY => image::GrayImage::from_raw(w, h, b.to_vec()).map(|i| image::DynamicImage::ImageLuma8(i).to_rgba8()),
    }
}
pub(crate) fn yuv(y: u8, u: u8, v: u8) -> [u8; 4] {
    let (c, d, e) = (y as f32 - 16.0, u as f32 - 128.0, v as f32 - 128.0);
    let k = |x: f32| x.clamp(0.0, 255.0) as u8;
    [k(1.164 * c + 1.596 * e), k(1.164 * c - 0.392 * d - 0.813 * e), k(1.164 * c + 2.017 * d), 255]
}
/// Fit into 640x360 with black bars, like the other side expects.
fn letterbox(img: &image::RgbaImage) -> image::RgbaImage {
    let k = (CAM_W as f32 / img.width() as f32).min(CAM_H as f32 / img.height() as f32);
    let (w, h) = (((img.width() as f32 * k) as u32).max(1), ((img.height() as f32 * k) as u32).max(1));
    let small = image::imageops::resize(img, w, h, image::imageops::FilterType::Triangle);
    let mut out = image::RgbaImage::from_pixel(CAM_W, CAM_H, image::Rgba([0, 0, 0, 255]));
    image::imageops::overlay(&mut out, &small, ((CAM_W - w) / 2) as i64, ((CAM_H - h) / 2) as i64);
    out
}

#[cfg(target_os = "linux")]
use crate::cam_linux::Cam as CamSource;
#[cfg(any(windows, target_os = "macos"))]
struct CamSource(nokhwa::Camera);
#[cfg(any(windows, target_os = "macos"))]
impl CamSource {
    fn open(index: nokhwa::utils::CameraIndex) -> Result<Self, String> {
        use nokhwa::utils::{CameraFormat, FrameFormat, RequestedFormat, RequestedFormatType, Resolution};
        let want = RequestedFormat::new::<nokhwa::pixel_format::RgbFormat>(RequestedFormatType::Closest(CameraFormat::new(Resolution::new(CAM_W, 480), FrameFormat::MJPEG, 30)));
        nokhwa::Camera::new(index, want).and_then(|mut c| c.open_stream().map(|_| CamSource(c))).map_err(|e| e.to_string())
    }
    fn next(&mut self, wanted: bool) -> Result<Option<image::RgbaImage>, String> {
        let f = self.0.frame().map_err(|e| e.to_string())?;
        Ok(if wanted { decode_frame(&f) } else { None })
    }
}
#[cfg(any(windows, target_os = "macos"))]
impl Drop for CamSource { fn drop(&mut self) { let _ = self.0.stop_stream(); } }

/// Live camera-quality controls (changeable mid-call, like the screenshare knobs). `quality` is the
/// outgoing JPEG quality (20–90); `fps` is how many frames per second we send (5–30).
pub struct CamKnobs { pub quality: AtomicU32, pub fps: AtomicU32 }
impl Default for CamKnobs { fn default() -> Self { CamKnobs { quality: AtomicU32::new(55), fps: AtomicU32::new(15) } } }

/// My camera, sent as the call's video track (360p). Keeps the last frame for the self-view. The
/// sender controls outgoing quality/FPS live through `knobs`.
pub struct Camera { stop: Arc<AtomicBool>, pub preview: Arc<Mutex<Option<ColorImage>>>, pub error: Arc<Mutex<Option<String>>>, pub sent: Arc<AtomicU32>, pub knobs: Arc<CamKnobs> }
// The phones (Android: CamCapture.java; iOS: AVCaptureSession via AnarchiaGlue.m) hand over JPEG
// frames through `platform::cam_*`, so one implementation drives both.
#[cfg(any(target_os = "android", target_os = "ios"))]
impl Camera {
    /// The phone's camera hands over JPEG frames, sent like the desktop camera.
    pub fn start(node: Option<&Node>, device: Option<&str>, ctx: eframe::egui::Context) -> Result<Camera, String> {
        let id = device.and_then(|d| crate::platform::cam_list().into_iter().find(|(_, n)| n == d).map(|(i, _)| i)).unwrap_or_default();
        let turn = crate::platform::cam_start(&id)?;
        let (stop, preview, error, sent, knobs) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)), Arc::new(AtomicU32::new(0)), Arc::new(CamKnobs::default()));
        let (st, pv, er, se, n, kn) = (stop.clone(), preview.clone(), error.clone(), sent.clone(), node.cloned(), knobs.clone());
        std::thread::Builder::new().name("camera".into()).spawn(move || {
            while !st.load(Ordering::Relaxed) {
                let fps = kn.fps.load(Ordering::Relaxed).clamp(5, 30);
                std::thread::sleep(Duration::from_millis((1000 / fps) as u64));
                if let Some(e) = crate::platform::cam_error() { *er.lock().unwrap() = Some(e); ctx.request_repaint(); break; }
                let Some(jpg) = crate::platform::cam_take() else { continue };
                let Ok(img) = image::load_from_memory(&jpg) else { continue };
                // Upright as the phone is held (portrait).
                let img = match turn { 90 => img.rotate90(), 180 => img.rotate180(), 270 => img.rotate270(), _ => img };
                let img = letterbox(&img.to_rgba8());
                *pv.lock().unwrap() = Some(ColorImage::from_rgba_unmultiplied([CAM_W as usize, CAM_H as usize], img.as_raw()));
                if let Some(n) = &n {
                    let fr = Frame::from_rgba(CAM_W, CAM_H, img.as_raw());
                    let q = kn.quality.load(Ordering::Relaxed).clamp(20, 90) as u8;
                    if let Ok(jpg) = encode_screen(&fr, CAM_H, q) { if n.send_media(Track::Video, jpg) { se.fetch_add(1, Ordering::Relaxed); } }
                }
                ctx.request_repaint();
            }
            crate::platform::cam_stop();
        }).map_err(|e| e.to_string())?;
        Ok(Camera { stop, preview, error, sent, knobs })
    }
}
#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl Camera {
    /// `node` = None: preview only (camera test in Settings). `device` = a name from `list_cameras` (None = the first).
    pub fn start(node: Option<&Node>, device: Option<&str>, ctx: eframe::egui::Context) -> Result<Camera, String> {
        #[cfg(target_os = "linux")]
        let index = { let cams = crate::cam_linux::list(); cams.iter().find(|c| Some(c.1.as_str()) == device).or(cams.first()).ok_or(crate::i18n::tr("No camera found."))?.0 };
        #[cfg(not(target_os = "linux"))]
        let index = {
            let cams = nokhwa::query(nokhwa::utils::ApiBackend::Auto).map_err(|e| e.to_string())?;
            cams.iter().find(|c| Some(c.human_name().as_str()) == device).or(cams.first()).ok_or(crate::i18n::tr("No camera found."))?.index().clone()
        };
        let (stop, preview, error, sent, knobs) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)), Arc::new(AtomicU32::new(0)), Arc::new(CamKnobs::default()));
        let (st, pv, er, se, n, kn) = (stop.clone(), preview.clone(), error.clone(), sent.clone(), node.cloned(), knobs.clone());
        // The camera object stays on its own thread (it isn't Send on every OS).
        std::thread::Builder::new().name("camera".into()).spawn(move || {
            let mut cam = match CamSource::open(index) {
                Ok(c) => c,
                Err(e) => { *er.lock().unwrap() = Some(crate::i18n::trf("Couldn't open the camera: {error}", &[("error", &e)])); ctx.request_repaint(); return; }
            };
            let mut last = Instant::now() - Duration::from_millis(500);
            let mut fails = 0;
            while !st.load(Ordering::Relaxed) {
                // The camera may run at 30 FPS; we only send at the chosen rate.
                let every = Duration::from_millis((1000 / kn.fps.load(Ordering::Relaxed).clamp(5, 30)) as u64);
                let img = match cam.next(last.elapsed() >= every) { Ok(i) => { fails = 0; i } Err(e) => { fails += 1; if fails > 30 { *er.lock().unwrap() = Some(e); ctx.request_repaint(); break; } std::thread::sleep(Duration::from_millis(20)); continue; } };
                let Some(img) = img else { continue };
                last = Instant::now();
                let img = letterbox(&img);
                *pv.lock().unwrap() = Some(ColorImage::from_rgba_unmultiplied([CAM_W as usize, CAM_H as usize], img.as_raw()));
                if let Some(n) = &n {
                    let fr = Frame::from_rgba(CAM_W, CAM_H, img.as_raw());
                    let q = kn.quality.load(Ordering::Relaxed).clamp(20, 90) as u8;
                    if let Ok(jpg) = encode_screen(&fr, CAM_H, q) { if n.send_media(Track::Video, jpg) { se.fetch_add(1, Ordering::Relaxed); } }
                }
                ctx.request_repaint();
            }
        }).map_err(|e| e.to_string())?;
        Ok(Camera { stop, preview, error, sent, knobs })
    }
}
impl Drop for Camera { fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); } }

// ---------------- game activity ----------------

/// Well-known games by process name (lowercase, without .exe). Users can add their own in Settings.
pub const KNOWN_GAMES: &[(&str, &str)] = &[
    ("gta5", "Grand Theft Auto V"), ("gta5_enhanced", "Grand Theft Auto V"), ("gta6", "Grand Theft Auto VI"), ("playgtav", "Grand Theft Auto V"),
    ("robloxplayerbeta", "Roblox"), ("robloxstudiobeta", "Roblox Studio"), ("minecraft.windows", "Minecraft"), ("javaw", "Minecraft"),
    ("fortniteclient-win64-shipping", "Fortnite"), ("valorant-win64-shipping", "VALORANT"), ("cs2", "Counter-Strike 2"), ("csgo", "Counter-Strike: Global Offensive"),
    ("leagueoflegends", "League of Legends"), ("league of legends", "League of Legends"), ("dota2", "Dota 2"), ("overwatch", "Overwatch 2"),
    ("r5apex", "Apex Legends"), ("r5apex_dx12", "Apex Legends"), ("rocketleague", "Rocket League"), ("eldenring", "ELDEN RING"),
    ("cyberpunk2077", "Cyberpunk 2077"), ("rdr2", "Red Dead Redemption 2"), ("witcher3", "The Witcher 3"), ("bg3", "Baldur's Gate 3"), ("bg3_dx11", "Baldur's Gate 3"),
    ("terraria", "Terraria"), ("stardew valley", "Stardew Valley"), ("among us", "Among Us"), ("fallguys_client_game", "Fall Guys"),
    ("destiny2", "Destiny 2"), ("rainbowsix", "Rainbow Six Siege"), ("rainbowsix_vulkan", "Rainbow Six Siege"), ("cod", "Call of Duty"), ("cod24-cod", "Call of Duty"),
    ("pubg", "PUBG: BATTLEGROUNDS"), ("tslgame", "PUBG: BATTLEGROUNDS"), ("rust", "Rust"), ("rustclient", "Rust"), ("valheim", "Valheim"),
    ("phasmophobia", "Phasmophobia"), ("deadbydaylight-win64-shipping", "Dead by Daylight"), ("lethal company", "Lethal Company"), ("palworld-win64-shipping", "Palworld"),
    ("helldivers2", "HELLDIVERS 2"), ("marvel-win64-shipping", "Marvel Rivals"), ("megabonk", "Megabonk"), ("hollow_knight", "Hollow Knight"), ("hollow knight silksong", "Hollow Knight: Silksong"),
    ("osu!", "osu!"), ("geometrydash", "Geometry Dash"), ("genshinimpact", "Genshin Impact"), ("zenlesszonezero", "Zenless Zone Zero"), ("starrail", "Honkai: Star Rail"),
    ("starfield", "Starfield"), ("skyrimse", "Skyrim"), ("fallout4", "Fallout 4"), ("sims4", "The Sims 4"), ("ts4_x64", "The Sims 4"),
    ("fc25", "EA SPORTS FC 25"), ("fc26", "EA SPORTS FC 26"), ("rocketracing", "Rocket Racing"), ("warframe.x64", "Warframe"), ("pathofexile", "Path of Exile"), ("pathofexile2", "Path of Exile 2"),
    ("factorio", "Factorio"), ("satisfactory", "Satisfactory"), ("subnautica", "Subnautica"), ("hearthstone", "Hearthstone"), ("wow", "World of Warcraft"),
];

// Phones can't see which program is in the foreground on another device, so no game activity there.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub struct GameDetector;
#[cfg(any(target_os = "android", target_os = "ios"))]
impl GameDetector {
    pub fn new() -> Self { GameDetector }
    pub fn detect(&mut self, _custom: &[(String, String)]) -> Option<String> { None }
    pub fn running(&mut self) -> Vec<String> { vec![] }
}
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub struct GameDetector { sys: Option<sysinfo::System> }
#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl GameDetector {
    pub fn new() -> Self { GameDetector { sys: sysinfo::System::new().ok() } }
    /// The first running process that matches a known or custom game.
    pub fn detect(&mut self, custom: &[(String, String)]) -> Option<String> {
        let sys = self.sys.as_mut()?;
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let mut names: Vec<String> = sys.processes().values().map(|p| norm(&p.name().to_string_lossy())).collect();
        names.sort(); names.dedup();
        for (exe, name) in custom { if names.contains(&norm(exe)) { return Some(name.clone()); } }
        KNOWN_GAMES.iter().find(|(exe, _)| names.iter().any(|n| n == exe)).map(|(_, n)| n.to_string())
    }
    /// Running programs, for "Add a game" in Settings.
    pub fn running(&mut self) -> Vec<String> {
        let Some(sys) = self.sys.as_mut() else { return vec![] };
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let mut v: Vec<String> = sys.processes().values().map(|p| p.name().to_string_lossy().to_string()).filter(|n| n.to_lowercase().ends_with(".exe") || !cfg!(windows)).collect();
        v.sort_by_key(|s| s.to_lowercase()); v.dedup();
        v
    }
}
pub fn norm(exe: &str) -> String { let l = exe.trim().to_lowercase(); l.strip_suffix(".exe").unwrap_or(&l).to_string() }

/// A short notification sound on the chosen output device (runs on its own thread).
pub fn ding(device: Option<String>) {
    std::thread::spawn(move || {
        let Some(dev) = find_output(device.as_deref()) else { return };
        let Ok(cfg) = dev.default_output_config() else { return };
        let (ch, rate) = (cfg.channels().max(1) as usize, cfg.sample_rate() as f32);
        let total = (rate * 0.18) as usize;
        let mut n = 0usize;
        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => dev.build_output_stream(cfg.config(), move |d: &mut [f32], _: &_| {
                for f in d.chunks_mut(ch) {
                    let t = n as f32 / rate;
                    let env = if n < total { (1.0 - n as f32 / total as f32).powi(2) } else { 0.0 };
                    let s = ((t * 880.0 * std::f32::consts::TAU).sin() * 0.6 + (t * 1320.0 * std::f32::consts::TAU).sin() * 0.4) * 0.18 * env;
                    f.fill(s); n += 1;
                }
            }, |_| {}, None),
            _ => return,
        };
        if let Ok(s) = stream { let _ = s.play(); std::thread::sleep(Duration::from_millis(300)); }
    });
}

/// A decoded sound: mono samples and their rate.
pub struct Clip { pub samples: Vec<f32>, pub rate: u32 }
/// The longest part of a sound file that's played.
const CLIP_MAX_SECS: usize = 6;
static CLIPS: Mutex<Option<std::collections::HashMap<u64, Arc<Clip>>>> = Mutex::new(None);

/// Reads a sound file (MP3, OGG, WAV, FLAC). Kept decoded for next time.
pub fn decode_clip(data: &[u8]) -> Result<Arc<Clip>, String> {
    use std::hash::{Hash, Hasher};
    let key = { let mut h = std::collections::hash_map::DefaultHasher::new(); data.hash(&mut h); h.finish() };
    if let Some(c) = CLIPS.lock().unwrap().as_ref().and_then(|m| m.get(&key)) { return Ok(c.clone()); }
    use symphonia::core::{audio::SampleBuffer, codecs::DecoderOptions, errors::Error, formats::FormatOptions, io::MediaSourceStream, meta::MetadataOptions, probe::Hint};
    let bad = || crate::i18n::tr("That isn't a sound file Anarchia can play (MP3, OGG, WAV or FLAC).").to_string();
    let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(data.to_vec())), Default::default());
    let probed = symphonia::default::get_probe().format(&Hint::new(), mss, &FormatOptions::default(), &MetadataOptions::default()).map_err(|_| bad())?;
    let mut format = probed.format;
    let track = format.default_track().ok_or_else(bad)?;
    let (tid, rate) = (track.id, track.codec_params.sample_rate.unwrap_or(44_100).max(1));
    let mut dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|_| bad())?;
    let mut out: Vec<f32> = vec![];
    let max = rate as usize * CLIP_MAX_SECS;
    while out.len() < max {
        let Ok(pkt) = format.next_packet() else { break };
        if pkt.track_id() != tid { continue; }
        match dec.decode(&pkt) {
            Ok(buf) => {
                let spec = *buf.spec();
                let ch = spec.channels.count().max(1);
                let mut sb = SampleBuffer::<f32>::new(buf.capacity() as u64, spec);
                sb.copy_interleaved_ref(buf);
                out.extend(sb.samples().chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
            }
            Err(Error::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }
    out.truncate(max);
    if out.is_empty() { return Err(bad()); }
    let clip = Arc::new(Clip { samples: out, rate });
    let mut g = CLIPS.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    if m.len() > 32 { m.clear(); }
    m.insert(key, clip.clone());
    Ok(clip)
}

/// Plays a decoded sound once on the chosen output device (its own thread).
pub fn play_clip(device: Option<String>, clip: Arc<Clip>) {
    std::thread::spawn(move || {
        let Some(dev) = find_output(device.as_deref()) else { return };
        let Ok(cfg) = dev.default_output_config() else { return };
        let (ch, rate) = (cfg.channels().max(1) as usize, cfg.sample_rate() as f64);
        let step = clip.rate as f64 / rate;
        let len = clip.samples.len();
        let secs = len as f64 / clip.rate as f64;
        let c2 = clip.clone();
        let mut pos = 0f64;
        let mut next = move || -> f32 {
            let i = pos as usize;
            if i + 1 >= len { return 0.0; }
            let f = (pos - i as f64) as f32;
            pos += step;
            (c2.samples[i] * (1.0 - f) + c2.samples[i + 1] * f) * 0.8
        };
        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => dev.build_output_stream(cfg.config(), move |d: &mut [f32], _: &_| { for f in d.chunks_mut(ch) { f.fill(next()); } }, |_| {}, None),
            cpal::SampleFormat::I16 => dev.build_output_stream(cfg.config(), move |d: &mut [i16], _: &_| { for f in d.chunks_mut(ch) { f.fill((next().clamp(-1.0, 1.0) * i16::MAX as f32) as i16); } }, |_| {}, None),
            _ => return,
        };
        if let Ok(s) = stream { let _ = s.play(); std::thread::sleep(Duration::from_secs_f64(secs + 0.2)); }
    });
}
