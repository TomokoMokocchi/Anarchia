#![cfg_attr(target_os = "android", allow(dead_code, unused_imports))]
mod anim;
mod platform;
mod saved_pass;
mod account_ui;
mod embed;
mod browser;
mod emoji;
mod cloud_signin_ui;
mod gif_ui;
mod applog;
mod i18n;
mod lang;
mod media;
#[cfg(target_os = "linux")]
mod cam_linux;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod unzip;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod ui_files;
mod player;
mod prefs;
mod theme;
mod translate;
mod ui_chat;
mod ui_games;
mod ui_cloud;
mod ui_repo;
mod ui_home;
mod ui_profile;
mod ui_roles;
mod qr;
mod ui_server;
mod ui_ports;
mod ui_discord;
mod ui_media;
mod media_prep;
mod ui_settings;
pub use ui_settings::STab;
mod widgets;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod world;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod ui_world;
#[cfg(windows)]
mod tray;
#[cfg(all(test, windows))]
mod live_ui_test;
#[cfg(all(test, windows))]
mod live_media_test;
#[cfg(all(test, windows))]
mod live_discord_test;

use eframe::egui::{self, Color32, Vec2};
use i18n::{tr, trf};
use reaper_cloud::{AppKeys, CloudReader, CloudStore};
use reaper_core::identity::PublicId;
use reaper_core::presence::Status;
use reaper_core::protocol::MsgId;
use reaper_core::server::{ChannelId, ServerId};
use reaper_core::settings::Settings;
use reaper_node::backup::{CloudLink, Http, LateHttp};
use reaper_node::{CallEvent, CallStage, ChatMsg, ContactView, Event, LateTransport, Node, NodeConfig, ServerView, TransferBundle};
use reaper_tor::{LateFetcher, TorHttp, TorHttpFetcher, TorTransport};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use theme::*;

#[derive(PartialEq, Clone, Copy, Debug)] pub enum Tab { Online, All, Pending, AddFriend }
#[derive(PartialEq, Clone, Copy, Debug)] pub enum View { Friends, Blocked, Cloud, Browser, Media, Dm(PublicId), Server(ServerId, ChannelId) }
/// Phones (narrow screens): one screen at a time.
#[derive(PartialEq, Clone, Copy, Debug)] pub enum Pane { Nav, Chat, Members }
/// Which browser slide-over list is open (none, bookmarks, history, downloads or search-engine).
#[derive(PartialEq, Clone, Copy, Debug)] pub enum BrowserPanel { None, Bookmarks, History, Downloads, Search }
/// Narrower than this (in points) = phone layout.
pub const COMPACT_W: f32 = 600.0;
/// Phone layout right now.
pub fn phone(ctx: &egui::Context) -> bool { ctx.screen_rect().width() < COMPACT_W }
/// The part of the screen not covered by system bars / the keyboard (set every frame).
static SAFE_RECT: Mutex<Option<egui::Rect>> = Mutex::new(None);
/// Windows that fit the screen: full screen (inside the safe area) on phones, never larger than
/// the app's window on desktop.
pub trait Fit { fn fit(self, ctx: &egui::Context) -> Self; }
impl<'a> Fit for egui::Window<'a> {
    fn fit(self, ctx: &egui::Context) -> Self {
        let screen = ctx.screen_rect();
        let safe = SAFE_RECT.lock().unwrap().unwrap_or(screen);
        if screen.width() < COMPACT_W { self.fixed_rect(safe.shrink(4.0)).collapsible(false) }
        else { self.max_width(screen.width() - 24.0).max_height(screen.height() - 24.0) }
    }
}

/// Which video is showing fullscreen: a video attachment, or the player of a link-preview card.
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum FsKey { File([u8; 16]), Card(MsgId, usize), Media }

#[derive(Clone)]
pub enum TorStatus { Starting, Ready(String), Failed(String) }

/// What the unlock screen is doing. `Pick`: the identity list (every device can keep several
/// separate identities side by side; you choose one before unlocking/creating).
#[derive(PartialEq, Clone, Copy)]
pub enum Gate { Unlock, Create, Receive, Pick }

pub struct Backend {
    pub node: Node,
    events: tokio::sync::mpsc::UnboundedReceiver<Event>,
    pub tor: Arc<Mutex<TorStatus>>,
    /// HTTPS over Tor for cloud backups (set once Tor is up).
    pub http: Arc<LateHttp>,
}

/// New device, receiving an account: Tor + the transfer run in the background.
#[derive(Default)]
pub struct Incoming {
    pub code: Arc<Mutex<Option<String>>>,
    pub status: Arc<Mutex<String>>,
    pub bundle: Arc<Mutex<Option<TransferBundle>>>,
    pub tor: Arc<Mutex<Option<(Arc<TorTransport>, tokio::sync::mpsc::Receiver<reaper_node::BoxIo>)>>>,
    pub running: bool,
}

/// The linked cloud account (for Google's file picker, which needs a fresh token).
pub static STORE: Mutex<Option<Arc<CloudStore>>> = Mutex::new(None);

/// Rebuild my cloud storage from the saved account and plug it into the node.
pub fn install_store(node: &Node, link: &CloudLink, keys: &AppKeys, http: Arc<dyn Http>) -> bool {
    let n = node.clone();
    let store = CloudStore::from_link(link, keys.clone(), http, Arc::new(move |l| n.set_cloud_link(Some(l))));
    let ok = store.is_some();
    *STORE.lock().unwrap() = store.clone();
    node.set_backup_store(store.map(|s| s as Arc<dyn reaper_node::backup::BackupStore>));
    ok
}

/// One-off popups.
#[derive(Clone, PartialEq)]
pub enum Modal { None, AddServer, ExportServer(ServerId), ServerSettings(ServerId), NewChannel(ServerId, Option<[u8; 8]>), NewCategory(ServerId), PostFile, ServerProfile(ServerId), Inbox, SharePicker, Transfer, LeaveServer(ServerId), Image(PathBuf), NewGroup, AddToGroup(ServerId), /// Exported Discord channels (into this server and channel).
    ImportDiscord }

/// An identity on its way to being open (see `unlock`).
struct Opening {
    rx: std::sync::mpsc::Receiver<Result<(Node, tokio::sync::mpsc::UnboundedReceiver<Event>), reaper_node::NodeError>>,
    late: Arc<LateTransport>, fetcher: Arc<LateFetcher>, http: Arc<LateHttp>, in_tx: tokio::sync::mpsc::Sender<reaper_node::BoxIo>, auto: bool,
}

pub struct App {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub ctx: egui::Context,
    pub data_dir: PathBuf,
    pub prefs: prefs::Prefs,
    // unlock screen
    pub gate: Gate, pub u_name: String, pub u_pass: String, pub u_pass2: String, pub u_err: String, pub u_sync: String, pub u_auto_backup: bool,
    /// Live USB only: the base folder that holds the `identities/<name>` folders, and the
    /// new-identity label being typed on the picker screen.
    pub live_base: Option<PathBuf>, pub id_name: String,
    /// Log out / delete: reopen at the identity list once this run has closed (desktop), and the
    /// delete-identity dialog (Settings > My Account).
    pub relaunch: bool, pub del: Option<IdDelete>,
    /// Live USB only: cached xrandr modes for the Settings resolution picker, the pinned choice
    /// (None = native/automatic), and whether the cache has been filled yet.
    pub disp_modes: Vec<(String, bool)>, pub disp_saved: Option<String>, pub disp_loaded: bool,
    /// Live USB only: in-app WiFi (so connecting never depends on the pre-boot zenity dialog).
    pub wifi: LiveWifi,
    /// Live USB only: cached system audio sinks for the output picker, and whether it's loaded.
    pub audio_sinks: Vec<(String, String, bool)>, pub audio_loaded: bool,
    /// Media browser tab: one web view per tab (built on demand), the active tab, pending open/close
    /// requests, the placement rect, the address-bar text, the cookie/JS toggles, and the port of the
    /// Tor SOCKS bridge (set once Tor is ready).
    pub browser_tabs: Vec<browser::MediaBrowser>, pub browser_active: usize,
    pub browser_open_tab: Option<String>, pub browser_close_tab: Option<usize>,
    pub browser_rect: Option<egui::Rect>,
    pub browser_url: String, pub browser_cookies: bool, pub browser_js: bool,
    pub browser_proxy: Arc<Mutex<Option<u16>>>,
    /// Tor itself once it's ready (for sharing ports), those ports, and the .onion link that was clicked.
    pub tor_client: Arc<Mutex<Option<Arc<reaper_tor::Client>>>>, pub ports: ui_ports::Ports, pub media: ui_media::MediaUi, pub discord: ui_discord::DiscordUi, pub onion_ask: Option<String>,
    /// Saved bookmarks / history / downloads + the search-engine choice and history toggles.
    pub browser_store: browser::BrowserStore,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub files: ui_files::Files,
    /// Which slide-over list is open (bookmarks / history / downloads), and the drag-reorder source tab.
    pub browser_panel: BrowserPanel, pub browser_drag: Option<usize>,
    /// Last URL recorded to history (so a repaint doesn't log the same page twice).
    pub browser_last_visit: Option<String>,
    pub show_tor_log: bool, pub log_all: bool,
    pub incoming: Incoming,
    pub be: Option<Backend>,
    // main UI
    pub view: View, pub tab: Tab, pub search: String, pub input: String,
    pub contacts: Vec<ContactView>, pub servers: Vec<ServerView>, pub chat: Vec<ChatMsg>, pub dirty: bool, last_refresh: Instant,
    pub cards: HashMap<(MsgId, usize), widgets::Card>,
    pub images: widgets::ImageCache,
    pub videos: HashMap<[u8; 16], player::Player>,
    pub fullscreen: Option<FsKey>,
    pub group_pick: std::collections::HashSet<PublicId>, pub group_name: String,
    /// Community: the thread I have open (connected), the new-thread form, create-as-community.
    pub open_thread: Option<(ServerId, [u8; 16])>, pub thread_title: String, pub thread_body: String, pub new_thread: bool, pub srv_community: bool, pub srv_anarchy: bool, pub srv_limit: String, pub new_channel_thread: bool, pub new_channel_repo: bool,
    /// Embedded player for a trusted video site (one at a time), where its card is this frame, and a pending start.
    pub web_player: Option<embed::WebPlayer>, pub web_rect: Option<egui::Rect>, pub web_seen: Instant, pub web_request: Option<(FsKey, embed::Content)>,
    /// How many message rows of the open chat are drawn (older ones load as you scroll up).
    pub msg_window: usize, pub scroll_fix: Option<(f32, f32)>, pub pending_offset: Option<f32>,
    pub jump_to: Option<[u8; 16]>, pub highlight: Option<([u8; 16], Instant)>,
    pub last_channel: Option<(ServerId, ChannelId)>,
    pub search_open: bool, pub search_q: String, pub search_all: bool, pub search_hits: Vec<reaper_node::SearchHit>, pub search_ran: String,
    pub translator: Option<translate::Translator>, pub prefs_saved_translate: (bool, Option<String>), pub prefs_pushed: String, pub shown_original: std::collections::HashSet<[u8; 16]>,
    pub typing: HashMap<PublicId, Instant>,
    pub my_name: String, pub my_bio: String, pub my_pronouns: String, pub my_tag: String, pub my_status: Status, pub profile_msg: String,
    pub my_card: reaper_core::protocol::CardInfo, pub my_card_edit: reaper_core::protocol::CardInfo, pub my_avatar_key: Option<u64>, pub my_banner_key: Option<u64>,
    pub pics: HashMap<(PublicId, bool), (u64, Option<anim::Media>)>, pub pop: Option<ui_profile::Pop>,
    pub settings: Settings, settings_snapshot: String, pub show_settings: bool, pub settings_tab: ui_settings::STab,
    pub invite_pass: String, pub invite_str: String, pub invite_err: String, pub invite_reusable: bool, pub invite_ttl: u64, pub invite_label: String,
    pub confirm_delete: Option<PublicId>,
    pub paste: String, pub paste_pass: String, pub paste_msg: String,
    pub add_result: Arc<Mutex<Option<Result<String, String>>>>, pub adding: bool,
    pub safety_for: Option<PublicId>,
    pub modal: Modal,
    pub flash: Arc<Mutex<String>>,
    // servers
    pub srv_name: String, pub srv_icon: Option<Vec<u8>>, pub srv_import: String, pub srv_pass: String, pub srv_msg: String, pub srv_history: bool,
    pub srv_export: String, pub new_channel: String, pub new_channel_voice: bool,
    pub home_icon: Option<egui::TextureHandle>, pub keyboard_shown: bool, pub exp: account_ui::ExportState, pub imp: account_ui::ImportState, pub picking: Option<account_ui::PickFor>, pub bg_saved: Instant, pub settings_page_open: bool, pub insets: platform::Insets, pub insets_at: Instant, pub pane: Pane, pub pane_view: Option<View>, pub keyboard_off_since: Option<Instant>, pub invite_pick: std::collections::HashSet<reaper_core::identity::PublicId>, pub signin_req: Option<String>, pub signin_sticky: bool, pub web_cmd: Arc<Mutex<Option<Option<String>>>>, pub signin_view: Option<embed::SignInView>, pub signin_done_for: String, pub qr_join: Arc<Mutex<Option<Result<ServerId, String>>>>, pub link_info: Arc<Mutex<Option<(String, String, tokio::sync::mpsc::UnboundedSender<String>)>>>, pub link_paste: String, pub inbox_pings_only: bool, pub group_tex: HashMap<(reaper_core::identity::PublicId, u8), (u64, egui::TextureHandle)>, pub att_seen: HashMap<[u8; 16], Instant>, pub notice_skip: std::collections::HashSet<ServerId>, pub notice_busy: Arc<Mutex<Option<String>>>, pub ping_busy: Arc<Mutex<Option<(reaper_node::PingRetry, String, bool)>>>, pub cloud_nag_done: bool, pub cloud_nag_never: bool, pub offer_comments: bool, pub comment_offer_never: bool, pub sp_name: String, pub sp_pic: Option<Vec<u8>>, pub reply_to: Option<([u8; 16], String, String)>, pub editing: Option<[u8; 16]>, pub thread_lock_kind: u8, pub thread_pass: String, pub unlock_pass: String,
    pub srv_tab: u8, pub role_edit: Option<reaper_core::server::Role>, pub cat_name: String, pub collapsed_cats: std::collections::HashSet<[u8; 8]>,
    pub srv_file: Option<(ServerId, reaper_core::server::ChannelId, PathBuf)>, pub srv_file_cloud: bool, pub srv_caption: String, pub auto_fetched: std::collections::HashSet<[u8; 16]>, pub auto_fetched_cloud: std::collections::HashSet<[u8; 16]>,
    /// Images/GIFs queued in the server composer to send together (up to 5) with the typed message.
    pub srv_tray: Vec<PathBuf>,
    // cloud backup
    pub keys: AppKeys,
    pub backup_confirm: Option<PublicId>, pub backup_ack: bool,
    pub backup_msg: Arc<Mutex<String>>, pub link_msg: Arc<Mutex<String>>, pub linking: Arc<Mutex<bool>>,
    // account
    pub pw_old: String, pub pw_new: String, pub pw_new2: String, pub pw_msg: String,
    pub tr_pass: String, pub tr_string: String, pub tr_code: String, pub tr_msg: String,
    /// The transfer window links another device instead of moving the account.
    pub tr_link: bool,
    /// "Sign in with your cloud" on the start screen.
    pub csi: cloud_signin_ui::CloudSignIn,
    /// A new account made from that screen: link this cloud as soon as it opens.
    pub pending_cloud: Option<CloudLink>,
    /// Settings > Cloud backups: turning on signing in with the cloud asks for the passphrase.
    pub cs_asking: bool, pub cs_pass: String,
    /// Phones: when the microphone permission was last checked (audio restarts once it's allowed).
    pub mic_check_at: Instant,
    // calls
    pub call_audio: Option<media::CallAudio>,
    pub group_audio: Option<media::GroupAudio>, pub mixer_slot: Arc<Mutex<Option<Arc<Mutex<media::Mixer>>>>>,
    pub share: Option<media::ScreenShare>,
    pub share_sources: Vec<media::SourceInfo>,
    pub remote_screen: Arc<media::RemoteScreen>,
    pub remote_cam: Arc<media::RemoteScreen>, pub cam_tex: Option<egui::TextureHandle>, pub camera: Option<media::Camera>, pub cam_preview_tex: Option<egui::TextureHandle>,
    pub cam_test: Option<media::Camera>, pub cameras: Vec<String>,
    pub screen_tex: Option<egui::TextureHandle>,
    pub play_slot: Arc<Mutex<Option<Arc<Mutex<media::Playback>>>>>,
    pub call_msg: String, pub call_msg_at: Instant,
    pub mic_test: Option<media::MicTest>,
    pub mic_test_gain: Arc<media::AtomicF32>,
    // activity
    pub games: media::GameDetector, last_game_check: Instant, pub running_apps: Vec<String>, pub add_game_exe: String, pub add_game_name: String,
    pub unread_total: usize,
    /// "Remember my passphrase on this device" (the checkbox), it is saved, unlock with it once.
    pub remember_pass: bool, pub pass_saved: bool, pub auto_unlock: bool, auto_used: bool, opening: Option<Opening>, wallpaper_next: Option<(PathBuf, std::sync::mpsc::Receiver<Option<egui::ColorImage>>)>,
    pub wallpaper: Option<(PathBuf, egui::TextureHandle)>,
    /// Minecraft worlds (hosting mine, playing in friends'), and my skin's preview (Some(None) = no skin).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub world: Option<Arc<world::World>>,
    pub skin_tex: Option<Option<egui::TextureHandle>>,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub world_ui: ui_world::WorldUi,
    /// The icon in the notification area: closing the window leaves Anarchia running behind it.
    #[cfg(windows)]
    tray: Option<tray::Tray>, #[cfg(windows)] tray_tried: bool,
    /// Really exit ("Exit" on the icon).
    quit: bool,
    pub srv_tex: HashMap<ServerId, (u64, egui::TextureHandle)>,
}

/// Android: the app's private storage (set from the activity before anything starts).
static ANDROID_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
fn data_base() -> PathBuf {
    if let Some(d) = ANDROID_DATA.get() { return d.clone(); }
    // macOS: ~/Library/Application Support (where Mac apps keep their data).
    #[cfg(target_os = "macos")]
    if let Some(h) = std::env::var_os("HOME") { return PathBuf::from(h).join("Library").join("Application Support"); }
    std::env::var_os("APPDATA").map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
        .unwrap_or_else(std::env::temp_dir)
}
/// Per-OS app data folder (no extra crates): %APPDATA%\Anarchia, ~/Library/Application Support/Anarchia,
/// $XDG_DATA_HOME/anarchia or ~/.local/share/anarchia.
fn data_dir() -> PathBuf {
    // A separate profile for testing: ANARCHIA_DATA=<folder>. (Never point APPDATA elsewhere for
    // that: programs Anarchia opens, like the browser, would inherit it and lose their own profile.)
    if let Some(d) = std::env::var_os("ANARCHIA_DATA").filter(|d| !d.is_empty()) { return PathBuf::from(d); }
    data_base().join(if cfg!(any(windows, target_os = "macos")) { "Anarchia" } else { "anarchia" })
}

/// The live USB OS sets `ANARCHIA_LIVE=1`. On it there is no "remember my passphrase" (anyone who
/// got the stick could otherwise open an account without the passphrase), and several separate
/// identities can live side by side — each its own folder, so nothing is shared between them.
pub fn is_live() -> bool { std::env::var_os("ANARCHIA_LIVE").is_some_and(|v| !v.is_empty()) }

/// What draws the window ("Mesa Intel(R) UHD Graphics 630", "llvmpipe ..." = the processor does).
static RENDERER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
pub fn renderer() -> &'static str { RENDERER.get().map_or("?", |s| s) }
pub fn draws_in_software() -> bool { let r = renderer().to_lowercase(); ["llvmpipe", "softpipe", "swrast", "software"].iter().any(|n| r.contains(n)) }
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn note_renderer(cc: &eframe::CreationContext) {
    use eframe::glow::{self, HasContext};
    let Some(gl) = cc.gl.as_ref() else { return };
    let r = unsafe { gl.get_parameter_string(glow::RENDERER) };
    applog::push_level(applog::Source::App, applog::Level::Info, format!("Graphics: {r}"));
    let _ = RENDERER.set(r);
}
#[cfg(any(target_os = "android", target_os = "ios"))]
fn note_renderer(_: &eframe::CreationContext) {}

/// Live USB display control (via `xrandr`). The live X session (xsession.sh) reads the saved choice
/// from `~/.anarchia-display` at start and re-applies it; these let the in-app Settings change it
/// live too. All no-op off Linux / when xrandr isn't there.
fn display_conf_path() -> Option<PathBuf> { std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".anarchia-display")) }
fn display_output() -> Option<String> {
    let out = std::process::Command::new("xrandr").output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find(|l| l.contains(" connected"))
        .and_then(|l| l.split_whitespace().next()).map(String::from)
}
/// Standard modes we always offer, even when the driver reports only a low fallback (simpledrm /
/// vesa / fbdev often expose just 800x600). Picking one the output doesn't list is force-added with
/// `cvt` + `xrandr --newmode/--addmode`, which works on most virtual/modesetting drivers.
const STD_MODES: &[(u32, u32)] = &[
    (1920, 1080), (1680, 1050), (1600, 900), (1440, 900), (1366, 768),
    (1280, 1024), (1280, 800), (1280, 720), (1024, 768), (800, 600),
];
fn mode_area(m: &str) -> u64 {
    let mut it = m.split('x');
    it.next().unwrap_or("0").parse::<u64>().unwrap_or(0) * it.next().unwrap_or("0").parse::<u64>().unwrap_or(0)
}
/// Available modes ("WxH", is_current) for the connected output, largest first, de-duplicated. Always
/// includes the standard list so the user isn't stuck at whatever low mode the driver happened to report.
pub fn display_modes() -> Vec<(String, bool)> {
    let Some(out) = std::process::Command::new("xrandr").output().ok() else { return vec![] };
    let s = String::from_utf8_lossy(&out.stdout);
    let mut in_out = false;
    let mut v: Vec<(String, bool)> = vec![];
    for l in s.lines() {
        if l.contains(" connected") { in_out = true; continue; }
        if l.contains("connected") { in_out = false; continue; } // another output / "disconnected"
        if !in_out { continue; }
        let t = l.trim();
        if let Some(mode) = t.split_whitespace().next() {
            // Reported modes may be "1920x1080" or cvt-added "1920x1080_60.00" — normalise to WxH.
            let base = mode.split('_').next().unwrap_or(mode);
            if base.contains('x') && base.chars().next().is_some_and(|c| c.is_ascii_digit())
                && base.split('x').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
                let cur = t.contains('*');
                if let Some(e) = v.iter_mut().find(|(m, _)| m == base) { e.1 |= cur; } else { v.push((base.to_string(), cur)); }
            }
        }
    }
    for (w, h) in STD_MODES {
        let m = format!("{w}x{h}");
        if !v.iter().any(|(e, _)| e == &m) { v.push((m, false)); }
    }
    v.sort_by(|a, b| mode_area(&b.0).cmp(&mode_area(&a.0)));
    v.dedup_by(|a, b| a.0 == b.0);
    v
}
/// The screen runs on the firmware's framebuffer (no real GPU driver loaded): its resolution is the
/// one the computer started with and can't be changed from here.
pub fn display_fixed() -> bool {
    let Ok(rd) = std::fs::read_dir("/sys/class/drm") else { return false };
    let drivers: Vec<String> = rd.flatten()
        .filter(|e| { let n = e.file_name().to_string_lossy().to_string(); n.starts_with("card") && !n.contains('-') })
        .filter_map(|e| std::fs::read_link(e.path().join("device/driver")).ok())
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string())).collect();
    !drivers.is_empty() && drivers.iter().all(|d| matches!(d.as_str(), "simple-framebuffer" | "efi-framebuffer" | "vesa-framebuffer" | "simpledrm"))
}
/// The resolution the user pinned in Settings, if any (else native/automatic).
pub fn display_saved() -> Option<String> {
    display_conf_path().and_then(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
/// Make sure "WxH" `mode` exists on output `o`, force-adding it with `cvt` + `xrandr --newmode/
/// --addmode` when the driver doesn't list it. Returns the X mode name to pass to `--mode`.
fn ensure_mode(o: &str, mode: &str) -> String {
    // Already present on this output? (match WxH or the cvt form WxH_rate).
    if let Ok(out) = std::process::Command::new("xrandr").output() {
        let s = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = s.lines().find(|l| {
            let t = l.trim();
            t.starts_with(mode) && t[mode.len()..].chars().next().map(|c| c == ' ' || c == '_').unwrap_or(true)
        }) {
            if let Some(name) = line.trim().split_whitespace().next() { return name.to_string(); }
        }
    }
    let mut it = mode.split('x');
    let (w, h) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    if w.is_empty() || h.is_empty() { return mode.to_string(); }
    let Ok(cvt) = std::process::Command::new("cvt").args([w, h]).output() else { return mode.to_string() };
    let s = String::from_utf8_lossy(&cvt.stdout);
    let Some(ml) = s.lines().find(|l| l.trim_start().starts_with("Modeline")) else { return mode.to_string() };
    let rest = ml.trim().strip_prefix("Modeline").unwrap_or("").trim(); // `"NAME"  pclk  h... v... flags`
    let name = rest.split('"').nth(1).unwrap_or("").to_string();
    let params: Vec<String> = rest.rsplit('"').next().unwrap_or("").split_whitespace().map(String::from).collect();
    if name.is_empty() || params.is_empty() { return mode.to_string(); }
    let mut nm = vec!["--newmode".to_string(), name.clone()];
    nm.extend(params);
    let _ = std::process::Command::new("xrandr").args(&nm).status(); // harmless if it already exists
    let _ = std::process::Command::new("xrandr").args(["--addmode", o, &name]).status();
    name
}
/// Apply a mode now and remember it (None = native/automatic, which clears the pin).
pub fn set_display_mode(mode: Option<&str>) {
    let Some(o) = display_output() else { return };
    match mode {
        Some(m) => {
            // Saved first: the session re-applies the saved mode every few seconds, and would flip
            // back to the old one if it looked between our xrandr call and the save.
            if let Some(c) = display_conf_path() { let _ = std::fs::write(c, m); }
            let xname = ensure_mode(&o, m);
            let _ = std::process::Command::new("xrandr").args(["--output", &o, "--mode", &xname]).status();
        }
        None => {
            if let Some(c) = display_conf_path() { let _ = std::fs::remove_file(c); }
            let _ = std::process::Command::new("xrandr").args(["--output", &o, "--auto"]).status();
        }
    }
}

/// Live USB WiFi, driven straight from the app (via `nmcli`) so it never depends on the pre-boot
/// zenity dialog. Shown on the login screen in live mode.
#[derive(Default, Clone)]
pub struct LiveWifi {
    pub open: bool, pub scanned: bool,
    pub nets: Arc<Mutex<Vec<(String, u8, bool)>>>, // ssid, signal %, secured
    pub online: Arc<Mutex<bool>>, pub busy: Arc<Mutex<bool>>, pub status: Arc<Mutex<String>>,
    pub sel: String, pub pass: String,
}
/// Split one `nmcli -t` line into fields, unescaping `\:` and `\\` (SSIDs can contain colons).
fn nmcli_fields(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut esc) = (vec![], String::new(), false);
    for c in line.chars() {
        if esc { cur.push(c); esc = false; }
        else if c == '\\' { esc = true; }
        else if c == ':' { out.push(std::mem::take(&mut cur)); }
        else { cur.push(c); }
    }
    out.push(cur);
    out
}
fn wifi_online() -> bool {
    std::process::Command::new("nmcli").args(["-t", "-f", "STATE", "general"]).output().ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("connected")).unwrap_or(false)
}

/// Live USB system audio outputs (PipeWire/Pulse sinks) via pactl: (sink name, friendly label,
/// is_default). This is the SYSTEM output every app uses — including the WebKit video/embed sound —
/// not just Anarchia's own cpal device. Empty off Linux / when pactl isn't there.
pub fn audio_sinks() -> Vec<(String, String, bool)> {
    let default = std::process::Command::new("pactl").arg("get-default-sink").output().ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    // Friendly descriptions: parse `pactl list sinks` for Name:/Description: pairs.
    let mut desc: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Ok(o) = std::process::Command::new("pactl").args(["list", "sinks"]).output() {
        let s = String::from_utf8_lossy(&o.stdout);
        let mut name = String::new();
        for l in s.lines() {
            let t = l.trim();
            if let Some(n) = t.strip_prefix("Name: ") { name = n.to_string(); }
            else if let Some(d) = t.strip_prefix("Description: ") { if !name.is_empty() { desc.insert(name.clone(), d.to_string()); } }
        }
    }
    let Ok(o) = std::process::Command::new("pactl").args(["list", "short", "sinks"]).output() else { return vec![] };
    String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| {
        let name = l.split('\t').nth(1)?.to_string();
        let label = desc.get(&name).cloned().unwrap_or_else(|| name.clone());
        let is_def = name == default;
        Some((name, label, is_def))
    }).collect()
}
/// Set the system default output and move any playing streams onto it (so embeds follow immediately).
pub fn set_audio_sink(name: &str) {
    let _ = std::process::Command::new("pactl").args(["set-default-sink", name]).status();
    if let Ok(o) = std::process::Command::new("pactl").args(["list", "short", "sink-inputs"]).output() {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some(id) = l.split('\t').next().filter(|s| !s.is_empty()) {
                let _ = std::process::Command::new("pactl").args(["move-sink-input", id, name]).status();
            }
        }
    }
}

/// Turn an identity label the user typed into a safe folder name, unique within `base/identities`.
fn identity_slug(base: &Path, label: &str) -> String {
    let mut s: String = label.trim().to_lowercase().chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while s.contains("--") { s = s.replace("--", "-"); }
    let s = s.trim_matches('-').to_string();
    let base_slug = if s.is_empty() { "identity".to_string() } else { s };
    let dir = base.join("identities");
    let mut name = base_slug.clone();
    let mut n = 2;
    while dir.join(&name).exists() { name = format!("{base_slug}-{n}"); n += 1; }
    name
}

/// Existing identities: their folder names under `base/identities`. Off the live USB the first
/// identity made on a device lives in `base` itself (where it always did): that one is "".
fn list_identities(base: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(base.join("identities")).into_iter().flatten().flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false)
            && reaper_node::state::vault_exists(&e.path()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    if !is_live() && reaper_node::state::vault_exists(base) { v.insert(0, String::new()); }
    v
}
/// The folder of identity `slug` ("" = the device's first identity, in `base` itself).
fn identity_dir(base: &Path, slug: &str) -> PathBuf { if slug.is_empty() { base.to_path_buf() } else { base.join("identities").join(slug) } }
/// The name the identity list shows: its display name (saved when it was last unlocked here), else the folder name.
fn identity_label(base: &Path, slug: &str) -> String {
    let saved = std::fs::read_to_string(identity_dir(base, slug).join(IDENTITY_LABEL)).ok().map(|s| s.trim().chars().take(64).collect::<String>()).filter(|s| !s.is_empty());
    saved.unwrap_or_else(|| if slug.is_empty() { tr("My identity").to_string() } else { slug.to_string() })
}
const IDENTITY_LABEL: &str = "identity-label";
/// Identities deleted from this device, removed when the app next starts (the closing run may still
/// have its files open). One folder per line.
const PENDING_DELETE: &str = "pending-delete";
fn delete_pending_identities(base: &Path) {
    let Ok(list) = std::fs::read_to_string(base.join(PENDING_DELETE)) else { return };
    for line in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let dir = PathBuf::from(line);
        if dir == base {
            // The device's first identity lives in the base folder itself: everything but the other identities.
            for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
                let n = e.file_name();
                if n == "identities" || n == PENDING_DELETE { continue; }
                let p = e.path();
                let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            }
        } else if dir.starts_with(base.join("identities")) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    let _ = std::fs::remove_file(base.join(PENDING_DELETE));
}

/// Settings > My Account > delete this identity: the confirmation dialog.
pub struct IdDelete {
    /// Also wipe it from the cloud (only offered with cloud storage).
    pub everywhere: bool,
    pub name: String, pub pass: String, pub sure: bool,
    /// How long friends keep its messages (index into `KEEP_CHOICES`).
    pub keep: usize,
    /// Pressed Delete once: the button now asks again.
    pub armed: bool,
    pub err: String,
    pub result: Arc<Mutex<Option<Result<usize, String>>>>, pub running: bool,
}
pub const KEEP_CHOICES: [(u64, &str); 6] = [(0, "Right away"), (3600, "1 hour"), (86_400, "1 day"), (3 * 86_400, "3 days"), (7 * 86_400, "7 days"), (30 * 86_400, "30 days")];
fn live_has_identities(base: &Path) -> bool { !list_identities(base).is_empty() }

/// Build stamp of the live USB (date + git hash), written into the ISO by build-iso.sh. Shown on the
/// unlock screen so it's obvious at a glance which build is actually running. None off the ISO.
pub fn live_build_stamp() -> Option<String> {
    for p in ["/etc/anarchia-build", "/opt/anarchia/BUILD"] {
        if let Ok(s) = std::fs::read_to_string(p) { let s = s.trim().to_string(); if !s.is_empty() { return Some(s); } }
    }
    None
}

/// The app used to be called Reaper. Move the old data folder (vault, Tor state, cache) to the new
/// name once, the first time Anarchia starts. If both exist, the new one wins and the old one is left alone.
fn migrate_data_dir(new: &Path) {
    let old = data_base().join(if cfg!(windows) { "Reaper" } else { "reaper" });
    if new.exists() || !(old.join("reaper.vault").exists() || old.join("anarchia.vault").exists()) { return; }
    if std::fs::rename(&old, new).is_err() {
        // A different drive or a locked file: copy instead and keep the original as a backup.
        if copy_dir(&old, new).is_ok() { let _ = std::fs::write(old.join("MOVED-TO-ANARCHIA.txt"), format!("This data was copied to {}\n", new.display())); }
    }
}
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() { copy_dir(&e.path(), &target)?; } else { std::fs::copy(e.path(), target)?; }
    }
    Ok(())
}

/// Message rows drawn at once / added per scroll-up.
pub const MSG_PAGE: usize = 60;

fn node_call_ringing(app: &App) -> bool {
    app.be.as_ref().and_then(|b| b.node.call_info()).map_or(false, |c| matches!(c.stage, CallStage::Ringing { incoming: true }))
}

pub fn color_for(id: &PublicId) -> Color32 {
    let h = (id.0[0] as f32 * 256.0 + id.0[1] as f32) / 65535.0;
    egui::ecolor::Hsva::new(h, 0.45, 0.62, 1.0).into()
}
pub fn is_ping(body: &str, name: &str) -> bool { reaper_node::mentions(body, name) }
pub fn hexid(id: &PublicId) -> String { id.0.iter().map(|b| format!("{b:02x}")).collect() }

impl App {
    fn new(cc: &eframe::CreationContext, rt: Arc<tokio::runtime::Runtime>) -> Self {
        *REPAINT.lock().unwrap() = Some(cc.egui_ctx.clone());
        let mut app = Self::fresh(&cc.egui_ctx, rt);
        // Phones: the app was closed but its engine kept running: pick it up again (no unlock).
        let kept = KEPT.lock().unwrap().take();
        if let Some(k) = kept {
            app.mixer_slot = k.mixer_slot; app.play_slot = k.play_slot; app.remote_screen = k.remote_screen; app.remote_cam = k.remote_cam;
            app.cloud_nag_done = true; // (the same session: it was offered when the app was unlocked)
            let Backend { node, events, tor, http } = k.be;
            app.finish_unlock(node, events, tor, http);
        }
        // (A saved passphrase opens its identity once it's picked from the list: see choose_identity.)
        app
    }
    fn fresh(ctx: &egui::Context, rt: Arc<tokio::runtime::Runtime>) -> Self {
        let dir = data_dir();
        delete_pending_identities(&dir);
        let prefs = prefs::Prefs::load(&dir);
        let browser_store = browser::BrowserStore::load(&dir);
        i18n::set_lang(&prefs.language);
        i18n::install_fonts(ctx);
        theme::apply(ctx, prefs.appearance.accent, prefs.appearance.ui_scale);
        let settings = Settings::defaults(dir.clone());
        // `dir` is the base that holds identities/<name> (and, off the live USB, the device's first
        // identity itself). With no identities yet, go straight to Create (which offers Drive/Dropbox
        // and a passphrase); otherwise the identity list comes first, every time.
        let start_gate = if live_has_identities(&dir) { Gate::Pick } else { Gate::Create };
        Self {
            rt, ctx: ctx.clone(), data_dir: dir.clone(), prefs,
            gate: start_gate,
            u_name: String::new(), u_pass: String::new(), u_pass2: String::new(), u_err: String::new(), u_sync: String::new(), u_auto_backup: true,
            live_base: Some(dir), id_name: String::new(), relaunch: false, del: None,
            disp_modes: vec![], disp_saved: None, disp_loaded: false, wifi: LiveWifi::default(),
            audio_sinks: vec![], audio_loaded: false,
            browser_tabs: Vec::new(), browser_active: 0, browser_open_tab: None, browser_close_tab: None,
            browser_rect: None, browser_url: String::new(), browser_cookies: true, browser_js: true,
            browser_proxy: Arc::new(Mutex::new(None)), tor_client: Default::default(), ports: Default::default(), media: Default::default(), discord: Default::default(), onion_ask: None,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            files: Default::default(),
            browser_store, browser_panel: BrowserPanel::None, browser_drag: None, browser_last_visit: None,
            show_tor_log: false, log_all: false, incoming: Incoming::default(), be: None,
            view: View::Friends, tab: Tab::Online, search: String::new(), input: String::new(),
            contacts: vec![], servers: vec![], chat: vec![], dirty: true, last_refresh: Instant::now(),
            cards: HashMap::new(), images: Default::default(), videos: HashMap::new(), fullscreen: None, group_pick: Default::default(), group_name: String::new(), open_thread: None, thread_title: String::new(), thread_body: String::new(), new_thread: false, srv_community: false, srv_anarchy: false, srv_limit: String::new(), new_channel_thread: false, new_channel_repo: false, web_player: None, web_rect: None, web_seen: Instant::now(), web_request: None, msg_window: MSG_PAGE, scroll_fix: None, pending_offset: None, jump_to: None, highlight: None,
            last_channel: None, search_open: false, search_q: String::new(), search_all: false, search_hits: vec![], search_ran: String::new(), translator: None, prefs_saved_translate: (true, None), prefs_pushed: String::new(), shown_original: Default::default(), typing: HashMap::new(),
            my_name: String::new(), my_bio: String::new(), my_pronouns: String::new(), my_tag: String::new(), my_status: Status::Online, profile_msg: String::new(),
            my_card: Default::default(), my_card_edit: Default::default(), my_avatar_key: None, my_banner_key: None, pics: HashMap::new(), pop: None,
            settings_snapshot: format!("{settings:?}"), settings, show_settings: false, settings_tab: ui_settings::STab::Account,
            invite_pass: String::new(), invite_str: String::new(), invite_err: String::new(), invite_reusable: false, invite_ttl: 15 * 60, invite_label: String::new(), confirm_delete: None,
            paste: String::new(), paste_pass: String::new(), paste_msg: String::new(),
            add_result: Arc::new(Mutex::new(None)), adding: false, safety_for: None, modal: Modal::None, flash: Default::default(),
            srv_name: String::new(), srv_icon: None, srv_import: String::new(), srv_pass: String::new(), srv_msg: String::new(), srv_history: false, srv_export: String::new(), new_channel: String::new(), new_channel_voice: false, home_icon: None, keyboard_shown: false, exp: Default::default(), imp: Default::default(), picking: None, bg_saved: Instant::now() - Duration::from_secs(55), settings_page_open: false, insets: Default::default(), insets_at: Instant::now() - Duration::from_secs(9), pane: Pane::Nav, pane_view: None, keyboard_off_since: None, invite_pick: Default::default(), signin_req: None, signin_view: None, signin_sticky: false, web_cmd: Default::default(), signin_done_for: String::new(), qr_join: Default::default(), link_info: Default::default(), link_paste: String::new(), inbox_pings_only: false, group_tex: HashMap::new(), att_seen: HashMap::new(), notice_skip: Default::default(), notice_busy: Default::default(), ping_busy: Default::default(), cloud_nag_done: false, cloud_nag_never: false, offer_comments: false, comment_offer_never: false, sp_name: String::new(), sp_pic: None, reply_to: None, editing: None, thread_lock_kind: 0, thread_pass: String::new(), unlock_pass: String::new(), srv_tab: 0, role_edit: None, cat_name: String::new(), collapsed_cats: Default::default(), srv_file: None, srv_file_cloud: true, srv_caption: String::new(), auto_fetched: Default::default(), auto_fetched_cloud: Default::default(), srv_tray: Vec::new(),
            keys: cloud_keys(), backup_confirm: None, backup_ack: false,
            backup_msg: Default::default(), link_msg: Default::default(), linking: Default::default(),
            pw_old: String::new(), pw_new: String::new(), pw_new2: String::new(), pw_msg: String::new(),
            tr_pass: String::new(), tr_string: String::new(), tr_code: String::new(), tr_msg: String::new(), tr_link: false, csi: Default::default(), pending_cloud: None, cs_asking: false, cs_pass: String::new(), mic_check_at: Instant::now(),
            call_audio: None, group_audio: None, mixer_slot: Default::default(), share: None, share_sources: vec![], remote_screen: Default::default(), remote_cam: Default::default(), cam_tex: None, camera: None, cam_preview_tex: None, cam_test: None, cameras: vec![], screen_tex: None, play_slot: Default::default(),
            call_msg: String::new(), call_msg_at: Instant::now(), mic_test: None, mic_test_gain: Arc::new(media::AtomicF32::new(1.0)),
            games: media::GameDetector::new(), last_game_check: Instant::now() - Duration::from_secs(60), running_apps: vec![], add_game_exe: String::new(), add_game_name: String::new(),
            opening: None, wallpaper_next: None,
            unread_total: 0, wallpaper: None, #[cfg(not(any(target_os = "android", target_os = "ios")))] world: None, skin_tex: None, #[cfg(not(any(target_os = "android", target_os = "ios")))] world_ui: Default::default(), #[cfg(windows)] tray: None, #[cfg(windows)] tray_tried: false, quit: false, srv_tex: HashMap::new(), remember_pass: false, pass_saved: false, auto_unlock: false, auto_used: false,
        }
    }

    fn node_config(&self, fetcher: Arc<LateFetcher>, http: Arc<LateHttp>) -> NodeConfig {
        let ctx = self.ctx.clone();
        // Phones: notifications straight from the engine while the app is in the background (Android
        // stops drawing it then, so the screen's own notification code doesn't run).
        let on_notify: Option<Arc<dyn Fn(&str, &str, bool) + Send + Sync>> = if cfg!(target_os = "android") {
            Some(Arc::new(|t: &str, b: &str, _ping: bool| { if !on_screen() { platform::system_notify(t, b); } }))
        } else { None };
        let _ = ctx;
        // (Through REPAINT: on phones the screen can close and open again around the same engine.)
        NodeConfig { fetcher: Some(fetcher), on_event: Some(Arc::new(|| { if let Some(c) = REPAINT.lock().unwrap().as_ref() { c.request_repaint(); } })), on_notify, web: Some(http.clone()), backup_reader: Some(CloudReader::new(http)), ..Default::default() }
    }

    /// Unlock (or create) the encrypted data file right away (so a wrong passphrase fails instantly), then bootstrap Tor in the background.
    fn unlock(&mut self) {
        self.u_err.clear();
        if self.gate == Gate::Create {
            if self.u_name.trim().is_empty() || self.u_name.chars().count() > reaper_core::identity::MAX_NAME { self.u_err = tr("Pick a display name (1-15 characters).").into(); return; }
            if self.u_pass.chars().count() < 8 { self.u_err = tr("Use a passphrase of at least 8 characters. It encrypts your keys and messages on this computer.").into(); return; }
            if self.u_pass != self.u_pass2 { self.u_err = tr("The two passphrases don't match.").into(); return; }
            // Live USB: a new account goes into its own identity folder (named from the display name).
            let name = self.u_name.trim().to_string();
            self.ensure_live_identity_dir(&name);
        }
        let late = LateTransport::new();
        let fetcher = LateFetcher::new();
        let http = LateHttp::new(); // cloud backups: nothing reaches a provider until Tor is up
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
        let cfg = self.node_config(fetcher.clone(), http.clone());
        // On a thread of its own: stretching the passphrase and reading everything takes a moment.
        let (tx, rx) = std::sync::mpsc::channel();
        let (dir, pass, name, l, rt, ctx) = (self.data_dir.clone(), self.u_pass.clone(), self.u_name.trim().to_string(), late.clone(), self.rt.clone(), self.ctx.clone());
        let r = std::thread::Builder::new().name("unlock".into()).spawn(move || {
            let _enter = rt.enter(); // Node::open spawns its background tasks
            let _ = tx.send(Node::open(&dir, &pass, &name, l, in_rx, cfg));
            ctx.request_repaint();
        });
        if let Err(e) = r { self.u_err = e.to_string(); return; }
        self.opening = Some(Opening { rx, late, fetcher, http, in_tx, auto: self.auto_used });
    }

    /// The identity that's being opened: is it ready?
    fn poll_unlock(&mut self) {
        let Some(o) = &self.opening else { return };
        let r = match o.rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => { self.opening = None; self.u_err = tr("Opening it failed. Try again.").into(); return; }
        };
        let Some(Opening { late, fetcher, http, in_tx, auto, .. }) = self.opening.take() else { return };
        let _enter = self.rt.enter();
        let (node, events) = match r {
            Ok(x) => x,
            Err(e) => {
                let bad = matches!(e, reaper_node::NodeError::Vault(reaper_node::VaultError::BadPassphrase));
                // The saved one doesn't work (changed on another device?): forget it, ask.
                if bad && auto { saved_pass::forget(&self.data_dir); self.pass_saved = false; self.remember_pass = false; self.u_pass.clear(); self.u_err = tr("The passphrase saved on this device didn't work (it was forgotten). Type it to unlock.").into(); return; }
                self.u_err = if bad { tr("Wrong passphrase.").into() } else { e.to_string() };
                return;
            }
        };
        // "Remember my passphrase on this device": keep it in the system's secret store (or stop).
        // Never on the live USB — there is no saved login there, so the stick is useless without the passphrase.
        if is_live() {
            self.remember_pass = false;
        } else if self.remember_pass && auto && self.pass_saved {
            // It came from there.
        } else if self.remember_pass {
            match saved_pass::save(&self.data_dir, &self.u_pass) { Ok(()) => self.pass_saved = true, Err(e) => self.toast(format!("{}: {e}", tr("Couldn't save the passphrase on this device"))) }
        } else if self.pass_saved { saved_pass::forget(&self.data_dir); self.pass_saved = false; }
        if self.gate == Gate::Create { node.set_auto_backup_new(self.u_auto_backup); }
        // Made from "Sign in with your cloud": that cloud is linked from the start.
        if let Some(l) = self.pending_cloud.take() { node.set_cloud_link(Some(l)); }
        let tor = self.spawn_tor(&node, late, fetcher, http.clone(), in_tx);
        self.finish_unlock(node, events, tor, http);
    }

    /// Bootstrap Tor in the background for `node` (its transport, link previews, cloud calls).
    fn spawn_tor(&self, node: &Node, late: Arc<LateTransport>, fetcher: Arc<LateFetcher>, http: Arc<LateHttp>, in_tx: tokio::sync::mpsc::Sender<reaper_node::BoxIo>) -> Arc<Mutex<TorStatus>> {
        applog::push(applog::Source::Tor, "Starting Tor…");
        let tor = Arc::new(Mutex::new(TorStatus::Starting));
        {
            let (tor2, node2, dir, ctx, http2, proxy, share) = (tor.clone(), node.clone(), self.data_dir.clone(), self.ctx.clone(), http.clone(), self.browser_proxy.clone(), self.tor_client.clone());
            self.rt.spawn(async move {
                match TorTransport::start(&dir).await {
                    Ok((t, mut rx)) => {
                        fetcher.set(Arc::new(TorHttpFetcher::new(t.client())));
                        http2.set(Arc::new(TorHttp::new(t.client())));
                        *share.lock().unwrap() = Some(t.client());
                        // Start the SOCKS bridge so the in-app media browser can route through Tor.
                        if proxy.lock().unwrap().is_none() {
                            match reaper_tor::socks::start(t.client()).await {
                                Ok(port) => { *proxy.lock().unwrap() = Some(port); applog::push(applog::Source::Tor, format!("Media browser proxy on 127.0.0.1:{port}")); }
                                Err(e) => applog::push_level(applog::Source::Tor, applog::Level::Error, format!("Media browser proxy failed: {e}")),
                            }
                        }
                        let onion = reaper_node::Transport::onion(&*t);
                        late.set(t);
                        applog::push(applog::Source::Tor, format!("Tor is ready. Onion service: {onion}"));
                        *tor2.lock().unwrap() = TorStatus::Ready(onion);
                        node2.transport_ready();
                        ctx.request_repaint();
                        while let Some(io) = rx.recv().await { if in_tx.send(io).await.is_err() { break; } }
                    }
                    Err(e) => { applog::push_level(applog::Source::Tor, applog::Level::Error, format!("Tor failed to start: {e}")); *tor2.lock().unwrap() = TorStatus::Failed(e.to_string()); ctx.request_repaint(); }
                }
            });
        }
        tor
    }

    /// Open an account that came from elsewhere (an import) with `pass`, then start Tor.
    pub fn open_from_bundle(&mut self, bundle: TransferBundle, pass: &str, link: Option<CloudLink>) {
        self.ensure_live_identity_dir("account"); // live USB: an imported/cloud account gets its own folder
        let late = LateTransport::new();
        let fetcher = LateFetcher::new();
        let http = LateHttp::new();
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
        let cfg = self.node_config(fetcher.clone(), http.clone());
        let _enter = self.rt.enter();
        match Node::open_from_transfer(&self.data_dir, pass, bundle, late.clone(), in_rx, cfg) {
            Ok((node, events)) => {
                if let Some(l) = link { node.set_cloud_link(Some(l)); }
                let tor = self.spawn_tor(&node, late, fetcher, http.clone(), in_tx);
                self.finish_unlock(node, events, tor, http);
            }
            Err(e) => self.u_err = e.to_string(),
        }
    }

    /// New device: start Tor and pull the account from the old device.
    fn start_receive(&mut self) {
        if self.incoming.running { return; }
        self.u_err.clear();
        let s = self.u_sync.trim().to_string();
        if !reaper_core::sync::is_transfer_string(&s) { self.u_err = tr("That isn't an Anarchia account-transfer string.").into(); return; }
        self.ensure_live_identity_dir("account"); // live USB: the linked account gets its own folder
        self.incoming = Incoming { running: true, ..Default::default() };
        let (code, status, bundle, slot, dir, ctx) = (self.incoming.code.clone(), self.incoming.status.clone(), self.incoming.bundle.clone(), self.incoming.tor.clone(), self.data_dir.clone(), self.ctx.clone());
        *status.lock().unwrap() = tr("Connecting to Tor…").into();
        self.rt.spawn(async move {
            let set = |m: String| { *status.lock().unwrap() = m; ctx.request_repaint(); };
            let (t, rx) = match TorTransport::start(&dir).await { Ok(x) => x, Err(e) => { set(format!("{}: {e}", tr("Tor failed"))); return; } };
            set(tr("Reaching your other device over Tor…").into());
            let code2 = code.clone();
            let ctx2 = ctx.clone();
            tokio::spawn(async move { for _ in 0..600 { if code2.lock().unwrap().is_some() { ctx2.request_repaint(); break; } tokio::time::sleep(Duration::from_millis(200)).await; } });
            match reaper_node::receive_transfer(t.clone(), &s, code).await {
                Ok(b) => { *bundle.lock().unwrap() = Some(b); *slot.lock().unwrap() = Some((t, rx)); set(tr("Account received. Choose a passphrase for this device.").into()); }
                Err(e) => set(format!("{}: {e}", tr("Transfer failed"))),
            }
        });
    }

    fn finish_receive(&mut self) {
        self.u_err.clear();
        if self.u_pass.chars().count() < 8 { self.u_err = tr("Use a passphrase of at least 8 characters. It encrypts your keys and messages on this computer.").into(); return; }
        if self.u_pass != self.u_pass2 { self.u_err = tr("The two passphrases don't match.").into(); return; }
        let Some(bundle) = self.incoming.bundle.lock().unwrap().take() else { return };
        let Some((t, mut rx)) = self.incoming.tor.lock().unwrap().take() else { return };
        let fetcher = LateFetcher::new();
        let http = LateHttp::new();
        fetcher.set(Arc::new(TorHttpFetcher::new(t.client())));
        http.set(Arc::new(TorHttp::new(t.client())));
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
        let cfg = self.node_config(fetcher, http.clone());
        let _enter = self.rt.enter();
        let onion = reaper_node::Transport::onion(&*t);
        match Node::open_from_transfer(&self.data_dir, &self.u_pass, bundle, t, in_rx, cfg) {
            Ok((node, events)) => {
                self.rt.spawn(async move { while let Some(io) = rx.recv().await { if in_tx.send(io).await.is_err() { break; } } });
                node.transport_ready(); // tells friends and servers the new address
                self.finish_unlock(node, events, Arc::new(Mutex::new(TorStatus::Ready(onion))), http);
            }
            Err(e) => self.u_err = e.to_string(),
        }
    }

    fn finish_unlock(&mut self, node: Node, events: tokio::sync::mpsc::UnboundedReceiver<Event>, tor: Arc<Mutex<TorStatus>>, http: Arc<LateHttp>) {
        if let Some(link) = node.cloud_link() { install_store(&node, &link, &self.keys, http.clone()); }
        { let (a, p) = node.cloud_limits(); reaper_cloud::meter::set_limits(a, p); }
        // Phones: the background check's list, now and every 15 s (whether or not the screen is drawn).
        // (iOS keeps the node too, for its foreground/background hooks; write_bg_list is a no-op there
        // until the iOS background refresh task lands.)
        if cfg!(any(target_os = "android", target_os = "ios")) {
            *BG_NODE.lock().unwrap() = Some(node.clone());
            write_bg_list(&node);
            static LOOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !LOOP.swap(true, std::sync::atomic::Ordering::SeqCst) {
                // (Reads whichever identity is open now: after a log out it's a different one, or none.)
                self.rt.spawn(async move { loop { tokio::time::sleep(Duration::from_secs(15)).await; let n = BG_NODE.lock().unwrap().clone(); if let Some(n) = n { write_bg_list(&n); } } });
            }
            // Stay connected after the screen closes (a foreground service keeps the process).
            platform::keep_running(self.prefs.keep_running);
            // Once: ask Android to leave the connection alone while the phone is idle (its own dialog).
            if self.prefs.keep_running && !self.prefs.battery_asked && !platform::battery_unrestricted() {
                self.prefs.battery_asked = true; self.prefs.save(&self.data_dir);
                platform::ask_battery_unrestricted();
            }
        }
        if let Some(rx) = node.take_voice_rx() { media::spawn_voice_receiver(&self.rt, rx, self.mixer_slot.clone()); }
        if let Some(rx) = node.take_media_rx() { media::spawn_receiver(&self.rt, rx, self.play_slot.clone(), self.remote_screen.clone(), self.remote_cam.clone(), self.ctx.clone()); }
        let p = node.my_profile();
        self.my_name = p.username; self.my_bio = p.bio; self.my_tag = node.my_tag(); self.my_pronouns = node.pronouns(node.my_id());
        // The identity list shows this name (not on the live USB: nothing readable is left on the stick).
        if !is_live() { let _ = std::fs::write(self.data_dir.join(IDENTITY_LABEL), &self.my_name); }
        self.my_card = node.my_card(); self.my_card_edit = self.my_card.clone();
        self.refresh_my_pics(&node);
        self.settings = node.settings(); self.my_status = self.settings.status;
        // The app's own settings as this account last had them (on another device, or before this
        // device was set up from my cloud), if they're newer than this device's.
        if let Some((at, shared)) = node.app_prefs() {
            if at > self.prefs.synced_at { self.prefs.take_shared(&shared); self.prefs.synced_at = at; self.prefs.save(&self.data_dir); }
        }
        self.prefs_saved_translate = (self.prefs.translate, self.prefs.translate_to.clone());
        self.prefs_pushed.clear();
        // The pre-unlock language/appearance (prefs file) wins if the vault has defaults.
        if self.settings.language != self.prefs.language && self.settings.language == "en" { self.settings.language = self.prefs.language.clone(); }
        self.settings_snapshot = String::new();
        self.u_pass.clear(); self.u_pass2.clear(); self.u_sync.clear();
        let fetch = Arc::new(translate::TorFetch { http: http.clone() as Arc<dyn reaper_node::backup::Http>, rt: self.rt.handle().clone() });
        self.translator = Some(translate::Translator::new(self.data_dir.join("models"), fetch, self.ctx.clone()));
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        { self.world = Some(world::World::new(&self.data_dir, node.clone(), http.clone(), self.rt.handle().clone(), self.ctx.clone())); }
        self.be = Some(Backend { node, events, tor, http });
        self.dirty = true;
    }

    pub fn node(&self) -> Option<Node> { self.be.as_ref().map(|b| b.node.clone()) }
    pub fn tor_status(&self) -> TorStatus { self.be.as_ref().map(|b| b.tor.lock().unwrap().clone()).unwrap_or(TorStatus::Starting) }
    pub fn toast(&self, s: impl Into<String>) { *self.flash.lock().unwrap() = s.into(); }
    pub fn set_call_msg(&mut self, s: String) { self.call_msg = s; self.call_msg_at = Instant::now(); }

    /// Camera on/off in the current call.
    pub fn toggle_camera(&mut self, node: &Node) {
        if self.camera.take().is_some() {
            self.cam_preview_tex = None;
            let n = node.clone();
            self.rt.spawn(async move { n.set_sharing(reaper_core::call::Track::Video, false).await; });
            return;
        }
        self.cam_test = None; // only one thing can hold the camera
        match media::Camera::start(Some(node), self.prefs.camera.as_deref(), self.ctx.clone()) {
            Ok(c) => { self.camera = Some(c); let n = node.clone(); self.rt.spawn(async move { n.set_sharing(reaper_core::call::Track::Video, true).await; }); }
            Err(e) => self.toast(format!("{}: {e}", tr("Camera"))),
        }
    }

    fn pump(&mut self) {
        let Some(be) = self.be.as_mut() else { return };
        let node = be.node.clone();
        let mut notices = vec![];
        while let Ok(e) = be.events.try_recv() {
            if !matches!(e, Event::Social) { self.dirty = true; }
            match e {
                Event::Typing(id) => { self.typing.insert(id, Instant::now()); }
                Event::Notify { title, body, ping, from } => notices.push((title, body, ping, from.map(|f| node.ping_sound(f)))),
                Event::Call(CallEvent::Ended(_, why)) => { self.call_msg = why; self.call_msg_at = Instant::now(); }
                // Moved (not linked): this device no longer has the account.
                Event::SettingsChanged => {
                    // Changed on another of my devices.
                    // (An empty snapshot: the next frame's save_settings writes the plain prefs file too,
                    // which the lock screen reads.)
                    self.settings = node.settings(); self.settings_snapshot.clear();
                    i18n::set_lang(&self.settings.language);
                    theme::apply(&self.ctx, self.settings.appearance.accent, self.settings.appearance.ui_scale);
                }
                Event::Transfer => { if node.transfer_stage() == Some(reaper_node::TransferStage::Done) && !node.transfer_is_link() { self.after_transfer_out(); return; } }
                _ => {}
            }
        }
        if !notices.is_empty() { self.notify(notices); }
        if self.dirty || self.last_refresh.elapsed() > Duration::from_secs(1) {
            self.dirty = false;
            self.last_refresh = Instant::now();
            self.contacts = node.contacts();
            self.servers = node.servers();
            let focused = self.ctx.input(|i| i.focused);
            match self.view {
                View::Dm(id) => {
                    self.chat = node.messages(id);
                    // Looking at the conversation with the window focused = read.
                    if focused && self.chat.iter().any(|m| !m.outgoing && !m.seen) { let n = node.clone(); self.rt.spawn(async move { n.mark_read(id).await; }); }
                }
                View::Server(s, c) => {
                    if focused && self.servers.iter().find(|x| x.id == s).map_or(false, |x| x.channels.iter().any(|(ch, n)| ch.id == c && *n > 0) || x.mentions > 0) { node.mark_channel_read(s, c); }
                    if !self.servers.iter().any(|x| x.id == s) { self.view = View::Friends; }
                }
                _ => {}
            }
            // Unread total for the window title: unmuted DMs + pings + requests + unmuted servers.
            let dm: usize = self.contacts.iter().filter(|c| !c.blocked).map(|c| if c.muted { c.mentions } else { c.unread }).sum();
            let req = self.contacts.iter().filter(|c| c.request == reaper_node::FriendState::Incoming).count();
            let srv: usize = self.servers.iter().map(|s| if s.muted { s.mentions } else { s.unread.max(s.mentions) }).sum();
            let total = dm + req + srv;
            if total != self.unread_total {
                self.unread_total = total;
                let title = if total > 0 { format!("({total}) Anarchia") } else { "Anarchia".into() };
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
            }
        }
        if let Some(r) = self.add_result.lock().unwrap().take() {
            self.adding = false;
            self.paste_msg = match r { Ok(n) => { self.paste.clear(); self.paste_pass.clear(); trf("Friend request sent to {name}. You can chat once they accept.", &[("name", &n)]) }, Err(e) => e };
            self.dirty = true;
        }
        self.sync_call(&node);
        self.sync_voice(&node);
        // Game activity (only looked at when sharing is on).
        if self.settings.activity_sharing && self.last_game_check.elapsed() > Duration::from_secs(15) {
            self.last_game_check = Instant::now();
            let g = self.games.detect(&self.settings.custom_games);
            node.set_activity(g);
        }
    }

    /// Closing the window puts Anarchia in the notification area; "Exit" there ends it. True = the
    /// window is away (nothing to draw; `pump` keeps sounds, calls and voice going).
    #[cfg(windows)]
    fn in_tray(&mut self, ctx: &egui::Context, frame: &eframe::Frame) -> bool {
        if !self.tray_tried {
            self.tray_tried = true;
            // The VM and the live USB have no desktop to come back from.
            if !is_live() && std::env::var_os("ANARCHIA_KIOSK").map_or(true, |v| v.is_empty()) {
                use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                if let Ok(RawWindowHandle::Win32(h)) = frame.window_handle().map(|h| h.as_raw()) { self.tray = tray::Tray::new(h.hwnd.get(), &data_dir(), app_icon(), ctx.clone()); }
            }
        }
        let ringing = node_call_ringing(self) && self.my_status != Status::DoNotDisturb;
        let Some(t) = self.tray.as_mut() else { return false };
        if t.poll() { self.quit = true; ctx.send_viewport_cmd(egui::ViewportCommand::Close); return false; }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quit && !self.relaunch {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            t.hide();
            // Nobody is watching: videos stop.
            self.web_player = None; self.videos.clear(); self.fullscreen = None;
        }
        // Somebody calls: the window comes back, to answer.
        if t.away() && ringing { t.show(); }
        t.away()
    }

    /// Flash the taskbar / play a sound for things the user should notice.
    /// `items`: title, body, ping, and the sender's own sound (when it's from a person).
    fn notify(&mut self, items: Vec<(String, String, bool, Option<reaper_node::PingSound>)>) {
        use reaper_node::PingSound;
        let focused = self.ctx.input(|i| i.focused);
        if self.my_status == Status::DoNotDisturb && !items.iter().any(|x| x.2) { return; }
        // The newest one decides the sound; people set to "no sound" don't flash or sound at all.
        let sound = items.last().and_then(|x| x.3.clone()).unwrap_or_default();
        let quiet = sound == PingSound::Off;
        if !focused && self.settings.notify.flash_taskbar && !quiet {
            let kind = if items.iter().any(|x| x.2) { egui::UserAttentionType::Critical } else { egui::UserAttentionType::Informational };
            self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(kind));
        }
        if self.settings.notify.sound && !quiet && (!focused || items.iter().any(|x| x.2)) {
            let dev = self.settings.voice.output_device.clone();
            match &sound { PingSound::Custom { data, .. } => match media::decode_clip(data) { Ok(c) => media::play_clip(dev, c), Err(_) => media::ding(dev) }, _ => media::ding(dev) }
        }
        if let Some((t, b, _, _)) = items.last() { if !focused || !matches!(self.view, View::Dm(_) | View::Server(..)) { self.toast(format!("{t}: {b}")); } }
        // Phones: a real notification while the app is in the background.
        // (Phones get theirs straight from the engine, see `on_notify`.)
        if !focused && !cfg!(target_os = "android") { for (t, b, _, _) in items.iter().rev().take(3) { platform::system_notify(t, b); } }
    }

    /// Audio started without the microphone because the permission wasn't given yet: has it been now?
    /// (Checked at most once a second.)
    fn mic_now_allowed(&mut self, error: Option<String>) -> bool {
        if !error.map_or(false, |e| e.contains(platform::MIC_WAIT)) { return false; }
        self.ctx.request_repaint_after(Duration::from_secs(1));
        if self.mic_check_at.elapsed() < Duration::from_secs(1) { return false; }
        self.mic_check_at = Instant::now();
        platform::mic_allowed(false)
    }
    /// Start/stop call audio to match the engine's call state.
    fn sync_call(&mut self, node: &Node) {
        let info = node.call_info();
        let active = info.as_ref().map_or(false, |c| c.stage == CallStage::Active);
        if active && self.call_audio.is_none() {
            let peer = info.as_ref().unwrap().peer;
            let a = media::CallAudio::start(node, &self.settings.voice, self.settings.user_volume(&hexid(&peer)), self.settings.screenshare.incoming_audio_volume);
            if let Some(e) = &a.error { self.set_call_msg(e.clone()); }
            *self.play_slot.lock().unwrap() = Some(a.playback());
            self.call_audio = Some(a);
        }
        // Phones: waiting for the microphone permission; once it's allowed, start the audio again.
        if active && self.mic_now_allowed(self.call_audio.as_ref().and_then(|a| a.error.clone())) {
            *self.play_slot.lock().unwrap() = None;
            self.call_audio = None; // restarted next frame, with the microphone
            self.call_msg.clear();
        }
        if !active && self.call_audio.is_some() {
            *self.play_slot.lock().unwrap() = None;
            self.call_audio = None;
            self.share = None;
            self.screen_tex = None;
            *self.remote_screen.frame.lock().unwrap() = None;
            *self.remote_screen.updated.lock().unwrap() = None;
            self.camera = None; self.cam_tex = None; self.cam_preview_tex = None;
            *self.remote_cam.frame.lock().unwrap() = None;
            *self.remote_cam.updated.lock().unwrap() = None;
        }
        // Not in a 1:1 call nor a voice channel / thread call any more: camera and screen share stop.
        if info.is_none() && node.voice_channel().is_none() && self.call_audio.is_none() && (self.camera.is_some() || self.share.is_some()) {
            self.camera = None; self.share = None; self.group_tex.clear();
        }
        let share_err = self.share.as_ref().and_then(|sh| sh.knobs.error.lock().unwrap().take());
        {
            if let Some(e) = share_err {
                self.set_call_msg(e);
                self.share = None;
                let n = node.clone();
                self.rt.spawn(async move { n.set_sharing(reaper_core::call::Track::Screen, false).await; n.set_sharing(reaper_core::call::Track::ScreenAudio, false).await; });
            }
        }
        if active { self.ctx.request_repaint_after(Duration::from_millis(100)); }
    }

    /// No cloud account linked yet: once per start, suggest Google Drive (dismissable for good).
    fn cloud_nag(&mut self, ctx: &egui::Context, node: &Node) {
        if self.cloud_nag_done || self.prefs.cloud_nag_off || node.cloud_link().is_some() || self.modal != Modal::None || self.view == View::Browser { return; }
        let mut open = true;
        let mut close = false;
        egui::Window::new(tr("Link Google Drive?")).open(&mut open).collapsible(false).resizable(false).default_width(420.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.label(tr("Recommended. Your own Google Drive lets friends get your messages while you're offline, lets you host servers, and makes your posts in big servers reach everyone through the cloud instead of connecting to lots of people one by one."));
            ui.label(egui::RichText::new(tr("Everything in it is encrypted; Google can't read it. You can link Dropbox instead, or change this any time in Settings > Cloud.")).small().color(DIM));
            ui.add_space(6.0);
            ui.checkbox(&mut self.cloud_nag_never, tr("Don't ask again"));
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(tr("Link Google Drive")).color(Color32::WHITE)).fill(accent())).clicked() {
                    self.show_settings = true; self.settings_tab = crate::ui_settings::STab::Cloud; self.settings_page_open = true; close = true;
                }
                if ui.button(tr("Not now")).clicked() { close = true; }
            });
        });
        if !open || close {
            self.cloud_nag_done = true;
            if self.cloud_nag_never { self.prefs.cloud_nag_off = true; self.prefs.save(&self.data_dir); }
        }
    }

    /// Shown once right after the user signs in with cloud storage: offer to turn ON cloud comments
    /// (which are OFF by default), with the account-name-leak warning. "Don't ask again" remembers.
    fn comment_offer(&mut self, ctx: &egui::Context, node: &Node) {
        if !self.offer_comments || self.prefs.comment_offer_off || self.modal != Modal::None { return; }
        // Nothing to offer if there's no cloud account or comments are already on.
        if node.cloud_link().is_none() || node.drive_comments_enabled() { self.offer_comments = false; return; }
        let mut open = true;
        let mut close = false;
        egui::Window::new(tr("Turn on cloud comments?")).open(&mut open).collapsible(false).resizable(false).default_width(440.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            ui.label(tr("Cloud comments let Anarchia leave pings, \"I joined\" / new-thread notices and friend requests as comments on cloud files, so they reach people who are offline — not only over Tor. They're OFF by default."));
            ui.add_space(4.0);
            ui.label(egui::RichText::new(tr("⚠ If you turn this on, your cloud account's NAME shows on every comment, to anyone who can open that file. Only turn it on if you signed in with an ALT / pseudonymous account.")).color(DND));
            ui.add_space(6.0);
            ui.checkbox(&mut self.comment_offer_never, tr("Don't ask again"));
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(tr("Turn on comments")).color(Color32::WHITE)).fill(accent())).clicked() {
                    node.set_drive_comments_enabled(true); close = true;
                }
                if ui.button(tr("Leave off (recommended)")).clicked() { close = true; }
            });
            ui.label(egui::RichText::new(tr("You can change this any time in Settings > Cloud backups.")).small().color(DIM));
        });
        if !open || close {
            self.offer_comments = false;
            if self.comment_offer_never { self.prefs.comment_offer_off = true; self.prefs.save(&self.data_dir); }
        }
    }

    /// Files dragged onto the window: send them in the open DM, or post them in the open server
    /// channel / thread (one file: the caption box; several: posted straight away).
    fn drop_files(&mut self, ctx: &egui::Context, node: &Node) {
        let importing = self.modal == Modal::ImportDiscord;
        let target = match self.view {
            View::Dm(id) => Some(Ok(id)),
            View::Server(s, c) => {
                let sv = self.servers.iter().find(|x| x.id == s);
                let forum = sv.and_then(|x| x.channels.iter().find(|ch| ch.0.id == c)).map_or(false, |ch| reaper_core::server::is_thread_channel(&ch.0.name));
                if forum || node.history_thread(s, c).is_some() || !node.may_post(s, c) { None } else { Some(Err((s, c))) }
            }
            _ => None,
        };
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering {
            let rect = ctx.screen_rect();
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop-overlay")));
            p.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
            let text = if importing { tr("Drop the exported files here") } else if target.is_some() { tr("Drop to upload") } else { tr("Open a chat, channel or thread to upload here") };
            p.text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(26.0), Color32::WHITE);
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).filter(|p| p.is_file()).collect());
        if dropped.is_empty() { return; }
        if self.modal == Modal::ImportDiscord { self.discord_add(dropped); return; }
        match target {
            None => self.toast(tr("Open a chat, channel or thread to upload files there.").to_string()),
            Some(Ok(id)) => { for p in dropped { self.send_file(node, id, p); } }
            Some(Err((s, c))) if dropped.len() == 1 => { self.srv_file = Some((s, c, dropped[0].clone())); self.srv_file_cloud = true; self.modal = Modal::PostFile; }
            Some(Err((s, c))) => {
                let (n, flash) = (node.clone(), self.flash.clone());
                self.rt.spawn(async move { for p in dropped { if let Err(e) = n.post_server_file(s, c, &p, "", false).await { *flash.lock().unwrap() = format!("{}: {e}", p.display()); } } });
            }
        }
    }

    /// Message search: this chat, or every DM and server channel. Click a result to jump to it.
    fn search_panel(&mut self, ui: &mut egui::Ui, node: &Node) {
        let here = match self.view { View::Dm(id) => Some(reaper_node::Place::Dm(id)), View::Server(s, c) => Some(reaper_node::Place::Channel(s, c)), _ => None };
        if here.is_none() { self.search_all = true; }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("🔍 {}", tr("Search"))).strong().color(BRIGHT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.small_button("✖").clicked() { self.search_open = false; } });
        });
        let r = ui.add(egui::TextEdit::singleline(&mut self.search_q).id(egui::Id::new("search-box")).hint_text(tr("Words to find")).desired_width(f32::INFINITY));
        if self.search_open && self.search_q.is_empty() && !r.has_focus() && self.search_hits.is_empty() { r.request_focus(); }
        ui.horizontal(|ui| {
            ui.add_enabled_ui(here.is_some(), |ui| { ui.radio_value(&mut self.search_all, false, tr("This chat")); });
            ui.radio_value(&mut self.search_all, true, tr("All chats"));
        });
        let scope = if self.search_all { None } else { here };
        let key = format!("{}|{:?}", self.search_q, scope);
        if key != self.search_ran { self.search_ran = key; self.search_hits = node.search(&self.search_q, scope, 300); self.discord_search(node, scope); }
        self.discord_search_ui(ui, node, scope);
        ui.separator();
        if self.search_q.trim().is_empty() { ui.label(egui::RichText::new(tr("Type to search your messages. Everything stays on this computer.")).small().color(DIM)); return; }
        ui.label(egui::RichText::new(trf("{n} results", &[("n", &self.search_hits.len().to_string())])).small().color(MUTED));
        let hits = self.search_hits.clone();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for h in hits {
                let place = match h.place {
                    reaper_node::Place::Dm(id) => format!("@ {}", self.contacts.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default()),
                    reaper_node::Place::Channel(s, c) => { let sv = self.servers.iter().find(|x| x.id == s); format!("{} · #{}", sv.map(|x| x.name.clone()).unwrap_or_default(), sv.and_then(|x| x.channels.iter().find(|ch| ch.0.id == c)).map(|ch| ch.0.name.clone()).or_else(|| node.history_thread(s, c).map(|t| t.name)).unwrap_or_default()) }
                };
                let resp = widgets::row_behind(ui, egui::Id::new(("hit", h.id)), |ui| {
                    egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&h.author_name).strong().color(BRIGHT));
                            ui.label(egui::RichText::new(widgets::when(h.sent_at)).small().color(DIM));
                        });
                        if self.search_all { ui.label(egui::RichText::new(&place).small().color(MUTED)); }
                        let snippet: String = h.body.chars().take(220).collect();
                        ui.label(egui::RichText::new(i18n::display(&snippet).into_owned()).color(TEXT));
                    });
                });
                if resp.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
                if resp.clicked() {
                    match h.place { reaper_node::Place::Dm(id) => self.open_dm(id), reaper_node::Place::Channel(s, c) => { self.view = View::Server(s, c); self.dirty = true; if reaper_core::history::discord_msg(&h.id).is_some() { node.history_jump(s, c, h.id); } else if node.history_detached(s, c) { node.history_latest(s, c); } } }
                    self.jump_to = Some(h.id);
                    self.highlight = Some((h.id, Instant::now()));
                }
                ui.add_space(4.0);
            }
        });
    }

    /// A play card for a video on a trusted site (YouTube, Vimeo, Twitch, ...). Clicking it plays
    /// the site's own player right here, like Discord. `title`/`thumb` come from the sender's
    /// preview if there is one; without one the card is built from the link alone (nothing is
    /// fetched until you press play).
    pub fn video_embed_card(&mut self, ui: &mut egui::Ui, key: FsKey, page_url: &str, site: &str, content: embed::Content, title: Option<&str>, thumb: Option<egui::TextureHandle>) {
        let w = ui.available_width().min(420.0);
        // Posts / reels / short videos are portrait; audio is just a bar.
        let audio = matches!(content, embed::Content::Remote { audio: true, .. } | embed::Content::File { audio: true, .. });
        let aspect = if audio { 0.0 } else if embed::tall_site(site) { 1.35 } else { 9.0 / 16.0 };
        let size = Vec2::new(w, w * 9.0 / 16.0);
        let active = self.web_player.as_ref().map_or(false, |p| p.key == key) || self.web_request.as_ref().map_or(false, |r| r.0 == key);
        egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(egui::Margin { left: 12.0, right: 12.0, top: 8.0, bottom: 10.0 }).stroke(egui::Stroke::new(1.0_f32, RAIL)).show(ui, |ui| {
            ui.set_width(w - 24.0);
            ui.label(egui::RichText::new(site).small().color(MUTED));
            if let Some(t) = title { ui.hyperlink_to(egui::RichText::new(t).strong().color(LINK), page_url); }
            let size = Vec2::new(w - 24.0, if audio { 54.0 } else { ((w - 24.0) * aspect).min(620.0) });
            let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
            if active {
                ui.painter().rect_filled(rect, 4.0, Color32::BLACK);
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, tr("Loading video…"), egui::FontId::proportional(13.0), MUTED);
                // Only show the web view while the whole card is on screen (it can't be clipped).
                if ui.clip_rect().contains_rect(rect) { self.web_rect = Some(rect); }
                self.web_seen = Instant::now();
                ui.horizontal(|ui| {
                    if ui.small_button(format!("✖ {}", tr("Close player"))).clicked() { self.web_player = None; self.web_request = None; }
                    if !page_url.is_empty() && ui.link(egui::RichText::new(trf("Open on {site}", &[("site", site)])).small()).clicked() { ui.ctx().open_url(egui::OpenUrl::new_tab(page_url)); }
                });
            } else {
                match &thumb {
                    Some(t) => { ui.painter().image(t.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE); }
                    None => {
                        ui.painter().rect_filled(rect, 4.0, Color32::from_rgb(0x18, 0x19, 0x1c));
                        ui.painter().text(rect.left_top() + Vec2::new(12.0, 12.0), egui::Align2::LEFT_TOP, page_url.trim_start_matches("https://").trim_start_matches("www."), egui::FontId::proportional(12.0), DIM);
                    }
                }
                if audio { ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "▶  🎵", egui::FontId::proportional(18.0), BRIGHT); } else { widgets::play_badge(ui, rect); }
                if resp.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
                let hint = if matches!(content, embed::Content::File { .. }) { tr("Play here").to_string() } else { trf("Play here ({site} sees your IP address, like in a browser)", &[("site", site)]) };
                if resp.on_hover_text(hint).clicked() {
                    self.web_player = None;
                    self.web_request = Some((key, content.clone()));
                }
            }
        });
        let _ = size;
        ui.add_space(4.0);
    }

    /// Play cards for trusted video links in the text that have no preview card from the sender
    /// (e.g. the sender's preview fetch was blocked). Built from the link alone.
    pub fn local_video_cards(&mut self, ui: &mut egui::Ui, msg: [u8; 16], body: &str, previews: &[reaper_core::linkpreview::LinkPreview]) {
        if !self.settings.link_previews.show || !self.settings.link_previews.inline_video { return; }
        let mut shown = 0;
        for (n, (_, url)) in widgets::find_links(body).into_iter().enumerate() {
            if previews.iter().any(|p| p.url == url) || shown >= 3 { continue; }
            // A trusted site's player, or a direct link to a video/audio file.
            let (site, content) = match embed::trusted_embed(&url) {
                Some((site, embed)) => (site.to_string(), embed::Content::Embed(embed)),
                None => match embed::media_mime(url.split(['?', '#']).next().unwrap_or("")) {
                    Some((_, audio)) if url.starts_with("https://") => (url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("").to_string(), embed::Content::Remote { url: url.clone(), audio }),
                    _ => continue,
                },
            };
            self.video_embed_card(ui, FsKey::Card(msg, 100 + n), &url, &site, content, None, None);
            shown += 1;
        }
    }

    /// Create / move / hide the embedded player to match its card. It's a native window on top of
    /// everything, so it hides while a popup, window or menu could be underneath it.
    /// The in-app sign-in window: open it when asked, keep it over its panel, close it when the
    /// sign-in finished (or the user closed it).
    fn place_signin(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        // No browser here (the VM): every link opens in Anarchia's own small browser window.
        if vm_no_browser() {
            if let Some(u) = ctx.output_mut(|o| o.open_url.take()) { self.web_cmd.lock().unwrap().replace(Some(u.url)); }
        }
        // Background tasks (Google's picker) open/close the window through `web_cmd`.
        match self.web_cmd.lock().unwrap().take() {
            Some(Some(url)) => { self.signin_view = None; self.signin_req = None; match embed::SignInView::new(frame, &url, &self.data_dir.join("browser")) { Ok(v) => { self.signin_view = Some(v); self.signin_sticky = true; } Err(e) => self.toast(e) } }
            Some(None) => { if self.signin_sticky { self.signin_view = None; } }
            None => {}
        }
        if let Some(url) = self.signin_req.take() {
            self.signin_view = None;
            match embed::SignInView::new(frame, &url, &self.data_dir.join("browser")) { Ok(v) => { self.signin_view = Some(v); self.signin_sticky = false; } Err(e) => self.toast(e) }
        }
        let linking = self.link_info.lock().unwrap().is_some();
        if self.signin_view.is_some() && !linking && !self.signin_sticky { self.signin_view = None; }
        let Some(url) = self.signin_view.as_ref().map(|v| v.url.clone()) else { return };
        let screen = ctx.screen_rect();
        let panel = screen.shrink2(egui::vec2((screen.width() * 0.08).max(12.0), (screen.height() * 0.06).max(12.0)));
        let head = 40.0;
        let mut close = false;
        egui::Area::new(egui::Id::new("signin-head")).order(egui::Order::Foreground).fixed_pos(panel.min).show(ctx, |ui| {
            egui::Frame::none().fill(theme::RAIL).rounding(8.0).inner_margin(8.0).show(ui, |ui| {
                ui.set_width(panel.width() - 16.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(if self.signin_sticky { format!("🌐 {}", tr("Browser")) } else { format!("🔐 {}", tr("Sign in")) }).strong());
                    ui.label(egui::RichText::new(url.split('?').next().unwrap_or("")).small().color(theme::DIM));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("Close")).clicked() { close = true; }
                        // Google's picker needs you signed in to Google in this window (once: it's remembered).
                        if let Some(v) = &self.signin_view {
                            if ui.button(format!("↩ {}", tr("Back"))).clicked() { v.load(&url); }
                            if self.signin_sticky && ui.button(format!("🔑 {}", tr("Sign in to Google"))).on_hover_text(tr("Google's file picker needs you signed in to Google here. Sign in, then press Back.")).clicked() { v.load("https://accounts.google.com/ServiceLogin"); }
                        }
                    });
                });
            });
        });
        if close { self.signin_view = None; self.signin_done_for = url; return; }
        let web = egui::Rect::from_min_max(panel.min + egui::vec2(0.0, head), panel.max);
        if let Some(v) = &self.signin_view { v.place(web, ctx.pixels_per_point()); }
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn place_web_player(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let _ = vm_no_browser;
        if let Some((key, content)) = self.web_request.take() {
            match embed::WebPlayer::new(frame, key, content, ctx.clone()) {
                Ok(p) => { self.web_player = Some(p); self.web_seen = Instant::now(); }
                Err(e) => self.toast(e),
            }
        }
        let overlay = self.modal != Modal::None || self.pop.is_some() || self.show_settings || self.fullscreen.is_some()
            || self.confirm_delete.is_some() || self.safety_for.is_some() || self.backup_confirm.is_some() || self.show_tor_log
            || self.window_over_pages() || ctx.memory(|m| m.any_popup_open()) || node_call_ringing(self);
        let ppp = ctx.pixels_per_point();
        let rect = self.web_rect.filter(|_| !overlay);
        if let Some(p) = self.web_player.as_mut() { p.place(rect, ppp); }
        // Phones: the player is its own full-screen window; it lasts until the user closes it.
        #[cfg(target_os = "android")]
        if let Some(p) = &self.web_player { if p.is_open() { self.web_seen = Instant::now(); } else { self.web_player = None; } }
        // Scrolled far away or left the chat: stop it (so it doesn't keep playing unseen).
        if self.web_player.is_some() && self.web_seen.elapsed() > Duration::from_secs(4) { self.web_player = None; }
        if self.web_player.is_some() { ctx.request_repaint_after(Duration::from_millis(100)); }
    }

    /// The active browser tab, if any.
    fn browser_active(&self) -> Option<&browser::MediaBrowser> { self.browser_tabs.get(self.browser_active) }

    /// The media browser tab's toolbar (tabs, address bar, bookmarks, cookie/JS toggles). The web
    /// views themselves are native child windows placed over the area this leaves empty (see
    /// `place_browser`); only the active tab shows, the others play on off-screen.
    /// Move a browser tab from one position to another (drag-to-reorder), keeping the active tab
    /// pointing at the same page.
    fn reorder_browser_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.browser_tabs.len() || to >= self.browser_tabs.len() { return; }
        let b = self.browser_tabs.remove(from);
        self.browser_tabs.insert(to, b);
        let a = self.browser_active;
        self.browser_active = if a == from { to }
            else if from < a && a <= to { a - 1 }
            else if to <= a && a < from { a + 1 }
            else { a };
    }

    fn browser_view(&mut self, ui: &mut egui::Ui) {
        let have_proxy = self.browser_proxy.lock().unwrap().is_some();
        // Address shown = whatever the active view last navigated to (falls back to the typed text).
        if let Some(b) = self.browser_active() { if let Some(u) = b.current() { if !ui.memory(|m| m.has_focus(egui::Id::new("browser-addr"))) { self.browser_url = u; } } }
        let loading = self.browser_active().map_or(false, |b| b.is_loading());

        // Tab strip: one draggable chip per tab (host label + ✕), then a "+" to open a new one.
        if !self.browser_tabs.is_empty() {
            let labels: Vec<String> = self.browser_tabs.iter()
                .map(|b| browser::tab_display(b.title().as_deref(), b.current().as_deref())).collect();
            let (active, ntabs) = (self.browser_active, self.browser_tabs.len());
            let mut set_active: Option<usize> = None;
            let mut close: Option<usize> = None;
            let mut drag_start: Option<usize> = None;
            let mut drag_end = false;
            let mut rects: Vec<egui::Rect> = Vec::with_capacity(ntabs);
            ui.horizontal_wrapped(|ui| {
                for i in 0..ntabs {
                    // A plain click switches tabs; a tab only moves when the user actually drags it
                    // (click_and_drag means a press-release-without-motion is a click, not a drag).
                    let resp = ui.selectable_label(i == active, egui::RichText::new(&labels[i]).small())
                        .interact(egui::Sense::click_and_drag());
                    rects.push(resp.rect);
                    if resp.clicked() { set_active = Some(i); }
                    if resp.drag_started() { drag_start = Some(i); }
                    if resp.drag_stopped() { drag_end = true; }
                    if ntabs > 1 && ui.add(egui::Button::new(egui::RichText::new("✕").small()).frame(false)).on_hover_text(tr("Close tab")).clicked() { close = Some(i); }
                    ui.separator();
                }
                if ui.add(egui::Button::new("➕").frame(false)).on_hover_text(tr("New tab")).clicked() { self.browser_open_tab = Some(self.browser_store.home.clone()); }
            });
            if let Some(i) = drag_start { self.browser_drag = Some(i); }
            if drag_end {
                if let Some(from) = self.browser_drag.take() {
                    if let Some(pos) = ui.ctx().pointer_interact_pos() {
                        if let Some(to) = rects.iter().position(|r| r.contains(pos)) {
                            self.reorder_browser_tab(from, to);
                            set_active = None; // a drag reorders; it shouldn't also switch tabs
                        }
                    }
                }
            }
            if let Some(i) = set_active { self.browser_active = i; }
            if let Some(i) = close { self.browser_close_tab = Some(i); }
        }

        // Nav row: back / forward / reload, a loading spinner, the address-and-search bar, a ★ bookmark.
        ui.horizontal(|ui| {
            if ui.add(egui::Button::new("⬅").frame(false)).on_hover_text(tr("Back")).clicked() { if let Some(b) = self.browser_active() { b.back(); } }
            if ui.add(egui::Button::new("➡").frame(false)).on_hover_text(tr("Forward")).clicked() { if let Some(b) = self.browser_active() { b.forward(); } }
            if ui.add(egui::Button::new("⟳").frame(false)).on_hover_text(tr("Reload")).clicked() { if let Some(b) = self.browser_active() { b.reload(); } }
            if loading { ui.add(egui::Spinner::new().size(16.0)).on_hover_text(tr("Loading…")); }
            let cur = self.browser_active().and_then(|b| b.current());
            let marked = cur.as_deref().map_or(false, |u| self.browser_store.is_bookmarked(u));
            let star = if marked { "★" } else { "☆" };
            if ui.add(egui::Button::new(star).frame(false)).on_hover_text(if marked { tr("Remove bookmark") } else { tr("Bookmark this page") }).clicked() {
                if let Some(u) = cur { if marked { self.browser_store.remove_bookmark(&u); } else { self.browser_store.add_bookmark(&u); } self.browser_store.save(&self.data_dir); }
            }
            let go = ui.button(tr("Go")).clicked();
            let addr_id = egui::Id::new("browser-addr");
            let r = ui.add(egui::TextEdit::singleline(&mut self.browser_url).id(addr_id).desired_width(ui.available_width() - 4.0).hint_text(tr("Search or type a web / .onion address")));
            // Click to focus → select all the text, like a normal browser address bar.
            if r.gained_focus() {
                if let Some(mut st) = egui::text_edit::TextEditState::load(ui.ctx(), addr_id) {
                    let end = self.browser_url.chars().count();
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(end))));
                    st.store(ui.ctx(), addr_id);
                }
            }
            if (go || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))) && !self.browser_url.trim().is_empty() {
                let q = self.browser_url.trim().to_string();
                let url = browser::normalize_browser_input(&q, &self.browser_store.search);
                if let Some(b) = self.browser_active() { b.load(&url); } else { self.browser_open_tab = Some(url); }
                ui.memory_mut(|m| m.surrender_focus(addr_id)); // let the page show again
            }
        });

        // Bookmarks bar + list/history/downloads toggles + search-engine menu + privacy toggles.
        let mut load_url: Option<String> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(tr("Bookmarks:")).small().color(theme::DIM));
            if self.browser_store.bookmarks.is_empty() { ui.label(egui::RichText::new(tr("(none yet — tap ☆)")).small().color(theme::DIM)); }
            for bm in self.browser_store.bookmarks.clone() {
                if ui.button(egui::RichText::new(&bm.title).small()).on_hover_text(&bm.url).clicked() { load_url = Some(bm.url.clone()); }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(self.browser_panel == BrowserPanel::Bookmarks, format!("🔖 {}", tr("Bookmarks"))).clicked() { self.browser_panel = if self.browser_panel == BrowserPanel::Bookmarks { BrowserPanel::None } else { BrowserPanel::Bookmarks }; }
            if ui.selectable_label(self.browser_panel == BrowserPanel::History, format!("🕘 {}", tr("History"))).clicked() { self.browser_panel = if self.browser_panel == BrowserPanel::History { BrowserPanel::None } else { BrowserPanel::History }; }
            if ui.selectable_label(self.browser_panel == BrowserPanel::Downloads, format!("⬇ {}", tr("Downloads"))).clicked() { self.browser_panel = if self.browser_panel == BrowserPanel::Downloads { BrowserPanel::None } else { BrowserPanel::Downloads }; }
            // Search-engine picker (a panel, so it can't draw under the page).
            let cur_engine = browser::SEARCH_ENGINES.iter().find(|e| e.2 == self.browser_store.search).map(|e| e.0).unwrap_or("Custom");
            if ui.selectable_label(self.browser_panel == BrowserPanel::Search, format!("🔍 {cur_engine}")).on_hover_text(tr("Change search engine")).clicked() { self.browser_panel = if self.browser_panel == BrowserPanel::Search { BrowserPanel::None } else { BrowserPanel::Search }; }
            ui.separator();
            if ui.checkbox(&mut self.browser_cookies, tr("Cookies")).changed() { for b in &self.browser_tabs { b.set_cookies(self.browser_cookies); } }
            if ui.checkbox(&mut self.browser_js, tr("JavaScript")).changed() { for b in &self.browser_tabs { b.set_js(self.browser_js); } }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(format!("🧅 {}", tr("Everything here goes through Tor"))).small().color(theme::GREEN));
            });
        });
        if let Some(u) = load_url { if let Some(b) = self.browser_active() { b.load(&u); } else { self.browser_open_tab = Some(u); } }

        ui.label(egui::RichText::new(tr("Right-click an image to save it to your Downloads, then set it as your profile picture.")).small().color(theme::DIM));
        ui.add_space(4.0);

        // The rest of the panel is either an open list (bookmarks / history / downloads) or the area
        // the native web view sits over.
        let rect = ui.available_rect_before_wrap();
        self.browser_rect = Some(rect);
        if self.browser_panel != BrowserPanel::None {
            self.browser_list(ui); // the web view is parked while a list is open (see place_browser)
        } else {
            ui.allocate_rect(rect, egui::Sense::hover());
            if !have_proxy {
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, tr("Connecting to Tor… the browser opens once Tor is ready."), egui::FontId::proportional(15.0), theme::DIM);
            } else if self.browser_tabs.is_empty() {
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, tr("Starting the browser…"), egui::FontId::proportional(15.0), theme::DIM);
            }
        }
    }

    /// The open bookmarks / history / downloads list (shown in place of the web view).
    fn browser_list(&mut self, ui: &mut egui::Ui) {
        let mut load_url: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            match self.browser_panel {
                BrowserPanel::Bookmarks => {
                    if self.browser_store.bookmarks.is_empty() { ui.label(egui::RichText::new(tr("No bookmarks yet. Tap ☆ in the address bar to save the page you're on.")).color(theme::DIM)); }
                    let mut remove: Option<String> = None;
                    for bm in self.browser_store.bookmarks.clone() {
                        ui.horizontal(|ui| {
                            if ui.add(egui::Button::new("✕").frame(false)).on_hover_text(tr("Remove")).clicked() { remove = Some(bm.url.clone()); }
                            if ui.link(&bm.title).clicked() { load_url = Some(bm.url.clone()); }
                            ui.label(egui::RichText::new(&bm.url).small().color(theme::DIM));
                        });
                    }
                    if let Some(u) = remove { self.browser_store.remove_bookmark(&u); self.browser_store.save(&self.data_dir); }
                }
                BrowserPanel::History => {
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut self.browser_store.keep_history, tr("Remember history")).changed() { self.browser_store.save(&self.data_dir); }
                        if ui.button(tr("Clear history")).clicked() { self.browser_store.history.clear(); self.browser_last_visit = None; self.browser_store.save(&self.data_dir); }
                    });
                    ui.separator();
                    if self.browser_store.history.is_empty() { ui.label(egui::RichText::new(tr("Nothing here yet.")).color(theme::DIM)); }
                    for v in self.browser_store.history.iter().rev().take(500).cloned().collect::<Vec<_>>() {
                        if ui.link(egui::RichText::new(&v.url).small()).clicked() { load_url = Some(v.url.clone()); }
                    }
                }
                BrowserPanel::Downloads => {
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut self.browser_store.keep_downloads, tr("Remember downloads")).changed() { self.browser_store.save(&self.data_dir); }
                        if ui.button(tr("Clear list")).clicked() { self.browser_store.downloads.clear(); self.browser_store.save(&self.data_dir); }
                    });
                    ui.separator();
                    if self.browser_store.downloads.is_empty() { ui.label(egui::RichText::new(tr("No downloads yet. Right-click an image and Save it.")).color(theme::DIM)); }
                    for d in self.browser_store.downloads.iter().rev().take(500).cloned().collect::<Vec<_>>() {
                        ui.horizontal(|ui| {
                            ui.label(&d.name);
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            {
                                let p = Path::new(&d.path);
                                if ui.small_button(tr("Show in folder")).clicked() { ui_chat::show_in_folder(p); }
                                self.extract_button(ui, p);
                            }
                            ui.label(egui::RichText::new(&d.path).small().color(theme::DIM));
                        });
                    }
                }
                BrowserPanel::Search => {
                    ui.label(egui::RichText::new(tr("Default search engine")).strong());
                    ui.add_space(4.0);
                    for (name, home, search) in browser::SEARCH_ENGINES {
                        if ui.selectable_label(self.browser_store.search == *search, *name).clicked() {
                            self.browser_store.search = (*search).into();
                            self.browser_store.home = (*home).into();
                            self.browser_store.save(&self.data_dir);
                        }
                    }
                    ui.separator();
                    ui.label(egui::RichText::new(tr("Custom (use %s where the query goes):")).small().color(theme::DIM));
                    let r = ui.add(egui::TextEdit::singleline(&mut self.browser_store.search).desired_width(360.0).hint_text("https://example.com/search?q=%s"));
                    if r.changed() { self.browser_store.save(&self.data_dir); }
                }
                BrowserPanel::None => {}
            }
        });
        if let Some(u) = load_url { self.browser_panel = BrowserPanel::None; if let Some(b) = self.browser_active() { b.load(&u); } else { self.browser_open_tab = Some(u); } }
    }

    /// Build / move the media-browser web views to match the tabs. The active tab sits over the
    /// reserved rect; every other tab (and all of them when the browser isn't the current view, or an
    /// overlay is up) is parked off-screen but kept playing, so audio/video continue in the background.
    /// Windows of ours that web views (which are drawn on top of everything) would cover.
    fn window_over_pages(&self) -> bool {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.world_ui.window_open() || self.files.window_open() { return true; }
        self.onion_ask.is_some() || self.media_window_open()
    }

    fn place_browser(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let on_tab = self.view == View::Browser && self.be.is_some();
        let port = *self.browser_proxy.lock().unwrap();
        // Open the first tab the first time the browser is shown and Tor's proxy is ready.
        if on_tab && self.browser_tabs.is_empty() && self.browser_open_tab.is_none() && port.is_some() {
            let start = if self.browser_url.trim().is_empty() { self.browser_store.home.clone() } else { browser::normalize_browser_input(self.browser_url.trim(), &self.browser_store.search) };
            self.browser_open_tab = Some(start);
        }
        // Record the page I'm on (history) and log any files I downloaded.
        let cur = self.browser_active().and_then(|b| b.current());
        if let Some(u) = cur { if self.browser_last_visit.as_deref() != Some(u.as_str()) { self.browser_last_visit = Some(u.clone()); self.browser_store.record_visit(&u); self.browser_store.save(&self.data_dir); } }
        let mut got: Vec<(String, String)> = vec![];
        for b in &self.browser_tabs { got.extend(b.take_downloads()); }
        if !got.is_empty() { for (n, p) in got { self.browser_store.record_download(n, p); } self.browser_store.save(&self.data_dir); }
        // New-tab requests: the + button / address bar (browser_open_tab) and links the active tab
        // asked to open in a new window.
        let mut to_open: Vec<String> = self.browser_open_tab.take().into_iter().collect();
        if let Some(b) = self.browser_active() { to_open.extend(b.take_new_tabs()); }
        for url in to_open {
            if port.is_none() { break; }
            match browser::MediaBrowser::new(frame, port, &url, &self.data_dir, self.browser_cookies, self.browser_js, ctx.clone()) {
                Ok(b) => { self.browser_tabs.push(b); self.browser_active = self.browser_tabs.len() - 1; }
                Err(e) => self.toast(e),
            }
        }
        // Close-tab request.
        if let Some(i) = self.browser_close_tab.take() {
            if i < self.browser_tabs.len() && self.browser_tabs.len() > 1 {
                self.browser_tabs.remove(i);
                if self.browser_active >= self.browser_tabs.len() { self.browser_active = self.browser_tabs.len() - 1; }
                else if i < self.browser_active { self.browser_active -= 1; }
            }
        }
        // The native web view paints on top of egui over its own area, so hide the active view only
        // when the app draws THERE: an open bookmarks/history/downloads/search list, or a modal/overlay.
        // The toolbar (tabs, address bar, buttons) sits ABOVE the view's area, so it's never covered.
        let needs_space = self.browser_panel != BrowserPanel::None
            || self.modal != Modal::None || self.pop.is_some() || self.show_settings || self.fullscreen.is_some()
            || self.confirm_delete.is_some() || self.safety_for.is_some() || self.backup_confirm.is_some() || self.show_tor_log
            || self.window_over_pages();
        // If the user clicked the page itself, drop the address bar's focus so we stop pulling keyboard
        // focus off the page every frame (clicking off the URL bar releases it, like a real browser).
        if let Some(b) = self.browser_active() { if b.take_focus_request() { ctx.memory_mut(|m| m.surrender_focus(egui::Id::new("browser-addr"))); } }
        // The view also grabs OS keyboard focus; while the address bar is focused, take focus back each
        // frame WITHOUT hiding the page, so typing / Ctrl+A go to the bar and the page stays visible.
        let addr_focused = ctx.memory(|m| m.has_focus(egui::Id::new("browser-addr")));
        let rect = self.browser_rect;
        let active = self.browser_active;
        let ppp = ctx.pixels_per_point();
        for (i, b) in self.browser_tabs.iter_mut().enumerate() {
            if on_tab && i == active {
                match rect {
                    Some(r) if !needs_space => { b.place(r, ppp); if addr_focused { b.release_focus(); } }
                    _ => b.hide(), // a list/modal is using the view's area
                }
            } else {
                b.park(); // inactive tab, or the browser isn't the current view: keep it alive (audio)
            }
        }
        if on_tab { ctx.request_repaint_after(Duration::from_millis(150)); }
    }

    /// Language messages are translated into.
    pub fn translate_target(&self) -> String { self.prefs.translate_to.clone().unwrap_or_else(|| self.settings.language.clone()) }

    /// A message's text, translated into my language if it's written in another one (done on this
    /// PC). Shows "Translated from …" with a switch back to the original. `key` = the message id.
    pub fn message_body(&mut self, ui: &mut egui::Ui, key: [u8; 16], body: &str, theirs: bool) {
        let target = self.translate_target();
        let state = match (&self.translator, theirs && self.prefs.translate) { (Some(t), true) => t.get(body, &target), _ => translate::TState::Skip };
        let original = self.shown_original.contains(&key);
        match state {
            translate::TState::Done(text, from) => {
                widgets::rich_text(ui, if original { body } else { &text });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let label = if original { trf("Original ({lang})", &[("lang", &translate::lang_name(&from))]) } else { trf("Translated from {lang}", &[("lang", &translate::lang_name(&from))]) };
                    ui.label(egui::RichText::new(format!("🌐 {label} ·")).small().color(DIM));
                    let toggle = if original { tr("Show translation") } else { tr("Show original") };
                    if ui.link(egui::RichText::new(toggle).small()).clicked() { if original { self.shown_original.remove(&key); } else { self.shown_original.insert(key); } }
                });
            }
            translate::TState::Working => {
                widgets::rich_text(ui, body);
                ui.label(egui::RichText::new(format!("🌐 {}", tr("Translating…"))).small().color(DIM));
            }
            translate::TState::NoModel(lang) => {
                widgets::rich_text(ui, body);
                let base = target.split(['-', '_']).next().unwrap_or("en").to_string();
                let tr_ = self.translator.as_ref().unwrap();
                match tr_.download_state(&lang, &base) {
                    Some(Ok(false)) => { ui.horizontal(|ui| { ui.spinner(); ui.label(egui::RichText::new(tr("Downloading the translation model over Tor…")).small().color(DIM)); }); }
                    Some(Err(e)) => { ui.label(egui::RichText::new(format!("🌐 {}: {e}", tr("Couldn't get the translation model"))).small().color(DND)); }
                    _ => {
                        if ui.link(egui::RichText::new(format!("🌐 {}", trf("Translate from {lang} (downloads a small model once, over Tor; your messages stay on this PC)", &[("lang", &translate::lang_name(&lang))]))).small()).clicked() {
                            tr_.download(&lang, &base);
                        }
                    }
                }
            }
            translate::TState::Skip | translate::TState::Failed(_) => widgets::rich_text(ui, body),
        }
    }

    /// A thread is connected only while it's on screen: open it when it's shown, close it (cut the
    /// connections) when I go elsewhere.
    fn sync_open_thread(&mut self, node: &Node) {
        // Which channel is on screen (paces the P2P fallback for announcements).
        node.set_viewing(match self.view { View::Server(s, c) => Some((s, c)), _ => None });
        // On-demand downloads: which conversation is open (its ephemeral files survive; others start
        // their countdown). Only when on-demand is on, to avoid needless churn.
        if node.on_demand() {
            node.note_open_conversation(match self.view {
                View::Dm(id) => Some(Node::dm_conv_key(id)),
                View::Server(s, c) => Some(Node::server_conv_key(s, c)),
                _ => None,
            });
            // Videos open in a player right now are never swept while open.
            node.set_open_media(self.videos.keys().copied().collect());
        }
        let want = match self.view { View::Server(s, c) => node.thread_starter(s, c).map(|m| (s, m.id)), _ => None };
        if want == self.open_thread { return; }
        if let Some((s, t)) = self.open_thread.take() { node.close_thread(s, t); }
        if let Some((s, t)) = want { node.open_thread(s, t); self.open_thread = Some((s, t)); }
    }

    /// Start/stop voice-channel audio to match the engine.
    fn sync_voice(&mut self, node: &Node) {
        let inside = node.voice_channel().is_some();
        if inside && self.group_audio.is_none() {
            let g = media::GroupAudio::start(node, &self.settings.voice);
            if let Some(e) = &g.error { self.toast(format!("{}: {e}", tr("Voice"))); }
            self.apply_voice_volumes(&g);
            *self.mixer_slot.lock().unwrap() = Some(g.mixer.clone());
            self.group_audio = Some(g);
        }
        if inside && self.mic_now_allowed(self.group_audio.as_ref().and_then(|g| g.error.clone())) { *self.mixer_slot.lock().unwrap() = None; self.group_audio = None; }
        if !inside && self.group_audio.is_some() { *self.mixer_slot.lock().unwrap() = None; self.group_audio = None; }
        if inside { self.ctx.request_repaint_after(Duration::from_millis(150)); }
    }
    pub fn apply_voice_volumes(&self, g: &media::GroupAudio) {
        let mut m = g.mixer.lock().unwrap();
        m.volumes = self.servers.iter().flat_map(|s| s.members.iter()).map(|(mm, _)| (mm.id, self.settings.user_volume(&hexid(&mm.id)))).collect();
        let v = &self.settings.voice;
        g.knobs.input_gain.set(v.input_gain); g.knobs.output_gain.set(v.output_gain); g.knobs.gate.set(v.noise_gate);
    }

    /// This device just handed the account to a new one and wiped itself.
    fn after_transfer_out(&mut self) {
        if let Some(n) = self.node() { n.shutdown(); }
        self.be = None;
        self.call_audio = None; self.share = None;
        self.gate = Gate::Create;
        self.modal = Modal::None;
        self.show_settings = false;
        self.u_err = tr("Your account was moved to your new device and removed from this one.").into();
    }

    pub fn open_dm(&mut self, id: PublicId) {
        if self.view != View::Dm(id) { self.msg_window = MSG_PAGE; self.scroll_fix = None; self.pending_offset = None; }
        self.view = View::Dm(id); self.chat.clear(); self.cards.clear(); self.videos.clear(); self.dirty = true;
    }

    /// Which row to start drawing from, and the scroll area for a chat: it opens at the bottom and
    /// draws only the newest `msg_window` rows. `need` = a row that must be included (search jump).
    pub fn visible_from(&mut self, rows: usize, need: Option<usize>) -> (usize, egui::ScrollArea) {
        if let Some(n) = need { if rows.saturating_sub(n) > self.msg_window { self.msg_window = rows - n + 10; } }
        let start = rows.saturating_sub(self.msg_window);
        // Jumping to a replied-to message (`need` found it): turn OFF stick-to-bottom and drop any
        // pending scroll offset for this frame, otherwise either one overrides the `scroll_to_me`
        // the target row requests and the jump silently does nothing. Keep repainting until it lands.
        let jumping = need.is_some();
        let mut sa = egui::ScrollArea::vertical().stick_to_bottom(!jumping).auto_shrink([false, false]);
        if jumping { self.pending_offset = None; self.ctx.request_repaint(); }
        else if let Some(o) = self.pending_offset.take() { sa = sa.vertical_scroll_offset(o); }
        (start, sa)
    }
    /// Near the top with more to show: draw another page, and keep what's on screen in place.
    pub fn after_scroll<R>(&mut self, out: &egui::scroll_area::ScrollAreaOutput<R>, start: usize) {
        let (h, y) = (out.content_size.y, out.state.offset.y);
        if let Some((old_h, old_y)) = self.scroll_fix.take() {
            if h > old_h { self.pending_offset = Some(old_y + (h - old_h)); self.ctx.request_repaint(); } else { self.scroll_fix = Some((old_h, old_y)); }
        } else if start > 0 && y < 60.0 && h > out.inner_rect.height() {
            self.msg_window += MSG_PAGE;
            self.scroll_fix = Some((h, y));
            self.ctx.request_repaint();
        }
    }

    /// Keep the plain prefs file (language/appearance, readable before unlock) in step with settings.
    fn save_settings(&mut self, node: &Node) {
        // The account's copy of the app's own settings (they go to my cloud with it).
        let shared = self.prefs.shared();
        if shared != self.prefs_pushed {
            let at = node.set_app_prefs(&shared);
            if at != self.prefs.synced_at { self.prefs.synced_at = at; self.prefs.save(&self.data_dir); }
            self.prefs_pushed = shared;
        }
        let now = format!("{:?}", self.settings);
        if now == self.settings_snapshot { return; }
        node.set_settings(self.settings.clone());
        self.settings_snapshot = now;
        i18n::set_lang(&self.settings.language);
        theme::apply(&self.ctx, self.settings.appearance.accent, self.settings.appearance.ui_scale);
        let p = prefs::Prefs { language: self.settings.language.clone(), appearance: self.settings.appearance.clone(), ..self.prefs.clone() };
        if p != self.prefs { p.save(&self.data_dir); self.prefs = p; }
        if let Some(c) = &self.call_audio {
            let v = &self.settings.voice;
            c.knobs.input_gain.set(v.input_gain); c.knobs.output_gain.set(v.output_gain); c.knobs.gate.set(v.noise_gate);
            c.knobs.share_in_volume.set(self.settings.screenshare.incoming_audio_volume);
            if let Some(peer) = node.call_info().map(|i| i.peer) { c.knobs.peer_volume.set(self.settings.user_volume(&hexid(&peer))); }
        }
        if let Some(s) = &self.share {
            let ss = &self.settings.screenshare;
            s.knobs.fps.store(ss.fps.clamp(1, 60), std::sync::atomic::Ordering::Relaxed);
            s.knobs.height.store(ss.height, std::sync::atomic::Ordering::Relaxed);
            s.knobs.quality.store(ss.quality as u32, std::sync::atomic::Ordering::Relaxed);
            s.knobs.audio_volume.set(ss.audio_volume);
        }
        self.mic_test_gain.set(self.settings.voice.input_gain);
        if let Some(g) = &self.group_audio { self.apply_voice_volumes(g); }
    }
}

/// Freeze watchdog: the UI thread stamps this every frame; a helper thread notices when it stops.
static UI_BEAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UI_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

/// If the window stops drawing for 5+ seconds while it's visible, note it in crash.log (and again
/// when it recovers), so a "Not responding" freeze leaves a trace.
fn start_watchdog(dir: PathBuf) {
    std::thread::Builder::new().name("ui-watchdog".into()).spawn(move || {
        let mut stalled_since: Option<u64> = None;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let beat = UI_BEAT.load(std::sync::atomic::Ordering::Relaxed);
            if beat == 0 || !UI_VISIBLE.load(std::sync::atomic::Ordering::Relaxed) { stalled_since = None; continue; }
            let gap = now_ms().saturating_sub(beat);
            match (gap > 5000, stalled_since) {
                (true, None) => {
                    stalled_since = Some(beat);
                    let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z");
                    let threads = applog::entries().into_iter().rev().take(15).map(|e| format!("  {} {:?} {}", e.at.format("%H:%M:%S"), e.level, e.text)).collect::<Vec<_>>().join("
");
                    let _ = append_log(&dir, &format!("==== {when} | Anarchia {} | window stopped responding (no frame for {} s) ====
Recent log:
{threads}

", env!("CARGO_PKG_VERSION"), gap / 1000));
                }
                (false, Some(since)) => {
                    stalled_since = None;
                    let _ = append_log(&dir, &format!("     ...responding again after {} s

", now_ms().saturating_sub(since) / 1000));
                }
                _ => {}
            }
        }
    }).ok();
}
fn append_log(dir: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log"))?;
    std::io::Write::write_all(&mut f, text.as_bytes())
}

impl App {
    fn frame_update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        FOCUSED.store(ctx.input(|i| i.focused), std::sync::atomic::Ordering::Relaxed);
        // Phone-sized screens: all text wraps (even in rows), so nothing runs off the screen.
        let wrap = if phone(ctx) { Some(true) } else { None };
        if ctx.style().wrap != wrap { ctx.style_mut(|s| s.wrap = wrap); }
        // Phones have no mouse: egui's tiny window ✖ (default icon_width 14) sits one or two pixels
        // from the corner and is almost impossible to tap. Enlarge the close button and fatten the
        // title-bar margin so the ✖ moves inward with a finger-sized hit target. Desktop keeps the
        // compact default.
        let (want_icon, want_margin) = if phone(ctx) { (26.0, egui::Margin { left: 8.0, right: 12.0, top: 12.0, bottom: 8.0 }) } else { (14.0, egui::Margin::same(6.0)) };
        if (ctx.style().spacing.icon_width - want_icon).abs() > 0.5 {
            ctx.style_mut(|s| { s.spacing.icon_width = want_icon; s.spacing.icon_width_inner = want_icon * 0.6; s.spacing.window_margin = want_margin; });
        }
        self.safe_area(ctx);
        // Phones: keep the background check's list current (it runs while the app is closed).
        // (Also written every 15 s off the UI thread and when Android pauses the app: the screen
        // stops being drawn in the background, so this alone missed new friends.)
        if cfg!(target_os = "android") && self.bg_saved.elapsed() > Duration::from_secs(60) {
            self.bg_saved = Instant::now();
            if let Some(n) = self.node() { write_bg_list(&n); }
        }
        // Phones: open the on-screen keyboard while a text box has focus, close it after.
        {
            // Show at once; hide only after nothing has wanted it for a moment (moving between boxes
            // has a frame with no focus, and hiding there would close the keyboard mid-tap).
            let want = ctx.wants_keyboard_input();
            if want { self.keyboard_off_since = None; if !self.keyboard_shown { self.keyboard_shown = true; platform::soft_keyboard(true); } }
            else if self.keyboard_shown {
                let since = *self.keyboard_off_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_millis(350) { self.keyboard_shown = false; self.keyboard_off_since = None; platform::soft_keyboard(false); }
                else { ctx.request_repaint_after(Duration::from_millis(400)); }
            }
        }
        self.web_rect = None;
        // Linux: the web view runs on GTK, which needs its events handled.
        #[cfg(target_os = "linux")]
        while gtk::events_pending() { gtk::main_iteration_do(false); }
        UI_BEAT.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        UI_VISIBLE.store(!ctx.input(|i| i.viewport().minimized.unwrap_or(false)), std::sync::atomic::Ordering::Relaxed);
        if self.be.is_none() { self.poll_picks(None); self.unlock_screen(ctx); self.place_signin(ctx, frame); return; }
        self.pump();
        #[cfg(windows)]
        if self.in_tray(ctx, frame) { ctx.request_repaint_after(Duration::from_secs(1)); return; }
        let Some(node) = self.node() else { return };
        // Phones: present me as offline while the app is in the background, back to my chosen status
        // when it's on screen again. Desktop never touches this (it stays "foreground").
        #[cfg(any(target_os = "android", target_os = "ios"))]
        node.set_foreground(on_screen());
        self.poll_picks(Some(&node));
        ctx.request_repaint_after(Duration::from_secs(1));

        if ctx.screen_rect().width() < COMPACT_W { self.compact_layout(ctx, &node); self.overlays(ctx, frame, &node); return; }
        // Fit the panels to the window: the chat keeps at least MIN_CHAT. Search replaces the member
        // list (like Discord), and side panels drop out on narrow windows instead of overflowing.
        const MIN_CHAT: f32 = 320.0;
        let w = ctx.screen_rect().width();
        let server_view = matches!(self.view, View::Server(..));
        let show_side = !self.search_open || w >= 72.0 + 240.0 + 240.0 + MIN_CHAT;
        let side_w = if show_side { 240.0 } else { 0.0 };
        let search_w = (w - 72.0 - side_w - MIN_CHAT).clamp(220.0, 340.0);
        let show_members = server_view && !self.search_open && w >= 72.0 + side_w + 220.0 + MIN_CHAT;
        let show_active = matches!(self.view, View::Friends) && !self.search_open && w >= 72.0 + side_w + 300.0 + MIN_CHAT;
        egui::SidePanel::left("rail").exact_width(72.0).resizable(false).frame(egui::Frame::none().fill(RAIL)).show(ctx, |ui| self.rail(ui, &node));
        if show_side { egui::SidePanel::left("side").exact_width(240.0).resizable(false).frame(egui::Frame::none().fill(SIDEBAR)).show(ctx, |ui| {
            ui.style_mut().interaction.selectable_labels = false;
            egui::TopBottomPanel::bottom("me").frame(egui::Frame::none()).show_separator_line(false).show_inside(ui, |ui| self.user_panel(ui, &node));
            match self.view {
                View::Server(s, c) if !self.is_group(s) => self.server_sidebar(ui, &node, s, c),
                _ => self.home_sidebar(ui, &node),
            }
        }); }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) { self.search_open = true; ctx.memory_mut(|m| m.request_focus(egui::Id::new("search-box"))); }
        if self.search_open { egui::SidePanel::right("search").exact_width(search_w).resizable(false).frame(egui::Frame::none().fill(SIDEBAR).inner_margin(10.0)).show(ctx, |ui| self.search_panel(ui, &node)); }
        if show_active {
            egui::SidePanel::right("active").exact_width(300.0).resizable(false).frame(egui::Frame::none().fill(CHAT).inner_margin(12.0)).show(ctx, |ui| self.active_now(ui));
        }
        if let (View::Server(s, _), true) = (self.view, show_members) {
            egui::SidePanel::right("members").exact_width(220.0).resizable(false).frame(egui::Frame::none().fill(SIDEBAR).inner_margin(10.0)).show(ctx, |ui| self.member_list(ui, &node, s));
        }
        egui::CentralPanel::default().frame(egui::Frame::none().fill(CHAT).inner_margin(egui::Margin::symmetric(16.0, 10.0))).show(ctx, |ui| {
            self.paint_wallpaper(ui);
            match self.view {
                View::Friends => self.friends_view(ui, &node),
                View::Blocked => self.blocked_view(ui, &node),
                View::Cloud => self.cloud_view(ui, &node),
                View::Browser => self.browser_view(ui),
                View::Media => self.media_view(ui, &node),
                View::Dm(id) => self.dm_view(ui, &node, id),
                View::Server(s, c) => self.channel_view(ui, &node, s, c),
            }
        });
        self.overlays(ctx, frame, &node);
    }

}

impl App {
    /// Phones: keep everything out from under the status bar, the navigation bar and the on-screen
    /// keyboard (Android gives the app the whole screen). Empty bands at the top and bottom.
    fn safe_area(&mut self, ctx: &egui::Context) {
        if !cfg!(target_os = "android") { return; }
        if self.insets_at.elapsed() > Duration::from_millis(250) { self.insets = platform::insets(); self.insets_at = Instant::now(); }
        let ppp = ctx.pixels_per_point();
        let top = self.insets.top / ppp;
        let bottom = self.insets.bottom.max(self.insets.ime) / ppp;
        { let r = ctx.screen_rect(); *SAFE_RECT.lock().unwrap() = Some(egui::Rect::from_min_max(r.min + egui::vec2(0.0, top), r.max - egui::vec2(0.0, bottom))); }
        if top > 0.0 { egui::TopBottomPanel::top("safe-top").exact_height(top).frame(egui::Frame::none().fill(RAIL)).show_separator_line(false).show(ctx, |_| {}); }
        if bottom > 0.0 { egui::TopBottomPanel::bottom("safe-bottom").exact_height(bottom).frame(egui::Frame::none().fill(RAIL)).show_separator_line(false).show(ctx, |_| {}); }
        // While the keyboard slides in or out, keep checking.
        if self.keyboard_shown || self.insets.ime > 0.0 { ctx.request_repaint_after(Duration::from_millis(260)); }
    }

    /// Phone layout: the server rail + list, OR the chat, OR the member list, full width.
    fn compact_layout(&mut self, ctx: &egui::Context, node: &Node) {
        // Picking a conversation/channel opens it.
        if self.pane_view != Some(self.view) { if self.pane_view.is_some() { self.pane = Pane::Chat; } self.pane_view = Some(self.view); }
        // Android's back button (and Esc): one screen back.
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && self.pane != Pane::Nav && self.modal == Modal::None { self.pane = if self.pane == Pane::Members { Pane::Chat } else { Pane::Nav }; }
        // Side-swipes move between the phone panes, like Discord mobile: swipe right opens the nav
        // (or goes back from members), swipe left opens the chat / the member list. Only a clear,
        // mostly-horizontal drag of a decent length counts, so vertical scrolls and taps are ignored;
        // never while a modal/overlay is up.
        if self.modal == Modal::None {
            let swipe: i8 = ctx.input(|i| {
                if !i.pointer.any_released() { return 0; }
                let (Some(o), Some(e)) = (i.pointer.press_origin(), i.pointer.latest_pos()) else { return 0 };
                let d = e - o;
                if d.x.abs() >= 70.0 && d.x.abs() >= d.y.abs() * 2.0 { if d.x > 0.0 { 1 } else { -1 } } else { 0 }
            });
            let server = matches!(self.view, View::Server(..));
            match (self.pane, swipe) {
                (Pane::Chat, 1) => self.pane = Pane::Nav,
                (Pane::Chat, -1) if server => self.pane = Pane::Members,
                (Pane::Nav, -1) => self.pane = Pane::Chat,
                (Pane::Members, 1) => self.pane = Pane::Chat,
                _ => {}
            }
        }
        match self.pane {
            Pane::Nav => {
                egui::SidePanel::left("rail").exact_width(72.0).resizable(false).frame(egui::Frame::none().fill(RAIL)).show(ctx, |ui| self.rail(ui, node));
                // Picking a server (or Home) in the rail shows its list here, not its chat.
                self.pane_view = Some(self.view);
                // A row in the list that opens something sets `dirty`: open the chat screen even when
                // it's the conversation that was already selected.
                let was_dirty = std::mem::replace(&mut self.dirty, false);
                egui::CentralPanel::default().frame(egui::Frame::none().fill(SIDEBAR)).show(ctx, |ui| {
                    ui.style_mut().interaction.selectable_labels = false;
                    egui::TopBottomPanel::bottom("me").frame(egui::Frame::none()).show_separator_line(false).show_inside(ui, |ui| self.user_panel(ui, node));
                    match self.view {
                        View::Server(s, c) if !self.is_group(s) => self.server_sidebar(ui, node, s, c),
                        _ => self.home_sidebar(ui, node),
                    }
                });
                if self.dirty && self.modal == Modal::None { self.pane = Pane::Chat; }
                self.dirty |= was_dirty;
            }
            Pane::Chat | Pane::Members => {
                let server = if let View::Server(s, _) = self.view { Some(s) } else { None };
                let title = match self.view {
                    View::Friends => tr("Friends").to_string(),
                    View::Blocked => tr("Blocked").to_string(),
                    View::Cloud => tr("Cloud").to_string(),
                    View::Browser => tr("Browser").to_string(),
                    View::Media => tr("Media").to_string(),
                    View::Dm(id) => self.contacts.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default(),
                    View::Server(s, c) => self.server(s).map(|sv| { let ch = sv.channels.iter().find(|x| x.0.id == c).map(|x| x.0.name.clone()).unwrap_or_default(); if ch.is_empty() { sv.name.clone() } else { format!("#{ch}") } }).unwrap_or_default(),
                };
                egui::TopBottomPanel::top("phone-bar").frame(egui::Frame::none().fill(SIDEBAR).inner_margin(egui::Margin::symmetric(8.0, 8.0))).show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new(egui::RichText::new("⬅").size(20.0)).frame(false)).clicked() { self.pane = if self.pane == Pane::Members { Pane::Chat } else { Pane::Nav }; }
                        ui.label(egui::RichText::new(&title).strong().size(17.0).color(BRIGHT));
                        if server.is_some() {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let on = self.pane == Pane::Members;
                                if ui.add(egui::Button::new(egui::RichText::new("👥").size(18.0)).frame(on)).on_hover_text(tr("Members")).clicked() { self.pane = if on { Pane::Chat } else { Pane::Members }; }
                            });
                        }
                    });
                });
                if let (Pane::Members, Some(s)) = (self.pane, server) {
                    egui::CentralPanel::default().frame(egui::Frame::none().fill(SIDEBAR).inner_margin(10.0)).show(ctx, |ui| { egui::ScrollArea::vertical().show(ui, |ui| self.member_list(ui, node, s)); });
                } else {
                    egui::CentralPanel::default().frame(egui::Frame::none().fill(CHAT).inner_margin(egui::Margin::symmetric(8.0, 6.0))).show(ctx, |ui| {
                        self.paint_wallpaper(ui);
                        match self.view {
                            View::Friends => self.friends_view(ui, node),
                            View::Blocked => self.blocked_view(ui, node),
                            View::Cloud => self.cloud_view(ui, node),
                            View::Browser => self.browser_view(ui),
                            View::Media => self.media_view(ui, node),
                            View::Dm(id) => self.dm_view(ui, node, id),
                            View::Server(s, c) => self.channel_view(ui, node, s, c),
                        }
                    });
                }
            }
        }
    }

    /// Windows, popups and everything drawn over the main layout (both layouts).
    /// Full-screen view of the remote camera or shared screen during a call (tap/click the small
    /// in-call video to open it; click anywhere or press Esc to close). Live textures, so it tracks
    /// the call in real time. State lives in egui temp memory (1 = camera, 2 = screen, 0 = closed).
    fn call_fullscreen(&mut self, ctx: &egui::Context, node: &Node) {
        let id = egui::Id::new("call-fs");
        let which: u8 = ctx.memory(|m| m.data.get_temp(id)).unwrap_or(0);
        if which == 0 { return; }
        // Close automatically once the call isn't active anymore.
        if node.call_info().map_or(true, |i| i.stage != reaper_node::CallStage::Active) {
            ctx.memory_mut(|m| m.data.insert_temp(id, 0u8));
            return;
        }
        let tex = if which == 2 { self.screen_tex.as_ref() } else { self.cam_tex.as_ref() };
        egui::Area::new(egui::Id::new("call-fs-area")).order(egui::Order::Foreground).fixed_pos(egui::pos2(0.0, 0.0)).show(ctx, |ui| {
            let screen = ctx.screen_rect();
            let bg = ui.allocate_rect(screen, egui::Sense::click());
            ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(235));
            if let Some(t) = tex {
                let sz = t.size_vec2();
                let fit = ((screen.width() - 32.0) / sz.x).min((screen.height() - 72.0) / sz.y).max(0.01);
                let rect = egui::Rect::from_center_size(screen.center(), sz * fit);
                ui.painter().image(t.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
            } else {
                ui.painter().text(screen.center(), egui::Align2::CENTER_CENTER, tr("Waiting for the video…"), egui::FontId::proportional(16.0), MUTED);
            }
            // A clear close affordance top-right, plus click-anywhere / Esc.
            let close = egui::Rect::from_min_size(egui::pos2(screen.max.x - 52.0, screen.min.y + 12.0), Vec2::splat(40.0));
            let cr = ui.interact(close, egui::Id::new("call-fs-x"), egui::Sense::click());
            ui.painter().rect_filled(close, 20.0, Color32::from_black_alpha(160));
            ui.painter().text(close.center(), egui::Align2::CENTER_CENTER, "✖", egui::FontId::proportional(20.0), BRIGHT);
            if cr.clicked() || (bg.clicked() && !close.contains(bg.interact_pointer_pos().unwrap_or(close.center()))) || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                ctx.memory_mut(|m| m.data.insert_temp(id, 0u8));
            }
        });
        ctx.request_repaint();
    }

    fn overlays(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame, node: &Node) {
        let node = node.clone();
        self.drop_files(ctx, &node);
        self.cloud_nag(ctx, &node);
        self.comment_offer(ctx, &node);
        self.incoming_call_window(ctx, &node);
        self.call_fullscreen(ctx, &node);
        if self.show_settings { self.settings_window(ctx, &node); }
        self.safety_window(ctx, &node);
        self.tor_log_window(ctx);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        { self.world_windows(ctx, &node); self.files_window(ctx); }
        self.delete_conversation_window(ctx, &node);
        self.backup_window(ctx, &node);
        self.modals(ctx, &node);
        self.profile_popup(ctx, &node);
        self.fullscreen_video(ctx);
        self.onion_question(ctx);
        self.media_windows(ctx, frame, &node);
        self.toast_ui(ctx);
        self.place_web_player(ctx, frame);
        self.place_browser(ctx, frame);
        self.place_signin(ctx, frame);
        self.sync_open_thread(&node);
        self.save_settings(&node);
    }
}

impl App {
    /// Phones with "keep running in the background": the screen closes, the engine stays (calls
    /// and voice end: there's no screen for them). Opening the app picks it up again. True if kept.
    /// (From `on_exit`, and from `Drop` in case the window toolkit skipped `on_exit`.)
    fn keep_engine(&mut self) -> bool {
        // Phones with "keep running in the background": the screen closes, the engine stays
        // (calls and voice end: there's no screen for them). Opening the app picks it up again.
        if !(cfg!(target_os = "android") && self.prefs.keep_running && self.be.is_some()) { return false; }
        {
            if let Some(n) = self.node() {
                n.leave_voice();
                if let Some((s, t)) = self.open_thread.take() { n.close_thread(s, t); }
                if n.call_info().is_some() { let n2 = n.clone(); self.rt.block_on(async move { let _ = tokio::time::timeout(Duration::from_secs(2), n2.end_call()).await; }); }
            }
            if let Some(be) = self.be.take() {
                *KEPT.lock().unwrap() = Some(Kept { be, rt: self.rt.clone(), mixer_slot: self.mixer_slot.clone(), play_slot: self.play_slot.clone(), remote_screen: self.remote_screen.clone(), remote_cam: self.remote_cam.clone() });
                // Nobody reads the engine's events while the screen is closed: drop them.
                self.rt.spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let mut g = KEPT.lock().unwrap();
                        let Some(k) = g.as_mut() else { break };
                        while k.be.events.try_recv().is_ok() {}
                    }
                });
            }
            return true;
        }
    }
}

impl Drop for App {
    fn drop(&mut self) { self.keep_engine(); }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) { self.frame_update(ctx, frame) }

    // eframe's `App::on_exit` signature depends on the renderer: with the glow backend
    // (desktop + android) it takes `Option<&glow::Context>`; with wgpu (iOS) it takes nothing.
    #[cfg(not(target_os = "ios"))]
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) { self.on_exit_impl(); }
    #[cfg(target_os = "ios")]
    fn on_exit(&mut self) { self.on_exit_impl(); }
}

impl App {
    fn on_exit_impl(&mut self) {
        *REPAINT.lock().unwrap() = None;
        if self.keep_engine() { return; }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Some(w) = self.world.take() { w.close(); }
        #[cfg(windows)]
        { self.tray = None; }
        // Tell server members I'm gone (at most 2 s), so I don't look connected after closing.
        if let Some(n) = self.node() { let _ = self.rt.block_on(n.say_goodbye(Duration::from_secs(2))); }
        if let Some(n) = self.node() {
            n.leave_voice();
            if let Some((s, t)) = self.open_thread.take() { n.close_thread(s, t); }
            if n.call_info().is_some() { let n2 = n.clone(); self.rt.block_on(async move { let _ = tokio::time::timeout(Duration::from_secs(2), n2.end_call()).await; }); }
            n.shutdown();
        }
        // Logged out (or deleted an identity): open again at the identity list. The live USB and the
        // VM restart Anarchia by themselves whenever it exits.
        if self.relaunch && std::env::var_os("ANARCHIA_KIOSK").map_or(true, |v| v.is_empty()) {
            if let Ok(exe) = std::env::current_exe() { let _ = std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn(); }
        }
    }

    /// Log out: back to the identity list. The identity stays on this device (unlock it again with
    /// its passphrase); its saved passphrase is forgotten. `delete`: this identity is removed from the
    /// device as well (when the app next starts, once nothing has its files open).
    pub fn log_out(&mut self, ctx: &egui::Context, delete: bool) {
        saved_pass::forget(&self.data_dir);
        if delete {
            if let Some(base) = &self.live_base {
                let f = base.join(PENDING_DELETE);
                let mut list = std::fs::read_to_string(&f).unwrap_or_default();
                list.push_str(&format!("{}\n", self.data_dir.display()));
                let _ = std::fs::write(&f, list);
            }
        }
        self.relaunch = true;
        if cfg!(any(target_os = "android", target_os = "ios")) {
            // Phones can't start the app again: close this identity and rebuild the screens in place.
            if let Some(be) = self.be.take() {
                let n = be.node.clone();
                let _ = self.rt.block_on(n.say_goodbye(Duration::from_secs(1)));
                n.leave_voice();
                n.shutdown();
            }
            *BG_NODE.lock().unwrap() = None;
            *STORE.lock().unwrap() = None;
            platform::keep_running(false);
            let fresh = Self::fresh(ctx, self.rt.clone());
            *self = fresh;
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl App {
    /// Live USB: scan for WiFi networks in the background (via nmcli), filling self.wifi.
    fn wifi_scan(&self) {
        if *self.wifi.busy.lock().unwrap() { return; }
        let (nets, online, busy, status, ctx) = (self.wifi.nets.clone(), self.wifi.online.clone(), self.wifi.busy.clone(), self.wifi.status.clone(), self.ctx.clone());
        *busy.lock().unwrap() = true;
        *status.lock().unwrap() = tr("Scanning…").into();
        std::thread::spawn(move || {
            let _ = std::process::Command::new("rfkill").args(["unblock", "all"]).status();
            let _ = std::process::Command::new("nmcli").args(["radio", "wifi", "on"]).status();
            let _ = std::process::Command::new("nmcli").args(["dev", "wifi", "rescan"]).status();
            let mut v: Vec<(String, u8, bool)> = vec![];
            if let Ok(o) = std::process::Command::new("nmcli").args(["-t", "-f", "SSID,SIGNAL,SECURITY", "dev", "wifi", "list"]).output() {
                for line in String::from_utf8_lossy(&o.stdout).lines() {
                    let f = nmcli_fields(line);
                    if f.first().map_or(true, |s| s.is_empty()) { continue; }
                    let ssid = f[0].clone();
                    let sig = f.get(1).and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
                    let sec = f.get(2).map_or(false, |s| !s.is_empty() && s != "--");
                    if let Some(e) = v.iter_mut().find(|(s, _, _)| *s == ssid) { if sig > e.1 { e.1 = sig; } } else { v.push((ssid, sig, sec)); }
                }
            }
            v.sort_by(|a, b| b.1.cmp(&a.1));
            *nets.lock().unwrap() = v;
            *online.lock().unwrap() = wifi_online();
            *busy.lock().unwrap() = false;
            *status.lock().unwrap() = String::new();
            ctx.request_repaint();
        });
    }

    /// Live USB: connect to `ssid` in the background (via nmcli).
    fn wifi_connect(&self, ssid: String, pass: String) {
        if *self.wifi.busy.lock().unwrap() { return; }
        let (online, busy, status, ctx) = (self.wifi.online.clone(), self.wifi.busy.clone(), self.wifi.status.clone(), self.ctx.clone());
        *busy.lock().unwrap() = true;
        *status.lock().unwrap() = trf("Connecting to {ssid}…", &[("ssid", &ssid)]);
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("nmcli");
            cmd.args(["dev", "wifi", "connect", &ssid]);
            if !pass.is_empty() { cmd.args(["password", &pass]); }
            let out = cmd.output();
            let ok = wifi_online();
            *online.lock().unwrap() = ok;
            *status.lock().unwrap() = if ok { tr("Connected.").into() } else {
                out.ok().map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| tr("Couldn't connect.").into())
            };
            *busy.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }

    /// Live USB: the WiFi status line + expandable picker shown on the login screen.
    fn live_wifi_bar(&mut self, ui: &mut egui::Ui) {
        if !self.wifi.scanned { self.wifi.scanned = true; self.wifi_scan(); }
        let (online, busy) = (*self.wifi.online.lock().unwrap(), *self.wifi.busy.lock().unwrap());
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(if online { "🟢" } else { "🔴" }).small());
            ui.label(egui::RichText::new(if online { tr("Online") } else { tr("Offline") }).small().color(MUTED));
            if ui.small_button(tr("WiFi")).clicked() { self.wifi.open = !self.wifi.open; if self.wifi.open { self.wifi_scan(); } }
            if busy { ui.spinner(); }
            let st = self.wifi.status.lock().unwrap().clone();
            if !st.is_empty() { ui.label(egui::RichText::new(st).small().color(MUTED)); }
        });
        if !self.wifi.open { return; }
        egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
            ui.set_max_width(360.0);
            let nets = self.wifi.nets.lock().unwrap().clone();
            if nets.is_empty() && !busy { ui.label(egui::RichText::new(tr("No networks found. Try Rescan, or use a wired connection.")).small().color(MUTED)); }
            for (ssid, sig, sec) in &nets {
                let lbl = format!("{ssid}   {sig}%{}", if *sec { "  🔒" } else { "" });
                if ui.selectable_label(self.wifi.sel == *ssid, lbl).clicked() { self.wifi.sel = ssid.clone(); self.wifi.pass.clear(); }
            }
            if !self.wifi.sel.is_empty() {
                let secured = nets.iter().find(|(s, _, _)| *s == self.wifi.sel).map_or(true, |(_, _, sec)| *sec);
                if secured { ui.add(egui::TextEdit::singleline(&mut self.wifi.pass).password(true).hint_text(tr("WiFi password")).desired_width(f32::INFINITY)); }
            }
            ui.horizontal(|ui| {
                if !self.wifi.sel.is_empty() && ui.add(egui::Button::new(egui::RichText::new(tr("Connect")).color(Color32::WHITE)).fill(accent())).clicked() {
                    let (s, p) = (self.wifi.sel.clone(), self.wifi.pass.clone());
                    self.wifi_connect(s, p);
                }
                if ui.small_button(tr("Rescan")).clicked() { self.wifi_scan(); }
            });
        });
    }

    fn unlock_screen(&mut self, ctx: &egui::Context) {
        self.poll_unlock();
        if self.be.is_some() { ctx.request_repaint(); }
        egui::CentralPanel::default().frame(egui::Frame::none().fill(RAIL)).show(ctx, |ui| {
            ui.horizontal(|ui| {
                // Live USB: a resolution picker right here, so a bad default can be fixed before
                // even unlocking. "Native" asks xrandr for the monitor's best mode.
                if is_live() {
                    if !self.disp_loaded { self.disp_modes = display_modes(); self.disp_saved = display_saved(); self.disp_loaded = true; }
                    ui.label(egui::RichText::new(format!("🖥 {}", tr("Screen"))).small().color(MUTED));
                    let cur = self.disp_saved.clone().unwrap_or_else(|| tr("Native").to_string());
                    let mut pick: Option<Option<String>> = None;
                    egui::ComboBox::from_id_source("login-res").width(130.0).selected_text(cur).show_ui(ui, |ui| {
                        if ui.selectable_label(self.disp_saved.is_none(), tr("Native (automatic)")).clicked() { pick = Some(None); }
                        for (m, c) in &self.disp_modes {
                            let t = if *c { format!("{m}  *") } else { m.clone() };
                            if ui.selectable_label(self.disp_saved.as_deref() == Some(m.as_str()), t).clicked() { pick = Some(Some(m.clone())); }
                        }
                    });
                    if ui.small_button("⟳").on_hover_text(tr("Rescan")).clicked() { self.disp_loaded = false; }
                    if let Some(sel) = pick { set_display_mode(sel.as_deref()); self.disp_saved = sel; self.disp_loaded = false; }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { widgets::language_picker(ui, &mut self.prefs.language, |code| { i18n::set_lang(code); }); });
            });
            if is_live() { self.live_wifi_bar(ui); }
            if self.prefs.language != i18n::lang() { i18n::set_lang(&self.prefs.language); }
            ui.vertical_centered(|ui| {
                ui.add_space(70.0);
                ui.label(egui::RichText::new("Anarchia").size(34.0).strong().color(BRIGHT));
                ui.label(egui::RichText::new(tr("Private chat over Tor")).color(MUTED));
                ui.add_space(20.0);
                ui.set_max_width(380.0);
                egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(20.0).show(ui, |ui| {
                    ui.set_width(340.0);
                    let mut go = false;
                    // Saved passphrase: unlock right away (once; a failure falls back to typing it).
                    if self.auto_unlock && self.gate == Gate::Unlock { self.auto_unlock = false; self.auto_used = true; self.unlock(); self.auto_used = false; }
                    let remember_hint = tr("Anarchia opens without asking for it on this device. It's kept in the system's secure storage (Windows Credential Manager, macOS Keychain, Android Keystore), but anyone who can use this device can then open Anarchia.");
                    if self.opening.is_some() {
                        ui.vertical_centered(|ui| { ui.add_space(20.0); ui.add(egui::Spinner::new().size(32.0)); ui.add_space(8.0); ui.label(tr("Opening…")); ui.add_space(20.0); });
                        return;
                    }
                    match self.gate {
                        Gate::Pick if self.cloud_signin_active() => self.cloud_signin_ui(ui),
                        Gate::Create if self.cloud_signin_active() => self.cloud_signin_ui(ui),
                        Gate::Create => {
                            ui.label(egui::RichText::new(tr("Create your profile")).strong().size(18.0));
                            ui.label(egui::RichText::new(tr("Your keys and messages are stored encrypted on this computer.")).small().color(MUTED));
                            ui.add_space(6.0);
                            ui.add(egui::TextEdit::singleline(&mut self.u_name).hint_text(tr("Display name")).desired_width(f32::INFINITY).char_limit(reaper_core::identity::MAX_NAME));
                            ui.add(egui::TextEdit::singleline(&mut self.u_pass).password(true).hint_text(tr("Passphrase (8+ characters)")).desired_width(f32::INFINITY));
                            let r = ui.add(egui::TextEdit::singleline(&mut self.u_pass2).password(true).hint_text(tr("Repeat passphrase")).desired_width(f32::INFINITY));
                            go |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.label(egui::RichText::new(tr("There is no password reset. If you forget it, the data can't be recovered.")).small().color(IDLE));
                            // No "remember my passphrase" on the live USB: the stick must be useless without it.
                            if !is_live() { ui.checkbox(&mut self.remember_pass, tr("Remember my passphrase on this device")).on_hover_text(remember_hint); }
                            ui.checkbox(&mut self.u_auto_backup, tr("Back up for all friends automatically"))
                                .on_hover_text(tr("Once you link a cloud account, text your new friends haven't received yet waits in your own cloud storage (encrypted). You can change this any time in Settings > Cloud backups."));
                            go |= ui.add_sized([ui.available_width(), 32.0], egui::Button::new(egui::RichText::new(tr("Create profile")).color(Color32::WHITE)).fill(accent())).clicked();
                            ui.add_space(8.0);
                            if ui.link(tr("I already have an account on another device")).clicked() { self.gate = Gate::Receive; self.u_err.clear(); }
                            self.cloud_signin_buttons(ui);
                            if self.live_base.as_deref().is_some_and(live_has_identities) { if ui.link(tr("Use a different identity")).clicked() { self.back_to_pick(); } }
                        }
                        Gate::Pick => self.pick_ui(ui),
                        Gate::Unlock => {
                            ui.label(egui::RichText::new(tr("Welcome back")).strong().size(18.0));
                            if let Some(base) = &self.live_base {
                                let slug = if &self.data_dir == base { String::new() } else { self.data_dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string() };
                                ui.label(egui::RichText::new(format!("{}: {}", tr("Identity"), identity_label(base, &slug))).small().color(MUTED));
                            }
                            let r = ui.add(egui::TextEdit::singleline(&mut self.u_pass).password(true).hint_text(tr("Passphrase")).desired_width(f32::INFINITY));
                            let once = egui::Id::new("unlock-autofocus");
                            if !ui.data(|d| d.get_temp::<bool>(once).unwrap_or(false)) { r.request_focus(); ui.data_mut(|d| d.insert_temp(once, true)); }
                            go |= (r.lost_focus() || r.has_focus()) && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            // No "remember my passphrase" on the live USB.
                            if !is_live() { ui.checkbox(&mut self.remember_pass, tr("Remember my passphrase on this device")).on_hover_text(remember_hint); }
                            go |= ui.add_sized([ui.available_width(), 32.0], egui::Button::new(egui::RichText::new(tr("Unlock")).color(Color32::WHITE)).fill(accent())).clicked();
                            if self.live_base.is_some() { ui.add_space(6.0); if ui.link(tr("Use a different identity")).clicked() { self.back_to_pick(); } }
                        }
                        Gate::Receive => self.receive_ui(ui),
                    }
                    if !self.u_err.is_empty() { ui.add_space(4.0); ui.colored_label(DND, i18n::tr_err(&self.u_err)); }
                    if go { self.unlock(); }
                });
                // Live USB build stamp + detected resolution, so it's unmistakable which build is
                // running and what mode the screen is actually in.
                if is_live() {
                    let b = live_build_stamp().unwrap_or_else(|| "?".into());
                    let res = self.disp_modes.iter().find(|(_, c)| *c).map(|(m, _)| m.clone()).unwrap_or_else(|| "?".into());
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new(format!("live build {b}  ·  {res}  ·  {}", renderer())).small().color(IDLE));
                    if draws_in_software() { ui.label(egui::RichText::new(tr("The graphics card isn't being used, so the processor draws everything. A lower resolution makes it faster.")).small().color(MUTED)); }
                }
            });
        });
        if self.incoming.running { ctx.request_repaint_after(Duration::from_millis(300)); } else { ctx.request_repaint_after(Duration::from_secs(1)); }
    }

    /// Live USB: back to the identity picker (drops the typed passphrase/name).
    fn back_to_pick(&mut self) {
        if let Some(base) = self.live_base.clone() {
            self.data_dir = base;
            self.u_pass.clear(); self.u_pass2.clear(); self.u_name.clear(); self.u_err.clear();
            self.remember_pass = false; self.pass_saved = false; self.auto_unlock = false;
            self.gate = Gate::Pick;
        }
    }

    /// Live USB: switch the active data folder to identity `slug` and jump to unlock (if it already
    /// has a vault) or create. Each identity is its own folder — vault, Tor state, settings and
    /// preferences — so friends/servers/settings are never shared between identities.
    fn choose_identity(&mut self, slug: &str) {
        let Some(base) = self.live_base.clone() else { return };
        let dir = identity_dir(&base, slug);
        self.prefs = prefs::Prefs::load(&dir);
        i18n::set_lang(&self.prefs.language);
        self.settings = Settings::defaults(dir.clone());
        self.settings_snapshot = format!("{:?}", self.settings);
        let exists = reaper_node::state::vault_exists(&dir);
        self.data_dir = dir;
        self.u_pass.clear(); self.u_pass2.clear(); self.u_err.clear();
        self.remember_pass = false; self.pass_saved = false; self.auto_unlock = false;
        self.gate = if exists { Gate::Unlock } else { Gate::Create };
        // Its passphrase is saved on this device: open it right away (never on the live USB).
        if exists && !is_live() {
            if let Some(p) = saved_pass::load(&self.data_dir) { self.u_pass = p; self.remember_pass = true; self.pass_saved = true; self.auto_unlock = true; }
        }
    }

    /// Live USB: before creating/opening an account, make sure `data_dir` points at an identity
    /// folder (derived from `label`) rather than the base, so each account lands in its own folder.
    /// No-op off the live USB or once an identity folder is already selected.
    fn ensure_live_identity_dir(&mut self, label: &str) {
        let Some(base) = self.live_base.clone() else { return };
        if self.data_dir != base { return; }
        // Off the live USB the device's first identity goes where it always did: the base folder.
        if !is_live() && list_identities(&base).is_empty() { return; }
        let slug = identity_slug(&base, if label.trim().is_empty() { "account" } else { label });
        let dir = base.join("identities").join(slug);
        self.prefs = prefs::Prefs::load(&dir);
        self.settings = Settings::defaults(dir.clone());
        self.settings_snapshot = format!("{:?}", self.settings);
        self.data_dir = dir;
    }

    /// Live USB: the identity picker shown before unlock/create.
    fn pick_ui(&mut self, ui: &mut egui::Ui) {
        let Some(base) = self.live_base.clone() else { return };
        ui.label(egui::RichText::new(tr("Choose an identity")).strong().size(18.0));
        ui.label(egui::RichText::new(if is_live() { tr("Each identity is separate — its own friends, servers and settings. Nothing is shared between them. This USB keeps no saved login, so every identity needs its passphrase each time.") } else { tr("Each identity is separate — its own friends, servers and settings. Nothing is shared between them. One whose passphrase is saved on this device opens right away.") }).small().color(MUTED));
        ui.add_space(8.0);
        let ids = list_identities(&base);
        if ids.is_empty() {
            ui.label(egui::RichText::new(tr("No identities yet — create the first one below.")).small().color(IDLE));
        } else {
            for id in &ids {
                if ui.add_sized([ui.available_width(), 30.0], egui::Button::new(identity_label(&base, id))).clicked() { self.choose_identity(id); }
            }
        }
        ui.add_space(10.0); ui.separator(); ui.add_space(6.0);
        ui.label(egui::RichText::new(tr("New identity")).strong());
        let r = ui.add(egui::TextEdit::singleline(&mut self.id_name).hint_text(tr("Name (e.g. work, personal)")).desired_width(f32::INFINITY));
        let go = (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
            || ui.add_sized([ui.available_width(), 30.0], egui::Button::new(egui::RichText::new(tr("Create identity")).color(Color32::WHITE)).fill(accent())).clicked();
        if go && !self.id_name.trim().is_empty() {
            let label = self.id_name.trim().to_string();
            let slug = identity_slug(&base, &label);
            self.choose_identity(&slug); // a fresh folder has no vault, so this lands on Create
            self.u_name = label;         // prefill the display name
            self.id_name.clear();
        }
        // Sign in with Google Drive / Dropbox to add an identity backed by your cloud.
        self.cloud_signin_buttons(ui);
    }

    fn receive_ui(&mut self, ui: &mut egui::Ui) {
        // Two ways in: an account export file (old device can be off), or a live transfer.
        if !self.incoming.running { self.import_section(ui); ui.add_space(8.0); ui.separator(); ui.add_space(6.0); }
        if self.imp.running || self.imp.file.is_some() {
            if !self.u_err.is_empty() { ui.label(egui::RichText::new(&self.u_err).small().color(DND)); }
            if !self.imp.running && ui.link(tr("Back")).clicked() { self.imp = Default::default(); self.gate = if reaper_node::state::vault_exists(&self.data_dir) { Gate::Unlock } else { Gate::Create }; }
            return;
        }
        ui.label(egui::RichText::new(tr("Link or move your account here")).strong().size(18.0));
        ui.label(egui::RichText::new(tr("On your other device: Settings > My Account > Link another device (both keep working) or Move to a new device. Scan its QR code or paste the string it shows. It works once and expires after 5 minutes.")).small().color(MUTED));
        ui.add_space(6.0);
        let have_bundle = self.incoming.bundle.lock().unwrap().is_some();
        if !self.incoming.running {
            self.sync_qr_buttons(ui);
            ui.add(egui::TextEdit::multiline(&mut self.u_sync).desired_rows(3).hint_text("anarchia-sync1:…").desired_width(f32::INFINITY));
            if ui.add_sized([ui.available_width(), 30.0], egui::Button::new(egui::RichText::new(tr("Connect")).color(Color32::WHITE)).fill(accent())).clicked() { self.start_receive(); }
        } else {
            let status = self.incoming.status.lock().unwrap().clone();
            if !have_bundle && !status.contains(':') { ui.horizontal(|ui| { ui.spinner(); ui.label(&status); }); } else { ui.label(&status); }
            if let (Some(code), false) = (self.incoming.code.lock().unwrap().clone(), have_bundle) {
                ui.add_space(6.0);
                ui.label(tr("Type this code on your old device:"));
                ui.label(egui::RichText::new(format!("{} {}", &code[..3], &code[3..])).monospace().size(30.0).strong().color(BRIGHT));
                ui.label(egui::RichText::new(tr("Only continue if you started this yourself. Never type a code someone else gives you.")).small().color(IDLE));
            }
            if have_bundle {
                ui.add(egui::TextEdit::singleline(&mut self.u_pass).password(true).hint_text(tr("New passphrase for this device (8+)")).desired_width(f32::INFINITY));
                ui.add(egui::TextEdit::singleline(&mut self.u_pass2).password(true).hint_text(tr("Repeat passphrase")).desired_width(f32::INFINITY));
                if ui.add_sized([ui.available_width(), 30.0], egui::Button::new(egui::RichText::new(tr("Finish")).color(Color32::WHITE)).fill(accent())).clicked() { self.finish_receive(); }
            } else if status.contains(':') && ui.button(tr("Try again")).clicked() { self.incoming = Incoming::default(); }
        }
        if !self.incoming.running && ui.link(tr("Back")).clicked() { self.gate = if reaper_node::state::vault_exists(&self.data_dir) { Gate::Unlock } else { Gate::Create }; }
    }

    /// Big image view, like Discord: dark backdrop, mouse wheel / buttons zoom (around the pointer),
    /// drag to pan, double-click to reset, Esc or a click on the backdrop closes.
    pub fn image_viewer(&mut self, ctx: &egui::Context, p: &Path) {
        let screen = ctx.screen_rect();
        let id = egui::Id::new("image-viewer");
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let (mut zoom, mut pan): (f32, Vec2) = ctx.data(|d| d.get_temp(id).unwrap_or((1.0, Vec2::ZERO)));
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        egui::Area::new(id).order(egui::Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            let bg = ui.allocate_rect(screen, egui::Sense::click());
            ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(220));
            let Some(img) = self.images.get(ctx, p) else { ui.painter().text(screen.center(), egui::Align2::CENTER_CENTER, tr("Can't show this image."), egui::FontId::proportional(16.0), MUTED); if bg.clicked() { close = true; } return };
            let tex = img.texture(ctx, true).clone();
            let sz = tex.size_vec2();
            let fit = ((screen.width() - 80.0) / sz.x).min((screen.height() - 120.0) / sz.y).min(1.0);
            let shown = sz * fit * zoom;
            let rect = egui::Rect::from_center_size(screen.center() + pan, shown);
            let r = ui.interact(rect, id.with("img"), egui::Sense::click_and_drag());
            ui.painter().image(tex.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
            if r.dragged() { pan += r.drag_delta(); }
            if r.double_clicked() { if (zoom - 1.0).abs() < 0.01 { zoom = 2.5; } else { zoom = 1.0; pan = Vec2::ZERO; } }
            let scroll = ui.input(|i| i.raw_scroll_delta.y + i.smooth_scroll_delta.y * 0.0);
            let pinch = ui.input(|i| i.zoom_delta());
            let mut factor = pinch;
            if scroll != 0.0 { factor *= (scroll * 0.0025).exp(); }
            if (factor - 1.0).abs() > 1e-4 {
                let new = (zoom * factor).clamp(0.2, 12.0);
                // Zoom around the pointer.
                if let Some(ptr) = ui.input(|i| i.pointer.hover_pos()) { let rel = ptr - (screen.center() + pan); pan -= rel * (new / zoom - 1.0); }
                zoom = new;
            }
            if bg.clicked() && !r.hovered() { close = true; }
            // Top bar: name, zoom, open/original, close.
            let bar = egui::Rect::from_min_size(screen.min, Vec2::new(screen.width(), 40.0));
            ui.painter().rect_filled(bar, 0.0, Color32::from_black_alpha(140));
            ui.allocate_ui_at_rect(bar.shrink2(Vec2::new(12.0, 6.0)), |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&name).color(BRIGHT));
                    ui.label(egui::RichText::new(format!("{}×{}", sz.x as u32, sz.y as u32)).small().color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("✖").on_hover_text(tr("Close (Esc)")).clicked() { close = true; }
                        if ui.button(tr("Open original")).clicked() { ui_chat::open_path(p); }
                        if ui.button("➕").on_hover_text(tr("Zoom in")).clicked() { zoom = (zoom * 1.25).min(12.0); }
                        ui.label(egui::RichText::new(format!("{:.0}%", fit * zoom * 100.0)).small().monospace());
                        if ui.button("➖").on_hover_text(tr("Zoom out")).clicked() { zoom = (zoom / 1.25).max(0.2); }
                        if ui.button(tr("Reset")).clicked() { zoom = 1.0; pan = Vec2::ZERO; }
                    });
                });
            });
        });
        if close { self.modal = Modal::None; ctx.data_mut(|d| d.remove::<(f32, Vec2)>(id)); } else { ctx.data_mut(|d| d.insert_temp(id, (zoom, pan))); }
    }

    /// A video filling the whole window (and the screen), with the same controls. Esc leaves.
    fn fullscreen_video(&mut self, ctx: &egui::Context) {
        let Some(key) = self.fullscreen else { return };
        let pl = match key {
            FsKey::File(id) => self.videos.get_mut(&id),
            FsKey::Card(m, i) => self.cards.get_mut(&(m, i)).and_then(|c| c.player.as_mut()),
            FsKey::Media => None,
        };
        let leave = |ctx: &egui::Context| ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        let Some(pl) = pl else { self.fullscreen = None; leave(ctx); return };
        if !ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) { ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true)); }
        let screen = ctx.screen_rect();
        let mut exit = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut stop = false;
        egui::Area::new(egui::Id::new("fs-video")).order(egui::Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            ui.painter().rect_filled(screen, 0.0, Color32::BLACK);
            let avail = Vec2::new(screen.width(), screen.height() - 44.0);
            let k = (avail.x / 16.0).min(avail.y / 9.0);
            // ffmpeg renders at (at most) 1920x1080 physical pixels; egui scales the rest.
            let ppp = ctx.pixels_per_point();
            let (w, h) = (((16.0 * k * ppp).min(1920.0) / ppp) as usize, ((9.0 * k * ppp).min(1080.0) / ppp) as usize);
            let size = Vec2::new(16.0 * k, 9.0 * k);
            let top = screen.min + Vec2::new((screen.width() - size.x) / 2.0, (avail.y - size.y) / 2.0);
            ui.allocate_ui_at_rect(egui::Rect::from_min_size(top, Vec2::new(size.x, size.y + 40.0)), |ui| {
                pl.resize(w, h);
                match pl.poll(ctx) {
                    Ok(Some(tex)) => {
                        let r = ui.add(egui::Image::new((tex.id(), size)).sense(egui::Sense::click()));
                        if r.double_clicked() { exit = true; } else if r.clicked() { pl.toggle(); }
                        if pl.paused || pl.finished() { widgets::play_badge(ui, r.rect); }
                    }
                    Ok(None) => { ui.allocate_ui(size, |ui| ui.centered_and_justified(|ui| ui.spinner())); }
                    Err(e) => { ui.colored_label(DND, e); stop = true; }
                }
                let (full, st) = player::controls(ui, pl, size.x);
                if full { exit = true; }
                stop |= st;
            });
            if ctx.input(|i| i.key_pressed(egui::Key::Space)) { pl.toggle(); }
        });
        ctx.request_repaint_after(Duration::from_millis(33));
        if stop {
            match key { FsKey::File(id) => { self.videos.remove(&id); } FsKey::Card(m, i) => { if let Some(c) = self.cards.get_mut(&(m, i)) { c.player = None; } } FsKey::Media => {} }
            exit = true;
        }
        if exit { self.fullscreen = None; leave(ctx); }
    }

    /// Tor connection events and errors (the 📜 button next to the Tor status).
    fn tor_log_window(&mut self, ctx: &egui::Context) {
        if !self.show_tor_log { return; }
        let mut open = true;
        egui::Window::new(tr("Tor log")).open(&mut open).default_size([640.0, 420.0]).resizable(true).fit(ctx).show(ctx, |ui| {
            ui.horizontal(|ui| {
                match self.tor_status() {
                    TorStatus::Starting => { ui.spinner(); ui.label(tr("Connecting to Tor…")); }
                    TorStatus::Ready(o) => { ui.colored_label(GREEN, tr("Tor connected")); ui.label(egui::RichText::new(o).small().monospace().color(DIM)); }
                    TorStatus::Failed(e) => { ui.colored_label(DND, format!("{}: {e}", tr("Tor failed"))); }
                }
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.log_all, tr("Also show app warnings"));
                if ui.button(format!("📋 {}", tr("Copy"))).clicked() {
                    let text: String = applog::entries().iter().filter(|e| self.log_all || e.source == applog::Source::Tor).map(|e| format!("{} {:?} {}\n", e.at.format("%Y-%m-%d %H:%M:%S"), e.level, e.text)).collect();
                    ui.ctx().copy_text(text);
                }
                if ui.button(tr("Clear")).clicked() { applog::clear(); }
            });
            ui.separator();
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                let list = applog::entries();
                let shown: Vec<_> = list.iter().filter(|e| self.log_all || e.source == applog::Source::Tor).collect();
                if shown.is_empty() { ui.label(egui::RichText::new(tr("Nothing yet.")).color(DIM)); }
                for e in shown {
                    let col = match e.level { applog::Level::Error => DND, applog::Level::Warn => IDLE, _ => TEXT };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(e.at.format("%H:%M:%S").to_string()).small().monospace().color(DIM));
                        ui.label(egui::RichText::new(&e.text).small().color(col));
                    });
                }
            });
        });
        ctx.request_repaint_after(Duration::from_secs(1));
        if !open { self.show_tor_log = false; }
    }

    fn toast_ui(&mut self, ctx: &egui::Context) {
        let msg = self.flash.lock().unwrap().clone();
        if msg.is_empty() { return; }
        let id = egui::Id::new("toast-time");
        // Read the clock BEFORE touching egui's memory: calling ctx.input() inside ctx.data_mut()
        // takes egui's lock twice and freezes the window (this was the "stops responding when a
        // message or friend request arrives" bug: it happened the first time each toast showed).
        let now_t = ctx.input(|i| i.time);
        let t0: f64 = ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(id.with(&msg), || now_t));
        let age = ctx.input(|i| i.time) - t0;
        if age > 5.0 { self.flash.lock().unwrap().clear(); return; }
        egui::Area::new(egui::Id::new("toast")).anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -90.0)).show(ctx, |ui| {
            egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(10.0).stroke(egui::Stroke::new(1.0_f32, accent())).show(ui, |ui| {
                ui.set_max_width(420.0);
                if ui.add(egui::Label::new(egui::RichText::new(i18n::tr_err(&msg)).color(BRIGHT)).sense(egui::Sense::click())).clicked() { self.flash.lock().unwrap().clear(); }
            });
        });
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn paint_wallpaper(&mut self, ui: &mut egui::Ui) {
        use reaper_core::settings::Background;
        let rect = ui.max_rect().expand(16.0);
        let a = &self.settings.appearance;
        match &a.background {
            Background::Default => {}
            Background::Color(c) => { ui.painter().rect_filled(rect, 0.0, hex(*c)); }
            Background::Image(p) => {
                if self.wallpaper.as_ref().map_or(true, |(wp, _)| wp != p) {
                    // Read once, on a thread of its own (a big picture takes a while; a missing one isn't tried again).
                    if self.wallpaper_next.as_ref().map_or(true, |(wp, _)| wp != p) {
                        let (tx, rx) = std::sync::mpsc::channel();
                        let (p2, ctx) = (p.clone(), ui.ctx().clone());
                        std::thread::spawn(move || {
                            let _ = tx.send(std::fs::read(p2).ok().and_then(|b| image::load_from_memory(&b).ok()).map(|img| {
                                let img = img.thumbnail(2560, 1440).to_rgba8();
                                egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw())
                            }));
                            ctx.request_repaint();
                        });
                        self.wallpaper_next = Some((p.clone(), rx));
                    }
                    if let Some(ci) = self.wallpaper_next.as_ref().and_then(|(_, rx)| rx.try_recv().ok()).flatten() {
                        self.wallpaper = Some((p.clone(), ui.ctx().load_texture("wallpaper", ci, egui::TextureOptions::LINEAR)));
                        self.wallpaper_next = None;
                    }
                }
                if let Some((_, t)) = &self.wallpaper {
                    // Cover the panel, keep aspect.
                    let (iw, ih) = (t.size()[0] as f32, t.size()[1] as f32);
                    let k = (rect.width() / iw).max(rect.height() / ih);
                    let (uw, uh) = (rect.width() / (iw * k), rect.height() / (ih * k));
                    let uv = egui::Rect::from_min_max(egui::pos2((1.0 - uw) / 2.0, (1.0 - uh) / 2.0), egui::pos2((1.0 + uw) / 2.0, (1.0 + uh) / 2.0));
                    ui.painter().image(t.id(), rect, uv, Color32::WHITE);
                    ui.painter().rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(CHAT.r(), CHAT.g(), CHAT.b(), (a.wallpaper_dim.clamp(0.0, 1.0) * 255.0) as u8));
                }
            }
        }
    }
}

/// Write every panic (with a backtrace) to `crash.log` in the data folder. The release build has no
/// console, so without this a panic just closes the window with no trace.
fn install_crash_log(dir: PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z");
        let entry = format!("==== {when} | Anarchia {} | thread '{thread}' ====\n{info}\n{bt}\n\n", env!("CARGO_PKG_VERSION"));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("crash.log");
        // Keep the log small: start over once it passes 1 MB.
        let append = std::fs::metadata(&path).map_or(true, |m| m.len() < 1024 * 1024);
        let _ = std::fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, entry.as_bytes()));
        applog::push(applog::Source::App, format!("crash: {info}"));
        default(info);
    }));
}

/// The release exe is a GUI program; when run from a console for the build helpers, print there.
#[cfg(windows)]
unsafe fn attach_console() {
    extern "system" { fn AttachConsole(pid: u32) -> i32; }
    AttachConsole(u32::MAX); // ATTACH_PARENT_PROCESS
}

/// Cloud provider app keys: `cloud-keys.json` next to anarchia.exe wins, then the copy built in
/// from the project's cloud-keys.json, then ANARCHIA_* (or older REAPER_*) environment variables.
fn cloud_keys() -> AppKeys {
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("cloud-keys.json")));
    if let Some(p) = beside.filter(|p| p.exists()) { return AppKeys::from_file_or_env(&p); }
    // Built-in copy of the project's cloud-keys.json, parsed straight from memory (no temp file —
    // that step used to silently fail on the live USB, leaving no Google Drive/Dropbox buttons).
    let built: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../cloud-keys.json"));
    AppKeys::from_str_or_env(built)
}

/// Window / taskbar icon (the exe icon is embedded by build.rs from the same file).
fn app_icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png")).map(|i| i.resize(256, 256, image::imageops::FilterType::Lanczos3).to_rgba8());
    match img { Ok(i) => egui::IconData { width: i.width(), height: i.height(), rgba: i.into_raw() }, Err(_) => egui::IconData::default() }
}

/// The desktop app (the `anarchia` executable calls this).
pub fn desktop_main() -> eframe::Result<()> {
    // Build helpers (no window): bundle translation models / try a translation.
    let args: Vec<String> = std::env::args().collect();
    // WebKitGTK (the embedded video/audio player on Linux) paints video as a black rectangle inside
    // VMs / software-GL setups because its newer DMABUF GL renderer has no real GPU to talk to. Turn
    // that renderer off (harmless on real GPUs — it just uses the older path), and in an actual VM
    // also disable GL compositing entirely, which VirtualBox needs to draw video at all. Must run
    // before gtk::init()/any webview; only set when unset so a user can still override.
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
        let vm = std::fs::read_to_string("/sys/class/dmi/id/product_name")
            .map(|s| { let s = s.to_lowercase(); ["virtualbox", "vmware", "qemu", "kvm", "bochs", "virtual machine"].iter().any(|v| s.contains(v)) })
            .unwrap_or(false);
        // VirtualBox on a Windows host that uses Hyper-V hides the processor's AVX instructions, and
        // WebKit's quick WebAssembly compiler crashes without them (the game closed after some seconds).
        // The game's window gets a repaired copy of that library; failing that, the compiler is turned
        // off, which starts the game many times more slowly.
        let avx = std::fs::read_to_string("/proc/cpuinfo").map_or(true, |c| !c.contains("flags") || c.split_whitespace().any(|w| w == "avx"));
        if !avx {
            // (Whatever the variable says here: it comes from Anarchia's main window, see below.)
            #[cfg(target_arch = "x86_64")]
            if args.get(1).map(|a| a.as_str()) == Some("--game-window") { world::restart_without_avx(); }
            if std::env::var_os("JSC_useBBQJIT").is_none() { std::env::set_var("JSC_useBBQJIT", "0"); }
        }
        // (Not for the game's window: WebGL needs compositing.)
        if vm && args.get(1).map(|a| a.as_str()) != Some("--game-window") && std::env::var_os("WEBKIT_DISABLE_COMPOSITING_MODE").is_none() {
            std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
        }
    }
    #[cfg(target_os = "linux")]
    let _ = gtk::init();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    match args.get(1).map(|a| a.as_str()) {
        Some("--world-server") => {
            let a: Vec<std::ffi::OsString> = std::env::args_os().collect();
            std::process::exit(if a.len() == 4 { world::server_main(&a[2], &a[3]) } else { 2 });
        }
        Some("--game-window") => return world::game_window(),
        _ => {}
    }
    if args.get(1).map(|a| a.as_str()) == Some("--bundle-models") {
        #[cfg(windows)] unsafe { attach_console(); }
        let dir = args.get(2).cloned().unwrap_or_else(|| "models".into());
        if let Err(e) = translate::bundle_models(&dir, &args[3.min(args.len())..]) { eprintln!("{e}"); std::process::exit(1); }
        return Ok(());
    }
    if args.get(1).map(|a| a.as_str()) == Some("--translate") && args.len() >= 5 {
        #[cfg(windows)] unsafe { attach_console(); }
        match translate::cli_translate(&args[2], &args[3], &args[4..].join(" ")) { Ok(t) => println!("{t}"), Err(e) => { eprintln!("{e}"); std::process::exit(1); } }
        return Ok(());
    }
    if args.get(1).map(|a| a.as_str()) == Some("--list-cameras") {
        #[cfg(windows)] unsafe { attach_console(); }
        let cams = media::list_cameras();
        if cams.is_empty() { println!("no cameras found"); } else { for c in cams { println!("camera: {c}"); } }
        return Ok(());
    }
    if args.get(1).map(|a| a.as_str()) == Some("--embed-test") {
        // Check the embedded player on its own: a window showing one video.
        let url = args.get(2).cloned().unwrap_or_else(|| "https://www.youtube.com/watch?v=aqz-KE-bpKQ".into());
        let (_, embed) = embed::trusted_embed(&url).expect("not a trusted video link");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("rt");
        let _g = rt.enter();
        struct T { p: Option<embed::WebPlayer>, url: String }
        impl eframe::App for T {
            fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
                // Same as the app: GTK (the web view) runs on this thread and has to be pumped.
                #[cfg(target_os = "linux")]
                while gtk::events_pending() { gtk::main_iteration_do(false); }
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.label("Anarchia embed test");
                    let (r, _) = ui.allocate_exact_size(Vec2::new(640.0, 360.0), egui::Sense::hover());
                    if self.p.is_none() { match embed::WebPlayer::new(frame, FsKey::File([0; 16]), embed::Content::Embed(self.url.clone()), ctx.clone()) { Ok(p) => self.p = Some(p), Err(e) => { ui.label(e); } } }
                    if let Some(p) = self.p.as_mut() { p.place(Some(r), ctx.pixels_per_point()); }
                });
            }
        }
        let opts = eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_inner_size([700.0, 440.0]).with_title("Anarchia embed test"), ..Default::default() };
        return eframe::run_native("embed-test", opts, Box::new(move |_| Box::new(T { p: None, url: embed })));
    }
    let dir = data_dir();
    #[cfg(windows)]
    if tray::wake_running(&dir) { return Ok(()); }
    migrate_data_dir(&dir);
    install_crash_log(dir.clone());
    start_watchdog(dir);
    applog::install();
    let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio runtime"));
    // The UI thread calls engine functions that start background tasks (accept a friend, change
    // status, send to a server...). They need a runtime context on this thread, or they panic.
    let _rt_guard = rt.enter();
    let opts = eframe::NativeOptions {
        // ANARCHIA_KIOSK (the VM image): fill the screen, there's no window manager to maximise it.
        viewport: egui::ViewportBuilder::default().with_inner_size([1360.0, 820.0]).with_min_inner_size([960.0, 560.0]).with_title("Anarchia").with_drag_and_drop(true).with_icon(app_icon())
            .with_fullscreen(std::env::var("ANARCHIA_KIOSK").map_or(false, |v| !v.trim().is_empty())),
        ..Default::default()
    };
    eframe::run_native("Anarchia", opts, Box::new(move |cc| { note_renderer(cc); Box::new(App::new(cc, rt)) }))
}

/// Android: the app, started by the Android crate's `android_main`.
#[cfg(target_os = "android")]
pub use winit::platform::android::activity::AndroidApp;
#[cfg(target_os = "android")]
pub fn android_main(app: AndroidApp) {
    use winit::platform::android::EventLoopBuilderExtAndroid;
    if let Some(p) = app.internal_data_path() { let _ = ANDROID_DATA.set(p); }
    *platform::ANDROID_APP.lock().unwrap() = Some(app.clone());
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    platform::android_setup();
    APP_RUNNING.store(true, std::sync::atomic::Ordering::SeqCst);
    let dir = data_dir();
    install_crash_log(dir.clone());
    applog::install();
    // The engine kept running since the app was last closed: its runtime too.
    let kept = KEPT.lock().unwrap().as_ref().map(|k| k.rt.clone());
    let rt = kept.unwrap_or_else(|| Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio runtime")));
    let _rt_guard = rt.enter();
    let opts = eframe::NativeOptions {
        event_loop_builder: Some(Box::new(move |b| { b.with_android_app(app); })),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("Anarchia", opts, Box::new(move |cc| Box::new(App::new(cc, rt)))) { let _ = append_log(&dir, &format!("eframe: {e}\n")); }
    APP_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// iOS: the app entry, reached from the Xcode project's `main` (tools/ios/main.m) through the
/// `anarchia-ios` crate's `anarchia_ios_main`. winit runs UIApplicationMain; the Objective-C glue
/// (tools/ios/AnarchiaGlue.m) requests notification permission and wires `UIApplication` lifecycle to
/// `ios_set_foreground`. Never returns (the UIKit run loop takes over).
#[cfg(target_os = "ios")]
pub fn ios_main() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = data_dir();
    install_crash_log(dir.clone());
    applog::install();
    let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio runtime"));
    let _rt_guard = rt.enter();
    // iOS renders through wgpu (Metal); glow/glutin don't build for iOS.
    let opts = eframe::NativeOptions { renderer: eframe::Renderer::Wgpu, ..Default::default() };
    if let Err(e) = eframe::run_native("Anarchia", opts, Box::new(move |cc| Box::new(App::new(cc, rt)))) { let _ = append_log(&dir, &format!("eframe: {e}\n")); }
}

/// The app (with its own engine) is running in this process: the background check stays out.
#[cfg(target_os = "android")]
static APP_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Android's 15-minute job (app closed): what's new, as (title, body) notifications. Reads the
/// check list the app saved, looks over Tor, remembers what it saw.
#[cfg(target_os = "android")]
pub fn android_bg_check(files_dir: PathBuf) -> Vec<(String, String)> {
    // On screen: the app itself is connected and notifies. In the background (Android keeps the
    // process but stops it), check anyway: that's exactly when nothing else will.
    if APP_RUNNING.load(std::sync::atomic::Ordering::SeqCst) && on_screen() { return vec![]; }
    // The engine is still connected (kept running after the screen closed): it notifies itself.
    if KEPT.lock().unwrap().is_some() { return vec![]; }
    let _ = ANDROID_DATA.set(files_dir);
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = data_dir();
    let Ok(raw) = std::fs::read(dir.join(BG_LIST)) else { return vec![] };
    let Ok(list) = postcard::from_bytes::<reaper_node::bgcheck::BgList>(&raw) else { return vec![] };
    if list.friends.is_empty() && list.servers.is_empty() && list.inbox.is_none() && list.member_files.is_empty() { return vec![]; }
    let mut seen: reaper_node::bgcheck::BgSeen = std::fs::read(dir.join(BG_SEEN)).ok().and_then(|b| postcard::from_bytes(&b).ok()).unwrap_or_default();
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build() else { return vec![] };
    let notes = rt.block_on(async {
        let work = async {
            let client = reaper_tor::TorTransport::client_only(&dir.join("tor-bg")).await.map_err(|e| e.to_string())?;
            // (The API key lets it see new comments on my Google Drive files: pings, friend requests.)
            let reader = CloudReader::with_google_key(Arc::new(TorHttp::new(client)), cloud_keys().google_api_key);
            Ok::<_, String>(reaper_node::bgcheck::bg_check(&list, &mut seen, reader.as_ref()).await)
        };
        match tokio::time::timeout(Duration::from_secs(240), work).await { Ok(Ok(n)) => n, Ok(Err(e)) => { applog::push(applog::Source::Tor, format!("background check: {e}")); vec![] } Err(_) => vec![] }
    });
    if let Ok(b) = postcard::to_allocvec(&seen) { let _ = std::fs::write(dir.join(BG_SEEN), b); }
    notes.into_iter().map(|n| (n.title, n.body)).collect()
}
/// The background check's files (in the app's private folder).
#[cfg(target_os = "android")]
const BG_LIST: &str = "bg-list.bin";
#[cfg(target_os = "android")]
const BG_SEEN: &str = "bg-seen.bin";

/// The app's window has focus (set on every frame; Android sends a last frame without focus when
/// the app goes to the background).
static FOCUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The app is on screen and in use (phones: Android says so; the window's focus as well).
pub fn on_screen() -> bool { FOCUSED.load(std::sync::atomic::Ordering::Relaxed) && platform::app_visible() }

/// The screen to wake when the engine has news (None while no screen is open).
static REPAINT: Mutex<Option<egui::Context>> = Mutex::new(None);
/// Phones: the engine (and what the screen shares with it) while the app is closed but kept running.
struct Kept {
    be: Backend,
    #[allow(dead_code)] // (read on Android only)
    rt: Arc<tokio::runtime::Runtime>,
    mixer_slot: Arc<Mutex<Option<Arc<Mutex<media::Mixer>>>>>,
    play_slot: Arc<Mutex<Option<Arc<Mutex<media::Playback>>>>>,
    remote_screen: Arc<media::RemoteScreen>,
    remote_cam: Arc<media::RemoteScreen>,
}
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
/// The running account (phones: written to the background check's list when Android pauses the app).
static BG_NODE: Mutex<Option<Node>> = Mutex::new(None);
/// The background check's list (phones): who to look for while the app is closed. Written only
/// when it changed.
fn write_bg_list(n: &Node) {
    if !cfg!(target_os = "android") { return; }
    let mut l = n.bg_list();
    l.written_at = 0; // compare without the time stamp
    static LAST: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let Ok(same) = postcard::to_allocvec(&l) else { return };
    if *LAST.lock().unwrap() == same { return; }
    l.written_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let Ok(b) = postcard::to_allocvec(&l) else { return };
    let d = data_dir(); let tmp = d.join("bg-list.tmp");
    if std::fs::write(&tmp, b).is_ok() && std::fs::rename(&tmp, d.join("bg-list.bin")).is_ok() { *LAST.lock().unwrap() = same; }
}
/// Android paused the app (it went to the background): save the background check's list now.
pub fn android_paused() { let n = BG_NODE.lock().unwrap().clone(); if let Some(n) = n { n.set_foreground(false); write_bg_list(&n); } }

/// iOS foreground/background, the mirror of Android's resume/pause. The Objective-C glue
/// (tools/ios/AnarchiaGlue.m) watches `UIApplication` and calls this through the `anarchia-ios`
/// crate's FFI (`anarchia_ios_foreground`/`_background`). Foreground: back to the user's chosen
/// status. Background: present as offline (exactly like Android) and, since a closed iPhone app
/// can't run to receive peer-to-peer messages or pings, warn the user — at most once every few
/// hours so it isn't spammy — that they won't get them on this phone until they reopen Anarchia.
#[cfg(target_os = "ios")]
pub fn ios_set_foreground(on: bool) {
    platform::ios::set_visible(on);
    if let Some(n) = BG_NODE.lock().unwrap().clone() { n.set_foreground(on); }
    if on { return; }
    static LAST_WARN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    if now.saturating_sub(LAST_WARN.load(std::sync::atomic::Ordering::Relaxed)) > 6 * 60 * 60 * 1000 {
        LAST_WARN.store(now, std::sync::atomic::Ordering::Relaxed);
        platform::system_notify(tr("Anarchia is closed"), tr("You won't get new messages or pings on this iPhone until you open Anarchia again."));
    }
}

/// Running without a desktop browser (the VM image sets ANARCHIA_NO_BROWSER).
pub fn vm_no_browser() -> bool { std::env::var("ANARCHIA_NO_BROWSER").map_or(false, |v| !v.trim().is_empty()) }
