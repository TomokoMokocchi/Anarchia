//! Minecraft (Eaglercraft) worlds: my always-on world server, the local page + bridge the game runs
//! from, and the game's window. Desktop only. Design notes: tools/eaglercraft/README.md.
//!
//! - The server is the official one from Mojang, on 127.0.0.1 only, in a process of its own that
//!   outlives the game window, and Anarchia's window too (it goes to the tray): the world closes when
//!   Anarchia really exits. Friends reach it through `reaper_node::world`.
//! - The game is an HTML file the user picks. It's served from 127.0.0.1 with the player's name and
//!   skin put in, and told to join through a WebSocket on the same address, which is the bridge.
use base64::Engine;
use crate::i18n::{tr, trf};
use reaper_core::identity::PublicId;
use reaper_node::backup::{Http, HttpRequest};
use reaper_node::world::good_version;
use reaper_node::Node;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Mojang's list of every Minecraft version.
const LIST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
/// Where everything else may come from.
const META_HOST: &str = "https://piston-meta.mojang.com/";
const JAR_HOST: &str = "https://piston-data.mojang.com/";
/// Versions before this one connect in another way (older Eaglercraft needs a server of its own).
const FIRST: &str = "26.1";
pub const EULA_URL: &str = "https://aka.ms/MinecraftEULA";
pub fn java_url(min: u32) -> String { format!("https://adoptium.net/temurin/releases/?version={min}") }
/// Lines of the server's output kept for the console.
const LOG_LINES: usize = 1000;

/// One version in Mojang's list.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Version { pub id: String, url: String, sha1: String }
/// Its server.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
struct ServerFile { url: String, sha1: String, size: usize, java: u32 }
/// An Eaglercraft file found on this computer.
#[derive(Clone, Debug, PartialEq)]
pub struct Found { pub path: PathBuf, pub version: String }

/// This device's settings (not synced: the world lives on this device).
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Cfg {
    /// Host my world whenever Anarchia is open.
    pub host: bool,
    /// The user accepted Mojang's EULA in Settings.
    pub eula: bool,
    /// The Minecraft version I host (None = the newest one I have the game for).
    pub version: Option<String>,
    /// Java picked by hand.
    pub java: Option<PathBuf>,
    pub slim: bool,
    /// The game's own settings belong to its address, so the port stays the same.
    pub port: u16,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Stage { #[default] Off, Downloading(u8), Starting, Running, Stopping, /// The Java version it takes.
    NoJava(u32), Failed(String) }

#[derive(Default)]
struct Host { stage: Stage, stdin: Option<ChildStdin>, want: bool, running: bool, log: VecDeque<String> }

/// One click on "Join world": whose world (None = mine) and my name there.
struct Visit { peer: Option<PublicId>, name: String, version: String }

pub struct World {
    dir: PathBuf,
    cfg: Mutex<Cfg>,
    host: Mutex<Host>,
    visits: Mutex<HashMap<String, Visit>>,
    games: Mutex<Vec<std::process::Child>>,
    /// Mojang's list, newest first, and how asking for it went.
    versions: Mutex<Vec<Version>>,
    versions_err: Mutex<String>,
    versions_busy: AtomicBool,
    busy: AtomicBool,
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
        let w = Arc::new(World { dir, cfg: Mutex::new(cfg.clone()), host: Default::default(), visits: Default::default(), games: Default::default(), versions: Default::default(), versions_err: Default::default(), busy: Default::default(), versions_busy: Default::default(), port: Default::default(), rt, node, http, ctx });
        if let Some(v) = std::fs::read(w.dir.join("versions.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()) { *w.versions.lock().unwrap() = v; }
        // On a thread of its own: copying a game (a web page of 70 MB) can take long, as virus scanners read it.
        let me = w.clone();
        w.busy.store(true, SeqCst);
        std::thread::spawn(move || { me.migrate(); me.busy.store(false, SeqCst); if cfg.host && cfg.eula { me.start(); } me.ctx.request_repaint(); });
        w
    }
    fn migrate(&self) {
        let w = self;
        // The first builds with worlds kept one game file and one world, both 26.2 unless the file says otherwise.
        let old = w.dir.join("game.html");
        if old.is_file() && w.set_game(&old).is_ok() { let _ = std::fs::remove_file(&old); }
        if w.dir.join("server").is_dir() && !w.server_dir_of("26.2").exists() { let _ = std::fs::rename(w.dir.join("server"), w.server_dir_of("26.2")); }
    }
    /// A game file is being copied.
    pub fn busy(&self) -> bool { self.busy.load(SeqCst) }
    /// `set_game` in the background; what went wrong ends up in `flash`.
    pub fn add_game(self: &Arc<Self>, p: PathBuf, flash: Arc<Mutex<String>>) {
        if self.busy.swap(true, SeqCst) { return; }
        let me = self.clone();
        std::thread::spawn(move || {
            *flash.lock().unwrap() = match me.set_game(&p) { Ok(v) => crate::i18n::trf("Eaglercraft {version} is ready.", &[("version", &v)]), Err(e) => e };
            me.busy.store(false, SeqCst);
            me.ctx.request_repaint();
        });
    }
    pub fn cfg(&self) -> Cfg { self.cfg.lock().unwrap().clone() }
    pub fn set_cfg(&self, f: impl FnOnce(&mut Cfg)) {
        let c = { let mut c = self.cfg.lock().unwrap(); f(&mut c); c.clone() };
        let _ = std::fs::create_dir_all(&self.dir);
        if let Err(e) = std::fs::write(self.dir.join("world.json"), serde_json::to_vec_pretty(&c).unwrap_or_default()) { tracing::warn!("world settings: {e}"); }
    }
    pub fn stage(&self) -> Stage { self.host.lock().unwrap().stage.clone() }
    pub fn log_tail(&self) -> Vec<String> { self.host.lock().unwrap().log.iter().cloned().collect() }
    /// Every version has a world of its own: a world opened by a newer one can't go back.
    fn server_dir_of(&self, version: &str) -> PathBuf { self.dir.join(format!("server-{version}")) }
    pub fn server_dir(&self) -> PathBuf { self.server_dir_of(&self.version()) }

    // ---------------- which Minecraft version ----------------
    /// The version I host.
    pub fn version(&self) -> String { self.cfg().version.filter(|v| good_version(v)).or_else(|| self.game_versions().into_iter().next()).unwrap_or_else(|| "26.2".into()) }
    /// The versions there are, newest first (empty until `load_versions` got them once).
    pub fn versions(&self) -> Vec<Version> { self.versions.lock().unwrap().clone() }
    /// (being asked for right now, what went wrong last time)
    pub fn versions_state(&self) -> (bool, String) { (self.versions_busy.load(SeqCst), self.versions_err.lock().unwrap().clone()) }
    /// Ask Mojang for its list, over Tor.
    pub fn load_versions(self: &Arc<Self>) {
        if self.versions_busy.swap(true, SeqCst) { return; }
        let me = self.clone();
        self.rt.spawn(async move {
            let r = async { version_list(&me.get(LIST_URL, 8 << 20).await?) }.await;
            match r {
                Ok(v) => {
                    let _ = std::fs::create_dir_all(&me.dir).and_then(|_| std::fs::write(me.dir.join("versions.json"), serde_json::to_vec(&v).unwrap_or_default()));
                    *me.versions.lock().unwrap() = v;
                    me.versions_err.lock().unwrap().clear();
                }
                Err(e) => *me.versions_err.lock().unwrap() = e,
            }
            me.versions_busy.store(false, SeqCst);
            me.ctx.request_repaint();
        });
    }
    async fn get(&self, url: &str, max: usize) -> Result<Vec<u8>, String> {
        let req = HttpRequest { method: "GET".into(), url: url.into(), headers: vec![], body: vec![] };
        match self.http.send(req, max).await { Ok(r) if r.status == 200 => Ok(r.body), Ok(r) => Err(format!("Mojang's server answered {}", r.status)), Err(e) => Err(e.to_string()) }
    }
    /// Where the server of `version` is (asked once, then kept next to it).
    fn server_file(self: &Arc<Self>, dir: &Path, version: &str) -> Result<ServerFile, String> {
        let kept = dir.join("server-file.json");
        if let Some(f) = std::fs::read(&kept).ok().and_then(|b| serde_json::from_slice::<ServerFile>(&b).ok()) { if f.ok() { return Ok(f); } }
        let find = || self.versions().into_iter().find(|v| v.id == version);
        let v = match find() {
            Some(v) => v,
            None => { let l = version_list(&self.rt.block_on(self.get(LIST_URL, 8 << 20))?)?; *self.versions.lock().unwrap() = l; find().ok_or("Mojang has no such version")? }
        };
        if !v.url.starts_with(META_HOST) { return Err("Mojang's version list looks wrong".into()); }
        // (The checksum can be out of date in a kept list: then ask for the list again, once.)
        let b = self.rt.block_on(self.get(&v.url, 4 << 20))?;
        if sha1_hex(&b) != v.sha1 { self.load_versions(); return Err("Mojang's version details changed; try again".into()); }
        let f = server_file(&b).ok_or("that version has no server")?;
        std::fs::write(&kept, serde_json::to_vec(&f).unwrap_or_default()).map_err(|e| e.to_string())?;
        Ok(f)
    }

    // ---------------- the console ----------------
    /// Type a command into the server's console. Only the host has this; friends never reach it.
    pub fn command(self: &Arc<Self>, line: &str) {
        let line: String = line.trim().trim_start_matches('/').chars().filter(|c| !c.is_control()).take(1000).collect();
        if line.is_empty() { return; }
        // Stopping the server means hosting is off: it would only be started again otherwise.
        if line.eq_ignore_ascii_case("stop") { self.say(format!("> {line}")); self.set_hosting(false); return; }
        let sent = { let mut h = self.host.lock().unwrap(); h.stdin.as_mut().map_or(false, |i| writeln!(i, "{line}").and_then(|_| i.flush()).is_ok()) };
        self.say(if sent { format!("> {line}") } else { "(the server isn't running)".into() });
    }
    fn say(&self, line: String) { let mut h = self.host.lock().unwrap(); if h.log.len() >= LOG_LINES { h.log.pop_front(); } h.log.push_back(line); }

    // ---------------- the game file and the skin ----------------
    /// One file per Minecraft version: a world can only be played with its own.
    fn game_path(&self, version: &str) -> PathBuf { self.dir.join("games").join(format!("{version}.html")) }
    pub fn has_game(&self, version: &str) -> bool { good_version(version) && self.game_path(version).is_file() }
    /// The versions I have the game for, newest first.
    pub fn game_versions(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join("games")).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".html").map(String::from)).filter(|v| good_version(v)).collect();
        v.sort_by_key(|v| std::cmp::Reverse(order(v)));
        v
    }
    /// Keep a copy of the Eaglercraft file the user picked. Returns its version.
    pub fn set_game(&self, p: &Path) -> Result<String, String> {
        if std::fs::metadata(p).map_err(|e| e.to_string())?.len() > MAX_GAME { return Err(tr("That file is too big for an Eaglercraft game.").into()); }
        // (Straight out of the zip it was downloaded in, too.)
        let (v, b) = if crate::unzip::is_zip(p) { crate::unzip::find_page(p, 1 << 20, MAX_GAME, |b| game_version(&b).map(|v| (v, b)))? }
            else { let b = std::fs::read(p).map_err(|e| e.to_string())?; game_version(&b).map(|v| (v, b)) }
            .ok_or(tr("That isn't an Eaglercraft game file (one .html with the whole game, or a .zip with it)."))?;
        if order(&v) < order(FIRST) { return Err(trf("That is Eaglercraft {version}. Worlds need {first} or newer.", &[("version", &v), ("first", FIRST)])); }
        let to = self.game_path(&v);
        // (Complete or not at all.)
        let tmp = to.with_extension("part");
        std::fs::create_dir_all(to.parent().unwrap()).and_then(|_| std::fs::write(&tmp, b)).and_then(|_| std::fs::rename(&tmp, to)).map_err(|e| e.to_string())?;
        Ok(v)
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
            if !self.wanted() || matches!(last, Stage::NoJava(_)) { break; }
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
    fn run_once(self: &Arc<Self>) -> Result<(), Stage> {
        let fail = |e: String| Stage::Failed(e);
        let version = self.version();
        let dir = self.server_dir_of(&version);
        std::fs::create_dir_all(&dir).map_err(|e| fail(e.to_string()))?;
        let file = {
            // (Tor may still be starting.)
            let mut n = 0;
            loop {
                match self.server_file(&dir, &version) {
                    Ok(f) => break f,
                    Err(e) => { n += 1; if n >= 5 { return Err(fail(format!("couldn't ask Mojang about Minecraft {version}: {e}"))); } }
                }
                for _ in 0..6 { if !self.wanted() { return Ok(()); } std::thread::sleep(Duration::from_millis(500)); }
            }
        };
        let java = find_java(self.cfg().java.as_deref(), file.java).ok_or(Stage::NoJava(file.java))?;
        self.fetch_jar(&dir, &file).map_err(fail)?;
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
                if h.log.len() >= LOG_LINES { h.log.pop_front(); }
                h.log.push_back(line);
                let up = ready && h.want;
                if up {
                    h.stage = Stage::Running;
                    // It's my world: I run it.
                    if let Some(i) = h.stdin.as_mut() { let _ = writeln!(i, "op {name}"); let _ = i.flush(); }
                }
                up
            };
            if up { self.node.set_world(Some((port, &version))); }
            self.ctx.request_repaint();
        }
        let _ = child.wait();
        Ok(())
    }
    /// The official server, over Tor, in pieces (a Tor circuit may not last for all of it), checked
    /// against Mojang's checksum every time.
    fn fetch_jar(&self, dir: &Path, file: &ServerFile) -> Result<(), String> {
        let jar = dir.join("server.jar");
        if std::fs::read(&jar).map_or(false, |b| sha1_hex(&b) == file.sha1) { return Ok(()); }
        const PIECE: usize = 4 * 1024 * 1024;
        let part = dir.join("server.jar.part");
        let mut got = std::fs::read(&part).unwrap_or_default();
        if got.len() > file.size { got.clear(); }
        let mut fails = 0;
        while got.len() < file.size {
            if !self.wanted() { return Ok(()); }
            self.set_stage(Stage::Downloading((got.len() * 100 / file.size) as u8));
            let to = (got.len() + PIECE).min(file.size);
            let req = HttpRequest { method: "GET".into(), url: file.url.clone(), headers: vec![("Range".into(), format!("bytes={}-{}", got.len(), to - 1))], body: vec![] };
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
        if sha1_hex(&got) != file.sha1 { return Err("the downloaded Minecraft server is damaged; try again".into()); }
        std::fs::write(&jar, &got).map_err(|e| e.to_string())
    }

    // ---------------- playing ----------------
    /// Open the game in a friend's world (`None` = my own), as me.
    pub async fn play(self: &Arc<Self>, peer: Option<PublicId>) -> Result<(), String> {
        let (url, version) = self.visit(peer).await?;
        let title = format!("Minecraft {version}");
        let mut c = Command::new(this_exe().map_err(|e| e.to_string())?);
        // By environment, not arguments: other programs can list those.
        c.arg("--game-window").env("ANARCHIA_GAME_URL", url).env("ANARCHIA_GAME_TITLE", title).env("ANARCHIA_GAME_DIR", self.dir.join("web")).env("ANARCHIA_GAME_BACK", crate::i18n::tr("Back to Anarchia"));
        // In VMs Anarchia's own web views draw without GL (videos need that); the game can't.
        c.env_remove("WEBKIT_DISABLE_COMPOSITING_MODE");
        let game = c.spawn().map_err(|e| e.to_string())?;
        let mut g = self.games.lock().unwrap();
        g.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        g.push(game);
        Ok(())
    }
    /// The address of a game page that joins that world.
    async fn visit(self: &Arc<Self>, peer: Option<PublicId>) -> Result<(String, String), String> {
        let (name, version) = match peer {
            // Ask first, so a closed world is said here and not by the game half a minute later.
            Some(p) => { let (_, n, v) = self.node.join_world(p).await.map_err(|e| e.to_string())?; (n, v) }
            None => { self.node.open_my_world().await.map_err(|e| e.to_string())?; (self.node.my_world_name(), self.version()) }
        };
        if !self.has_game(&version) { return Err(format!("that world is Minecraft {version}: add the Eaglercraft {version} file in Settings > Minecraft world")); }
        let port = self.serve().await?;
        let token = format!("w{}", hex(&rand16()));
        self.visits.lock().unwrap().insert(token.clone(), Visit { peer, name, version: version.clone() });
        Ok((format!("http://127.0.0.1:{port}/play/{token}"), version))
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
                let Some((name, version)) = self.visits.lock().unwrap().get(&token).map(|v| (v.name.clone(), v.version.clone())) else { return not_found(&mut s).await };
                let Ok(page) = tokio::fs::read(self.game_path(&version)).await else { return not_found(&mut s).await };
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
        let cfg = serde_json::json!({ "name": name, "join": token, "relay": format!("ws://127.0.0.1:{port}"), "skin": skin, "slim": self.cfg().slim, "soft": software_gl(), "light": light_settings() }).to_string().replace('<', "\\u003c");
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

const MAX_GAME: u64 = 400 << 20;
/// Which Eaglercraft is this file? (None = it isn't one.)
fn game_version(b: &[u8]) -> Option<String> {
    head_end(b)?;
    memchr::memmem::find(b, b"eaglercraftXOpts")?;
    let t = b"<title>Eaglercraft ";
    let at = memchr::memmem::find(b, t)? + t.len();
    let v: String = b[at..].iter().take(24).map(|c| *c as char).take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect();
    good_version(&v).then_some(v)
}
/// Eaglercraft files in the folders where downloads end up (slow: not on the screen's thread).
pub fn find_games(dirs: &[PathBuf]) -> Vec<Found> {
    let mut o: Vec<Found> = vec![];
    for d in dirs {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten().take(5000) {
            let path = e.path();
            let html = path.extension().and_then(|x| x.to_str()).map_or(false, |x| x.eq_ignore_ascii_case("html") || x.eq_ignore_ascii_case("htm"));
            let zip = crate::unzip::is_zip(&path);
            if !(html || zip) || !e.metadata().map_or(false, |m| m.is_file() && (5 << 20..MAX_GAME).contains(&m.len())) || o.iter().any(|f| f.path == path) { continue; }
            let version = if zip { crate::unzip::find_page(&path, 5 << 20, MAX_GAME, |b| game_version(&b)).ok().flatten() } else { std::fs::read(&path).ok().and_then(|b| game_version(&b)) };
            if let Some(version) = version { if order(&version) >= order(FIRST) { o.push(Found { path, version }); } }
        }
    }
    o.sort_by_key(|f| std::cmp::Reverse(order(&f.version)));
    o
}
/// "26.10" comes after "26.9".
fn order(v: &str) -> Vec<u32> { v.split(['.', '-']).map(|p| p.parse().unwrap_or(0)).collect() }
/// The full releases a world can run, from Mojang's list (which is newest first).
fn version_list(b: &[u8]) -> Result<Vec<Version>, String> {
    #[derive(Deserialize)] struct V { id: String, #[serde(rename = "type")] kind: String, url: String, sha1: String }
    #[derive(Deserialize)] struct L { versions: Vec<V> }
    let l: L = serde_json::from_slice(b).map_err(|_| "Mojang's version list can't be read")?;
    Ok(l.versions.into_iter().filter(|v| v.kind == "release" && good_version(&v.id) && order(&v.id) >= order(FIRST)).map(|v| Version { id: v.id, url: v.url, sha1: v.sha1 }).collect())
}
impl ServerFile { fn ok(&self) -> bool { self.url.starts_with(JAR_HOST) && self.sha1.len() == 40 && (1..300 << 20).contains(&self.size) } }
fn server_file(b: &[u8]) -> Option<ServerFile> {
    let j: serde_json::Value = serde_json::from_slice(b).ok()?;
    let s = &j["downloads"]["server"];
    let f = ServerFile { url: s["url"].as_str()?.into(), sha1: s["sha1"].as_str()?.into(), size: s["size"].as_u64()? as usize, java: j["javaVersion"]["majorVersion"].as_u64().unwrap_or(25) as u32 };
    f.ok().then_some(f)
}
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
fn java_in(home: &Path, min: u32) -> Option<PathBuf> {
    let rel = std::fs::read_to_string(home.join("release")).ok()?;
    let v = rel.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?.trim_matches('"').split(['.', '-', '+']).next()?.parse::<u32>().ok()?;
    let exe = home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });
    (v >= min && exe.is_file()).then_some(exe)
}
fn home_of(exe: &Path) -> Option<PathBuf> { Some(std::fs::canonicalize(exe).ok()?.parent()?.parent()?.to_path_buf()) }
fn find_java(picked: Option<&Path>, min: u32) -> Option<PathBuf> {
    let java_in = |h: &Path| java_in(h, min);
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
pub fn good_java(exe: &Path, min: u32) -> bool { home_of(exe).and_then(|h| java_in(&h, min)).is_some() }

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

/// No graphics card to draw with (most VMs): the game then draws fewer pixels.
fn software_gl() -> bool {
    cfg!(target_os = "linux") && (std::env::var_os("LIBGL_ALWAYS_SOFTWARE").map_or(false, |v| !v.is_empty() && v != "0")
        || !std::fs::read_dir("/dev/dri").map_or(false, |d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("renderD"))))
}

/// The game's settings on a computer without a graphics card, the first time it runs there (as the
/// game stores them: gzip, base64). What isn't named keeps the game's default.
fn light_settings() -> String {
    const LIGHT: &str = "version:4903\nrenderDistance:2\nsimulationDistance:2\nentityDistanceScaling:0.5\nmipmapLevels:0\ngraphicsPreset:\"fast\"\nrenderClouds:\"false\"\nweatherRadius:3\nparticles:2\nao:false\nbiomeBlendRadius:0\nentityShadows:false\nvignette:false\nbobView:false\nmenuBackgroundBlurriness:0\npanoramaScrollSpeed:0.0\nchunkSectionFadeInTime:0.0\n";
    let mut z = flate2::write::GzEncoder::new(vec![], Default::default());
    let _ = std::io::Write::write_all(&mut z, LIGHT.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(z.finish().unwrap_or_default())
}

/// WebKit's library saves and loads the processor's vector registers with AVX instructions in two
/// places without asking whether the processor has them. Rewrites those into the older instructions
/// that do the same in as many bytes. Only whole blocks (4 or more in a row) are touched: anything
/// shorter is ordinary data or code that does ask. Returns how many were rewritten.
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
fn rewrite_avx(lib: &mut [u8]) -> usize {
    // vmovaps/vmovups between memory at rsp/rbp + something and an xmm register: its length.
    fn one(b: &[u8]) -> Option<usize> {
        if b.len() < 5 || b[0] != 0xc5 || !matches!(b[1], 0xf8 | 0x78) || !matches!(b[2], 0x10 | 0x11 | 0x28 | 0x29) { return None; }
        let (how, what) = (b[3] >> 6, b[3] & 7);
        let len = match (how, what) {
            (0..=2, 4) if b[4] == 0x24 => [5, 6, 9][how as usize],
            (1, 5) => 5,
            (2, 5) => 8,
            _ => return None,
        };
        (b.len() >= len).then_some(len)
    }
    let (mut at, mut total) = (0, 0);
    while at + 5 <= lib.len() {
        if lib[at] != 0xc5 { at += 1; continue; }
        let (mut end, mut starts) = (at, vec![]);
        while let Some(n) = one(&lib[end..]) { starts.push(end); end += n; }
        if starts.len() < 4 { at += 1; continue; }
        for s in &starts {
            lib[*s] = if lib[*s + 1] == 0xf8 { 0x40 } else { 0x44 };
            lib[*s + 1] = 0x0f;
        }
        total += starts.len();
        at = end;
    }
    total
}

/// Starts this program again with a copy of WebKit's script library that runs without AVX. Only
/// returns if that can't be done.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn restart_without_avx() {
    const NAME: &str = "libjavascriptcoregtk-4.1.so.0";
    const DONE: &str = "ANARCHIA_NO_AVX";
    if std::env::var_os(DONE).is_some() { std::env::set_var("JSC_useBBQJIT", "1"); return; }
    let Some(data) = std::env::var_os("ANARCHIA_GAME_DIR").map(PathBuf::from) else { return };
    let go = || -> Option<std::io::Error> {
        use std::os::unix::{fs::MetadataExt, process::CommandExt};
        let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
        let lib = maps.lines().filter_map(|l| l.find('/').map(|i| &l[i..])).find(|p| p.contains("/libjavascriptcoregtk-4.1.so"))?;
        let m = std::fs::metadata(lib).ok()?;
        let dir = data.join(format!("no-avx-{}-{}", m.len(), m.mtime()));
        if !dir.join(NAME).exists() {
            let mut b = std::fs::read(lib).ok()?;
            let n = rewrite_avx(&mut b);
            tracing::info!("game: {n} AVX instructions rewritten");
            if n == 0 { return None; }
            // Copies for older versions of the library.
            for old in std::fs::read_dir(&data).into_iter().flatten().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("no-avx-")) { let _ = std::fs::remove_dir_all(old.path()); }
            std::fs::create_dir_all(&dir).ok()?;
            let part = dir.join(format!("part-{}", std::process::id()));
            std::fs::write(&part, b).ok()?;
            std::fs::rename(&part, dir.join(NAME)).ok()?;
        }
        let mut path = dir.into_os_string();
        if let Some(p) = std::env::var_os("LD_LIBRARY_PATH").filter(|p| !p.is_empty()) { path.push(":"); path.push(p); }
        Some(std::process::Command::new(std::env::current_exe().ok()?).args(std::env::args_os().skip(1)).env("LD_LIBRARY_PATH", path).env(DONE, "1").exec())
    };
    if let Some(e) = go() { tracing::warn!("game: {e}"); }
}

/// This machine's memory, where that's easy to tell (Linux: VMs and the live USB).
pub fn memory_gb() -> Option<f64> {
    let t = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: f64 = t.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0 / 1024.0)
}

/// The game window's icon: a cube of grass and earth, drawn here (no artwork of the game's).
const ICON: usize = 128;
fn block_icon() -> Vec<u8> {
    const N: usize = 8;
    const GRASS: [[f32; 3]; 4] = [[106.0, 168.0, 62.0], [94.0, 154.0, 54.0], [120.0, 184.0, 74.0], [84.0, 140.0, 48.0]];
    const EARTH: [[f32; 3]; 4] = [[134.0, 96.0, 67.0], [121.0, 85.0, 58.0], [148.0, 108.0, 77.0], [108.0, 76.0, 52.0]];
    let dice = |face: usize, x: usize, y: usize| { let mut h = (face * 977 + x * 131 + y * 31 + 7) as u32; for _ in 0..3 { h = (h ^ (h >> 7)).wrapping_mul(0x9E37_79B1); } (h >> 13) as usize };
    let mut out = vec![0u8; ICON * ICON * 4];
    let (half, slope, tall, top) = (0.45f32, 0.225f32, 0.47f32, 0.04f32);
    for py in 0..ICON { for px in 0..ICON {
        let mut sum = [0f32; 4];
        for s in 0..9 {
            let x = (px as f32 + (s % 3) as f32 / 3.0 + 0.17) / ICON as f32 - 0.5;
            let y = (py as f32 + (s / 3) as f32 / 3.0 + 0.17) / ICON as f32 - top;
            // Where on the top, left or right face this is (0..1 both ways).
            let (a, b) = (x / half, (y / slope).max(0.0));
            let (u, v) = ((a + b) / 2.0, (b - a) / 2.0);
            let hit = if y >= 0.0 && (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) { Some((0, u, v, 1.08)) }
                else if (-1.0..0.0).contains(&a) { Some((1, a + 1.0, (y - slope * (a + 2.0)) / tall, 0.84)) }
                else if (0.0..1.0).contains(&a) { Some((2, a, (y - slope * (2.0 - a)) / tall, 0.62)) } else { None };
            let Some((face, u, v, light)) = hit.filter(|h| (0.0..1.0).contains(&h.2)) else { continue };
            let (u, v) = ((u * N as f32) as usize, (v * N as f32) as usize);
            let grass = face == 0 || v < 1 + dice(face, u, 99) % 3;
            let c = if grass { GRASS } else { EARTH }[dice(face, u, v) % 4];
            for i in 0..3 { sum[i] += (c[i] * light).min(255.0); }
            sum[3] += 1.0;
        }
        if sum[3] > 0.0 { let o = (py * ICON + px) * 4; for i in 0..3 { out[o + i] = (sum[i] / sum[3]) as u8; } out[o + 3] = (sum[3] * 255.0 / 9.0) as u8; }
    } }
    out
}

/// `--game-window` on Linux: a plain GTK window. It draws nothing itself (VMs need every bit of
/// processor for the game), and works on X11 and Wayland.
#[cfg(target_os = "linux")]
pub fn game_window() -> eframe::Result<()> {
    use gtk::prelude::*;
    use wry::WebViewBuilderExtUnix;
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let (url, dir) = (var("ANARCHIA_GAME_URL"), PathBuf::from(var("ANARCHIA_GAME_DIR")));
    if !url.starts_with("http://127.0.0.1:") || dir.as_os_str().is_empty() { return Ok(()); }
    let _ = std::fs::create_dir_all(&dir);
    let win = gtk::Window::new(gtk::WindowType::Toplevel);
    win.set_title(&var("ANARCHIA_GAME_TITLE"));
    win.set_default_size(1280, 720);
    win.set_icon(Some(&gtk::gdk_pixbuf::Pixbuf::from_bytes(&gtk::glib::Bytes::from_owned(block_icon()), gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, ICON as i32, ICON as i32, ICON as i32 * 4)));
    win.connect_delete_event(|_, _| { gtk::main_quit(); gtk::glib::Propagation::Proceed });
    let all = gtk::Box::new(gtk::Orientation::Vertical, 0);
    // The VM and the live USB have no title bars: a way out of the game.
    if std::env::var_os("ANARCHIA_KIOSK").map_or(false, |v| !v.is_empty()) {
        let back = gtk::Button::with_label(&format!("◀ {}", var("ANARCHIA_GAME_BACK")));
        back.set_can_focus(false);
        back.set_halign(gtk::Align::Start);
        back.connect_clicked(|_| gtk::main_quit());
        all.pack_start(&back, false, false, 0);
        win.maximize();
    }
    win.add(&all);
    let mut wc = wry::WebContext::new(Some(dir));
    let origin = format!("{}/", url.split("/play/").next().unwrap_or_default());
    let view = wry::WebViewBuilder::new_with_web_context(&mut wc)
        .with_url(&url)
        .with_autoplay(true)
        .with_navigation_handler(move |u| u.starts_with(&origin) || u.starts_with("blob:") || u == "about:blank")
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .build_gtk(&all);
    let _view = match view {
        Ok(v) => {
            // For finding out what goes wrong in there: the page's console on our output.
            if std::env::var_os("ANARCHIA_GAME_DEBUG").is_some() {
                use webkit2gtk::{SettingsExt, WebViewExt};
                use wry::WebViewExtUnix;
                if let Some(s) = WebViewExt::settings(&v.webview()) { s.set_enable_write_console_messages_to_stdout(true); }
            }
            // On X11, WebKit turns its view into a window of its own when the game captures the mouse.
            // GTK paints into that one too, but leaves the pixels waiting in cairo: without this flush
            // the picture freezes for as long as the mouse is captured.
            {
                use gtk::gdk::prelude::GdkContextExt;
                use wry::WebViewExtUnix;
                v.webview().connect_realize(|w| {
                    let (Some(clock), w) = (w.frame_clock(), w.clone()) else { return };
                    clock.connect_after_paint(move |_| if let Some(g) = w.window().filter(|g| g.has_native()) { gtk::cairo::Context::create_from_window(&g).target().flush(); });
                });
            }
            let _ = v.focus();
            Some(v)
        }
        Err(e) => { all.pack_start(&gtk::Label::new(Some(&format!("couldn't open the game: {e}"))), true, true, 0); None }
    };
    win.show_all();
    gtk::main();
    Ok(())
}

/// `--game-window`: the game, in a process of its own (it keeps running whatever Anarchia's window does).
#[cfg(not(target_os = "linux"))]
pub fn game_window() -> eframe::Result<()> {
    use eframe::egui;
    type View = (wry::WebView, Box<wry::WebContext>);
    struct Game { url: String, dir: PathBuf, view: Option<View>, err: String, size: egui::Rect, full: Arc<Mutex<Option<bool>>> }
    impl eframe::App for Game {
        fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
            ctx.request_repaint_after(Duration::from_millis(200));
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
                // (VMs without a graphics card draw in software, which Chromium only does when told to; the
                // page is our own copy of the game, so that's fine here.)
                // wry's own defaults, plus: a minimized or covered game goes on at full speed, and WebRTC
                // can't go around the page's network rules.
                b.with_additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,CalculateNativeWinOcclusion --autoplay-policy=no-user-gesture-required --ignore-gpu-blocklist --enable-unsafe-swiftshader --disable-background-timer-throttling --disable-renderer-backgrounding --disable-backgrounding-occluded-windows --force-webrtc-ip-handling-policy=disable_non_proxied_udp")
            };
            let v = b.build_as_child(frame).map_err(|e| format!("couldn't open the game window: {e}{}", if cfg!(windows) { "\n\nThe game needs Microsoft's WebView2 Runtime (Evergreen), which this computer may not have:\nhttps://developer.microsoft.com/microsoft-edge/webview2/" } else { "" }))?;
            Ok((v, wc))
        }
    }
    let var = |k: &str| std::env::var_os(k).unwrap_or_default();
    let (url, title, dir) = (var("ANARCHIA_GAME_URL").to_string_lossy().into_owned(), var("ANARCHIA_GAME_TITLE").to_string_lossy().into_owned(), PathBuf::from(var("ANARCHIA_GAME_DIR")));
    if !url.starts_with("http://127.0.0.1:") || dir.as_os_str().is_empty() { return Ok(()); }
    let opts = eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 720.0]).with_title(title).with_icon(egui::IconData { rgba: block_icon(), width: ICON as u32, height: ICON as u32 }), ..Default::default() };
    // Its own button in the taskbar, not grouped under Anarchia's.
    #[cfg(windows)]
    unsafe {
        #[link(name = "shell32")]
        extern "system" { fn SetCurrentProcessExplicitAppUserModelID(id: *const u16) -> i32; }
        let id: Vec<u16> = "Anarchia.GameWindow\0".encode_utf16().collect();
        SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }
    eframe::run_native("anarchia-game", opts, Box::new(move |_| Box::new(Game { url, dir, view: None, err: String::new(), size: egui::Rect::NOTHING, full: Default::default() })))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_icon_is_a_cube() {
        let i = block_icon();
        let at = |x: usize, y: usize| { let o = (y * ICON + x) * 4; [i[o], i[o + 1], i[o + 2], i[o + 3]] };
        assert_eq!(at(2, 2)[3], 0);
        assert!(at(64, 34)[1] > at(64, 34)[0]); // grass on top
        assert!(at(40, 100)[0] > at(40, 100)[1]); // earth below
        if let Some(p) = std::env::var_os("ICON_OUT") { image::RgbaImage::from_raw(ICON as u32, ICON as u32, i).unwrap().save(p).unwrap(); }
    }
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
            let v = w.set_game(&live.join("game.html")).unwrap();
            assert_eq!(w.version(), v);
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
        let jar = std::fs::read(live.join("server.jar")).unwrap();
        std::fs::write(hw.server_dir().join("server-file.json"), serde_json::to_vec(&ServerFile { url: format!("{JAR_HOST}x"), sha1: sha1_hex(&jar), size: jar.len(), java: 25 }).unwrap()).unwrap();
        std::fs::write(hw.server_dir().join("server.jar"), jar).unwrap();
        hw.set_cfg(|c| c.eula = true);
        hw.set_hosting(true);
        wait("server up", 180, &|| { if let Stage::Failed(e) = hw.stage() { panic!("{e}"); } hw.stage() == Stage::Running });
        wait("friend told", 30, &|| friend.friend_world_open(host.my_id()));
        let urls = rt.block_on(async { format!("{}\n{}\n", hw.visit(None).await.unwrap().0, fw.visit(Some(host.my_id())).await.unwrap().0) });
        std::fs::write(live.join("urls.txt"), urls).unwrap();
        if let Some(which) = std::env::var_os("LIVE_WINDOWS") { rt.block_on(async { if which != "friend" { hw.play(None).await.unwrap(); } fw.play(Some(host.my_id())).await.unwrap(); }); }
        hw.command("/list");
        wait("the console answers", 20, &|| hw.log_tail().iter().any(|l| l.contains("players online")));
        while !live.join("stop").exists() { std::fs::write(live.join("log.txt"), hw.log_tail().join("\n")).unwrap(); std::thread::sleep(Duration::from_millis(500)); }
        hw.stop();
        wait("server saved and stopped", 90, &|| hw.stage() == Stage::Off);
        std::fs::write(live.join("log.txt"), hw.log_tail().join("\n")).unwrap();
    }
    #[test]
    fn only_whole_blocks_of_avx_are_rewritten() {
        // xmm0 to [rsp], xmm1 to [rsp+16], xmm8 to [rsp+128], xmm2 from [rbp-32]
        let block: [&[u8]; 4] = [&[0xc5, 0xf8, 0x29, 0x04, 0x24], &[0xc5, 0xf8, 0x29, 0x4c, 0x24, 0x10], &[0xc5, 0x78, 0x29, 0x84, 0x24, 0x80, 0, 0, 0], &[0xc5, 0xf8, 0x28, 0x55, 0xe0]];
        let want: [&[u8]; 4] = [&[0x40, 0x0f, 0x29, 0x04, 0x24], &[0x40, 0x0f, 0x29, 0x4c, 0x24, 0x10], &[0x44, 0x0f, 0x29, 0x84, 0x24, 0x80, 0, 0, 0], &[0x40, 0x0f, 0x28, 0x55, 0xe0]];
        let few = block[..3].concat();
        let mut b = [&[0x90, 0xc5], &block.concat()[..], &[0xc3], &few, &[0xc5]].concat();
        assert_eq!(rewrite_avx(&mut b), 4);
        assert_eq!(b, [&[0x90, 0xc5], &want.concat()[..], &[0xc3], &few, &[0xc5]].concat());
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
