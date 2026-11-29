//! Idle, buffering and pause slates, pre-rendered in the background and swappable while the
//! channel airs. Port of `src/pipeline/slates.ts`, extended with the QR code of the request page.

use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::config::{AppConfig, VideoEncoder};
use crate::engine::Command;
use crate::i18n::{self, Lang, Msg};
use crate::pipeline::ffmpeg_args::{ClipArgsOptions, build_clip_args};
use crate::pipeline::probe::{VideoInfo, VideoMode};
use crate::pipeline::segmenter::{ClipSegmenter, SegmentInfo, SegmenterState};
use crate::pipeline::slate_look::{
    Backdrop, Background, CountdownBackdrop, FrameStyle, SlateLook, Tone, backdrop_source,
    extract_last_frame, text_shadow,
};
use crate::resolver::types::StreamInput;

const SLATE_SECONDS: u32 = 8;
/// Width of the QR image in a 1080p frame (the largest whole-pixel module size that fits).
const QR_TARGET_PX: u32 = 400;
/// White border around the code, in modules (the QR standard asks for 4).
const QR_QUIET_MODULES: u32 = 4;
/// The code is placed in ffmpeg's working directory under this name.
const QR_FILE: &str = "qr.png";
/// The Japanese font Windows ships, and the one tried when it is missing.
const YU_GOTHIC: &str = "YuGothM.ttc";
const MEIRYO: &str = "meiryo.ttc";

/// The Windows Fonts folder (where [`YU_GOTHIC`] and [`MEIRYO`] live).
pub fn system_fonts_dir() -> PathBuf {
    let windows = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map_or_else(|| PathBuf::from("C:/Windows"), PathBuf::from);
    windows.join("Fonts")
}

/// The font to draw a text with (slates, and the info ticker for titles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontChoice {
    /// The configured Latin font (`FONT_FILE`).
    Default(PathBuf),
    /// A Japanese system font (a `.ttc` collection).
    Japanese(PathBuf),
    /// Japanese was needed but Windows has no Japanese font: the default font is returned so
    /// something still draws (Japanese characters come out as boxes); callers log it.
    JapaneseMissing(PathBuf),
}

impl FontChoice {
    /// The font file to hand to ffmpeg.
    pub fn file(&self) -> &Path {
        match self {
            Self::Default(p) | Self::Japanese(p) | Self::JapaneseMissing(p) => p,
        }
    }

    /// Whether this is a Japanese font (not the fallback).
    pub fn has_japanese(&self) -> bool {
        matches!(self, Self::Japanese(_))
    }
}

/// Characters only the Japanese font draws: Japanese punctuation, kana, kanji, full-width forms.
fn is_japanese_char(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x30FF | 0x31F0..=0x31FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// Font for `text` written in `lang`: the Japanese system font (`YuGothM.ttc`, else
/// `meiryo.ttc`, looked up in `japanese_dir`) when the language is Japanese or the text has
/// Japanese characters, otherwise `default`.
pub fn font_for(lang: Lang, text: &str, default: &Path, japanese_dir: &Path) -> FontChoice {
    if lang != Lang::Ja && !text.chars().any(is_japanese_char) {
        return FontChoice::Default(default.to_path_buf());
    }
    [YU_GOTHIC, MEIRYO]
        .iter()
        .map(|name| japanese_dir.join(name))
        .find(|p| p.is_file())
        .map_or_else(
            || FontChoice::JapaneseMissing(default.to_path_buf()),
            FontChoice::Japanese,
        )
}

/// Puts `font` into the slate set's folder `dir` as `font.ttc` / `font.ttf` (one copy for the
/// three slates; `C:\Windows\Fonts` cannot be hard-linked from the data folder) and returns the
/// name the slates' filters use: relative to a slate folder, so no `C:` or `\` in a filter.
fn place_font(font: &Path, dir: &Path) -> std::io::Result<String> {
    let name = if font
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ttc"))
    {
        "font.ttc"
    } else {
        "font.ttf"
    };
    std::fs::create_dir_all(dir)?;
    std::fs::copy(font, dir.join(name))?;
    Ok(format!("../{name}"))
}

/// The font files [`place_font`] puts in a set's folder.
const FONT_FILES: [&str; 2] = ["font.ttc", "font.ttf"];

/// How long the broadcaster keeps segments that left the playlist (`retain_s` in server.rs).
pub const RETAIN_S: u64 = 60;
/// Extra time before an old slate set is deleted.
const SWAP_MARGIN_S: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlateKind {
    Idle,
    Buffering,
    /// Shown while the channel is paused (tunnel being set up, no viewers, ...).
    Pause,
    /// Shown while a film that failed on air is being started again ("Technical problem").
    Fallback,
    /// Shown for a short while after the OBS stream dropped ("Be right back").
    Brb,
}

impl SlateKind {
    pub const ALL: [SlateKind; 5] = [
        SlateKind::Idle,
        SlateKind::Buffering,
        SlateKind::Pause,
        SlateKind::Fallback,
        SlateKind::Brb,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SlateKind::Idle => "idle",
            SlateKind::Buffering => "buffering",
            SlateKind::Pause => "pause",
            SlateKind::Fallback => "fallback",
            SlateKind::Brb => "brb",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Slates {
    pub idle: Vec<SegmentInfo>,
    pub buffering: Vec<SegmentInfo>,
    pub pause: Vec<SegmentInfo>,
    /// Empty (a set made by an older test or a failed generation of this kind): the buffering
    /// slate is shown instead.
    pub fallback: Vec<SegmentInfo>,
    /// "Be right back" (OBS); empty: the pause slate is shown instead.
    pub brb: Vec<SegmentInfo>,
    /// Which set this is: 0 for the one made at start-up, then 1, 2, ... for every live
    /// replacement. It is part of the source keys, so the broadcaster sees a new set as a
    /// different source (a discontinuity) even when the same kind of slate airs on.
    pub generation: u32,
    /// The slates were meant to be Japanese but Windows has no Japanese font: they were made
    /// in English (the caller logs it).
    pub japanese_font_missing: bool,
    /// The font file that was not there (the set has no text at all).
    pub font_missing: Option<PathBuf>,
    /// How the channel draws the waiting slates over the last frame (and the countdown over
    /// the owner's background); `None`: plain slates only (sets made by tests).
    pub backdrop: Option<std::sync::Arc<BackdropSpec>>,
}

/// What the channel needs to draw a waiting slate over the last frame of the film (see
/// [`render_backdrop`]) and the countdown over the owner's background.
#[derive(Debug, Clone, PartialEq)]
pub struct BackdropSpec {
    pub ffmpeg_path: PathBuf,
    /// The set's folder (absolute); frame slates are made in its `frames` folder.
    pub dir: PathBuf,
    /// The font placed in the set's folder (`font.ttf` / `font.ttc`); `None`: no text.
    pub font_file_name: Option<String>,
    /// The language the set's texts are in.
    pub lang: Lang,
    pub segment_seconds: u32,
    pub style: FrameStyle,
    pub background: Option<Background>,
}

/// The film segment kept for the last frame (a hard link) in a set's folder.
const FRAME_LINK: &str = "last-frame.ts";
/// The folder of a set's frame slates.
const FRAMES_DIR: &str = "frames";

impl BackdropSpec {
    /// Where the channel keeps the newest film segment (a hard link) for the last frame.
    pub fn frame_link(&self) -> PathBuf {
        self.dir.join(FRAME_LINK)
    }

    /// The folder of the frame slate `kind` number `n` ([`render_backdrop`]).
    pub fn frame_slate_dir(&self, kind: SlateKind, n: u64) -> PathBuf {
        self.dir
            .join(FRAMES_DIR)
            .join(format!("{}-{n}", kind.as_str()))
    }

    /// The last frame shows behind the waiting slates.
    pub fn frames_on(&self) -> bool {
        Tone::of_frame(self.style).is_some()
    }

    /// The countdown's backdrop: the last frame (`frame`: the kept segment and its length)
    /// when it shows, else the owner's background.
    pub fn countdown(&self, frame: Option<(PathBuf, f64)>) -> CountdownBackdrop {
        CountdownBackdrop {
            frame: frame
                .filter(|_| self.frames_on())
                .map(|(path, duration)| (path, duration, self.style)),
            background: self.background.clone(),
        }
    }
}

impl Slates {
    /// What the person running the channel should be told about this set (for the log).
    pub fn notices(&self) -> Vec<Msg> {
        let mut notices = Vec::new();
        if let Some(path) = &self.font_missing {
            notices.push(Msg::new("log.slates_font_missing").arg("path", path.display()));
        }
        if self.japanese_font_missing {
            notices.push(Msg::new("log.slates_japanese_font_missing"));
        }
        notices
    }

    /// Source key of `kind` in this set (`idle`, then `idle-g1`, `idle-g2`, ...).
    pub fn source_key(&self, kind: SlateKind) -> String {
        match self.generation {
            0 => kind.as_str().to_string(),
            n => format!("{}-g{n}", kind.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SlateOptions {
    pub ffmpeg_path: PathBuf,
    pub font_file: PathBuf,
    pub dir: PathBuf,
    /// Address of the request page shown (as text and as a QR code) on the idle slate; empty:
    /// no address, no code.
    pub request_url: String,
    /// Without an address: the tunnel is connecting, the idle slate says so ("Connecting to
    /// the internet…") instead of the usual hint.
    pub connecting: bool,
    pub segment_seconds: u32,
    /// Number of the set being made (see [`Slates::generation`]).
    pub generation: u32,
    /// Language of the texts.
    pub lang: Lang,
    /// Where the Japanese system fonts are (see [`system_fonts_dir`]; tests use their own).
    pub japanese_font_dir: PathBuf,
    /// The last frame's style and the owner's background (default: plain slates).
    pub look: SlateLook,
}

/// What a slate set is made for: the public address (QR code and text of the request page)
/// or none, and then whether the tunnel is still connecting; the language of the texts and
/// the look (last frame, owner's background).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlateAddress {
    /// No trailing slash; empty: no public address.
    pub public_url: String,
    pub connecting: bool,
    /// The channel's slate language.
    pub lang: Lang,
    pub look: SlateLook,
}

impl From<String> for SlateAddress {
    fn from(public_url: String) -> Self {
        Self {
            public_url,
            connecting: false,
            lang: Lang::default(),
            look: SlateLook::default(),
        }
    }
}

impl From<&str> for SlateAddress {
    fn from(public_url: &str) -> Self {
        public_url.to_string().into()
    }
}

#[derive(Debug)]
pub enum SlateError {
    Failed { kind: &'static str, message: Msg },
    Empty(&'static str),
    Io(std::io::Error),
}

impl SlateError {
    /// Why, for a person.
    pub fn message(&self) -> Msg {
        match self {
            Self::Failed { kind, message } => Msg::new("log.slate_failed")
                .arg("kind", kind)
                .arg_msg("message", message.clone()),
            Self::Empty(kind) => Msg::new("log.slate_empty").arg("kind", kind),
            Self::Io(e) => Msg::text(e),
        }
    }
}

impl std::fmt::Display for SlateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.message(), f)
    }
}

impl std::error::Error for SlateError {}

impl From<std::io::Error> for SlateError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Address of the request page for a public address (no trailing slash); empty stays empty.
pub fn request_url(public_url: &str) -> String {
    if public_url.is_empty() {
        String::new()
    } else {
        format!("{public_url}/")
    }
}

fn texts(lang: Lang, kind: SlateKind, request_url: &str, connecting: bool) -> (String, String) {
    match kind {
        SlateKind::Idle => (
            i18n::t(lang, "slates.idle_title", &[]),
            if !request_url.is_empty() {
                // Under the QR code: just the address.
                request_url.to_string()
            } else if connecting {
                i18n::t(lang, "slates.connecting", &[])
            } else {
                i18n::t(lang, "slates.idle_hint", &[])
            },
        ),
        SlateKind::Buffering => (
            i18n::t(lang, "slates.buffering_title", &[]),
            i18n::t(lang, "slates.buffering_subtitle", &[]),
        ),
        SlateKind::Pause => (i18n::t(lang, "slates.pause_title", &[]), String::new()),
        SlateKind::Fallback => (
            i18n::t(lang, "slates.fallback_title", &[]),
            i18n::t(lang, "slates.fallback_subtitle", &[]),
        ),
        SlateKind::Brb => (
            i18n::t(lang, "slates.brb_title", &[]),
            i18n::t(lang, "slates.brb_subtitle", &[]),
        ),
    }
}

/// PNG of the QR code for `text`: error correction M, a quiet zone of [`QR_QUIET_MODULES`]
/// modules, whole-pixel modules, about [`QR_TARGET_PX`] px wide.
pub fn qr_png(text: &str) -> Result<Vec<u8>, SlateError> {
    qr_image(text, QR_TARGET_PX).map(|(png, _)| png)
}

/// Like [`qr_png`], about `target_px` wide (the info ticker draws a smaller one); returns the
/// PNG and its real width.
pub fn qr_image(text: &str, target_px: u32) -> Result<(Vec<u8>, u32), SlateError> {
    use image::{ImageFormat, Luma};
    use qrcode::{Color, EcLevel, QrCode};

    let failed = |message: Msg| SlateError::Failed {
        kind: SlateKind::Idle.as_str(),
        message,
    };
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M)
        .map_err(|e| failed(Msg::new("log.slate_qr_failed").arg("error", e)))?;
    let modules = u32::try_from(code.width()).unwrap_or(u32::MAX);
    let total = modules + 2 * QR_QUIET_MODULES;
    let scale = (target_px / total).max(1);
    let colors = code.to_colors();
    let image = image::ImageBuffer::from_fn(total * scale, total * scale, |x, y| {
        let (mx, my) = (x / scale, y / scale);
        let inside = |v: u32| (QR_QUIET_MODULES..QR_QUIET_MODULES + modules).contains(&v);
        let dark = inside(mx)
            && inside(my)
            && colors[((my - QR_QUIET_MODULES) * modules + (mx - QR_QUIET_MODULES)) as usize]
                == Color::Dark;
        Luma([if dark { 0u8 } else { 255u8 }])
    });
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, ImageFormat::Png)
        .map_err(|e| failed(Msg::new("log.slate_qr_save_failed").arg("error", e)))?;
    Ok((png.into_inner(), total * scale))
}

/// lavfi filter: dark 1080p30 background and two centred texts, with the QR code between them
/// when `with_qr`. Texts, font and code are read from files in ffmpeg's working directory,
/// which sidesteps path and character escaping.
pub fn slate_filter(font_name: Option<&str>, with_qr: bool, seconds: u32) -> String {
    slate_filter_on(Backdrop::Plain, font_name, with_qr, seconds)
}

/// Like [`slate_filter`], drawn on `backdrop` (the texts get a shadow over a picture).
pub fn slate_filter_on(
    backdrop: Backdrop<'_>,
    font_name: Option<&str>,
    with_qr: bool,
    seconds: u32,
) -> String {
    let base = backdrop_source(backdrop, &seconds.to_string());
    let (title_y, subtitle_y) = if with_qr {
        ("110", "700")
    } else {
        ("(h/2)-90", "(h/2)+30")
    };
    let mut chain = vec![base];
    if let Some(font_name) = font_name {
        let shadow = text_shadow(backdrop);
        let common = format!("fontfile={font_name}{shadow}:x=(w-text_w)/2");
        chain.push(format!(
            "drawtext={common}:fontcolor=white:textfile=title.txt:expansion=none:fontsize=72:y={title_y}"
        ));
        chain.push(format!(
            "drawtext={common}:fontcolor=0xb8bcc8:textfile=subtitle.txt:expansion=none:fontsize=40:y={subtitle_y}"
        ));
    }
    let chain = chain.join(",");
    if with_qr {
        format!("{chain}[bg];movie={QR_FILE}[qr];[bg][qr]overlay=x=(W-w)/2:y=250")
    } else {
        chain
    }
}

/// Kills the segmenter's ffmpeg when dropped while it still runs ([`ClipSegmenter::kill`] does
/// nothing once it has ended).
struct StopOnDrop<'a>(&'a ClipSegmenter);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.kill();
    }
}

/// Cuts the slate drawn by the lavfi `filter` (`seconds` long, silent) into segments in `dir`
/// (ffmpeg's working directory).
async fn cut_slate(
    ffmpeg_path: &Path,
    segment_seconds: u32,
    filter: String,
    seconds: u32,
    dir: PathBuf,
    kind: SlateKind,
) -> Result<Vec<SegmentInfo>, SlateError> {
    let args = build_clip_args(&ClipArgsOptions {
        inputs: vec![StreamInput {
            url: filter,
            headers: vec![],
            proxy: None,
        }],
        input_format: Some("lavfi".into()),
        mode: VideoMode::Transcode,
        info: VideoInfo {
            codec: "rawvideo".into(),
            height: 1080,
            pix_fmt: "yuv420p".into(),
            fps: 30.0,
            has_audio: false,
            duration_s: Some(f64::from(seconds)),
            portrait: false,
            keyframe_gap_s: Some(1.0),
            ..VideoInfo::default()
        },
        encoder: VideoEncoder::Libx264,
        segment_seconds,
        out_dir: dir.clone(),
        start_at_s: 0.0,
        readrate: None,
        overlay: None,
        duration_limit_s: None,
    });
    let seg = ClipSegmenter::start(ffmpeg_path, args, dir.clone(), Some(dir));
    // Dropped before the end (the generation aborted: a swap cancelled, the app quitting):
    // ffmpeg is stopped, not left making a set nobody waits for. A no-op once it ended.
    let _stop = StopOnDrop(&seg);
    if seg.wait().await != SegmenterState::Done {
        return Err(SlateError::Failed {
            kind: kind.as_str(),
            message: seg.error().unwrap_or_else(|| Msg::text("")),
        });
    }
    let segments = seg.poll();
    if segments.is_empty() {
        return Err(SlateError::Empty(kind.as_str()));
    }
    Ok(segments)
}

/// Empties (or makes) the folder `dir` and returns it absolute (ffmpeg runs in it).
fn fresh_dir(dir: &Path) -> Result<PathBuf, SlateError> {
    let dir = std::path::absolute(dir)?;
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Length of a slate over the owner's video: the video rounded up to whole segments (a loop
/// without a jump when the video is whole segments long).
fn motion_seconds(video_s: u32, segment_seconds: u32) -> u32 {
    let seg = segment_seconds.max(1);
    video_s.max(1).div_ceil(seg) * seg
}

/// `lang`: the language the texts are written in (English when Japanese has no font);
/// `font_name`: the placed font as the slate folder sees it (`None`: no font, no text);
/// `background`: the owner's background placed in the set's folder, behind this slate.
async fn generate_one(
    kind: SlateKind,
    o: &SlateOptions,
    lang: Lang,
    font_name: Option<&str>,
    background: Option<&Background>,
) -> Result<Vec<SegmentInfo>, SlateError> {
    // ffmpeg runs with cwd = the slate dir, so the dir handed to it must not be relative.
    let dir = fresh_dir(&o.dir.join(kind.as_str()))?;
    if font_name.is_some() {
        let (title, subtitle) = texts(lang, kind, &o.request_url, o.connecting);
        std::fs::write(dir.join("title.txt"), title)?;
        std::fs::write(dir.join("subtitle.txt"), subtitle)?;
    }
    let with_qr = kind == SlateKind::Idle && !o.request_url.is_empty();
    if with_qr {
        std::fs::write(dir.join(QR_FILE), qr_png(&o.request_url)?)?;
    }
    let (backdrop, seconds) = match background {
        None => (Backdrop::Plain, SLATE_SECONDS),
        Some(bg) if bg.motion => (
            Backdrop::Motion { name: "../bg.mp4" },
            motion_seconds(bg.seconds, o.segment_seconds),
        ),
        Some(_) => (
            Backdrop::Picture {
                name: "../bg.png",
                tone: Tone::Custom,
            },
            SLATE_SECONDS,
        ),
    };
    let filter = slate_filter_on(backdrop, font_name, with_qr, seconds);
    let made = cut_slate(
        &o.ffmpeg_path,
        o.segment_seconds,
        filter,
        seconds,
        dir.clone(),
        kind,
    )
    .await;
    match made {
        // A background ffmpeg cannot draw never costs the channel its slates: plain ones.
        Err(_) if !backdrop.is_plain() => {
            for entry in std::fs::read_dir(&dir)?.flatten() {
                if entry.path().extension().is_some_and(|e| e == "ts") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            let filter = slate_filter(font_name, with_qr, SLATE_SECONDS);
            cut_slate(
                &o.ffmpeg_path,
                o.segment_seconds,
                filter,
                SLATE_SECONDS,
                dir,
                kind,
            )
            .await
        }
        made => made,
    }
}

pub async fn generate_slates(o: &SlateOptions) -> Result<Slates, SlateError> {
    // Japanese without a Japanese font: English slates (the caller logs it).
    let japanese_font_missing = matches!(
        font_for(o.lang, "", &o.font_file, &o.japanese_font_dir),
        FontChoice::JapaneseMissing(_)
    );
    let lang = if japanese_font_missing {
        Lang::En
    } else {
        o.lang
    };
    let root = std::path::absolute(&o.dir)?;
    // One font for the whole set, placed once in the set's folder.
    let font = font_for(lang, "", &o.font_file, &o.japanese_font_dir);
    let (font_name, font_missing) = if font.file().is_file() {
        (Some(place_font(font.file(), &root)?), None)
    } else {
        (None, Some(font.file().to_path_buf()))
    };
    // The owner's background, placed once too; one that cannot be placed is left out.
    let background = o
        .look
        .background
        .as_ref()
        .filter(|bg| std::fs::create_dir_all(&root).is_ok() && bg.place(&root).is_ok());
    let behind = |kind| background.and(o.look.background_for(kind));
    let font_ref = font_name.as_deref();
    let (idle, buffering, pause, fallback, brb) = tokio::join!(
        generate_one(SlateKind::Idle, o, lang, font_ref, behind(SlateKind::Idle)),
        generate_one(
            SlateKind::Buffering,
            o,
            lang,
            font_ref,
            behind(SlateKind::Buffering)
        ),
        generate_one(
            SlateKind::Pause,
            o,
            lang,
            font_ref,
            behind(SlateKind::Pause)
        ),
        generate_one(
            SlateKind::Fallback,
            o,
            lang,
            font_ref,
            behind(SlateKind::Fallback)
        ),
        generate_one(SlateKind::Brb, o, lang, font_ref, behind(SlateKind::Brb))
    );
    let backdrop = BackdropSpec {
        ffmpeg_path: o.ffmpeg_path.clone(),
        dir: root,
        font_file_name: font_name.map(|n| n.trim_start_matches("../").to_string()),
        lang,
        segment_seconds: o.segment_seconds,
        style: o.look.frame_style,
        background: background.cloned(),
    };
    // The plain look of old needs nothing from the channel.
    let backdrop = (backdrop.frames_on() || backdrop.background.is_some())
        .then(|| std::sync::Arc::new(backdrop));
    Ok(Slates {
        idle: idle?,
        buffering: buffering?,
        pause: pause?,
        fallback: fallback?,
        brb: brb?,
        generation: o.generation,
        japanese_font_missing,
        font_missing,
        backdrop,
    })
}

/// Seconds of a frame slate (two segments: made in well under a second).
fn frame_slate_seconds(segment_seconds: u32) -> u32 {
    2 * segment_seconds.max(1)
}

/// The waiting slate `kind` drawn over the last frame of `segment` (`duration_s` long), in its
/// own folder `frames/<kind>-<n>` of the set. Errors leave the plain slate on air.
pub async fn render_backdrop(
    spec: &BackdropSpec,
    kind: SlateKind,
    segment: &Path,
    duration_s: f64,
    n: u64,
) -> Result<Vec<SegmentInfo>, SlateError> {
    let failed = |message: Msg| SlateError::Failed {
        kind: kind.as_str(),
        message,
    };
    let tone = Tone::of_frame(spec.style).ok_or_else(|| failed(Msg::text("off")))?;
    let dir = fresh_dir(&spec.frame_slate_dir(kind, n))?;
    extract_last_frame(
        &spec.ffmpeg_path,
        segment,
        duration_s,
        &dir.join("frame.png"),
    )
    .await
    .map_err(failed)?;
    let font = spec.font_file_name.as_ref().map(|f| format!("../../{f}"));
    if font.is_some() {
        let (title, subtitle) = texts(spec.lang, kind, "", false);
        std::fs::write(dir.join("title.txt"), title)?;
        std::fs::write(dir.join("subtitle.txt"), subtitle)?;
    }
    let seconds = frame_slate_seconds(spec.segment_seconds);
    let backdrop = Backdrop::Picture {
        name: "frame.png",
        tone,
    };
    let filter = slate_filter_on(backdrop, font.as_deref(), false, seconds);
    cut_slate(
        &spec.ffmpeg_path,
        spec.segment_seconds,
        filter,
        seconds,
        dir,
        kind,
    )
    .await
}

/// A PNG (960×540) of the idle slate over the owner's background, in `lang`: the preview of
/// Settings. Made in `work` (emptied first).
pub async fn render_preview(
    ffmpeg_path: &Path,
    font_file: &Path,
    lang: Lang,
    background: &Background,
    work: &Path,
) -> Result<Vec<u8>, Msg> {
    let dir = fresh_dir(work).map_err(|e| e.message())?;
    background.place(&dir).map_err(Msg::text)?;
    let font = font_for(lang, "", font_file, &system_fonts_dir());
    let lang = if matches!(font, FontChoice::JapaneseMissing(_)) {
        Lang::En
    } else {
        lang
    };
    let font_name = if font.file().is_file() {
        let name = place_font(font.file(), &dir.join("x")).map_err(Msg::text)?;
        let (title, subtitle) = texts(lang, SlateKind::Idle, "", false);
        std::fs::write(dir.join("x").join("title.txt"), title).map_err(Msg::text)?;
        std::fs::write(dir.join("x").join("subtitle.txt"), subtitle).map_err(Msg::text)?;
        // The font sits in `x`, ffmpeg runs in the folder above.
        Some(name.replace("../", "x/"))
    } else {
        None
    };
    let backdrop = if background.motion {
        Backdrop::Motion { name: "bg.mp4" }
    } else {
        Backdrop::Picture {
            name: "bg.png",
            tone: Tone::Custom,
        }
    };
    let mut filter = slate_filter_on(backdrop, font_name.as_deref(), false, 1);
    filter = filter.replace("textfile=", "textfile=x/");
    let args: Vec<std::ffi::OsString> = [
        "-v",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        &filter,
        "-frames:v",
        "1",
        "-vf",
        "scale=960:540",
        "-f",
        "image2",
        "-c:v",
        "png",
        "preview.png",
    ]
    .iter()
    .map(std::ffi::OsString::from)
    .collect();
    crate::pipeline::slate_look::run_tool(ffmpeg_path, args, Some(&dir), Duration::from_secs(30))
        .await?;
    let png = std::fs::read(dir.join("preview.png")).map_err(Msg::text)?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(png)
}

/// Where the set on air lives: the three kind folders of the start-up set sit directly in the
/// slates folder (`Root`), every later set has a folder of its own (`Own`).
#[derive(Debug, Clone)]
enum SetDir {
    Root(PathBuf),
    Own(PathBuf),
}

impl SetDir {
    fn remove(&self) {
        match self {
            SetDir::Root(root) => {
                for kind in SlateKind::ALL {
                    let _ = std::fs::remove_dir_all(root.join(kind.as_str()));
                }
                for file in FONT_FILES
                    .into_iter()
                    .chain(["bg.png", "bg.mp4", FRAME_LINK])
                {
                    let _ = std::fs::remove_file(root.join(file));
                }
                let _ = std::fs::remove_dir_all(root.join(FRAMES_DIR));
            }
            SetDir::Own(dir) => {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

struct SwapState {
    /// What the set on air was made for.
    address: SlateAddress,
    generation: u32,
    dir: SetDir,
}

/// What [`SlateSwapper::swap`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapOutcome {
    /// The set on air already shows this address.
    Unchanged,
    /// A new set was made and handed to the channel loop. `address_changed`: for another
    /// public address (not only another language or "connecting"), so a QR code drawn
    /// elsewhere (the info ticker) is out of date too.
    ///
    /// `reconnecting`: the new set says "connecting" (no address while the tunnel is still
    /// getting one, e.g. a quick tunnel that lost its address): the ticker's code waits for the
    /// new address instead of restarting the film for the gap.
    Replaced {
        generation: u32,
        address_changed: bool,
        reconnecting: bool,
    },
    /// No new set: the previous one stays on air. `address_changed` and `reconnecting` as for
    /// `Replaced` (the address changed even though its slates could not be made).
    Failed {
        reason: Msg,
        address_changed: bool,
        reconnecting: bool,
    },
}

/// Replaces the slate set of a running channel when the public address changes: the new set is
/// made in a folder of its own, handed to the channel loop ([`Command::ReplaceSlates`]) and the
/// old folder is deleted only after its segments left the playlist and the retention window.
pub struct SlateSwapper {
    ffmpeg_path: PathBuf,
    font_file: PathBuf,
    root: PathBuf,
    segment_seconds: u32,
    /// Language of the texts for [`Self::swap`] (the app asks for a language with `swap_to`).
    lang: Lang,
    japanese_font_dir: PathBuf,
    /// Notices about the last set made.
    notices: std::sync::Mutex<Vec<Msg>>,
    /// How long the old set's folder is kept after the swap.
    hold: Duration,
    state: tokio::sync::Mutex<SwapState>,
    /// Pending deletions of old sets; dropped with the swapper (a restarted server starts a
    /// fresh swapper and wipes the old folders itself, and must not lose its own to these).
    removals: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Drop for SlateSwapper {
    fn drop(&mut self) {
        let removals = self
            .removals
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for task in removals.drain(..) {
            task.abort();
        }
    }
}

impl SlateSwapper {
    /// `root` is the slates folder, `initial` what the start-up set was made for.
    pub fn new(
        options: &SlateOptions,
        root: PathBuf,
        initial: impl Into<SlateAddress>,
        hold: Duration,
    ) -> Self {
        let mut initial: SlateAddress = initial.into();
        initial.connecting &= initial.public_url.is_empty();
        // The options say what the start-up set was made in.
        initial.lang = options.lang;
        initial.look = options.look.clone();
        Self {
            ffmpeg_path: options.ffmpeg_path.clone(),
            font_file: options.font_file.clone(),
            segment_seconds: options.segment_seconds,
            lang: options.lang,
            japanese_font_dir: options.japanese_font_dir.clone(),
            notices: std::sync::Mutex::new(Vec::new()),
            state: tokio::sync::Mutex::new(SwapState {
                address: initial,
                generation: options.generation,
                dir: SetDir::Root(root.clone()),
            }),
            root,
            hold,
            removals: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The swapper for a channel started with `config` (start-up set: generation 0 in
    /// `<data>/slates`, made for `config.public_url`, `connecting` and the channel's slate
    /// language `lang`, see [`SlateOptions`]).
    pub fn for_config(config: &AppConfig, connecting: bool, lang: Lang, look: SlateLook) -> Self {
        let root = config.data_dir.join("slates");
        // The old set stays until its segments left the playlist (`window_size` segments) and the
        // broadcaster's retention (`RETAIN_S`), plus a margin.
        let window = (config.window_size as u64) * u64::from(config.segment_seconds);
        let hold = Duration::from_secs(window + RETAIN_S + SWAP_MARGIN_S);
        let options = SlateOptions {
            ffmpeg_path: config.ffmpeg_path.clone(),
            font_file: config.font_file.clone(),
            dir: root.clone(),
            request_url: request_url(&config.public_url),
            connecting,
            segment_seconds: config.segment_seconds,
            generation: 0,
            lang,
            japanese_font_dir: system_fonts_dir(),
            look: look.clone(),
        };
        let initial = SlateAddress {
            public_url: config.public_url.clone(),
            connecting,
            lang,
            look,
        };
        Self::new(&options, root, initial, hold)
    }

    /// Makes the set for `public_url` (in the language the swapper started with) and hands it
    /// to the loop behind `commands`. Calls are serialized; one for what is on air does nothing.
    pub async fn swap(&self, public_url: &str, commands: &mpsc::Sender<Command>) -> SwapOutcome {
        let lang = self.lang;
        // The look stays the one on air.
        let look = self.state.lock().await.address.look.clone();
        let address = || SlateAddress {
            lang,
            look,
            ..SlateAddress::from(public_url)
        };
        self.swap_to(address, commands).await
    }

    /// What to tell the person about the last set made (missing fonts), see [`Slates::notices`].
    pub fn notices(&self) -> Vec<Msg> {
        self.notices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Like [`Self::swap`], with the address read once the lock is held: of several racing
    /// swaps the one that runs last sees the newest address, so a stale one never wins.
    pub async fn swap_to<A: Into<SlateAddress>>(
        &self,
        current: impl FnOnce() -> A,
        commands: &mpsc::Sender<Command>,
    ) -> SwapOutcome {
        let mut state = self.state.lock().await;
        let mut address: SlateAddress = current().into();
        // "Connecting" only matters without an address.
        address.connecting &= address.public_url.is_empty();
        if state.address == address {
            return SwapOutcome::Unchanged;
        }
        let public_url = address.public_url.as_str();
        let address_changed = state.address.public_url != address.public_url;
        let reconnecting = address.connecting;
        let generation = state.generation + 1;
        let dir = self.root.join(format!("g{generation}"));
        let made = generate_slates(&SlateOptions {
            ffmpeg_path: self.ffmpeg_path.clone(),
            font_file: self.font_file.clone(),
            dir: dir.clone(),
            request_url: request_url(public_url),
            connecting: address.connecting,
            segment_seconds: self.segment_seconds,
            generation,
            lang: address.lang,
            japanese_font_dir: self.japanese_font_dir.clone(),
            look: address.look.clone(),
        })
        .await;
        let slates = match made {
            Ok(slates) => slates,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return SwapOutcome::Failed {
                    reason: e.message(),
                    address_changed,
                    reconnecting,
                };
            }
        };
        let notices = slates.notices();
        if commands.send(Command::ReplaceSlates(slates)).await.is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return SwapOutcome::Failed {
                reason: Msg::new("log.channel_loop_not_running"),
                address_changed,
                reconnecting,
            };
        }
        *self.notices.lock().unwrap_or_else(PoisonError::into_inner) = notices;
        let old = std::mem::replace(&mut state.dir, SetDir::Own(dir));
        state.address = address;
        state.generation = generation;
        // The old segments may still be in the playlist and in the retention window.
        let hold = self.hold;
        let removal = tokio::spawn(async move {
            tokio::time::sleep(hold).await;
            old.remove();
        });
        let mut removals = self.removals.lock().unwrap_or_else(PoisonError::into_inner);
        removals.retain(|t| !t.is_finished());
        removals.push(removal);
        SwapOutcome::Replaced {
            generation,
            address_changed,
            reconnecting,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::tsrewrite::min_dts;

    fn ffmpeg_bin() -> Option<PathBuf> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
        ["ffmpeg.exe", "ffmpeg"]
            .iter()
            .map(|name| root.join("bin").join(name))
            .find(|p| p.exists())
    }

    fn default_font() -> PathBuf {
        if cfg!(windows) {
            "C:/Windows/Fonts/arial.ttf".into()
        } else {
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".into()
        }
    }

    fn options(ffmpeg: PathBuf, dir: &Path, url: &str, generation: u32) -> SlateOptions {
        SlateOptions {
            ffmpeg_path: ffmpeg,
            font_file: default_font(),
            dir: dir.to_path_buf(),
            request_url: url.into(),
            connecting: false,
            segment_seconds: 4,
            generation,
            lang: Lang::Pl,
            japanese_font_dir: system_fonts_dir(),
            look: SlateLook::default(),
        }
    }

    /// A folder with fake Japanese fonts (`names`), for the choice of font.
    fn fonts_with(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), b"not really a font").unwrap();
        }
        dir
    }

    fn real_japanese_font() -> Option<PathBuf> {
        let font = system_fonts_dir().join(YU_GOTHIC);
        font.is_file().then_some(font)
    }

    #[test]
    fn latin_text_uses_the_default_font_whatever_fonts_exist() {
        let fonts = fonts_with(&[YU_GOTHIC, MEIRYO]);
        let default = Path::new("arial.ttf");
        for lang in [Lang::En, Lang::Pl, Lang::Es, Lang::De, Lang::Fr] {
            assert_eq!(
                font_for(lang, "Buffering… zażółć ñ ü é", default, fonts.path()),
                FontChoice::Default(default.to_path_buf()),
                "{lang:?}"
            );
        }
    }

    #[test]
    fn japanese_uses_yu_gothic_then_meiryo_then_reports_it_missing() {
        let default = Path::new("arial.ttf");
        let both = fonts_with(&[YU_GOTHIC, MEIRYO]);
        assert_eq!(
            font_for(Lang::Ja, "Hello", default, both.path()),
            FontChoice::Japanese(both.path().join(YU_GOTHIC))
        );
        let only_meiryo = fonts_with(&[MEIRYO]);
        assert_eq!(
            font_for(Lang::Ja, "Hello", default, only_meiryo.path()),
            FontChoice::Japanese(only_meiryo.path().join(MEIRYO))
        );
        let none = fonts_with(&[]);
        let missing = font_for(Lang::Ja, "Hello", default, none.path());
        assert_eq!(missing, FontChoice::JapaneseMissing(default.to_path_buf()));
        // Either way a font to draw with is there: the default one.
        assert_eq!(missing.file(), default);
        assert!(!missing.has_japanese());
        assert!(both.path().join(YU_GOTHIC).is_file());
    }

    /// The ticker asks too: a title with Japanese characters needs the Japanese font whatever
    /// the language of the slates is.
    #[test]
    fn japanese_characters_need_the_japanese_font_in_any_language() {
        let fonts = fonts_with(&[YU_GOTHIC]);
        let default = Path::new("arial.ttf");
        for text in [
            "日本語",
            "カタカナ",
            "ひらがな",
            "Tytuł 動画",
            "ＡＢＣ",
            "「quote」",
        ] {
            assert_eq!(
                font_for(Lang::Pl, text, default, fonts.path()),
                FontChoice::Japanese(fonts.path().join(YU_GOTHIC)),
                "{text}"
            );
        }
        let none = fonts_with(&[]);
        assert_eq!(
            font_for(Lang::En, "動画", default, none.path()),
            FontChoice::JapaneseMissing(default.to_path_buf())
        );
    }

    /// Decodes the QR codes found in a grey image.
    fn decode_qr(gray: &image::GrayImage) -> Vec<String> {
        let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(
            gray.width() as usize,
            gray.height() as usize,
            |x, y| gray.get_pixel(x as u32, y as u32).0[0],
        );
        prepared
            .detect_grids()
            .into_iter()
            .filter_map(|g| g.decode().ok().map(|(_, text)| text))
            .collect()
    }

    /// Frame at `at_s` seconds into a slate segment, decoded for QR codes.
    fn qr_in_segment(ffmpeg: &Path, segment: &Path, at_s: f64) -> Vec<String> {
        let frame = segment.with_extension(format!("{at_s}.png"));
        // Output seeking (`-ss` after `-i`): the segment's timestamps do not start at 0.
        let out = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(segment)
            .args(["-ss", &at_s.to_string(), "-frames:v", "1"])
            .arg(&frame)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        decode_qr(&image::open(&frame).unwrap().to_luma8())
    }

    #[test]
    fn filter_with_font_draws_two_texts_from_files() {
        let f = slate_filter(Some("font.ttf"), false, 8);
        assert!(f.contains("textfile=title.txt"));
        assert!(f.contains("textfile=subtitle.txt"));
        assert!(f.contains("fontfile=font.ttf"));
        // A collection keeps its own name; the path stays relative (no `C:\` in the filter).
        let ttc = slate_filter(Some("font.ttc"), false, 8);
        assert!(ttc.contains("fontfile=font.ttc:"), "{ttc}");
        assert!(!ttc.contains('\\') && !ttc.contains("C:"), "{ttc}");
        assert!(f.starts_with("color=c=0x14161c:s=1920x1080:r=30:d=8"));
        assert!(!f.contains("movie="), "no code without an address");
    }

    #[test]
    fn filter_without_font_is_background_only() {
        assert_eq!(
            slate_filter(None, false, 8),
            "color=c=0x14161c:s=1920x1080:r=30:d=8"
        );
    }

    #[test]
    fn filter_with_a_code_overlays_it_between_the_two_texts() {
        let f = slate_filter(Some("font.ttf"), true, 8);
        assert!(f.contains("movie=qr.png"), "{f}");
        assert!(f.contains("overlay=x=(W-w)/2:y=250"), "{f}");
        // The code is independent of the font: it still shows on a text-less slate.
        let bare = slate_filter(None, true, 8);
        assert!(
            bare.contains("movie=qr.png") && !bare.contains("drawtext"),
            "{bare}"
        );
    }

    #[test]
    fn slate_texts_match_the_original() {
        assert_eq!(
            texts(Lang::Pl, SlateKind::Idle, "https://tv.example.com/", false),
            (
                "Brak filmów w kolejce".to_string(),
                "https://tv.example.com/".to_string()
            )
        );
        assert_eq!(
            texts(Lang::Pl, SlateKind::Idle, "", false).1,
            "Dodaj film na stronie zgłoszeń"
        );
        assert_eq!(
            texts(Lang::Pl, SlateKind::Buffering, "x", false),
            (
                "Buforowanie…".to_string(),
                "Film zaraz się zacznie".to_string()
            )
        );
    }

    #[test]
    fn slate_texts_follow_the_language() {
        assert_eq!(
            texts(Lang::En, SlateKind::Idle, "", false),
            (
                "No videos in the queue".to_string(),
                "Add a video on the request page".to_string()
            )
        );
        assert_eq!(
            texts(Lang::En, SlateKind::Idle, "", true).1,
            "Connecting to the internet…"
        );
        assert_eq!(
            texts(Lang::En, SlateKind::Buffering, "", false),
            (
                "Buffering…".to_string(),
                "The video is about to start".to_string()
            )
        );
        assert_eq!(
            texts(Lang::En, SlateKind::Pause, "https://tv.example.com/", false),
            ("Paused — back in a moment".to_string(), String::new())
        );
    }

    #[test]
    fn pause_slate_text_is_polish_with_an_empty_subtitle() {
        assert_eq!(
            texts(Lang::Pl, SlateKind::Pause, "https://tv.example.com/", false),
            ("Pauza — wracamy za chwilę".to_string(), String::new())
        );
        assert_eq!(SlateKind::Pause.as_str(), "pause");
    }

    /// Spec section 6: while the tunnel connects the idle slate says so instead of the hint.
    #[test]
    fn while_the_tunnel_connects_the_idle_slate_says_so() {
        assert_eq!(
            texts(Lang::Pl, SlateKind::Idle, "", true),
            (
                "Brak filmów w kolejce".to_string(),
                "Łączenie z internetem…".to_string()
            )
        );
        // An address always wins.
        assert_eq!(
            texts(Lang::Pl, SlateKind::Idle, "https://tv.example.com/", true).1,
            "https://tv.example.com/"
        );
        assert_eq!(
            texts(Lang::Pl, SlateKind::Pause, "", true),
            ("Pauza — wracamy za chwilę".to_string(), String::new())
        );
    }

    #[test]
    fn a_slate_address_from_text_is_not_connecting() {
        assert_eq!(
            SlateAddress::from("https://a.example.com"),
            SlateAddress {
                public_url: "https://a.example.com".into(),
                connecting: false,
                lang: Lang::En,
                look: SlateLook::default(),
            }
        );
        assert_eq!(SlateAddress::default(), SlateAddress::from(String::new()));
    }

    #[test]
    fn request_url_is_the_public_address_with_a_slash() {
        assert_eq!(request_url(""), "");
        assert_eq!(
            request_url("https://tv.example.com"),
            "https://tv.example.com/"
        );
    }

    #[test]
    fn source_keys_are_unique_per_generation() {
        let mut s = Slates::default();
        assert_eq!(s.source_key(SlateKind::Idle), "idle");
        assert_eq!(s.source_key(SlateKind::Pause), "pause");
        s.generation = 3;
        assert_eq!(s.source_key(SlateKind::Idle), "idle-g3");
        assert_eq!(s.source_key(SlateKind::Buffering), "buffering-g3");
    }

    #[test]
    fn qr_png_decodes_to_the_address_with_a_quiet_zone_and_about_400_px() {
        for url in [
            "https://tv.example.com/",
            "https://abc-def-ghi-jkl-mno.trycloudflare.com/",
            "http://192.168.0.12:8080/",
        ] {
            let png = qr_png(url).unwrap();
            let gray = image::load_from_memory(&png).unwrap().to_luma8();
            assert_eq!(gray.width(), gray.height());
            assert!((300..=400).contains(&gray.width()), "{}", gray.width());
            assert_eq!(decode_qr(&gray), vec![url.to_string()]);
            // Quiet zone: the first dark pixel is 4 whole modules from the edge, and the code
            // is symmetric (same border on the far side).
            let first_dark = gray
                .enumerate_pixels()
                .find(|(_, _, p)| p.0[0] == 0)
                .map(|(x, y, _)| x.min(y))
                .unwrap();
            let last_dark = gray
                .enumerate_pixels()
                .filter(|(_, _, p)| p.0[0] == 0)
                .map(|(x, y, _)| x.max(y))
                .max()
                .unwrap();
            assert!(first_dark % QR_QUIET_MODULES == 0 && first_dark >= QR_QUIET_MODULES);
            assert_eq!(gray.width() - 1 - last_dark, first_dark);
            // Error correction level M: the code carries format bits for M (decoded level).
            let code =
                qrcode::QrCode::with_error_correction_level(url, qrcode::EcLevel::M).unwrap();
            let module = first_dark / QR_QUIET_MODULES;
            assert_eq!(
                gray.width() / module,
                code.width() as u32 + 2 * QR_QUIET_MODULES
            );
        }
    }

    #[tokio::test]
    async fn broken_ffmpeg_reports_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = generate_slates(&SlateOptions {
            font_file: dir.path().join("brak.ttf"),
            ..options(
                "definitely-not-a-real-program-xyz".into(),
                dir.path(),
                "",
                0,
            )
        })
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Could not generate the slate \"idle\": "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn generates_idle_and_buffering_slates_with_polish_text() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let font = default_font();
        let slates = generate_slates(&options(ffmpeg, dir.path(), "https://tv.example.com/", 0))
            .await
            .unwrap();
        for segments in [&slates.idle, &slates.buffering, &slates.pause] {
            assert!(!segments.is_empty());
            let total: f64 = segments.iter().map(|s| s.duration).sum();
            assert!(total > 7.5, "{total}");
            let bytes = std::fs::read(&segments[0].path).unwrap();
            assert!(min_dts(&bytes).is_some());
        }
        if font.exists() {
            let title = std::fs::read_to_string(dir.path().join("idle").join("title.txt")).unwrap();
            assert_eq!(title, "Brak filmów w kolejce");
            let sub =
                std::fs::read_to_string(dir.path().join("idle").join("subtitle.txt")).unwrap();
            assert_eq!(sub, "https://tv.example.com/");
            let pause =
                std::fs::read_to_string(dir.path().join("pause").join("title.txt")).unwrap();
            assert_eq!(pause, "Pauza — wracamy za chwilę");
        }
    }

    #[tokio::test]
    async fn slates_without_font_are_text_less_but_still_generated() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let slates = generate_slates(&SlateOptions {
            font_file: dir.path().join("brak.ttf"),
            ..options(ffmpeg, dir.path(), "", 0)
        })
        .await
        .unwrap();
        assert!(
            !slates.idle.is_empty() && !slates.buffering.is_empty() && !slates.pause.is_empty()
        );
        assert!(!dir.path().join("idle").join("title.txt").exists());
    }

    /// Bright pixels in the band where the title is drawn, of the frame `at_s` seconds into a
    /// segment.
    fn title_pixels(ffmpeg: &Path, segment: &Path, at_s: f64) -> usize {
        let frame = segment.with_extension(format!("{at_s}.title.png"));
        let out = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(segment)
            .args(["-ss", &at_s.to_string(), "-frames:v", "1"])
            .arg(&frame)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let gray = image::open(&frame).unwrap().to_luma8();
        // Idle slate without a code: the title sits at y = (h/2)-90 = 450, 72 px high.
        (440..540)
            .flat_map(|y| (0..gray.width()).map(move |x| (x, y)))
            .filter(|&(x, y)| gray.get_pixel(x, y).0[0] > 200)
            .count()
    }

    #[tokio::test]
    async fn japanese_without_a_japanese_font_falls_back_to_english_and_says_so() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        if !default_font().exists() {
            eprintln!("skip: no default font");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let none = fonts_with(&[]);
        let slates = generate_slates(&SlateOptions {
            lang: Lang::Ja,
            japanese_font_dir: none.path().to_path_buf(),
            ..options(ffmpeg.clone(), dir.path(), "", 0)
        })
        .await
        .unwrap();
        assert!(slates.japanese_font_missing);
        let idle = dir.path().join("idle");
        assert_eq!(
            std::fs::read_to_string(idle.join("title.txt")).unwrap(),
            "No videos in the queue"
        );
        assert!(dir.path().join("font.ttf").is_file());
        assert!(title_pixels(&ffmpeg, &slates.idle[0].path, 1.0) > 500);
        // With the language available nothing is reported.
        let fine = generate_slates(&options(ffmpeg, dir.path(), "", 1))
            .await
            .unwrap();
        assert!(!fine.japanese_font_missing);
    }

    /// Japanese slates with the real system font: the collection is placed next to the slate
    /// (relative name in the filter) and the frame has the text on it.
    #[tokio::test]
    async fn japanese_slates_with_the_system_font_are_generated() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let Some(font) = real_japanese_font() else {
            eprintln!("skip: {YU_GOTHIC} missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let slates = generate_slates(&SlateOptions {
            lang: Lang::Ja,
            ..options(ffmpeg.clone(), dir.path(), "", 0)
        })
        .await
        .unwrap();
        assert!(!slates.japanese_font_missing);
        assert_eq!(
            std::fs::metadata(dir.path().join("font.ttc"))
                .unwrap()
                .len(),
            std::fs::metadata(font).unwrap().len()
        );
        assert!(!dir.path().join("font.ttf").exists());
        // The texts are the Japanese ones (not the English fallback) and are drawn.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("idle").join("title.txt")).unwrap(),
            crate::i18n::t(Lang::Ja, "slates.idle_title", &[])
        );
        assert!(
            std::fs::read_to_string(dir.path().join("idle").join("title.txt"))
                .unwrap()
                .chars()
                .any(is_japanese_char)
        );
        assert!(title_pixels(&ffmpeg, &slates.idle[0].path, 1.0) > 500);
    }

    /// The font is copied once per set (not once per slate) and each slate's filter reaches it
    /// by a relative name; a swapped set has its own copy next to its slates.
    #[tokio::test]
    async fn the_font_is_placed_once_per_set() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        if !default_font().exists() {
            eprintln!("skip: no default font");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        generate_slates(&options(ffmpeg, dir.path(), "", 0))
            .await
            .unwrap();
        assert!(dir.path().join("font.ttf").is_file());
        for kind in SlateKind::ALL {
            let folder = dir.path().join(kind.as_str());
            assert!(
                !folder.join("font.ttf").exists(),
                "{kind:?} has its own copy"
            );
            assert!(folder.join("title.txt").is_file());
        }
        // Dropping the set removes the shared font with the kind folders.
        SetDir::Root(dir.path().to_path_buf()).remove();
        assert!(!dir.path().join("font.ttf").exists());
    }

    #[tokio::test]
    async fn a_missing_default_font_gives_a_notice_and_text_less_slates() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("brak.ttf");
        let slates = generate_slates(&SlateOptions {
            font_file: missing.clone(),
            ..options(ffmpeg, dir.path(), "", 0)
        })
        .await
        .unwrap();
        assert_eq!(slates.font_missing, Some(missing.clone()));
        let notices = slates.notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].key(), "log.slates_font_missing");
        assert!(notices[0].render(Lang::En).contains("FONT_FILE"));
    }

    /// Japanese characters really are drawn (not boxes) with the Japanese font: the same title
    /// leaves clearly more ink than the missing-glyph boxes of the Latin font.
    #[test]
    fn japanese_characters_are_drawn_with_the_japanese_font() {
        let (Some(ffmpeg), Some(font)) = (ffmpeg_bin(), real_japanese_font()) else {
            eprintln!("skip: ffmpeg or {YU_GOTHIC} missing");
            return;
        };
        let render = |font_file: &Path, name: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::copy(font_file, dir.path().join(name)).unwrap();
            std::fs::write(dir.path().join("title.txt"), "日本語の動画").unwrap();
            std::fs::write(dir.path().join("subtitle.txt"), "あいうえお").unwrap();
            let out = std::process::Command::new(&ffmpeg)
                .current_dir(dir.path())
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg(slate_filter(Some(name), false, 1))
                .args(["-frames:v", "1", "out.png"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            image::open(dir.path().join("out.png")).unwrap().to_luma8()
        };
        let japanese = render(&font, "font.ttc");
        assert!(japanese.pixels().filter(|p| p.0[0] > 200).count() > 1500);
        // The glyphs of the Japanese font differ from the Latin font's boxes.
        if default_font().exists() {
            let latin = render(&default_font(), "font.ttf");
            assert_ne!(japanese.as_raw(), latin.as_raw());
        }
    }

    #[tokio::test]
    async fn a_new_language_swaps_in_a_new_set_without_touching_the_address() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        if !default_font().exists() {
            eprintln!("skip: no default font");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        // The swapper starts with the language of its options (pl in `options`).
        let swapper = swapper(
            ffmpeg,
            root.path(),
            "https://a.example.com",
            Duration::from_secs(3600),
        );
        let (tx, mut rx) = mpsc::channel(4);
        let same = |lang| {
            move || SlateAddress {
                lang,
                ..SlateAddress::from("https://a.example.com")
            }
        };
        assert_eq!(
            swapper.swap_to(same(Lang::Pl), &tx).await,
            SwapOutcome::Unchanged
        );
        assert_eq!(
            swapper.swap_to(same(Lang::En), &tx).await,
            SwapOutcome::Replaced {
                generation: 1,
                address_changed: false,
                reconnecting: false
            }
        );
        let Ok(Command::ReplaceSlates(en)) = rx.try_recv() else {
            panic!("no set");
        };
        assert_eq!(en.generation, 1);
        let title = |set: &str| {
            std::fs::read_to_string(root.path().join(set).join("idle").join("title.txt")).unwrap()
        };
        assert_eq!(title("g1"), "No videos in the queue");
        // Back to Polish: another set; the same language again: nothing.
        assert_eq!(
            swapper.swap_to(same(Lang::Pl), &tx).await,
            SwapOutcome::Replaced {
                generation: 2,
                address_changed: false,
                reconnecting: false
            }
        );
        assert_eq!(title("g2"), "Brak filmów w kolejce");
        assert_eq!(
            swapper.swap_to(same(Lang::Pl), &tx).await,
            SwapOutcome::Unchanged
        );
        assert!(swapper.notices().is_empty());
    }

    /// Review Focus 3: the code on the airing slate is readable and leads to the request page.
    #[tokio::test]
    async fn the_idle_slate_shows_a_qr_code_that_decodes_to_the_request_page() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let url = "https://tv-przyklad.trycloudflare.com/";
        let slates = generate_slates(&options(ffmpeg.clone(), dir.path(), url, 0))
            .await
            .unwrap();
        let first = &slates.idle[0].path;
        let wanted = vec![url.to_string()];
        assert_eq!(qr_in_segment(&ffmpeg, first, 0.0), wanted, "first frame");
        assert_eq!(qr_in_segment(&ffmpeg, first, 3.0), wanted, "later frame");
        let last = &slates.idle.last().unwrap().path;
        assert_eq!(qr_in_segment(&ffmpeg, last, 1.0), wanted, "last segment");
        // Only the idle slate has a code.
        assert!(qr_in_segment(&ffmpeg, &slates.pause[0].path, 1.0).is_empty());
        assert!(qr_in_segment(&ffmpeg, &slates.buffering[0].path, 1.0).is_empty());
    }

    #[tokio::test]
    async fn without_an_address_the_idle_slate_has_no_code() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let slates = generate_slates(&options(ffmpeg.clone(), dir.path(), "", 0))
            .await
            .unwrap();
        assert!(!dir.path().join("idle").join(QR_FILE).exists());
        assert!(qr_in_segment(&ffmpeg, &slates.idle[0].path, 1.0).is_empty());
        if default_font().exists() {
            let sub =
                std::fs::read_to_string(dir.path().join("idle").join("subtitle.txt")).unwrap();
            assert_eq!(sub, "Dodaj film na stronie zgłoszeń");
        }
    }

    fn swapper(ffmpeg: PathBuf, root: &Path, url: &str, hold: Duration) -> SlateSwapper {
        let o = options(ffmpeg, root, "", 0);
        SlateSwapper::new(&o, root.to_path_buf(), url, hold)
    }

    #[tokio::test]
    async fn a_swap_makes_a_new_set_in_its_own_folder_that_decodes_to_the_new_address() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let first = generate_slates(&options(
            ffmpeg.clone(),
            root.path(),
            "https://stary.example.com/",
            0,
        ))
        .await
        .unwrap();
        let swapper = swapper(
            ffmpeg.clone(),
            root.path(),
            "https://stary.example.com",
            Duration::from_secs(3600),
        );
        let (tx, mut rx) = mpsc::channel(4);

        // Same address: nothing to do.
        assert_eq!(
            swapper.swap("https://stary.example.com", &tx).await,
            SwapOutcome::Unchanged
        );
        assert!(rx.try_recv().is_err());

        assert_eq!(
            swapper.swap("https://nowy.example.com", &tx).await,
            SwapOutcome::Replaced {
                generation: 1,
                address_changed: true,
                reconnecting: false
            }
        );
        let Ok(Command::ReplaceSlates(second)) = rx.try_recv() else {
            panic!("the new set was not handed over");
        };
        assert_eq!(second.generation, 1);
        assert_eq!(second.source_key(SlateKind::Idle), "idle-g1");
        assert!(second.idle[0].path.starts_with(root.path().join("g1")));
        assert_eq!(
            qr_in_segment(&ffmpeg, &second.idle[0].path, 1.0),
            vec!["https://nowy.example.com/".to_string()]
        );
        // The set on air keeps its files (the hold is an hour).
        assert!(first.idle[0].path.exists());

        // A second change makes generation 2 and clears the code with the address.
        assert_eq!(
            swapper.swap("", &tx).await,
            SwapOutcome::Replaced {
                generation: 2,
                address_changed: true,
                reconnecting: false
            }
        );
        let Ok(Command::ReplaceSlates(third)) = rx.try_recv() else {
            panic!("the third set was not handed over");
        };
        assert_eq!(third.generation, 2);
        assert!(qr_in_segment(&ffmpeg, &third.idle[0].path, 1.0).is_empty());
    }

    /// No address in both, but "connecting" is a different slate: it is swapped in, once.
    #[tokio::test]
    async fn a_connecting_tunnel_swaps_in_the_connecting_slate() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let swapper = swapper(ffmpeg.clone(), root.path(), "", Duration::from_secs(3600));
        let (tx, mut rx) = mpsc::channel(4);
        let connecting = || SlateAddress {
            public_url: String::new(),
            connecting: true,
            lang: Lang::Pl,
            look: SlateLook::default(),
        };
        assert_eq!(
            swapper.swap_to(connecting, &tx).await,
            SwapOutcome::Replaced {
                generation: 1,
                address_changed: false,
                reconnecting: true
            }
        );
        let Ok(Command::ReplaceSlates(set)) = rx.try_recv() else {
            panic!("the connecting set was not handed over");
        };
        assert!(qr_in_segment(&ffmpeg, &set.idle[0].path, 1.0).is_empty());
        if default_font().exists() {
            let sub =
                std::fs::read_to_string(root.path().join("g1").join("idle").join("subtitle.txt"))
                    .unwrap();
            assert_eq!(sub, "Łączenie z internetem…");
        }
        assert_eq!(
            swapper.swap_to(connecting, &tx).await,
            SwapOutcome::Unchanged
        );
    }

    #[test]
    fn the_swapper_for_a_connecting_start_knows_its_initial_slate() {
        let config = crate::config::AppConfig {
            public_url: String::new(),
            ..crate::app_settings::app_config(
                &crate::app_settings::AppSettings::default(),
                Path::new("H"),
            )
        };
        let swapper = SlateSwapper::for_config(&config, true, Lang::Fr, SlateLook::default());
        let state = swapper.state.try_lock().unwrap();
        assert_eq!(
            state.address,
            SlateAddress {
                public_url: String::new(),
                connecting: true,
                lang: Lang::Fr,
                look: SlateLook::default(),
            }
        );
    }

    #[tokio::test]
    async fn the_old_set_is_deleted_only_after_the_hold() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let first = generate_slates(&options(ffmpeg.clone(), root.path(), "", 0))
            .await
            .unwrap();
        let hold = Duration::from_secs(4);
        let swapper = swapper(ffmpeg, root.path(), "", hold);
        let (tx, mut rx) = mpsc::channel(4);
        let started = std::time::Instant::now();
        assert!(matches!(
            swapper.swap("https://a.example.com", &tx).await,
            SwapOutcome::Replaced { .. }
        ));
        let Ok(Command::ReplaceSlates(second)) = rx.try_recv() else {
            panic!("no set");
        };
        // Start-up set: its three folders sit in the root; they stay while the hold runs.
        assert!(first.idle[0].path.exists());
        assert!(root.path().join("pause").is_dir());

        let gone = tokio::time::timeout(Duration::from_secs(30), async {
            while root.path().join("idle").exists() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "the old folders were never removed");
        assert!(started.elapsed() >= hold, "removed before the hold ended");
        for kind in SlateKind::ALL {
            assert!(!root.path().join(kind.as_str()).exists());
        }
        // The new set is untouched.
        assert!(second.idle[0].path.exists());

        // Swapping again removes the previous *own* folder (g1) after the hold.
        assert!(matches!(
            swapper.swap("https://b.example.com", &tx).await,
            SwapOutcome::Replaced {
                generation: 2,
                address_changed: true,
                reconnecting: false
            }
        ));
        assert!(root.path().join("g1").is_dir());
        let gone = tokio::time::timeout(Duration::from_secs(30), async {
            while root.path().join("g1").exists() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "g1 was never removed");
        assert!(root.path().join("g2").is_dir());
    }

    #[tokio::test]
    async fn a_failed_generation_keeps_the_previous_set_and_reports_why() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("idle")).unwrap();
        let swapper = swapper(
            "definitely-not-a-real-program-xyz".into(),
            root.path(),
            "https://stary.example.com",
            Duration::from_millis(10),
        );
        let (tx, mut rx) = mpsc::channel(4);
        let outcome = swapper.swap("https://nowy.example.com", &tx).await;
        // The address changed even though its slates could not be made (the ticker's code
        // follows the address on its own).
        let SwapOutcome::Failed {
            reason: why,
            address_changed: true,
            reconnecting: false,
        } = outcome
        else {
            panic!("{outcome:?}");
        };
        assert!(
            why.to_string().contains("Could not generate the slate"),
            "{why}"
        );
        assert!(rx.try_recv().is_err(), "nothing may reach the loop");
        // The old set and its folders are untouched even after the hold would have passed.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(root.path().join("idle").is_dir());
        assert!(
            !root.path().join("g1").exists(),
            "the half-made folder is cleaned up"
        );
        // The address on air did not change: the same request is tried again, not skipped.
        assert!(matches!(
            swapper.swap("https://nowy.example.com", &tx).await,
            SwapOutcome::Failed { .. }
        ));
        assert_eq!(
            swapper.swap("https://stary.example.com", &tx).await,
            SwapOutcome::Unchanged
        );
    }

    #[tokio::test]
    async fn dropping_the_swapper_cancels_the_pending_deletion() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        generate_slates(&options(ffmpeg.clone(), root.path(), "", 0))
            .await
            .unwrap();
        let swapper = swapper(ffmpeg, root.path(), "", Duration::from_secs(1));
        let (tx, _rx) = mpsc::channel(4);
        assert!(matches!(
            swapper.swap("https://a.example.com", &tx).await,
            SwapOutcome::Replaced { .. }
        ));
        // A restarted server wipes the folders itself and must not lose its new ones to a
        // deletion the old server scheduled.
        drop(swapper);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(root.path().join("idle").is_dir());
    }

    /// Two swaps race while the address changes: the address is read under the swapper's lock,
    /// so the set that ends up on air is for the newest one (never N+1 then a stale N).
    #[tokio::test]
    async fn racing_swaps_end_on_the_latest_address() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let swapper = swapper(ffmpeg.clone(), root.path(), "", Duration::from_secs(3600));
        let (tx, mut rx) = mpsc::channel(4);
        let saved = std::sync::Mutex::new("https://a.example.com".to_string());
        let read = || saved.lock().unwrap().clone();
        let first = swapper.swap_to(read, &tx);
        let second = async {
            // Starts while the first one holds the lock (generating) and sees a newer address.
            tokio::time::sleep(Duration::from_millis(300)).await;
            *saved.lock().unwrap() = "https://b.example.com".to_string();
            swapper.swap_to(read, &tx).await
        };
        let (a, b) = tokio::join!(first, second);
        assert_eq!(
            a,
            SwapOutcome::Replaced {
                generation: 1,
                address_changed: true,
                reconnecting: false
            }
        );
        assert_eq!(
            b,
            SwapOutcome::Replaced {
                generation: 2,
                address_changed: true,
                reconnecting: false
            }
        );
        let Ok(Command::ReplaceSlates(one)) = rx.try_recv() else {
            panic!("no first set");
        };
        let Ok(Command::ReplaceSlates(two)) = rx.try_recv() else {
            panic!("no second set");
        };
        assert_eq!((one.generation, two.generation), (1, 2));
        assert_eq!(
            qr_in_segment(&ffmpeg, &two.idle[0].path, 1.0),
            vec!["https://b.example.com/".to_string()]
        );
        // Nothing stale follows.
        assert_eq!(swapper.swap_to(read, &tx).await, SwapOutcome::Unchanged);
    }

    #[tokio::test]
    async fn a_stopped_loop_fails_the_swap_and_keeps_the_old_folder() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("idle")).unwrap();
        let swapper = swapper(ffmpeg, root.path(), "", Duration::from_millis(10));
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let outcome = swapper.swap("https://nowy.example.com", &tx).await;
        assert!(matches!(outcome, SwapOutcome::Failed { .. }), "{outcome:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(root.path().join("idle").is_dir());
    }

    /// Final review M1: an aborted slate generation (a swap cancelled, the app quitting) stops
    /// its ffmpeg instead of leaving it running. The "ffmpeg" here is the fake cloudflared
    /// (`examples/fake_cloudflared.rs`, built by a plain `cargo test`) scripted to run until
    /// killed; a process whose working directory is a slate folder keeps that folder from
    /// being deleted on Windows.
    #[cfg(windows)]
    #[tokio::test]
    async fn an_aborted_generation_stops_its_ffmpeg() {
        let exe = std::env::current_exe().unwrap();
        let fake = exe
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples")
            .join("fake_cloudflared.exe");
        assert!(
            fake.exists(),
            "{} is missing: run `cargo build --example fake_cloudflared`",
            fake.display()
        );
        let bin = tempfile::tempdir().unwrap();
        let ffmpeg = bin.path().join("ffmpeg.exe");
        if std::fs::hard_link(&fake, &ffmpeg).is_err() {
            std::fs::copy(&fake, &ffmpeg).unwrap();
        }
        std::fs::write(
            bin.path().join("fake_cloudflared.json"),
            r#"[{"serve_metrics": false}]"#,
        )
        .unwrap();
        let out = tempfile::tempdir().unwrap();
        let slates = out.path().join("slates");
        let options = options(ffmpeg, &slates, "https://tv.example.com/", 0);
        let generation = tokio::spawn(async move { generate_slates(&options).await });
        let log = bin.path().join("fake_cloudflared.log");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
            < 3
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the three ffmpeg did not start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        generation.abort();
        let _ = generation.await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Err(e) = std::fs::remove_dir_all(&slates) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slate folder is still in use (ffmpeg left running): {e}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    /// The pixel at `(x, y)` of the frame `at_s` seconds into a segment.
    fn pixel(ffmpeg: &Path, segment: &Path, at_s: f64, x: u32, y: u32) -> [u8; 3] {
        let frame = segment.with_extension(format!("{at_s}.px.png"));
        let out = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(segment)
            .args(["-ss", &at_s.to_string(), "-frames:v", "1"])
            .arg(&frame)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        image::open(&frame).unwrap().to_rgb8().get_pixel(x, y).0
    }

    /// Whether the first video frame of `segment` is a keyframe.
    fn starts_with_keyframe(ffprobe: &Path, segment: &Path) -> bool {
        let out = std::process::Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v",
                "-read_intervals",
                "%+#1",
            ])
            .args(["-show_entries", "frame=key_frame", "-of", "csv=p=0"])
            .arg(segment)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().starts_with('1')
    }

    #[tokio::test]
    async fn the_owner_background_is_drawn_behind_the_idle_slate_with_a_keyframe_per_segment() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let ffprobe = ffmpeg.with_file_name(if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        });
        let tools = crate::pipeline::slate_look::Tools {
            ffmpeg: ffmpeg.clone(),
            ffprobe: ffprobe.clone(),
        };
        let data = tempfile::tempdir().unwrap();
        let red = data.path().join("red.png");
        let made = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=640x480",
            ])
            .args(["-frames:v", "1"])
            .arg(&red)
            .status()
            .unwrap();
        assert!(made.success());
        let bg = crate::pipeline::slate_look::store_background(
            &tools,
            data.path(),
            &std::fs::read(&red).unwrap(),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let slates = generate_slates(&SlateOptions {
            segment_seconds: 1,
            look: SlateLook {
                background: Some(bg),
                ..SlateLook::default()
            },
            ..options(ffmpeg.clone(), dir.path(), "https://tv.example.com/", 0)
        })
        .await
        .unwrap();
        // Idle: red (a little darker) in a corner, the code still readable; every 1 s segment
        // starts on a keyframe.
        assert_eq!(slates.idle.len(), 8);
        for seg in &slates.idle {
            assert!(
                starts_with_keyframe(&ffprobe, &seg.path),
                "{}",
                seg.path.display()
            );
        }
        let p = pixel(&ffmpeg, &slates.idle[3].path, 0.5, 40, 40);
        assert!(p[0] > 150 && p[1] < 60 && p[2] < 60, "{p:?}");
        assert_eq!(
            qr_in_segment(&ffmpeg, &slates.idle[0].path, 0.0),
            vec!["https://tv.example.com/".to_string()]
        );
        // The pause slate keeps the plain background (not asked for all slates).
        let p = pixel(&ffmpeg, &slates.pause[0].path, 0.5, 40, 40);
        assert!(p[0] < 40, "{p:?}");
        let spec = slates
            .backdrop
            .as_ref()
            .expect("the countdown needs the background");
        assert!(!spec.frames_on());

        // A GIF of 2 s behind every slate: the idle loop is 2 segments long.
        let gif = data.path().join("a.gif");
        let made = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:r=10:d=2",
            ])
            .arg(&gif)
            .status()
            .unwrap();
        assert!(made.success());
        let moving = crate::pipeline::slate_look::store_background(
            &tools,
            data.path(),
            &std::fs::read(&gif).unwrap(),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let slates = generate_slates(&SlateOptions {
            segment_seconds: 1,
            look: SlateLook {
                background: Some(moving),
                background_all: true,
                frame_style: FrameStyle::Dim,
            },
            ..options(ffmpeg.clone(), dir.path(), "", 0)
        })
        .await
        .unwrap();
        assert_eq!(slates.idle.len(), 2);
        assert!(
            slates
                .idle
                .iter()
                .all(|s| starts_with_keyframe(&ffprobe, &s.path))
        );
        let p = pixel(&ffmpeg, &slates.pause[0].path, 0.5, 40, 40);
        assert!(p[2] > 150 && p[0] < 60, "{p:?}");
        assert!(slates.backdrop.as_ref().is_some_and(|b| b.frames_on()));
    }

    #[tokio::test]
    async fn a_waiting_slate_is_drawn_over_the_last_frame() {
        let Some(ffmpeg) = ffmpeg_bin() else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let slates = generate_slates(&SlateOptions {
            segment_seconds: 1,
            look: SlateLook {
                frame_style: FrameStyle::Dim,
                ..SlateLook::default()
            },
            ..options(ffmpeg.clone(), dir.path(), "", 0)
        })
        .await
        .unwrap();
        let spec = slates.backdrop.clone().unwrap();
        let film = dir.path().join("film.ts");
        let made = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=lime:s=1280x720:r=30:d=1",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "mpegts"])
            .arg(&film)
            .status()
            .unwrap();
        assert!(made.success());
        let started = std::time::Instant::now();
        let segments = render_backdrop(&spec, SlateKind::Pause, &film, 1.0, 1)
            .await
            .unwrap();
        eprintln!("frame slate made in {:?}", started.elapsed());
        assert_eq!(segments.len(), 2);
        assert!(
            segments[0]
                .path
                .starts_with(spec.frame_slate_dir(SlateKind::Pause, 1))
        );
        let p = pixel(&ffmpeg, &segments[1].path, 0.5, 40, 40);
        // Lime, dimmed: green clearly above the plain slate's grey.
        assert!(p[1] > 100 && p[0] < 80, "{p:?}");
        if default_font().exists() {
            assert!(title_pixels(&ffmpeg, &segments[0].path, 0.5) > 500);
        }
        // A broken segment: an error (the plain slate stays on air).
        std::fs::write(&film, [0x47u8; 188]).unwrap();
        assert!(
            render_backdrop(&spec, SlateKind::Pause, &film, 1.0, 2)
                .await
                .is_err()
        );
    }
}
