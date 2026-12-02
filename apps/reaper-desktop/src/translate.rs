//! Real-time message translation, entirely on this computer.
//!
//! * The language of a message is detected locally (`whatlang`).
//! * Translation runs locally with the Firefox Translations engine (`fxtranslate`, pure Rust,
//!   CPU-only). Message text never leaves this PC.
//! * Each language pair is a small model (~20-40 MB). Every model goes to or from English, so
//!   e.g. Japanese -> German runs Japanese -> English -> German.
//! * Models are looked for in `models\` next to anarchia.exe (bundled by build.bat), then in the
//!   data folder. A missing pair can be downloaded once, over Tor; only the model file is
//!   fetched, nothing about the message.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

/// What the UI shows for one message.
#[derive(Clone, Debug, PartialEq)]
pub enum TState {
    /// Detected and queued / translating.
    Working,
    /// Translated: (text, language it came from, as a code).
    Done(String, String),
    /// Already in my language, too short, or the language isn't certain: show as is.
    Skip,
    /// No model on this PC for that language: (language code).
    NoModel(String),
    Failed(String),
}

/// Languages that have Firefox Translations models (to/from English), as the app's codes (mostly
/// ISO 639-1). All models in Mozilla's `translations-models-v2` collection that this engine can run
/// (major version 3), checked 2026-11; there is no separate experimental collection (the preview
/// bucket lists the same models). `ary` (Moroccan Darija) runs on the Arabic model, `fil` on the
/// Tagalog one and `zh` on Simplified Chinese: see [`model_code`]. `nn` only has a model into English.
pub const SUPPORTED: &[&str] = &[
    "af", "ar", "ary", "az", "be", "bg", "bn", "bs", "ca", "cs", "da", "de", "el", "es", "et", "eu", "fa", "fi", "fil", "fr", "gl", "gu",
    "he", "hi", "hr", "hu", "id", "is", "it", "ja", "kn", "ko", "lt", "lv", "ml", "mr", "ms", "nb", "nl", "nn", "pl", "pt", "ro", "ru",
    "sk", "sl", "sq", "sr", "sv", "ta", "te", "th", "tr", "ug", "uk", "ur", "vi", "zh",
];

/// The code Mozilla's models use for one of ours.
pub fn model_code(code: &str) -> &str {
    match code {
        "zh" => "zh-Hans",
        "ary" => "ar",
        "fil" => "tl",
        c => c,
    }
}

/// whatlang's ISO 639-3 -> our codes. whatlang can't tell Icelandic, Malay (it says Indonesian),
/// Albanian, Bosnian (Croatian / Serbian), Basque, Galician or Uyghur apart, so those are only
/// translation targets, never detected sources.
fn iso1(l: whatlang::Lang) -> Option<&'static str> {
    use whatlang::Lang::*;
    Some(match l {
        Eng => "en", Spa => "es", Fra => "fr", Deu => "de", Ita => "it", Por => "pt", Pol => "pl", Tur => "tr", Ind => "id", Rus => "ru",
        Ukr => "uk", Ara => "ar", Hin => "hi", Jpn => "ja", Cmn => "zh", Kor => "ko", Nld => "nl", Ces => "cs", Swe => "sv", Dan => "da",
        Fin => "fi", Ell => "el", Hun => "hu", Ron => "ro", Bul => "bg", Heb => "he", Vie => "vi", Tha => "th", Est => "et", Lav => "lv",
        Lit => "lt", Slk => "sk", Slv => "sl", Hrv => "hr", Srp => "sr", Cat => "ca", Nob => "nb", Pes => "fa", Ben => "bn", Tam => "ta",
        Mal => "ml", Tel => "te", Kan => "kn", Guj => "gu", Bel => "be", Aze => "az", Mar => "mr", Urd => "ur", Afr => "af", Tgl => "fil",
        _ => return None,
    })
}

/// A language's own name (for "Translated from …").
pub fn lang_name(code: &str) -> String {
    let n = match code {
        "en" => "English", "es" => "Español", "fr" => "Français", "de" => "Deutsch", "it" => "Italiano", "pt" => "Português", "pl" => "Polski",
        "tr" => "Türkçe", "id" => "Bahasa Indonesia", "ru" => "Русский", "uk" => "Українська", "ar" => "العربية", "hi" => "हिन्दी", "ja" => "日本語",
        "zh" => "中文", "ko" => "한국어", "nl" => "Nederlands", "cs" => "Čeština", "sv" => "Svenska", "da" => "Dansk", "fi" => "Suomi",
        "el" => "Ελληνικά", "hu" => "Magyar", "ro" => "Română", "bg" => "Български", "he" => "עברית", "vi" => "Tiếng Việt", "th" => "ไทย",
        "et" => "Eesti", "lv" => "Latviešu", "lt" => "Lietuvių", "sk" => "Slovenčina", "sl" => "Slovenščina", "hr" => "Hrvatski", "sr" => "Српски",
        "ca" => "Català", "nb" => "Norsk", "fa" => "فارسی", "bn" => "বাংলা", "ta" => "தமிழ்", "ml" => "മലയാളം", "te" => "తెలుగు", "kn" => "ಕನ್ನಡ",
        "gu" => "ગુજરાતી", "be" => "Беларуская", "az" => "Azərbaycan", "ary" => "الدارجة المغربية", "ur" => "اردو", "ms" => "Bahasa Melayu",
        "fil" => "Filipino", "sw" => "Kiswahili", "is" => "Íslenska", "sq" => "Shqip", "bs" => "Bosanski", "nn" => "Nynorsk", "af" => "Afrikaans",
        "eu" => "Euskara", "gl" => "Galego", "mr" => "मराठी", "ug" => "ئۇيغۇرچە", _ => code,
    };
    crate::i18n::display(n).into_owned()
}

/// Detect the language of a message. None = too short / not sure.
pub fn detect(text: &str) -> Option<&'static str> {
    let t: String = text.split_whitespace().filter(|w| !w.starts_with("http") && !w.starts_with('@')).collect::<Vec<_>>().join(" ");
    let letters = t.chars().filter(|c| c.is_alphabetic()).count();
    let cjk = t.chars().any(|c| matches!(c as u32, 0x3040..=0x30FF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF));
    if letters < if cjk { 2 } else { 8 } { return None; }
    // Darija often isn't recognised by whatlang at all (or looks like Persian/Urdu to it).
    if t.chars().any(|c| matches!(c as u32, 0x0621..=0x064A)) && is_darija(&t) { return Some("ary"); }
    let info = whatlang::detect(&t)?;
    // Short texts are often guessed wrong: only act when whatlang is fairly sure.
    if !info.is_reliable() && info.confidence() < 0.5 { return None; }
    // Japanese written in kanji only is detected as Chinese; kana decides it.
    if info.lang() == whatlang::Lang::Cmn && t.chars().any(|c| matches!(c as u32, 0x3040..=0x30FF)) { return Some("ja"); }
    iso1(info.lang())
}

/// Arabic-script text that uses words typical of Moroccan Darija (and rare in Standard Arabic).
/// Only changes the label: Darija is translated with the Arabic model.
fn is_darija(t: &str) -> bool {
    const WORDS: &[&str] = &[
        "ديال", "ديالي", "ديالك", "ديالو", "ديالها", "ديالنا", "ديالكم", "بزاف", "واش", "دابا", "شنو", "اشنو", "علاش", "فين", "كيفاش",
        "مزيان", "مزيانة", "بغيت", "بغا", "كاين", "كاينة", "ماكاينش", "شحال", "غادي", "غادا", "خويا", "صافي", "والو", "حيت", "ماشي",
        "عافاك", "بلاتي", "دغيا", "زوين", "زوينة", "كنبغيك", "سير", "نتا", "نتي", "هادشي", "داكشي", "مابغيتش", "ماعرفتش", "كيدير",
    ];
    let hits = t.split(|c: char| !c.is_alphabetic()).filter(|w| WORDS.contains(w)).count();
    let words = t.split_whitespace().count().max(1);
    hits >= 2 || (hits == 1 && words <= 6)
}

enum Job { Translate { key: u64, text: String, src: String, trg: String }, Download { src: String, trg: String } }

pub struct Translator {
    tx: mpsc::Sender<Job>,
    results: Arc<Mutex<HashMap<u64, TState>>>,
    /// Pairs being downloaded / failed downloads (for the UI).
    pub downloads: Arc<Mutex<HashMap<(String, String), Result<bool, String>>>>,
    queued: Mutex<HashSet<u64>>,
}

fn bundled_dir() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    // macOS: inside Anarchia.app the program is in Contents/MacOS and bundled files in Contents/Resources.
    let mac = exe_dir.parent().map(|c| c.join("Resources").join("models")).filter(|p| cfg!(target_os = "macos") && p.is_dir());
    Some(mac.unwrap_or_else(|| exe_dir.join("models")))
}

/// Model files for one direct pair, from the bundled folder or the downloaded one.
fn find_model(dl: &PathBuf, src: &str, trg: &str) -> Option<fxtranslate::cache::ModelFiles> {
    use fxtranslate::cache::Cache;
    let (src, trg) = (model_code(src), model_code(trg));
    bundled_dir().and_then(|d| Cache::with_root(d).cached_model(src, trg)).or_else(|| Cache::with_root(dl.clone()).cached_model(src, trg))
}
/// The model legs a translation needs (pivot through English when neither side is English).
pub fn legs(src: &str, trg: &str) -> Vec<(String, String)> {
    if src == "en" || trg == "en" { vec![(src.into(), trg.into())] } else { vec![(src.into(), "en".into()), ("en".into(), trg.into())] }
}

impl Translator {
    /// `models` = where downloaded models go (data folder). `fetch` = how to download (over Tor).
    pub fn new(models: PathBuf, fetch: Arc<dyn fxtranslate::fetch::Fetch + Send + Sync>, ctx: eframe::egui::Context) -> Translator {
        let (tx, rx) = mpsc::channel::<Job>();
        let results: Arc<Mutex<HashMap<u64, TState>>> = Default::default();
        let downloads: Arc<Mutex<HashMap<(String, String), Result<bool, String>>>> = Default::default();
        let (res, dls) = (results.clone(), downloads.clone());
        std::thread::Builder::new().name("translator".into()).spawn(move || {
            // Loaded engines, newest last (a few at most: each takes ~100-150 MB of RAM).
            let mut engines: Vec<((String, String), fxtranslate::engine::Engine)> = vec![];
            while let Ok(job) = rx.recv() {
                match job {
                    Job::Download { src, trg } => {
                        let r = (|| -> Result<(), String> {
                            let records = fxtranslate::remote::fetch_records(fetch.as_ref())?;
                            let cache = fxtranslate::cache::Cache::with_root(models.clone());
                            for (a, b) in legs(&src, &trg) {
                                if find_model(&models, &a, &b).is_none() { fxtranslate::cache::ensure_model(fetch.as_ref(), &cache, &records, model_code(&a), model_code(&b))?; }
                            }
                            Ok(())
                        })();
                        dls.lock().unwrap().insert((src.clone(), trg.clone()), r.clone().map(|_| true));
                        if r.is_ok() { res.lock().unwrap().retain(|_, v| !matches!(v, TState::NoModel(_))); }
                        ctx.request_repaint();
                    }
                    Job::Translate { key, text, src, trg } => {
                        let mut out = text.clone();
                        let mut state = None;
                        for (a, b) in legs(&src, &trg) {
                            let pos = engines.iter().position(|(p, _)| *p == (a.clone(), b.clone()));
                            let idx = match pos {
                                Some(i) => i,
                                None => match find_model(&models, &a, &b) {
                                    None => { state = Some(TState::NoModel(if a == "en" { b.clone() } else { a.clone() })); break; }
                                    Some(f) => match fxtranslate::engine::Engine::load_mmapped(&f.model, &f.src_vocab, &f.trg_vocab) {
                                        Ok(e) => { if engines.len() >= 3 { engines.remove(0); } engines.push(((a.clone(), b.clone()), e)); engines.len() - 1 }
                                        Err(e) => { state = Some(TState::Failed(e)); break; }
                                    },
                                },
                            };
                            out = engines[idx].1.translate_long(&out);
                        }
                        res.lock().unwrap().insert(key, state.unwrap_or(TState::Done(out, src)));
                        ctx.request_repaint();
                    }
                }
            }
        }).expect("translator thread");
        Translator { tx, results, downloads, queued: Mutex::new(HashSet::new()) }
    }

    /// Translation of `text` into `trg`, starting it if needed. Same text = same result (cached).
    pub fn get(&self, text: &str, trg: &str) -> TState {
        let key = u64::from_le_bytes(blake3::hash(format!("{trg}\u{0}{text}").as_bytes()).as_bytes()[..8].try_into().unwrap());
        if let Some(s) = self.results.lock().unwrap().get(&key) { return s.clone(); }
        let Some(src) = detect(text) else { self.results.lock().unwrap().insert(key, TState::Skip); return TState::Skip };
        let base = |c: &str| c.split(['-', '_']).next().unwrap_or(c).to_lowercase();
        let trg = base(trg);
        if src == trg || model_code(src) == model_code(&trg) || !SUPPORTED.contains(&src) && src != "en" || !SUPPORTED.contains(&trg.as_str()) && trg != "en" {
            self.results.lock().unwrap().insert(key, TState::Skip);
            return TState::Skip;
        }
        if self.queued.lock().unwrap().insert(key) {
            self.results.lock().unwrap().insert(key, TState::Working);
            let _ = self.tx.send(Job::Translate { key, text: text.to_string(), src: src.to_string(), trg: trg.clone() });
        }
        TState::Working
    }

    /// Download the models for `src` -> `trg` (over Tor), then retry translations that were waiting.
    pub fn download(&self, src: &str, trg: &str) {
        self.downloads.lock().unwrap().insert((src.into(), trg.into()), Ok(false));
        self.queued.lock().unwrap().clear();
        let _ = self.tx.send(Job::Download { src: src.into(), trg: trg.into() });
    }
    pub fn download_state(&self, src: &str, trg: &str) -> Option<Result<bool, String>> { self.downloads.lock().unwrap().get(&(src.to_string(), trg.to_string())).cloned() }
}

/// fxtranslate's downloader, over Tor (our HTTPS-over-Tor client), so fetching a model never shows
/// your IP to the model host. Blocking: runs on the translator thread.
pub struct TorFetch { pub http: Arc<dyn reaper_node::backup::Http>, pub rt: tokio::runtime::Handle }
impl TorFetch {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        let mut url = url.to_string();
        for _ in 0..5 {
            let req = reaper_node::backup::HttpRequest::new("GET", url.clone());
            let r = self.rt.block_on(self.http.send(req, 512 * 1024 * 1024)).map_err(|e| e.to_string())?;
            if matches!(r.status, 301 | 302 | 303 | 307 | 308) {
                url = r.header("location").ok_or("redirect without a location")?.to_string();
                continue;
            }
            if !r.ok() { return Err(format!("HTTP {}", r.status)); }
            return Ok(r.body);
        }
        Err("too many redirects".into())
    }
}
impl fxtranslate::fetch::Fetch for TorFetch {
    fn get(&self, url: &str) -> Result<Vec<u8>, String> { self.fetch(url) }
    fn get_to(&self, url: &str, _range_from: u64, sink: &mut dyn fxtranslate::fetch::Sink, on_progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<fxtranslate::fetch::DownloadOutcome, fxtranslate::fetch::FetchError> {
        use std::io::SeekFrom;
        let body = self.fetch(url).map_err(|m| fxtranslate::fetch::FetchError { message: m, retryable: true })?;
        let io = |e: std::io::Error| fxtranslate::fetch::FetchError { message: e.to_string(), retryable: false };
        sink.seek(SeekFrom::Start(0)).map_err(io)?;
        sink.write_all(&body).map_err(io)?;
        on_progress(body.len() as u64, Some(body.len() as u64));
        Ok(fxtranslate::fetch::DownloadOutcome { resumed: false, total: Some(body.len() as u64) })
    }
}

/// Build time: `anarchia.exe --bundle-models <dir> [lang ...]` downloads the models for these
/// languages (both directions, to/from English) into `<dir>`, so they ship next to the exe.
/// Default: every language the app's interface has. Uses a direct connection (it runs on the
/// build machine, not in the app).
pub fn bundle_models(dir: &str, langs: &[String]) -> Result<(), String> {
    let fetch = fxtranslate::fetch::NetworkFetch::new();
    let cache = fxtranslate::cache::Cache::with_root(PathBuf::from(dir)).with_progress(true);
    let records = fxtranslate::remote::fetch_records(&fetch)?;
    let mut want: Vec<String> = if langs.is_empty() { crate::i18n::LANGS.iter().map(|l| l.code.to_string()).filter(|c| c != "en").collect() } else { langs.to_vec() };
    // Several of our codes share a model (ar / ary); UI languages without a model are skipped below.
    want.iter_mut().for_each(|l| *l = model_code(l).to_string());
    want.dedup();
    for l in want {
        for (a, b) in [(l.clone(), "en".to_string()), ("en".to_string(), l.clone())] {
            match fxtranslate::cache::ensure_model(&fetch, &cache, &records, &a, &b) {
                Ok(_) => println!("ok   {a}-{b}"),
                Err(e) => println!("skip {a}-{b}: {e}"),
            }
        }
    }
    Ok(())
}

/// `anarchia.exe --translate <src> <trg> <text>`: check a translation from the command line.
pub fn cli_translate(src: &str, trg: &str, text: &str) -> Result<String, String> {
    let dl = PathBuf::from(".");
    let mut out = text.to_string();
    for (a, b) in legs(src, trg) {
        let f = find_model(&dl, &a, &b).ok_or(format!("no {a}-{b} model in models\\"))?;
        out = fxtranslate::engine::Engine::load_mmapped(&f.model, &f.src_vocab, &f.trg_vocab)?.translate_long(&out);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_codes() {
        assert_eq!(model_code("zh"), "zh-Hans");
        assert_eq!(model_code("ary"), "ar");
        assert_eq!(model_code("fil"), "tl");
        assert_eq!(model_code("de"), "de");
        for c in SUPPORTED { assert!(!lang_name(c).is_empty() && lang_name(c) != *c, "no name for {c}"); }
    }

    #[test]
    fn darija_is_told_apart_from_standard_arabic() {
        assert_eq!(detect("واش نتا مزيان؟ بغيت نشوفك دابا فالدار ديالي"), Some("ary"));
        assert_eq!(detect("مرحبا، كيف حالك اليوم؟ أتمنى أن تكون بخير وسعيدا"), Some("ar"));
    }
}
