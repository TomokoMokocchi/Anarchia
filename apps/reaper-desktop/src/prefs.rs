//! The few settings needed BEFORE the encrypted data file is unlocked (the unlock screen must be in
//! the right language and colours). Stored as plain JSON next to the vault; contains nothing private.
use reaper_core::settings::Appearance;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Prefs {
    pub language: String,
    pub appearance: Appearance,
    /// Camera for video calls (device name as ffmpeg lists it). None = the first one found.
    #[serde(default)]
    pub camera: Option<String>,
    /// Translate messages written in another language (on this PC, offline). On by default.
    #[serde(default = "yes")]
    pub translate: bool,
    /// Translate into this language. None = the app's language.
    #[serde(default)]
    pub translate_to: Option<String>,
    /// "Don't ask again" on the link-Google-Drive suggestion.
    #[serde(default)]
    pub cloud_nag_off: bool,
    /// "Don't ask again" on the post-login "turn on cloud comments?" offer.
    #[serde(default)]
    pub comment_offer_off: bool,
    /// Phones: keep the engine connected after the app is closed (a foreground service with a
    /// permanent notification), so messages and pings arrive at once. On by default.
    #[serde(default = "yes")]
    pub keep_running: bool,
    /// Phones: Android's "no battery limits" question was shown once (asked again only from Settings).
    #[serde(default)]
    pub battery_asked: bool,
    /// When the account's copy of the shared part (`shared`) last matched this file.
    #[serde(default)]
    pub synced_at: u64,
}
fn yes() -> bool { true }

/// What goes along with the account (to my cloud, an account file, a new device). The rest is about
/// this device: its camera, its battery, staying connected.
#[derive(Serialize, Deserialize)]
struct Shared { translate: bool, translate_to: Option<String>, cloud_nag_off: bool, comment_offer_off: bool }

impl Default for Prefs { fn default() -> Self { Prefs { language: guess_language(), appearance: Appearance::default(), camera: None, translate: true, translate_to: None, cloud_nag_off: false, comment_offer_off: false, keep_running: true, battery_asked: false, synced_at: 0 } } }

impl Prefs {
    pub fn shared(&self) -> String {
        serde_json::to_string(&Shared { translate: self.translate, translate_to: self.translate_to.clone(), cloud_nag_off: self.cloud_nag_off, comment_offer_off: self.comment_offer_off }).unwrap_or_default()
    }
    pub fn take_shared(&mut self, json: &str) {
        let Ok(s) = serde_json::from_str::<Shared>(json) else { return };
        self.translate = s.translate; self.translate_to = s.translate_to; self.cloud_nag_off = s.cloud_nag_off; self.comment_offer_off = s.comment_offer_off;
    }
    pub fn load(dir: &Path) -> Prefs { std::fs::read(dir.join("ui.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default() }
    pub fn save(&self, dir: &Path) {
        let _ = std::fs::create_dir_all(dir);
        if let Ok(b) = serde_json::to_vec_pretty(self) { let _ = std::fs::write(dir.join("ui.json"), b); }
    }
}

/// The computer's language as a 2-letter code ("ja", "pt", ...). Windows: the user's display
/// language; elsewhere the locale (LANG etc.).
pub fn system_language() -> String {
    let loc = sys_locale::get_locale()
        .or_else(|| ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"].iter().find_map(|k| std::env::var(k).ok()))
        .unwrap_or_default().to_lowercase();
    let code = loc.split(['-', '_', '.']).next().unwrap_or("");
    // Windows has no Darija locale: Arabic (Morocco) is the closest.
    if code == "ar" && loc.split(['-', '_', '.']).nth(1) == Some("ma") { return "ary".into(); }
    match code {
        "" | "c" | "posix" => "en".into(),
        "nb" | "nn" | "no" => "nb".into(),
        "tl" | "fil" => "fil".into(),
        "in" => "id".into(),
        "zsm" | "msa" => "ms".into(),
        "pes" | "prs" | "fas" | "per" => "fa".into(),
        "swa" | "swh" => "sw".into(),
        c => c.into(),
    }
}

/// First start: use the computer's language if Anarchia has it, else English.
fn guess_language() -> String {
    let code = system_language();
    if crate::i18n::LANGS.iter().any(|l| l.code == code) { code } else { "en".into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_shared_part_travels() {
        let mine = Prefs { translate: false, translate_to: Some("ja".into()), cloud_nag_off: true, camera: Some("cam".into()), keep_running: false, ..Prefs::default() };
        let mut other = Prefs::default();
        other.take_shared(&mine.shared());
        assert!(!other.translate && other.translate_to.as_deref() == Some("ja") && other.cloud_nag_off);
        assert!(other.camera.is_none() && other.keep_running, "this device's own choices stay");
        other.take_shared("not json");
        assert_eq!(other.translate_to.as_deref(), Some("ja"));
    }
}
