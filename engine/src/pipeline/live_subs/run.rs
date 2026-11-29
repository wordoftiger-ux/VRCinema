//! The sidecar: one more ffmpeg reading only the chosen subtitle stream from the clip's source,
//! from the clip's position on, its cues on a pipe; and the task drawing them, which writes the
//! cue of the clip's current time into the files the clip's `drawtext` re-reads.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;

use super::cues::{CueFormat, CueParser, CueTimeline};
use super::fonts::{Script, script_of, slot_for};
use super::layout::{BOTTOM_FILE, SubtitleLayout, TOP_FILE, slot_files};
use crate::config::VideoEncoder;
use crate::i18n::Msg;
use crate::pipeline::clip_factory::SharedLogFn;
use crate::pipeline::ffmpeg_args::input_options;
use crate::pipeline::segmenter::{ClipSegmenter, SegmenterState};
use crate::pipeline::ticker::TickerText;
use crate::redact::redact_urls;
use crate::resolver::StreamInput;

/// The sidecar starts this much before the clip, so a cue already on screen at the clip's
/// start is read too.
pub const PREROLL_S: f64 = 2.0;
/// The sidecar reads at twice real time (the clip at most 1.5×), after a first minute at
/// once: it stays ahead of the picture without reading the whole source at the network's pace.
pub const SIDECAR_READRATE: f64 = 2.0;
pub const SIDECAR_BURST_S: f64 = 60.0;
/// How often the drawn text is brought up to date.
const REFRESH: Duration = Duration::from_millis(50);
/// How far the filters are from the time ffmpeg's progress reports (seconds of film; the
/// text of progress time + this is drawn). Measured on the real clip path
/// (`live_subs_real_lead_is_measured`, 30 fps, no initial burst): with no lead the text came
/// 10.6 to 11.3 frames *early* on libx264 and on h264_nvenc alike, at 1.5× and at 1× (the
/// reported time runs ahead of the picture being filtered, by about 0.36 s whatever the
/// encoder), so the lead is negative; with it the cues land within ±3 frames.
pub fn filter_lead_s(encoder: VideoEncoder) -> f64 {
    match encoder {
        VideoEncoder::Libx264 => LEAD_LIBX264_S,
        VideoEncoder::H264Nvenc => LEAD_NVENC_S,
        // Not measured here (no such card): taken as NVENC's, which matched libx264's.
        VideoEncoder::H264Qsv | VideoEncoder::H264Amf | VideoEncoder::H264Vaapi => LEAD_NVENC_S,
    }
}
const LEAD_LIBX264_S: f64 = -0.36;
const LEAD_NVENC_S: f64 = -0.36;
/// The clip's progress period while it draws live subtitles (`-stats_period`).
pub const PROGRESS_PERIOD_S: &str = "0.25";
/// Between two progress reports the time is carried on at the rate of the last ones, at
/// most this long.
const MAX_EXTRAPOLATION_S: f64 = 0.6;
/// The last error line of the sidecar kept (bytes).
const STDERR_KEEP: usize = 2048;

/// The sidecar's arguments, and how its times map onto the clip's: clip second = cue second −
/// `shift_s`.
#[derive(Debug, Clone, PartialEq)]
pub struct Sidecar {
    pub args: Vec<OsString>,
    pub shift_s: f64,
    /// The source is a web address (not a file or this app's torrent route): the sidecar is
    /// a second reader of it, which some hosts refuse (logged as such).
    pub web_source: bool,
}

/// The sidecar for text subtitle stream `index` (`0:s:<index>`) of `input` (a file, an HTTP
/// address through the viewer's egress proxy when it has one, or this app's torrent route) for
/// a clip starting at film second `start_at_s`. Its cues come out as ASS on stdout, each one
/// as soon as it is read.
pub fn sidecar_args(input: &StreamInput, index: u32, start_at_s: f64) -> Sidecar {
    sidecar_args_offset(input, index, start_at_s, 0.0)
}

/// [`sidecar_args`] with the owner's sync offset (`offset_s`, positive: later): the cue
/// timeline is moved by it (and, for a later one, read that much further back so the cue on
/// screen at the clip's start is there).
pub fn sidecar_args_offset(
    input: &StreamInput,
    index: u32,
    start_at_s: f64,
    offset_s: f64,
) -> Sidecar {
    let start_at_s = if start_at_s.is_finite() {
        start_at_s.max(0.0)
    } else {
        0.0
    };
    let offset_s = if offset_s.is_finite() { offset_s } else { 0.0 };
    let from = (start_at_s - PREROLL_S - offset_s.max(0.0)).max(0.0);
    let mut args: Vec<OsString> = ["-hide_banner", "-loglevel", "error", "-nostdin"]
        .iter()
        .map(OsString::from)
        .collect();
    args.extend(input_options(input));
    if from > 0.0 {
        args.push("-ss".into());
        args.push(format!("{from:.3}").into());
    }
    for a in [
        "-readrate",
        &SIDECAR_READRATE.to_string(),
        "-readrate_initial_burst",
        &SIDECAR_BURST_S.to_string(),
        "-i",
    ] {
        args.push(a.into());
    }
    args.push((&input.url).into());
    for a in [
        "-map",
        &format!("0:s:{index}"),
        "-c:s",
        "ass",
        "-f",
        "ass",
        "-ignore_readorder",
        "1",
        "-flush_packets",
        "1",
        "pipe:1",
    ] {
        args.push(a.into());
    }
    Sidecar {
        args,
        shift_s: start_at_s - from - offset_s,
        web_source: is_web_source(&input.url),
    }
}

/// `url` is an http(s) address of another computer (this app's own routes, such as the
/// torrent one, are on the loopback address).
pub fn is_web_source(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && match u.host() {
                Some(url::Host::Domain(d)) => !d.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
                None => false,
            }
    })
}

/// The clip's current output time from ffmpeg's progress reports (`out_time`, every
/// [`PROGRESS_PERIOD_S`]): between two reports it runs on at the rate of the last two (at
/// most [`MAX_EXTRAPOLATION_S`]), and it never goes back.
#[derive(Debug, Clone)]
pub struct ClipClock {
    last: Option<(f64, Instant)>,
    rate: f64,
    shown: f64,
}

impl Default for ClipClock {
    fn default() -> Self {
        Self {
            last: None,
            rate: 1.0,
            shown: 0.0,
        }
    }
}

impl ClipClock {
    /// The time at `now`, the latest report being `out_time`.
    pub fn observe(&mut self, out_time: Option<f64>, now: Instant) -> f64 {
        if let Some(t) = out_time.filter(|t| t.is_finite()) {
            match self.last {
                Some((prev, _)) if prev == t => {}
                Some((prev, at)) => {
                    let dt = now.saturating_duration_since(at).as_secs_f64();
                    if dt > 0.02 {
                        self.rate = ((t - prev) / dt).clamp(0.0, 20.0);
                    }
                    self.last = Some((t, now));
                }
                None => self.last = Some((t, now)),
            }
        }
        let estimate = self.last.map_or(0.0, |(t, at)| {
            let since = now
                .saturating_duration_since(at)
                .as_secs_f64()
                .min(MAX_EXTRAPOLATION_S);
            t + since * self.rate
        });
        self.shown = self.shown.max(estimate);
        self.shown
    }
}

/// Puts `lines` (`[top, bottom]`) into the clip folder's text files (overwritten in place:
/// see [`TickerText::write_in_place`]; on Windows a file renamed over one ffmpeg reads makes
/// its read fail now and then). A single frame may show the new lower line with the old
/// upper one.
pub fn write_lines(dir: &Path, lines: &[String; 2]) -> std::io::Result<()> {
    TickerText::write_in_place(&dir.join(BOTTOM_FILE), &lines[1])?;
    TickerText::write_in_place(&dir.join(TOP_FILE), &lines[0])
}

/// [`write_lines`] into the text files of font slot `slot` ([`slot_files`]).
pub fn write_slot(dir: &Path, slot: usize, lines: &[String; 2]) -> std::io::Result<()> {
    let (top, bottom) = slot_files(slot);
    TickerText::write_in_place(&dir.join(bottom), &lines[1])?;
    TickerText::write_in_place(&dir.join(top), &lines[0])
}

/// What a running clip's live subtitles need.
pub struct LiveSubsJob {
    pub ffmpeg: PathBuf,
    pub sidecar: Sidecar,
    /// The clip's folder (ffmpeg's working folder, where the text files are).
    pub dir: PathBuf,
    pub layout: SubtitleLayout,
    /// The clip's ffmpeg: its progress is the clock, its end the end of the sidecar.
    pub seg: Arc<ClipSegmenter>,
    pub title: String,
    /// Added to the clip's progress time to get the time of the frame being filtered
    /// ([`filter_lead_s`]; negative: behind).
    pub lead_s: f64,
    /// The script of each font slot of the clip's filters, the default font's first
    /// ([`super::fonts::slot_scripts`]); a cue goes to the slot of its script.
    pub scripts: Vec<Script>,
    pub log: Option<SharedLogFn>,
}

/// The live subtitles of one clip; stopping it (or dropping it) ends the sidecar.
pub struct LiveSubsRun {
    task: tokio::task::JoinHandle<()>,
}

impl LiveSubsRun {
    pub fn stop(&self) {
        self.task.abort();
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for LiveSubsRun {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Creates the clip folder with the two text files, empty: they must exist before the clip's
/// ffmpeg starts (drawtext opens them when it is set up).
pub fn prepare_files(dir: &Path) -> std::io::Result<()> {
    prepare_slots(dir, 1)
}

/// [`prepare_files`] for `slots` font slots.
pub fn prepare_slots(dir: &Path, slots: usize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    (0..slots.max(1)).try_for_each(|slot| write_slot(dir, slot, &[String::new(), String::new()]))
}

/// Starts the sidecar and the task drawing its cues (inside a tokio runtime).
pub fn start(job: LiveSubsJob) -> LiveSubsRun {
    LiveSubsRun {
        task: tokio::spawn(run(job)),
    }
}

/// Everything `reader` brings, in pieces, until its end.
fn pieces<R>(mut reader: R) -> tokio::sync::mpsc::Receiver<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 || tx.send(buf[..n].to_vec()).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// The last [`STDERR_KEEP`] bytes `reader` brings, as text.
async fn tail_of<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> String {
    let mut kept = Vec::new();
    let mut buf = [0u8; 1024];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        kept.extend_from_slice(&buf[..n]);
        if kept.len() > STDERR_KEEP {
            kept.drain(..kept.len() - STDERR_KEEP);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

async fn run(job: LiveSubsJob) {
    let log = |msg: Msg| {
        if let Some(log) = &job.log {
            log(msg);
        }
    };
    let failed = |error: Msg| {
        Msg::new("log.subtitles_failed")
            .arg("title", &job.title)
            .arg_msg("error", error)
    };
    let mut command = crate::process::command(&job.ffmpeg);
    command
        .args(&job.sidecar.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match crate::process::spawn(&mut command) {
        Ok(child) => child,
        Err(e) => {
            log(failed(Msg::text(e)));
            return;
        }
    };
    let mut output = child.stdout.take().map(pieces);
    let mut stderr = child.stderr.take().map(|err| tokio::spawn(tail_of(err)));
    let mut parser = CueParser::new(CueFormat::Ass);
    let mut timeline = CueTimeline::default();
    let mut clock = ClipClock::default();
    let mut shown = vec![[String::new(), String::new()]; job.scripts.len().max(1)];
    let mut read_any = false;
    let mut write_reported = false;
    let mut tick = tokio::time::interval(REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let shift = job.sidecar.shift_s;
    loop {
        tokio::select! {
            piece = async {
                match output.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let cues = match piece {
                    Some(bytes) => parser.push(&bytes),
                    None => {
                        output = None;
                        let cues = parser.finish();
                        let ok = child.wait().await.is_ok_and(|s| s.success());
                        let tail = match stderr.take() {
                            Some(task) => task.await.unwrap_or_default(),
                            None => String::new(),
                        };
                        // A stream without more cues ends quietly; a source the sidecar could
                        // not read is logged (the film airs without its subtitles).
                        if !ok && !read_any && cues.is_empty() {
                            let line = tail.trim().lines().next_back().unwrap_or("ffmpeg");
                            let detail =
                                Msg::error("source_message").arg("detail", redact_urls(line));
                            // A web source is read twice (the clip and the sidecar); a host
                            // that allows one connection per link refuses the second.
                            log(if job.sidecar.web_source {
                                Msg::new("log.subtitles_second_reader_refused")
                                    .arg("title", &job.title)
                                    .arg_msg("error", detail)
                            } else {
                                failed(detail)
                            });
                        }
                        cues
                    }
                };
                for mut cue in cues {
                    read_any = true;
                    cue.start_s -= shift;
                    cue.end_s -= shift;
                    timeline.add(cue);
                }
            }
            _ = tick.tick() => {
                if job.seg.state() != SegmenterState::Running {
                    break;
                }
                let t = clock.observe(job.seg.out_time_s(), Instant::now()) + job.lead_s;
                timeline.forget_before(t - 10.0);
                let text = timeline.text_at(t);
                let slot = slot_for(script_of(&text), &job.scripts).min(shown.len() - 1);
                let mut wanted = vec![[String::new(), String::new()]; shown.len()];
                wanted[slot] = job.layout.lines(&text);
                // The slots that change, the emptied ones first.
                let mut changes: Vec<(usize, [String; 2])> = wanted
                    .iter()
                    .enumerate()
                    .filter(|(i, w)| *w != &shown[*i])
                    .map(|(i, w)| (i, w.clone()))
                    .collect();
                changes.sort_by_key(|(i, _)| *i == slot);
                if !changes.is_empty() {
                    let dir = job.dir.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        changes
                            .iter()
                            .try_for_each(|(i, lines)| write_slot(&dir, *i, lines))
                    })
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
                    match result {
                        Ok(()) => shown = wanted,
                        Err(e) if !write_reported => {
                            write_reported = true;
                            log(failed(Msg::text(e)));
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }
    let _ = child.start_kill();
}
