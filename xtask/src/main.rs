//! `cargo xtask <command>`: the build helper (replaces build.bat).
//!   cargo xtask test      run the engine tests
//!   cargo xtask dist      tests + release build + dist\ folder
//!   cargo xtask debug     debug build into dist\ (fast compile)
//!   cargo xtask models    put translation models into dist\models (downloads them once)
//!
//! dist\ gets anarchia.exe, plus ffmpeg.exe / yt-dlp.exe if you put them in tools\ (they're
//! optional: video, YouTube links and webcam need them). The C runtime is linked statically,
//! so dist\ runs on a clean Windows PC. Copy the whole folder.
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGET: &str = "x86_64-pc-windows-msvc";

fn cargo(args: &[&str]) -> bool {
    let c = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    println!("> cargo {}", args.join(" "));
    Command::new(c).args(args).status().map_or(false, |s| s.success())
}
fn root() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf() }
fn fail(msg: &str) -> ! { eprintln!("[!] {msg}"); std::process::exit(1) }

fn tests() { if !cargo(&["test", "-p", "reaper-core", "-p", "reaper-media", "-p", "reaper-node", "-p", "reaper-cloud", "-p", "reaper-tor"]) { fail("tests failed"); } }

fn dist(profile: &str) {
    let mut args = vec!["build", "-p", "reaper-desktop"];
    if profile == "release" { args.push("--release"); }
    if !cargo(&args) { fail("build failed"); }
    let r = root();
    let built = r.join("target").join(TARGET).join(profile).join(exe("anarchia"));
    let dist = r.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::copy(&built, dist.join(exe("anarchia"))).unwrap_or_else(|e| fail(&format!("copy {}: {e}", built.display())));
    println!("    dist\{}", exe("anarchia"));
    for (tool, what, get) in [("ffmpeg", "video, YouTube links and webcam", "winget install Gyan.FFmpeg"), ("yt-dlp", "YouTube-style links", "winget install yt-dlp.yt-dlp")] {
        let src = r.join("tools").join(exe(tool));
        if src.exists() { std::fs::copy(&src, dist.join(exe(tool))).unwrap(); println!("    dist\{} (from tools\)", exe(tool)); }
        else if !dist.join(exe(tool)).exists() { println!("[i] {} not in tools\: {what} won't play inline. Get it ({get}) and put {} in tools\.", exe(tool), exe(tool)); }
    }
    for old in ["reaper.exe", "vc_redist.x64.exe"] { if dist.join(old).exists() { println!("[i] dist\{old} is from before the rename; you can delete it."); } }
    println!("Done: copy the whole dist\ folder to another PC.");
}

fn models() {
    let r = root();
    let app = r.join("dist").join(exe("anarchia"));
    if !app.exists() { fail("build first: cargo xtask dist"); }
    let dir = r.join("dist").join("models");
    let langs: Vec<String> = std::env::args().skip(2).collect();
    let ok = Command::new(&app).arg("--bundle-models").arg(&dir).args(&langs).status().map_or(false, |s| s.success());
    if !ok { fail("downloading models failed"); }
    println!("Models are in dist\models ({} MB).", size(&dir) / 1_000_000);
}
fn size(p: &Path) -> u64 { std::fs::read_dir(p).map(|r| r.flatten().map(|e| if e.path().is_dir() { size(&e.path()) } else { e.metadata().map_or(0, |m| m.len()) }).sum()).unwrap_or(0) }
fn exe(n: &str) -> String { if cfg!(windows) { format!("{n}.exe") } else { n.into() } }

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("test") => tests(),
        Some("dist") | None => { tests(); dist("release"); }
        Some("debug") => dist("debug"),
        Some("models") => models(),
        Some(x) => fail(&format!("unknown command {x}: use test | dist | debug | models")),
    }
}
