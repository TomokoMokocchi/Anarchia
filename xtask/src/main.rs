//! `cargo xtask <command>`: the build helper (replaces build.bat).
//!   cargo xtask test      run the engine tests
//!   cargo xtask dist      release build (no tests) + dist\ folder (+ the Linux .deb if WSL is there)
//!   cargo xtask debug     debug build into dist\ (fast compile)
//!   cargo xtask models    put translation models into dist\models (downloads them once)
//!   cargo xtask deb       Linux .deb into dist\ (built in WSL, see tools/linux/build-deb.sh)
//!   cargo xtask vm        VirtualBox .ova into dist (needs the .deb; see tools/vm/build-vm.sh)
//!   cargo xtask iso       bootable live-USB .iso into dist (needs the .deb; see tools/iso/build-iso.sh)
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

/// The bootable live OS (hybrid BIOS+UEFI .iso), from the .deb in dist\. Portable: dd it to a USB
/// stick or drop it on Ventoy; it runs fully from the stick and (with a persistence volume) saves
/// to it. See tools/iso/build-iso.sh and docs/iso.md.
fn iso() {
    let r = root();
    let deb = std::fs::read_dir(r.join("dist")).ok().and_then(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |x| x == "deb")).max()).unwrap_or_else(|| fail("build the .deb first: cargo xtask deb"));
    let cmd = format!("OUT='{}' bash '{}' '{}'", wsl_path(&r.join("dist")), wsl_path(&r.join("tools").join("iso").join("build-iso.sh")), wsl_path(&deb));
    if !wsl_root(&cmd) { fail("the ISO build failed (see the output above)"); }
    println!("Done: dist\\Anarchia.iso (dd it to a USB stick, or copy it onto a Ventoy stick)");
}

/// Android: distnarchia.apk (phones: arm64; `--x86_64` adds the emulator's ABI). Needs the Android
/// SDK + NDK (ANDROID_HOME, default %LOCALAPPDATA%\Android\Sdk) and `cargo install cargo-ndk`.
fn apk(with_x86: bool) {
    let r = root();
    let sdk = std::env::var_os("ANDROID_HOME").map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Android").join("Sdk")))
        .filter(|p| p.exists()).unwrap_or_else(|| fail("no Android SDK: set ANDROID_HOME"));
    let ndk = std::fs::read_dir(sdk.join("ndk")).ok().and_then(|d| d.flatten().map(|e| e.path()).max()).unwrap_or_else(|| fail("no NDK in the Android SDK"));
    let bt = std::fs::read_dir(sdk.join("build-tools")).ok().and_then(|d| d.flatten().map(|e| e.path()).max()).unwrap_or_else(|| fail("no build-tools in the Android SDK"));
    let platform = std::fs::read_dir(sdk.join("platforms")).ok().and_then(|d| d.flatten().map(|e| e.path()).filter(|p| p.join("android.jar").exists()).max()).unwrap_or_else(|| fail("no platform in the Android SDK"));
    let out = r.join("target").join("apk");
    let _ = std::fs::remove_dir_all(&out);
    let libs = out.join("lib");
    std::fs::create_dir_all(&libs).unwrap();
    // 1. The native library for each ABI.
    let mut args = vec!["ndk", "-t", "arm64-v8a"];
    if with_x86 { args.extend(["-t", "x86_64"]); }
    let libs_s = libs.to_string_lossy().to_string();
    args.extend(["-P", "26", "-o", &libs_s, "build", "--release", "-p", "anarchia-android"]);
    let ok = Command::new("cargo").args(&args).env("ANDROID_HOME", &sdk).env("ANDROID_NDK_HOME", &ndk).current_dir(&r).status().map_or(false, |s| s.success());
    if !ok { fail("the Android build failed"); }
    // Strip debug info (50 MB -> much less).
    let host = if cfg!(windows) { "windows-x86_64" } else { "linux-x86_64" };
    let strip = ndk.join("toolchains").join("llvm").join("prebuilt").join(host).join("bin").join(exe("llvm-strip"));
    for abi in std::fs::read_dir(&libs).unwrap().flatten() { for so in std::fs::read_dir(abi.path()).unwrap().flatten() { let _ = Command::new(&strip).arg("--strip-unneeded").arg(so.path()).status(); } }
    // 2. Resources (the icon) and the manifest.
    let res = out.join("res").join("mipmap-xxxhdpi");
    std::fs::create_dir_all(&res).unwrap();
    std::fs::copy(r.join("apps").join("reaper-desktop").join("assets").join("icon.png"), res.join("ic_launcher.png")).unwrap();
    // Extra Android resources (network rules...) from tools/android/res.
    fn copy_dir(from: &Path, to: &Path) { for e in std::fs::read_dir(from).into_iter().flatten().flatten() { let (s, d) = (e.path(), to.join(e.file_name())); if s.is_dir() { let _ = std::fs::create_dir_all(&d); copy_dir(&s, &d); } else { let _ = std::fs::copy(&s, &d); } } }
    copy_dir(&r.join("tools").join("android").join("res"), &out.join("res"));
    let tool = |n: &str| bt.join(if cfg!(windows) && n == "apksigner" { format!("{n}.bat") } else { exe(n) });
    let run = |c: &mut Command, what: &str| { if !c.status().map_or(false, |s| s.success()) { fail(what); } };
    run(Command::new(tool("aapt2")).args(["compile", "--dir"]).arg(out.join("res")).arg("-o").arg(out.join("res.zip")), "aapt2 compile failed");
    run(Command::new(tool("aapt2")).arg("link").arg("-o").arg(out.join("base.apk")).arg("--manifest").arg(r.join("tools").join("android").join("AndroidManifest.xml"))
        .arg("-I").arg(platform.join("android.jar")).arg(out.join("res.zip")), "aapt2 link failed");
    // 2b. The Java part (the background check's job): javac -> d8 -> classes.dex.
    let jsrc = r.join("tools").join("android").join("java");
    let classes = out.join("classes");
    std::fs::create_dir_all(&classes).unwrap();
    let mut java_files = vec![];
    fn walk(d: &Path, v: &mut Vec<PathBuf>) { for e in std::fs::read_dir(d).into_iter().flatten().flatten() { let p = e.path(); if p.is_dir() { walk(&p, v); } else if p.extension().map_or(false, |x| x == "java") { v.push(p); } } }
    walk(&jsrc, &mut java_files);
    run(Command::new("javac").args(["--release", "11", "-nowarn", "-classpath"]).arg(platform.join("android.jar")).arg("-d").arg(&classes).args(&java_files), "javac failed (is a JDK installed?)");
    let mut class_files = vec![];
    fn walk_c(d: &Path, v: &mut Vec<PathBuf>) { for e in std::fs::read_dir(d).into_iter().flatten().flatten() { let p = e.path(); if p.is_dir() { walk_c(&p, v); } else if p.extension().map_or(false, |x| x == "class") { v.push(p); } } }
    walk_c(&classes, &mut class_files);
    let d8 = bt.join(if cfg!(windows) { "d8.bat" } else { "d8" });
    run(Command::new(&d8).args(["--release", "--min-api", "26", "--lib"]).arg(platform.join("android.jar")).arg("--output").arg(&out).args(&class_files), "d8 failed");
    run(Command::new(tool("aapt")).args(["add"]).arg(out.join("base.apk")).arg("classes.dex").current_dir(&out), "aapt add classes.dex failed");
    // 3. Add the libraries (Android extracts them at install: extractNativeLibs in the manifest).
    for abi in std::fs::read_dir(&libs).unwrap().flatten() { for so in std::fs::read_dir(abi.path()).unwrap().flatten() {
        if so.file_name() != "libanarchia.so" { continue; } // cargo-ndk also copies other cdylibs it built
        let rel = format!("lib/{}/{}", abi.file_name().to_string_lossy(), so.file_name().to_string_lossy());
        run(Command::new(tool("aapt")).args(["add", "-0", "so"]).arg(out.join("base.apk")).arg(&rel).current_dir(&out), "aapt add failed");
    } }
    // 4. Align (16 KB pages for the libraries) and sign with a local debug key.
    run(Command::new(tool("zipalign")).args(["-f", "-P", "16", "4"]).arg(out.join("base.apk")).arg(out.join("aligned.apk")), "zipalign failed");
    let ks = r.join("target").join("android-debug.keystore");
    if !ks.exists() {
        run(Command::new("keytool").args(["-genkeypair", "-keystore"]).arg(&ks).args(["-storepass", "android", "-keypass", "android", "-alias", "androiddebugkey", "-keyalg", "RSA", "-keysize", "2048", "-validity", "10000", "-dname", "CN=Android Debug,O=Android,C=US"]), "keytool failed");
    }
    let apk = r.join("dist").join("anarchia.apk");
    std::fs::create_dir_all(r.join("dist")).unwrap();
    run(Command::new(tool("apksigner")).args(["sign", "--ks"]).arg(&ks).args(["--ks-pass", "pass:android", "--out"]).arg(&apk).arg(out.join("aligned.apk")), "apksigner failed");
    println!("Done: dist\\anarchia.apk ({} MB)", std::fs::metadata(&apk).map_or(0, |m| m.len() / 1_000_000));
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
        Some("dist") | None => { dist("release"); }
        Some("debug") => dist("debug"),
        Some("models") => models(),
        Some("deb") => deb(true),
        Some("vm") => vm(),
        Some("iso") => iso(),
        Some("apk") => apk(std::env::args().nth(2).as_deref() == Some("--x86_64")),
        Some(x) => fail(&format!("unknown command {x}: use test | dist | debug | models | deb | vm | iso | apk")),
    }
}