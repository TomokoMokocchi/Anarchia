//! Windows: turn assets/icon.png into a multi-size .ico and embed it as the exe icon
//! (Explorer, taskbar, Alt-Tab). The window icon at runtime is set from the same PNG in main.rs.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.png");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") { return; }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("anarchia.ico");
    let img = image::open("assets/icon.png").expect("assets/icon.png");
    let frames: Vec<image::codecs::ico::IcoFrame> = [256u32, 128, 64, 48, 32, 24, 16].iter().map(|&s| {
        let r = img.resize_exact(s, s, image::imageops::FilterType::Lanczos3).to_rgba8();
        image::codecs::ico::IcoFrame::as_png(r.as_raw(), s, s, image::ExtendedColorType::Rgba8).expect("ico frame")
    }).collect();
    let f = std::fs::File::create(&out).expect("write ico");
    image::codecs::ico::IcoEncoder::new(f).encode_images(&frames).expect("encode ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon(out.to_str().unwrap());
    res.set("ProductName", "Anarchia");
    res.set("FileDescription", "Anarchia - private chat over Tor");
    res.set("OriginalFilename", "anarchia.exe");
    if let Err(e) = res.compile() { println!("cargo:warning=couldn't embed the exe icon: {e}"); }
}
