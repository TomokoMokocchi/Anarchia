//! `cargo xtask <command>`: the build helper (replaces build.bat).
//!   cargo xtask test      run the engine tests
//!   cargo xtask dist      tests + release build + dist\ folder (+ the Linux .deb if WSL is there)
//!   cargo xtask debug     debug build into dist\ (fast compile)
//!   cargo xtask models    put translation models into dist\models (downloads them once)
//!   cargo xtask deb       Linux .deb into dist\ (built in WSL, see tools/linux/build-deb.sh)
//!   cargo xtask vm        VirtualBox .ova into dist (needs the .deb; see tools/vm/build-vm.sh)
//!
//! dist\ gets anarchia.exe and, when WSL is installed, anarchia_<version>_amd64.deb. The C
//! runtime is linked statically, so dist\ runs on a clean Windows PC. Copy the whole folder.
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
    println!("    dist\\{}", exe("anarchia"));
    // No longer shipped: trusted sites play in the built-in web view, the camera needs nothing,
    // and inline previews of other video use ffmpeg from PATH if it's installed.
    for old in ["ffmpeg.exe", "yt-dlp.exe"] { if dist.join(old).exists() { let _ = std::fs::remove_file(dist.join(old)); println!("    removed dist\\{old}"); } }
    if profile == "release" { deb(false); }
    for old in ["reaper.exe", "vc_redist.x64.exe"] { if dist.join(old).exists() { println!("[i] dist\\{old} is from before the rename; you can delete it."); } }
    println!("Done: copy the whole dist\\ folder to another PC.");
}

/// A Windows path as WSL sees it (C:\x\y -> /mnt/c/x/y).
fn wsl_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    match s.split_once(':') { Some((drive, rest)) if drive.len() == 1 => format!("/mnt/{}{}", drive.to_lowercase(), rest), _ => s }
}
/// Run a bash command in WSL as root (the .deb and VM builds use chroots).
fn wsl_root(cmd: &str) -> bool { Command::new("wsl").args(["-u", "root", "--", "bash", "-c", cmd]).status().map_or(false, |s| s.success()) }

/// The Linux .deb, built in WSL in a Debian 12 chroot. `required`: fail if it can't.
/// (The .sh files are kept with Unix line endings: see .gitattributes.)
fn deb(required: bool) {
    let r = root();
    let cmd = format!("OUT='{}' bash '{}'", wsl_path(&r.join("dist")), wsl_path(&r.join("tools").join("linux").join("build-deb.sh")));
    if !wsl_root(&cmd) {
        if required { fail("the .deb build failed (needs WSL with Ubuntu/Debian; see the output above)"); }
        println!("[i] no Linux .deb: WSL isn't available or the build failed (run `cargo xtask deb` to see why).");
    }
}

/// The VirtualBox .ova, from the .deb in dist\.
fn vm() {
    let r = root();
    let deb = std::fs::read_dir(r.join("dist")).ok().and_then(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |x| x == "deb")).max()).unwrap_or_else(|| fail("build the .deb first: cargo xtask deb"));
    let cmd = format!("OUT='{}' bash '{}' '{}'", wsl_path(&r.join("dist")), wsl_path(&r.join("tools").join("vm").join("build-vm.sh")), wsl_path(&deb));
    if !wsl_root(&cmd) { fail("the VM build failed (see the output above)"); }
    println!("Done: dist\\Anarchia.ova (double-click it to import into VirtualBox)");
}

fn models() {
    let r = root();
    let app = r.join("dist").join(exe("anarchia"));
    if !app.exists() { fail("build first: cargo xtask dist"); }
    let dir = r.join("dist").join("models");
    let langs: Vec<String> = std::env::args().skip(2).collect();
    let ok = Command::new(&app).arg("--bundle-models").arg(&dir).args(&langs).status().map_or(false, |s| s.success());
    if !ok { fail("downloading models failed"); }
    println!("Models are in dist\\models ({} MB).", size(&dir) / 1_000_000);
}
fn size(p: &Path) -> u64 { std::fs::read_dir(p).map(|r| r.flatten().map(|e| if e.path().is_dir() { size(&e.path()) } else { e.metadata().map_or(0, |m| m.len()) }).sum()).unwrap_or(0) }
fn exe(n: &str) -> String { if cfg!(windows) { format!("{n}.exe") } else { n.into() } }

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("test") => tests(),
        Some("dist") | None => { tests(); dist("release"); }
        Some("debug") => dist("debug"),
        Some("models") => models(),
        Some("deb") => deb(true),
        Some("vm") => vm(),
        Some(x) => fail(&format!("unknown command {x}: use test | dist | debug | models | deb | vm")),
    }
}
