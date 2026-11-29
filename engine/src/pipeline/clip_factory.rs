//! The real clip factory: resolve, probe and start an ffmpeg cut. Port of
//! `src/pipeline/clipFactory.ts`, extended with the info ticker (stage 4).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::Connection;

use crate::addons::subtitles::SubtitleSource;
use crate::capture::{
    CaptureInputs, CaptureRegistry, Platform, capture_inputs, fit_filter, is_capture_source,
    redact, sensitive_texts, token_of, x_display,
};
use crate::config::VideoEncoder;
use crate::db::{AddedBy, ChannelSettings, ItemStatus, QueueItem, QueueRepo, SettingsRepo};
use crate::i18n::{Lang, Msg};
use crate::live::LiveValue;
use crate::pipeline::advanced::AdvancedSettings;
use crate::pipeline::audio_visual::{
    AudioLook, CoverSource, NextSlot, Picture, PreparedVisual, VisualJob,
    prepare as prepare_visual, wants_cover,
};
use crate::pipeline::channel::{BoxFuture, ClipFactory, ClipHandle};
use crate::pipeline::ffmpeg_args::{
    ClipArgsOptions, ClipExtras, MAX_HEIGHT, RateLimit, ReadRate, build_clip_args_ext, clip_fades,
    height_caps, light_profile,
};
use crate::pipeline::live_subs::{
    self, FontArg, LiveSubsJob, LiveSubsRun, Sidecar, SubtitleLayout, sidecar_args_offset,
};
use crate::pipeline::loading::{LoadStage, LoadStages};
use crate::pipeline::probe::{
    AudioTags, ProbeError, SubtitleKind, VideoInfo, VideoMode, decide_video_mode, probe_video,
};
use crate::pipeline::segmenter::{ClipSegmenter, SegmentInfo, SegmenterState};
use crate::pipeline::slate_look::{Backdrop, backdrop_source, text_shadow};
use crate::pipeline::slates::{FontChoice, font_for, qr_image, request_url, system_fonts_dir};
use crate::pipeline::temp_downloads::{Lease, TempDownloads, is_tiktok};
use crate::pipeline::ticker::{
    CAPTION_FILE, FONTS_DIR, OverlayContext, QR_FILE, QR_PX, QrOverlay, Schedule, SlowWatch,
    TEXT_FILE, TickerContent, TickerMode, TickerQr, TickerWriter, compose_text, overlay_filter,
    prepare_after_s, window_budget_px,
};
use crate::pipeline::tracks;
use crate::resolver::torrent::{is_magnet, is_stream_route_url};
use crate::resolver::ytdlp::{FALLBACK_YOUTUBE_CLIENT, youtube_client};
use crate::resolver::{MediaResolver, ResolvedStream, StreamInput};
use crate::rules::{HostResolver, check_media_url, check_media_urls};
use crate::stats::{ClipStats, ProbeSummary, StreamMode};

/// Retries when removing a clip directory (Windows may hold a file lock for a moment).
const REMOVE_RETRIES: u32 = 3;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Source read rate: 1.5× real time leaves headroom without downloading the whole film.
pub const READRATE: f64 = 1.5;
/// Source read rate of a clip with the info ticker: real time, so ffmpeg (and the text it
/// draws) stays only the initial burst (20 s) ahead of the stream; at 1.5× it would draw the
/// text minutes before it airs and finish a long film with its last part's text frozen.
pub const TICKER_READRATE: f64 = 1.0;

/// How often a running ticker re-reads what it shows (and ffmpeg's progress).
const TICKER_REFRESH: Duration = Duration::from_millis(500);
/// How often the "Up next" line of an audio picture looks at the queue (ffmpeg re-reads it
/// once a second).
const AUDIO_NEXT_REFRESH: Duration = Duration::from_millis(1000);

pub type SharedLogFn = Arc<dyn Fn(Msg) + Send + Sync>;

pub struct ClipFactoryDeps {
    pub resolver: Arc<dyn MediaResolver>,
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    /// Read when each clip starts: the desktop app may change it while the channel runs.
    pub encoder: LiveValue<VideoEncoder>,
    pub segment_seconds: u32,
    pub clips_dir: PathBuf,
    /// Where yt-dlp downloads the films that cannot be read from their address (TikTok).
    pub temp_dir: PathBuf,
    pub db: Arc<Mutex<Connection>>,
    pub channel_id: i64,
    pub log: Option<SharedLogFn>,
    /// The info ticker's Latin font (`FONT_FILE`, like the slates).
    pub font_file: PathBuf,
    /// The public address (the request page in the ticker and its QR code); read while the
    /// ticker runs.
    pub public_url: LiveValue<String>,
    /// Looks up the host of the media a viewer's link led to (the home-network protection).
    pub host_resolver: Arc<dyn HostResolver>,
    /// Whether the media of a viewer's link is checked (always, but with the fake resolver of
    /// the black-box tests, whose media are local files).
    pub check_viewer_media: bool,
    /// The resolver of viewers' links (no owner cookies; the egress filter); `None`: the same
    /// as `resolver`.
    pub viewer_resolver: Option<Arc<dyn MediaResolver>>,
    /// The egress guard ([`crate::egress::EgressProxy::url`]) ffmpeg/ffprobe fetch the media
    /// of a viewer's link through; `None`: direct.
    pub viewer_proxy: Option<String>,
}

impl ClipFactoryDeps {
    /// The resolver for a source: a viewer's goes through [`Self::viewer_resolver`].
    fn resolver_for(&self, viewer: bool) -> &dyn MediaResolver {
        match &self.viewer_resolver {
            Some(r) if viewer => r.as_ref(),
            _ => self.resolver.as_ref(),
        }
    }
}

/// Log entry written when a clip starts.
pub fn clip_start_line(
    item: &QueueItem,
    mode: VideoMode,
    info: &VideoInfo,
    start_at_s: f64,
) -> Msg {
    let action = match mode {
        VideoMode::Copy => Msg::new("log.clip_action_copy"),
        VideoMode::Transcode => Msg::new("log.clip_action_transcode"),
    };
    let silent = if info.has_audio {
        Msg::text("")
    } else {
        Msg::new("log.clip_no_audio")
    };
    let resume = if start_at_s > 0.0 {
        // Math.round
        Msg::new("log.clip_resume").arg("seconds", (start_at_s + 0.5).floor() as i64)
    } else {
        Msg::text("")
    };
    Msg::new("log.clip_start")
        .arg("id", item.id)
        .arg("title", &item.title)
        .arg_msg("action", action)
        .arg("codec", &info.codec)
        .arg("height", info.height)
        .arg("fps", info.fps)
        .arg_msg("silent", silent)
        .arg_msg("resume", resume)
}

/// Copy or convert: the ticker is drawn on a converted picture, so it forces the conversion
/// (like `forceTranscode`).
pub fn clip_video_mode(info: &VideoInfo, settings: &ChannelSettings) -> VideoMode {
    decide_video_mode(info, settings.force_transcode || settings.ticker.enabled)
}

/// A film taller than the maximum output resolution is converted even when it could be copied.
pub fn capped_mode(mode: VideoMode, info: &VideoInfo, copy_cap: u32) -> VideoMode {
    if mode == VideoMode::Copy && info.height > copy_cap {
        VideoMode::Transcode
    } else {
        mode
    }
}

/// Burned-in subtitles are drawn on a converted picture: they force the conversion (a film
/// that would be copied is converted).
pub fn subtitled_mode(mode: VideoMode, info: &VideoInfo, burns_subtitles: bool) -> VideoMode {
    if burns_subtitles {
        decide_video_mode(info, true)
    } else {
        mode
    }
}

/// How fast the source is read: a live stream as it comes, any clip without the ticker at
/// [`READRATE`]; a clip with the ticker at real time ([`TICKER_READRATE`]), catching up at
/// [`READRATE`] after a stall (ffmpeg's own catch-up, 1.05×, would take minutes to win back
/// a few seconds), and without the initial burst when it is the next film prepared
/// `ahead` of its turn (the prefetch window is its cushion; with the burst too, its text
/// would be drawn about 80 s before it airs).
pub fn clip_readrate(live: bool, ticker: bool, ahead: bool) -> Option<ReadRate> {
    match (live, ticker) {
        (true, _) => None,
        (false, true) => Some(ReadRate {
            rate: TICKER_READRATE,
            initial_burst_s: if ahead {
                0.0
            } else {
                crate::pipeline::ffmpeg_args::INITIAL_BURST_S
            },
            catchup: Some(READRATE),
        }),
        (false, false) => Some(ReadRate::new(READRATE)),
    }
}

/// [`clip_readrate`] of a clip that draws live subtitles: without the initial burst. At the
/// burst's speed (ten times real time and more) the text is brought up to date every 50 ms,
/// half a second of film, and it lands on the wrong frames; measured, the cues of the burst
/// were all missed or merged (`live_subs_real_lead_is_measured`, `VRCINEMA_LEAD_BURST=20`).
pub fn live_text_readrate(rate: Option<ReadRate>) -> Option<ReadRate> {
    rate.map(|r| ReadRate {
        initial_burst_s: 0.0,
        ..r
    })
}

/// Marks in ffmpeg's error output of the ticker's filters (ffmpeg names a filter of a graph
/// `Parsed_<filter>_<n>`) and of the files they read: only such a failure starts the clip
/// again without the ticker. Plain words ("movie", "font") would also match a film's file name.
const TICKER_ERROR_MARKS: [&str; 10] = [
    "[parsed_drawtext_",
    "[parsed_drawbox_",
    "[parsed_movie_",
    "[parsed_overlay_",
    "[parsed_color_",
    "'ticker.txt'",
    "'qr.txt'",
    "'qr.png'",
    // The burned-in subtitles (Settings → Advanced) share the plain restart.
    "[parsed_subtitles_",
    "no such filter: 'subtitles'",
];

/// Settings → Advanced for one clip of `clip_len_s` seconds (`None`: a live stream or an
/// unknown end) starting at film second `start_at_s`, with the subtitle file `subtitles` in the
/// clip folder.
pub fn clip_extras(
    adv: &AdvancedSettings,
    clip_len_s: Option<f64>,
    subtitles: Option<String>,
    start_at_s: f64,
) -> ClipExtras {
    let (fade_in_s, fade_out) = if adv.transitions_enabled {
        clip_fades(adv.transition_s, clip_len_s)
    } else {
        (None, None)
    };
    let rate = RateLimit::from_settings(adv.peak_mbps, adv.peak_buffer_s);
    ClipExtras {
        fade_in_s,
        fade_out,
        rate: (rate != RateLimit::default()).then_some(rate),
        loudness_target: adv.loudness_enabled.then_some(adv.loudness_target),
        subtitles: subtitles.map(|file| (file, start_at_s)),
        ..ClipExtras::default()
    }
}

/// The film's subtitles in `lang` copied into the clip folder as `subs.<ext>`; `None` (logged
/// when it is not just a disk file): the film airs without them. Fetched once per film and
/// language (`clips/_subs`, emptied at every start of the server), a film without any is
/// remembered too.
async fn fetch_subtitles(
    d: &ClipFactoryDeps,
    item: &QueueItem,
    lang: &str,
    out_dir: &Path,
) -> Option<String> {
    let cache = d.clips_dir.join("_subs");
    std::fs::create_dir_all(&cache).ok()?;
    let stem = cache.join(format!("{}-{lang}", item.id));
    let none_mark = cache.join(format!("{}-{lang}.none", item.id));
    if none_mark.exists() {
        return None;
    }
    let log = |msg: Msg| {
        if let Some(log) = &d.log {
            log(msg);
        }
    };
    let cached =
        crate::resolver::ytdlp::subtitle_file(&crate::resolver::ytdlp::files_of(&stem), lang);
    let file = match cached {
        Some(file) => file,
        None => match d
            .resolver_for(item.added_by == AddedBy::Public)
            .subtitles(&item.source_url, lang, &stem)
            .await
        {
            None => return None,
            Some(Ok(Some(file))) => file,
            Some(Ok(None)) => {
                let _ = std::fs::write(&none_mark, b"");
                log(Msg::new("log.subtitles_none")
                    .arg("lang", lang)
                    .arg("title", &item.title));
                return None;
            }
            Some(Err(e)) => {
                log(Msg::new("log.subtitles_failed")
                    .arg("title", &item.title)
                    .arg_msg("error", e.0));
                return None;
            }
        },
    };
    let ext = file
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "vtt".into());
    let name = format!("subs.{ext}");
    std::fs::create_dir_all(out_dir).ok()?;
    std::fs::copy(&file, out_dir.join(&name)).ok()?;
    Some(name)
}

/// A clip whose film's own text subtitles are drawn live ([`live_subs`]).
struct LiveTextStart<'a> {
    item: &'a QueueItem,
    info: &'a VideoInfo,
    /// `0:s:<index>` of `input`.
    index: u32,
    input: &'a StreamInput,
    start_at_s: f64,
    /// The owner's sync offset (seconds, positive: later).
    offset_s: f64,
    out_dir: &'a Path,
    /// Height of the converted frame.
    frame_height: u32,
    /// The info ticker is drawn too (the subtitles go above its band).
    ticker: bool,
}

/// The live subtitles prepared for a clip: the clip's filters, the sidecar and the layout.
struct LiveText {
    overlay: String,
    sidecar: Sidecar,
    layout: SubtitleLayout,
    /// The script of each font slot of `overlay`.
    scripts: Vec<live_subs::Script>,
}

/// Places the font and the (empty) text files of the live subtitles in the clip folder;
/// `None` (logged): the film airs without them.
fn prepare_live_text(d: &ClipFactoryDeps, s: &LiveTextStart<'_>) -> Option<LiveText> {
    let lang = s
        .info
        .tracks
        .subtitles
        .iter()
        .find(|t| t.index == s.index)
        .map(|t| t.lang.as_str())
        .unwrap_or_default();
    let default = font_for(Lang::En, "", &d.font_file, &system_fonts_dir());
    let slots = live_text_fonts(
        &live_subs::slot_scripts(lang),
        default.file(),
        &system_fonts_dir(),
        cfg!(windows),
    );
    let placed = slots
        .iter()
        .map(|(_, font)| match font {
            SlotFont::File(file) if file.is_file() => {
                place_ticker_font(file, &d.clips_dir).map(FontArg::File)
            }
            SlotFont::File(file) => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                file.display().to_string(),
            )),
            SlotFont::Name(name) => Ok(FontArg::Name((*name).to_string())),
        })
        .collect::<std::io::Result<Vec<FontArg>>>()
        .and_then(|fonts| live_subs::prepare_slots(s.out_dir, fonts.len()).map(|()| fonts));
    let fonts = match placed {
        Ok(fonts) => fonts,
        Err(e) => {
            if let Some(log) = &d.log {
                log(Msg::new("log.subtitles_failed")
                    .arg("title", &s.item.title)
                    .arg_msg("error", Msg::text(e)));
            }
            return None;
        }
    };
    let layout = SubtitleLayout::new(s.frame_height, s.ticker);
    Some(LiveText {
        overlay: layout.filter_fonts(&fonts),
        sidecar: sidecar_args_offset(s.input, s.index, s.start_at_s, s.offset_s),
        layout,
        scripts: slots.into_iter().map(|(script, _)| script).collect(),
    })
}

/// Where a font slot's font comes from.
#[derive(Debug, Clone, PartialEq)]
enum SlotFont {
    File(PathBuf),
    /// A fontconfig name (Linux).
    Name(&'static str),
}

/// The font of each slot for `scripts` (the first the default font, `default`): on Windows a
/// system font file in `fonts_dir` that covers the script (a script without one is left out:
/// its cues are drawn with the default font); elsewhere a fontconfig name, only for a track
/// whose language is known (an unknown one keeps the default font alone, as a system without
/// fontconfig in its ffmpeg would refuse the names).
fn live_text_fonts(
    scripts: &[live_subs::Script],
    default: &Path,
    fonts_dir: &Path,
    windows: bool,
) -> Vec<(live_subs::Script, SlotFont)> {
    let unknown_language = scripts.len() > 2 || scripts.is_empty();
    let mut out = vec![(
        live_subs::Script::Latin,
        SlotFont::File(default.to_path_buf()),
    )];
    for &script in scripts.iter().filter(|s| **s != live_subs::Script::Latin) {
        let font = if windows {
            live_subs::fonts::windows_font_file(script, fonts_dir).map(SlotFont::File)
        } else if unknown_language {
            None
        } else {
            Some(SlotFont::Name(live_subs::fonts::linux_font(script)))
        };
        if let Some(font) = font.filter(|f| out.iter().all(|(_, o)| o != f)) {
            out.push((script, font));
        }
    }
    out
}

/// What a clip burns in and plays of the film's own streams (spec §4): the owner's choice or
/// the preferred languages.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackPlan {
    /// `0:a:<n>` of the source.
    pub audio_stream: u32,
    /// The film's own subtitle stream burned in, and whether it is a picture one.
    pub subtitle: Option<(u32, SubtitleKind)>,
    /// A subtitle addon's file burned in instead (spec 2026-11-29 §B).
    pub addon: Option<crate::addons::subtitles::AddonSubtitle>,
    /// The owner's sync offset of text subtitles (seconds, positive: later).
    pub offset_s: f64,
    /// The owner turned the subtitles off for this film (no yt-dlp subtitles either).
    pub subtitles_off: bool,
}

/// The tracks of a clip of `info` for the owner's `choice` and the advanced settings. The
/// audio choice only counts for a source whose sound is its own (one input); a live stream
/// gets no subtitles.
pub fn track_plan(
    info: &VideoInfo,
    choice: &crate::db::tracks::ItemTracks,
    adv: &AdvancedSettings,
    one_input: bool,
    live: bool,
) -> TrackPlan {
    let audio_prefs = tracks::lang_list(&adv.preferred_audio_langs);
    let subtitle_prefs = tracks::lang_list(&adv.preferred_subtitle_langs);
    let audio_stream = if one_input {
        tracks::choose_audio(&info.tracks.audio, &audio_prefs, choice.audio_track).unwrap_or(0)
    } else {
        0
    };
    let addons = choice.addon_subs.as_deref().unwrap_or_default();
    let pick = if live {
        None
    } else {
        tracks::choose_subtitle_any(
            &info.tracks.subtitles,
            addons,
            &subtitle_prefs,
            choice.subtitle_track,
            choice.subtitle_addon.as_deref(),
        )
    };
    let subtitle = match pick {
        Some(tracks::SubtitlePick::File(i)) => info
            .tracks
            .subtitles
            .iter()
            .find(|t| t.index == i)
            .map(|t| (t.index, t.kind)),
        _ => None,
    };
    let addon = match pick {
        Some(tracks::SubtitlePick::Addon(sub)) => Some(sub.clone()),
        _ => None,
    };
    TrackPlan {
        audio_stream,
        subtitle,
        addon,
        offset_s: choice.subtitle_offset_ms as f64 / 1000.0,
        subtitles_off: choice.subtitle_track == Some(tracks::SUBTITLES_OFF),
    }
}

/// The language of yt-dlp's subtitles: the first preferred subtitle language, else the
/// earlier single setting.
pub fn ytdlp_subtitle_language(adv: &AdvancedSettings) -> String {
    tracks::lang_list(&adv.preferred_subtitle_langs)
        .into_iter()
        .next()
        .unwrap_or_else(|| adv.subtitles_language.clone())
}

/// ffmpeg's last error lines say the ticker's filters failed (not the source or the encoder).
pub fn ticker_failure(stderr_tail: &[String]) -> bool {
    stderr_tail.iter().any(|line| {
        let line = line.to_lowercase();
        TICKER_ERROR_MARKS.iter().any(|mark| line.contains(mark))
    })
}

/// How long ffmpeg cuts a clip started at `start_at_s`: up to the film's out point (`None`: to
/// the end, also for a live stream or a start at or past the out point).
pub fn out_point_limit(item: &QueueItem, live: bool, start_at_s: f64) -> Option<f64> {
    let out = item.out_s.filter(|_| !live)?;
    (out > start_at_s).then_some(out - start_at_s)
}

/// Length of the film for the progress line: none for a live stream.
pub fn progress_duration(live: bool, duration_s: Option<f64>) -> Option<f64> {
    if live { None } else { duration_s }
}

/// Removes a clip directory, best effort with a few retries. A leftover directory is cleared at
/// the next server start.
async fn remove_dir(dir: &Path) {
    for attempt in 0..=REMOVE_RETRIES {
        match tokio::fs::remove_dir_all(dir).await {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < REMOVE_RETRIES => {
                tokio::time::sleep(REMOVE_RETRY_DELAY * (attempt + 1)).await;
            }
            Err(_) => return,
        }
    }
}

/// Removes `dir` once `seg`'s ffmpeg has really exited (Windows keeps open files locked).
fn remove_after_exit(seg: Arc<ClipSegmenter>, dir: PathBuf) {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => {
            rt.spawn(async move {
                seg.wait().await;
                remove_dir(&dir).await;
            });
        }
        Err(_) => {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// The ticker of a running clip: the task keeping its text up to date and its speed warning.
struct TickerRun {
    task: tokio::task::AbortHandle,
    slow: Arc<AtomicBool>,
    /// The request address whose QR code this ticker draws (`""`: no code).
    code: String,
}

/// The same clip without the ticker, started when ffmpeg cannot draw it (e.g. a broken font)
/// before the first segment: no attempt of the film is used up.
struct PlainRestart {
    args: Vec<OsString>,
    out_dir: PathBuf,
    mode: VideoMode,
    encoder: VideoEncoder,
}

/// A running ffmpeg cut of one clip.
struct RealClipHandle {
    seg: Arc<ClipSegmenter>,
    out_dir: PathBuf,
    ffmpeg_path: PathBuf,
    duration_s: Option<f64>,
    copies_video: bool,
    probe: ProbeSummary,
    mode: StreamMode,
    /// `None` when the video is copied.
    encoder: Option<VideoEncoder>,
    ticker: Option<TickerRun>,
    fallback: Option<PlainRestart>,
    /// A segment came out (after that a failure is a normal failure, not the ticker's).
    produced: bool,
    item_id: i64,
    title: String,
    log: Option<SharedLogFn>,
    disposed: bool,
    /// The film's own text subtitles drawn live (their sidecar ends with the clip).
    live_subtitles: Option<LiveSubsRun>,
    /// The downloaded film this clip plays (removed a while after its last clip is gone).
    _download: Option<Lease>,
}

impl RealClipHandle {
    /// ffmpeg failed before its first segment because of the ticker: it is started again
    /// without. Any other failure (the source, the encoder) is reported as usual.
    fn restart_pending(&self) -> bool {
        self.fallback.is_some()
            && !self.produced
            && self.seg.state() == SegmenterState::Failed
            && ticker_failure(&self.seg.stderr_tail())
    }

    fn stop_ticker(&mut self) {
        if let Some(ticker) = self.ticker.take() {
            ticker.task.abort();
            ticker.slow.store(false, Ordering::Relaxed);
        }
    }

    fn restart_plain(&mut self) {
        let Some(plain) = self.fallback.take() else {
            return;
        };
        let error = self
            .seg
            .error()
            .unwrap_or_else(|| Msg::new("item_errors.ffmpeg_stopped"));
        let key = if self.ticker.is_some() {
            "log.ticker_failed_plain"
        } else {
            "log.subtitles_failed_plain"
        };
        self.stop_ticker();
        // The plain clip draws no subtitles: their sidecar ends now.
        self.live_subtitles = None;
        if let Some(log) = &self.log {
            log(Msg::new(key)
                .arg("id", self.item_id)
                .arg("title", &self.title)
                .arg_msg("error", error));
        }
        remove_after_exit(Arc::clone(&self.seg), self.out_dir.clone());
        self.seg = Arc::new(ClipSegmenter::start(
            &self.ffmpeg_path,
            plain.args,
            plain.out_dir.clone(),
            None,
        ));
        self.out_dir = plain.out_dir;
        self.copies_video = plain.mode == VideoMode::Copy;
        self.mode = stream_mode(plain.mode);
        self.encoder = (plain.mode == VideoMode::Transcode).then_some(plain.encoder);
    }
}

fn stream_mode(mode: VideoMode) -> StreamMode {
    match mode {
        VideoMode::Copy => StreamMode::Copy,
        VideoMode::Transcode => StreamMode::Transcode,
    }
}

impl ClipHandle for RealClipHandle {
    fn state(&self) -> SegmenterState {
        if self.restart_pending() {
            return SegmenterState::Running;
        }
        self.seg.state()
    }

    fn error(&self) -> Option<Msg> {
        if self.restart_pending() {
            return None;
        }
        self.seg.error()
    }

    fn duration_s(&self) -> Option<f64> {
        self.duration_s
    }

    fn copies_video(&self) -> bool {
        self.copies_video
    }

    fn poll(&mut self) -> Vec<SegmentInfo> {
        let fresh = self.seg.poll();
        if !fresh.is_empty() {
            self.produced = true;
            self.fallback = None;
        }
        if self.restart_pending() {
            self.restart_plain();
        }
        fresh
    }

    fn kill(&mut self) {
        self.seg.kill();
    }

    fn stats(&self) -> ClipStats {
        ClipStats {
            probe: Some(self.probe.clone()),
            mode: Some(self.mode),
            encoder: self.encoder.map(|e| e.as_str().to_string()),
            pid: self.seg.pid(),
            speed: self.seg.speed(),
            ticker_slow: self.ticker_slow(),
        }
    }

    fn ticker_slow(&self) -> bool {
        self.ticker
            .as_ref()
            .is_some_and(|t| t.slow.load(Ordering::Relaxed))
    }

    fn ticker_code(&self) -> Option<String> {
        self.ticker.as_ref().map(|t| t.code.clone())
    }

    /// Non-blocking: kills ffmpeg, and a background task removes the directory once the process
    /// has really exited (Windows keeps open files locked until then).
    fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.stop_ticker();
        if let Some(subs) = self.live_subtitles.take() {
            subs.stop();
        }
        self.fallback = None;
        self.seg.kill();
        remove_after_exit(Arc::clone(&self.seg), self.out_dir.clone());
    }
}

impl Drop for RealClipHandle {
    /// A handle dropped without `dispose()` (e.g. a restarted channel) must not leave ffmpeg
    /// running or its files behind.
    fn drop(&mut self) {
        self.dispose();
    }
}

/// Analyses a source before its clip starts; injectable so tests need no real ffprobe.
#[async_trait::async_trait]
pub trait VideoProber: Send + Sync {
    async fn probe(&self, ffprobe: &Path, inputs: &[StreamInput]) -> Result<VideoInfo, ProbeError>;
}

/// The real thing: [`probe_video`].
pub struct FfprobeProber;

#[async_trait::async_trait]
impl VideoProber for FfprobeProber {
    async fn probe(&self, ffprobe: &Path, inputs: &[StreamInput]) -> Result<VideoInfo, ProbeError> {
        probe_video(ffprobe, inputs).await
    }
}

/// Cheap to clone: every field is shared.
#[derive(Clone)]
pub struct RealClipFactory {
    deps: Arc<ClipFactoryDeps>,
    counter: Arc<AtomicU64>,
    /// Which of the owner's messages the ticker shows next (interval mode), across clips.
    rotation: Arc<AtomicUsize>,
    prober: Arc<dyn VideoProber>,
    downloads: TempDownloads,
    /// Films resolved and analysed ahead of their turn ([`ClipFactory::prepare`]).
    prepared: Arc<Mutex<Vec<PreparedFilm>>>,
    /// The live captures of this computer (`capture:` items); `None`: none here.
    capture: Option<Arc<CaptureRegistry>>,
    /// What each film's start is doing (the panel's "Now loading").
    loading: LoadStages,
    /// The subtitle addons and the cache of their files; `None`: no addon subtitles.
    addon_subtitles: Option<Arc<SubtitleSource>>,
}

/// How long a film resolved ahead stays usable (a site's address may expire).
const PREPARED_KEEP: Duration = Duration::from_secs(20 * 60);
/// Films resolved ahead kept at most.
const PREPARED_MAX: usize = 4;

/// A film resolved and analysed ahead of its turn, for its link.
struct PreparedFilm {
    item_id: i64,
    source_url: String,
    at: std::time::Instant,
    probed: Probed,
}

impl RealClipFactory {
    /// The film resolved ahead for `item` (its link unchanged, still fresh), taken out.
    fn take_prepared(&self, item: &QueueItem) -> Option<Probed> {
        let mut films = self.prepared.lock().unwrap_or_else(PoisonError::into_inner);
        films.retain(|f| f.at.elapsed() < PREPARED_KEEP);
        let at = films
            .iter()
            .position(|f| f.item_id == item.id && f.source_url == item.source_url)?;
        Some(films.remove(at).probed)
    }

    fn keep_prepared(&self, item: &QueueItem, probed: Probed) {
        let mut films = self.prepared.lock().unwrap_or_else(PoisonError::into_inner);
        films.retain(|f| f.at.elapsed() < PREPARED_KEEP && f.item_id != item.id);
        if films.len() >= PREPARED_MAX {
            films.remove(0);
        }
        films.push(PreparedFilm {
            item_id: item.id,
            source_url: item.source_url.clone(),
            at: std::time::Instant::now(),
            probed,
        });
    }
}

/// The link of `item` as the programs may see it: a viewer's link is looked up again first
/// (its name may have started to point into the owner's network since the request).
async fn checked_source(d: &ClipFactoryDeps, item: &QueueItem) -> Result<(String, bool), Msg> {
    // A file a viewer sent has no address to look up: it was checked when it arrived and its
    // resolver only opens files of the uploads folder. A magnet link is always the owner's
    // choice (viewers cannot send one; the owner picks it as the source of a title request):
    // its only input is this app's stream route (see `checked_inputs`).
    let viewer = item.added_by == AddedBy::Public
        && d.check_viewer_media
        && !crate::uploads::is_upload_source(&item.source_url)
        && !is_magnet(&item.source_url);
    let source = if viewer {
        check_media_url(&item.source_url, d.host_resolver.as_ref())
            .await
            .map_err(|e| Msg::error(e.code()))?
    } else {
        item.source_url.clone()
    };
    Ok((source, viewer))
}

/// Asks the subtitle addons for the film's subtitles once (when it has a catalog title and
/// they were never listed): the window's dialog lists them anew.
async fn list_addon_subtitles(
    source: Option<&SubtitleSource>,
    d: &ClipFactoryDeps,
    item: &QueueItem,
    inputs: &[StreamInput],
) {
    let Some(source) = source else {
        return;
    };
    let (listed, prefs) = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        let listed = crate::db::tracks::item_tracks(&conn, item.id)
            .map(|t| t.addon_subs.is_some())
            .unwrap_or(true);
        let prefs = SettingsRepo::new(&conn)
            .get(d.channel_id)
            .map(|s| tracks::lang_list(&s.advanced.preferred_subtitle_langs))
            .unwrap_or_default();
        (listed, prefs)
    };
    if listed || item.is_live {
        return;
    }
    let size = inputs
        .first()
        .and_then(|i| crate::addons::subtitles::local_size(&i.url));
    crate::addons::subtitles::list_for_item(
        &source.client,
        &d.db,
        item.id,
        &item.source_url,
        &item.title,
        &prefs,
        size,
        crate::addons::subtitles::Ask::Remembered,
    )
    .await;
}

/// The chosen addon subtitles copied into the clip folder as `subs.<ext>` (downloaded once per
/// item); `None` (logged): the film airs without them.
async fn place_addon_subtitles(
    source: Option<&SubtitleSource>,
    d: &ClipFactoryDeps,
    item: &QueueItem,
    sub: &crate::addons::subtitles::AddonSubtitle,
    out_dir: &Path,
) -> Option<String> {
    let source = source?;
    let placed = async {
        let file = crate::addons::subtitles::ensure_file(
            &source.client,
            &source.dir,
            item.id,
            sub,
            crate::addons::subtitles::Ask::Remembered,
        )
        .await
        .map_err(|e| e.0)?;
        let ext = file
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_else(|| "srt".into());
        let name = format!("subs.{ext}");
        std::fs::create_dir_all(out_dir).map_err(Msg::text)?;
        std::fs::copy(&file, out_dir.join(&name)).map_err(Msg::text)?;
        Ok::<String, Msg>(name)
    }
    .await;
    match placed {
        Ok(name) => Some(name),
        Err(e) => {
            if let Some(log) = &d.log {
                log(Msg::new("log.subtitles_failed")
                    .arg("title", &item.title)
                    .arg_msg("error", e));
            }
            None
        }
    }
}

/// Resolves and analyses `item` ahead of its turn (the same checks as a start) and keeps the
/// result for its start.
async fn prepare_film(factory: RealClipFactory, item: QueueItem) -> Result<(), Msg> {
    // A capture has nothing to resolve (and is live: never prepared by the channel anyway).
    if is_capture_source(&item.source_url) {
        return Ok(());
    }
    let d = Arc::clone(&factory.deps);
    let (source, viewer) = checked_source(&d, &item).await?;
    let probed = resolve_and_probe(
        &d,
        &factory.downloads,
        factory.prober.as_ref(),
        &item,
        &source,
        viewer,
        None,
    )
    .await?;
    // Its streams for the panel's choice before it airs.
    {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = crate::db::tracks::save_streams(&conn, item.id, &probed.1.tracks);
    }
    list_addon_subtitles(
        factory.addon_subtitles.as_deref(),
        &d,
        &item,
        &probed.0.inputs,
    )
    .await;
    factory.keep_prepared(&item, probed);
    Ok(())
}

pub fn create_clip_factory(deps: ClipFactoryDeps) -> RealClipFactory {
    let downloads = TempDownloads::new(deps.temp_dir.clone());
    RealClipFactory {
        deps: Arc::new(deps),
        counter: Arc::new(AtomicU64::new(0)),
        rotation: Arc::new(AtomicUsize::new(0)),
        prober: Arc::new(FfprobeProber),
        downloads,
        prepared: Arc::new(Mutex::new(Vec::new())),
        capture: None,
        loading: LoadStages::default(),
        addon_subtitles: None,
    }
}

impl RealClipFactory {
    /// Tests: probes with `prober` instead of ffprobe.
    pub fn with_prober(mut self, prober: Arc<dyn VideoProber>) -> Self {
        self.prober = prober;
        self
    }

    /// Shares the downloaded films with the window's Preview ([`crate::preview_source`]): a
    /// film downloaded for one is played by the other (one download per film).
    pub fn with_downloads(mut self, downloads: TempDownloads) -> Self {
        self.downloads = downloads;
        self
    }

    /// Lists and airs the subtitles of the subtitle addons (spec 2026-11-29 §B).
    pub fn with_addon_subtitles(mut self, source: SubtitleSource) -> Self {
        self.addon_subtitles = Some(Arc::new(source));
        self
    }

    /// Airs the owner's live captures ([`crate::capture`]) kept in `registry`.
    pub fn with_capture(mut self, registry: Arc<CaptureRegistry>) -> Self {
        self.capture = Some(registry);
        self
    }

    /// Reports the stage of every start in `loading` (read by the panel).
    pub fn with_loading(mut self, loading: LoadStages) -> Self {
        self.loading = loading;
        self
    }
}

/// A viewer's link: what it led to must not be the owner's network, and the programs get exactly
/// the address that was checked (not the text the extractor wrote, which they could read
/// differently), before ffprobe or ffmpeg touch it.
///
/// A magnet source plays only from this app's own stream route (its addresses are not a
/// viewer's: nothing else is accepted for it).
async fn checked_inputs(
    d: &ClipFactoryDeps,
    viewer: bool,
    source: &str,
    mut stream: ResolvedStream,
) -> Result<ResolvedStream, Msg> {
    if is_magnet(source) {
        let ours = !stream.inputs.is_empty()
            && stream
                .inputs
                .iter()
                .all(|i| is_stream_route_url(&i.url) && i.headers.is_empty());
        return if ours {
            Ok(stream)
        } else {
            Err(Msg::error("torrent_failed"))
        };
    }
    if viewer {
        let raw: Vec<&str> = stream.inputs.iter().map(|i| i.url.as_str()).collect();
        let checked = check_media_urls(&raw, d.host_resolver.as_ref())
            .await
            .map_err(|e| Msg::error(e.code()))?;
        for (input, url) in stream.inputs.iter_mut().zip(checked) {
            input.url = url;
            // What the address leads to (redirects, playlist segments) is checked per
            // connection by the egress guard.
            input.proxy.clone_from(&d.viewer_proxy);
        }
    }
    Ok(stream)
}

/// The yt-dlp client of a YouTube stream (its first `googlevideo.com` input), `None` for
/// any other stream.
fn stream_youtube_client(stream: &ResolvedStream) -> Option<String> {
    stream.inputs.iter().find_map(|i| youtube_client(&i.url))
}

/// One line per YouTube resolution: which yt-dlp client made the address and whether yt-dlp
/// had a JavaScript runtime (the address itself never reaches the log).
fn log_youtube_client(d: &ClipFactoryDeps, item: &QueueItem, client: &str, source: &str) {
    let Some(log) = &d.log else {
        return;
    };
    let key = if d.resolver.js_runtime_passed(source) == Some(true) {
        "log.ytdlp_client"
    } else {
        "log.ytdlp_client_no_js"
    };
    log(Msg::new(key)
        .arg("id", item.id)
        .arg("title", &item.title)
        .arg("client", client));
}

/// Probes the resolved stream. YouTube refusing the address (HTTP 403/401) makes yt-dlp
/// resolve once more with [`FALLBACK_YOUTUBE_CLIENT`]; when that one fails too, the last
/// probe error is returned (inner `Err`), for the download fallback or the start's failure
/// (and the channel's retry of the film). The outer `Err`: the fallback's resolution failed.
async fn probe_or_fallback(
    d: &ClipFactoryDeps,
    prober: &dyn VideoProber,
    item: &QueueItem,
    source: &str,
    viewer: bool,
    stream: ResolvedStream,
) -> Result<Result<(ResolvedStream, VideoInfo), ProbeError>, Msg> {
    let client = stream_youtube_client(&stream);
    if let Some(client) = &client {
        log_youtube_client(d, item, client, source);
    }
    let error = match prober.probe(&d.ffprobe_path, &stream.inputs).await {
        Ok(info) => return Ok(Ok((stream, info))),
        Err(e) => e,
    };
    let Some(client) = client.filter(|_| error.access_denied()) else {
        return Ok(Err(error));
    };
    let Some(again) = d
        .resolver_for(viewer)
        .resolve_with_fallback_client(source)
        .await
    else {
        return Ok(Err(error));
    };
    if let Some(log) = &d.log {
        log(Msg::new("log.ytdlp_fallback_client")
            .arg("id", item.id)
            .arg("title", &item.title)
            .arg("client", client)
            .arg("fallback", FALLBACK_YOUTUBE_CLIENT));
    }
    let again = checked_inputs(d, viewer, source, again.map_err(|e| e.0)?).await?;
    if let Some(client) = stream_youtube_client(&again) {
        log_youtube_client(d, item, &client, source);
    }
    Ok(prober
        .probe(&d.ffprobe_path, &again.inputs)
        .await
        .map(|info| (again, info)))
}

/// What a clip plays: the stream, its analysis and the downloaded film it holds, if any.
type Probed = (ResolvedStream, VideoInfo, Option<Lease>);

/// Keeps the site's picture of a film (yt-dlp's `thumbnail`) for the lists of the panel: only
/// an `https` address of a named host (never a bare IP address or a local name, which the
/// owner's browser would then ask for); for a viewer's film only from a big site's picture
/// server (a viewer's own server would learn the owner's address from the request).
fn remember_thumbnail(d: &ClipFactoryDeps, item: &QueueItem, stream: &ResolvedStream) {
    let allowed = |u: &&str| {
        if item.added_by == AddedBy::Public {
            crate::db::thumbs::is_known_site_picture(u)
        } else {
            crate::db::is_public_thumbnail(u)
        }
    };
    let Some(url) = stream.thumbnail.as_deref().filter(allowed) else {
        return;
    };
    let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
    // A picture kept already (the catalog's poster) is better than the site's frame.
    if crate::db::thumbnails(&conn, &[item.id]).is_ok_and(|kept| kept.contains_key(&item.id)) {
        return;
    }
    let _ = crate::db::set_thumbnail(&conn, item.id, url);
}

/// Resolves and probes the source; a TikTok film, or one whose address was refused to
/// ffprobe (HTTP 403/401), is downloaded by yt-dlp and played from the disk. `loading`: the
/// start's stages are reported there (not for a film resolved ahead of its turn).
async fn resolve_and_probe(
    d: &ClipFactoryDeps,
    downloads: &TempDownloads,
    prober: &dyn VideoProber,
    item: &QueueItem,
    source: &str,
    viewer: bool,
    loading: Option<&LoadStages>,
) -> Result<Probed, Msg> {
    let stream = d
        .resolver_for(viewer)
        .resolve(source)
        .await
        .map_err(|e| e.0)?;
    remember_thumbnail(d, item, &stream);
    let stream = checked_inputs(d, viewer, source, stream).await?;
    let live = item.is_live || stream.is_live;
    let duration_s = stream.duration_s;
    let downloading = || {
        if let Some(l) = loading {
            l.set(item.id, LoadStage::Downloading);
        }
    };
    // TikTok's addresses answer 403 to everything but yt-dlp: not even probed.
    if !live && is_tiktok(source) {
        downloading();
        if let Some(found) =
            download_and_probe(d, downloads, prober, item, source, viewer, duration_s).await
        {
            return found;
        }
    }
    match probe_or_fallback(d, prober, item, source, viewer, stream).await? {
        Ok((stream, info)) => Ok((stream, info, None)),
        // The address was refused (any site): yt-dlp may still fetch the film itself. When
        // that fails too, the refusal is what the start fails with.
        Err(error) if !live && error.access_denied() => {
            downloading();
            match download_and_probe(d, downloads, prober, item, source, viewer, duration_s).await {
                Some(Ok(found)) => Ok(found),
                _ => Err(error.message()),
            }
        }
        Err(error) => Err(error.message()),
    }
}

/// yt-dlp downloads `source` into the temp folder and the file is probed; `None`: the
/// resolver of this source cannot download.
async fn download_and_probe(
    d: &ClipFactoryDeps,
    downloads: &TempDownloads,
    prober: &dyn VideoProber,
    item: &QueueItem,
    source: &str,
    viewer: bool,
    duration_s: Option<f64>,
) -> Option<Result<Probed, Msg>> {
    let stem = match downloads.stem(item.id) {
        Ok(stem) => stem,
        Err(e) => return Some(Err(Msg::error("source_message").arg("detail", e))),
    };
    Some(
        match d.resolver_for(viewer).download(source, &stem).await? {
            Ok(found) => {
                match checked_download_sources(d.host_resolver.as_ref(), viewer, &found.sources)
                    .await
                {
                    Ok(()) => {
                        probe_download(d, prober, downloads.adopt(item.id, found.file), duration_s)
                            .await
                    }
                    Err(msg) => {
                        let _ = std::fs::remove_file(&found.file);
                        Err(msg)
                    }
                }
            }
            Err(e) => Err(e.0),
        },
    )
}

/// A viewer's download airs only when every address yt-dlp fetched it from passes the
/// home-network check (it extracts the link again for a download, so these are not the
/// addresses checked before); no addresses at all is refused too.
async fn checked_download_sources(
    hosts: &dyn HostResolver,
    viewer: bool,
    sources: &[String],
) -> Result<(), Msg> {
    if !viewer {
        return Ok(());
    }
    if sources.is_empty() {
        return Err(Msg::error("download_sources_unknown"));
    }
    let raw: Vec<&str> = sources.iter().map(String::as_str).collect();
    check_media_urls(&raw, hosts)
        .await
        .map(|_| ())
        .map_err(|e| Msg::error(e.code()))
}

/// Probes a downloaded film (a new one, or the item's earlier download on a resume or a seek).
async fn probe_download(
    d: &ClipFactoryDeps,
    prober: &dyn VideoProber,
    film: Lease,
    duration_s: Option<f64>,
) -> Result<Probed, Msg> {
    let stream = ResolvedStream {
        inputs: vec![StreamInput {
            url: film.path().to_string_lossy().into_owned(),
            headers: Vec::new(),
            proxy: None,
        }],
        title: String::new(),
        duration_s,
        is_live: false,
        ..Default::default()
    };
    let info = prober
        .probe(&d.ffprobe_path, &stream.inputs)
        .await
        .map_err(|e| e.message())?;
    Ok((stream, info, Some(film)))
}

/// The title of the film after `item_id`: the first queued one that is not this one (a
/// prefetched clip is itself still queued).
fn next_title(
    conn: &Connection,
    channel_id: i64,
    item_id: i64,
) -> rusqlite::Result<Option<String>> {
    Ok(QueueRepo::new(conn)
        .list_by_status(channel_id, &[ItemStatus::Queued])?
        .into_iter()
        .find(|i| i.id != item_id)
        .map(|i| i.title))
}

/// Keeps the "Up next" line of an audio-only clip's picture up to date while it runs (the
/// queue changes: a film added, removed, moved). `written`: the title the line has now.
async fn run_audio_next(
    slot: NextSlot,
    db: Arc<Mutex<Connection>>,
    channel_id: i64,
    item_id: i64,
    dir: PathBuf,
    seg: Arc<ClipSegmenter>,
    mut written: Option<String>,
) {
    while seg.state() == SegmenterState::Running {
        tokio::time::sleep(AUDIO_NEXT_REFRESH).await;
        let next = {
            let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
            next_title(&conn, channel_id, item_id)
        };
        let Ok(next) = next else { continue };
        if next == written {
            continue;
        }
        let (slot, dir, title) = (slot.clone(), dir.clone(), next.clone());
        // Writing may wait for ffmpeg reading the file: not on a runtime thread.
        let done = tokio::task::spawn_blocking(move || slot.write(&dir, title.as_deref()))
            .await
            .is_ok_and(|r| r.is_ok());
        if done {
            written = next;
        }
    }
}

/// Where a running ticker reads what it shows.
#[derive(Clone)]
struct ContentSource {
    db: Arc<Mutex<Connection>>,
    channel_id: i64,
    item_id: i64,
    public_url: LiveValue<String>,
    /// The font has Japanese: without it, Japanese texts are drawn in English.
    japanese_font: bool,
}

impl ContentSource {
    fn read(&self) -> rusqlite::Result<TickerContent> {
        let (settings, next) = {
            let conn = self.db.lock().unwrap_or_else(PoisonError::into_inner);
            let settings = SettingsRepo::new(&conn).get(self.channel_id)?;
            (settings, next_title(&conn, self.channel_id, self.item_id)?)
        };
        let lang = match settings.slate_language {
            Lang::Ja if !self.japanese_font => Lang::En,
            lang => lang,
        };
        Ok(TickerContent {
            lang,
            settings: settings.ticker,
            next_title: next,
            address: request_url(&self.public_url.get()),
        })
    }
}

/// The ticker of a clip about to start: its filters and the writer of its texts.
struct PreparedTicker {
    overlay: String,
    /// The request address whose QR code the overlay draws (`""`: no code).
    code: String,
    writer: TickerWriter,
    source: ContentSource,
}

/// A copy of `font` in `<clips>/_fonts`, named by its file name and size (a changed font gets
/// a new name, a running ffmpeg may hold the old one), as ffmpeg sees it from a clip folder.
fn place_ticker_font(font: &Path, clips_dir: &Path) -> std::io::Result<String> {
    let size = std::fs::metadata(font)?.len();
    let stem: String = font
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ext = if font
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ttc"))
    {
        "ttc"
    } else {
        "ttf"
    };
    let name = format!("{stem}-{size}.{ext}");
    let dir = clips_dir.join(FONTS_DIR);
    let target = dir.join(&name);
    if std::fs::metadata(&target).is_ok_and(|m| m.len() == size) {
        return Ok(format!("../{FONTS_DIR}/{name}"));
    }
    std::fs::create_dir_all(&dir)?;
    // Two clips may start at once: each copies to its own file, the last rename wins.
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        COPIES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::copy(font, &tmp)?;
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        if !std::fs::metadata(&target).is_ok_and(|m| m.len() == size) {
            return Err(e);
        }
    }
    Ok(format!("../{FONTS_DIR}/{name}"))
}

/// Height of the converted picture (see `build_clip_args`: never above `cap`, at most 1080).
fn output_height(info: &VideoInfo, cap: u32) -> u32 {
    if info.height == 0 {
        cap
    } else {
        info.height.min(cap)
    }
}

struct TickerStart<'a> {
    item: &'a QueueItem,
    settings: &'a ChannelSettings,
    info: &'a VideoInfo,
    duration_s: Option<f64>,
    start_at_s: f64,
    out_dir: &'a Path,
    /// The height cap of the converted picture (the ticker is sized to it).
    max_height: u32,
}

/// Writes the ticker's files into the clip folder and builds its filters; `None` (logged): the
/// clip starts without the ticker (no font, files cannot be written).
fn prepare_ticker(
    d: &ClipFactoryDeps,
    rotation: &Arc<AtomicUsize>,
    s: &TickerStart<'_>,
) -> Option<PreparedTicker> {
    let log = |msg: Msg| {
        if let Some(log) = &d.log {
            log(msg);
        }
    };
    let ticker = &s.settings.ticker;
    let mut source = ContentSource {
        db: Arc::clone(&d.db),
        channel_id: d.channel_id,
        item_id: s.item.id,
        public_url: d.public_url.clone(),
        japanese_font: true,
    };
    let content = match source.read() {
        Ok(content) => content,
        Err(e) => {
            log(Msg::new("log.ticker_text_failed").arg("error", e));
            return None;
        }
    };
    let candidates = |content: &TickerContent| -> Vec<String> {
        let now = crate::pipeline::ticker::NowNext {
            title: s.item.title.clone(),
            requester: crate::pipeline::ticker::Requester::of(s.item),
            next_title: content.next_title.clone(),
            address: content.address.clone(),
        };
        let count = match ticker.mode {
            TickerMode::Interval => ticker.messages.len().max(1),
            TickerMode::Continuous => 1,
        };
        (0..count)
            .map(|i| compose_text(content.lang, &now, ticker, i))
            .collect()
    };
    let japanese_dir = system_fonts_dir();
    let mut texts = candidates(&content);
    let mut font = font_for(content.lang, &texts.join(" "), &d.font_file, &japanese_dir);
    if matches!(font, FontChoice::JapaneseMissing(_)) && content.lang == Lang::Ja {
        // Japanese without a Japanese font: the texts in English (like the slates).
        let english = TickerContent {
            lang: Lang::En,
            ..content.clone()
        };
        texts = candidates(&english);
        font = font_for(Lang::En, &texts.join(" "), &d.font_file, &japanese_dir);
    }
    source.japanese_font = font.has_japanese();
    if !font.file().is_file() {
        log(Msg::new("log.ticker_font_missing")
            .arg("path", font.file().display())
            .arg("id", s.item.id)
            .arg("title", &s.item.title));
        return None;
    }
    let font_name = match place_ticker_font(font.file(), &d.clips_dir) {
        Ok(name) => name,
        Err(e) => {
            log(Msg::new("log.ticker_text_failed").arg("error", e));
            return None;
        }
    };
    // What the running ticker reads from now on (Japanese without its font: English).
    let content = TickerContent {
        lang: match content.lang {
            Lang::Ja if !source.japanese_font => Lang::En,
            lang => lang,
        },
        ..content
    };
    let height = output_height(s.info, s.max_height);
    let k = f64::from(height) / f64::from(MAX_HEIGHT);
    let qr_size = if ticker.qr != TickerQr::Off && !content.address.is_empty() {
        let written = qr_image(&content.address, (QR_PX * k).round() as u32)
            .map_err(|e| e.message())
            .and_then(|(png, size)| {
                std::fs::create_dir_all(s.out_dir)
                    .and_then(|()| std::fs::write(s.out_dir.join(QR_FILE), png))
                    .map(|()| size)
                    .map_err(Msg::text)
            });
        match written {
            Ok(size) => Some(size),
            Err(e) => {
                log(Msg::new("log.ticker_text_failed").arg_msg("error", e));
                None
            }
        }
    } else {
        None
    };
    let budget = window_budget_px(ticker, &texts);
    let schedule = Schedule {
        mode: ticker.mode,
        interval_s: f64::from(ticker.interval_s),
        prepare_after_s: prepare_after_s(ticker, budget),
    };
    let mut writer = TickerWriter::new(
        s.out_dir.to_path_buf(),
        s.item,
        schedule,
        (ticker.mode == TickerMode::Interval).then_some(budget),
        Arc::clone(rotation),
        source.japanese_font,
    );
    if let Err(e) =
        std::fs::create_dir_all(s.out_dir).and_then(|()| writer.update(None, &content).map(drop))
    {
        log(Msg::new("log.ticker_text_failed").arg("error", e));
        return None;
    }
    let overlay = overlay_filter(
        ticker,
        &OverlayContext {
            duration_s: s.duration_s,
            start_at_s: s.start_at_s,
            text_file: TEXT_FILE,
            font: &font_name,
            qr: qr_size.map(|size_px| QrOverlay {
                png: QR_FILE,
                size_px,
                caption_file: CAPTION_FILE,
            }),
            frame_height: height,
            text_budget_px: budget,
        },
    );
    let code = if qr_size.is_some() {
        content.address.clone()
    } else {
        String::new()
    };
    Some(PreparedTicker {
        overlay,
        code,
        writer,
        source,
    })
}

/// Keeps the ticker's texts up to date while the clip runs and watches the conversion speed
/// (`watch_speed`: not for a live stream, which never runs faster than real time).
async fn run_ticker(
    mut writer: TickerWriter,
    source: ContentSource,
    seg: Arc<ClipSegmenter>,
    slow: Arc<AtomicBool>,
    watch_speed: bool,
    log: Option<SharedLogFn>,
) {
    let log = |msg: Msg| {
        if let Some(log) = &log {
            log(msg);
        }
    };
    let started = tokio::time::Instant::now();
    let mut watch = SlowWatch::default();
    let mut reported = false;
    while seg.state() == SegmenterState::Running {
        tokio::time::sleep(TICKER_REFRESH).await;
        if let Ok(content) = source.read() {
            let t = seg.out_time_s();
            // Replacing the file may wait for ffmpeg reading it: not on a runtime thread.
            let Ok((back, result)) = tokio::task::spawn_blocking(move || {
                let result = writer.update(t, &content);
                (writer, result)
            })
            .await
            else {
                break;
            };
            writer = back;
            if let Err(e) = result
                && !reported
            {
                reported = true;
                log(Msg::new("log.ticker_text_failed").arg("error", e));
            }
        }
        if !watch_speed {
            continue;
        }
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // The channel logs it for the film on air (not for one being prepared).
        if let Some(slow_now) = watch.observe(ms, seg.speed()) {
            slow.store(slow_now, Ordering::Relaxed);
        }
    }
    slow.store(false, Ordering::Relaxed);
}

/// Log entry written when an audio-only clip starts, with its picture.
pub fn audio_start_line(item: &QueueItem, picture: Picture, start_at_s: f64) -> Msg {
    let resume = if start_at_s > 0.0 {
        Msg::new("log.clip_resume").arg("seconds", (start_at_s + 0.5).floor() as i64)
    } else {
        Msg::text("")
    };
    Msg::new("log.clip_audio")
        .arg("id", item.id)
        .arg("title", &item.title)
        .arg("picture", picture.as_str())
        .arg_msg("resume", resume)
}

/// What the picture of an audio-only clip is made of.
struct AudioStart<'a> {
    item: &'a QueueItem,
    tags: &'a AudioTags,
    stream: &'a ResolvedStream,
    look: AudioLook,
    /// The height of the converted picture.
    height: u32,
    out_dir: &'a Path,
    /// A viewer's link: the thumbnail address is checked like the media's.
    viewer: bool,
    /// The slate language (of the "Up next" line).
    lang: Lang,
}

/// The picture of an audio-only clip: the title and artist from the tags (else the queue's
/// title and the site's artist), the cover from the file or the site's thumbnail. What goes
/// wrong is logged; the picture is then simpler, the clip still starts.
async fn prepare_audio_visual(d: &ClipFactoryDeps, a: &AudioStart<'_>) -> PreparedVisual {
    let one_line = |s: &str| s.replace(['\r', '\n'], " ").trim().to_string();
    let title = if a.tags.title.is_empty() {
        one_line(&a.item.title)
    } else {
        a.tags.title.clone()
    };
    let artist = if a.tags.artist.is_empty() {
        a.stream.artist.as_deref().map(one_line).unwrap_or_default()
    } else {
        a.tags.artist.clone()
    };
    let cover = match (a.tags.cover_stream, &a.stream.thumbnail) {
        (Some(stream), _) => a.stream.inputs.first().map(|input| CoverSource::Embedded {
            input: input.clone(),
            stream,
        }),
        (None, Some(thumbnail)) if wants_cover(a.look) => {
            let url = if a.viewer {
                check_media_url(thumbnail, d.host_resolver.as_ref())
                    .await
                    .ok()
            } else {
                Some(thumbnail.clone())
            };
            // No headers: the media's may carry a site's cookies.
            url.map(|url| {
                CoverSource::Thumbnail(StreamInput {
                    url,
                    headers: Vec::new(),
                    proxy: if a.viewer {
                        d.viewer_proxy.clone()
                    } else {
                        None
                    },
                })
            })
        }
        _ => None,
    };
    let next = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        next_title(&conn, d.channel_id, a.item.id).ok().flatten()
    };
    let label = crate::i18n::t(a.lang, "visual.up_next", &[("title", "")]);
    let font = font_for(
        a.lang,
        &format!("{title} {artist} {label} {}", next.as_deref().unwrap_or("")),
        &d.font_file,
        &system_fonts_dir(),
    );
    // Japanese without a Japanese font: the line in English (like the slates).
    let lang = match a.lang {
        Lang::Ja if !font.has_japanese() => Lang::En,
        lang => lang,
    };
    let font_name = font
        .file()
        .is_file()
        .then(|| place_ticker_font(font.file(), &d.clips_dir).ok())
        .flatten();
    let visual = prepare_visual(VisualJob {
        ffmpeg: &d.ffmpeg_path,
        out_dir: a.out_dir,
        look: a.look,
        height: a.height,
        title: &title,
        artist: &artist,
        font: font_name.as_deref(),
        cover,
        lang,
        next_title: next.as_deref(),
    })
    .await;
    if let Some(log) = &d.log {
        for (key, error) in &visual.problems {
            log(Msg::new(key)
                .arg("id", a.item.id)
                .arg("title", &a.item.title)
                .arg_msg("error", error.clone()));
        }
    }
    visual
}

async fn start_clip(
    factory: RealClipFactory,
    item: QueueItem,
    start_at_s: f64,
    attempt: u32,
    ahead: bool,
) -> Result<Box<dyn ClipHandle>, Msg> {
    if is_capture_source(&item.source_url) {
        return start_capture(factory, item, attempt).await;
    }
    // A retry resolves anew (the address resolved ahead may be what failed).
    let prepared = if attempt == 0 {
        factory.take_prepared(&item)
    } else {
        None
    };
    let RealClipFactory {
        deps: d,
        counter,
        rotation,
        prober,
        downloads,
        prepared: _,
        capture: _,
        loading,
        addon_subtitles,
    } = factory;
    loading.set(item.id, LoadStage::Resolving);
    // A viewer's link is looked up again now (yt-dlp fetches it anew): its name may have started
    // to point into the owner's network since the request. The owner's films are not limited.
    let (source, viewer) = checked_source(&d, &item).await?;
    let (stream, info, download) = match (downloads.reuse(item.id), prepared) {
        // A resume or a seek of a film downloaded for an earlier clip of the item.
        (Some(film), _) => probe_download(&d, prober.as_ref(), film, item.duration_s).await?,
        // Resolved ahead of its turn: the media addresses of a viewer's film are checked
        // again now, as a fresh resolution would be.
        (None, Some((stream, info, lease))) => (
            checked_inputs(&d, viewer, &source, stream).await?,
            info,
            lease,
        ),
        (None, None) => {
            resolve_and_probe(
                &d,
                &downloads,
                prober.as_ref(),
                &item,
                &source,
                viewer,
                Some(&loading),
            )
            .await?
        }
    };
    loading.set(item.id, LoadStage::Preparing);
    let settings = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        SettingsRepo::new(&conn)
            .get(d.channel_id)
            .map_err(Msg::text)?
    };
    let live = item.is_live || stream.is_live;
    let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
    // ffmpeg runs in this folder when it draws the ticker, so it must not be relative.
    let out_dir = d.clips_dir.join(format!("{}-{attempt}-{n}", item.id));
    let out_dir = std::path::absolute(&out_dir).unwrap_or(out_dir);
    let start_at_s = if live { 0.0 } else { start_at_s };
    let duration_s = info.duration_s.or(stream.duration_s);
    let encoder = d.encoder.get();
    let light = light_profile(encoder);
    // Settings → Advanced, maximum output resolution (automatic: 1080; 720 for a converted
    // picture in the light profile).
    let (convert_cap, copy_cap) = height_caps(settings.advanced.max_height, light);
    // An audio-only source airs with a picture made from its sound (spec 2026-11-08).
    let visual = match &info.audio {
        Some(tags) if stream.inputs.len() == 1 => Some(
            prepare_audio_visual(
                &d,
                &AudioStart {
                    item: &item,
                    tags,
                    stream: &stream,
                    look: settings.audio.audio_visual,
                    height: convert_cap,
                    out_dir: &out_dir,
                    viewer,
                    lang: settings.slate_language,
                },
            )
            .await,
        ),
        _ => None,
    };
    let ticker = if settings.ticker.enabled {
        prepare_ticker(
            &d,
            &rotation,
            &TickerStart {
                item: &item,
                settings: &settings,
                info: &info,
                // The progress line ends at the out point.
                duration_s: progress_duration(live, item.end_s(duration_s.or(item.duration_s))),
                start_at_s,
                out_dir: &out_dir,
                max_height: convert_cap,
            },
        )
    } else {
        None
    };
    // Settings → Advanced: subtitles (fetched now, cached per film), fades, peak, loudness.
    let adv = &settings.advanced;
    // The subtitle addons are asked once per film (when it was not prepared ahead).
    if !live {
        list_addon_subtitles(addon_subtitles.as_deref(), &d, &item, &stream.inputs).await;
    }
    // The film's own audio track and subtitles (the owner's choice, else the preferred
    // languages, among them the subtitle addons'); its streams are kept for the panel.
    let choice = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = crate::db::tracks::save_streams(&conn, item.id, &info.tracks);
        crate::db::tracks::item_tracks(&conn, item.id).unwrap_or_default()
    };
    let plan = track_plan(&info, &choice, adv, stream.inputs.len() == 1, live);
    // The film's own text subtitles are read live by a sidecar from the clip's position (never
    // the whole source first); picture subtitles are laid over by ffmpeg itself.
    let (subs, image_subtitle, live_text) = match plan.subtitle.filter(|_| visual.is_none()) {
        Some((index, SubtitleKind::Text)) => (
            None,
            None,
            stream.inputs.first().and_then(|input| {
                prepare_live_text(
                    &d,
                    &LiveTextStart {
                        item: &item,
                        info: &info,
                        index,
                        input,
                        start_at_s,
                        offset_s: plan.offset_s,
                        out_dir: &out_dir,
                        frame_height: info.height.min(convert_cap),
                        ticker: ticker.is_some(),
                    },
                )
            }),
        ),
        Some((index, SubtitleKind::Image)) => (None, Some(index), None),
        // A subtitle addon's file (downloaded once per film), burned in like yt-dlp's.
        None if visual.is_none() && plan.addon.is_some() => (
            match &plan.addon {
                Some(sub) => {
                    place_addon_subtitles(addon_subtitles.as_deref(), &d, &item, sub, &out_dir)
                        .await
                }
                None => None,
            },
            None,
            None,
        ),
        // A site's film: yt-dlp's subtitles in the first preferred language.
        None if adv.subtitles_enabled && !live && !plan.subtitles_off => (
            fetch_subtitles(&d, &item, &ytdlp_subtitle_language(adv), &out_dir).await,
            None,
            None,
        ),
        None => (None, None, None),
    };
    let burns_subtitles = subs.is_some() || image_subtitle.is_some() || live_text.is_some();
    let clip_len_s = item
        .end_s(duration_s.or(item.duration_s))
        .filter(|_| !live)
        .map(|end| end - start_at_s);
    let extras = ClipExtras {
        max_height: Some(convert_cap),
        light,
        audio_visual: visual.as_ref().map(|v| v.graph.clone()),
        // A retry tonemaps HDR on the processor (the card's decoder may be what failed).
        cpu_hdr: attempt > 0,
        audio_stream: plan.audio_stream,
        image_subtitle,
        text_overlay: live_text.as_ref().map(|l| l.overlay.clone()),
        // The subtitles' clock: the film second the clip starts at, less the sync offset.
        ..clip_extras(adv, clip_len_s, subs.clone(), start_at_s - plan.offset_s)
    };
    // Fades are drawn on a converted picture, so they force the conversion like the ticker.
    let plain_mode = capped_mode(
        decide_video_mode(&info, settings.force_transcode || adv.transitions_enabled),
        &info,
        copy_cap,
    );
    let mode = if ticker.is_some() {
        clip_video_mode(&info, &settings)
    } else {
        subtitled_mode(plain_mode, &info, burns_subtitles)
    };
    let mode = capped_mode(mode, &info, copy_cap);
    // Without the ticker and the subtitles (the fallback when ffmpeg cannot draw them).
    // The plain restart runs in another folder: an audio picture there uses no file.
    let plain_extras = ClipExtras {
        subtitles: None,
        text_overlay: None,
        image_subtitle: None,
        audio_visual: visual.as_ref().map(|v| v.plain_graph.clone()),
        ..extras.clone()
    };
    if let Some(log) = &d.log {
        log(match &visual {
            Some(v) => audio_start_line(&item, v.picture, start_at_s),
            None => clip_start_line(&item, mode, &info, start_at_s),
        });
    }
    let options = ClipArgsOptions {
        inputs: stream.inputs,
        input_format: None,
        mode,
        info: info.clone(),
        encoder,
        segment_seconds: d.segment_seconds,
        out_dir: out_dir.clone(),
        start_at_s,
        readrate: if live_text.is_some() {
            live_text_readrate(clip_readrate(live, ticker.is_some(), ahead))
        } else {
            clip_readrate(live, ticker.is_some(), ahead)
        },
        overlay: None,
        duration_limit_s: out_point_limit(&item, live, start_at_s),
    };
    let (seg, ticker, fallback) = match ticker {
        Some(prepared) => {
            let plain_dir = PathBuf::from(format!("{}-plain", out_dir.display()));
            let fallback = PlainRestart {
                args: build_clip_args_ext(
                    &ClipArgsOptions {
                        mode: plain_mode,
                        out_dir: plain_dir.clone(),
                        readrate: clip_readrate(live, false, ahead),
                        ..options.clone()
                    },
                    &plain_extras,
                ),
                out_dir: plain_dir,
                mode: plain_mode,
                encoder,
            };
            let args = build_clip_args_ext(
                &ClipArgsOptions {
                    overlay: Some(prepared.overlay),
                    ..options
                },
                &extras,
            );
            let seg = Arc::new(ClipSegmenter::start(
                &d.ffmpeg_path,
                args,
                out_dir.clone(),
                Some(out_dir.clone()),
            ));
            let slow = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(run_ticker(
                prepared.writer,
                prepared.source,
                Arc::clone(&seg),
                Arc::clone(&slow),
                !live,
                d.log.clone(),
            ));
            let run = TickerRun {
                task: task.abort_handle(),
                slow,
                code: prepared.code,
            };
            (seg, Some(run), Some(fallback))
        }
        None => {
            // Burned-in subtitles are read from ffmpeg's working folder (the clip folder),
            // with a plain restart should ffmpeg fail to draw them.
            let fallback = burns_subtitles.then(|| {
                let plain_dir = PathBuf::from(format!("{}-plain", out_dir.display()));
                PlainRestart {
                    args: build_clip_args_ext(
                        &ClipArgsOptions {
                            mode: plain_mode,
                            out_dir: plain_dir.clone(),
                            ..options.clone()
                        },
                        &plain_extras,
                    ),
                    out_dir: plain_dir,
                    mode: plain_mode,
                    encoder,
                }
            });
            let args = build_clip_args_ext(&options, &extras);
            // The audio picture too ([`STILL_FILE`] and its texts).
            let cwd = (subs.is_some() || visual.is_some() || live_text.is_some())
                .then(|| out_dir.clone());
            let seg = ClipSegmenter::start(&d.ffmpeg_path, args, out_dir.clone(), cwd);
            (Arc::new(seg), None, fallback)
        }
    };
    // The audio picture's "Up next" line follows the queue while the clip runs (it ends with
    // the clip's ffmpeg).
    if let Some(slot) = visual.as_ref().and_then(|v| v.next.clone()) {
        tokio::spawn(run_audio_next(
            slot,
            Arc::clone(&d.db),
            d.channel_id,
            item.id,
            out_dir.clone(),
            Arc::clone(&seg),
            None,
        ));
    }
    // The cue of the clip's time is written for ffmpeg while it runs (the sidecar ends with
    // the clip; a seek is a new clip with its own sidecar from the new position).
    let live_subtitles = live_text.map(|live| {
        live_subs::start(LiveSubsJob {
            ffmpeg: d.ffmpeg_path.clone(),
            sidecar: live.sidecar,
            dir: out_dir.clone(),
            layout: live.layout,
            seg: Arc::clone(&seg),
            title: item.title.clone(),
            lead_s: live_subs::filter_lead_s(encoder),
            scripts: live.scripts,
            log: d.log.clone(),
        })
    });
    Ok(Box::new(RealClipHandle {
        seg,
        out_dir,
        ffmpeg_path: d.ffmpeg_path.clone(),
        duration_s,
        copies_video: mode == VideoMode::Copy,
        probe: ProbeSummary {
            codec: info.codec.clone(),
            height: info.height,
            fps: info.fps,
            pix_fmt: info.pix_fmt.clone(),
            has_audio: info.has_audio,
            duration_s: info.duration_s,
        },
        mode: stream_mode(mode),
        encoder: (mode == VideoMode::Transcode).then_some(encoder),
        ticker,
        fallback,
        produced: false,
        item_id: item.id,
        title: item.title.clone(),
        log: d.log.clone(),
        disposed: false,
        live_subtitles,
        _download: download,
    }))
}

/// The countdown's timer as drawtext's text: `m:ss`, or `h:mm:ss` for an hour or more, of the
/// seconds left (`total_s` minus the frame time, rounded up).
pub fn countdown_timer_text(total_s: f64) -> String {
    let left = format!("ceil({total_s:.3}-t)");
    if total_s >= 3600.0 {
        format!(
            "%{{eif:trunc({left}/3600):d}}:%{{eif:mod(trunc({left}/60),60):d:2}}:%{{eif:mod({left},60):d:2}}"
        )
    } else {
        format!("%{{eif:trunc({left}/60):d}}:%{{eif:mod({left},60):d:2}}")
    }
}

/// lavfi graph of the countdown: the slate's background, "Starting in", the timer and the
/// film's title (read from files in ffmpeg's folder; the title without `%` expansion), and
/// silence of the same length (one input, so the real-time pace holds for both).
pub fn countdown_graph(font: Option<&str>, total_s: f64) -> String {
    countdown_graph_on(Backdrop::Plain, font, total_s)
}

/// Like [`countdown_graph`], drawn on `backdrop` (the texts get a shadow over a picture).
pub fn countdown_graph_on(backdrop: Backdrop<'_>, font: Option<&str>, total_s: f64) -> String {
    let mut chain = vec![backdrop_source(backdrop, &format!("{total_s:.3}"))];
    if let Some(font) = font {
        let shadow = text_shadow(backdrop);
        let common = format!("fontfile={font}{shadow}:x=(w-text_w)/2");
        chain.push(format!(
            "drawtext={common}:fontcolor=0xb8bcc8:textfile=title.txt:expansion=none:fontsize=64:y=(h/2)-260"
        ));
        chain.push(format!(
            "drawtext={common}:fontcolor=white:textfile=timer.txt:fontsize=220:y=(h/2)-150"
        ));
        chain.push(format!(
            "drawtext={common}:fontcolor=0xb8bcc8:textfile=film.txt:expansion=none:fontsize=48:y=(h/2)+150"
        ));
    }
    format!(
        "{}[out0];anullsrc=channel_layout=stereo:sample_rate=48000,atrim=end={total_s:.3}[out1]",
        chain.join(",")
    )
}

/// The countdown before `item`: ffmpeg draws it at real time from a lavfi graph.
async fn start_countdown(
    factory: RealClipFactory,
    item: QueueItem,
    total_s: f64,
    backdrop: crate::pipeline::slate_look::CountdownBackdrop,
) -> Result<Box<dyn ClipHandle>, Msg> {
    let d = factory.deps;
    let settings = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        SettingsRepo::new(&conn)
            .get(d.channel_id)
            .map_err(Msg::text)?
    };
    let lang = settings.slate_language;
    // Drawn on the processor: the light profile on a low-power computer.
    let light = light_profile(VideoEncoder::Libx264);
    let (convert_cap, _) = height_caps(settings.advanced.max_height, light);
    let n = factory.counter.fetch_add(1, Ordering::SeqCst) + 1;
    let out_dir = d.clips_dir.join(format!("countdown-{}-{n}", item.id));
    let out_dir = std::path::absolute(&out_dir).unwrap_or(out_dir);
    std::fs::create_dir_all(&out_dir).map_err(Msg::text)?;
    // The last frame of the film that just ended, the owner's background or the plain one.
    let backdrop = backdrop.prepare(&d.ffmpeg_path, &out_dir).await;
    let title = crate::i18n::t(lang, "slates.countdown_title", &[]);
    let film = item.title.replace(['\r', '\n'], " ");
    let font = font_for(
        lang,
        &format!("{title} {film}"),
        &d.font_file,
        &system_fonts_dir(),
    );
    let font_name = if font.file().is_file() {
        let name = place_ticker_font(font.file(), &d.clips_dir).map_err(Msg::text)?;
        for (file, text) in [
            ("title.txt", title),
            ("timer.txt", countdown_timer_text(total_s)),
            ("film.txt", film),
        ] {
            std::fs::write(out_dir.join(file), text).map_err(Msg::text)?;
        }
        Some(name)
    } else {
        None
    };
    let extras = ClipExtras {
        max_height: Some(convert_cap),
        light,
        ..ClipExtras::default()
    };
    let args = build_clip_args_ext(
        &ClipArgsOptions {
            inputs: vec![StreamInput {
                url: countdown_graph_on(backdrop, font_name.as_deref(), total_s),
                headers: Vec::new(),
                proxy: None,
            }],
            input_format: Some("lavfi".into()),
            mode: VideoMode::Transcode,
            info: VideoInfo {
                codec: "rawvideo".into(),
                height: 1080,
                pix_fmt: "yuv420p".into(),
                fps: 30.0,
                has_audio: true,
                duration_s: Some(total_s),
                ..VideoInfo::default()
            },
            encoder: VideoEncoder::Libx264,
            segment_seconds: d.segment_seconds,
            out_dir: out_dir.clone(),
            start_at_s: 0.0,
            readrate: Some(ReadRate::new(TICKER_READRATE)),
            overlay: None,
            duration_limit_s: None,
        },
        &extras,
    );
    let seg = ClipSegmenter::start(&d.ffmpeg_path, args, out_dir.clone(), Some(out_dir.clone()));
    Ok(Box::new(RealClipHandle {
        seg: Arc::new(seg),
        out_dir,
        ffmpeg_path: d.ffmpeg_path.clone(),
        duration_s: Some(total_s),
        copies_video: false,
        probe: ProbeSummary::default(),
        mode: StreamMode::Transcode,
        encoder: Some(VideoEncoder::Libx264),
        ticker: None,
        fallback: None,
        produced: false,
        item_id: item.id,
        title: item.title.clone(),
        log: d.log.clone(),
        disposed: false,
        live_subtitles: None,
        _download: None,
    }))
}

/// How long an OBS stream's start waits for its metadata (its height and frame rate).
const OBS_META_WAIT: Duration = Duration::from_secs(3);

/// The OBS stream: its first FLV tags are read until the metadata (and the first video tag),
/// then ffmpeg converts the whole stream from stdin like a live stream (always converted: a
/// key frame every segment, constant frame rate, AAC 48 kHz stereo; the info ticker as for a
/// live stream).
async fn start_obs(
    factory: RealClipFactory,
    item: QueueItem,
    mut input: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> Result<Box<dyn ClipHandle>, Msg> {
    let d = factory.deps;
    let mut head = Vec::new();
    let mut meta = None;
    let deadline = tokio::time::Instant::now() + OBS_META_WAIT;
    while head.len() < 64 {
        match tokio::time::timeout_at(deadline, input.recv()).await {
            Ok(Some(piece)) => {
                let video = piece.first() == Some(&9);
                meta = meta.or_else(|| crate::obs::stream_meta(&piece));
                head.push(piece);
                if video {
                    break;
                }
            }
            Ok(None) => return Err(Msg::new("log.obs_ended_early")),
            Err(_) => break,
        }
    }
    let meta = meta.unwrap_or(crate::obs::StreamMeta {
        has_audio: true,
        ..Default::default()
    });
    let settings = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        SettingsRepo::new(&conn)
            .get(d.channel_id)
            .map_err(Msg::text)?
    };
    let n = factory.counter.fetch_add(1, Ordering::SeqCst) + 1;
    let out_dir = d.clips_dir.join(format!("obs-{n}"));
    let out_dir = std::path::absolute(&out_dir).unwrap_or(out_dir);
    let info = VideoInfo {
        codec: "flv".into(),
        height: meta.height.unwrap_or(0),
        pix_fmt: "yuv420p".into(),
        fps: meta.fps.unwrap_or(0.0),
        // A live input's timestamps jitter: always made constant.
        vfr: true,
        has_audio: meta.has_audio,
        duration_s: None,
        ..VideoInfo::default()
    };
    let encoder = d.encoder.get();
    let light = light_profile(encoder);
    let (convert_cap, _) = height_caps(settings.advanced.max_height, light);
    let ticker = if settings.ticker.enabled {
        prepare_ticker(
            &d,
            &factory.rotation,
            &TickerStart {
                item: &item,
                settings: &settings,
                info: &info,
                duration_s: None,
                start_at_s: 0.0,
                out_dir: &out_dir,
                max_height: convert_cap,
            },
        )
    } else {
        None
    };
    if let Some(log) = &d.log {
        log(clip_start_line(&item, VideoMode::Transcode, &info, 0.0));
    }
    let extras = ClipExtras {
        max_height: Some(convert_cap),
        light,
        ..ClipExtras::default()
    };
    let args = build_clip_args_ext(
        &ClipArgsOptions {
            inputs: vec![StreamInput {
                url: "pipe:0".into(),
                headers: Vec::new(),
                proxy: None,
            }],
            input_format: Some("flv".into()),
            mode: VideoMode::Transcode,
            info: info.clone(),
            encoder,
            segment_seconds: d.segment_seconds,
            out_dir: out_dir.clone(),
            start_at_s: 0.0,
            readrate: None,
            overlay: ticker.as_ref().map(|t| t.overlay.clone()),
            duration_limit_s: None,
        },
        &extras,
    );
    std::fs::create_dir_all(&out_dir).map_err(Msg::text)?;
    let seg = Arc::new(ClipSegmenter::start_fed(
        &d.ffmpeg_path,
        args,
        out_dir.clone(),
        Some(out_dir.clone()),
        head,
        input,
    ));
    let ticker = ticker.map(|prepared| {
        let slow = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run_ticker(
            prepared.writer,
            prepared.source,
            Arc::clone(&seg),
            Arc::clone(&slow),
            false,
            d.log.clone(),
        ));
        TickerRun {
            task: task.abort_handle(),
            slow,
            code: prepared.code,
        }
    });
    Ok(Box::new(RealClipHandle {
        seg,
        out_dir,
        ffmpeg_path: d.ffmpeg_path.clone(),
        duration_s: None,
        copies_video: false,
        probe: ProbeSummary {
            codec: info.codec.clone(),
            height: info.height,
            fps: info.fps,
            pix_fmt: info.pix_fmt.clone(),
            has_audio: info.has_audio,
            duration_s: None,
        },
        mode: StreamMode::Transcode,
        encoder: Some(encoder),
        ticker,
        fallback: None,
        produced: false,
        item_id: item.id,
        title: item.title.clone(),
        log: d.log.clone(),
        disposed: false,
        live_subtitles: None,
        _download: None,
    }))
}

/// How often a running capture looks whether the owner stopped it.
const CAPTURE_STOP_CHECK: Duration = Duration::from_millis(250);

/// The ffmpeg arguments of a capture: always converted like a live stream (a key frame every
/// segment, constant frame rate, AAC 48 kHz stereo), the picture fitted into its `height`-high
/// 16:9 box first; `overlay`: the info ticker.
#[allow(clippy::too_many_arguments)]
pub fn capture_clip_args(
    c: CaptureInputs,
    fps: u32,
    height: u32,
    encoder: VideoEncoder,
    light: bool,
    segment_seconds: u32,
    out_dir: PathBuf,
    overlay: Option<String>,
) -> Vec<OsString> {
    let info = VideoInfo {
        codec: "capture".into(),
        height,
        pix_fmt: "yuv420p".into(),
        fps: f64::from(fps),
        // A live input's timestamps jitter: always made constant.
        vfr: true,
        has_audio: c.has_audio,
        duration_s: None,
        ..VideoInfo::default()
    };
    build_clip_args_ext(
        &ClipArgsOptions {
            inputs: c.inputs,
            input_format: None,
            mode: VideoMode::Transcode,
            info,
            encoder,
            segment_seconds,
            out_dir,
            start_at_s: 0.0,
            readrate: None,
            overlay,
            duration_limit_s: None,
        },
        &ClipExtras {
            max_height: Some(height),
            light,
            input_args: c.input_args,
            pre_filter: Some(fit_filter(height)),
            ..ClipExtras::default()
        },
    )
}

/// The owner's live capture (`capture:<token>`): only the queue item it was made for, added by
/// the owner, finds its description; anything else (a copy from the history, a restart of the
/// program, a stopped capture) fails with `capture_ended`. Converted like a live stream, with the
/// info ticker as for one; never logged with a window title or a device name.
async fn start_capture(
    factory: RealClipFactory,
    item: QueueItem,
    attempt: u32,
) -> Result<Box<dyn ClipHandle>, Msg> {
    let ended = || Msg::error("capture_ended");
    let registry = factory.capture.clone().ok_or_else(ended)?;
    let token = token_of(&item.source_url).ok_or_else(ended)?.to_string();
    if item.added_by != AddedBy::Admin {
        return Err(ended());
    }
    let spec = registry.lookup(&token, item.id).ok_or_else(ended)?;
    let d = factory.deps;
    let settings = {
        let conn = d.db.lock().unwrap_or_else(PoisonError::into_inner);
        SettingsRepo::new(&conn)
            .get(d.channel_id)
            .map_err(Msg::text)?
    };
    let n = factory.counter.fetch_add(1, Ordering::SeqCst) + 1;
    let out_dir = d
        .clips_dir
        .join(format!("capture-{}-{attempt}-{n}", item.id));
    let out_dir = std::path::absolute(&out_dir).unwrap_or(out_dir);
    let encoder = d.encoder.get();
    let light = light_profile(encoder);
    let (convert_cap, _) = height_caps(settings.advanced.max_height, light);
    let height = spec.height.min(convert_cap);
    let inputs = capture_inputs(&spec, Platform::current(), &x_display());
    let info = VideoInfo {
        codec: "capture".into(),
        height,
        pix_fmt: "yuv420p".into(),
        fps: f64::from(spec.fps),
        vfr: true,
        has_audio: inputs.has_audio,
        duration_s: None,
        ..VideoInfo::default()
    };
    std::fs::create_dir_all(&out_dir).map_err(Msg::text)?;
    let ticker = if settings.ticker.enabled {
        prepare_ticker(
            &d,
            &factory.rotation,
            &TickerStart {
                item: &item,
                settings: &settings,
                info: &info,
                duration_s: None,
                start_at_s: 0.0,
                out_dir: &out_dir,
                max_height: height,
            },
        )
    } else {
        None
    };
    if let Some(log) = &d.log {
        log(Msg::new("log.capture_start")
            .arg("id", item.id)
            .arg_msg("kind", Msg::new(spec.video.kind_key()))
            .arg("fps", spec.fps)
            .arg("height", height));
    }
    let args = capture_clip_args(
        inputs,
        spec.fps,
        height,
        encoder,
        light,
        d.segment_seconds,
        out_dir.clone(),
        ticker.as_ref().map(|t| t.overlay.clone()),
    );
    let seg = Arc::new(ClipSegmenter::start(
        &d.ffmpeg_path,
        args,
        out_dir.clone(),
        Some(out_dir.clone()),
    ));
    // Running until ffmpeg exits; stopped by the owner: killed at once (not only when the
    // channel next looks at the clip, e.g. one started ahead of its turn).
    {
        let seg = Arc::clone(&seg);
        let registry = Arc::clone(&registry);
        let token = token.clone();
        let run = registry.start_run(item.id);
        tokio::spawn(async move {
            let _run = run;
            loop {
                tokio::select! {
                    _ = seg.wait() => break,
                    () = tokio::time::sleep(CAPTURE_STOP_CHECK) => {
                        if !registry.is_active(&token) {
                            seg.kill();
                        }
                    }
                }
            }
        });
    }
    let ticker = ticker.map(|prepared| {
        let slow = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run_ticker(
            prepared.writer,
            prepared.source,
            Arc::clone(&seg),
            Arc::clone(&slow),
            false,
            d.log.clone(),
        ));
        TickerRun {
            task: task.abort_handle(),
            slow,
            code: prepared.code,
        }
    });
    let inner = RealClipHandle {
        seg,
        out_dir,
        ffmpeg_path: d.ffmpeg_path.clone(),
        duration_s: None,
        copies_video: false,
        probe: ProbeSummary {
            codec: info.codec.clone(),
            height,
            fps: info.fps,
            pix_fmt: info.pix_fmt.clone(),
            has_audio: info.has_audio,
            duration_s: None,
        },
        mode: StreamMode::Transcode,
        encoder: Some(encoder),
        ticker,
        fallback: None,
        produced: false,
        item_id: item.id,
        title: item.title.clone(),
        log: d.log.clone(),
        disposed: false,
        live_subtitles: None,
        _download: None,
    };
    Ok(Box::new(CaptureClipHandle {
        inner,
        registry,
        token,
        sensitive: sensitive_texts(&spec),
    }))
}

/// A capture's clip: stopped by the owner it ends as played (what it made still airs), and its
/// errors never carry the window title or a device name.
struct CaptureClipHandle {
    inner: RealClipHandle,
    registry: Arc<CaptureRegistry>,
    token: String,
    sensitive: Vec<String>,
}

impl CaptureClipHandle {
    fn stopped(&self) -> bool {
        !self.registry.is_active(&self.token)
    }
}

impl ClipHandle for CaptureClipHandle {
    fn state(&self) -> SegmenterState {
        if self.stopped() {
            return match self.inner.state() {
                SegmenterState::Idle | SegmenterState::Running => SegmenterState::Running,
                _ => SegmenterState::Done,
            };
        }
        self.inner.state()
    }

    fn error(&self) -> Option<Msg> {
        if self.stopped() {
            return None;
        }
        self.inner.error().map(|e| {
            Msg::error("capture_failed").arg("detail", redact(&e.render(Lang::En), &self.sensitive))
        })
    }

    fn duration_s(&self) -> Option<f64> {
        None
    }

    fn poll(&mut self) -> Vec<SegmentInfo> {
        if self.stopped() {
            self.inner.kill();
        }
        self.inner.poll()
    }

    fn kill(&mut self) {
        self.inner.kill();
    }

    fn ticker_slow(&self) -> bool {
        self.inner.ticker_slow()
    }

    fn ticker_code(&self) -> Option<String> {
        self.inner.ticker_code()
    }

    fn stats(&self) -> ClipStats {
        self.inner.stats()
    }

    fn dispose(&mut self) {
        self.inner.dispose();
    }
}

impl ClipFactory for RealClipFactory {
    fn create_obs(
        &self,
        item: QueueItem,
        input: tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) -> BoxFuture<'static, Result<Box<dyn ClipHandle>, Msg>> {
        Box::pin(start_obs(self.clone(), item, input))
    }

    fn prepare(&self, item: QueueItem) -> BoxFuture<'static, Result<(), Msg>> {
        Box::pin(prepare_film(self.clone(), item))
    }

    fn create_countdown(
        &self,
        item: QueueItem,
        seconds: f64,
    ) -> BoxFuture<'static, Result<Box<dyn ClipHandle>, Msg>> {
        Box::pin(start_countdown(
            self.clone(),
            item,
            seconds,
            Default::default(),
        ))
    }

    fn create_countdown_on(
        &self,
        item: QueueItem,
        seconds: f64,
        backdrop: crate::pipeline::slate_look::CountdownBackdrop,
    ) -> BoxFuture<'static, Result<Box<dyn ClipHandle>, Msg>> {
        Box::pin(start_countdown(self.clone(), item, seconds, backdrop))
    }

    fn create(
        &self,
        item: QueueItem,
        start_at_s: f64,
        attempt: u32,
    ) -> BoxFuture<'static, Result<Box<dyn ClipHandle>, Msg>> {
        Box::pin(start_clip(self.clone(), item, start_at_s, attempt, false))
    }

    fn create_ahead(
        &self,
        item: QueueItem,
        start_at_s: f64,
    ) -> BoxFuture<'static, Result<Box<dyn ClipHandle>, Msg>> {
        Box::pin(start_clip(self.clone(), item, start_at_s, 0, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_viewers_download_airs_only_from_public_addresses() {
        let hosts = crate::rules::TableHostResolver::new(&[
            ("v16.tiktokcdn.com", &["93.184.216.34"]),
            ("nas.example", &["192.168.1.20"]),
        ]);
        let urls = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let public = urls(&["https://v16.tiktokcdn.com/a.mp4"]);
        assert_eq!(
            checked_download_sources(&hosts, true, &public).await,
            Ok(())
        );
        let lan = urls(&[
            "https://v16.tiktokcdn.com/v.mp4",
            "http://nas.example/cam.mp4",
        ]);
        let refused = checked_download_sources(&hosts, true, &lan)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Some("local_address"));
        let literal = urls(&["http://127.0.0.1:8080/x.mp4"]);
        assert!(
            checked_download_sources(&hosts, true, &literal)
                .await
                .is_err()
        );
        // yt-dlp named no address: refused too.
        assert_eq!(
            checked_download_sources(&hosts, true, &[])
                .await
                .unwrap_err()
                .code(),
            Some("download_sources_unknown")
        );
        // The owner's own items may come from the home network.
        assert_eq!(checked_download_sources(&hosts, false, &lan).await, Ok(()));
    }
    use crate::db::{AddedBy, ItemStatus, MAIN_CHANNEL_ID, NewItem, QueueRepo, open_database};
    use crate::pipeline::ffmpeg_args::build_clip_args;
    use crate::pipeline::segmenter::SegmenterState;
    use crate::resolver::{MediaMeta, ResolveError, ResolvedStream, StreamInput};
    use async_trait::async_trait;
    use std::ffi::OsString;
    use std::time::{Duration, Instant};

    fn item(id: i64, title: &str) -> QueueItem {
        QueueItem {
            id,
            channel_id: MAIN_CHANNEL_ID,
            position: 1,
            source_url: "https://youtu.be/x".into(),
            title: title.into(),
            duration_s: Some(60.0),
            is_live: false,
            status: ItemStatus::Queued,
            added_by: AddedBy::Admin,
            requester_name: None,
            requester_ip: None,
            requester_key_hash: None,
            error: None,
            created_at: 0,
            started_at: None,
            finished_at: None,
            in_s: None,
            out_s: None,
            start_at: None,
        }
    }

    fn video(codec: &str, height: u32, fps: f64, has_audio: bool) -> VideoInfo {
        VideoInfo {
            codec: codec.into(),
            height,
            pix_fmt: "yuv420p".into(),
            fps,
            has_audio,
            duration_s: Some(60.0),
            portrait: false,
            keyframe_gap_s: Some(1.0),
            ..VideoInfo::default()
        }
    }

    #[test]
    fn log_line_for_a_copied_film_from_the_start() {
        assert_eq!(
            clip_start_line(
                &item(7, "Kot"),
                VideoMode::Copy,
                &video("h264", 720, 25.0, true),
                0.0
            )
            .to_string(),
            "Video #7 \"Kot\": repackaging (h264 720p 25 fps)"
        );
    }

    #[test]
    fn log_line_for_a_transcoded_silent_film_resumed_midway() {
        assert_eq!(
            clip_start_line(
                &item(3, "Pies"),
                VideoMode::Transcode,
                &video("vp9", 1080, 29.97, false),
                12.5
            )
            .to_string(),
            "Video #3 \"Pies\": transcoding (vp9 1080p 29.97 fps, no audio), resuming from 13 s"
        );
    }

    fn bin(name: &str) -> Option<PathBuf> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
        [format!("{name}.exe"), name.to_string()]
            .iter()
            .map(|n| root.join("bin").join(n))
            .find(|p| p.exists())
    }

    /// Resolves every URL to the given local file, or fails with a fixed message.
    struct FileResolver(Option<PathBuf>);

    #[async_trait]
    impl MediaResolver for FileResolver {
        async fn fetch_meta(&self, _url: &str) -> Result<MediaMeta, ResolveError> {
            Err(ResolveError::new("nieużywane"))
        }
        async fn resolve(&self, _url: &str) -> Result<ResolvedStream, ResolveError> {
            let Some(file) = &self.0 else {
                return Err(ResolveError::new("Could not recognise the source."));
            };
            Ok(ResolvedStream {
                inputs: vec![StreamInput {
                    url: file.to_string_lossy().into_owned(),
                    headers: vec![],
                    proxy: None,
                }],
                title: "plik".into(),
                duration_s: Some(6.0),
                is_live: false,
                ..Default::default()
            })
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        clips: PathBuf,
        factory: RealClipFactory,
        item: QueueItem,
        lines: Arc<Mutex<Vec<String>>>,
        db: Arc<Mutex<Connection>>,
    }

    fn fixture(
        source: Option<PathBuf>,
        dir: tempfile::TempDir,
        ffmpeg: PathBuf,
        ffprobe: PathBuf,
    ) -> Fixture {
        fixture_with_font(source, dir, ffmpeg, ffprobe, default_font())
    }

    fn default_font() -> PathBuf {
        if cfg!(windows) {
            "C:/Windows/Fonts/arial.ttf".into()
        } else {
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".into()
        }
    }

    fn fixture_with_font(
        source: Option<PathBuf>,
        dir: tempfile::TempDir,
        ffmpeg: PathBuf,
        ffprobe: PathBuf,
        font_file: PathBuf,
    ) -> Fixture {
        let conn = open_database(Path::new(":memory:")).unwrap();
        let item = QueueRepo::new(&conn)
            .add(&NewItem {
                channel_id: MAIN_CHANNEL_ID,
                source_url: "https://youtu.be/x".into(),
                title: "Test".into(),
                duration_s: Some(6.0),
                is_live: false,
                status: ItemStatus::Queued,
                added_by: AddedBy::Admin,
                requester_name: None,
                requester_ip: None,
                requester_key_hash: None,
            })
            .unwrap();
        let clips = dir.path().join("clips");
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let db = Arc::new(Mutex::new(conn));
        let factory = create_clip_factory(ClipFactoryDeps {
            resolver: Arc::new(FileResolver(source)),
            ffmpeg_path: ffmpeg,
            ffprobe_path: ffprobe,
            encoder: crate::live::LiveValue::new(VideoEncoder::Libx264),
            segment_seconds: 4,
            clips_dir: clips.clone(),
            temp_dir: clips.join("..").join("temp"),
            db: Arc::clone(&db),
            channel_id: MAIN_CHANNEL_ID,
            log: Some(Arc::new(move |l: Msg| {
                sink.lock().unwrap().push(l.to_string())
            })),
            font_file,
            public_url: crate::live::LiveValue::new("https://kanal.example.com".to_string()),
            host_resolver: Arc::new(crate::rules::TableHostResolver::new(&[])),
            check_viewer_media: true,
            viewer_resolver: None,
            viewer_proxy: None,
        });
        Fixture {
            _dir: dir,
            clips,
            factory,
            item,
            lines,
            db,
        }
    }

    #[tokio::test]
    async fn a_resolve_error_is_returned_as_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture(None, dir, "ffmpeg".into(), "ffprobe".into());
        let err = f
            .factory
            .create(f.item.clone(), 0.0, 0)
            .await
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "Could not recognise the source.");
    }

    /// Resolves every URL to the given address(es), as yt-dlp would.
    struct UrlResolver(Vec<&'static str>);

    #[async_trait]
    impl MediaResolver for UrlResolver {
        async fn fetch_meta(&self, _url: &str) -> Result<MediaMeta, ResolveError> {
            Err(ResolveError::new("nieużywane"))
        }
        async fn resolve(&self, _url: &str) -> Result<ResolvedStream, ResolveError> {
            Ok(ResolvedStream {
                inputs: self
                    .0
                    .iter()
                    .map(|url| StreamInput {
                        url: (*url).to_string(),
                        headers: vec![],
                        proxy: None,
                    })
                    .collect(),
                title: "film".into(),
                duration_s: Some(6.0),
                is_live: false,
                ..Default::default()
            })
        }
    }

    /// A factory whose tools do not exist: it can only get as far as the checks.
    fn factory_for_media(urls: Vec<&'static str>) -> RealClipFactory {
        let hosts = crate::rules::TableHostResolver::new(&[
            ("cdn.example", &["93.184.216.34"]),
            ("evil.example", &["192.168.0.10"]),
        ]);
        create_clip_factory(ClipFactoryDeps {
            resolver: Arc::new(UrlResolver(urls)),
            ffmpeg_path: "no-such-ffmpeg".into(),
            ffprobe_path: "no-such-ffprobe".into(),
            encoder: crate::live::LiveValue::new(VideoEncoder::Libx264),
            segment_seconds: 4,
            clips_dir: std::env::temp_dir().join("vrcinema-never-made"),
            temp_dir: std::env::temp_dir().join("vrcinema-never-made"),
            db: Arc::new(Mutex::new(open_database(Path::new(":memory:")).unwrap())),
            channel_id: MAIN_CHANNEL_ID,
            log: None,
            font_file: default_font(),
            public_url: crate::live::LiveValue::new(String::new()),
            host_resolver: Arc::new(hosts),
            check_viewer_media: true,
            viewer_resolver: None,
            viewer_proxy: None,
        })
    }

    async fn start_error(factory: &RealClipFactory, added_by: AddedBy) -> Msg {
        start_error_of(
            factory,
            QueueItem {
                added_by,
                ..item(1, "Test")
            },
        )
        .await
    }

    async fn start_error_of(factory: &RealClipFactory, item: QueueItem) -> Msg {
        factory
            .create(item, 0.0, 0)
            .await
            .err()
            .expect("the start must fail")
    }

    #[tokio::test]
    async fn the_media_of_a_viewers_link_must_not_be_on_the_home_network() {
        for url in [
            "http://192.168.0.5/v.mp4",
            "https://evil.example/v.m3u8",
            "file:///C:/secret.mp4",
            // The URL standard reads the backslash as the end of the host; ffmpeg does not.
            r"http://93.184.216.34\@192.168.1.1/v.mp4",
            r"http://user\@192.168.1.1/v.mp4",
        ] {
            let factory = factory_for_media(vec![url]);
            let err = start_error(&factory, AddedBy::Public).await;
            assert!(
                matches!(
                    err.code(),
                    Some("local_address" | "bad_scheme" | "bad_address")
                ),
                "{url}: {err:?}"
            );
        }
        let err = start_error(
            &factory_for_media(vec![
                "https://cdn.example/v.mp4",
                "http://192.168.0.5/audio.m4a",
            ]),
            AddedBy::Public,
        )
        .await;
        assert_eq!(err.code(), Some("local_address"), "every input is checked");
        assert_eq!(
            err.render(Lang::Pl),
            "Linki do sieci lokalnej lub do tego komputera są niedozwolone."
        );
    }

    /// Every input of a viewer's link goes to ffmpeg/ffprobe with the egress guard; the owner's
    /// stay direct (the owner may play from the home network).
    #[tokio::test]
    async fn only_the_inputs_of_a_viewers_link_go_through_the_egress_guard() {
        let mut factory = factory_for_media(vec![]);
        Arc::get_mut(&mut factory.deps).unwrap().viewer_proxy =
            Some("http://vrcinema:s@127.0.0.1:9".into());
        let stream = || ResolvedStream {
            inputs: ["https://cdn.example/v.mp4", "https://cdn.example/a.m4a"]
                .iter()
                .map(|url| StreamInput {
                    url: (*url).into(),
                    headers: vec![],
                    proxy: None,
                })
                .collect(),
            ..ResolvedStream::default()
        };
        let source = "https://cdn.example/watch";
        let viewer = checked_inputs(&factory.deps, true, source, stream())
            .await
            .unwrap();
        assert!(
            viewer
                .inputs
                .iter()
                .all(|i| i.proxy.as_deref() == Some("http://vrcinema:s@127.0.0.1:9"))
        );
        let args = crate::pipeline::ffmpeg_args::input_options(&viewer.inputs[0]);
        let at = args.iter().position(|a| a == "-http_proxy").unwrap();
        assert_eq!(args[at + 1], "http://vrcinema:s@127.0.0.1:9");
        let owner = checked_inputs(&factory.deps, false, source, stream())
            .await
            .unwrap();
        assert!(owner.inputs.iter().all(|i| i.proxy.is_none()));
        let args = crate::pipeline::ffmpeg_args::input_options(&owner.inputs[0]);
        assert!(!args.iter().any(|a| a == "-http_proxy"));
    }

    #[tokio::test]
    async fn the_same_address_is_fine_for_the_owners_film_and_a_public_one_goes_on() {
        // The owner's film gets past the check (and fails later, on the missing ffprobe).
        let err = start_error(
            &factory_for_media(vec!["http://192.168.0.5/v.mp4"]),
            AddedBy::Admin,
        )
        .await;
        assert_eq!(err.render(Lang::En), "program not found", "{err:?}");
        // A public address passes the check as well.
        let err = start_error(
            &factory_for_media(vec!["https://cdn.example/v.mp4"]),
            AddedBy::Public,
        )
        .await;
        assert_eq!(err.render(Lang::En), "program not found", "{err:?}");
    }

    /// The viewer's own link is looked up again when the film starts: yt-dlp fetches it anew, and
    /// the name may point into the owner's network by now. The owner's link is not looked up.
    #[tokio::test]
    async fn the_name_of_the_viewers_link_is_looked_up_again_before_the_resolver_runs() {
        let factory = factory_for_media(vec!["https://cdn.example/v.mp4"]);
        let with_source = |added_by, source: &str| QueueItem {
            added_by,
            source_url: source.into(),
            ..item(1, "Test")
        };
        let err = start_error_of(
            &factory,
            with_source(AddedBy::Public, "https://evil.example/watch?v=1"),
        )
        .await;
        assert_eq!(err.code(), Some("local_address"), "{err:?}");
        let err = start_error_of(
            &factory,
            with_source(AddedBy::Public, "http://nas/watch?v=1"),
        )
        .await;
        assert_eq!(err.code(), Some("local_address"), "{err:?}");
        // The same name for the owner is not looked at.
        let err = start_error_of(
            &factory,
            with_source(AddedBy::Admin, "https://evil.example/watch?v=1"),
        )
        .await;
        assert_eq!(err.render(Lang::En), "program not found", "{err:?}");
    }

    /// The owner chose a magnet as the source of a viewer's title request (the row stays the
    /// viewer's): it is the owner's choice, played from this app's stream route only.
    #[tokio::test]
    async fn a_magnet_chosen_for_a_viewers_request_plays_from_the_stream_route_only() {
        let route: &'static str = Box::leak(
            format!(
                "http://127.0.0.1:8080/internal/torrent/{}/{}",
                "ab".repeat(24),
                "cd".repeat(20)
            )
            .into_boxed_str(),
        );
        let magnet = format!("magnet:?xt=urn:btih:{}&dn=Film", "cd".repeat(20));
        let chosen = QueueItem {
            added_by: AddedBy::Public,
            source_url: magnet.clone(),
            ..item(1, "Test")
        };
        // Past the checks (fails later, on the missing ffprobe).
        let err = start_error_of(&factory_for_media(vec![route]), chosen.clone()).await;
        assert_eq!(err.render(Lang::En), "program not found", "{err:?}");
        // Any other input of a magnet source is refused, for the owner's film too.
        for other in [
            "http://192.168.0.5/v.mp4",
            "https://cdn.example/v.mp4",
            "http://127.0.0.1:8080/internal/torrent/x/y",
        ] {
            for added_by in [AddedBy::Public, AddedBy::Admin] {
                let err = start_error_of(
                    &factory_for_media(vec![other]),
                    QueueItem {
                        added_by,
                        ..chosen.clone()
                    },
                )
                .await;
                assert_eq!(err.code(), Some("torrent_failed"), "{other}: {err:?}");
            }
        }
    }

    // ---- YouTube refusing an address: the fallback client ----

    /// A signed address as yt-dlp hands it out (the IP address and tokens made up).
    fn googlevideo(host: &str, client: &str) -> String {
        format!(
            "https://{host}/videoplayback?expire=1792700650&ip=188.47.115.50&id=o-AI6&itag=137&c={client}&sig=AE0s2JYw%3D"
        )
    }

    type Argv = Arc<Mutex<Vec<Vec<String>>>>;

    /// yt-dlp: the TVHTML5 address normally, `fallback` with the extractor args.
    struct YtDlpRunner {
        calls: Argv,
        fallback: String,
    }

    #[async_trait]
    impl crate::resolver::ytdlp::ProcessRunner for YtDlpRunner {
        async fn run(
            &self,
            _cmd: &Path,
            args: &[OsString],
            _timeout: Duration,
        ) -> Result<crate::process::ProcessOutput, crate::process::ProcessError> {
            let args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let url = if args.iter().any(|a| a == "--extractor-args") {
                self.fallback.clone()
            } else {
                googlevideo("rr7---sn-u2oxu.googlevideo.com", "TVHTML5")
            };
            self.calls.lock().unwrap().push(args);
            Ok(crate::process::ProcessOutput {
                code: Some(0),
                stdout: serde_json::json!({"title": "film", "duration": 6, "url": url}).to_string(),
                stderr: String::new(),
            })
        }
    }

    /// ffprobe: refuses (as it reports a 403, addresses already cut) every address that contains
    /// one of `denied`, or fails with `other`; reads the rest.
    struct FakeProber {
        denied: Vec<&'static str>,
        other: Option<&'static str>,
        probed: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl VideoProber for FakeProber {
        async fn probe(
            &self,
            _ffprobe: &Path,
            inputs: &[StreamInput],
        ) -> Result<VideoInfo, ProbeError> {
            let url = inputs[0].url.clone();
            self.probed.lock().unwrap().push(url.clone());
            if let Some(other) = self.other {
                return Err(ProbeError::Failed(other.into()));
            }
            if self.denied.iter().any(|d| url.contains(d)) {
                return Err(ProbeError::Failed(crate::redact::redact_urls(&format!(
                    "{url}: Server returned 403 Forbidden (access denied)"
                ))));
            }
            Ok(video("h264", 720, 25.0, true))
        }
    }

    struct YouTube {
        _dir: tempfile::TempDir,
        factory: RealClipFactory,
        ytdlp: Argv,
        probed: Arc<Mutex<Vec<String>>>,
        lines: Arc<Mutex<Vec<String>>>,
    }

    fn youtube_factory(
        resolver: Option<Arc<dyn MediaResolver>>,
        fallback: &str,
        denied: Vec<&'static str>,
        other: Option<&'static str>,
    ) -> YouTube {
        let dir = tempfile::tempdir().unwrap();
        let ytdlp = Argv::default();
        let resolver = resolver.unwrap_or_else(|| {
            Arc::new(
                crate::resolver::ytdlp::YtDlpResolver::new(
                    "yt-dlp".into(),
                    Some("deno:/deno".into()),
                    None,
                )
                .with_runner(Box::new(YtDlpRunner {
                    calls: Arc::clone(&ytdlp),
                    fallback: fallback.to_string(),
                })),
            )
        });
        let hosts = crate::rules::TableHostResolver::new(&[
            ("youtu.be", &["142.250.0.1"]),
            ("rr7---sn-u2oxu.googlevideo.com", &["142.250.0.2"]),
            ("rr3---sn-u2oxu.googlevideo.com", &["142.250.0.3"]),
            ("evil.example", &["192.168.0.10"]),
        ]);
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let probed = Arc::new(Mutex::new(Vec::new()));
        let factory = create_clip_factory(ClipFactoryDeps {
            resolver,
            ffmpeg_path: "no-such-ffmpeg".into(),
            ffprobe_path: "no-such-ffprobe".into(),
            encoder: crate::live::LiveValue::new(VideoEncoder::Libx264),
            segment_seconds: 4,
            clips_dir: dir.path().join("clips"),
            temp_dir: dir.path().join("temp"),
            db: Arc::new(Mutex::new(open_database(Path::new(":memory:")).unwrap())),
            channel_id: MAIN_CHANNEL_ID,
            log: Some(Arc::new(move |l: Msg| {
                sink.lock().unwrap().push(l.to_string())
            })),
            font_file: default_font(),
            public_url: crate::live::LiveValue::new(String::new()),
            host_resolver: Arc::new(hosts),
            check_viewer_media: true,
            viewer_resolver: None,
            viewer_proxy: None,
        })
        .with_prober(Arc::new(FakeProber {
            denied,
            other,
            probed: Arc::clone(&probed),
        }));
        YouTube {
            _dir: dir,
            factory,
            ytdlp,
            probed,
            lines,
        }
    }

    fn visionos() -> String {
        googlevideo("rr3---sn-u2oxu.googlevideo.com", "VISIONOS")
    }

    async fn start(y: &YouTube, added_by: AddedBy) -> Result<Box<dyn ClipHandle>, Msg> {
        let item = QueueItem {
            added_by,
            ..item(128, "Ado")
        };
        y.factory.create(item, 0.0, 0).await
    }

    fn no_secrets(text: &str) {
        for secret in ["188.47.115.50", "ip=", "sig=", "expire="] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    #[tokio::test]
    async fn a_refused_youtube_address_is_resolved_again_with_the_fallback_client() {
        for added_by in [AddedBy::Admin, AddedBy::Public] {
            let y = youtube_factory(None, &visionos(), vec!["c=TVHTML5"], None);
            let mut handle = start(&y, added_by).await.expect("the fallback plays");
            handle.dispose();
            let calls = y.ytdlp.lock().unwrap().clone();
            assert_eq!(calls.len(), 2, "{added_by:?}");
            assert!(!calls[0].iter().any(|a| a == "--extractor-args"));
            let i = calls[1]
                .iter()
                .position(|a| a == "--extractor-args")
                .unwrap();
            assert_eq!(calls[1][i + 1], "youtube:player_client=visionos");
            let probed = y.probed.lock().unwrap().clone();
            assert_eq!(probed.len(), 2);
            assert!(probed[1].contains("c=VISIONOS"), "{probed:?}");
            let lines = y.lines.lock().unwrap().clone();
            assert_eq!(
                lines[..3],
                [
                    "Video #128 \"Ado\": YouTube address from yt-dlp client TVHTML5 (with a JavaScript runtime)",
                    "Video #128 \"Ado\": YouTube refused the address of yt-dlp client TVHTML5; trying client visionos",
                    "Video #128 \"Ado\": YouTube address from yt-dlp client VISIONOS (with a JavaScript runtime)",
                ],
                "{lines:?}"
            );
            for line in &lines {
                no_secrets(line);
            }
        }
    }

    #[tokio::test]
    async fn when_the_fallback_is_refused_too_the_start_fails_without_the_signed_address() {
        let y = youtube_factory(None, &visionos(), vec!["googlevideo.com"], None);
        let err = start(&y, AddedBy::Admin).await.err().expect("both refused");
        let text = err.render(Lang::En);
        assert_eq!(
            text,
            "ffprobe: https://rr3---sn-u2oxu.googlevideo.com/videoplayback: Server returned 403 Forbidden (access denied)"
        );
        no_secrets(&text);
        let calls = y.ytdlp.lock().unwrap().clone();
        assert_eq!(calls.len(), 3, "one fallback client, then one download");
        assert!(!calls[1].iter().any(|a| a == "--max-filesize"));
        assert!(calls[2].iter().any(|a| a == "--max-filesize"), "{calls:?}");
        assert_eq!(y.probed.lock().unwrap().len(), 2, "no film was downloaded");
    }

    /// yt-dlp for TikTok: the address (refused to ffprobe) for `-j`, the film for a download.
    struct TikTokRunner {
        calls: Argv,
    }

    #[async_trait]
    impl crate::resolver::ytdlp::ProcessRunner for TikTokRunner {
        async fn run(
            &self,
            _cmd: &Path,
            args: &[OsString],
            _timeout: Duration,
        ) -> Result<crate::process::ProcessOutput, crate::process::ProcessError> {
            let args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let stdout = match args.iter().position(|a| a == "-o") {
                Some(i) => {
                    let film = args[i + 1].replace("%(ext)s", "mp4");
                    std::fs::write(film, b"film").unwrap();
                    String::new()
                }
                None => serde_json::json!({
                    "title": "film", "duration": 6,
                    "url": "https://v16.tiktokcdn.example/v.mp4?sig=1",
                })
                .to_string(),
            };
            self.calls.lock().unwrap().push(args);
            Ok(crate::process::ProcessOutput {
                code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }
    }

    fn tiktok_factory() -> YouTube {
        let ytdlp = Argv::default();
        let resolver = Arc::new(
            crate::resolver::ytdlp::YtDlpResolver::new("yt-dlp".into(), None, None).with_runner(
                Box::new(TikTokRunner {
                    calls: Arc::clone(&ytdlp),
                }),
            ),
        );
        YouTube {
            ytdlp,
            ..youtube_factory(Some(resolver), "", vec!["tiktokcdn"], None)
        }
    }

    fn tiktok_item() -> QueueItem {
        QueueItem {
            source_url: "https://www.tiktok.com/@polishballers/video/7698743057218407702".into(),
            ..item(129, "TikTok")
        }
    }

    #[tokio::test]
    async fn a_tiktok_film_is_downloaded_and_played_from_the_temp_folder() {
        let y = tiktok_factory();
        let temp = y._dir.path().join("temp");
        let mut first = y.factory.create(tiktok_item(), 0.0, 0).await.unwrap();
        let film = temp.join("129-1.mp4");
        assert!(film.is_file());
        // A seek: the same file, without yt-dlp.
        let mut seek = y.factory.create(tiktok_item(), 3.0, 0).await.unwrap();
        first.dispose();
        seek.dispose();
        let calls = y.ytdlp.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].iter().any(|a| a == "-j"));
        assert!(calls[1].iter().any(|a| a == "--max-filesize"));
        let film = std::path::absolute(&film).unwrap();
        let probed = y.probed.lock().unwrap().clone();
        assert_eq!(
            probed,
            [film.to_string_lossy(), film.to_string_lossy()],
            "the refused address is never probed"
        );
        drop((first, seek));
        assert!(film.is_file(), "kept for a while after its last clip");
    }

    #[tokio::test]
    async fn a_refused_address_of_any_site_falls_back_to_a_download() {
        let y = tiktok_factory();
        let item = QueueItem {
            source_url: "https://www.cda.pl/video/1".into(),
            ..tiktok_item()
        };
        let mut handle = y.factory.create(item, 0.0, 0).await.expect("downloaded");
        handle.dispose();
        let probed = y.probed.lock().unwrap().clone();
        assert_eq!(probed.len(), 2);
        assert!(probed[1].ends_with("129-1.mp4"), "{probed:?}");

        // A live stream is never downloaded.
        let y = tiktok_factory();
        let live = QueueItem {
            is_live: true,
            ..tiktok_item()
        };
        assert!(y.factory.create(live, 0.0, 0).await.is_err());
        assert_eq!(y.ytdlp.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_fallback_address_of_a_viewers_link_is_checked_as_well() {
        let y = youtube_factory(
            None,
            "https://evil.example/videoplayback?c=VISIONOS",
            vec!["c=TVHTML5"],
            None,
        );
        let err = start(&y, AddedBy::Public).await.err().unwrap();
        assert_eq!(err.code(), Some("local_address"), "{err:?}");
        assert_eq!(y.probed.lock().unwrap().len(), 1, "never probed");
    }

    #[tokio::test]
    async fn other_failures_and_other_resolvers_get_no_fallback() {
        // Not a refusal.
        let y = youtube_factory(
            None,
            &visionos(),
            vec![],
            Some("Invalid data found when processing input"),
        );
        let err = start(&y, AddedBy::Admin).await.err().unwrap();
        assert_eq!(
            err.render(Lang::En),
            "ffprobe: Invalid data found when processing input"
        );
        assert_eq!(y.ytdlp.lock().unwrap().len(), 1);

        // A refused address that is not YouTube's.
        let y = youtube_factory(
            Some(Arc::new(UrlResolver(vec![
                "https://cdn.example/v.mp4?token=1",
            ]))),
            &visionos(),
            vec!["cdn.example"],
            None,
        );
        let err = start(&y, AddedBy::Admin).await.err().unwrap();
        assert_eq!(
            err.render(Lang::En),
            "ffprobe: https://cdn.example/v.mp4: Server returned 403 Forbidden (access denied)"
        );
        assert_eq!(y.probed.lock().unwrap().len(), 1);

        // A YouTube address from a resolver without a fallback (not yt-dlp).
        let y = youtube_factory(
            Some(Arc::new(UrlResolver(vec![
                "https://rr7---sn-u2oxu.googlevideo.com/videoplayback?c=TVHTML5",
            ]))),
            &visionos(),
            vec!["googlevideo.com"],
            None,
        );
        assert!(start(&y, AddedBy::Admin).await.is_err());
        assert_eq!(y.probed.lock().unwrap().len(), 1);
        assert_eq!(
            y.lines.lock().unwrap()[..],
            [
                "Video #128 \"Ado\": YouTube address from yt-dlp client TVHTML5 (without a JavaScript runtime)"
            ]
        );
    }

    async fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cond()
    }

    async fn make_source(ffmpeg: &Path, file: &Path, seconds: u32) {
        let args: Vec<OsString> = [
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=320x240:rate=25:duration={seconds}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
        ]
        .iter()
        .map(OsString::from)
        .chain([file.as_os_str().to_owned()])
        .collect();
        let made = crate::process::run_process(ffmpeg, &args, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(made.code, Some(0), "{}", made.stderr);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cuts_a_local_file_and_dispose_removes_the_clip_directory() {
        let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("źródło 1.mp4");
        make_source(&ffmpeg, &source, 6).await;
        let f = fixture(Some(source), dir, ffmpeg, ffprobe);

        let mut handle = f.factory.create(f.item.clone(), 0.0, 0).await.unwrap();
        let out_dir = f.clips.join(format!("{}-0-1", f.item.id));
        assert!(out_dir.exists(), "{out_dir:?}");
        assert_eq!(handle.duration_s().map(f64::round), Some(6.0));
        assert_eq!(
            *f.lines.lock().unwrap(),
            [format!(
                "Video #{} \"Test\": repackaging (h264 240p 25 fps, no audio)",
                f.item.id
            )]
        );

        let mut segments = Vec::new();
        let finished = wait_until(
            || {
                segments.extend(handle.poll());
                handle.state() != SegmenterState::Running
            },
            Duration::from_secs(60),
        )
        .await;
        assert!(finished);
        segments.extend(handle.poll());
        assert_eq!(handle.state(), SegmenterState::Done, "{:?}", handle.error());
        assert!(!segments.is_empty());
        assert!(segments[0].path.starts_with(&out_dir));

        handle.dispose();
        assert!(wait_until(|| !out_dir.exists(), Duration::from_secs(10)).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_audio_file_airs_with_its_cover_and_can_be_resumed() {
        let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("piosenka 1.flac");
        let args: Vec<OsString> = [
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=330:duration=5",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=200x200:rate=1:duration=1",
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
            "-c:a",
            "flac",
            "-metadata",
            "ARTIST=Zespół",
            "-t",
            "5",
        ]
        .iter()
        .map(OsString::from)
        .chain([source.as_os_str().to_owned()])
        .collect();
        let made = crate::process::run_process(&ffmpeg, &args, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(made.code, Some(0), "{}", made.stderr);
        let f = fixture(Some(source), dir, ffmpeg, ffprobe);

        for (n, start_at_s) in [(1, 0.0), (2, 2.0)] {
            let mut handle = f
                .factory
                .create(f.item.clone(), start_at_s, 0)
                .await
                .unwrap();
            let out_dir = f.clips.join(format!("{}-0-{n}", f.item.id));
            assert!(out_dir.join("cover.png").is_file(), "the cover was read");
            assert!(
                out_dir.join("bg.png").is_file(),
                "the still picture was drawn"
            );
            assert!(!handle.copies_video());
            let mut segments = Vec::new();
            let finished = wait_until(
                || {
                    segments.extend(handle.poll());
                    handle.state() != SegmenterState::Running
                },
                Duration::from_secs(60),
            )
            .await;
            assert!(finished);
            segments.extend(handle.poll());
            assert_eq!(handle.state(), SegmenterState::Done, "{:?}", handle.error());
            // 4 s segments of 5 s (3 s after the resume).
            assert_eq!(
                segments.len(),
                if start_at_s > 0.0 { 1 } else { 2 },
                "{segments:?}"
            );
            handle.dispose();
        }
        let lines = f.lines.lock().unwrap().clone();
        assert_eq!(
            lines,
            [
                format!(
                    "Video #{} \"Test\": audio only, transcoding with a picture (cover)",
                    f.item.id
                ),
                format!(
                    "Video #{} \"Test\": audio only, transcoding with a picture (cover), resuming from 2 s",
                    f.item.id
                ),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disposing_a_running_resumed_clip_kills_it_and_removes_the_directory() {
        let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("long.mp4");
        make_source(&ffmpeg, &source, 40).await;
        let f = fixture(Some(source), dir, ffmpeg, ffprobe);

        // Second clip of this factory: the counter in the directory name goes up.
        let first = f.factory.create(f.item.clone(), 0.0, 0).await.unwrap();
        drop(first);
        let mut handle = f.factory.create(f.item.clone(), 4.0, 1).await.unwrap();
        let out_dir = f.clips.join(format!("{}-1-2", f.item.id));
        assert!(out_dir.exists(), "{out_dir:?}");
        assert!(f.lines.lock().unwrap()[1].ends_with(", resuming from 4 s"));
        // readrate 1.5 on a 40 s source: still running after a moment.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(handle.state(), SegmenterState::Running);
        handle.dispose();
        assert_eq!(handle.state(), SegmenterState::Killed);
        assert!(wait_until(|| !out_dir.exists(), Duration::from_secs(10)).await);
        // Dropping an undisposed handle also cleans up.
        assert!(
            wait_until(
                || !f.clips.join(format!("{}-0-1", f.item.id)).exists(),
                Duration::from_secs(10)
            )
            .await
        );
    }

    // ---------- Info ticker (stage 4, task 6) ----------

    #[test]
    fn the_ticker_forces_the_conversion() {
        let info = video("h264", 720, 25.0, true);
        let mut settings = ChannelSettings::default();
        assert_eq!(clip_video_mode(&info, &settings), VideoMode::Copy);
        settings.ticker.enabled = true;
        assert_eq!(clip_video_mode(&info, &settings), VideoMode::Transcode);
        settings.ticker.enabled = false;
        settings.force_transcode = true;
        assert_eq!(clip_video_mode(&info, &settings), VideoMode::Transcode);
    }

    fn tracked_video() -> VideoInfo {
        use crate::pipeline::probe::{AudioTrack, StreamTracks, SubtitleTrack};
        let audio = |index: u32, lang: &str, default: bool| AudioTrack {
            index,
            lang: lang.into(),
            default,
            ..AudioTrack::default()
        };
        let sub = |index: u32, lang: &str, kind: SubtitleKind| SubtitleTrack {
            index,
            lang: lang.into(),
            kind,
            ..SubtitleTrack::default()
        };
        VideoInfo {
            tracks: StreamTracks {
                audio: vec![audio(0, "eng", true), audio(1, "pol", false)],
                subtitles: vec![
                    sub(0, "eng", SubtitleKind::Image),
                    sub(1, "pol", SubtitleKind::Text),
                ],
            },
            ..video("h264", 720, 25.0, true)
        }
    }

    #[test]
    fn clip_factory_plans_the_tracks_from_the_choice_and_the_preferences() {
        use crate::db::tracks::ItemTracks;
        let info = tracked_video();
        let mut adv = AdvancedSettings::default();
        let auto = ItemTracks::default();
        // No preferences: the default audio, no subtitles.
        assert_eq!(
            track_plan(&info, &auto, &adv, true, false),
            TrackPlan::default()
        );
        adv.preferred_audio_langs = "pl, en".into();
        adv.preferred_subtitle_langs = "pol".into();
        assert_eq!(
            track_plan(&info, &auto, &adv, true, false),
            TrackPlan {
                audio_stream: 1,
                subtitle: Some((1, SubtitleKind::Text)),
                ..TrackPlan::default()
            }
        );
        // The owner's picture subtitles; a live stream none; the sound of a second input.
        let chosen = ItemTracks {
            audio_track: Some(0),
            subtitle_track: Some(0),
            ..ItemTracks::default()
        };
        let plan = track_plan(&info, &chosen, &adv, true, false);
        assert_eq!(
            (plan.audio_stream, plan.subtitle),
            (0, Some((0, SubtitleKind::Image)))
        );
        assert_eq!(track_plan(&info, &chosen, &adv, true, true).subtitle, None);
        assert_eq!(track_plan(&info, &auto, &adv, false, false).audio_stream, 0);
        // Streams the file no longer has: automatic. Off: none, and no yt-dlp ones.
        let gone = ItemTracks {
            audio_track: Some(5),
            subtitle_track: Some(9),
            ..ItemTracks::default()
        };
        let plan = track_plan(&info, &gone, &adv, true, false);
        assert_eq!(
            (plan.audio_stream, plan.subtitle),
            (1, Some((1, SubtitleKind::Text)))
        );
        let off = ItemTracks {
            subtitle_track: Some(-1),
            ..ItemTracks::default()
        };
        let plan = track_plan(&info, &off, &adv, true, false);
        assert!(plan.subtitles_off && plan.subtitle.is_none());
        // A subtitle addon's file: the owner's choice, or automatic after the film's own text
        // in a preferred language; the sync offset in seconds.
        let sub = crate::addons::subtitles::AddonSubtitle {
            key: "a1".into(),
            addon: "Subs".into(),
            lang: "pol".into(),
            url: "https://subs.example/1.srt".into(),
            title: String::new(),
        };
        let addon = ItemTracks {
            addon_subs: Some(vec![sub.clone()]),
            subtitle_addon: Some("a1".into()),
            subtitle_offset_ms: -1500,
            ..ItemTracks::default()
        };
        let plan = track_plan(&info, &addon, &adv, true, false);
        assert_eq!((plan.subtitle, plan.addon.as_ref()), (None, Some(&sub)));
        assert!((plan.offset_s + 1.5).abs() < 1e-9);
        let auto_addon = ItemTracks {
            addon_subs: Some(vec![sub.clone()]),
            ..ItemTracks::default()
        };
        // The file's own Polish text comes first; without it the addon's.
        let plan = track_plan(&info, &auto_addon, &adv, true, false);
        assert_eq!(
            (plan.subtitle, plan.addon),
            (Some((1, SubtitleKind::Text)), None)
        );
        let mut no_text = info.clone();
        no_text
            .tracks
            .subtitles
            .retain(|t| t.kind != SubtitleKind::Text);
        let plan = track_plan(&no_text, &auto_addon, &adv, true, false);
        assert_eq!((plan.subtitle, plan.addon), (None, Some(sub)));
        assert_eq!(
            track_plan(&no_text, &auto_addon, &adv, true, true).addon,
            None
        );
    }

    #[test]
    fn clip_factory_burned_subtitles_force_the_conversion_and_ytdlp_uses_the_first_language() {
        let info = tracked_video();
        assert_eq!(
            subtitled_mode(VideoMode::Copy, &info, false),
            VideoMode::Copy
        );
        assert_eq!(
            subtitled_mode(VideoMode::Copy, &info, true),
            VideoMode::Transcode
        );
        let mut adv = AdvancedSettings::default();
        assert_eq!(ytdlp_subtitle_language(&adv), "en");
        adv.preferred_subtitle_langs = "pl, en".into();
        assert_eq!(ytdlp_subtitle_language(&adv), "pl");
    }

    #[test]
    fn the_countdown_shows_minutes_or_hours_and_an_out_point_limits_a_clip() {
        assert_eq!(
            countdown_timer_text(150.0),
            "%{eif:trunc(ceil(150.000-t)/60):d}:%{eif:mod(ceil(150.000-t),60):d:2}"
        );
        assert!(countdown_timer_text(3600.0).matches("%{eif").count() == 3);
        let graph = countdown_graph(Some("../_fonts/f.ttf"), 90.0);
        assert!(graph.contains("d=90.000") && graph.contains("atrim=end=90.000[out1]"));
        assert!(graph.contains("textfile=film.txt:expansion=none"));
        assert!(!countdown_graph(None, 5.0).contains("drawtext"));
        let mut film = item(1, "a");
        film.out_s = Some(50.0);
        assert_eq!(out_point_limit(&film, false, 20.0), Some(30.0));
        assert_eq!(out_point_limit(&film, false, 60.0), None);
        assert_eq!(out_point_limit(&film, true, 20.0), None);
    }

    #[test]
    fn a_live_stream_has_no_progress_line() {
        assert_eq!(progress_duration(true, Some(60.0)), None);
        assert_eq!(progress_duration(false, Some(60.0)), Some(60.0));
        assert_eq!(progress_duration(false, None), None);
    }

    fn enable_ticker(f: &Fixture, patch: serde_json::Value) {
        let conn = f.db.lock().unwrap();
        let mut body = serde_json::json!({ "tickerEnabled": true });
        body.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let patch = crate::db::sanitize_settings_patch(&body).unwrap();
        SettingsRepo::new(&conn)
            .update(MAIN_CHANNEL_ID, &patch)
            .unwrap();
    }

    /// Polls the handle until ffmpeg is done; the handle never reports a failure on the way.
    async fn run_to_the_end(handle: &mut Box<dyn ClipHandle>) -> Vec<SegmentInfo> {
        let mut segments = Vec::new();
        let mut failed = false;
        let finished = wait_until(
            || {
                segments.extend(handle.poll());
                failed |= handle.state() == SegmenterState::Failed;
                handle.state() != SegmenterState::Running
            },
            Duration::from_secs(120),
        )
        .await;
        assert!(finished);
        segments.extend(handle.poll());
        assert!(!failed, "{:?}", handle.error());
        assert_eq!(handle.state(), SegmenterState::Done, "{:?}", handle.error());
        segments
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_ticker_text_names_the_film_and_follows_the_queue_messages_and_language() {
        let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        if !default_font().is_file() {
            eprintln!("skip: no default font");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("film.mp4");
        make_source(&ffmpeg, &source, 60).await;
        let f = fixture(Some(source), dir, ffmpeg, ffprobe);
        enable_ticker(
            &f,
            serde_json::json!({ "tickerMode": "continuous", "tickerMessages": ["Witajcie!"] }),
        );
        {
            let conn = f.db.lock().unwrap();
            QueueRepo::new(&conn)
                .add(&NewItem {
                    channel_id: MAIN_CHANNEL_ID,
                    source_url: "https://youtu.be/y".into(),
                    title: "Następny".into(),
                    duration_s: Some(6.0),
                    is_live: false,
                    status: ItemStatus::Queued,
                    added_by: AddedBy::Public,
                    requester_name: Some("Kasia".into()),
                    requester_ip: None,
                    requester_key_hash: None,
                })
                .unwrap();
        }
        let mut handle = f.factory.create(f.item.clone(), 0.0, 0).await.unwrap();
        let out_dir = f.clips.join(format!("{}-0-1", f.item.id));
        let read = |name: &str| {
            crate::pipeline::ticker::TickerText::read(&out_dir.join(name)).unwrap_or_default()
        };
        assert_eq!(
            read(TEXT_FILE),
            "► Now: Test   ·   added by Host   ·   next: Następny   ·   Witajcie!"
        );
        assert_eq!(read(CAPTION_FILE), "Add a video");
        assert!(out_dir.join(QR_FILE).is_file());
        // The channel knows which address the code on air is for (final wave I1).
        assert_eq!(
            handle.ticker_code().as_deref(),
            Some("https://kanal.example.com/")
        );
        assert!(!handle.copies_video(), "the ticker forces the conversion");
        assert!(
            f.lines.lock().unwrap()[0].contains("transcoding"),
            "{:?}",
            f.lines.lock().unwrap()
        );
        // Content changes reach the running clip through its text file.
        {
            let conn = f.db.lock().unwrap();
            let patch = crate::db::sanitize_settings_patch(&serde_json::json!({
                "tickerMessages": ["Nowa wiadomość"], "slateLanguage": "pl"
            }))
            .unwrap();
            SettingsRepo::new(&conn)
                .update(MAIN_CHANNEL_ID, &patch)
                .unwrap();
        }
        let expected = "► Teraz: Test   ·   dodane przez Gospodarza   ·   następnie: Następny   ·   Nowa wiadomość";
        assert!(
            wait_until(|| read(TEXT_FILE) == expected, Duration::from_secs(5)).await,
            "{}",
            read(TEXT_FILE)
        );
        assert_eq!(read(CAPTION_FILE), "Dodaj film");
        // ffmpeg draws it: segments come out while the file is being rewritten.
        let mut segments = Vec::new();
        assert!(
            wait_until(
                || {
                    segments.extend(handle.poll());
                    !segments.is_empty()
                },
                Duration::from_secs(60)
            )
            .await,
            "{:?}",
            handle.error()
        );
        assert_eq!(handle.state(), SegmenterState::Running);
        handle.dispose();
        assert!(wait_until(|| !out_dir.exists(), Duration::from_secs(10)).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_its_font_the_clip_starts_without_the_ticker_and_it_is_logged() {
        let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("film.mp4");
        make_source(&ffmpeg, &source, 6).await;
        let missing = dir.path().join("brak").join("czcionka.ttf");
        let f = fixture_with_font(Some(source), dir, ffmpeg, ffprobe, missing);
        enable_ticker(&f, serde_json::json!({}));
        let mut handle = f.factory.create(f.item.clone(), 0.0, 0).await.unwrap();
        // The same attempt, no ticker files, the video copied as without the ticker.
        let out_dir = f.clips.join(format!("{}-0-1", f.item.id));
        assert!(out_dir.exists());
        assert!(!out_dir.join(TEXT_FILE).exists());
        assert_eq!(handle.ticker_code(), None, "no ticker, no code");
        assert!(handle.copies_video());
        let lines = f.lines.lock().unwrap().clone();
        assert!(
            lines[0].starts_with("The info ticker font (")
                && lines[0].contains(&format!(
                    "video #{} \"Test\" plays without the ticker",
                    f.item.id
                )),
            "{lines:?}"
        );
        assert!(lines[1].contains("repackaging"), "{lines:?}");
        assert!(!run_to_the_end(&mut handle).await.is_empty());
        handle.dispose();
    }

    /// ffmpeg cannot draw the ticker (this ffmpeg falls back to another font by itself, so the
    /// failure here is a text file it cannot read): the handle starts the clip again without
    /// the ticker, the channel never sees the failure (no attempt of the film is used up) and
    /// the log says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_that_cannot_draw_its_ticker_starts_again_without_it() {
        let Some(ffmpeg) = bin("ffmpeg") else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("film.mp4");
        make_source(&ffmpeg, &source, 6).await;
        let out_dir = dir.path().join("1-0-1");
        let plain_dir = dir.path().join("1-0-1-plain");
        let options = ClipArgsOptions {
            inputs: vec![StreamInput {
                url: source.to_string_lossy().into_owned(),
                headers: vec![],
                proxy: None,
            }],
            input_format: None,
            mode: VideoMode::Transcode,
            info: video("h264", 240, 25.0, false),
            encoder: VideoEncoder::Libx264,
            segment_seconds: 4,
            out_dir: out_dir.clone(),
            start_at_s: 0.0,
            readrate: None,
            overlay: Some("drawtext=textfile=brak.txt".into()),
            duration_limit_s: None,
        };
        let fallback = PlainRestart {
            args: build_clip_args(&ClipArgsOptions {
                mode: VideoMode::Copy,
                out_dir: plain_dir.clone(),
                overlay: None,
                ..options.clone()
            }),
            out_dir: plain_dir.clone(),
            mode: VideoMode::Copy,
            encoder: VideoEncoder::Libx264,
        };
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let seg = ClipSegmenter::start(
            &ffmpeg,
            build_clip_args(&options),
            out_dir.clone(),
            Some(dir.path().to_path_buf()),
        );
        let mut handle: Box<dyn ClipHandle> = Box::new(RealClipHandle {
            seg: Arc::new(seg),
            out_dir: out_dir.clone(),
            ffmpeg_path: ffmpeg,
            duration_s: Some(6.0),
            copies_video: false,
            probe: ProbeSummary {
                codec: "h264".into(),
                height: 240,
                fps: 25.0,
                pix_fmt: "yuv420p".into(),
                has_audio: false,
                duration_s: Some(6.0),
            },
            mode: StreamMode::Transcode,
            encoder: Some(VideoEncoder::Libx264),
            ticker: None,
            fallback: Some(fallback),
            produced: false,
            item_id: 1,
            title: "Test".into(),
            log: Some(Arc::new(move |l: Msg| {
                sink.lock().unwrap().push(l.to_string())
            })),
            disposed: false,
            live_subtitles: None,
            _download: None,
        });
        let segments = run_to_the_end(&mut handle).await;
        assert!(!segments.is_empty());
        assert!(
            segments.iter().all(|s| s.path.starts_with(&plain_dir)),
            "{segments:?}"
        );
        assert!(
            handle.copies_video(),
            "without the ticker the video is copied"
        );
        assert_eq!(handle.stats().mode, Some(StreamMode::Copy));
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            // The handle here has no ticker task (as with a clip of subtitles only), so the
            // restart says it was the subtitles; with a ticker the line names the ticker.
            lines[0].starts_with(
                "ffmpeg could not draw the subtitles of video #1 \"Test\"; it starts again without them"
            ),
            "{lines:?}"
        );
        assert!(wait_until(|| !out_dir.exists(), Duration::from_secs(10)).await);
        handle.dispose();
        assert!(wait_until(|| !plain_dir.exists(), Duration::from_secs(10)).await);
    }

    /// A failure after the first segment is a normal failure (the channel's retry).
    #[tokio::test(flavor = "multi_thread")]
    async fn after_its_first_segment_a_clip_with_the_ticker_fails_like_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("1-0-1");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("list.csv"), "seg_00000.ts,0.000000,4.000000\n").unwrap();
        // "ffmpeg" that cannot start: the state is Failed at once.
        let seg = ClipSegmenter::start(
            &dir.path().join("brak-ffmpeg.exe"),
            vec![],
            out_dir.clone(),
            None,
        );
        let mut handle = RealClipHandle {
            seg: Arc::new(seg),
            out_dir: out_dir.clone(),
            ffmpeg_path: dir.path().join("brak-ffmpeg.exe"),
            duration_s: None,
            copies_video: false,
            probe: ProbeSummary {
                codec: "h264".into(),
                height: 240,
                fps: 25.0,
                pix_fmt: "yuv420p".into(),
                has_audio: false,
                duration_s: None,
            },
            mode: StreamMode::Transcode,
            encoder: Some(VideoEncoder::Libx264),
            ticker: None,
            fallback: Some(PlainRestart {
                args: vec![],
                out_dir: dir.path().join("1-0-1-plain"),
                mode: VideoMode::Copy,
                encoder: VideoEncoder::Libx264,
            }),
            produced: false,
            item_id: 1,
            title: "Test".into(),
            log: None,
            disposed: false,
            live_subtitles: None,
            _download: None,
        };
        assert_eq!(handle.poll().len(), 1);
        assert_eq!(handle.state(), SegmenterState::Failed);
        assert!(handle.error().is_some());
        assert!(!dir.path().join("1-0-1-plain").exists());
    }

    // ---------- Fix round 1 ----------

    /// A clip with the ticker is read at real time, so ffmpeg stays only the initial burst
    /// ahead of what airs and a new text reaches the stream soon; plain clips keep 1.5×.
    #[test]
    fn a_clip_with_the_ticker_is_read_at_real_time() {
        let ticker = |ahead| clip_readrate(false, true, ahead).unwrap();
        // Real time, catching up at 1.5× after a stall; the usual 20 s burst, none for the
        // next film prepared ahead (the prefetch window is its cushion).
        assert_eq!(
            ticker(false),
            ReadRate {
                rate: 1.0,
                initial_burst_s: 20.0,
                catchup: Some(READRATE)
            }
        );
        assert_eq!(
            ticker(true),
            ReadRate {
                rate: 1.0,
                initial_burst_s: 0.0,
                catchup: Some(READRATE)
            }
        );
        for ahead in [false, true] {
            assert_eq!(
                clip_readrate(false, false, ahead),
                Some(ReadRate::new(READRATE))
            );
            assert_eq!(clip_readrate(true, true, ahead), None);
            assert_eq!(clip_readrate(true, false, ahead), None);
        }
    }

    /// The fonts of a clip's live subtitles: the default first, then a system font per
    /// script of the track's language (Windows files; Linux fontconfig names for a known
    /// language only), one that is missing left out.
    #[test]
    fn live_subtitle_fonts_cover_the_track_script() {
        use live_subs::Script;
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("default.ttf");
        std::fs::write(dir.path().join("malgun.ttf"), b"x").unwrap();
        std::fs::write(dir.path().join("segoeui.ttf"), b"x").unwrap();
        let fonts = |lang: &str, windows: bool| {
            live_text_fonts(
                &live_subs::slot_scripts(lang),
                &default,
                dir.path(),
                windows,
            )
        };
        assert_eq!(
            fonts("kor", true),
            [
                (Script::Latin, SlotFont::File(default.clone())),
                (
                    Script::Hangul,
                    SlotFont::File(dir.path().join("malgun.ttf"))
                ),
            ]
        );
        assert_eq!(fonts("pol", true).len(), 1);
        // Thai's font is missing here: its cues use the default font.
        assert_eq!(fonts("tha", true).len(), 1);
        // Unknown language: every script with a font here (Hangul and Arabic).
        let any: Vec<Script> = fonts("und", true).into_iter().map(|(s, _)| s).collect();
        assert_eq!(any, [Script::Latin, Script::Hangul, Script::Arabic]);
        // Linux: names, for a known language only.
        assert_eq!(
            fonts("ara", false)[1],
            (Script::Arabic, SlotFont::Name("Noto Sans Arabic"))
        );
        assert_eq!(fonts("und", false).len(), 1);
    }

    /// Live subtitles are drawn at the clip's pace only: no initial burst, the rate kept.
    #[test]
    fn a_clip_with_live_subtitles_has_no_burst() {
        assert_eq!(
            live_text_readrate(clip_readrate(false, false, false)),
            Some(ReadRate {
                rate: READRATE,
                initial_burst_s: 0.0,
                catchup: None
            })
        );
        assert_eq!(
            live_text_readrate(clip_readrate(false, true, false)),
            Some(ReadRate {
                rate: 1.0,
                initial_burst_s: 0.0,
                catchup: Some(READRATE)
            })
        );
        assert_eq!(live_text_readrate(None), None);
    }

    /// With the real ffmpeg: the clip with the ticker is read at the pace it plays after the
    /// 20 s burst (the 40 s film takes at least about 20 s, about 13 s at 1.5×; the catch-up
    /// after a stall never runs ahead of that schedule, a busy computer only makes it longer),
    /// so ffmpeg draws a text at most about the burst ahead of when it airs; and the text
    /// keeps following changes until the end of the film.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_ticker_text_follows_changes_until_the_end_of_a_clip_read_at_real_time() {
        let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        if !default_font().is_file() {
            eprintln!("skip: no default font");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("film.mp4");
        make_source(&ffmpeg, &source, 40).await;
        let f = fixture(Some(source), dir, ffmpeg, ffprobe);
        enable_ticker(&f, serde_json::json!({ "tickerMode": "continuous" }));
        let started = Instant::now();
        let mut handle = f.factory.create(f.item.clone(), 0.0, 0).await.unwrap();
        let out_dir = f.clips.join(format!("{}-0-1", f.item.id));
        let read = || {
            crate::pipeline::ticker::TickerText::read(&out_dir.join(TEXT_FILE)).unwrap_or_default()
        };
        // When each segment appeared.
        let mut seen: Vec<Instant> = Vec::new();
        let mut changed = false;
        let mut updated_while_running = false;
        let deadline = Instant::now() + Duration::from_secs(120);
        while handle.state() == SegmenterState::Running {
            assert!(Instant::now() < deadline, "the clip did not end");
            let fresh = handle.poll();
            seen.extend(fresh.iter().map(|_| Instant::now()));
            // Six segments out (24 s): the last part of the film, a few seconds before ffmpeg
            // has read the whole source.
            if !changed && seen.len() >= 6 {
                changed = true;
                let conn = f.db.lock().unwrap();
                let patch = crate::db::sanitize_settings_patch(
                    &serde_json::json!({ "tickerMessages": ["Ostatnia chwila"] }),
                )
                .unwrap();
                SettingsRepo::new(&conn)
                    .update(MAIN_CHANNEL_ID, &patch)
                    .unwrap();
            }
            if changed && read().ends_with("Ostatnia chwila") {
                updated_while_running = true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        seen.extend(handle.poll().iter().map(|_| Instant::now()));
        assert_eq!(handle.state(), SegmenterState::Done, "{:?}", handle.error());
        assert!(seen.len() >= 8, "{} segments", seen.len());
        let took = started.elapsed().as_secs_f64();
        assert!(took >= 18.0, "the 40 s film came out in {took:.1} s");
        assert!(
            updated_while_running,
            "the text did not follow a change in the last part of the film"
        );
        handle.dispose();
    }

    /// A clip with the ticker that fails before its first segment for a reason that has
    /// nothing to do with the ticker (the source cannot be opened) fails as before: no restart
    /// without the ticker, no log line about it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_unrelated_to_the_ticker_is_reported_as_before() {
        let Some(ffmpeg) = bin("ffmpeg") else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("1-0-1");
        let plain_dir = dir.path().join("1-0-1-plain");
        let options = ClipArgsOptions {
            inputs: vec![StreamInput {
                url: dir.path().join("brak.mp4").to_string_lossy().into_owned(),
                headers: vec![],
                proxy: None,
            }],
            input_format: None,
            mode: VideoMode::Transcode,
            info: video("h264", 240, 25.0, false),
            encoder: VideoEncoder::Libx264,
            segment_seconds: 4,
            out_dir: out_dir.clone(),
            start_at_s: 0.0,
            readrate: None,
            overlay: Some("drawbox=x=0:y=0:w=10:h=10:t=fill".into()),
            duration_limit_s: None,
        };
        let lines = Arc::new(Mutex::new(Vec::new()));
        let mut handle = test_handle(
            &ffmpeg,
            &options,
            Some(dir.path().to_path_buf()),
            PlainRestart {
                args: build_clip_args(&ClipArgsOptions {
                    mode: VideoMode::Copy,
                    out_dir: plain_dir.clone(),
                    overlay: None,
                    ..options.clone()
                }),
                out_dir: plain_dir.clone(),
                mode: VideoMode::Copy,
                encoder: VideoEncoder::Libx264,
            },
            &lines,
        );
        let ended = wait_until(
            || {
                handle.poll();
                handle.state() != SegmenterState::Running
            },
            Duration::from_secs(30),
        )
        .await;
        assert!(ended);
        assert_eq!(handle.state(), SegmenterState::Failed);
        assert!(handle.error().is_some());
        assert!(!plain_dir.exists());
        assert!(
            lines.lock().unwrap().is_empty(),
            "{:?}",
            lines.lock().unwrap()
        );
        handle.dispose();
    }

    #[test]
    fn only_errors_from_the_ticker_filters_count_as_the_ticker_failing() {
        let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(ticker_failure(&lines(&[
            "[Parsed_drawtext_6 @ 000001] Cannot read file 'ticker.txt': No such file or directory",
            "Error opening output files: No such file or directory",
        ])));
        assert!(ticker_failure(&lines(&[
            "[Parsed_movie_3 @ 0001] Failed to avformat_open_input 'qr.png'"
        ])));
        assert!(!ticker_failure(&lines(&[
            "[in#0 @ 0001] Error opening input: No such file or directory",
            "Error opening input file C:\\movies\\overlay font movie.mp4.",
        ])));
        assert!(!ticker_failure(&lines(&[
            "[https @ 0001] HTTP error 403 Forbidden"
        ])));
        // A broken subtitle file or an ffmpeg without libass restarts the clip plainly too.
        assert!(ticker_failure(&lines(&[
            "[Parsed_subtitles_4 @ 0001] Unable to open subs.vtt"
        ])));
        assert!(ticker_failure(&lines(&[
            "[AVFilterGraph @ 0001] No such filter: 'subtitles'"
        ])));
    }

    #[test]
    fn advanced_settings_become_the_extras_of_a_clip() {
        let mut adv = AdvancedSettings::default();
        assert_eq!(
            clip_extras(&adv, Some(60.0), None, 0.0),
            ClipExtras::default()
        );
        adv.transitions_enabled = true;
        adv.transition_s = 1.5;
        adv.loudness_enabled = true;
        adv.peak_mbps = 3.0;
        let x = clip_extras(&adv, Some(100.0), Some("subs.vtt".into()), 20.0);
        assert_eq!(x.fade_in_s, Some(1.5));
        assert_eq!(x.fade_out, Some((98.5, 1.5)));
        assert_eq!(x.loudness_target, Some(-16));
        assert_eq!(x.rate, Some(RateLimit::from_settings(3.0, 2.0)));
        assert_eq!(x.subtitles, Some(("subs.vtt".into(), 20.0)));
        // A live stream: only the fade-in.
        let live = clip_extras(&adv, None, None, 0.0);
        assert_eq!((live.fade_in_s, live.fade_out), (Some(1.5), None));
    }

    /// A handle as the factory makes it for a clip with the ticker (without its text task).
    fn test_handle(
        ffmpeg: &Path,
        options: &ClipArgsOptions,
        cwd: Option<PathBuf>,
        fallback: PlainRestart,
        lines: &Arc<Mutex<Vec<String>>>,
    ) -> Box<dyn ClipHandle> {
        let sink = Arc::clone(lines);
        let seg = ClipSegmenter::start(
            ffmpeg,
            build_clip_args(options),
            options.out_dir.clone(),
            cwd,
        );
        Box::new(RealClipHandle {
            seg: Arc::new(seg),
            out_dir: options.out_dir.clone(),
            ffmpeg_path: ffmpeg.to_path_buf(),
            duration_s: Some(6.0),
            copies_video: false,
            probe: ProbeSummary {
                codec: "h264".into(),
                height: 240,
                fps: 25.0,
                pix_fmt: "yuv420p".into(),
                has_audio: false,
                duration_s: Some(6.0),
            },
            mode: StreamMode::Transcode,
            encoder: Some(VideoEncoder::Libx264),
            ticker: None,
            fallback: Some(fallback),
            produced: false,
            item_id: 1,
            title: "Test".into(),
            log: Some(Arc::new(move |l: Msg| {
                sink.lock().unwrap().push(l.to_string())
            })),
            disposed: false,
            live_subtitles: None,
            _download: None,
        })
    }

    /// The OBS stream: FLV on stdin becomes 4 s segments (converted), and the clip ends when the
    /// stream does.
    #[tokio::test]
    async fn an_obs_stream_from_stdin_is_cut_into_segments_and_ends_with_its_input() {
        let tool = |name: &str| {
            std::env::var_os("VRCINEMA_BIN_DIR")
                .map(PathBuf::from)
                .map(|d| d.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
                .filter(|p| p.is_file())
                .or_else(|| bin(name))
        };
        let (Some(ffmpeg), Some(ffprobe)) = (tool("ffmpeg"), tool("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg or bin/ffprobe missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let flv = dir.path().join("obs.flv");
        let made = crate::process::run_process(
            &ffmpeg,
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=60:duration=9",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=9",
                "-c:v",
                "libx264",
                "-g",
                "120",
                "-c:a",
                "aac",
                "-f",
                "flv",
            ]
            .iter()
            .map(OsString::from)
            .chain([flv.clone().into_os_string()])
            .collect::<Vec<_>>(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(made.code, Some(0), "{}", made.stderr);
        let f = fixture(None, dir, ffmpeg, ffprobe);
        let bytes = std::fs::read(&flv).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(4096);
        tokio::spawn(async move {
            for piece in bytes.chunks(32 * 1024) {
                tx.send(piece.to_vec()).await.unwrap();
            }
            // The publisher stays a moment, then leaves.
            tokio::time::sleep(Duration::from_secs(4)).await;
        });
        let mut obs_item = f.item.clone();
        obs_item.id = 0;
        obs_item.is_live = true;
        let mut handle = f.factory.create_obs(obs_item, rx).await.unwrap();
        let mut segments = Vec::new();
        let finished = wait_until(
            || {
                segments.extend(handle.poll());
                handle.state() != SegmenterState::Running
            },
            Duration::from_secs(60),
        )
        .await;
        assert!(finished);
        segments.extend(handle.poll());
        assert_eq!(handle.state(), SegmenterState::Done, "{:?}", handle.error());
        assert!(segments.len() >= 2, "{segments:?}");
        let total: f64 = segments.iter().map(|s| s.duration).sum();
        assert!((8.0..10.5).contains(&total), "{total}");
        assert!(!handle.copies_video(), "always converted");
        handle.dispose();
    }

    fn capture_item(id: i64, token: &str) -> QueueItem {
        QueueItem {
            source_url: format!("capture:{token}"),
            is_live: true,
            duration_s: None,
            ..item(id, "Live")
        }
    }

    fn desktop_spec() -> crate::capture::CaptureSpec {
        crate::capture::CaptureSpec {
            video: crate::capture::Video::Desktop,
            audio: None,
            fps: 30,
            height: 720,
            fast: false,
        }
    }

    /// Only the item a capture was made for, added by the owner, starts it; a copy (the history,
    /// a restart), a viewer's item, a stopped capture or a factory without captures fail with
    /// `capture_ended` before anything runs. Nothing is resolved ahead.
    #[tokio::test]
    async fn a_capture_starts_only_for_its_own_item_added_by_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture(None, dir, "no-ffmpeg".into(), "no-ffprobe".into());
        let registry = Arc::new(CaptureRegistry::new("no-ffmpeg".into()));
        let factory = f.factory.clone().with_capture(Arc::clone(&registry));
        let token = registry.register(desktop_spec());
        registry.bind(&token, 10);
        let ended = |r: Result<Box<dyn ClipHandle>, Msg>| r.err().map(|e| e.key());
        let copy = capture_item(11, &token);
        assert_eq!(
            ended(factory.create(copy, 0.0, 0).await).as_deref(),
            Some("errors.capture_ended")
        );
        let viewer = QueueItem {
            added_by: AddedBy::Public,
            ..capture_item(10, &token)
        };
        assert_eq!(
            ended(factory.create(viewer, 0.0, 0).await).as_deref(),
            Some("errors.capture_ended")
        );
        assert_eq!(
            ended(f.factory.create(capture_item(10, &token), 0.0, 0).await).as_deref(),
            Some("errors.capture_ended"),
            "a factory without captures"
        );
        assert!(factory.prepare(capture_item(10, &token)).await.is_ok());
        registry.stop_all();
        assert_eq!(
            ended(factory.create(capture_item(10, &token), 0.0, 0).await).as_deref(),
            Some("errors.capture_ended")
        );
    }

    /// Opt-in (`VRCINEMA_CAPTURE_TEST=1`, Windows): the real desktop on air; Stop kills ffmpeg
    /// within a moment, the clip then ends as played (no error) and nothing counts as running.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_running_capture_stops_at_once_and_ends_as_played() {
        if std::env::var_os("VRCINEMA_CAPTURE_TEST").is_none() {
            eprintln!("skip: set VRCINEMA_CAPTURE_TEST=1 to capture this desktop");
            return;
        }
        let bin_dir = std::env::var_os("VRCINEMA_BIN_DIR").map(PathBuf::from);
        let find = |name: &str| {
            bin_dir
                .as_ref()
                .map(|d| d.join(format!("{name}.exe")))
                .filter(|p| p.is_file())
                .or_else(|| bin(name))
        };
        let (Some(ffmpeg), Some(ffprobe)) = (find("ffmpeg"), find("ffprobe")) else {
            eprintln!("skip: bin/ffmpeg missing");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let f = fixture(None, dir, ffmpeg.clone(), ffprobe);
        let registry = Arc::new(CaptureRegistry::new(ffmpeg));
        let factory = f.factory.clone().with_capture(Arc::clone(&registry));
        let token = registry.register(desktop_spec());
        registry.bind(&token, 10);
        let mut handle = factory
            .create(capture_item(10, &token), 0.0, 0)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(registry.running(), [10]);
        let mut segments = Vec::new();
        let start = Instant::now();
        while segments.is_empty() && start.elapsed() < Duration::from_secs(20) {
            segments.extend(handle.poll());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!segments.is_empty(), "{:?}", handle.error());
        let log = f.lines.lock().unwrap().join("\n");
        assert!(log.contains("Capture"), "{log}");
        registry.stop_all();
        let start = Instant::now();
        while !registry.running().is_empty() && start.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(registry.running().is_empty(), "ffmpeg was stopped");
        handle.poll();
        assert_eq!(handle.state(), SegmenterState::Done);
        assert!(handle.error().is_none());
        handle.dispose();
    }
}
