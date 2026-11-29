//! Subtitles from subtitle addons (spec `2026-11-29-subtitles-and-list-design.md` §B): the
//! Stremio `subtitles` resource, the ranking by the preferred languages and the file name, and
//! one download per item and subtitle (https only, at most 2 MB, unpacked from gzip or zip,
//! turned into UTF-8 SRT or ASS) that the clip burns in with the file subtitles filter.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AddonClient, AddonError, Manifest, base_url, encode, text};
use crate::i18n::Msg;
use crate::pipeline::tracks::{normalize_lang, same_lang};

pub const SUBTITLES_TIMEOUT: Duration = Duration::from_secs(10);
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// A subtitle file larger than this (packed or unpacked) is refused.
pub const MAX_SUBTITLE_BYTES: usize = 2 * 1024 * 1024;
/// Most subtitles kept per item (after ranking).
pub const MAX_LISTED: usize = 60;
/// Most subtitles read from one addon's answer.
const MAX_PER_ADDON: usize = 300;
/// The value of an addon's subtitles in the panel's `tracks` (`addon:<key>`).
pub const ADDON_PREFIX: &str = "addon:";
/// A listing or download that failed is not tried again by a clip start for this long (the
/// owner's Subtitles dialog asks again at once).
pub const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// Who asks: a clip start ([`Ask::Remembered`]: skips what failed within [`RETRY_AFTER`],
/// so seeks never wait again for an addon that is down) or the owner ([`Ask::Now`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Remembered,
    Now,
}

impl AddonClient {
    /// `what` failed less than [`RETRY_AFTER`] ago.
    fn failed_lately(&self, what: &str) -> bool {
        let mut misses = self
            .subtitle_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        misses.retain(|_, at| at.elapsed() < RETRY_AFTER);
        misses.contains_key(what)
    }

    /// Remembers that `what` failed now (`ok`: forgets it).
    fn note_outcome(&self, what: String, ok: bool) {
        let mut misses = self
            .subtitle_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ok {
            misses.remove(&what);
        } else {
            misses.insert(what, std::time::Instant::now());
        }
    }
}

#[cfg(test)]
#[path = "subtitles_tests.rs"]
mod tests;

/// One subtitle file an addon offers for a title.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddonSubtitle {
    /// Stable for the addon, its id and its address: `a` + 12 hex digits (also the cached
    /// file's name).
    pub key: String,
    /// The addon's name ("OpenSubtitles v3").
    pub addon: String,
    /// The language as the addon gave it (`pol`, `en`, ...).
    pub lang: String,
    pub url: String,
    /// The release name, when the addon gives one (used for the file name match).
    #[serde(default)]
    pub title: String,
}

impl AddonSubtitle {
    /// `addon:<key>`: how the panel and the tracks route name it.
    pub fn value(&self) -> String {
        format!("{ADDON_PREFIX}{}", self.key)
    }
}

/// The `extra` the addon is asked with (both optional).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubtitleExtra {
    pub filename: Option<String>,
    pub video_size: Option<u64>,
}

/// `{base}/subtitles/{type}/{id}/{extra}.json` (without extra: `{base}/subtitles/{type}/{id}.json`).
pub fn subtitles_url(manifest_url: &str, type_: &str, id: &str, extra: &SubtitleExtra) -> String {
    let base = format!(
        "{}/subtitles/{}/{}",
        base_url(manifest_url),
        encode(type_, ""),
        encode(id, ":")
    );
    let mut parts = Vec::new();
    if let Some(name) = extra.filename.as_deref().map(str::trim)
        && !name.is_empty()
    {
        let name: String = name.chars().take(200).collect();
        parts.push(format!("filename={}", encode(&name, "")));
    }
    if let Some(size) = extra.video_size.filter(|n| *n > 0) {
        parts.push(format!("videoSize={size}"));
    }
    if parts.is_empty() {
        format!("{base}.json")
    } else {
        format!("{base}/{}.json", parts.join("&"))
    }
}

fn key_of(manifest_url: &str, id: &str, url: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{manifest_url}\n{id}\n{url}").as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("a{hex}")
}

/// A language code as an addon may give it: letters and `-`/`_`, at most 16; else none.
fn clean_lang(lang: Option<String>) -> String {
    lang.filter(|l| {
        l.len() <= 16
            && l.bytes()
                .all(|b| b.is_ascii_alphabetic() || b == b'-' || b == b'_')
    })
    .unwrap_or_default()
}

/// The `subtitles` of one addon's answer: https addresses only (nothing else is downloaded).
pub fn parse_subtitles(
    v: &Value,
    addon_name: &str,
    manifest_url: &str,
) -> Result<Vec<AddonSubtitle>, AddonError> {
    let list = v
        .get("subtitles")
        .and_then(Value::as_array)
        .ok_or_else(AddonError::invalid)?;
    Ok(list
        .iter()
        .take(MAX_PER_ADDON)
        .filter_map(|s| {
            let url = text(s, "url").filter(|u| u.len() <= 2048 && is_https(u))?;
            let id = text(s, "id").unwrap_or_else(|| url.clone());
            Some(AddonSubtitle {
                key: key_of(manifest_url, &id, &url),
                addon: addon_name.to_string(),
                lang: clean_lang(text(s, "lang")),
                title: text(s, "title")
                    .or_else(|| text(s, "name"))
                    .map(|t| t.chars().take(200).collect())
                    .unwrap_or_default(),
                url,
            })
        })
        .collect())
}

fn is_https(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some())
}

impl AddonClient {
    /// The subtitles every addon that offers them for this title gives (asked at once, each
    /// answer cached 5 minutes), in addon order, each address once. `None`: no addon answered.
    pub async fn subtitles(
        &self,
        addons: &[(String, Manifest)],
        type_: &str,
        id: &str,
        extra: &SubtitleExtra,
    ) -> Option<Vec<AddonSubtitle>> {
        let asked: Vec<(&String, &Manifest, String)> = addons
            .iter()
            .filter(|(_, m)| m.supports("subtitles", type_, id))
            .map(|(u, m)| (u, m, subtitles_url(u, type_, id, extra)))
            .collect();
        let answers = futures_util::future::join_all(
            asked
                .iter()
                .map(|(_, _, url)| self.cached(url, SUBTITLES_TIMEOUT)),
        )
        .await;
        let mut answered = false;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for ((manifest_url, manifest, _), answer) in asked.iter().zip(answers) {
            let Ok(subs) = answer.and_then(|a| parse_subtitles(&a, &manifest.name, manifest_url))
            else {
                continue;
            };
            answered = true;
            out.extend(subs.into_iter().filter(|s| seen.insert(s.url.clone())));
        }
        answered.then_some(out)
    }

    /// The bytes of a subtitle file: https only, at most [`MAX_SUBTITLE_BYTES`].
    pub async fn download_subtitle(&self, url: &str) -> Result<Vec<u8>, AddonError> {
        if !is_https(url) {
            return Err(AddonError::invalid());
        }
        let bytes = self
            .http
            .get_bytes(url, DOWNLOAD_TIMEOUT, MAX_SUBTITLE_BYTES)
            .await?;
        if bytes.len() > MAX_SUBTITLE_BYTES {
            return Err(too_big());
        }
        Ok(bytes)
    }
}

// ---------- Ranking and the automatic choice ----------

/// The words of a name in lower case (`The.Matrix.1999.1080p` → the, matrix, 1999, 1080p).
fn words(name: &str) -> HashSet<String> {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .filter(|w| !matches!(w.as_str(), "mkv" | "mp4" | "avi" | "srt" | "sub" | "vtt"))
        .collect()
}

/// How alike two release names are: shared words of all words, 0 to 1000.
pub fn name_match(a: &str, b: &str) -> u32 {
    let (a, b) = (words(a), words(b));
    let all = a.union(&b).count();
    if all == 0 {
        return 0;
    }
    (a.intersection(&b).count() * 1000 / all) as u32
}

/// The addon subtitles in the order they are listed: by the preferred languages (the others
/// after), then by how well their release name matches the film's file name, then as the addons
/// gave them; at most [`MAX_LISTED`].
pub fn rank(subs: Vec<AddonSubtitle>, prefs: &[String], filename: &str) -> Vec<AddonSubtitle> {
    let lang_rank = |s: &AddonSubtitle| {
        prefs
            .iter()
            .position(|p| same_lang(&s.lang, p))
            .unwrap_or(prefs.len())
    };
    let mut scored: Vec<(usize, u32, usize, AddonSubtitle)> = subs
        .into_iter()
        .enumerate()
        .map(|(i, s)| (lang_rank(&s), name_match(filename, &s.title), i, s))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    scored
        .into_iter()
        .take(MAX_LISTED)
        .map(|(_, _, _, s)| s)
        .collect()
}

/// The addon subtitles chosen without the owner: the best ranked one in the first preferred
/// language that has any; none without a match.
pub fn auto_addon<'a>(subs: &'a [AddonSubtitle], prefs: &[String]) -> Option<&'a AddonSubtitle> {
    prefs
        .iter()
        .find_map(|p| subs.iter().find(|s| same_lang(&s.lang, p)))
}

/// The film's file name as the addons match it: the last part of a link's path, a magnet's
/// name, a file's name; else the title.
pub fn video_filename(source_url: &str, title: &str) -> String {
    let decoded = |s: &str| -> String {
        url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default()
    };
    let from_url = url::Url::parse(source_url)
        .ok()
        .and_then(|u| match u.scheme() {
            "magnet" => u
                .query_pairs()
                .find(|(k, _)| k == "dn")
                .map(|(_, v)| v.into_owned()),
            "http" | "https" => u
                .path_segments()
                .and_then(|mut s| s.rfind(|p| !p.is_empty()).map(decoded))
                .filter(|name| name.contains('.')),
            "file" => u
                .to_file_path()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())),
            _ => None,
        });
    from_url
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| title.to_string())
}

// ---------- The file: unpacking, characters, format ----------

fn too_big() -> AddonError {
    AddonError::invalid()
}

/// The subtitle file inside a gzip or zip download (the bytes as they are otherwise).
fn unpack(bytes: &[u8]) -> Result<Vec<u8>, AddonError> {
    let read_capped = |reader: &mut dyn Read| -> Result<Vec<u8>, AddonError> {
        let mut out = Vec::new();
        reader
            .take(MAX_SUBTITLE_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|_| AddonError::invalid())?;
        if out.len() > MAX_SUBTITLE_BYTES {
            return Err(too_big());
        }
        Ok(out)
    };
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return read_capped(&mut flate2::read::GzDecoder::new(bytes));
    }
    if bytes.starts_with(b"PK\x03\x04") {
        let mut zip =
            zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| AddonError::invalid())?;
        let wanted = (0..zip.len()).find(|&i| {
            zip.by_index(i).is_ok_and(|e| {
                let name = e.name().to_ascii_lowercase();
                !e.is_dir()
                    && [".srt", ".ass", ".ssa", ".vtt"]
                        .iter()
                        .any(|x| name.ends_with(x))
            })
        });
        let mut entry = zip
            .by_index(wanted.ok_or_else(AddonError::invalid)?)
            .map_err(|_| AddonError::invalid())?;
        if entry.size() > MAX_SUBTITLE_BYTES as u64 {
            return Err(too_big());
        }
        return read_capped(&mut entry);
    }
    Ok(bytes.to_vec())
}

/// Windows-1250 (Central European), 0x80 to 0xFF.
const CP1250: &str = "\u{20ac}\u{fffd}\u{201a}\u{fffd}\u{201e}\u{2026}\u{2020}\u{2021}\u{fffd}\u{2030}Š\u{2039}ŚŤŽŹ\
\u{fffd}\u{2018}\u{2019}\u{201c}\u{201d}\u{2022}\u{2013}\u{2014}\u{fffd}\u{2122}š\u{203a}śťžź\
\u{a0}ˇ˘Ł¤Ą¦§¨©Ş«¬\u{ad}®Ż°±˛ł´µ¶·¸ąş»Ľ˝ľż\
ŔÁÂĂÄĹĆÇČÉĘËĚÍÎĎĐŃŇÓÔŐÖ×ŘŮÚŰÜÝŢßŕáâăäĺćçčéęëěíîďđńňóôőö÷řůúűüýţ˙";

/// Windows-1251 (Cyrillic), 0x80 to 0xBF (0xC0 to 0xFF are А to я).
const CP1251: &str = "ЂЃ\u{201a}ѓ\u{201e}\u{2026}\u{2020}\u{2021}\u{20ac}\u{2030}Љ\u{2039}ЊЌЋЏ\
ђ\u{2018}\u{2019}\u{201c}\u{201d}\u{2022}\u{2013}\u{2014}\u{fffd}\u{2122}љ\u{203a}њќћџ\
\u{a0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{ad}®Ї°±Ііґµ¶·ё№є»јЅѕї";

/// Windows-1252 (Western), 0x80 to 0x9F (0xA0 to 0xFF are Latin-1).
const CP1252: &str = "\u{20ac}\u{fffd}\u{201a}ƒ\u{201e}\u{2026}\u{2020}\u{2021}ˆ\u{2030}Š\u{2039}Œ\u{fffd}Ž\u{fffd}\
\u{fffd}\u{2018}\u{2019}\u{201c}\u{201d}\u{2022}\u{2013}\u{2014}˜\u{2122}š\u{203a}œ\u{fffd}žŸ";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Codepage {
    Cp1250,
    Cp1251,
    Cp1252,
}

fn decode_codepage(bytes: &[u8], page: Codepage) -> String {
    let high = |b: u8| -> char {
        let i = usize::from(b - 0x80);
        match page {
            Codepage::Cp1250 => CP1250.chars().nth(i),
            Codepage::Cp1251 if b >= 0xC0 => char::from_u32(0x0410 + u32::from(b - 0xC0)),
            Codepage::Cp1251 => CP1251.chars().nth(i),
            Codepage::Cp1252 if b >= 0xA0 => Some(char::from(b)),
            Codepage::Cp1252 => CP1252.chars().nth(i),
        }
        .unwrap_or('\u{fffd}')
    };
    bytes
        .iter()
        .map(|&b| if b < 0x80 { char::from(b) } else { high(b) })
        .collect()
}

/// The code page of a subtitle file that is not UTF-8: by its language, else by its bytes
/// (Cyrillic text is mostly bytes from 0xC0; Polish, Czech and the like have letters only
/// Windows-1250 puts where they are).
fn codepage_for(lang: &str, bytes: &[u8]) -> Codepage {
    match normalize_lang(lang).as_str() {
        "ru" | "uk" | "bg" | "be" | "mk" => return Codepage::Cp1251,
        "pl" | "cs" | "sk" | "hu" | "hr" | "sl" | "ro" | "bs" => return Codepage::Cp1250,
        "en" | "de" | "fr" | "es" | "it" | "pt" | "nl" | "sv" | "no" | "nb" | "da" | "fi"
        | "is" | "ca" | "id" => return Codepage::Cp1252,
        _ => {}
    }
    let letters = bytes.iter().filter(|b| b.is_ascii_alphabetic()).count();
    let upper = bytes.iter().filter(|&&b| b >= 0xC0).count();
    if upper * 2 > letters + upper {
        return Codepage::Cp1251;
    }
    let central = [
        0xB9, 0xB3, 0x9C, 0x9F, 0xA5, 0xA3, 0x8C, 0x8F, 0xEC, 0xF8, 0x9D,
    ];
    if bytes.iter().any(|b| central.contains(b)) {
        Codepage::Cp1250
    } else {
        Codepage::Cp1252
    }
}

/// The text of a subtitle file: UTF-8 (a BOM dropped), UTF-16 with a BOM, else a Windows code
/// page ([`codepage_for`]).
pub fn decode_text(bytes: &[u8], lang: &str) -> String {
    let utf16 = |bytes: &[u8], le: bool| -> String {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|p| {
                if le {
                    u16::from_le_bytes([p[0], p[1]])
                } else {
                    u16::from_be_bytes([p[0], p[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => decode_codepage(bytes, codepage_for(lang, bytes)),
    }
}

/// A WebVTT time (`01:02.500`, `1:02:03.5`) as SRT's `00:01:02,500`.
fn srt_time(t: &str) -> Option<String> {
    let t = t.trim();
    let (clock, frac) = t.split_once(['.', ',']).unwrap_or((t, "0"));
    let parts: Vec<u64> = clock
        .split(':')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    let digits: String = frac
        .chars()
        .take_while(char::is_ascii_digit)
        .take(3)
        .collect();
    let ms: u64 = format!("{digits:0<3}").parse().ok()?;
    Some(format!("{h:02}:{m:02}:{s:02},{ms:03}"))
}

/// A cue's text without WebVTT's own tags (voice, class, timestamps); `<i>`, `<b>`, `<u>` stay.
fn vtt_text(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        };
        let tag = &rest[open + 1..open + close];
        if matches!(tag, "i" | "b" | "u" | "/i" | "/b" | "/u") {
            out.push_str(&rest[open..=open + close]);
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// WebVTT as SRT: the header, notes, styles and regions dropped, cue settings dropped, each
/// cue numbered.
pub fn vtt_to_srt(vtt: &str) -> String {
    let mut out = String::new();
    let mut n = 0;
    let mut block: Vec<&str> = Vec::new();
    let mut flush = |block: &mut Vec<&str>| {
        let lines = std::mem::take(block);
        let Some(at) = lines.iter().position(|l| l.contains("-->")) else {
            return;
        };
        if lines[0].starts_with("NOTE") || lines[0].starts_with("STYLE") {
            return;
        }
        let Some((a, b)) = lines[at].split_once("-->") else {
            return;
        };
        let end = b.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (srt_time(a), srt_time(end)) else {
            return;
        };
        let body: Vec<String> = lines[at + 1..].iter().map(|l| vtt_text(l)).collect();
        if body.iter().all(|l| l.trim().is_empty()) {
            return;
        }
        n += 1;
        out.push_str(&format!("{n}\n{start} --> {end}\n{}\n\n", body.join("\n")));
    };
    for line in vtt.lines() {
        if line.trim().is_empty() {
            flush(&mut block);
        } else {
            block.push(line);
        }
    }
    flush(&mut block);
    out
}

/// A downloaded subtitle file as UTF-8 text and the extension it is kept with (`srt` or
/// `ass`); anything that is not subtitles is refused.
pub fn subtitle_text(bytes: &[u8], lang: &str) -> Result<(String, &'static str), AddonError> {
    let raw = unpack(bytes)?;
    let text = decode_text(&raw, lang)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if head.starts_with("WEBVTT") {
        let srt = vtt_to_srt(head);
        return if srt.is_empty() {
            Err(AddonError::invalid())
        } else {
            Ok((srt, "srt"))
        };
    }
    if head.starts_with("[Script Info]") || head.contains("\nDialogue:") {
        return Ok((head.to_string(), "ass"));
    }
    if head.contains("-->") {
        return Ok((head.to_string(), "srt"));
    }
    Err(AddonError::invalid())
}

// ---------- The cache ----------

/// What the clips need to air addon subtitles: the addon client and the cache folder.
#[derive(Clone)]
pub struct SubtitleSource {
    pub client: std::sync::Arc<AddonClient>,
    pub dir: PathBuf,
}

/// Where an item's addon subtitles are kept: `<dir>/<item id>/<key>.<srt|ass>`.
pub fn cached_file(dir: &Path, item_id: i64, key: &str) -> Option<PathBuf> {
    if !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let folder = dir.join(item_id.to_string());
    ["srt", "ass"]
        .iter()
        .map(|ext| folder.join(format!("{key}.{ext}")))
        .find(|p| p.is_file())
}

/// The file of `sub` for the item: downloaded and converted once, then read from the cache. A
/// failed download is remembered: [`Ask::Remembered`] does not try it again for
/// [`RETRY_AFTER`].
pub async fn ensure_file(
    client: &AddonClient,
    dir: &Path,
    item_id: i64,
    sub: &AddonSubtitle,
    ask: Ask,
) -> Result<PathBuf, AddonError> {
    if !sub.key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(AddonError::invalid());
    }
    if let Some(path) = cached_file(dir, item_id, &sub.key) {
        return Ok(path);
    }
    let what = format!("file:{item_id}:{}", sub.key);
    if ask == Ask::Remembered && client.failed_lately(&what) {
        return Err(AddonError(Msg::error("subtitle_failed_lately")));
    }
    let got = download_file(client, dir, item_id, sub).await;
    client.note_outcome(what, got.is_ok());
    got
}

async fn download_file(
    client: &AddonClient,
    dir: &Path,
    item_id: i64,
    sub: &AddonSubtitle,
) -> Result<PathBuf, AddonError> {
    let bytes = client.download_subtitle(&sub.url).await?;
    let (text, ext) = subtitle_text(&bytes, &sub.lang)?;
    let folder = dir.join(item_id.to_string());
    let io = |e: std::io::Error| AddonError(Msg::text(e));
    std::fs::create_dir_all(&folder).map_err(io)?;
    let path = folder.join(format!("{}.{ext}", sub.key));
    let part = folder.join(format!("{}.part", sub.key));
    std::fs::write(&part, text.as_bytes()).map_err(io)?;
    std::fs::rename(&part, &path).map_err(io)?;
    Ok(path)
}

/// Asks the subtitle addons for the item's title (when it has one and any enabled addon offers
/// subtitles for it), ranks the answer and keeps it with the item. `None`: nothing to ask, no
/// addon answered (what was kept stays), or ([`Ask::Remembered`]) no addon answered less than
/// [`RETRY_AFTER`] ago. The owner's chosen addon file stays listed even when the addons no
/// longer offer it (its file is kept).
#[allow(clippy::too_many_arguments)]
pub async fn list_for_item(
    client: &AddonClient,
    db: &Mutex<Connection>,
    item_id: i64,
    source_url: &str,
    title: &str,
    prefs: &[String],
    video_size: Option<u64>,
    ask: Ask,
) -> Option<Vec<AddonSubtitle>> {
    let (meta, addons) = {
        let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
        let meta = crate::db::queue::item_meta(&conn, item_id).ok().flatten()?;
        let addons: Vec<(String, Manifest)> = crate::db::AddonRepo::new(&conn)
            .enabled()
            .ok()?
            .into_iter()
            .filter(|a| a.manifest.supports("subtitles", &meta.0, &meta.1))
            .map(|a| (a.manifest_url, a.manifest))
            .collect();
        (meta, addons)
    };
    if addons.is_empty() {
        return None;
    }
    let what = format!("list:{item_id}");
    if ask == Ask::Remembered && client.failed_lately(&what) {
        return None;
    }
    let filename = video_filename(source_url, title);
    let extra = SubtitleExtra {
        filename: Some(filename.clone()),
        video_size,
    };
    let found = client.subtitles(&addons, &meta.0, &meta.1, &extra).await;
    client.note_outcome(what, found.is_some());
    let mut ranked = rank(found?, prefs, &filename);
    let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = crate::db::tracks::item_tracks(&conn, item_id).unwrap_or_default();
    if let Some(chosen) = kept.subtitle_addon.as_deref()
        && !ranked.iter().any(|s| s.key == chosen)
        && let Some(old) = kept
            .addon_subs
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.key == chosen)
    {
        ranked.insert(0, old);
    }
    let _ = crate::db::tracks::save_addon_subs(&conn, item_id, &ranked);
    Some(ranked)
}

/// Removes the cached subtitle folders of items no longer kept (deleted or purged from the
/// history); called once at start. Answers how many were removed.
pub fn sweep_cache(dir: &Path, db: &Mutex<Connection>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let folders: Vec<(i64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let id: i64 = e.file_name().to_str()?.parse().ok()?;
            Some((id, e.path()))
        })
        .collect();
    let gone: Vec<PathBuf> = {
        let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
        folders
            .into_iter()
            .filter(|(id, _)| matches!(crate::db::QueueRepo::new(&conn).get(*id), Ok(None)))
            .map(|(_, path)| path)
            .collect()
    };
    gone.iter()
        .filter(|path| std::fs::remove_dir_all(path).is_ok())
        .count()
}

/// The size of a source that is a file on this computer (sent to the addons as `videoSize`).
pub fn local_size(source: &str) -> Option<u64> {
    let path = match url::Url::parse(source) {
        Ok(u) if u.scheme() == "file" => u.to_file_path().ok()?,
        Ok(u) if u.scheme().len() > 1 => return None,
        _ => PathBuf::from(source),
    };
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}
