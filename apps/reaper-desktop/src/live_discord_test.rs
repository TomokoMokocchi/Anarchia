//! The real window, driven from inside (run by hand): a made-up Discord export goes through the
//! import window and is looked at. `ANARCHIA_DATA` = an empty test folder, `LIVE` = where the
//! export is made and pictures of the window go.
use crate::*;

struct Drive { app: App, live: PathBuf, step: u32, at: Instant, shot: Option<&'static str>, sid: ServerId }
impl Drive {
    fn next(&mut self, s: &str) { println!("[{:>3} s] step {} done: {s}", self.at.elapsed().as_secs(), self.step); self.step += 1; self.at = Instant::now(); }
    fn shoot(&mut self, ctx: &egui::Context, name: &'static str) { self.shot = Some(name); ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot); }
    fn chan(&self, n: &str) -> ChannelId { self.app.servers.iter().find(|s| s.id == self.sid).unwrap().channels.iter().find(|c| c.0.name.contains(n)).unwrap().0.id }
}
fn sf(n: u64) -> u64 { (1_700_000_000_000u64 - 1_420_070_400_000 + n * 600_000) << 22 }
fn make(dir: &std::path::Path) {
    let media = dir.join("Our place - general.json_Files");
    std::fs::create_dir_all(&media).unwrap();
    for (k, n) in ["ann.png", "bob.png", "hill.png"].iter().enumerate() { image::RgbImage::from_fn(640, 400, |x, y| image::Rgb([(x / 3 + k as u32 * 90) as u8, (y / 2) as u8, 160 - k as u8 * 60])).save(media.join(n)).unwrap(); }
    let who = [("11", "Ann", "#E91E63", r#""Our place - general.json_Files/ann.png""#), ("12", "Bob", "#3498DB", r#""Our place - general.json_Files/bob.png""#), ("13", "Helper", "#101010", "null")];
    let msg = |n: u64, w: usize, text: &str, more: &str| format!(r#"{{"id":"{}","type":"{}","timestampEdited":null,"isPinned":{},"content":{},"author":{{"id":"{}","name":"{}","nickname":"{}","color":"{}","isBot":{},"avatarUrl":{}}}{more}}}"#, sf(n), if more.contains("reference") { "Reply" } else { "Default" }, n == 596, serde_json::to_string(text).unwrap(), who[w].0, who[w].1, who[w].1, who[w].2, w == 2, who[w].3);
    let file = |name: &str, ch: u64, kind: &str, parent: (u64, &str), cname: &str, m: Vec<String>| std::fs::write(dir.join(name), format!(r#"{{"guild":{{"id":"7","name":"Our place","iconUrl":"Our place - general.json_Files/hill.png"}},"channel":{{"id":"{ch}","type":"{kind}","categoryId":"{}","category":"{}","name":"{cname}"}},"messages":[{}]}}"#, parent.0, parent.1, m.join(",")).into_bytes()).unwrap();
    let mut v: Vec<String> = (0..595).map(|n| msg(n, (n / 3 % 2) as usize, &format!("old message number {n}, said a while ago"), "")).collect();
    v.push(msg(595, 0, "look where we were yesterday", r#","attachments":[{"id":"900","url":"Our place - general.json_Files/hill.png","fileName":"hill.png","fileSizeBytes":100}],"reactions":[{"emoji":{"id":"","name":"❤"},"count":4},{"emoji":{"id":"5","name":"wave"},"count":1}]"#));
    v.push(msg(596, 1, "wow, **nice**", &format!(r#","reference":{{"messageId":"{}"}}"#, sf(595))));
    v.push(msg(597, 1, "this one was never downloaded", r#","attachments":[{"id":"901","url":"https://cdn.discordapp.com/attachments/1/2/plan.pdf?ex=60000000&is=1&hm=0&","fileName":"plan.pdf","fileSizeBytes":70000}]"#));
    v.push(msg(598, 2, "", r#","embeds":[{"title":"Weather","description":"Sunny all day","fields":[{"name":"Wind","value":"none"}]}]"#));
    file("Our place - general.json", 100, "GuildTextChat", (50, "Text channels"), "general", v);
    file("Our place - Lounge.json", 101, "GuildVoiceChat", (51, "Voice"), "Lounge", vec![msg(3, 0, "can you hear me?", ""), msg(4, 1, "no", "")]);
    file("Our place - trip.json", 102, "GuildPublicThread", (100, "general"), "Trip plans", vec![msg(5, 0, "let's plan it here", "")]);
}
impl eframe::App for Drive {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) { eframe::App::on_exit(&mut self.app, gl); }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let t = Instant::now();
        self.app.frame_update(ctx, frame);
        if t.elapsed().as_millis() > 100 { println!("slow frame: {} ms in step {}", t.elapsed().as_millis(), self.step); }
        ctx.request_repaint_after(Duration::from_millis(100));
        let img = ctx.input(|i| i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        if let Some((i, n)) = img.and_then(|i| Some((i, self.shot.take()?))) {
            let px: Vec<u8> = i.pixels.iter().flat_map(|p| p.to_array()).collect();
            image::RgbaImage::from_raw(i.width() as u32, i.height() as u32, px).unwrap().save(self.live.join(n)).unwrap();
        }
        let secs = self.at.elapsed().as_secs();
        assert!(secs < 120, "stuck at step {}", self.step);
        let node = self.app.be.as_ref().map(|b| b.node.clone());
        match self.step {
            0 => {
                let a = &mut self.app;
                a.gate = Gate::Create; a.u_name = "Tomoko".into(); a.u_pass = "passphrase1".into(); a.u_pass2 = a.u_pass.clone();
                a.data_dir = data_dir().join("id"); std::fs::create_dir_all(&a.data_dir).unwrap();
                if a.u_err.is_empty() && a.opening.is_none() && a.be.is_none() && secs == 0 { a.unlock(); }
                if a.be.is_none() { return; }
                a.open_discord(None, None); a.discord.help = true;
                self.next("account made");
            }
            1 if secs >= 2 => { self.shoot(ctx, "1-help.png"); self.next("window"); }
            2 if secs >= 1 => { self.app.discord.help = false; let d = self.live.join("export"); make(&d); self.app.discord_add(vec![d]); self.next("exports picked"); }
            3 if secs >= 3 => { self.shoot(ctx, "2-found.png"); self.next("read"); }
            4 if secs >= 1 => { self.app.discord.go = true; self.next("import pressed"); }
            5 if secs >= 4 => { let s = node.unwrap().servers(); assert_eq!(s.len(), 1); self.sid = s[0].id; self.shoot(ctx, "3-done.png"); self.next("imported"); }
            6 if secs >= 1 => { self.app.modal = Modal::None; self.app.view = View::Server(self.sid, self.chan("general")); self.next("channel opened"); }
            7 if secs >= 5 => { self.shoot(ctx, "4-channel.png"); self.next("channel"); }
            8 if secs >= 1 => { self.app.view = View::Server(self.sid, self.chan("Lounge")); self.next("voice opened"); }
            9 if secs >= 3 => { self.shoot(ctx, "5-voice.png"); self.next("voice chat"); }
            10 if secs >= 1 => { let t = node.unwrap().history_threads(self.sid, self.chan("general"))[0].id; self.app.view = View::Server(self.sid, t); self.next("thread opened"); }
            11 if secs >= 3 => { self.shoot(ctx, "6-thread.png"); self.next("thread"); }
            12 if secs >= 1 => { self.app.view = View::Server(self.sid, self.chan("general")); self.app.search_open = true; self.app.search_all = false; self.app.search_q = "number 123".into(); self.next("searching"); }
            13 if secs >= 3 => {
                assert_eq!(self.app.search_hits.len(), 1, "{:?}", self.app.search_hits.len());
                let h = self.app.search_hits[0].clone();
                node.unwrap().history_jump(self.sid, self.chan("general"), h.id);
                self.app.jump_to = Some(h.id); self.app.highlight = Some((h.id, Instant::now() + Duration::from_secs(30)));
                self.next("result clicked");
            }
            14 if secs >= 3 => { self.shoot(ctx, "7-jumped.png"); self.next("jumped"); }
            15 if secs >= 1 => { ctx.send_viewport_cmd(egui::ViewportCommand::Close); self.app.quit = true; self.next("over"); }
            _ => {}
        }
    }
}

#[test]
#[ignore]
fn live_discord() {
    use winit::platform::windows::EventLoopBuilderExtWindows;
    let live = PathBuf::from(std::env::var_os("LIVE").expect("LIVE"));
    assert!(std::env::var_os("ANARCHIA_DATA").is_some());
    let _ = std::fs::remove_dir_all(data_dir());
    std::fs::create_dir_all(data_dir()).unwrap();
    let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap());
    let _g = rt.enter();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 800.0]).with_title("Anarchia Discord test"),
        event_loop_builder: Some(Box::new(|b| { b.with_any_thread(true); })),
        ..Default::default()
    };
    let rt2 = rt.clone();
    eframe::run_native("anarchia-discord-test", opts, Box::new(move |cc| Box::new(Drive { app: App::new(cc, rt2), live, step: 0, at: Instant::now(), shot: None, sid: [0; 16] }))).unwrap();
}
