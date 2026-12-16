//! Windows: closing the window leaves Anarchia running behind an icon in the notification area
//! (messages, calls, voice and my Minecraft world go on). "Exit" on the icon really closes it.
//!
//! The window isn't hidden the usual way: the UI library only draws frames for visible windows, and
//! the frames are what plays sounds, rings and runs calls. It's moved off every screen and out of
//! the taskbar and Alt-Tab instead.
use crate::i18n::tr;
use eframe::egui;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const OPEN: u8 = 1;
const EXIT: u8 = 2;
/// What was clicked on the icon (or asked by a second start of Anarchia).
static ASKED: AtomicU8 = AtomicU8::new(0);
/// The window is away, only the icon shows.
static AWAY: AtomicBool = AtomicBool::new(false);

#[link(name = "user32")]
extern "system" {
    fn ShowWindow(h: isize, cmd: i32) -> i32;
    fn SetForegroundWindow(h: isize) -> i32;
    fn AllowSetForegroundWindow(pid: u32) -> i32;
    fn GetWindowLongPtrW(h: isize, i: i32) -> isize;
    fn SetWindowLongPtrW(h: isize, i: i32, v: isize) -> isize;
    fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, w: i32, he: i32, flags: u32) -> i32;
    fn GetWindowRect(h: isize, r: *mut [i32; 4]) -> i32;
}
const GWL_EXSTYLE: i32 = -20;
const WS_EX_TOOLWINDOW: isize = 0x80;
const WS_EX_APPWINDOW: isize = 0x4_0000;
const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;
const SW_SHOWNA: i32 = 8;
const SW_RESTORE: i32 = 9;
const NOSIZE_NOZORDER_NOACTIVATE: u32 = 0x1 | 0x4 | 0x10;

/// For tests: as if "Exit" was clicked.
#[cfg(test)]
pub fn click_exit() { ASKED.store(EXIT, SeqCst); }

pub struct Tray { _icon: TrayIcon, hwnd: isize, /// Where the window was, and its style.
    was: Option<(i32, i32, isize)>, file: PathBuf }

impl Tray {
    pub fn new(hwnd: isize, base: &Path, icon: egui::IconData, ctx: egui::Context) -> Option<Tray> {
        let menu = Menu::new();
        let (open, exit) = (MenuItem::new(tr("Open Anarchia"), true, None), MenuItem::new(tr("Exit"), true, None));
        menu.append(&open).ok()?;
        menu.append(&exit).ok()?;
        let icon = Icon::from_rgba(icon.rgba, icon.width, icon.height).ok()?;
        let t = TrayIconBuilder::new().with_tooltip("Anarchia").with_icon(icon).with_menu(Box::new(menu)).with_menu_on_left_click(false).build().map_err(|e| tracing::warn!("tray icon: {e}")).ok()?;
        ASKED.store(0, SeqCst);
        let (exit, c) = (exit.id().clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| { ASKED.store(if e.id == exit { EXIT } else { OPEN }, SeqCst); c.request_repaint(); })));
        let c = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e { ASKED.store(OPEN, SeqCst); c.request_repaint(); }
        }));
        let file = base.join("tray");
        listen(&file, ctx);
        Some(Tray { _icon: t, hwnd, was: None, file })
    }
    /// Is the window away right now?
    pub fn away(&self) -> bool { self.was.is_some() }
    /// What was asked since the last look: true = exit. (Opening is done here.)
    pub fn poll(&mut self) -> bool {
        match ASKED.swap(0, SeqCst) { OPEN => { self.show(); false } EXIT => true, _ => false }
    }
    /// Close to the tray.
    pub fn hide(&mut self) {
        if self.was.is_some() { return; }
        unsafe {
            let mut r = [0i32; 4];
            GetWindowRect(self.hwnd, &mut r);
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            // (The taskbar looks at the style when a window is shown.)
            ShowWindow(self.hwnd, SW_HIDE);
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, (style | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW);
            SetWindowPos(self.hwnd, 0, -30_000, -30_000, 0, 0, NOSIZE_NOZORDER_NOACTIVATE);
            ShowWindow(self.hwnd, SW_SHOWNA);
            self.was = Some((r[0], r[1], style));
        }
        AWAY.store(true, SeqCst);
    }
    pub fn show(&mut self) {
        unsafe {
            match self.was.take() {
                Some((x, y, style)) => {
                    ShowWindow(self.hwnd, SW_HIDE);
                    SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style);
                    SetWindowPos(self.hwnd, 0, x, y, 0, 0, NOSIZE_NOZORDER_NOACTIVATE);
                    ShowWindow(self.hwnd, SW_SHOW);
                }
                None => if IsIconic(self.hwnd) != 0 { ShowWindow(self.hwnd, SW_RESTORE); },
            }
            SetForegroundWindow(self.hwnd);
        }
        AWAY.store(false, SeqCst);
    }
}
#[link(name = "user32")]
extern "system" { fn IsIconic(h: isize) -> i32; }
impl Drop for Tray { fn drop(&mut self) { let _ = std::fs::remove_file(&self.file); AWAY.store(false, SeqCst); } }

/// Starting Anarchia again while it's in the tray opens the window that's already there.
fn listen(file: &Path, ctx: egui::Context) {
    let Ok(l) = std::net::TcpListener::bind("127.0.0.1:0") else { return };
    let Ok(at) = l.local_addr() else { return };
    let mut key = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
    let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
    if std::fs::write(file, format!("{} {key}", at.port())).is_err() { return; }
    let _ = std::thread::Builder::new().name("tray".into()).spawn(move || for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
        let mut b = [0u8; 32];
        if s.read_exact(&mut b).is_err() || b != key.as_bytes() || !AWAY.load(SeqCst) { continue; }
        ASKED.store(OPEN, SeqCst);
        ctx.request_repaint();
        let _ = s.write_all(b"ok");
    });
}
/// At start: is Anarchia already in the tray? Then its window opens, and this start is done.
pub fn wake_running(base: &Path) -> bool {
    let go = || {
        let t = std::fs::read_to_string(base.join("tray")).ok()?;
        let (port, key) = t.split_once(' ')?;
        let mut s = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port.parse::<u16>().ok()?).into(), Duration::from_secs(1)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        // The window belongs to the other process: let it come to the front.
        unsafe { AllowSetForegroundWindow(u32::MAX); }
        s.write_all(key.as_bytes()).ok()?;
        let mut b = [0u8; 2];
        s.read_exact(&mut b).ok()?;
        (&b == b"ok").then_some(())
    };
    go().is_some()
}
