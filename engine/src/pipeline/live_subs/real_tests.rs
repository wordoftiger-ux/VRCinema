//! The real thing (`VRCINEMA_FFMPEG`: ffmpeg; `VRCINEMA_SUBS_OUT`: a scratch folder): a film
//! with a Polish SRT track served over HTTP at only twice its bitrate; the clip's ffmpeg with
//! the sidecar for ~20 s burns the right cue at known times while most of the file is still
//! unread, and a seek's clip (its own sidecar from the new position) burns a later cue. One
//! clip (ffmpeg and its sidecar) at a time; the server stops with the test (at most 110 s).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::config::VideoEncoder;
use crate::pipeline::ffmpeg_args::{ClipArgsOptions, ClipExtras, ReadRate, build_clip_args_ext};
use crate::pipeline::probe::{VideoInfo, VideoMode};
use crate::pipeline::segmenter::{ClipSegmenter, SegmenterState};
use crate::process::run_process;
use crate::resolver::StreamInput;

const FILM_S: u32 = 120;
const HEIGHT: u32 = 360;
const SRT: &str = "1\n00:00:03,000 --> 00:00:07,000\nPIERWSZY NAPIS\n\n\
    2\n00:00:11,000 --> 00:00:16,000\nDrugi napis jest znacznie dłuższy i na pewno zajmie dwie \
    linie obrazu, zażółć gęślą jaźń\n\n\
    3\n00:00:44,000 --> 00:00:52,000\nPO PRZEWINIĘCIU\n\n";

fn os(args: &[&str]) -> Vec<std::ffi::OsString> {
    args.iter().map(std::ffi::OsString::from).collect()
}

async fn ffmpeg_ok(ffmpeg: &Path, args: &[&str], secs: u64) {
    let out = run_process(ffmpeg, &os(args), Duration::from_secs(secs))
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(out.code, Some(0), "{}", out.stderr);
}

/// Serves `data` with ranges, each connection at `rate` bytes/s, and counts the furthest byte
/// sent. Stops after `life`.
async fn serve(data: Vec<u8>, rate: f64, furthest: Arc<AtomicU64>, life: Duration) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let data = Arc::new(data);
    tokio::spawn(tokio::time::timeout(life, async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(tokio::time::timeout(
                life,
                answer(sock, Arc::clone(&data), rate, Arc::clone(&furthest)),
            ));
        }
    }));
    port
}

async fn answer(
    mut sock: tokio::net::TcpStream,
    data: Arc<Vec<u8>>,
    rate: f64,
    furthest: Arc<AtomicU64>,
) {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let len = data.len() as u64;
    let range = head.lines().find_map(|l| {
        let r = l.strip_prefix("range: bytes=")?;
        let (a, b) = r.trim().split_once('-')?;
        let a: u64 = a.parse().ok()?;
        let b: u64 = b.parse().unwrap_or(len - 1).min(len - 1);
        Some((a, b))
    });
    let (from, to) = range.unwrap_or((0, len - 1));
    if from >= len {
        let _ = sock
            .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }
    let status = if range.is_some() {
        format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{len}\r\n")
    } else {
        "HTTP/1.1 200 OK\r\n".to_string()
    };
    let reply = format!(
        "{status}Content-Type: video/x-matroska\r\nAccept-Ranges: bytes\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        to - from + 1
    );
    if sock.write_all(reply.as_bytes()).await.is_err() {
        return;
    }
    let begun = tokio::time::Instant::now();
    let mut at = from;
    while at <= to {
        let end = (at + 16 * 1024).min(to + 1);
        if sock
            .write_all(&data[at as usize..end as usize])
            .await
            .is_err()
        {
            return;
        }
        furthest.fetch_max(end, Ordering::Relaxed);
        at = end;
        let due = Duration::from_secs_f64((at - from) as f64 / rate);
        tokio::time::sleep_until(begun + due).await;
    }
}

/// Bright pixels of the subtitle rows in the first frame of segment `n` (clip second `n`):
/// (upper line, lower line).
async fn bright_lines(
    ffmpeg: &Path,
    dir: &Path,
    n: u32,
    layout: &SubtitleLayout,
) -> (usize, usize) {
    let seg = dir
        .join(format!("seg_{n:05}.ts"))
        .to_string_lossy()
        .into_owned();
    let raw = dir.join(format!("frame_{n}.gray"));
    let raw_s = raw.to_string_lossy().into_owned();
    ffmpeg_ok(
        ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-i",
            &seg,
            "-frames:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            &raw_s,
        ],
        30,
    )
    .await;
    let pixels = std::fs::read(&raw).unwrap();
    let width = pixels.len() / HEIGHT as usize;
    let bottom_top = HEIGHT - layout.bottom_px - layout.font_px;
    let top_top = bottom_top - layout.line_px;
    let count = |rows: std::ops::Range<u32>| -> usize {
        rows.map(|y| {
            pixels[y as usize * width..(y as usize + 1) * width]
                .iter()
                .filter(|&&p| p > 215)
                .count()
        })
        .sum()
    };
    (
        count(top_top..bottom_top - 1),
        count(bottom_top..HEIGHT - layout.bottom_px + 3),
    )
}

struct Run {
    seg: Arc<ClipSegmenter>,
    subs: LiveSubsRun,
    dir: PathBuf,
}

fn start_clip(
    ffmpeg: &Path,
    dir: PathBuf,
    url: &str,
    start_at_s: f64,
    layout: &SubtitleLayout,
) -> Run {
    let _ = std::fs::remove_dir_all(&dir);
    prepare_files(&dir).unwrap();
    let input = StreamInput {
        url: url.into(),
        headers: Vec::new(),
        proxy: None,
    };
    let options = ClipArgsOptions {
        inputs: vec![input.clone()],
        input_format: None,
        mode: VideoMode::Transcode,
        info: VideoInfo {
            codec: "h264".into(),
            height: HEIGHT,
            pix_fmt: "yuv420p".into(),
            fps: 30.0,
            has_audio: true,
            duration_s: Some(f64::from(FILM_S)),
            ..VideoInfo::default()
        },
        encoder: VideoEncoder::Libx264,
        segment_seconds: 1,
        out_dir: dir.clone(),
        start_at_s,
        readrate: Some(ReadRate::new(1.5)),
        overlay: None,
        duration_limit_s: None,
    };
    let extras = ClipExtras {
        light: true,
        max_height: Some(HEIGHT),
        text_overlay: Some(layout.filter("../_fonts/arial.ttf")),
        ..ClipExtras::default()
    };
    let args = build_clip_args_ext(&options, &extras);
    let seg = Arc::new(ClipSegmenter::start(
        ffmpeg,
        args,
        dir.clone(),
        Some(dir.clone()),
    ));
    let subs = start(LiveSubsJob {
        ffmpeg: ffmpeg.to_path_buf(),
        sidecar: sidecar_args(&input, 0, start_at_s),
        dir: dir.clone(),
        layout: *layout,
        seg: Arc::clone(&seg),
        title: "test".into(),
        log: Some(Arc::new(|m: crate::i18n::Msg| eprintln!("log: {m}"))),
    });
    Run { seg, subs, dir }
}

async fn stop(run: &Run) {
    assert_eq!(
        run.seg.state(),
        SegmenterState::Running,
        "{:?}",
        run.seg.error().map(|e| e.to_string())
    );
    run.seg.kill();
    let _ = tokio::time::timeout(Duration::from_secs(10), run.seg.wait()).await;
    let began = std::time::Instant::now();
    while !run.subs.is_finished() && began.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(run.subs.is_finished(), "the sidecar ends with its clip");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs ffmpeg (VRCINEMA_FFMPEG) and a scratch folder (VRCINEMA_SUBS_OUT)"]
async fn live_subs_real_subtitles_burn_while_the_film_is_still_being_read() {
    let ffmpeg = PathBuf::from(std::env::var("VRCINEMA_FFMPEG").unwrap());
    let out = PathBuf::from(std::env::var("VRCINEMA_SUBS_OUT").unwrap());
    std::fs::create_dir_all(out.join("_fonts")).unwrap();
    std::fs::copy(
        "C:/Windows/Fonts/arial.ttf",
        out.join("_fonts").join("arial.ttf"),
    )
    .unwrap();
    let film = out.join("film.mkv");
    if !film.is_file() {
        std::fs::write(out.join("subs.srt"), SRT).unwrap();
        let src = format!(
            "testsrc=size=640x{HEIGHT}:rate=30:duration={FILM_S},hue=s=0,\
             eq=contrast=0.5:brightness=-0.2"
        );
        let sine = format!("sine=frequency=440:duration={FILM_S}");
        let srt = out.join("subs.srt").to_string_lossy().into_owned();
        let film_s = film.to_string_lossy().into_owned();
        ffmpeg_ok(
            &ffmpeg,
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &src,
                "-f",
                "lavfi",
                "-i",
                &sine,
                "-i",
                &srt,
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-b:v",
                "800k",
                "-maxrate",
                "800k",
                "-bufsize",
                "1600k",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-c:s",
                "srt",
                "-metadata:s:s:0",
                "language=pol",
                &film_s,
            ],
            120,
        )
        .await;
    }
    let data = std::fs::read(&film).unwrap();
    let size = data.len() as u64;
    let rate = 2.0 * size as f64 / f64::from(FILM_S);
    let furthest = Arc::new(AtomicU64::new(0));
    let port = serve(data, rate, Arc::clone(&furthest), Duration::from_secs(110)).await;
    let url = format!("http://127.0.0.1:{port}/film.mkv");
    let layout = SubtitleLayout::new(HEIGHT, false);

    // From the start, ~20 s.
    let a = start_clip(&ffmpeg, out.join("clip_a"), &url, 0.0, &layout);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let read = furthest.load(Ordering::Relaxed);
    let reached = a.seg.out_time_s().unwrap_or(0.0);
    eprintln!("clip a: out_time {reached}, read {read} of {size} bytes");
    stop(&a).await;
    assert!(
        reached > 17.0,
        "the clip got past the second cue: {reached}"
    );
    assert!(
        (read as f64) < 0.6 * size as f64,
        "the file was far from read: {read} of {size}"
    );
    let first = bright_lines(&ffmpeg, &a.dir, 5, &layout).await;
    let gap = bright_lines(&ffmpeg, &a.dir, 9, &layout).await;
    let second = bright_lines(&ffmpeg, &a.dir, 13, &layout).await;
    eprintln!("first {first:?}, gap {gap:?}, second {second:?}");
    assert!(first.1 > 40 && first.0 < 5, "one line at 5 s: {first:?}");
    assert!(gap.0 < 5 && gap.1 < 5, "nothing between the cues: {gap:?}");
    assert!(
        second.0 > 40 && second.1 > 40,
        "two lines at 13 s: {second:?}"
    );

    // A seek to 40 s: a new clip with its own sidecar from there.
    let b = start_clip(&ffmpeg, out.join("clip_b"), &url, 40.0, &layout);
    tokio::time::sleep(Duration::from_secs(12)).await;
    eprintln!("clip b: out_time {:?}", b.seg.out_time_s());
    stop(&b).await;
    let before = bright_lines(&ffmpeg, &b.dir, 2, &layout).await;
    let third = bright_lines(&ffmpeg, &b.dir, 9, &layout).await;
    eprintln!("before {before:?}, third {third:?}");
    assert!(before.1 < 5, "nothing at 42 s: {before:?}");
    assert!(third.1 > 40 && third.0 < 5, "the cue at 49 s: {third:?}");
}
