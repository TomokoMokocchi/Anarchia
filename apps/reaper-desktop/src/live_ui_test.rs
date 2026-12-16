//! The real app, driven from inside (run by hand): settings page, the server download over real Tor,
//! close to tray, start again, exit. `ANARCHIA_DATA` = an empty test folder, `LIVE` = a folder with
//! game.html and skin.png (pictures of the window go there), `ANARCHIA_EXE` = a built anarchia.
use crate::*;
use crate::world::Stage;

struct Drive { app: App, live: PathBuf, step: u32, at: Instant, frames: u64, frames_then: u64, shot: Option<&'static str>, seen: Stage }
impl Drive {
    fn next(&mut self, s: &str) { println!("[{:>3} s] step {} done: {s}", self.at.elapsed().as_secs(), self.step); self.step += 1; self.at = Instant::now(); self.frames_then = self.frames; }
    fn shoot(&mut self, ctx: &egui::Context, name: &'static str) { self.shot = Some(name); ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot); }
    fn away(&self) -> bool { self.app.tray.as_ref().map_or(false, |t| t.away()) }
}
impl eframe::App for Drive {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) { eframe::App::on_exit(&mut self.app, gl); }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.frames += 1;
        self.app.frame_update(ctx, frame);
        ctx.request_repaint_after(Duration::from_millis(if self.away() { 1000 } else { 100 }));
        let img = ctx.input(|i| i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        if let Some((i, n)) = img.and_then(|i| Some((i, self.shot.take()?))) {
            let px: Vec<u8> = i.pixels.iter().flat_map(|p| p.to_array()).collect();
            image::RgbaImage::from_raw(i.width() as u32, i.height() as u32, px).unwrap().save(self.live.join(n)).unwrap();
        }
        let secs = self.at.elapsed().as_secs();
        assert!(secs < 1500, "stuck at step {}", self.step);
        let w = self.app.world.clone();
        match self.step {
            0 => {
                let a = &mut self.app;
                a.gate = Gate::Create; a.u_name = "Tomoko".into(); a.u_pass = "passphrase1".into(); a.u_pass2 = a.u_pass.clone();
                a.data_dir = data_dir().join("id"); std::fs::create_dir_all(&a.data_dir).unwrap();
                a.unlock();
                assert!(a.be.is_some(), "{}", a.u_err);
                let w = a.world.clone().unwrap();
                w.set_game(&self.live.join("game.html")).unwrap(); w.set_skin(Some(&self.live.join("skin.png"))).unwrap();
                a.show_settings = true; a.settings_tab = ui_settings::STab::World;
                // Leave server.jar out of LIVE to test the download as well.
                let _ = std::fs::create_dir_all(w.server_dir()); let _ = std::fs::copy(self.live.join("server.jar"), w.server_dir().join("server.jar"));
                self.next("account made");
            }
            1 if secs >= 2 => { self.shoot(ctx, "1-settings.png"); w.unwrap().set_cfg(|c| c.eula = true); self.next("settings page"); }
            2 if secs >= 2 => { w.unwrap().set_hosting(true); self.next("hosting switched on"); }
            3 => {
                let s = w.unwrap().stage();
                if s != self.seen { println!("[{secs:>3} s] {s:?}"); self.seen = s.clone(); }
                if matches!(s, Stage::Downloading(20..)) && self.shot.is_none() && !self.live.join("2-download.png").exists() { self.shoot(ctx, "2-download.png"); }
                assert!(!matches!(s, Stage::Failed(_) | Stage::NoJava), "{s:?}");
                if s == Stage::Running { self.next("server downloaded over Tor and running"); }
            }
            4 if secs >= 2 => { self.shoot(ctx, "3-running.png"); self.next("running"); }
            5 if secs >= 2 => { ctx.send_viewport_cmd(egui::ViewportCommand::Close); self.next("window closed"); }
            6 if secs >= 45 => {
                assert!(self.away(), "in the tray");
                assert_eq!(w.unwrap().stage(), Stage::Running);
                let n = self.frames - self.frames_then;
                assert!((20..400).contains(&n), "the app ticks, calmly: {n} frames in 45 s");
                println!("{n} frames in 45 s in the tray");
                let t = Instant::now();
                let mut c = std::process::Command::new(std::env::var_os("ANARCHIA_EXE").unwrap()).spawn().unwrap();
                while c.try_wait().unwrap().is_none() { assert!(t.elapsed().as_secs() < 8, "the second start should end by itself"); std::thread::sleep(Duration::from_millis(50)); }
                self.next("world still running in the tray; started Anarchia again");
            }
            7 if secs >= 3 => { assert!(!self.away(), "the window is back"); self.shoot(ctx, "4-back.png"); self.next("window is back"); }
            8 if secs >= 2 => { ctx.send_viewport_cmd(egui::ViewportCommand::Close); self.next("closed again"); }
            9 if secs >= 3 => { assert!(self.away()); tray::click_exit(); self.next("Exit clicked"); }
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn live_tray() {
    use winit::platform::windows::EventLoopBuilderExtWindows;
    let live = PathBuf::from(std::env::var_os("LIVE").expect("LIVE"));
    assert!(std::env::var_os("ANARCHIA_DATA").is_some());
    let _ = std::fs::remove_dir_all(data_dir());
    std::fs::create_dir_all(data_dir()).unwrap();
    for n in ["1-settings.png", "2-download.png", "3-running.png", "4-back.png"] { let _ = std::fs::remove_file(live.join(n)); }
    let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap());
    let _g = rt.enter();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 800.0]).with_title("Anarchia tray test"),
        event_loop_builder: Some(Box::new(|b| { b.with_any_thread(true); })),
        ..Default::default()
    };
    eframe::run_native("tray-test", opts, Box::new(move |cc| Box::new(Drive { app: App::new(cc, rt), live, step: 0, at: Instant::now(), frames: 0, frames_then: 0, shot: None, seen: Stage::Off }))).unwrap();
    // Exited: the server saves and goes.
    let log = data_dir().join("id/eaglercraft/server/logs/latest.log");
    let t = Instant::now();
    while { let l = std::fs::read_to_string(&log).unwrap(); !l.rsplit_once("Stopping server").map_or(false, |(_, after)| after.contains("All dimensions are saved")) } { assert!(t.elapsed().as_secs() < 60, "the server should stop after Exit"); std::thread::sleep(Duration::from_millis(500)); }
    assert!(!data_dir().join("tray").exists());
    println!("server saved and stopped {} s after Exit", t.elapsed().as_secs());
}
