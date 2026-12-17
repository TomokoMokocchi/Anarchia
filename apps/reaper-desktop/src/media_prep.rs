//! Getting a picture or video ready to post: made small enough for everyone, and stripped of what
//! cameras write into files (place, time, device). Pictures are drawn anew as JPEG. Videos become
//! 720p of at most a minute: with ffmpeg if it's installed, otherwise by the system's web view (on
//! screen, in the New post window) on Windows and macOS.
use reaper_node::social::{MediaInfo, MediaKind, MAX_PICTURE, MAX_SECS, MAX_THUMB, MAX_VIDEO};
use std::path::Path;

pub struct Ready { pub info: MediaInfo, pub file: Vec<u8>, /// The video was longer than a minute.
    pub cut: bool }
pub enum Prep {
    Ready(Ready),
    /// Only the web view can do this one.
    #[cfg_attr(any(target_os = "android", target_os = "ios", target_os = "linux"), allow(dead_code))]
    NeedsWeb,
}

fn jpeg(img: &image::RgbImage, q: u8) -> Option<Vec<u8>> {
    let mut o = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut o, q).encode_image(img).ok()?;
    Some(o)
}
/// A decoder that can't be made to use up the memory by a small file claiming a huge picture.
pub fn decode(b: &[u8]) -> Option<image::DynamicImage> {
    use image::ImageDecoder;
    let mut r = image::ImageReader::new(std::io::Cursor::new(b)).with_guessed_format().ok()?;
    let mut l = image::Limits::default();
    l.max_image_width = Some(20_000); l.max_image_height = Some(20_000); l.max_alloc = Some(400 * 1024 * 1024);
    r.limits(l);
    let mut d = r.into_decoder().ok()?;
    let turn = d.orientation().ok();
    let mut img = image::DynamicImage::from_decoder(d).ok()?;
    if let Some(t) = turn { img.apply_orientation(t); }
    Some(img)
}
/// Someone's picture (or a server's) as a small square.
pub fn small_face(b: &[u8]) -> Option<Vec<u8>> { jpeg(&flat(decode(b)?.resize_to_fill(96, 96, image::imageops::FilterType::CatmullRom)), 82) }
fn thumb(img: &image::RgbImage) -> Vec<u8> {
    let small = image::DynamicImage::ImageRgb8(img.clone()).thumbnail(360, 360).to_rgb8();
    [70, 50, 30, 15].iter().filter_map(|q| jpeg(&small, *q)).find(|b| b.len() <= MAX_THUMB).unwrap_or_default()
}
fn flat(img: image::DynamicImage) -> image::RgbImage {
    // See-through parts become white, not black.
    let img = img.to_rgba8();
    image::RgbImage::from_fn(img.width(), img.height(), |x, y| { let p = img.get_pixel(x, y).0; let a = p[3] as u32; image::Rgb([0, 1, 2].map(|i| ((p[i] as u32 * a + 255 * (255 - a)) / 255) as u8)) })
}

fn picture(b: &[u8]) -> Result<Ready, String> {
    let img = decode(b).ok_or("that picture can't be read")?;
    for (side, q) in [(1600, 85), (1600, 70), (1200, 70), (900, 60)] {
        let img = if img.width().max(img.height()) > side { img.resize(side, side, image::imageops::FilterType::CatmullRom) } else { img.clone() };
        let rgb = flat(img);
        let Some(file) = jpeg(&rgb, q) else { break };
        if file.len() <= MAX_PICTURE {
            return Ok(Ready { info: MediaInfo { hash: [0; 32], size: 0, kind: MediaKind::Picture, w: rgb.width() as u16, h: rgb.height() as u16, secs: 0, thumb: thumb(&rgb) }, file, cut: false });
        }
    }
    Err("that picture can't be made small enough".into())
}

/// Seconds, width, height and whether the video is H.264 (which plays everywhere), from an MP4's header.
fn mp4_info(b: &[u8]) -> Option<(f64, u16, u16, bool)> {
    let moov = boxes(b).find(|x| x.0 == *b"moov")?;
    let moov = &b[moov.1..moov.2];
    let be = |b: &[u8], at: usize| b.get(at..at + 4).map(|x| u32::from_be_bytes(x.try_into().unwrap()));
    let m = boxes(moov).find(|x| x.0 == *b"mvhd")?;
    let h = &moov[m.1..m.2];
    let secs = if h.first()? == &1 { u64::from_be_bytes(h.get(24..32)?.try_into().ok()?) as f64 / be(h, 20)? as f64 } else { be(h, 16)? as f64 / be(h, 12)? as f64 };
    for t in boxes(moov).filter(|x| x.0 == *b"trak") {
        let trak = &moov[t.1..t.2];
        let Some(k) = boxes(trak).find(|x| x.0 == *b"tkhd") else { continue };
        let k = &trak[k.1..k.2];
        let at = if k.first()? == &1 { 36 + 52 } else { 24 + 52 };
        let (w, hh) = (be(k, at)? >> 16, be(k, at + 4)? >> 16);
        if w > 0 && hh > 0 {
            // A phone held upright stores a quarter turn in the matrix.
            let turned = be(k, at - 36)? == 0 && be(k, at - 32)? != 0;
            let (w, hh) = if turned { (hh, w) } else { (w, hh) };
            return Some((secs, w.min(8192) as u16, hh.min(8192) as u16, trak.windows(4).any(|x| x == b"avc1")));
        }
    }
    None
}
/// (name, start of content, end) of each box.
fn boxes(b: &[u8]) -> impl Iterator<Item = ([u8; 4], usize, usize)> + '_ {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let h = b.get(at..at + 8)?;
        let name: [u8; 4] = h[4..8].try_into().unwrap();
        let (mut n, mut head) = (u32::from_be_bytes(h[..4].try_into().unwrap()) as usize, 8);
        if n == 1 { n = u64::from_be_bytes(b.get(at + 8..at + 16)?.try_into().unwrap()) as usize; head = 16; }
        if n == 0 { n = b.len() - at; }
        let end = at.checked_add(n)?;
        if n < head || end > b.len() { return None; }
        let r = (name, at + head, end);
        at = end;
        Some(r)
    })
}
/// Blank out what cameras and editors note down in an MP4: place, device, titles, dates.
fn scrub(b: &mut [u8]) {
    let list: Vec<_> = boxes(b).collect();
    for (name, s, e) in list {
        match &name {
            b"moov" | b"trak" | b"mdia" | b"moof" | b"traf" => scrub(&mut b[s..e]),
            b"udta" | b"meta" | b"uuid" => { b[s..e].fill(0); let at = if b[s - 4..s] == name { s - 4 } else { s - 12 }; b[at..at + 4].copy_from_slice(b"free"); }
            b"mvhd" | b"tkhd" | b"mdhd" => if e - s > 20 { let n = if b[s] == 1 { 16 } else { 8 }; b[s + 4..s + 4 + n].fill(0); },
            _ => {}
        }
    }
}
fn checked(mut file: Vec<u8>, kind: MediaKind, secs: f64, w: u16, h: u16, poster: Option<image::RgbImage>, cut: bool) -> Result<Ready, String> {
    if file.len() > MAX_VIDEO { return Err(format!("that video is too big ({} MB; up to {} MB can be posted)", file.len() / 1_048_576, MAX_VIDEO / 1_048_576)); }
    if secs > MAX_SECS as f64 + 1.5 { return Err("that video is longer than a minute".into()); }
    if kind == MediaKind::Mp4 { scrub(&mut file); }
    Ok(Ready { info: MediaInfo { hash: [0; 32], size: 0, kind, w: w.max(1), h: h.max(1), secs: (secs.round() as u16).clamp(1, MAX_SECS), thumb: poster.map(|p| thumb(&p)).unwrap_or_default() }, file, cut })
}

fn run(cmd: &mut std::process::Command) -> Result<Vec<u8>, String> {
    #[cfg(windows)] { use std::os::windows::process::CommandExt; cmd.creation_flags(0x0800_0000); }
    let o = cmd.stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    if o.status.success() { Ok(o.stdout) } else { Err(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("ffmpeg failed").chars().take(200).collect()) }
}
fn with_ffmpeg(ff: &Path, p: &Path, tmp: &Path) -> Result<Ready, String> {
    let out = tmp.join(format!("post-{:016x}.mp4", rand::random::<u64>()));
    let r = (|| {
        // (A second more than allowed is read to notice that it was cut.)
        run(std::process::Command::new(ff).args(["-v", "error", "-y", "-i"]).arg(p).args(["-t", "60", "-map", "0:v:0", "-map", "0:a:0?", "-vf",
            "scale=w='if(gt(iw,ih),min(1280,iw),min(720,iw))':h='if(gt(iw,ih),min(720,ih),min(1280,ih))':force_original_aspect_ratio=decrease:force_divisible_by=2,fps=30,format=yuv420p",
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "27", "-maxrate", "2200k", "-bufsize", "4400k", "-c:a", "aac", "-b:a", "96k", "-ac", "2", "-map_metadata", "-1", "-map_chapters", "-1", "-movflags", "+faststart"]).arg(&out))?;
        let file = std::fs::read(&out).map_err(|e| e.to_string())?;
        let (secs, w, h, _) = mp4_info(&file).ok_or("the video came out unreadable")?;
        let poster = run(std::process::Command::new(ff).args(["-v", "error", "-ss", if secs > 1.0 { "0.5" } else { "0" }, "-i"]).arg(&out).args(["-frames:v", "1", "-f", "image2pipe", "-c:v", "mjpeg", "-"])).ok().and_then(|b| decode(&b)).map(|i| i.to_rgb8());
        checked(file, MediaKind::Mp4, secs, w, h, poster, secs > 59.8)
    })();
    let _ = std::fs::remove_file(out);
    r
}

/// Prepare a file (slow: off the UI thread).
pub fn prepare(p: &Path, tmp: &Path) -> Result<Prep, String> {
    let len = std::fs::metadata(p).map_err(|e| e.to_string())?.len();
    let mut head = vec![0u8; 16];
    { use std::io::Read; let n = std::fs::File::open(p).and_then(|mut f| f.read(&mut head)).map_err(|e| e.to_string())?; head.truncate(n); }
    let ff = crate::player::ffmpeg_path().filter(|_| !(cfg!(test) && std::env::var_os("NO_FFMPEG").is_some()));
    let gif = head.starts_with(b"GIF");
    if !gif && image::guess_format(&head).is_ok() || (gif && ff.is_none()) {
        if len > 60 * 1024 * 1024 { return Err("that picture is too big".into()); }
        return picture(&std::fs::read(p).map_err(|e| e.to_string())?).map(Prep::Ready);
    }
    if let Some(ff) = ff {
        match with_ffmpeg(&ff, p, tmp) { Ok(r) => return Ok(Prep::Ready(r)), Err(e) => tracing::warn!("ffmpeg: {e}") }
    }
    #[cfg(any(windows, target_os = "macos"))]
    { if len > 2 << 30 { return Err("that video is too big".into()); } Ok(Prep::NeedsWeb) }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        // As it is, if it's fine already.
        if len as usize > MAX_VIDEO { return Err(format!("that video is too big ({} MB; up to {} MB can be posted from this device)", len / 1_048_576, MAX_VIDEO / 1_048_576)); }
        let b = std::fs::read(p).map_err(|e| e.to_string())?;
        let (secs, w, h, plays) = mp4_info(&b).filter(|_| b.get(4..8) == Some(b"ftyp")).ok_or("that isn't a picture or an MP4 video")?;
        if !plays { return Err("that video's format doesn't play everywhere. Record it as \"Most compatible\" / H.264".into()); }
        checked(b, MediaKind::Mp4, secs, w, h, None, false).map(Prep::Ready)
    }
}

/// What the web view's page reported back.
#[cfg(any(windows, target_os = "macos"))]
pub use web::Shrink;
#[cfg(any(windows, target_os = "macos"))]
mod web {
    use super::*;
    use base64::Engine;
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Got { file: Vec<u8>, poster: Vec<u8>, meta: String, done: bool, err: Option<String>, at: f32 }
    /// A page that plays the video once, silently, and records it smaller.
    pub struct Shrink { view: wry::WebView, got: Arc<Mutex<Got>>, src: std::path::PathBuf }
    impl Shrink {
        pub fn new(window: &impl wry::raw_window_handle::HasWindowHandle, src: &Path, ctx: eframe::egui::Context) -> Result<Shrink, String> {
            let len = std::fs::metadata(src).map_err(|e| e.to_string())?.len();
            let got = Arc::new(Mutex::new(Got::default()));
            let g = got.clone();
            // A file that's small enough stays as it is: then only a still picture is taken.
            let small = len as usize <= MAX_VIDEO && std::fs::read(src).ok().and_then(|b| mp4_info(&b)).map_or(false, |i| i.3 && i.0 <= MAX_SECS as f64);
            let view = crate::embed::page_with_file(PAGE.replace("__SMALL__", if small { "true" } else { "false" }), src)?
                .with_ipc_handler(move |r| {
                    let m = r.body();
                    let mut g = g.lock().unwrap();
                    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.decode(s).unwrap_or_default();
                    match m.split_at(m.len().min(1)) {
                        ("f", d) => { let b = b64(d); if g.file.len() + b.len() <= MAX_VIDEO + 1024 { g.file.extend(b); } else { g.err = Some("that video can't be made small enough".into()); } }
                        ("p", d) => g.poster = b64(d),
                        ("t", d) => g.at = d.parse().unwrap_or(0.0),
                        ("d", d) => { g.meta = d.to_string(); g.done = true; }
                        ("e", d) => g.err = Some(d.chars().take(200).collect()),
                        _ => {}
                    }
                    ctx.request_repaint();
                })
                .build_as_child(window).map_err(|e| format!("couldn't start the web player: {e}"))?;
            Ok(Shrink { view, got, src: src.to_path_buf() })
        }
        pub fn place(&self, r: eframe::egui::Rect, ppp: f32) {
            let pos = wry::dpi::PhysicalPosition::new((r.min.x * ppp).round() as i32, (r.min.y * ppp).round() as i32);
            let size = wry::dpi::PhysicalSize::new((r.width() * ppp).round().max(1.0) as u32, (r.height() * ppp).round().max(1.0) as u32);
            let _ = self.view.set_bounds(wry::Rect { position: pos.into(), size: size.into() });
        }
        /// 0..1
        pub fn progress(&self) -> f32 { self.got.lock().unwrap().at }
        pub fn result(&self) -> Option<Result<Ready, String>> {
            let mut g = self.got.lock().unwrap();
            if let Some(e) = &g.err { return Some(Err(e.clone())); }
            if !g.done { return None; }
            // seconds, width, height, cut, type
            let m: Vec<&str> = g.meta.split(' ').collect();
            let n = |i: usize| m.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
            let (secs, w, h, cut) = (n(0), n(1) as u16, n(2) as u16, n(3) > 0.0);
            let poster = decode(&g.poster).map(|i| i.to_rgb8());
            let file = if g.file.is_empty() { match std::fs::read(&self.src) { Ok(b) => b, Err(e) => return Some(Err(e.to_string())) } } else { std::mem::take(&mut g.file) };
            let kind = if file.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) { MediaKind::Webm } else { MediaKind::Mp4 };
            Some(checked(file, kind, secs, w, h, poster, cut))
        }
    }
    const PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><style>html,body{margin:0;height:100%;background:#000;overflow:hidden}canvas{width:100%;height:100%;object-fit:contain}video{position:absolute;width:2px;height:2px;opacity:.01}</style></head><body><canvas id="c"></canvas><video id="v" src="__SRC__" playsinline preload="auto"></video><script>
var small=__SMALL__,MAX=60,v=document.getElementById('v'),c=document.getElementById('c'),x=c.getContext('2d'),say=function(s){window.ipc.postMessage(s)},over=false;
function fail(e){if(!over){over=true;say('e'+e)}}
function b64(buf){var s='',a=new Uint8Array(buf);for(var i=0;i<a.length;i+=32768)s+=String.fromCharCode.apply(null,a.subarray(i,i+32768));return btoa(s)}
function poster(){say('p'+c.toDataURL('image/jpeg',.8).split(',')[1])}
v.onerror=function(){fail("this video can't be read on this computer (installing ffmpeg helps)")};
v.onloadeddata=async function(){v.onloadeddata=null;try{
 if(!v.videoWidth)return fail("there's no picture in that file");
 var L=v.videoWidth>v.videoHeight,k=Math.min(1,(L?1280:720)/v.videoWidth,(L?720:1280)/v.videoHeight);
 c.width=Math.round(v.videoWidth*k/2)*2;c.height=Math.round(v.videoHeight*k/2)*2;
 var dur=isFinite(v.duration)?v.duration:MAX+1,draw=function(){x.drawImage(v,0,0,c.width,c.height)};
 if(small){v.muted=true;v.currentTime=Math.min(.5,dur/2);v.onseeked=function(){draw();poster();over=true;say('d'+[dur,v.videoWidth,v.videoHeight,0].join(' '))};return}
 var s=c.captureStream(30);
 try{var a=new AudioContext(),o=a.createMediaStreamDestination();a.createMediaElementSource(v).connect(o);if(a.state!='running')await Promise.race([a.resume(),new Promise(function(r){setTimeout(r,1000)})]);o.stream.getAudioTracks().forEach(function(t){s.addTrack(t)})}catch(e){}
 var types=['video/mp4;codecs=avc1.42E01F,mp4a.40.2','video/mp4','video/webm;codecs=vp9,opus','video/webm;codecs=vp8,opus','video/webm'],t=types.find(function(t){return MediaRecorder.isTypeSupported(t)});
 var r=new MediaRecorder(s,{mimeType:t,videoBitsPerSecond:2000000,audioBitsPerSecond:96000}),parts=[],end=0,shot=false;
 r.ondataavailable=function(e){if(e.data.size)parts.push(e.data)};
 r.onerror=function(e){fail('recording: '+(e.error&&e.error.message||e))};
 r.onstop=async function(){var b=new Uint8Array(await new Blob(parts).arrayBuffer());for(var i=0;i<b.length;i+=600000)say('f'+b64(b.slice(i,i+600000)));if(!over){over=true;say('d'+[end,c.width,c.height,dur>MAX+.5?1:0].join(' '))}};
 var stop=function(){if(r.state=='recording'){end=Math.min(v.currentTime,MAX);v.pause();r.stop()}};
 v.onended=stop;
 var step=function(){if(r.state!='recording')return;draw();if(!shot&&v.currentTime>.4){shot=true;poster()}say('t'+Math.min(1,v.currentTime/Math.min(dur,MAX)));if(v.currentTime>=MAX)return stop();v.requestVideoFrameCallback?v.requestVideoFrameCallback(step):requestAnimationFrame(step)};
 draw();r.start(1000);await v.play();step();
 var last=-1;setInterval(function(){if(over||r.state!='recording')return;if(v.currentTime==last&&!v.ended){v.play().catch(function(){})}last=v.currentTime},3000);
}catch(e){fail(String(e&&e.message||e))}};
</script></body></html>"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pictures_lose_what_the_camera_noted() {
        let img = image::RgbImage::from_fn(2400, 1200, |x, y| image::Rgb([(x / 10) as u8, (y / 5) as u8, 90]));
        let mut b = jpeg(&img, 90).unwrap();
        // An EXIF block saying "turn it a quarter", and a place.
        let exif = [&b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0"[..], b"GPS 52.5 13.4"].concat();
        let seg = [&[0xff, 0xe1][..], &((exif.len() + 2) as u16).to_be_bytes(), &exif].concat();
        b.splice(2..2, seg);
        let r = picture(&b).unwrap();
        assert_eq!((r.info.w, r.info.h), (800, 1600));
        assert!(!r.file.windows(4).any(|w| w == b"Exif" || w == b"GPS ") && r.info.thumb.len() <= MAX_THUMB && !r.info.thumb.is_empty());
    }
    #[test]
    fn videos_lose_their_notes_and_keep_their_length() {
        let bx = |n: &[u8; 4], c: &[u8]| [&((c.len() + 8) as u32).to_be_bytes()[..], n, c].concat();
        let mut mvhd = vec![0u8; 100]; mvhd[4..12].fill(9); mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes()); mvhd[16..20].copy_from_slice(&7500u32.to_be_bytes());
        let mut tkhd = vec![0u8; 84]; tkhd[40..44].copy_from_slice(&0x10000u32.to_be_bytes()); tkhd[76..80].copy_from_slice(&(640u32 << 16).to_be_bytes()); tkhd[80..84].copy_from_slice(&(360u32 << 16).to_be_bytes());
        let trak = bx(b"trak", &[bx(b"tkhd", &tkhd), bx(b"mdia", b"....avc1....")].concat());
        let mut f = [bx(b"ftyp", b"isom"), bx(b"moov", &[bx(b"mvhd", &mvhd), trak, bx(b"udta", b"+52.5+13.4/ iPhone")].concat()), bx(b"mdat", b"film")].concat();
        let n = f.len();
        scrub(&mut f);
        assert!(f.len() == n && !f.windows(6).any(|w| w == b"iPhone") && f.windows(4).any(|w| w == b"film") && f.windows(4).any(|w| w == b"free"));
        assert_eq!(mp4_info(&f), Some((7.5, 640, 360, true)));
        assert!(mp4_info(b"garbage").is_none() && boxes(&[0, 0, 0, 2, 1, 1, 1, 1]).next().is_none());
    }
}
