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
    Lang { code: "ms", name: "Bahasa Melayu", table: crate::lang::ms::T, cjk: false, rtl: false },
    Lang { code: "fil", name: "Filipino", table: crate::lang::fil::T, cjk: false, rtl: false },
    Lang { code: "vi", name: "Tiếng Việt", table: crate::lang::vi::T, cjk: false, rtl: false },
    Lang { code: "sw", name: "Kiswahili", table: crate::lang::sw::T, cjk: false, rtl: false },
    Lang { code: "ru", name: "Русский", table: crate::lang::ru::T, cjk: false, rtl: false },
    Lang { code: "uk", name: "Українська", table: crate::lang::uk::T, cjk: false, rtl: false },
    Lang { code: "ar", name: "العربية", table: crate::lang::ar::T, cjk: false, rtl: true },
    Lang { code: "ary", name: "الدارجة المغربية", table: crate::lang::ary::T, cjk: false, rtl: true },
    Lang { code: "fa", name: "فارسی", table: crate::lang::fa::T, cjk: false, rtl: true },
    Lang { code: "ur", name: "اردو", table: crate::lang::ur::T, cjk: false, rtl: true },
    Lang { code: "hi", name: "हिन्दी", table: crate::lang::hi::T, cjk: false, rtl: false },
    Lang { code: "bn", name: "বাংলা", table: crate::lang::bn::T, cjk: false, rtl: false },
    Lang { code: "th", name: "ไทย", table: crate::lang::th::T, cjk: false, rtl: false },
    Lang { code: "ja", name: "日本語", table: crate::lang::ja::T, cjk: true, rtl: false },
    Lang { code: "zh", name: "简体中文", table: crate::lang::zh::T, cjk: true, rtl: false },
    Lang { code: "ko", name: "한국어", table: crate::lang::ko::T, cjk: true, rtl: false },
];

impl Lang {
    /// The language's own name, ready to draw (Arabic script joined and right to left, Indic vowel
    /// signs in place). Use this, not `name`, in the UI.
    pub fn label(&self) -> Cow<'static, str> { display(self.name) }
}

thread_local! {
    /// (language, shaped translations for `tr`, raw translations for `trf`).
    static CUR: RefCell<(String, HashMap<&'static str, &'static str>, HashMap<&'static str, &'static str>)> = RefCell::new(("en".into(), HashMap::new(), HashMap::new()));
}

pub fn set_lang(code: &str) {
    CUR.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 == code { return; }
        let l = LANGS.iter().find(|l| l.code == code).unwrap_or(&LANGS[0]);
        *c = (l.code.to_string(), shaped_table(l), l.table.iter().copied().collect());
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
/// order (Arabic, Persian, Urdu, Darija); Devanagari's short i (ि) and Bengali's vowel signs written
/// before the consonant (ি, ে, ৈ and the first half of ো / ৌ) are moved in front of their consonant
/// cluster. Used for translations and for message text / names.
pub fn display(s: &str) -> Cow<'_, str> {
    let arabic = s.chars().any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF));
    let deva = s.chars().any(|c| matches!(c as u32, 0x0900..=0x097F));
    let beng = s.chars().any(|c| matches!(c as u32, 0x0980..=0x09FF));
    if !arabic && !deva && !beng { return Cow::Borrowed(s); }
    let mut out = s.to_string();
    if deva { out = fix_devanagari(&out); }
    if beng { out = fix_bengali(&out); }
    if arabic {
        out = out.split('\n').map(|l| visual_rtl(&ar_reshaper::reshape_line(l))).collect::<Vec<_>>().join("\n");
        // The zero-width non-joiner (common in Persian) and the direction marks have done their job once the letters are
        // shaped; some fonts would draw it as a box.
        out.retain(|c| !matches!(c, '\u{200C}' | '\u{200E}' | '\u{200F}'));
    }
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

fn fix_bengali(s: &str) -> String {
    const VIRAMA: char = '\u{09CD}';
    let is_cons = |c: char| matches!(c as u32, 0x0995..=0x09B9 | 0x09DC..=0x09DF);
    // Two-part vowels: the first part (ে) goes in front of the consonant, the second stays after it.
    let mut v: Vec<char> = Vec::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{09CB}' => v.extend(['\u{09C7}', '\u{09BE}']),
            '\u{09CC}' => v.extend(['\u{09C7}', '\u{09D7}']),
            c => v.push(c),
        }
    }
    let mut i = 1;
    while i < v.len() {
        if matches!(v[i], '\u{09BF}' | '\u{09C7}' | '\u{09C8}') && is_cons(v[i - 1]) {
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

/// Translate a message that only exists while running: errors from the engine. Those are fixed texts too
/// ("the poster is offline"), some after a prefix ("cloud backup: ..."). Anything unknown stays as it is.
/// check_i18n.py collects them from the source.
pub fn tr_err(s: &str) -> String {
    let get = |k: &str| CUR.with(|c| c.borrow().1.get(k).copied());
    if let Some(t) = get(s) { return t.to_string(); }
    if let Some((a, b)) = s.split_once(": ") {
        if let Some(t) = get(b) { return format!("{}: {t}", get(a).unwrap_or(a)); }
        if let Some(t) = get(a) { return format!("{t}: {b}"); }
    }
    s.to_string()
}

/// Translate and fill placeholders: `trf("{n} is typing…", &[("n", &name)])`. The placeholders are
/// filled in the stored (logical-order) translation and the result is shaped afterwards, so
/// right-to-left reordering can't break `{name}` and names in Arabic script are joined too.
pub fn trf(s: &'static str, args: &[(&str, &str)]) -> String {
    let mut out = CUR.with(|c| c.borrow().2.get(s).copied().unwrap_or(s)).to_string();
    for (k, v) in args { out = out.replace(&format!("{{{k}}}"), v); }
    display(&out).into_owned()
}

/// Fonts for scripts egui's built-in fonts don't cover (Japanese, Chinese, Korean, Arabic script,
/// Devanagari, Bengali, Thai, symbols): taken from the system, the first file found in each group,
/// added as fallbacks so Latin text keeps the normal font.
pub fn install_fonts(ctx: &eframe::egui::Context) {
    use eframe::egui::{FontData, FontDefinitions, FontFamily};
    let groups: &[&[&str]] = if cfg!(windows) {
        &[
            &["C:\\Windows\\Fonts\\YuGothM.ttc", "C:\\Windows\\Fonts\\meiryo.ttc", "C:\\Windows\\Fonts\\msgothic.ttc"],
            &["C:\\Windows\\Fonts\\msyh.ttc", "C:\\Windows\\Fonts\\simsun.ttc"],
            &["C:\\Windows\\Fonts\\malgun.ttf"],
            // Arabic, Persian, Urdu; also Vietnamese marks.
            &["C:\\Windows\\Fonts\\segoeui.ttf", "C:\\Windows\\Fonts\\tahoma.ttf"],
            // Devanagari and Bengali.
            &["C:\\Windows\\Fonts\\Nirmala.ttc", "C:\\Windows\\Fonts\\Nirmala.ttf", "C:\\Windows\\Fonts\\vrinda.ttf"],
            // Thai.
            &["C:\\Windows\\Fonts\\LeelawUI.ttf", "C:\\Windows\\Fonts\\leelawad.ttf", "C:\\Windows\\Fonts\\tahoma.ttf"],
            &["C:\\Windows\\Fonts\\seguisym.ttf"],
        ]
    } else if cfg!(target_os = "android") {
        &[
            &["/system/fonts/NotoSansCJK-Regular.ttc", "/system/fonts/DroidSansFallback.ttf"],
            &["/system/fonts/NotoNaskhArabic-Regular.ttf", "/system/fonts/NotoSansArabic-Regular.ttf"],
            &["/system/fonts/NotoSansDevanagari-VF.ttf", "/system/fonts/NotoSansDevanagari-Regular.ttf"],
            &["/system/fonts/NotoSansBengali-VF.ttf", "/system/fonts/NotoSansBengali-Regular.ttf"],
            &["/system/fonts/NotoSansThai-Regular.ttf"],
            // Arrows, dots and other symbols the default font lacks.
            &["/system/fonts/NotoSansSymbols-Regular-Subsetted.ttf"],
            &["/system/fonts/NotoSansSymbols-Regular-Subsetted2.ttf"],
            &["/system/fonts/DroidSans.ttf", "/system/fonts/Roboto-Regular.ttf"],
        ]
    } else if cfg!(target_os = "macos") {
        &[
            &["/System/Library/Fonts/Hiragino Sans GB.ttc", "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"],
            &["/System/Library/Fonts/AppleSDGothicNeo.ttc"],
            &["/System/Library/Fonts/GeezaPro.ttc", "/System/Library/Fonts/Supplemental/GeezaPro.ttc"],
            &["/System/Library/Fonts/Kohinoor.ttc", "/System/Library/Fonts/Supplemental/DevanagariMT.ttc"],
            &["/System/Library/Fonts/KohinoorBangla.ttc", "/System/Library/Fonts/Supplemental/Bangla MN.ttc"],
            &["/System/Library/Fonts/Thonburi.ttc", "/System/Library/Fonts/Supplemental/Thonburi.ttc"],
        ]
    } else {
        &[
            &["/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc", "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf"],
            &["/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf", "/usr/share/fonts/noto/NotoSansArabic-Regular.ttf", "/usr/share/fonts/google-noto/NotoSansArabic-Regular.ttf", "/usr/share/fonts/truetype/noto/NotoNaskhArabic-Regular.ttf"],
            &["/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf", "/usr/share/fonts/noto/NotoSansDevanagari-Regular.ttf", "/usr/share/fonts/google-noto/NotoSansDevanagari-Regular.ttf", "/usr/share/fonts/truetype/lohit-devanagari/Lohit-Devanagari.ttf"],
            &["/usr/share/fonts/truetype/noto/NotoSansBengali-Regular.ttf", "/usr/share/fonts/noto/NotoSansBengali-Regular.ttf", "/usr/share/fonts/google-noto/NotoSansBengali-Regular.ttf", "/usr/share/fonts/truetype/lohit-bengali/Lohit-Bengali.ttf"],
            &["/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf", "/usr/share/fonts/noto/NotoSansThai-Regular.ttf", "/usr/share/fonts/google-noto/NotoSansThai-Regular.ttf", "/usr/share/fonts/truetype/tlwg/Garuda.ttf"],
            // Wide fallback (Arabic, Vietnamese, symbols).
            &["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "/usr/share/fonts/dejavu/DejaVuSans.ttf", "/usr/share/fonts/TTF/DejaVuSans.ttf"],
        ]
    };
    let mut fonts = FontDefinitions::default();
    for (i, group) in groups.iter().enumerate() {
        let Some(bytes) = group.iter().find_map(|p| std::fs::read(p).ok()) else { continue };
        let name = format!("sys{i}");
        fonts.font_data.insert(name.clone(), FontData::from_owned(bytes));
        for fam in [FontFamily::Proportional, FontFamily::Monospace] { fonts.families.entry(fam).or_default().push(name.clone()); }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_a_unique_code_and_label() {
        let mut codes: Vec<_> = LANGS.iter().map(|l| l.code).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), LANGS.len());
        for l in LANGS { assert!(!l.label().is_empty()); }
    }

    #[test]
    fn rtl_placeholders_survive_shaping() {
        for code in ["ar", "ary", "fa", "ur"] {
            set_lang(code);
            let s = trf("Calling {name}…", &[("name", "Sam")]);
            assert!(s.contains("Sam") && !s.contains("{name}"), "{code}: {s}");
        }
        set_lang("en");
    }

    #[test]
    fn bengali_prebase_vowels_move_before_the_consonant() {
        // কি (ka + i) is drawn as ি + ক; কো (ka + o) as ে + ক + া.
        assert_eq!(display("কি"), "\u{09BF}ক");
        assert_eq!(display("কো"), "\u{09C7}ক\u{09BE}");
        // Conjunct: ক্ষি -> ি ক ্ ষ
        assert_eq!(display("ক্ষি"), "\u{09BF}ক\u{09CD}ষ");
    }

    #[test]
    fn persian_zwnj_is_removed_after_shaping() {
        assert!(!display("پیام‌ها").contains('\u{200C}'));
    }
}
