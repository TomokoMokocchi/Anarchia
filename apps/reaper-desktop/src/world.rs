//! Minecraft (Eaglercraft) worlds: my always-on world server, the local page + bridge the game runs
//! from, and the game's window. Desktop only. Design notes: tools/eaglercraft/README.md.
//!
//! - The server is the official one from Mojang, on 127.0.0.1 only, in a process of its own that
//!   outlives the game window, and Anarchia's window too (it goes to the tray): the world closes when
//!   Anarchia really exits. Friends reach it through `reaper_node::world`.
//! - The game is an HTML file the user picks. It's served from 127.0.0.1 with the player's name and
//!   skin put in, and told to join through a WebSocket on the same address, which is the bridge.
use base64::Engine;
use reaper_core::identity::PublicId;
use reaper_node::backup::{Http, HttpRequest};
use reaper_node::Node;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The server that speaks the game file's version (26.2, protocol 776), from Mojang's version manifest.
const JAR_URL: &str = "https://piston-data.mojang.com/v1/objects/823e2250d24b3ddac457a60c92a6a941943fcd6a/server.jar";
const JAR_SHA1: &str = "823e2250d24b3ddac457a60c92a6a941943fcd6a";
const JAR_SIZE: usize = 60_894_273;
const JAVA_MIN: u32 = 25;
pub const EULA_URL: &str = "https://aka.ms/MinecraftEULA";
pub const JAVA_URL: &str = "https://adoptium.net/temurin/releases/?version=25";

/// This device's settings (not synced: the world lives on this device).
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Cfg {
    /// Host my world whenever Anarchia is open.
    pub host: bool,
    /// The user accepted Mojang's EULA in Settings.
    pub eula: bool,
    /// Java picked by hand.
    pub java: Option<PathBuf>,
    pub slim: bool,
    /// The game's own settings belong to its address, so the port stays the same.
    pub port: u16,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Stage { #[default] Off, Downloading(u8), Starting, Running, Stopping, NoJava, Failed(String) }

#[derive(Default)]
struct Host { stage: Stage, stdin: Option<ChildStdin>, want: bool, running: bool, log: VecDeque<String> }

/// One click on "Join world": whose world (None = mine) and my name there.
struct Visit { peer: Option<PublicId>, name: String }

pub struct World {
    dir: PathBuf,
    cfg: Mutex<Cfg>,
    host: Mutex<Host>,
    visits: Mutex<HashMap<String, Visit>>,
    games: Mutex<Vec<std::process::Child>>,
    port: tokio::sync::Mutex<Option<u16>>,
    rt: tokio::runtime::Handle,
    node: Node,
    http: Arc<dyn Http>,
    ctx: eframe::egui::Context,
}

impl World {
    pub fn new(data: &Path, node: Node, http: Arc<dyn Http>, rt: tokio::runtime::Handle, ctx: eframe::egui::Context) -> Arc<World> {
        let dir = data.join("eaglercraft");
        let cfg: Cfg = std::fs::read(dir.join("world.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let w = Arc::new(World { dir, cfg: Mutex::new(cfg.clone()), host: Default::default(), visits: Default::default(), games: Default::default(), port: Default::default(), rt, node, http, ctx });
        if cfg.host && cfg.eula { w.start(); }
        w
    }
    pub fn cfg(&self) -> Cfg { self.cfg.lock().unwrap().clone() }
    pub fn set_cfg(&self, f: impl FnOnce(&mut Cfg)) {
        let c = { let mut c = self.cfg.lock().unwrap(); f(&mut c); c.clone() };
        let _ = std::fs::create_dir_all(&self.dir);
        if let Err(e) = std::fs::write(self.dir.join("world.json"), serde_json::to_vec_pretty(&c).unwrap_or_default()) { tracing::warn!("world settings: {e}"); }
    }
    pub fn stage(&self) -> Stage { self.host.lock().unwrap().stage.clone() }
    pub fn log_tail(&self) -> Vec<String> { self.host.lock().unwrap().log.iter().cloned().collect() }
    pub fn server_dir(&self) -> PathBuf { self.dir.join("server") }

    // ---------------- the game file and the skin ----------------
    fn game_path(&self) -> PathBuf { self.dir.join("game.html") }
    pub fn has_game(&self) -> bool { self.game_path().is_file() }
    /// Keep a copy of the Eaglercraft file the user picked.
    pub fn set_game(&self, p: &Path) -> Result<(), String> {
        let b = std::fs::read(p).map_err(|e| e.to_string())?;
        if head_end(&b).is_none() || !has(&b, b"eaglercraftXOpts") { return Err("that isn't an Eaglercraft game file (one .html with the whole game)".into()); }
        std::fs::create_dir_all(&self.dir).and_then(|_| std::fs::write(self.game_path(), b)).map_err(|e| e.to_string())
    }
    fn skin_path(&self) -> PathBuf { self.dir.join("skin.png") }
    pub fn skin(&self) -> Option<image::RgbaImage> { read_skin(&std::fs::read(self.skin_path()).ok()?).ok() }
    pub fn set_skin(&self, p: Option<&Path>) -> Result<(), String> {
        let Some(p) = p else { let _ = std::fs::remove_file(self.skin_path()); return Ok(()) };
        if std::fs::metadata(p).map_err(|e| e.to_string())?.len() > 1024 * 1024 { return Err("that picture is too big for a skin".into()); }
        let img = read_skin(&std::fs::read(p).map_err(|e| e.to_string())?)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        // Saved from the pixels alone: nothing else in the file comes along.
        img.save_with_format(self.skin_path(), image::ImageFormat::Png).map_err(|e| e.to_string())
    }

    // ---------------- hosting ----------------
    pub fn set_hosting(self: &Arc<Self>, on: bool) {
        self.set_cfg(|c| c.host = on);
        if on { self.start(); } else { self.stop(); }
    }
    fn set_stage(&self, s: Stage) { self.host.lock().unwrap().stage = s; self.ctx.request_repaint(); }
    pub fn start(self: &Arc<Self>) {
        { let mut h = self.host.lock().unwrap(); h.want = true; if h.running { return; } h.running = true; h.stage = Stage::Starting; }
        let me = self.clone();
        let _ = std::thread::Builder::new().name("world-host".into()).spawn(move || me.host_loop());
    }
    /// Save the world and stop the server (it finishes in the background).
    pub fn stop(&self) {
        {
            let mut h = self.host.lock().unwrap();
            h.want = false;
            h.stage = if h.running { Stage::Stopping } else { Stage::Off };
            h.stdin = None; // the helper process sees the pipe close and stops the server properly
        }
        self.node.set_world(None);
    }
    /// Anarchia exits: the world is saved and closed, and game windows (which play through us) go too.
    pub fn close(&self) {
        self.stop();
        for mut g in self.games.lock().unwrap().drain(..) { let _ = g.kill(); }
    }
    fn wanted(&self) -> bool { self.host.lock().unwrap().want }

    fn host_loop(self: Arc<Self>) {
        let (mut quick, mut last) = (0, Stage::Off);
        while self.wanted() {
            let began = Instant::now();
            last = self.run_once().err().unwrap_or(Stage::Off);
            self.node.set_world(None);
            self.host.lock().unwrap().stdin = None;
            if !self.wanted() || last == Stage::NoJava { break; }
            // It stopped by itself. Try again, unless it keeps failing right away.
            quick = if began.elapsed() < Duration::from_secs(120) { quick + 1 } else { 1 };
            if quick >= 4 { if last == Stage::Off { last = Stage::Failed(self.why()); } break; }
            self.set_stage(Stage::Starting);
            for _ in 0..quick * 20 { if !self.wanted() { break; } std::thread::sleep(Duration::from_millis(500)); }
        }
        let again = {
            let mut h = self.host.lock().unwrap();
            h.running = false;
            let gave_up = h.want && last != Stage::Off;
            h.stage = if gave_up { last } else { Stage::Off };
            h.want && !gave_up // switched on again while the old one was still stopping
        };
        self.ctx.request_repaint();
        if again { self.start(); }
    }
    /// The line that says why the server stopped.
    fn why(&self) -> String {
        let h = self.host.lock().unwrap();
        h.log.iter().rev().find(|l| l.contains("ERROR") || l.contains("Exception") || l.contains("FATAL")).or(h.log.back()).cloned().unwrap_or_else(|| "the server stopped".into())
    }
    fn run_once(&self) -> Result<(), Stage> {
        let fail = |e: String| Stage::Failed(e);
        let java = find_java(self.cfg().java.as_deref()).ok_or(Stage::NoJava)?;
        let dir = self.server_dir();
        std::fs::create_dir_all(&dir).map_err(|e| fail(e.to_string()))?;
        self.fetch_jar(&dir).map_err(fail)?;
        if !self.wanted() { return Ok(()); }
        self.set_stage(Stage::Starting);
        // Only ever written after the user ticked the box.
        if !self.cfg().eula { return Err(fail("the Minecraft EULA isn't accepted".into())); }
        std::fs::write(dir.join("eula.txt"), "eula=true\n").map_err(|e| fail(e.to_string()))?;
        let port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map_err(|e| fail(e.to_string()))?.port();
        let props = dir.join("server.properties");
        std::fs::write(&props, server_properties(&std::fs::read_to_string(&props).unwrap_or_default(), port)).map_err(|e| fail(e.to_string()))?;

        let exe = this_exe().map_err(|e| fail(e.to_string()))?;
        let mut c = Command::new(exe);
        c.arg("--world-server").arg(&java).arg(&dir).current_dir(&dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        no_window(&mut c);
        let mut child = c.spawn().map_err(|e| fail(e.to_string()))?;
        let out = child.stdout.take().unwrap();
        let input = child.stdin.take();
        { let mut h = self.host.lock().unwrap(); h.log.clear(); if h.want { h.stdin = input; } }
        for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line).trim_end().to_string();
            let ready = line.contains("]: Done (");
            let name = if ready { self.node.my_world_name() } else { String::new() };
            let up = {
                let mut h = self.host.lock().unwrap();
                if h.log.len() >= 200 { h.log.pop_front(); }
                h.log.push_back(line);
                let up = ready && h.want;
                if up {
                    h.stage = Stage::Running;
                    // It's my world: I run it.
                    if let Some(i) = h.stdin.as_mut() { let _ = writeln!(i, "op {name}"); let _ = i.flush(); }
                }
                up
            };
            if up { self.node.set_world(Some(port)); self.ctx.request_repaint(); }
        }
        let _ = child.wait();
        Ok(())
    }
    /// The official server, over Tor, in pieces (a Tor circuit may not last for all of it), checked
    /// against Mojang's checksum every time.
    fn fetch_jar(&self, dir: &Path) -> Result<(), String> {
        let jar = dir.join("server.jar");
        if std::fs::read(&jar).map_or(false, |b| sha1_hex(&b) == JAR_SHA1) { return Ok(()); }
        const PIECE: usize = 4 * 1024 * 1024;
        let part = dir.join("server.jar.part");
        let mut got = std::fs::read(&part).unwrap_or_default();
        if got.len() > JAR_SIZE { got.clear(); }
        let mut fails = 0;
        while got.len() < JAR_SIZE {
            if !self.wanted() { return Ok(()); }
            self.set_stage(Stage::Downloading((got.len() * 100 / JAR_SIZE) as u8));
            let to = (got.len() + PIECE).min(JAR_SIZE);
            let req = HttpRequest { method: "GET".into(), url: JAR_URL.into(), headers: vec![("Range".into(), format!("bytes={}-{}", got.len(), to - 1))], body: vec![] };
            let err = match self.rt.block_on(self.http.send(req, PIECE + 1024)) {
                Ok(r) if r.status == 206 && r.body.len() == to - got.len() => {
                    got.extend_from_slice(&r.body);
                    std::fs::write(&part, &got).map_err(|e| e.to_string())?;
                    fails = 0;
                    continue;
                }
                Ok(r) => format!("Mojang's server answered {}", r.status),
                Err(e) => e.to_string(),
            };
            fails += 1;
            if fails >= 6 { return Err(format!("couldn't download the Minecraft server: {err}")); }
            std::thread::sleep(Duration::from_secs(3));
        }
        let _ = std::fs::remove_file(&part);
        if sha1_hex(&got) != JAR_SHA1 { return Err("the downloaded Minecraft server is damaged; try again".into()); }
        std::fs::write(&jar, &got).map_err(|e| e.to_string())
    }

    // ---------------- playing ----------------
    /// Open the game in a friend's world (`None` = my own), as me.
    pub async fn play(self: &Arc<Self>, peer: Option<PublicId>, title: String) -> Result<(), String> {
        let url = self.visit(peer).await?;
        let mut c = Command::new(this_exe().map_err(|e| e.to_string())?);
        // By environment, not arguments: other programs can list those.
        c.arg("--game-window").env("ANARCHIA_GAME_URL", url).env("ANARCHIA_GAME_TITLE", title).env("ANARCHIA_GAME_DIR", self.dir.join("web"));
        let game = c.spawn().map_err(|e| e.to_string())?;
        let mut g = self.games.lock().unwrap();
        g.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        g.push(game);
        Ok(())
    }
    /// The address of a game page that joins that world.
    async fn visit(self: &Arc<Self>, peer: Option<PublicId>) -> Result<String, String> {
        let name = match peer {
            // Ask first, so a closed world is said here and not by the game half a minute later.
            Some(p) => self.node.join_world(p).await.map_err(|e| e.to_string())?.1,
            None => { self.node.open_my_world().await.map_err(|e| e.to_string())?; self.node.my_world_name() }
        };
        let port = self.serve().await?;
        let token = format!("w{}", hex(&rand16()));
        self.visits.lock().unwrap().insert(token.clone(), Visit { peer, name });
        Ok(format!("http://127.0.0.1:{port}/play/{token}"))
    }
    /// The local page and bridge (started the first time it's needed).
    async fn serve(self: &Arc<Self>) -> Result<u16, String> {
        let mut g = self.port.lock().await;
        if let Some(p) = *g { return Ok(p); }
        let want = self.cfg().port;
        let l = match tokio::net::TcpListener::bind(("127.0.0.1", want)).await { Ok(l) => l, Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())? };
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        if want == 0 { self.set_cfg(|c| c.port = port); }
        *g = Some(port);
        // Not an owner: closing the identity ends this too.
        let me = Arc::downgrade(self);
        self.rt.spawn(async move {
            loop {
                let Ok((s, _)) = l.accept().await else { tokio::time::sleep(Duration::from_millis(200)).await; continue };
                let Some(me) = me.upgrade() else { break };
                tokio::spawn(async move { let _ = me.answer(s, port).await; });
            }
        });
        Ok(port)
    }
    /// One request: the game's page, or its WebSocket. Both need this run's secret address, and the
    /// exact host name (so no web page elsewhere can get in here, not even by pointing a name at us).
    async fn answer(self: Arc<Self>, mut s: tokio::net::TcpStream, port: u16) -> std::io::Result<()> {
        let _ = s.set_nodelay(true);
        let mut head = Vec::new();
        let read = async {
            while !head.ends_with(b"\r\n\r\n") {
                if head.len() > 16 * 1024 { return Err(std::io::Error::from(std::io::ErrorKind::InvalidData)); }
                head.push(s.read_u8().await?);
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(10), read).await.map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
        let head = String::from_utf8_lossy(&head).into_owned();
        match request(&head, port) {
            None => s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await,
            Some(Request::Page(token)) => {
                let Some(name) = self.visits.lock().unwrap().get(&token).map(|v| v.name.clone()) else { return not_found(&mut s).await };
                let Ok(page) = tokio::fs::read(self.game_path()).await else { return not_found(&mut s).await };
                let Some(at) = head_end(&page) else { return not_found(&mut s).await };
                let boot = self.boot(&token, &name, port);
                // The game may only talk to this address: nothing about the player or the world goes
                // anywhere else.
                let csp = format!("default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval' 'wasm-unsafe-eval'; connect-src 'self' data: blob: ws://127.0.0.1:{port}; worker-src 'self' blob: data:; frame-src 'none'; form-action 'none'");
                s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\nConnection: close\r\n\r\n", page.len() + boot.len()).as_bytes()).await?;
                s.write_all(&page[..at]).await?;
                s.write_all(boot.as_bytes()).await?;
                s.write_all(&page[at..]).await?;
                s.shutdown().await
            }
            Some(Request::Socket { token, key }) => {
                let Some(peer) = self.visits.lock().unwrap().get(&token).map(|v| v.peer) else { return not_found(&mut s).await };
                let accept = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11")));
                s.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await?;
                let world = match peer { Some(p) => self.node.join_world(p).await.map(|r| r.0), None => self.node.open_my_world().await };
                match world {
                    Ok(w) => bridge(s, w).await,
                    Err(e) => { tracing::warn!("world: {e}"); s.write_all(&frame(8, &[])).await }
                }
            }
        }
    }
    /// What goes into the page before the game starts: who I am and where to connect.
    fn boot(&self, token: &str, name: &str, port: u16) -> String {
        let skin = self.skin().map(|i| base64::engine::general_purpose::STANDARD.encode(i.as_raw()));
        let cfg = serde_json::json!({ "name": name, "join": token, "relay": format!("ws://127.0.0.1:{port}"), "skin": skin, "slim": self.cfg().slim }).to_string().replace('<', "\\u003c");
        format!("<script>{}</script><script>{}</script>", include_str!("../../../tools/eaglercraft/anarchia-eagler-identity.js"), include_str!("world_boot.js").replacen("__CFG__", &cfg, 1))
    }
}

/// Anarchia itself (it runs the server and the game window too). Tests name a built copy.
fn this_exe() -> std::io::Result<PathBuf> {
    #[cfg(test)]
    if let Some(p) = std::env::var_os("ANARCHIA_EXE") { return Ok(p.into()); }
    std::env::current_exe()
}

async fn not_found(s: &mut tokio::net::TcpStream) -> std::io::Result<()> { s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await }

#[derive(Debug, PartialEq)]
enum Request { Page(String), Socket { token: String, key: String } }
fn request(head: &str, port: u16) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let path = lines.next()?.strip_prefix("GET ")?.strip_suffix(" HTTP/1.1")?;
    let h: HashMap<String, &str> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.to_ascii_lowercase(), v.trim())).collect();
    let here = format!("127.0.0.1:{port}");
    if *h.get("host")? != here { return None; }
    if let Some(t) = path.strip_prefix("/play/") { return Some(Request::Page(t.split('?').next()?.into())); }
    let q = path.strip_prefix("/minecraft?")?;
    if *h.get("origin")? != format!("http://{here}") || !h.get("upgrade")?.eq_ignore_ascii_case("websocket") { return None; }
    let target = q.split('&').find_map(|p| p.strip_prefix("target="))?;
    // The game adds a port to the name it was given.
    let token = target.split([':', '%']).next()?.to_ascii_lowercase();
    Some(Request::Socket { token, key: h.get("sec-websocket-key")?.to_string() })
}

/// WebSocket frames <-> plain bytes, until either side ends.
async fn bridge(s: tokio::net::TcpStream, world: tokio::io::DuplexStream) -> std::io::Result<()> {
    let (mut sr, sw) = s.into_split();
    let (mut wr, mut ww) = tokio::io::split(world);
    let sw = tokio::sync::Mutex::new(sw);
    let to_world = async {
        loop {
            let (a, b) = (sr.read_u8().await?, sr.read_u8().await?);
            let n = match b & 0x7f { 126 => sr.read_u16().await? as u64, 127 => sr.read_u64().await?, n => n as u64 };
            if n > 16 * 1024 * 1024 || b & 0x80 == 0 { return Err(std::io::Error::from(std::io::ErrorKind::InvalidData)); }
            let mut mask = [0u8; 4];
            sr.read_exact(&mut mask).await?;
            let mut d = vec![0u8; n as usize];
            sr.read_exact(&mut d).await?;
            for (i, x) in d.iter_mut().enumerate() { *x ^= mask[i & 3]; }
            match a & 15 {
                0 | 2 => { ww.write_all(&d).await?; ww.flush().await?; }
                8 => return Ok(()),
                9 => sw.lock().await.write_all(&frame(10, &d)).await?,
                _ => {}
            }
        }
    };
    let from_world = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = wr.read(&mut buf).await?;
            if n == 0 { return Ok(()); }
            sw.lock().await.write_all(&frame(2, &buf[..n])).await?;
        }
    };
    let r = tokio::select! { r = to_world => r, r = from_world => r };
    let mut w = sw.lock().await;
    let _ = w.write_all(&frame(8, &[])).await;
    let _ = w.shutdown().await;
    r
}
fn frame(op: u8, d: &[u8]) -> Vec<u8> {
    let mut o = vec![0x80 | op];
    match d.len() { n if n < 126 => o.push(n as u8), n if n < 65536 => { o.push(126); o.extend((n as u16).to_be_bytes()); } n => { o.push(127); o.extend((n as u64).to_be_bytes()); } }
    o.extend_from_slice(d);
    o
}

fn has(b: &[u8], what: &[u8]) -> bool { b.windows(what.len()).any(|w| w == what) }
/// Right after `<head>` (which is near the start).
fn head_end(b: &[u8]) -> Option<usize> { b[..b.len().min(64 * 1024)].windows(6).position(|w| w.eq_ignore_ascii_case(b"<head>")).map(|i| i + 6) }
fn read_skin(b: &[u8]) -> Result<image::RgbaImage, String> {
    // Size first, so a tiny file can't unpack into a huge picture.
    let r = image::ImageReader::with_format(std::io::Cursor::new(b), image::ImageFormat::Png);
    if !matches!(r.into_dimensions(), Ok((64, 64 | 32))) { return Err("a skin is a PNG of 64×64 (or 64×32) pixels".into()); }
    image::load_from_memory_with_format(b, image::ImageFormat::Png).map(|i| i.to_rgba8()).map_err(|e| e.to_string())
}
fn sha1_hex(b: &[u8]) -> String { hex(&Sha1::digest(b)) }
fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn rand16() -> [u8; 16] { let mut b = [0u8; 16]; rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b); b }

/// The user's own settings stay; the ones that keep the server private and reachable are ours.
fn server_properties(old: &str, port: u16) -> String {
    let port = port.to_string();
    let ours = [("server-ip", "127.0.0.1"), ("server-port", port.as_str()), ("online-mode", "false"), ("enforce-secure-profile", "false"), ("enable-rcon", "false"), ("enable-query", "false"), ("management-server-enabled", "false"), ("accepts-transfers", "false")];
    // First start: a smaller view, since the world travels over Tor.
    let first = [("motd", "A world on Anarchia"), ("view-distance", "6"), ("simulation-distance", "6"), ("spawn-protection", "0"), ("max-players", "16")];
    let key = |l: &str| l.split('=').next().unwrap_or("").trim().to_string();
    let mut o: Vec<String> = old.lines().filter(|l| !ours.iter().any(|(k, _)| key(l) == *k)).map(String::from).collect();
    if old.trim().is_empty() { o.extend(first.iter().map(|(k, v)| format!("{k}={v}"))); }
    o.extend(ours.iter().map(|(k, v)| format!("{k}={v}")));
    o.join("\n") + "\n"
}

// ---------------- Java ----------------
/// The java program in this Java home, if it's new enough.
fn java_in(home: &Path) -> Option<PathBuf> {
    let rel = std::fs::read_to_string(home.join("release")).ok()?;
    let v = rel.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?.trim_matches('"').split(['.', '-', '+']).next()?.parse::<u32>().ok()?;
    let exe = home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });
    (v >= JAVA_MIN && exe.is_file()).then_some(exe)
}
fn home_of(exe: &Path) -> Option<PathBuf> { Some(std::fs::canonicalize(exe).ok()?.parent()?.parent()?.to_path_buf()) }
fn find_java(picked: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = picked.and_then(home_of).and_then(|h| java_in(&h)) { return Some(p); }
    if let Some(p) = std::env::var_os("JAVA_HOME").and_then(|h| java_in(Path::new(&h))) { return Some(p); }
    for d in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if let Some(p) = home_of(&d.join(if cfg!(windows) { "java.exe" } else { "java" })).and_then(|h| java_in(&h)) { return Some(p); }
    }
    let mut roots: Vec<PathBuf> = vec![];
    if cfg!(windows) {
        for v in ["ProgramFiles", "LOCALAPPDATA"] {
            let Some(b) = std::env::var_os(v) else { continue };
            for n in ["Eclipse Adoptium", "Java", "Microsoft", "Zulu", "BellSoft", "Amazon Corretto", "Programs\\Eclipse Adoptium"] { roots.push(Path::new(&b).join(n)); }
        }
    } else { roots.extend(["/usr/lib/jvm", "/usr/java", "/opt", "/Library/Java/JavaVirtualMachines"].map(PathBuf::from)); }
    roots.iter().flat_map(|r| std::fs::read_dir(r).into_iter().flatten().flatten()).find_map(|e| java_in(&e.path()).or_else(|| java_in(&e.path().join("Contents/Home"))))
}
/// Is this a Java that can run the server?
pub fn good_java(exe: &Path) -> bool { home_of(exe).and_then(|h| java_in(&h)).is_some() }

fn no_window(_c: &mut Command) {
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; _c.creation_flags(0x0800_0000); }
}

/// `--world-server <java> <folder>`: runs the server and stops it PROPERLY (saving the world) when
/// Anarchia closes our input, whether it meant to or crashed.
pub fn server_main(java: &std::ffi::OsStr, dir: &std::ffi::OsStr) -> i32 {
    let mut c = Command::new(java);
    c.args(["-Xms512M", "-Xmx2G", "--enable-native-access=ALL-UNNAMED", "-jar", "server.jar", "nogui"]).current_dir(dir).stdin(Stdio::piped());
    no_window(&mut c);
    let Ok(mut child) = c.spawn() else { return 1 };
    let mut to = child.stdin.take().unwrap();
    let child = Arc::new(Mutex::new(child));
    let kid = child.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) { if writeln!(to, "{line}").and_then(|_| to.flush()).is_err() { break; } }
        let _ = writeln!(to, "stop").and_then(|_| to.flush());
        std::thread::sleep(Duration::from_secs(90));
        let _ = kid.lock().unwrap().kill();
    });
    loop {
        if let Ok(Some(s)) = child.lock().unwrap().try_wait() { return s.code().unwrap_or(1); }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `--game-window`: the game, in a process of its own (it keeps running whatever Anarchia's window does).
pub fn game_window() -> eframe::Result<()> {
    use eframe::egui;
    type View = (wry::WebView, Box<wry::WebContext>);
    struct Game { url: String, dir: PathBuf, view: Option<View>, err: String, size: egui::Rect, full: Arc<Mutex<Option<bool>>> }
    impl eframe::App for Game {
        fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
            #[cfg(target_os = "linux")]
            while gtk::events_pending() { gtk::main_iteration_do(false); }
            ctx.request_repaint_after(Duration::from_millis(if cfg!(target_os = "linux") { 10 } else { 200 }));
            if let Some(f) = self.full.lock().unwrap().take() { ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(f)); }
            if self.view.is_none() && self.err.is_empty() {
                match self.open(frame, ctx) { Ok(v) => { let _ = v.0.focus(); self.view = Some(v); } Err(e) => self.err = e }
            }
            let r = ctx.screen_rect();
            if let Some((v, _)) = &self.view {
                // A minimized window reports no size: the game keeps the last one.
                if r != self.size && r.width() > 1.0 && r.height() > 1.0 {
                    self.size = r;
                    let k = ctx.pixels_per_point();
                    let _ = v.set_bounds(wry::Rect { position: wry::dpi::PhysicalPosition::new(0, 0).into(), size: wry::dpi::PhysicalSize::new((r.width() * k).round() as u32, (r.height() * k).round() as u32).into() });
                }
            }
            egui::CentralPanel::default().frame(egui::Frame::none().fill(egui::Color32::BLACK)).show(ctx, |ui| { if !self.err.is_empty() { ui.colored_label(egui::Color32::WHITE, &self.err); } });
        }
    }
    impl Game {
        fn open(&self, frame: &eframe::Frame, ctx: &egui::Context) -> Result<View, String> {
            let _ = std::fs::create_dir_all(&self.dir);
            let mut wc = Box::new(wry::WebContext::new(Some(self.dir.clone())));
            let origin = format!("{}/", self.url.split("/play/").next().unwrap_or_default());
            let (full, rp) = (self.full.clone(), ctx.clone());
            let b = wry::WebViewBuilder::new_with_web_context(&mut wc)
                .with_url(&self.url)
                .with_bounds(wry::Rect { position: wry::dpi::LogicalPosition::new(0, 0).into(), size: wry::dpi::LogicalSize::new(1280, 720).into() })
                .with_autoplay(true)
                // Fullscreen in the game: the page only fills its view, so the window has to follow.
                .with_initialization_script("document.addEventListener('fullscreenchange',function(){try{window.ipc.postMessage(document.fullscreenElement?'full':'window')}catch(e){}});")
                .with_ipc_handler(move |r| { *full.lock().unwrap() = Some(r.body() == "full"); rp.request_repaint(); })
                .with_navigation_handler(move |u| u.starts_with(&origin) || u.starts_with("blob:") || u == "about:blank")
                .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny);
            #[cfg(windows)]
            let b = {
                use wry::WebViewBuilderExtWindows;
                // wry's own defaults, plus: a minimized or covered game goes on at full speed, and WebRTC
                // can't go around the page's network rules.
                b.with_additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,CalculateNativeWinOcclusion --autoplay-policy=no-user-gesture-required --disable-background-timer-throttling --disable-renderer-backgrounding --disable-backgrounding-occluded-windows --force-webrtc-ip-handling-policy=disable_non_proxied_udp")
            };
            let v = b.build_as_child(frame).map_err(|e| format!("couldn't open the game window: {e}"))?;
            Ok((v, wc))
        }
    }
    let var = |k: &str| std::env::var_os(k).unwrap_or_default();
    let (url, title, dir) = (var("ANARCHIA_GAME_URL").to_string_lossy().into_owned(), var("ANARCHIA_GAME_TITLE").to_string_lossy().into_owned(), PathBuf::from(var("ANARCHIA_GAME_DIR")));
    if !url.starts_with("http://127.0.0.1:") || dir.as_os_str().is_empty() { return Ok(()); }
    let opts = eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]).with_title(title), ..Default::default() };
    eframe::run_native("anarchia-game", opts, Box::new(move |_| Box::new(Game { url, dir, view: None, err: String::new(), size: egui::Rect::NOTHING, full: Default::default() })))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_game_page_gets_in() {
        let r = |path: &str, rest: &str| request(&format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n{rest}\r\n"), 5000);
        assert_eq!(r("/play/wab", ""), Some(Request::Page("wab".into())));
        let ws = "Upgrade: websocket\r\nSec-WebSocket-Key: k\r\nOrigin: ";
        assert_eq!(r("/minecraft?target=wab:25565", &format!("{ws}http://127.0.0.1:5000\r\n")), Some(Request::Socket { token: "wab".into(), key: "k".into() }));
        assert_eq!(r("/minecraft?target=wab", &format!("{ws}https://evil.example\r\n")), None);
        assert_eq!(r("/minecraft?target=wab", "Upgrade: websocket\r\nSec-WebSocket-Key: k\r\n"), None);
        assert_eq!(request("GET /play/wab HTTP/1.1\r\nHost: evil.example:5000\r\n\r\n", 5000), None); // DNS rebinding
    }
    /// The whole thing for real: a host and a friend (in-process network), the real server, the real
    /// game. `LIVE` = a folder with server.jar, game.html, skin.png; ANARCHIA_EXE = a built anarchia.
    /// Writes both players' page addresses to LIVE/urls.txt and runs until LIVE/stop exists.
    #[test]
    #[ignore]
    fn live_world() {
        use reaper_node::{mem::MemNet, FriendState, NodeConfig};
        let live = PathBuf::from(std::env::var_os("LIVE").expect("LIVE"));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let net = MemNet::new();
        let start = |who: &str, onion: &str| {
            let dir = live.join(who);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (tr, incoming) = net.host(onion);
            let (n, mut ev) = Node::open(&dir, "passphrase1", who, tr, incoming, NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() }).unwrap();
            rt.spawn(async move { while ev.recv().await.is_some() {} });
            let w = World::new(&dir, n.clone(), reaper_node::backup::LateHttp::new(), rt.handle().clone(), Default::default());
            w.set_game(&live.join("game.html")).unwrap();
            w.set_skin(Some(&live.join("skin.png"))).unwrap();
            (n, w)
        };
        let wait = |what: &str, secs: u64, f: &dyn Fn() -> bool| { for _ in 0..secs * 10 { if f() { return; } std::thread::sleep(Duration::from_millis(100)); } panic!("timed out: {what}") };
        let (host, hw) = start("Tomoko", "a.onion");
        let (friend, fw) = start("Friendo", "b.onion");
        rt.block_on(async { friend.add_friend(&host.create_invite(None, 300).unwrap(), None).await.unwrap(); });
        wait("request", 60, &|| host.contacts().len() == 1);
        host.accept_friend(friend.my_id()).unwrap();
        wait("accepted", 60, &|| friend.contacts().iter().any(|c| c.request == FriendState::Accepted));
        std::fs::create_dir_all(hw.server_dir()).unwrap();
        std::fs::copy(live.join("server.jar"), hw.server_dir().join("server.jar")).unwrap();
        hw.set_cfg(|c| c.eula = true);
        hw.set_hosting(true);
        wait("server up", 180, &|| { if let Stage::Failed(e) = hw.stage() { panic!("{e}"); } hw.stage() == Stage::Running });
        wait("friend told", 30, &|| friend.friend_world_open(host.my_id()));
        let urls = rt.block_on(async { format!("{}\n{}\n", hw.visit(None).await.unwrap(), fw.visit(Some(host.my_id())).await.unwrap()) });
        std::fs::write(live.join("urls.txt"), urls).unwrap();
        if std::env::var_os("LIVE_WINDOWS").is_some() { rt.block_on(async { hw.play(None, "host-game".into()).await.unwrap(); fw.play(Some(host.my_id()), "friend-game".into()).await.unwrap(); }); }
        while !live.join("stop").exists() { std::fs::write(live.join("log.txt"), hw.log_tail().join("\n")).unwrap(); std::thread::sleep(Duration::from_millis(500)); }
        hw.stop();
        wait("server saved and stopped", 90, &|| hw.stage() == Stage::Off);
        std::fs::write(live.join("log.txt"), hw.log_tail().join("\n")).unwrap();
    }
    #[test]
    fn the_server_stays_private_and_keeps_my_settings() {
        let p = server_properties("difficulty=hard\nserver-ip=0.0.0.0\nonline-mode=true\nview-distance=12\n", 4242);
        assert!(p.contains("difficulty=hard") && p.contains("view-distance=12") && p.contains("server-ip=127.0.0.1\n") && p.contains("server-port=4242\n") && p.contains("online-mode=false\n"));
        assert!(!p.contains("0.0.0.0") && !p.contains("online-mode=true"));
        assert_eq!(server_properties(&p, 4242), p);
    }
    #[test]
    fn skins_are_checked() {
        let png = |w, h| { let mut o = std::io::Cursor::new(vec![]); image::RgbaImage::new(w, h).write_to(&mut o, image::ImageFormat::Png).unwrap(); o.into_inner() };
        assert!(read_skin(&png(64, 64)).is_ok() && read_skin(&png(64, 32)).is_ok());
        assert!(read_skin(&png(128, 128)).is_err() && read_skin(b"nope").is_err());
    }
}
