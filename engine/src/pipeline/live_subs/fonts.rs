//! Which font draws a cue: by the script of its text. `drawtext` draws with one font and has
//! no fallback (libass, which draws the addon and yt-dlp subtitles, finds one itself), so a
//! clip prepares one pair of text files and filters per font it may need ("slots") and each
//! cue is written into the slot of its script, the others left empty.

use std::path::{Path, PathBuf};

/// The writing systems that need a font of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Script {
    /// Latin, Cyrillic, Greek and the rest the default font draws.
    Latin,
    Hangul,
    /// Japanese: kana (and the kanji with them).
    Japanese,
    /// Chinese characters without kana.
    Han,
    Thai,
    Arabic,
    Hebrew,
}

impl Script {
    /// The scripts a slot is prepared for when the track's language is not known.
    const UNKNOWN_LANGUAGE: [Script; 5] = [
        Script::Latin,
        Script::Han,
        Script::Hangul,
        Script::Thai,
        Script::Arabic,
    ];
}

fn is_hangul(c: char) -> bool {
    matches!(c as u32, 0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF | 0xD7B0..=0xD7FF)
}

fn is_kana(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F)
}

fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F)
}

fn is_thai(c: char) -> bool {
    matches!(c as u32, 0x0E00..=0x0E7F)
}

fn is_arabic(c: char) -> bool {
    matches!(c as u32, 0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF)
}

fn is_hebrew(c: char) -> bool {
    matches!(c as u32, 0x0590..=0x05FF | 0xFB1D..=0xFB4F)
}

/// The script of a cue's text: the first of Hangul, kana (Japanese), Chinese characters,
/// Thai, Arabic, Hebrew it has; else [`Script::Latin`].
pub fn script_of(text: &str) -> Script {
    let has = |f: fn(char) -> bool| text.chars().any(f);
    if has(is_hangul) {
        Script::Hangul
    } else if has(is_kana) {
        Script::Japanese
    } else if has(is_han) {
        Script::Han
    } else if has(is_thai) {
        Script::Thai
    } else if has(is_arabic) {
        Script::Arabic
    } else if has(is_hebrew) {
        Script::Hebrew
    } else {
        Script::Latin
    }
}

/// The script of a track's language (ISO 639-1 or -2); `None`: not given or not known.
pub fn script_of_lang(lang: &str) -> Option<Script> {
    let lang = lang.trim().to_ascii_lowercase();
    let primary = lang.split(['-', '_']).next().unwrap_or_default();
    Some(match primary {
        "" | "und" | "unk" | "mul" | "zxx" | "mis" => return None,
        "ko" | "kor" => Script::Hangul,
        "ja" | "jpn" => Script::Japanese,
        "zh" | "zho" | "chi" | "cmn" | "yue" => Script::Han,
        "th" | "tha" => Script::Thai,
        "ar" | "ara" | "fa" | "per" | "fas" | "ur" | "urd" | "ps" | "pus" | "ku" | "kur" => {
            Script::Arabic
        }
        "he" | "heb" | "iw" | "yi" | "yid" => Script::Hebrew,
        _ if primary.len() >= 2 && primary.len() <= 3 => Script::Latin,
        _ => return None,
    })
}

/// The scripts a clip prepares a slot for, the default font's first: the track language's
/// (`[Latin]` for a Latin, Cyrillic or Greek one); for a track without a known language, the
/// usual non-Latin ones too.
pub fn slot_scripts(lang: &str) -> Vec<Script> {
    match script_of_lang(lang) {
        Some(Script::Latin) => vec![Script::Latin],
        Some(script) => vec![Script::Latin, script],
        None => Script::UNKNOWN_LANGUAGE.to_vec(),
    }
}

/// The slot that draws `script` among `slots`: its own, else a font that covers it too
/// (Japanese and Chinese fonts both have kanji; the Arabic one, Segoe UI, has Hebrew), else
/// the default one (0).
pub fn slot_for(script: Script, slots: &[Script]) -> usize {
    let alike: &[Script] = match script {
        Script::Japanese => &[Script::Japanese, Script::Han],
        Script::Han => &[Script::Han, Script::Japanese],
        Script::Hebrew => &[Script::Hebrew, Script::Arabic],
        Script::Arabic => &[Script::Arabic, Script::Hebrew],
        _ => std::slice::from_ref(&script),
    };
    alike
        .iter()
        .find_map(|s| slots.iter().position(|x| x == s))
        .unwrap_or(0)
}

/// Windows font files (in `C:\Windows\Fonts`) that cover `script`, the best first.
pub fn windows_fonts(script: Script) -> &'static [&'static str] {
    match script {
        Script::Latin => &[],
        Script::Hangul => &["malgun.ttf", "gulim.ttc"],
        Script::Japanese => &["YuGothM.ttc", "meiryo.ttc", "msgothic.ttc"],
        Script::Han => &["msyh.ttc", "simsun.ttc", "YuGothM.ttc"],
        Script::Thai => &["LeelawUI.ttf", "leelawad.ttf", "tahoma.ttf"],
        Script::Arabic | Script::Hebrew => &["segoeui.ttf", "tahoma.ttf", "arial.ttf"],
    }
}

/// The fontconfig name of a font for `script` on Linux (the Noto families most systems have).
pub fn linux_font(script: Script) -> &'static str {
    match script {
        Script::Latin => "Sans",
        Script::Hangul => "Noto Sans CJK KR",
        Script::Japanese => "Noto Sans CJK JP",
        Script::Han => "Noto Sans CJK SC",
        Script::Thai => "Noto Sans Thai",
        Script::Arabic => "Noto Sans Arabic",
        Script::Hebrew => "Noto Sans Hebrew",
    }
}

/// The first of [`windows_fonts`] in `dir` that exists; `None`: none (the slot is left out and
/// such cues are drawn with the default font).
pub fn windows_font_file(script: Script, dir: &Path) -> Option<PathBuf> {
    windows_fonts(script)
        .iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}
