#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
fn main() -> eframe::Result<()> { reaper_desktop::desktop_main() }
