//! User-controlled storage + privacy settings.
use crate::presence::Status;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Settings {
    pub data_dir: PathBuf,        // messages DB, keys, profile cache
    pub attachments_dir: PathBuf, // downloaded files (can be a different drive)
    pub auto_delete: AutoDelete,
    pub auto_download: AutoDownload,
    pub storage_saver: StorageSaver,
    pub gif_autoplay: GifAutoplay,
    pub status: Status,
    pub send_typing: bool,
    pub send_read_receipts: bool,
    pub mailbox_enabled: bool,
    pub mailbox_poll_secs: u32,            // how often to read friends' outboxes while Tor is down
    pub outbox_retention_days: Option<u32>, // delete my published messages after N days even if unacked
    pub calls_allow_direct: bool, // allow low-latency non-Tor calls when both sides opt in
    pub link_previews: LinkPreviewSettings,
    // ---- v2 ----
    /// UI language code ("en", "es", ...). Every window uses it.
    pub language: String,
    pub appearance: Appearance,
    /// Show friends what game I'm playing. Off by default.
    pub activity_sharing: bool,
    /// Extra games the user added: (process/exe name, display name).
    pub custom_games: Vec<(String, String)>,
    /// Delete cached images (pasted ones and received ones) after N days. None = never.
    pub image_cache_days: Option<u32>,
    pub voice: VoiceSettings,
    pub screenshare: ScreenShareSettings,
    pub notify: NotifySettings,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub enum Background { Default, Color([u8; 3]), Image(PathBuf) }

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Appearance {
    pub accent: [u8; 3],
    pub background: Background,
    /// 0 = wallpaper fully visible, 1 = hidden behind the chat colour.
    pub wallpaper_dim: f32,
    pub ui_scale: f32,
    pub compact: bool,
}
impl Default for Appearance {
    fn default() -> Self { Appearance { accent: [0x58, 0x65, 0xf2], background: Background::Default, wallpaper_dim: 0.6, ui_scale: 1.0, compact: false } }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct VoiceSettings {
    /// Device names as the OS reports them. None = system default.
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Applied to my mic BEFORE it is encoded and sent (1.0 = unchanged, up to 4.0).
    pub input_gain: f32,
    /// Applied to everything I hear (1.0 = unchanged, up to 4.0).
    pub output_gain: f32,
    /// Per friend playback volume, key = friend id hex. 1.0 = 100 %, up to 2.0.
    pub user_volume: HashMap<String, f32>,
    /// Below this level (0..1) the mic is treated as silence and not sent.
    pub noise_gate: f32,
}
impl Default for VoiceSettings {
    fn default() -> Self { VoiceSettings { input_device: None, output_device: None, input_gain: 1.0, output_gain: 1.0, user_volume: HashMap::new(), noise_gate: 0.01 } }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct ScreenShareSettings {
    pub fps: u32,
    /// Output height in lines (width follows the source aspect ratio).
    pub height: u32,
    /// JPEG quality 10..95.
    pub quality: u8,
    pub audio: bool,
    /// Volume of the shared audio as sent (0..2).
    pub audio_volume: f32,
    /// Volume I hear other people's shared audio at (0..2).
    pub incoming_audio_volume: f32,
}
impl Default for ScreenShareSettings {
    fn default() -> Self { ScreenShareSettings { fps: 20, height: 420, quality: 60, audio: true, audio_volume: 1.0, incoming_audio_volume: 1.0 } }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct NotifySettings { pub flash_taskbar: bool, pub sound: bool }
impl Default for NotifySettings { fn default() -> Self { NotifySettings { flash_taskbar: true, sound: true } } }

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct LinkPreviewSettings {
    /// Build previews for URLs I send (fetched over Tor by me, never by the receiver).
    pub send: bool,
    /// Show previews that friends send me.
    pub show: bool,
    /// Show the play button / allow inline playback of video previews.
    pub inline_video: bool,
    /// Start video downloads for inline playback without asking (bytes, 0 = ask first).
    pub autoplay_limit: u64,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct AutoDelete {
    pub messages_after_days: Option<u32>,    // None = keep forever
    pub attachments_after_days: Option<u32>, // downloaded files only
    /// Per-conversation override (key = contact discriminator or id hex).
    pub per_conversation: HashMap<String, Option<u32>>,
}

impl AutoDelete {
    pub fn message_cutoff(&self, conversation: &str, now: u64) -> Option<u64> {
        let days = self.per_conversation.get(conversation).copied().unwrap_or(self.messages_after_days)?;
        Some(now.saturating_sub(days as u64 * 86_400))
    }
    pub fn attachment_cutoff(&self, now: u64) -> Option<u64> {
        self.attachments_after_days.map(|d| now.saturating_sub(d as u64 * 86_400))
    }
}

/// Max size (bytes) to download automatically per type. 0 = never auto-download.
/// Anything above the limit shows a "Download (1.4 GB)" button instead.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct AutoDownload { pub images: u64, pub audio: u64, pub video: u64, pub other: u64 }

#[derive(Debug, PartialEq, Eq)]
pub enum DownloadDecision { Auto, AskUser }

impl AutoDownload {
    pub fn decide(&self, mime: &str, size: u64) -> DownloadDecision {
        let limit = match mime.split('/').next().unwrap_or("") {
            "image" => self.images, "audio" => self.audio, "video" => self.video, _ => self.other,
        };
        if limit > 0 && size <= limit { DownloadDecision::Auto } else { DownloadDecision::AskUser }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct StorageSaver {
    pub enabled: bool,
    pub cache_cap_bytes: Option<u64>,  // evict oldest downloads past this
    pub drop_thumbnails: bool,
    pub download_over_tor_only_when_idle: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum GifAutoplay { Always, OnHover, Never }

impl Settings {
    pub fn defaults(base: PathBuf) -> Self {
        Self {
            data_dir: base.join("data"), attachments_dir: base.join("downloads"),
            auto_delete: AutoDelete::default(),
            auto_download: AutoDownload { images: 5 * MIB, audio: 5 * MIB, video: 0, other: 0 },
            storage_saver: StorageSaver { enabled: false, cache_cap_bytes: None, drop_thumbnails: false, download_over_tor_only_when_idle: false },
            gif_autoplay: GifAutoplay::Always,
            status: Status::Online, send_typing: true, send_read_receipts: true,
            mailbox_enabled: true, mailbox_poll_secs: 60, outbox_retention_days: Some(14), calls_allow_direct: false,
            link_previews: LinkPreviewSettings { send: true, show: true, inline_video: true, autoplay_limit: 0 },
            language: "en".into(), appearance: Appearance::default(), activity_sharing: false, custom_games: vec![],
            image_cache_days: Some(30), voice: VoiceSettings::default(), screenshare: ScreenShareSettings::default(),
            notify: NotifySettings::default(),
        }
    }
    /// Copy for device transfer: machine-specific paths are reset by the new device.
    pub fn portable(&self, new_base: PathBuf) -> Settings {
        Settings { data_dir: new_base.join("data"), attachments_dir: new_base.join("downloads"), ..self.clone() }
    }
}

impl Settings {
    pub fn user_volume(&self, id_hex: &str) -> f32 { self.voice.user_volume.get(id_hex).copied().unwrap_or(1.0) }
    /// Settings as stored by v1 (before language/appearance/voice...). Only for migrating old data files.
    pub fn from_v1(v: SettingsV1) -> Settings {
        Settings {
            data_dir: v.data_dir, attachments_dir: v.attachments_dir, auto_delete: v.auto_delete, auto_download: v.auto_download,
            storage_saver: v.storage_saver, gif_autoplay: v.gif_autoplay, status: v.status, send_typing: v.send_typing,
            send_read_receipts: v.send_read_receipts, mailbox_enabled: v.mailbox_enabled, mailbox_poll_secs: v.mailbox_poll_secs,
            outbox_retention_days: v.outbox_retention_days, calls_allow_direct: v.calls_allow_direct, link_previews: v.link_previews,
            language: "en".into(), appearance: Appearance::default(), activity_sharing: false, custom_games: vec![],
            image_cache_days: Some(30), voice: VoiceSettings::default(), screenshare: ScreenShareSettings::default(), notify: NotifySettings::default(),
        }
    }
}

/// Frozen v1 layout (postcard is positional, so old files must be read with the old shape).
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct SettingsV1 {
    pub data_dir: PathBuf, pub attachments_dir: PathBuf, pub auto_delete: AutoDelete, pub auto_download: AutoDownload,
    pub storage_saver: StorageSaver, pub gif_autoplay: GifAutoplay, pub status: Status, pub send_typing: bool,
    pub send_read_receipts: bool, pub mailbox_enabled: bool, pub mailbox_poll_secs: u32, pub outbox_retention_days: Option<u32>,
    pub calls_allow_direct: bool, pub link_previews: LinkPreviewSettings,
}
