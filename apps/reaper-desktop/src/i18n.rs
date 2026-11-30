//! UI translations. Every visible string goes through `tr("English text")`; the English text is the
//! key, so a missing translation simply shows English. `trf` fills `{name}`-style placeholders.
//! Tables live in `lang/*.rs` (one per language).
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;

pub struct Lang { pub code: &'static str, pub name: &'static str, pub table: &'static [(&'static str, &'static str)], pub cjk: bool, pub rtl: bool }

pub const LANGS: &[Lang] = &[
    Lang { code: "en", name: "English", table: &[], cjk: false, rtl: false },
    Lang { code: "es", name: "Español", table: crate::lang::es::T, cjk: false, rtl: false },
    Lang { code: "fr", name: "Français", table: crate::lang::fr::T, cjk: false, rtl: false },
    Lang { code: "de", name: "Deutsch", table: crate::lang::de::T, cjk: false, rtl: false },
    Lang { code: "it", name: "Italiano", table: crate::lang::it::T, cjk: false, rtl: false },
    Lang { code: "pt", name: "Português (Brasil)", table: crate::lang::pt::T, cjk: false, rtl: false },
    Lang { code: "pl", name: "Polski", table: crate::lang::pl::T, cjk: false, rtl: false },
    Lang { code: "tr", name: "Türkçe", table: crate::lang::tr::T, cjk: false, rtl: false },
    Lang { code: "id", name: "Bahasa Indonesia", table: crate::lang::id::T, cjk: false, rtl: false },
    Lang { code: "ru", name: "Русский", table: crate::lang::ru::T, cjk: false, rtl: false },
    Lang { code: "uk", name: "Українська", table: crate::lang::uk::T, cjk: false, rtl: false },
    Lang { code: "ar", name: "العربية", table: crate::lang::ar::T, cjk: false, rtl: true },
    Lang { code: "hi", name: "हिन्दी", table: crate::lang::hi::T, cjk: false, rtl: false },
    Lang { code: "ja", name: "日本語", table: crate::lang::ja::T, cjk: true, rtl: false },
    Lang { code: "zh", name: "简体中文", table: crate::lang::zh::T, cjk: true, rtl: false },
    Lang { code: "ko", name: "한국어", table: crate::lang::ko::T, cjk: true, rtl: false },
];

thread_local! {
    static CUR: RefCell<(String, HashMap<&'static str, &'static str>)> = RefCell::new(("en".into(), HashMap::new()));
}

pub fn set_lang(code: &str) {
    CUR.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 == code { return; }
        let l = LANGS.iter().find(|l| l.code == code).unwrap_or(&LANGS[0]);
        *c = (l.code.to_string(), shaped_table(l));
    });
}
pub fn lang() -> String { CUR.with(|c| c.borrow().0.clone()) }

/// Translations with `display` applied, done once per language and kept for the program's life.
fn shaped_table(l: &'static Lang) -> HashMap<&'static str, &'static str> {
    static CACHE: std::sync::Mutex<Option<HashMap<&'static str, HashMap<&'static str, &'static str>>>> = std::sync::Mutex::new(None);
    let mut g = CACHE.lock().unwrap();
    let cache = g.get_or_insert_with(HashMap::new);
    cache.entry(l.code).or_insert_with(|| l.table.iter().map(|(k, v)| {
        let shown: &'static str = match display(v) { Cow::Borrowed(b) => b, Cow::Owned(o) => Box::leak(o.into_boxed_str()) };
        (*k, shown)
    }).collect()).clone()
}

/// The UI library draws text left to right, one character at a time. Scripts that need more get it
/// here, before drawing: Arabic letters are joined (contextual forms) and put in visual right-to-left
/// order; Devanagari's short i (ि) is moved in front of its consonant cluster. Used for translations
/// and for message text / names.
pub fn display(s: &str) -> Cow<'_, str> {
    let arabic = s.chars().any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF));
    let deva = s.chars().any(|c| matches!(c as u32, 0x0900..=0x097F));
    if !arabic && !deva { return Cow::Borrowed(s); }
    let mut out = s.to_string();
    if deva { out = fix_devanagari(&out); }
    if arabic { out = out.split('\n').map(|l| visual_rtl(&ar_reshaper::reshape_line(l))).collect::<Vec<_>>().join("\n"); }
    Cow::Owned(out)
}
fn visual_rtl(line: &str) -> String {
    let bidi = unicode_bidi::BidiInfo::new(line, None);
    match bidi.paragraphs.first() { Some(p) => bidi.reorder_line(p, p.range.clone()).into_owned(), None => line.to_string() }
}
fn fix_devanagari(s: &str) -> String {
    const VIRAMA: char = '\u{094D}';
    const SHORT_I: char = '\u{093F}';
    let is_cons = |c: char| matches!(c as u32, 0x0915..=0x0939 | 0x0958..=0x095F);
    let mut v: Vec<char> = s.chars().collect();
    let mut i = 1;
    while i < v.len() {
        if v[i] == SHORT_I && is_cons(v[i - 1]) {
            // Back over the whole cluster (consonant + virama + consonant ...).
            let mut start = i - 1;
            while start >= 2 && v[start - 1] == VIRAMA && is_cons(v[start - 2]) { start -= 2; }
            let m = v.remove(i);
            v.insert(start, m);
        }
        i += 1;
    }
    v.into_iter().collect()
}

/// Translate.
pub fn tr(s: &'static str) -> &'static str { CUR.with(|c| c.borrow().1.get(s).copied().unwrap_or(s)) }

/// Translate and fill placeholders: `trf("{n} is typing…", &[("n", &name)])`.
pub fn trf(s: &'static str, args: &[(&str, &str)]) -> String {
    let mut out = tr(s).to_string();
    for (k, v) in args { out = out.replace(&format!("{{{k}}}"), v); }
    out
}

/// Fonts for languages egui's built-in fonts don't cover (Japanese, Chinese, Korean): taken from
/// the system if available, added as fallbacks so Latin text keeps the normal font.
pub fn install_fonts(ctx: &eframe::egui::Context) {
    use eframe::egui::{FontData, FontDefinitions, FontFamily};
    let candidates: &[&str] = if cfg!(windows) {
        &["C:\\Windows\\Fonts\\YuGothM.ttc", "C:\\Windows\\Fonts\\meiryo.ttc", "C:\\Windows\\Fonts\\msyh.ttc", "C:\\Windows\\Fonts\\msgothic.ttc", "C:\\Windows\\Fonts\\malgun.ttf", "C:\\Windows\\Fonts\\segoeui.ttf", "C:\\Windows\\Fonts\\Nirmala.ttc", "C:\\Windows\\Fonts\\seguisym.ttf"]
    } else if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/Hiragino Sans GB.ttc", "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc", "/System/Library/Fonts/AppleSDGothicNeo.ttc"]
    } else {
        &["/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf"]
    };
    let mut fonts = FontDefinitions::default();
    let mut added = 0;
    for (i, path) in candidates.iter().enumerate() {
        let Ok(bytes) = std::fs::read(path) else { continue };
        let name = format!("sys{i}");
        fonts.font_data.insert(name.clone(), FontData::from_owned(bytes));
        for fam in [FontFamily::Proportional, FontFamily::Monospace] { fonts.families.entry(fam).or_default().push(name.clone()); }
        added += 1;
        // Japanese, Chinese, Korean, then Arabic (Segoe UI), Devanagari (Nirmala) and symbols.
        if added >= 6 { break; }
    }
    // Display-name styles: the style's font first, then the normal fonts as fallback (so a style
    // that isn't installed still shows, and CJK/emoji still work inside a styled name).
    let fallback = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mono = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let fonts_dir = std::env::var_os("WINDIR").map(|w| std::path::PathBuf::from(w).join("Fonts"));
    for (i, (style, files)) in crate::ui_profile::NAME_FONTS.iter().enumerate().skip(1) {
        let mut fam = vec![];
        for f in files.iter() {
            let p = if f.starts_with('/') { std::path::PathBuf::from(f) } else if let Some(d) = &fonts_dir { d.join(f) } else { continue };
            if let Ok(bytes) = std::fs::read(&p) {
                let key = format!("namefont{i}");
                fonts.font_data.insert(key.clone(), FontData::from_owned(bytes));
                fam.push(key);
                break;
            }
        }
        if fam.is_empty() && *style == "Mono" { fam.extend(mono.iter().cloned()); }
        fam.extend(fallback.iter().cloned());
        fonts.families.insert(FontFamily::Name(format!("name{i}").into()), fam);
    }
    ctx.set_fonts(fonts);
}
