//! The Media tab in the real window, driven from inside (run by hand). `ANARCHIA_DATA` = an empty test
//! folder, `LIVE` = a folder with photo.jpg, small.mp4, big.mp4 (over 20 MB) and long.mkv (over a
//! minute). Pictures of the window are saved there. `NO_FFMPEG` = do as if it weren't installed.
use crate::*;
use reaper_node::social::{MediaKind, SocialCfg};

struct Drive { app: App, live: PathBuf, step: usize, at: Instant, shots: Vec<&'static str>, asked: bool }
impl Drive {
    fn next(&mut self, s: &str) { println!("[{:>3} s] step {}: {s}", self.at.elapsed().as_secs(), self.step); self.step += 1; self.at = Instant::now(); }
    /// The window as it's on screen, web views included.
    fn shoot(&self, name: &str) {
        let to = self.live.join(name);
        // (Not on this thread: the window has to answer.)
        std::thread::spawn(move || unsafe {
            let title: Vec<u16> = TITLE.encode_utf16().chain([0]).collect();
            let h = FindWindowW(std::ptr::null(), title.as_ptr());
            let mut r = [0i32; 4];
            GetClientRect(h, r.as_mut_ptr());
            let (w, hi) = (r[2], r[3]);
            if w <= 0 || hi <= 0 { println!("  no picture of the window: {w}x{hi}"); return; }
            let screen = GetDC(0);
            let dc = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, hi);
            SelectObject(dc, bmp);
            PrintWindow(h, dc, 3);
            let mut head = [0u32; 11];
            head[0] = 40; head[1] = w as u32; head[2] = (-hi) as u32; head[3] = 1 | 32 << 16;
            let mut px = vec![0u8; (w * hi * 4) as usize];
            GetDIBits(dc, bmp, 0, hi as u32, px.as_mut_ptr(), head.as_mut_ptr(), 0);
            DeleteDC(dc); DeleteObject(bmp); ReleaseDC(0, screen);
            for p in px.chunks_mut(4) { p.swap(0, 2); p[3] = 255; }
            image::RgbaImage::from_raw(w as u32, hi as u32, px).unwrap().save(to).unwrap();
        });
    }
    fn posts(&self) -> Vec<reaper_node::social::PostView> { self.app.node().unwrap().social_posts() }
}
#[link(name = "user32")]
extern "system" { fn FindWindowW(c: *const u16, t: *const u16) -> isize; fn GetClientRect(h: isize, r: *mut i32) -> i32; fn GetDC(h: isize) -> isize; fn ReleaseDC(h: isize, d: isize) -> i32; fn PrintWindow(h: isize, d: isize, f: u32) -> i32; fn IsIconic(h: isize) -> i32; fn IsWindowVisible(h: isize) -> i32; fn SendMessageTimeoutW(h: isize, m: u32, w: usize, l: isize, f: u32, ms: u32, r: *mut usize) -> isize; }
#[link(name = "gdi32")]
extern "system" { fn CreateCompatibleDC(d: isize) -> isize; fn CreateCompatibleBitmap(d: isize, w: i32, h: i32) -> isize; fn SelectObject(d: isize, o: isize) -> isize; fn GetDIBits(d: isize, b: isize, s: u32, n: u32, px: *mut u8, i: *mut u32, u: u32) -> i32; fn DeleteDC(d: isize) -> i32; fn DeleteObject(o: isize) -> i32; }
static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// No frames: is the window minimised, or does it not answer any more?
fn watch() {
    let title: Vec<u16> = TITLE.encode_utf16().chain([0]).collect();
    let mut was = 0;
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let n = FRAMES.load(std::sync::atomic::Ordering::SeqCst);
        if n == was { unsafe {
            let h = FindWindowW(std::ptr::null(), title.as_ptr());
            let mut r = 0;
            println!("  NO FRAMES for 5 s: window {h}, minimised {}, visible {}, answers {}", IsIconic(h), IsWindowVisible(h), SendMessageTimeoutW(h, 0, 0, 0, 0, 2000, &mut r));
        } }
        was = n;
    }
}
const TITLE: &str = "Anarchia media test";
impl eframe::App for Drive {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let t = Instant::now();
        FRAMES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.app.frame_update(ctx, frame);
        let ms = t.elapsed().as_millis();
        if ms > 150 { println!("slow frame: {ms} ms in step {}", self.step); }
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(TITLE.into()));
        ctx.request_repaint_after(Duration::from_millis(50));
        let s = self.at.elapsed().as_secs();
        assert!(s < 120, "stuck at step {}", self.step);
        if self.step > 5 { if let Some(e) = self.app.media_test_error() { println!("  POSTING FAILED: {e}"); } }
        let say = self.app.flash.lock().unwrap().clone();
        if self.step > 0 && !say.is_empty() && !self.shots.contains(&"said") { println!("toast: {say}"); self.shots.push("said"); }
        match self.step {
            0 => {
                let a = &mut self.app;
                if !self.asked {
                    self.asked = true;
                    a.gate = Gate::Create; a.u_name = "Tomoko".into(); a.u_pass = "passphrase1".into(); a.u_pass2 = a.u_pass.clone();
                    a.data_dir = data_dir().join("id"); std::fs::create_dir_all(&a.data_dir).unwrap();
                    a.unlock();
                }
                assert!(a.u_err.is_empty(), "{}", a.u_err);
                if a.be.is_none() { return; }
                self.app.view = View::Media;
                self.next("account made");
            }
            1 if s >= 2 => { self.shoot("1-intro.png"); self.next("first visit"); }
            2 if s >= 4 => { self.app.node().unwrap().set_social_cfg(SocialCfg { on: true, share: true, hide_tab: false, daily_mb: 500, disk_mb: 1000 }); self.next("on"); }
            3 if s >= 2 => { self.shoot("2-empty.png"); self.next("empty feed"); }
            // Each file through the New post window.
            4 | 7 | 10 | 13 if s >= 3 => { let f = ["photo.jpg", "small.mp4", "big.mp4", "long.mkv"][(self.step - 4) / 3]; self.app.media_test_open(); self.app.media_picked(self.live.join(f)); self.next(f); }
            5 | 8 | 11 | 14 => {
                if s >= 3 && self.step == 11 && !self.shots.contains(&"web") { self.shots.push("web"); self.shoot("4-smaller.png"); }
                match self.app.media_test_ready(&format!("post {} by test", self.step)) {
                    Some(Ok(d)) => { println!("  {d}"); self.next("ready"); if self.step == 6 { self.shoot("3-compose.png"); } }
                    Some(Err(e)) => { println!("  REFUSED: {e}"); self.app.media_test_close(); self.next("refused"); self.step += 1; }
                    None => {}
                }
            }
            6 | 9 | 12 | 15 if s >= 3 => {
                if !self.asked { return; }
                let n = self.posts().len();
                if self.app.media_test_post() { self.at = Instant::now(); self.shots.retain(|x| *x != "said"); return; }
                if !self.app.media_window_open() { assert!(n > 0); println!("  posts: {n}"); self.next("posted"); }
            }
            16 => {
                let n = self.app.node().unwrap();
                let p = self.posts();
                for x in &p { let b = std::fs::read(n.social_path(&x.media).unwrap()).unwrap(); std::fs::write(self.live.join(format!("out-{}.{}", x.text.replace(' ', "-"), match x.media.kind { MediaKind::Picture => "jpg", MediaKind::Mp4 => "mp4", MediaKind::Webm => "webm" })), b).unwrap(); }
                let first = p.last().unwrap().id;
                for (t, anon) in [("First!", false), ("who made this?", true)] { n.social_comment(first, t, anon).unwrap(); }
                self.next("commented");
            }
            // The newest one is on screen and plays by itself.
            17 if s >= 6 => { self.shoot("5-video.png"); self.next("video on screen"); }
            18 if s >= 4 => { self.app.media_test_js("post({do:'comment',id:cur,x:'playing '+(by[cur].v&&!by[cur].v.paused&&by[cur].v.currentTime>0)+' '+order.length+' posts',j:9001});heart(by[cur],true);go(-1)"); self.next("heart, then down"); }
            19 if s >= 3 => { self.shoot("5b-next.png"); let p = self.posts(); assert_eq!(p[0].hearts, 1); assert!(p[0].hearted); println!("  {:?}", self.app.node().unwrap().social_comments(p[0].id).iter().map(|c| c.text.clone()).collect::<Vec<_>>()); self.app.media_test_js("place(order.find(i=>!by[i].k));panel(true)"); self.next("down to the first"); }
            20 if s >= 4 => { self.shoot("6-picture.png"); self.next("picture with comments"); }
            21 if s >= 4 => { ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(420.0, 800.0))); self.app.pane = Pane::Chat; self.next("phone size"); }
            22 if s >= 3 => { self.shoot("7-narrow.png"); self.app.media_test_js("panel(false);heart(by[cur],true)"); self.next("narrow"); }
            23 if s >= 4 => { if !self.shots.contains(&"n2") { self.shots.push("n2"); self.shoot("7b-narrow.png"); self.at = Instant::now(); return; } ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(1200.0, 800.0))); self.app.show_settings = true; self.app.settings_tab = STab::Media; self.next("settings"); }
            24 if s >= 3 => { self.shoot("8-settings.png"); self.next("settings shown"); }
            25 if s >= 4 => { println!("all done"); if let Some(n) = self.app.node() { n.shutdown(); } std::process::exit(0); }
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn live_media() {
    use winit::platform::windows::EventLoopBuilderExtWindows;
    let live = PathBuf::from(std::env::var_os("LIVE").expect("LIVE"));
    assert!(std::env::var_os("ANARCHIA_DATA").is_some());
    let _ = std::fs::remove_dir_all(data_dir());
    std::fs::create_dir_all(data_dir()).unwrap();
    let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap());
    let _g = rt.enter();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 800.0]).with_title(TITLE),
        event_loop_builder: Some(Box::new(|b| { b.with_any_thread(true); })),
        ..Default::default()
    };
    std::thread::spawn(watch);
    eframe::run_native("media-test", opts, Box::new(move |cc| Box::new(Drive { app: App::new(cc, rt), live, step: 0, at: Instant::now(), shots: vec![], asked: false }))).unwrap();
}
