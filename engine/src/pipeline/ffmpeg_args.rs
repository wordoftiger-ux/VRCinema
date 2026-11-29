//! ffmpeg argument construction. Port of `src/pipeline/ffmpegArgs.ts`.

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{PoisonError, RwLock};

use crate::config::VideoEncoder;
use crate::pipeline::probe::{VideoInfo, VideoMode};
use crate::resolver::types::StreamInput;

pub const VIDEO_BITRATE: &str = "6M";
pub const MAX_HEIGHT: u32 = 1080;
pub const MAX_FPS: u32 = 30;
/// The automatic height cap of a converted picture in the light profile ([`light_profile`]).
pub const LIGHT_MAX_HEIGHT: u32 = 720;
/// The heights the owner can cap the output at (Settings → Advanced); 0 is automatic.
pub const MAX_HEIGHT_CHOICES: [u32; 4] = [0, 1080, 720, 480];

/// A computer without any hardware H.264 encoder by design (aarch64 Linux, e.g. a Raspberry Pi
/// 5): converting on its processor needs the light profile.
pub const LOW_POWER_PLATFORM: bool = cfg!(all(target_os = "linux", target_arch = "aarch64"));

/// The light profile: a low-power platform converting on its processor (libx264). Converted
/// pictures get the `superfast` preset, 3 Mbit/s by default and at most 720 lines by default.
pub fn light_profile(encoder: VideoEncoder) -> bool {
    LOW_POWER_PLATFORM && encoder == VideoEncoder::Libx264
}

/// The height caps `(converted, copied)` of the `maxHeight` setting: automatic (0) is 1080 for
/// both, except a converted picture in the light profile (720; a film that can be copied still
/// is, copying costs nothing); a chosen height caps every film (a taller one is converted).
pub fn height_caps(setting: u32, light: bool) -> (u32, u32) {
    match setting {
        0 if light => (LIGHT_MAX_HEIGHT, MAX_HEIGHT),
        0 => (MAX_HEIGHT, MAX_HEIGHT),
        h => (h.min(MAX_HEIGHT), h.min(MAX_HEIGHT)),
    }
}

/// The VA-API render node every converting ffmpeg uses (empty: the default one); set wherever
/// the live configuration is applied (`LiveSettings`).
static VAAPI_DEVICE: RwLock<String> = RwLock::new(String::new());

pub fn set_vaapi_device(device: &str) {
    *VAAPI_DEVICE.write().unwrap_or_else(PoisonError::into_inner) = device.trim().to_string();
}

/// The VA-API render node (`VAAPI_DEVICE`, the app setting, else `/dev/dri/renderD128`).
pub fn vaapi_device() -> String {
    let device = VAAPI_DEVICE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if device.is_empty() {
        crate::config::DEFAULT_VAAPI_DEVICE.to_string()
    } else {
        device
    }
}

/// How an HDR picture is tonemapped to SDR BT.709 (tested once per process, see
/// `tools::encoder::detect_hdr_path`): on the graphics card through Vulkan (libplacebo), through
/// CUDA decoding and OpenCL tonemapping, or on the processor ([`TONEMAP`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdrPath {
    Vulkan,
    CudaOpencl,
    #[default]
    Cpu,
}

impl HdrPath {
    pub const GPU: [HdrPath; 2] = [HdrPath::Vulkan, HdrPath::CudaOpencl];

    pub fn as_str(self) -> &'static str {
        match self {
            HdrPath::Vulkan => "vulkan",
            HdrPath::CudaOpencl => "cuda+opencl",
            HdrPath::Cpu => "cpu",
        }
    }

    /// The options put right before the source's `-i` (the decoder on the graphics card).
    pub fn input_args(self) -> &'static [&'static str] {
        match self {
            HdrPath::Vulkan => &[
                "-init_hw_device",
                "vulkan=vk",
                "-hwaccel",
                "vulkan",
                "-hwaccel_output_format",
                "vulkan",
            ],
            HdrPath::CudaOpencl => &[
                "-init_hw_device",
                "opencl=ocl",
                "-filter_hw_device",
                "ocl",
                "-hwaccel",
                "cuda",
                "-hwaccel_output_format",
                "cuda",
            ],
            HdrPath::Cpu => &[],
        }
    }

    /// The filters that tonemap the decoded HDR picture to BT.709 at TV range and scale it to
    /// at most `max_height` lines (aspect kept), ending in software `yuv420p` frames; `None` on
    /// the processor.
    pub fn filter(self, max_height: u32) -> Option<String> {
        match self {
            HdrPath::Vulkan => Some(format!(
                "libplacebo=w=-2:h='min({max_height},ih)':colorspace=bt709:\
                 color_primaries=bt709:color_trc=bt709:range=tv:tonemapping=hable:\
                 format=yuv420p,hwdownload,format=yuv420p"
            )),
            HdrPath::CudaOpencl => Some(format!(
                "scale_cuda=w=-2:h='min({max_height},ih)':format=p010le,hwdownload,\
                 format=p010le,hwupload,tonemap_opencl=tonemap=hable:desat=0:t=bt709:\
                 m=bt709:p=bt709:r=tv:format=nv12,hwdownload,format=nv12,format=yuv420p"
            )),
            HdrPath::Cpu => None,
        }
    }

    fn code(self) -> u8 {
        match self {
            HdrPath::Cpu => 0,
            HdrPath::Vulkan => 1,
            HdrPath::CudaOpencl => 2,
        }
    }
}

/// The HDR path of every converting ffmpeg (set once the test ran; the processor until then).
static HDR_PATH: AtomicU8 = AtomicU8::new(0);

pub fn set_hdr_path(path: HdrPath) {
    HDR_PATH.store(path.code(), Ordering::Relaxed);
}

pub fn hdr_path() -> HdrPath {
    match HDR_PATH.load(Ordering::Relaxed) {
        1 => HdrPath::Vulkan,
        2 => HdrPath::CudaOpencl,
        _ => HdrPath::Cpu,
    }
}

/// The software picture handed to the VA-API encoder: NV12 uploaded to the GPU. Always the last
/// filters, after every software filter (scale, letterbox, subtitles, ticker, fades).
pub const VAAPI_UPLOAD: &str = "format=nv12,hwupload";

/// A portrait picture (already scaled to its output height) centred in a 16:9 frame of the same
/// height, black bars left and right (an even width; ffmpeg aligns `x` to the chroma grid).
pub const LETTERBOX: &str = "pad=w='trunc(ih*16/9/2)*2':h=ih:x='(ow-iw)/2':y=0:color=black";

pub const AUDIO_ARGS: [&str; 8] = ["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"];
/// Audio follows its timestamps (a source with gaps or drift gets silence or a stretch), so it
/// stays in step with the picture across a whole film.
pub const AUDIO_FILTER: &str = "aresample=async=1";

/// The one H.264 level of every converted film (High profile).
pub const H264_LEVEL: &str = "4.1";

/// BT.709 tags of every converted picture (the matrix itself is converted to it as well).
pub const BT709_TAGS: [&str; 8] = [
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
    "-colorspace",
    "bt709",
    "-color_range",
    "tv",
];

/// Interlaced frames (only those) become progressive ones.
pub const DEINTERLACE: &str = "bwdif=mode=send_frame:parity=auto:deint=interlaced";

/// HDR (PQ or HLG) to SDR BT.709: linear light, BT.709 primaries, Hable tonemapping, back to
/// the BT.709 transfer and matrix at TV range (zimg, in every ffmpeg the program uses).
pub const TONEMAP: &str = "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
     tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

/// The constant frame rate of a converted film: the source's (common NTSC rates exactly), at
/// most [`MAX_FPS`]; 30 when the source does not say.
pub fn output_fps(fps: f64) -> String {
    if fps.is_nan() || fps <= 0.0 || fps > f64::from(MAX_FPS) + 0.5 {
        return MAX_FPS.to_string();
    }
    for (rate, exact) in [(23.976, "24000/1001"), (29.97, "30000/1001")] {
        if (fps - rate).abs() < 0.01 {
            return exact.to_string();
        }
    }
    let rounded = (fps * 1000.0).round() / 1000.0;
    rounded.to_string()
}

/// The pace a source is read at, relative to real time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReadRate {
    pub rate: f64,
    /// Seconds of the source read at once before the pace applies.
    pub initial_burst_s: f64,
    /// The pace while the reading is behind its schedule (after a stall); `None`: ffmpeg's
    /// default (1.05×).
    pub catchup: Option<f64>,
}

/// The initial burst of a source read at a pace.
pub const INITIAL_BURST_S: f64 = 20.0;

impl ReadRate {
    /// `rate` with the usual initial burst and no catch-up of its own.
    pub const fn new(rate: f64) -> Self {
        Self {
            rate,
            initial_burst_s: INITIAL_BURST_S,
            catchup: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClipArgsOptions {
    pub inputs: Vec<StreamInput>,
    /// Input format, e.g. "lavfi" for synthetic sources.
    pub input_format: Option<String>,
    pub mode: VideoMode,
    pub info: VideoInfo,
    pub encoder: VideoEncoder,
    pub segment_seconds: u32,
    pub out_dir: std::path::PathBuf,
    /// Resume from this second (0 = from the start).
    pub start_at_s: f64,
    /// The pace the source is read at; `None` = unlimited.
    pub readrate: Option<ReadRate>,
    /// Filters drawn on the converted picture after scaling (the info ticker, see
    /// `ticker::overlay_filter`); ignored when the video is copied.
    pub overlay: Option<String>,
    /// Stop after this many seconds of output (the film's out point); `None`: to the end.
    pub duration_limit_s: Option<f64>,
}

fn is_network(url: &str) -> bool {
    let lower = url.as_bytes();
    let starts = |p: &[u8]| lower.len() >= p.len() && lower[..p.len()].eq_ignore_ascii_case(p);
    starts(b"http://") || starts(b"https://")
}

/// Appends plain string arguments.
fn push_all(args: &mut Vec<OsString>, items: &[&str]) {
    args.extend(items.iter().map(OsString::from));
}

/// The protocols an address input may use: HTTP(S) and what it runs on, and `crypto` for an
/// encrypted HLS stream. Never `file`, `concat`, `data` or the like, which a playlist or a
/// redirect could otherwise name (a playlist served from the network is read by ffmpeg's
/// HLS/DASH demuxers, which need no protocol of their own).
pub const NETWORK_PROTOCOLS: &str = "http,https,tcp,tls,crypto";

/// [`NETWORK_PROTOCOLS`] of an input fetched through the egress guard: `https` then runs over
/// a `CONNECT` tunnel (ffmpeg's `httpproxy` protocol).
pub const PROXIED_PROTOCOLS: &str = "http,https,tcp,tls,crypto,httpproxy";

/// The protocols of a disk file (a library or a viewer's file, a download): the file alone.
pub const FILE_PROTOCOLS: &str = "file";

/// An input given by a header that is a credential (the owner's pixeldrain key): only a
/// binary container is read, never a playlist that would send the header to other hosts.
fn sends_credentials(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, _)| {
        ["authorization", "cookie", "proxy-authorization"]
            .iter()
            .any(|c| k.trim().eq_ignore_ascii_case(c))
    })
}

/// A header pair ffmpeg may send: no line break or other control character in it (it would
/// add headers of its own to every request).
fn safe_header(name: &str, value: &str) -> bool {
    !name.trim().is_empty()
        && !name.contains(':')
        && !name.chars().chain(value.chars()).any(char::is_control)
}

/// Input options shared by ffmpeg and ffprobe: the protocols this kind of input may use,
/// reconnecting and HTTP headers (and, for a viewer's file, its container).
pub fn input_options(input: &StreamInput) -> Vec<OsString> {
    let mut args = Vec::new();
    let network = is_network(&input.url);
    let proxy = input.proxy.as_deref().filter(|p| network && !p.is_empty());
    let protocols = if proxy.is_some() {
        PROXIED_PROTOCOLS
    } else if network {
        NETWORK_PROTOCOLS
    } else if input.url.starts_with("pipe:") {
        "pipe"
    } else {
        FILE_PROTOCOLS
    };
    push_all(&mut args, &["-protocol_whitelist", protocols]);
    if let Some(proxy) = proxy {
        // Every connection (redirects, playlist segments included) goes through the guard.
        push_all(&mut args, &["-http_proxy", proxy]);
    }
    if !network && let Some(demuxer) = crate::uploads::stored_demuxer(Path::new(&input.url)) {
        push_all(&mut args, &["-f", demuxer]);
    }
    if network && sends_credentials(&input.headers) {
        push_all(
            &mut args,
            &["-format_whitelist", &crate::uploads::demuxer_list()],
        );
    }
    if network {
        push_all(
            &mut args,
            &[
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-reconnect_on_network_error",
                "1",
                "-reconnect_delay_max",
                "5",
                "-rw_timeout",
                "20000000",
            ],
        );
    }
    let lines: String = input
        .headers
        .iter()
        .filter(|(k, v)| safe_header(k, v))
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    if !lines.is_empty() {
        args.push("-headers".into());
        args.push(lines.into());
    }
    args
}

/// The encoder and its rate control. The GPU encoders turn the forced key frames (every
/// segment, see [`build_clip_args`]) into IDR frames: the segmenter cuts only at those, and
/// without it the segments follow the encoder's own GOP (10 s with h264_nvenc).
pub fn encoder_args(encoder: VideoEncoder) -> Vec<OsString> {
    encoder_args_with(encoder, &RateLimit::default())
}

/// The bitrate of a converted picture: its target, peak (`-maxrate`) and buffer (`-bufsize`),
/// in kbit/s. The default is the channel's usual 6M / 6M / 12M.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimit {
    pub peak_kbps: u32,
    pub buffer_kbits: u32,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            peak_kbps: 6000,
            buffer_kbits: 12000,
        }
    }
}

impl RateLimit {
    /// The automatic bitrate of the light profile: 3M / 3M / 6M.
    pub const LIGHT: Self = Self {
        peak_kbps: 3000,
        buffer_kbits: 6000,
    };

    /// From Settings → Advanced: `peak_mbps` 0 is automatic (6), the buffer is seconds of the peak.
    pub fn from_settings(peak_mbps: f64, buffer_s: f64) -> Self {
        let peak = if peak_mbps > 0.0 { peak_mbps } else { 6.0 };
        let peak_kbps = (peak * 1000.0).round() as u32;
        Self {
            peak_kbps,
            buffer_kbits: (f64::from(peak_kbps) * buffer_s).round() as u32,
        }
    }

    /// `-b:v`, `-maxrate`, `-bufsize` (the target never above the usual 6M nor the peak).
    fn values(self) -> [String; 3] {
        if self == Self::default() {
            return [VIDEO_BITRATE.into(), VIDEO_BITRATE.into(), "12M".into()];
        }
        let kbps = |v: u32| format!("{v}k");
        [
            kbps(self.peak_kbps.min(6000)),
            kbps(self.peak_kbps),
            kbps(self.buffer_kbits.max(1)),
        ]
    }
}

/// [`encoder_args`] with the bitrate of `rate`.
pub fn encoder_args_with(encoder: VideoEncoder, rate: &RateLimit) -> Vec<OsString> {
    encoder_args_ext(encoder, rate, false)
}

/// [`encoder_args_with`]; `light`: libx264 with the `superfast` preset (the light profile).
pub fn encoder_args_ext(encoder: VideoEncoder, rate: &RateLimit, light: bool) -> Vec<OsString> {
    let mut args = Vec::new();
    match encoder {
        VideoEncoder::H264Nvenc => push_all(
            &mut args,
            &[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-profile:v",
                "high",
                "-level",
                H264_LEVEL,
                "-rc",
                "cbr",
                "-forced-idr",
                "1",
            ],
        ),
        VideoEncoder::H264Qsv => push_all(
            &mut args,
            &[
                "-c:v",
                "h264_qsv",
                "-preset",
                "faster",
                "-profile:v",
                "high",
                "-forced_idr",
                "1",
            ],
        ),
        VideoEncoder::H264Amf => push_all(
            &mut args,
            &[
                "-c:v",
                "h264_amf",
                "-quality",
                "speed",
                "-profile:v",
                "high",
                "-level",
                H264_LEVEL,
                "-rc",
                "cbr",
                "-forced_idr",
                "1",
            ],
        ),
        // h264_vaapi makes a forced key frame an IDR frame by itself.
        VideoEncoder::H264Vaapi => push_all(
            &mut args,
            &[
                "-c:v",
                "h264_vaapi",
                "-profile:v",
                "high",
                "-level",
                H264_LEVEL,
                "-rc_mode",
                "CBR",
            ],
        ),
        VideoEncoder::Libx264 => push_all(
            &mut args,
            &[
                "-c:v",
                "libx264",
                "-preset",
                if light { "superfast" } else { "veryfast" },
                "-profile:v",
                "high",
                "-level:v",
                H264_LEVEL,
                "-sc_threshold",
                "0",
            ],
        ),
    }
    let [target, peak, buffer] = rate.values();
    push_all(
        &mut args,
        &["-b:v", &target, "-maxrate", &peak, "-bufsize", &buffer],
    );
    args
}

/// Settings → Advanced applied to one clip (spec `2026-11-06-advanced-design.md`); the default
/// changes nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClipExtras {
    /// Fade the picture and the sound in from the clip's start (seconds).
    pub fade_in_s: Option<f64>,
    /// Fade out: `(start, length)` in seconds of the clip.
    pub fade_out: Option<(f64, f64)>,
    /// The bitrate of a converted picture (`None`: the usual one).
    pub rate: Option<RateLimit>,
    /// Normalise the loudness to this target (LUFS).
    pub loudness_target: Option<i32>,
    /// Burn in this subtitle file (a name in ffmpeg's working folder, the clip folder); the
    /// second value is the film second the clip starts at less the owner's sync offset (the
    /// subtitles' clock is shifted by it).
    pub subtitles: Option<(String, f64)>,
    /// The highest height of a converted picture (`None`: [`MAX_HEIGHT`]).
    pub max_height: Option<u32>,
    /// The light profile ([`light_profile`]): libx264 `superfast` and, without a peak limit of
    /// the owner, [`RateLimit::LIGHT`].
    pub light: bool,
    /// An audio-only source: the filters that make its picture from `[0:a:0]` (see
    /// `audio_visual::clip_graph`; its last output unlabelled). The picture then takes the
    /// converted chain (cap, ticker, fades, VA-API upload) in `-filter_complex`; ignored when
    /// the video is copied.
    pub audio_visual: Option<String>,
    /// Options of each input (by its index) put right before its `-i`: a capture's device
    /// format and options (`-f gdigrab -framerate 30`). Inputs without an entry get none.
    pub input_args: Vec<Vec<String>>,
    /// The first filters of a converted picture, before every other one (a capture's fit into
    /// its 16:9 box); ignored when the video is copied.
    pub pre_filter: Option<String>,
    /// Tonemap an HDR picture on the processor even when the graphics card can (a retry of
    /// the film: a source its decoder cannot handle still plays).
    pub cpu_hdr: bool,
    /// The audio stream of the source played (`0:a:<n>`; 0: the first). Ignored when the
    /// sound comes from a second input or is silence.
    pub audio_stream: u32,
    /// Burn in the picture subtitles (PGS, DVD, DVB) of this subtitle stream of the source
    /// (`0:s:<n>`), laid over the converted picture once it is software frames at its output
    /// size; ignored when the video is copied or the picture is made from the sound.
    pub image_subtitle: Option<u32>,
    /// The film's own text subtitles drawn live (`live_subs::SubtitleLayout::filter`: drawtext
    /// re-reading text files in ffmpeg's working folder, the clip folder), where file
    /// subtitles go; the progress is then reported more often (the text follows it).
    /// Ignored when the video is copied.
    pub text_overlay: Option<String>,
}

/// The overlay of picture subtitle stream `index` on the picture labelled `[v]`, its canvas
/// (the source's size) scaled like the picture was (`scale`: output height over source
/// height), centred at the bottom; the result labelled `[vs]`.
pub fn image_subtitle_graph(index: u32, scale: Option<f64>) -> String {
    let fit = scale
        .filter(|f| f.is_finite() && *f > 0.0 && (*f - 1.0).abs() > 1e-6)
        .map(|f| format!("scale=w='trunc(iw*{f:.6})':h='trunc(ih*{f:.6})',"))
        .unwrap_or_default();
    format!(
        "[0:s:{index}]{fit}format=yuva420p[sub];\
         [v][sub]overlay=x='(W-w)/2':y='H-h':eof_action=pass:format=yuv420,format=yuv420p[vs]"
    )
}

/// The fades of a clip of `length_s` seconds (`None`: unknown, a live stream): fade-in always,
/// fade-out when the end is known; nothing when the clip is shorter than three fades.
pub fn clip_fades(fade_s: f64, length_s: Option<f64>) -> (Option<f64>, Option<(f64, f64)>) {
    if fade_s.is_nan() || fade_s <= 0.0 {
        return (None, None);
    }
    match length_s {
        None => (Some(fade_s), None),
        Some(len) if len.is_finite() && len >= 3.0 * fade_s => {
            (Some(fade_s), Some((len - fade_s, fade_s)))
        }
        Some(_) => (None, None),
    }
}

/// The loudness chain: capped normalisation (at most +12 dB, ×3.98), then a limiter at
/// −1.5 dBFS run at 4× the sample rate (close to a true-peak limit), back to 48 kHz.
pub fn loudness_filter(target_lufs: i32) -> String {
    let rms = 10f64.powf(f64::from(target_lufs) / 20.0);
    format!(
        "dynaudnorm=f=250:g=15:p=0.95:m=3.98:r={rms:.4},aresample=192000,\
         alimiter=limit=0.841:attack=1:release=50:level=false,aresample=48000"
    )
}

/// The subtitles filter for a file in ffmpeg's working folder, its clock moved to the film's
/// time when the clip starts midway (a seek or a resume start at 0 s of the output).
/// `shift_s` is that film second less the sync offset: subtitles moved 2 s later are read
/// 2 s behind the picture (a negative shift at the film's start).
pub fn subtitles_filter(file: &str, shift_s: f64) -> String {
    let shift_s = if shift_s.is_finite() { shift_s } else { 0.0 };
    if shift_s.abs() < 0.0005 {
        return format!("subtitles={file}");
    }
    let (there, back) = if shift_s > 0.0 {
        ('+', '-')
    } else {
        ('-', '+')
    };
    let n = shift_s.abs();
    format!("setpts=PTS{there}{n:.3}/TB,subtitles={file},setpts=PTS{back}{n:.3}/TB")
}

pub fn segment_output_args(segment_seconds: u32, out_dir: &Path) -> Vec<OsString> {
    let mut args = Vec::new();
    push_all(
        &mut args,
        &[
            "-max_muxing_queue_size",
            "1024",
            "-f",
            "segment",
            "-segment_time",
            &segment_seconds.to_string(),
            "-segment_time_delta",
            "0.05",
            "-segment_format",
            "mpegts",
            // Each audio frame in its own PES: the last packet's timestamp = the real end of audio.
            "-segment_format_options",
            "pes_payload_size=0",
            "-segment_list",
        ],
    );
    args.push(out_dir.join("list.csv").into_os_string());
    push_all(
        &mut args,
        &["-segment_list_type", "csv", "-reset_timestamps", "0"],
    );
    args.push(out_dir.join("seg_%05d.ts").into_os_string());
    args
}

pub fn build_clip_args(o: &ClipArgsOptions) -> Vec<OsString> {
    build_clip_args_ext(o, &ClipExtras::default())
}

/// [`build_clip_args`] with the advanced options of `x` (the default gives the same arguments).
pub fn build_clip_args_ext(o: &ClipArgsOptions, x: &ClipExtras) -> Vec<OsString> {
    build_clip_args_hdr(o, x, hdr_path())
}

/// The HDR path a clip uses: the detected one for a plain converted HDR film (no capture box,
/// not interlaced, not a picture made from sound, not a retry), else the processor. The CUDA
/// path is never combined with the VA-API encoder (both want the filter device).
fn clip_hdr_path(o: &ClipArgsOptions, x: &ClipExtras, detected: HdrPath) -> HdrPath {
    let plain = o.mode == VideoMode::Transcode
        && o.info.hdr
        && !o.info.interlaced
        && !x.cpu_hdr
        && x.pre_filter.is_none()
        && x.audio_visual.is_none();
    match detected {
        HdrPath::CudaOpencl if o.encoder == VideoEncoder::H264Vaapi => HdrPath::Cpu,
        path if plain => path,
        _ => HdrPath::Cpu,
    }
}

/// [`build_clip_args_ext`] with the given detected HDR path.
fn build_clip_args_hdr(o: &ClipArgsOptions, x: &ClipExtras, detected: HdrPath) -> Vec<OsString> {
    let hdr = clip_hdr_path(o, x, detected);
    let mut args = Vec::new();
    push_all(
        &mut args,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            // Progress on stdout (`speed=` for the stats); stderr keeps only errors.
            "-progress",
            "pipe:1",
            "-nostats",
        ],
    );
    if x.text_overlay.is_some() && o.mode == VideoMode::Transcode {
        push_all(
            &mut args,
            &[
                "-stats_period",
                crate::pipeline::live_subs::run::PROGRESS_PERIOD_S,
            ],
        );
    }
    let vaapi = o.mode == VideoMode::Transcode && o.encoder == VideoEncoder::H264Vaapi;
    if vaapi {
        // Also the device `hwupload` uploads to.
        push_all(&mut args, &["-vaapi_device", &vaapi_device()]);
    }
    for (index, input) in o.inputs.iter().enumerate() {
        args.extend(input_options(input));
        if o.start_at_s > 0.0 {
            push_all(&mut args, &["-ss", &o.start_at_s.to_string()]);
        }
        if let Some(rate) = o.readrate {
            push_all(
                &mut args,
                &[
                    "-readrate",
                    &rate.rate.to_string(),
                    "-readrate_initial_burst",
                    &rate.initial_burst_s.to_string(),
                ],
            );
            if let Some(catchup) = rate.catchup {
                push_all(&mut args, &["-readrate_catchup", &catchup.to_string()]);
            }
        }
        if let Some(format) = &o.input_format {
            push_all(&mut args, &["-f", format]);
        }
        if let Some(extra) = x.input_args.get(index) {
            args.extend(extra.iter().map(OsString::from));
        }
        if index == 0 {
            push_all(&mut args, hdr.input_args());
        }
        args.push("-i".into());
        args.push((&input.url).into());
    }

    let add_silence = o.inputs.len() == 1 && !o.info.has_audio;
    let audio_map = if o.inputs.len() > 1 {
        "1:a:0".to_string()
    } else if !add_silence {
        format!("0:a:{}", x.audio_stream)
    } else {
        push_all(
            &mut args,
            &[
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=stereo:sample_rate=48000",
            ],
        );
        format!("{}:a:0", o.inputs.len())
    };
    let visual = x
        .audio_visual
        .as_ref()
        .filter(|_| o.mode == VideoMode::Transcode);
    // The subtitle canvas is scaled by output ÷ source height: only right when the scale is
    // the only change of the picture's size (not after a capture's fit filter).
    let image_subtitle = x
        .image_subtitle
        .filter(|_| o.mode == VideoMode::Transcode && visual.is_none() && x.pre_filter.is_none());
    let video_map = if visual.is_some() || image_subtitle.is_some() {
        "[vout]"
    } else {
        "0:v:0"
    };
    push_all(&mut args, &["-map", video_map, "-map", &audio_map]);
    // The picture made from the sound ends with it (not a frame later).
    if add_silence || visual.is_some() {
        push_all(&mut args, &["-shortest"]);
    }

    match o.mode {
        VideoMode::Copy => push_all(&mut args, &["-c:v", "copy"]),
        VideoMode::Transcode => {
            let mut filters: Vec<String> = x.pre_filter.iter().cloned().collect();
            if o.info.interlaced {
                filters.push(DEINTERLACE.to_string());
            }
            let max_height = x.max_height.unwrap_or(MAX_HEIGHT);
            if let Some(gpu) = hdr.filter(max_height) {
                // Tonemapped and scaled on the graphics card, back as BT.709 TV-range frames.
                filters.push(gpu);
            } else {
                if o.info.hdr {
                    filters.push(TONEMAP.to_string());
                }
                filters.push(format!(
                    "scale=-2:'min({max_height},ih)':out_color_matrix=bt709:out_range=tv"
                ));
            }
            // A constant frame rate: a variable one is made constant, a faster one capped.
            if o.info.vfr || o.info.fps > f64::from(MAX_FPS) + 0.5 {
                filters.push(format!("fps={}", output_fps(o.info.fps)));
            }
            filters.push("format=yuv420p".to_string());
            // Picture subtitles go over the software frames at the output size (after the
            // graphics card's tonemapping and download), before the letterbox and the rest.
            let before_subtitles = filters.len();
            if o.info.portrait {
                filters.push(LETTERBOX.to_string());
            }
            if let Some((file, start_s)) = &x.subtitles {
                filters.push(subtitles_filter(file, *start_s));
            }
            if let Some(text) = &x.text_overlay {
                filters.push(text.clone());
            }
            if let Some(overlay) = &o.overlay {
                filters.push(overlay.clone());
                filters.push("format=yuv420p".to_string());
            }
            if let Some(d) = x.fade_in_s {
                filters.push(format!("fade=t=in:st=0:d={d}"));
            }
            if let Some((st, d)) = x.fade_out {
                filters.push(format!("fade=t=out:st={st:.3}:d={d}"));
            }
            if vaapi {
                filters.push(VAAPI_UPLOAD.to_string());
            }
            match (visual, image_subtitle) {
                (Some(graph), _) => push_all(
                    &mut args,
                    &[
                        "-filter_complex",
                        &format!("{graph},{}[vout]", filters.join(",")),
                    ],
                ),
                (None, Some(index)) => {
                    let (before, after) = filters.split_at(before_subtitles);
                    let scale = (o.info.height > 0).then(|| {
                        f64::from(o.info.height.min(max_height)) / f64::from(o.info.height)
                    });
                    let after = if after.is_empty() {
                        "null".to_string()
                    } else {
                        after.join(",")
                    };
                    let graph = format!(
                        "[0:v:0]{}[v];{};[vs]{after}[vout]",
                        before.join(","),
                        image_subtitle_graph(index, scale)
                    );
                    push_all(&mut args, &["-filter_complex", &graph]);
                }
                (None, None) => push_all(&mut args, &["-vf", &filters.join(",")]),
            }
            let light = x.light && o.encoder == VideoEncoder::Libx264;
            let rate = x.rate.unwrap_or(if light {
                RateLimit::LIGHT
            } else {
                RateLimit::default()
            });
            args.extend(encoder_args_ext(o.encoder, &rate, light));
            push_all(&mut args, &BT709_TAGS);
            push_all(
                &mut args,
                &[
                    "-force_key_frames",
                    &format!("expr:gte(t,n_forced*{})", o.segment_seconds),
                ],
            );
        }
    }
    let mut audio = vec![AUDIO_FILTER.to_string()];
    if let Some(target) = x.loudness_target {
        audio.push(loudness_filter(target));
    }
    if let Some(d) = x.fade_in_s {
        audio.push(format!("afade=t=in:st=0:d={d}"));
    }
    if let Some((st, d)) = x.fade_out {
        audio.push(format!("afade=t=out:st={st:.3}:d={d}"));
    }
    push_all(&mut args, &["-af", &audio.join(",")]);
    push_all(&mut args, &AUDIO_ARGS);
    if let Some(limit) = o.duration_limit_s.filter(|d| d.is_finite() && *d > 0.0) {
        push_all(&mut args, &["-t", &format!("{limit:.3}")]);
    }
    args.extend(segment_output_args(o.segment_seconds, &o.out_dir));
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn h264() -> VideoInfo {
        VideoInfo {
            codec: "h264".into(),
            height: 1080,
            pix_fmt: "yuv420p".into(),
            fps: 30.0,
            has_audio: true,
            duration_s: Some(60.0),
            portrait: false,
            keyframe_gap_s: Some(1.0),
            ..VideoInfo::default()
        }
    }

    fn input(url: &str, headers: &[(&str, &str)]) -> StreamInput {
        StreamInput {
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            proxy: None,
        }
    }

    fn opts() -> ClipArgsOptions {
        ClipArgsOptions {
            inputs: vec![input(
                "https://cdn/v.mp4",
                &[("User-Agent", "UA"), ("Referer", "https://x")],
            )],
            input_format: None,
            mode: VideoMode::Copy,
            info: h264(),
            encoder: VideoEncoder::Libx264,
            segment_seconds: 4,
            out_dir: PathBuf::from("/tmp/clip"),
            start_at_s: 0.0,
            readrate: Some(ReadRate::new(1.5)),
            overlay: None,
            duration_limit_s: None,
        }
    }

    fn strs(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn build(o: &ClipArgsOptions) -> Vec<String> {
        strs(&build_clip_args(o))
    }

    fn value_after(args: &[String], flag: &str, nth: usize) -> Option<String> {
        let mut seen = 0;
        for (i, a) in args.iter().enumerate() {
            if a == flag {
                if seen == nth {
                    return args.get(i + 1).cloned();
                }
                seen += 1;
            }
        }
        None
    }

    fn pos(args: &[String], flag: &str) -> usize {
        args.iter().position(|a| a == flag).unwrap()
    }

    fn count(args: &[String], flag: &str) -> usize {
        args.iter().filter(|a| *a == flag).count()
    }

    #[test]
    fn remux_copies_video_converts_audio_segments_to_csv() {
        let args = build(&opts());
        assert_eq!(value_after(&args, "-c:v", 0).as_deref(), Some("copy"));
        assert_eq!(value_after(&args, "-c:a", 0).as_deref(), Some("aac"));
        assert_eq!(value_after(&args, "-ar", 0).as_deref(), Some("48000"));
        assert_eq!(value_after(&args, "-ac", 0).as_deref(), Some("2"));
        assert_eq!(value_after(&args, "-b:a", 0).as_deref(), Some("160k"));
        assert_eq!(value_after(&args, "-f", 0).as_deref(), Some("segment"));
        assert_eq!(value_after(&args, "-segment_time", 0).as_deref(), Some("4"));
        assert_eq!(
            value_after(&args, "-segment_list_type", 0).as_deref(),
            Some("csv")
        );
        assert_eq!(
            value_after(&args, "-segment_format_options", 0).as_deref(),
            Some("pes_payload_size=0")
        );
        assert_eq!(
            value_after(&args, "-segment_time_delta", 0).as_deref(),
            Some("0.05")
        );
        assert_eq!(
            value_after(&args, "-segment_list", 0),
            Some(
                PathBuf::from("/tmp/clip")
                    .join("list.csv")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(
            args.last().cloned(),
            Some(
                PathBuf::from("/tmp/clip")
                    .join("seg_%05d.ts")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(value_after(&args, "-map", 0).as_deref(), Some("0:v:0"));
        assert_eq!(value_after(&args, "-map", 1).as_deref(), Some("0:a:0"));
    }

    #[test]
    fn progress_goes_to_stdout_so_stderr_keeps_only_errors() {
        let args = build(&opts());
        assert_eq!(
            value_after(&args, "-progress", 0).as_deref(),
            Some("pipe:1")
        );
        assert!(pos(&args, "-progress") < pos(&args, "-i"));
        assert!(args.iter().any(|a| a == "-nostats"));
    }

    #[test]
    fn headers_and_readrate_precede_input() {
        let args = build(&opts());
        let i = pos(&args, "-i");
        let h = pos(&args, "-headers");
        assert!(h < i);
        assert_eq!(args[h + 1], "User-Agent: UA\r\nReferer: https://x\r\n");
        assert!(pos(&args, "-readrate") < i);
        assert_eq!(value_after(&args, "-readrate", 0).as_deref(), Some("1.5"));
        assert_eq!(
            value_after(&args, "-readrate_initial_burst", 0).as_deref(),
            Some("20")
        );
    }

    #[test]
    fn network_inputs_get_reconnect_options() {
        let args = build(&opts());
        assert_eq!(value_after(&args, "-reconnect", 0).as_deref(), Some("1"));
        assert_eq!(
            value_after(&args, "-rw_timeout", 0).as_deref(),
            Some("20000000")
        );
    }

    #[test]
    fn separate_video_and_audio_inputs_map_from_two_files() {
        let mut o = opts();
        o.inputs = vec![input("https://v", &[]), input("https://a", &[])];
        let args = build(&o);
        assert_eq!(count(&args, "-i"), 2);
        assert_eq!(value_after(&args, "-map", 1).as_deref(), Some("1:a:0"));
        assert!(!args.contains(&"-headers".to_string()));
    }

    #[test]
    fn missing_audio_adds_anullsrc_silence() {
        let mut o = opts();
        o.info.has_audio = false;
        let args = build(&o);
        assert!(args.contains(&"anullsrc=channel_layout=stereo:sample_rate=48000".to_string()));
        assert_eq!(value_after(&args, "-map", 1).as_deref(), Some("1:a:0"));
        assert!(args.contains(&"-shortest".to_string()));
    }

    #[test]
    fn resume_puts_ss_before_every_input() {
        let mut o = opts();
        o.start_at_s = 75.5;
        o.inputs = vec![input("https://v", &[]), input("https://a", &[])];
        let args = build(&o);
        assert_eq!(count(&args, "-ss"), 2);
        assert_eq!(value_after(&args, "-ss", 0).as_deref(), Some("75.5"));
        assert!(pos(&args, "-ss") < pos(&args, "-i"));
        // the second -ss precedes the second -i
        let second_ss = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "-ss")
            .nth(1)
            .unwrap()
            .0;
        let second_i = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "-i")
            .nth(1)
            .unwrap()
            .0;
        assert!(second_ss < second_i);
    }

    #[test]
    fn whole_number_start_formats_without_trailing_zero() {
        let mut o = opts();
        o.start_at_s = 20.0;
        let args = build(&o);
        assert_eq!(value_after(&args, "-ss", 0).as_deref(), Some("20"));
    }

    #[test]
    fn libx264_transcode_scales_to_1080_keyframes_every_segment_no_fps_at_30() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        let args = build(&o);
        assert_eq!(value_after(&args, "-c:v", 0).as_deref(), Some("libx264"));
        assert_eq!(
            value_after(&args, "-vf", 0).as_deref(),
            Some("scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,format=yuv420p")
        );
        assert_eq!(
            value_after(&args, "-force_key_frames", 0).as_deref(),
            Some("expr:gte(t,n_forced*4)")
        );
        assert_eq!(value_after(&args, "-b:v", 0).as_deref(), Some("6M"));
    }

    #[test]
    fn the_overlay_is_drawn_after_scaling_and_only_when_converting() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.info.fps = 60.0;
        o.overlay = Some("drawbox=x=0[a];movie=qr.png[b];[a][b]overlay".into());
        assert_eq!(
            value_after(&build(&o), "-vf", 0).as_deref(),
            Some(
                "scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,fps=30,format=yuv420p,\
                 drawbox=x=0[a];movie=qr.png[b];[a][b]overlay,format=yuv420p"
            )
        );
        o.mode = VideoMode::Copy;
        assert!(!build(&o).contains(&"-vf".to_string()));
    }

    #[test]
    fn a_portrait_film_is_letterboxed_into_16_9_under_the_ticker() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.info.portrait = true;
        o.overlay = Some("drawbox=x=0".into());
        assert_eq!(
            value_after(&build(&o), "-vf", 0).as_deref(),
            Some(
                "scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,format=yuv420p,\
                 pad=w='trunc(ih*16/9/2)*2':h=ih:x='(ow-iw)/2':y=0:color=black,\
                 drawbox=x=0,format=yuv420p"
            )
        );
    }

    #[test]
    fn fps_filter_only_above_30_5() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.info.fps = 59.94;
        assert_eq!(
            value_after(&build(&o), "-vf", 0).as_deref(),
            Some(
                "scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,fps=30,format=yuv420p"
            )
        );
        o.info.fps = 30.5;
        assert_eq!(
            value_after(&build(&o), "-vf", 0).as_deref(),
            Some("scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,format=yuv420p")
        );
        o.info.fps = 30.51;
        assert_eq!(
            value_after(&build(&o), "-vf", 0).as_deref(),
            Some(
                "scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,fps=30,format=yuv420p"
            )
        );
    }

    #[test]
    fn nvidia_hardware_encoder() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.encoder = VideoEncoder::H264Nvenc;
        let args = build(&o);
        assert_eq!(value_after(&args, "-c:v", 0).as_deref(), Some("h264_nvenc"));
        assert_eq!(value_after(&args, "-rc", 0).as_deref(), Some("cbr"));
        assert_eq!(value_after(&args, "-preset", 0).as_deref(), Some("p4"));
        assert_eq!(value_after(&args, "-level", 0).as_deref(), Some("4.1"));
    }

    #[test]
    fn a_converted_picture_is_deinterlaced_tonemapped_constant_and_tagged_bt709() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.info.interlaced = true;
        o.info.hdr = true;
        o.info.vfr = true;
        o.info.fps = 29.97;
        let args = build(&o);
        assert_eq!(
            value_after(&args, "-vf", 0),
            Some(format!(
                "{DEINTERLACE},{TONEMAP},scale=-2:'min(1080,ih)':out_color_matrix=bt709:\
                 out_range=tv,fps=30000/1001,format=yuv420p"
            ))
        );
        for (flag, value) in [
            ("-color_primaries", "bt709"),
            ("-color_trc", "bt709"),
            ("-colorspace", "bt709"),
            ("-color_range", "tv"),
        ] {
            assert_eq!(value_after(&args, flag, 0).as_deref(), Some(value));
        }
        // A copied picture keeps its own tags.
        assert!(!build(&opts()).contains(&"-colorspace".to_string()));
    }

    #[test]
    fn output_frame_rates_are_constant_and_at_most_30() {
        assert_eq!(output_fps(23.98), "24000/1001");
        assert_eq!(output_fps(29.97), "30000/1001");
        assert_eq!(output_fps(25.0), "25");
        assert_eq!(output_fps(0.0), "30");
        assert_eq!(output_fps(59.94), "30");
    }

    #[test]
    fn audio_follows_its_timestamps_and_an_out_point_limits_the_output() {
        let mut o = opts();
        let args = build(&o);
        assert_eq!(value_after(&args, "-af", 0).as_deref(), Some(AUDIO_FILTER));
        assert!(!args.contains(&"-t".to_string()));
        o.duration_limit_s = Some(42.5);
        let args = build(&o);
        assert_eq!(value_after(&args, "-t", 0).as_deref(), Some("42.500"));
        // An output option: after the inputs, before the output.
        assert!(pos(&args, "-t") > pos(&args, "-i"));
        assert!(pos(&args, "-t") < pos(&args, "-f"));
    }

    /// The forced key frames of a GPU encoder are plain I frames unless asked for IDR frames;
    /// the segmenter cuts only at IDR frames, so the segments grew to the encoder's own GOP
    /// (10 s with h264_nvenc) instead of 4 s (seen in the stage 4 live run).
    #[test]
    fn gpu_encoders_make_the_forced_key_frames_idr_frames() {
        let nvenc = strs(&encoder_args(VideoEncoder::H264Nvenc));
        assert_eq!(value_after(&nvenc, "-forced-idr", 0).as_deref(), Some("1"));
        for encoder in [VideoEncoder::H264Qsv, VideoEncoder::H264Amf] {
            let args = strs(&encoder_args(encoder));
            assert_eq!(
                value_after(&args, "-forced_idr", 0).as_deref(),
                Some("1"),
                "{encoder:?}"
            );
        }
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.encoder = VideoEncoder::H264Nvenc;
        let args = build(&o);
        assert_eq!(value_after(&args, "-forced-idr", 0).as_deref(), Some("1"));
        assert_eq!(
            value_after(&args, "-force_key_frames", 0).as_deref(),
            Some("expr:gte(t,n_forced*4)")
        );
    }

    #[test]
    fn qsv_and_amf_encoders() {
        let qsv = strs(&encoder_args(VideoEncoder::H264Qsv));
        assert_eq!(
            qsv,
            [
                "-c:v",
                "h264_qsv",
                "-preset",
                "faster",
                "-profile:v",
                "high",
                "-forced_idr",
                "1",
                "-b:v",
                "6M",
                "-maxrate",
                "6M",
                "-bufsize",
                "12M"
            ]
        );
        let amf = strs(&encoder_args(VideoEncoder::H264Amf));
        assert_eq!(
            amf,
            [
                "-c:v",
                "h264_amf",
                "-quality",
                "speed",
                "-profile:v",
                "high",
                "-level",
                "4.1",
                "-rc",
                "cbr",
                "-forced_idr",
                "1",
                "-b:v",
                "6M",
                "-maxrate",
                "6M",
                "-bufsize",
                "12M"
            ]
        );
        let x264 = strs(&encoder_args(VideoEncoder::Libx264));
        assert_eq!(
            x264,
            [
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-profile:v",
                "high",
                "-level:v",
                "4.1",
                "-sc_threshold",
                "0",
                "-b:v",
                "6M",
                "-maxrate",
                "6M",
                "-bufsize",
                "12M"
            ]
        );
    }

    /// A clip read at real time (the ticker) catches up at 1.5× after a stall; a clip
    /// prepared ahead of its turn has no initial burst.
    #[test]
    fn a_slower_read_rate_catches_up_and_the_burst_can_be_left_out() {
        let mut o = opts();
        o.readrate = Some(ReadRate {
            rate: 1.0,
            initial_burst_s: 0.0,
            catchup: Some(1.5),
        });
        let args = build(&o);
        assert_eq!(value_after(&args, "-readrate", 0).as_deref(), Some("1"));
        assert_eq!(
            value_after(&args, "-readrate_initial_burst", 0).as_deref(),
            Some("0")
        );
        assert_eq!(
            value_after(&args, "-readrate_catchup", 0).as_deref(),
            Some("1.5")
        );
        assert!(pos(&args, "-readrate_catchup") < pos(&args, "-i"));
        // The usual read rate has no catch-up of its own.
        assert!(!build(&opts()).contains(&"-readrate_catchup".to_string()));
    }

    #[test]
    fn default_extras_change_nothing() {
        let mut o = opts();
        for mode in [VideoMode::Copy, VideoMode::Transcode] {
            o.mode = mode;
            assert_eq!(
                build_clip_args(&o),
                build_clip_args_ext(&o, &ClipExtras::default())
            );
        }
        assert_eq!(
            RateLimit::from_settings(0.0, 2.0),
            RateLimit::default(),
            "automatic = today's 6M/12M"
        );
    }

    #[test]
    fn advanced_extras_add_fades_peak_loudness_and_subtitles() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        let (fade_in_s, fade_out) = clip_fades(1.0, Some(60.0));
        let x = ClipExtras {
            fade_in_s,
            fade_out,
            rate: Some(RateLimit::from_settings(4.5, 1.5)),
            loudness_target: Some(-16),
            subtitles: Some(("subs.vtt".into(), 30.0)),
            ..ClipExtras::default()
        };
        let args = strs(&build_clip_args_ext(&o, &x));
        let vf = value_after(&args, "-vf", 0).unwrap();
        assert!(
            vf.ends_with(
                "setpts=PTS+30.000/TB,subtitles=subs.vtt,setpts=PTS-30.000/TB,\
                 fade=t=in:st=0:d=1,fade=t=out:st=59.000:d=1"
            ),
            "{vf}"
        );
        assert_eq!(value_after(&args, "-b:v", 0).as_deref(), Some("4500k"));
        assert_eq!(value_after(&args, "-maxrate", 0).as_deref(), Some("4500k"));
        assert_eq!(value_after(&args, "-bufsize", 0).as_deref(), Some("6750k"));
        let af = value_after(&args, "-af", 0).unwrap();
        assert!(af.starts_with("aresample=async=1,dynaudnorm="), "{af}");
        assert!(af.contains(":m=3.98:r=0.1585"), "{af}");
        assert!(
            af.ends_with("afade=t=in:st=0:d=1,afade=t=out:st=59.000:d=1"),
            "{af}"
        );
        // A higher peak keeps the usual target.
        let r = RateLimit::from_settings(10.0, 2.0);
        assert_eq!(r.values(), ["6000k", "10000k", "20000k"]);
    }

    /// VA-API: the device before the inputs, every software filter (ticker, subtitles, fades)
    /// before the upload to the GPU, a forced key frame every segment (no GPU needed).
    #[test]
    fn vaapi_uploads_after_every_software_filter() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.encoder = VideoEncoder::H264Vaapi;
        o.segment_seconds = 1;
        o.overlay = Some("drawbox=x=0".into());
        let x = ClipExtras {
            fade_in_s: Some(1.0),
            fade_out: Some((59.0, 1.0)),
            subtitles: Some(("subs.srt".into(), 0.0)),
            ..ClipExtras::default()
        };
        let args = strs(&build_clip_args_ext(&o, &x));
        assert_eq!(
            value_after(&args, "-vaapi_device", 0).as_deref(),
            Some("/dev/dri/renderD128")
        );
        assert!(pos(&args, "-vaapi_device") < pos(&args, "-i"));
        assert_eq!(
            value_after(&args, "-vf", 0).as_deref(),
            Some(
                "scale=-2:'min(1080,ih)':out_color_matrix=bt709:out_range=tv,format=yuv420p,\
                 subtitles=subs.srt,drawbox=x=0,format=yuv420p,fade=t=in:st=0:d=1,\
                 fade=t=out:st=59.000:d=1,format=nv12,hwupload"
            )
        );
        assert_eq!(value_after(&args, "-c:v", 0).as_deref(), Some("h264_vaapi"));
        assert_eq!(value_after(&args, "-rc_mode", 0).as_deref(), Some("CBR"));
        assert_eq!(value_after(&args, "-level", 0).as_deref(), Some("4.1"));
        assert_eq!(value_after(&args, "-b:v", 0).as_deref(), Some("6M"));
        assert_eq!(
            value_after(&args, "-force_key_frames", 0).as_deref(),
            Some("expr:gte(t,n_forced*1)")
        );
        // A copied picture needs no device; other encoders get no upload.
        o.mode = VideoMode::Copy;
        assert!(!build(&o).contains(&"-vaapi_device".to_string()));
        o.mode = VideoMode::Transcode;
        o.encoder = VideoEncoder::H264Nvenc;
        let args = build(&o);
        assert!(!args.contains(&"-vaapi_device".to_string()));
        assert!(!value_after(&args, "-vf", 0).unwrap().contains("hwupload"));
    }

    #[test]
    fn an_audio_only_source_gets_its_picture_from_a_complex_graph() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.encoder = VideoEncoder::H264Vaapi;
        o.segment_seconds = 1;
        o.info = VideoInfo {
            has_audio: true,
            audio: Some(Default::default()),
            ..VideoInfo::default()
        };
        o.overlay = Some("drawbox=x=0".into());
        let x = ClipExtras {
            fade_in_s: Some(1.0),
            loudness_target: Some(-16),
            audio_visual: Some("[0:a:0]showwaves=s=8x8".into()),
            ..ClipExtras::default()
        };
        let args = strs(&build_clip_args_ext(&o, &x));
        assert_eq!(value_after(&args, "-map", 0).as_deref(), Some("[vout]"));
        assert_eq!(value_after(&args, "-map", 1).as_deref(), Some("0:a:0"));
        assert_eq!(count(&args, "-vf"), 0);
        assert_eq!(
            value_after(&args, "-filter_complex", 0).as_deref(),
            Some(
                "[0:a:0]showwaves=s=8x8,scale=-2:'min(1080,ih)':out_color_matrix=bt709:\
                 out_range=tv,format=yuv420p,drawbox=x=0,format=yuv420p,fade=t=in:st=0:d=1,\
                 format=nv12,hwupload[vout]"
            )
        );
        // The sound keeps its own chain; the picture still gets a key frame every segment.
        let af = value_after(&args, "-af", 0).unwrap();
        assert!(af.starts_with("aresample=async=1,dynaudnorm"), "{af}");
        assert!(af.ends_with("afade=t=in:st=0:d=1"), "{af}");
        assert_eq!(
            value_after(&args, "-force_key_frames", 0).as_deref(),
            Some("expr:gte(t,n_forced*1)")
        );
        assert_eq!(value_after(&args, "-ar", 0).as_deref(), Some("48000"));
        assert_eq!(value_after(&args, "-ac", 0).as_deref(), Some("2"));
        assert_eq!(
            count(&args, "-shortest"),
            1,
            "the picture ends with the sound"
        );
        // Never with a copied picture.
        o.mode = VideoMode::Copy;
        let args = strs(&build_clip_args_ext(&o, &x));
        assert_eq!(value_after(&args, "-map", 0).as_deref(), Some("0:v:0"));
        assert_eq!(count(&args, "-filter_complex"), 0);
    }

    #[test]
    fn vaapi_with_a_live_input_deinterlaced_and_letterboxed() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        o.encoder = VideoEncoder::H264Vaapi;
        o.info.interlaced = true;
        o.info.portrait = true;
        o.info.vfr = true;
        let vf = value_after(&build(&o), "-vf", 0).unwrap();
        assert!(vf.starts_with(DEINTERLACE), "{vf}");
        assert!(vf.ends_with(&format!("{LETTERBOX},{VAAPI_UPLOAD}")), "{vf}");
        assert!(vf.contains(",fps=30,"), "{vf}");
    }

    #[test]
    fn the_light_profile_is_faster_smaller_and_lower_by_default() {
        let mut o = opts();
        o.mode = VideoMode::Transcode;
        let x = ClipExtras {
            max_height: Some(720),
            light: true,
            ..ClipExtras::default()
        };
        let args = strs(&build_clip_args_ext(&o, &x));
        assert_eq!(
            value_after(&args, "-preset", 0).as_deref(),
            Some("superfast")
        );
        assert_eq!(value_after(&args, "-b:v", 0).as_deref(), Some("3000k"));
        assert_eq!(value_after(&args, "-maxrate", 0).as_deref(), Some("3000k"));
        assert_eq!(value_after(&args, "-bufsize", 0).as_deref(), Some("6000k"));
        assert!(
            value_after(&args, "-vf", 0)
                .unwrap()
                .starts_with("scale=-2:'min(720,ih)'")
        );
        // The owner's peak limit wins over the light default.
        let x = ClipExtras {
            rate: Some(RateLimit::from_settings(4.0, 2.0)),
            ..x
        };
        let args = strs(&build_clip_args_ext(&o, &x));
        assert_eq!(value_after(&args, "-maxrate", 0).as_deref(), Some("4000k"));
        // A GPU encoder is never "light".
        o.encoder = VideoEncoder::H264Vaapi;
        let args = strs(&build_clip_args_ext(
            &o,
            &ClipExtras {
                light: true,
                ..ClipExtras::default()
            },
        ));
        assert_eq!(value_after(&args, "-b:v", 0).as_deref(), Some("6M"));
    }

    #[test]
    fn height_caps_keep_todays_default_and_cap_a_chosen_height() {
        assert_eq!(height_caps(0, false), (1080, 1080));
        assert_eq!(height_caps(0, true), (720, 1080));
        assert_eq!(height_caps(720, false), (720, 720));
        assert_eq!(height_caps(480, true), (480, 480));
        assert_eq!(height_caps(4000, false), (1080, 1080));
        // Windows and x86 are never the low-power platform.
        assert!(!light_profile(VideoEncoder::H264Vaapi));
        if !cfg!(target_arch = "aarch64") {
            assert!(!light_profile(VideoEncoder::Libx264));
        }
    }

    #[test]
    fn fades_need_a_long_enough_clip() {
        assert_eq!(clip_fades(1.0, None), (Some(1.0), None));
        assert_eq!(clip_fades(1.0, Some(2.0)), (None, None));
        assert_eq!(clip_fades(0.0, Some(60.0)), (None, None));
        assert_eq!(subtitles_filter("subs.srt", 0.0), "subtitles=subs.srt");
    }

    /// The sync offset moves the subtitles' clock: 1.5 s later at film second 0 reads them
    /// 1.5 s behind; at second 30 with 0.5 s earlier they are read at 30.5.
    #[test]
    fn subtitles_filter_shifts_by_the_offset_either_way() {
        assert_eq!(
            subtitles_filter("subs.srt", 0.0 - 1.5),
            "setpts=PTS-1.500/TB,subtitles=subs.srt,setpts=PTS+1.500/TB"
        );
        assert_eq!(
            subtitles_filter("subs.srt", 30.0 + 0.5),
            "setpts=PTS+30.500/TB,subtitles=subs.srt,setpts=PTS-30.500/TB"
        );
        assert_eq!(subtitles_filter("subs.srt", f64::NAN), "subtitles=subs.srt");
    }

    #[test]
    fn no_readrate_for_live() {
        let mut o = opts();
        o.readrate = None;
        assert!(!build(&o).contains(&"-readrate".to_string()));
    }

    #[test]
    fn local_files_get_no_reconnect_options() {
        let mut o = opts();
        o.inputs = vec![input("/tmp/a.mp4", &[])];
        assert!(!build(&o).contains(&"-reconnect".to_string()));
    }

    #[test]
    fn http_scheme_is_case_insensitive() {
        let opts = strs(&input_options(&input("HTTPS://x/y", &[])));
        assert!(opts.contains(&"-reconnect".to_string()));
    }

    /// The value after `flag` in `opts`.
    fn after(opts: &[String], flag: &str) -> Option<String> {
        let i = opts.iter().position(|a| a == flag)?;
        opts.get(i + 1).cloned()
    }

    #[test]
    fn an_input_of_a_viewers_link_is_fetched_through_the_egress_guard() {
        let mut viewer = input("https://cdn.example/v.m3u8", &[]);
        viewer.proxy = Some("http://vrcinema:s@127.0.0.1:9".into());
        let opts = strs(&input_options(&viewer));
        assert_eq!(
            after(&opts, "-http_proxy").as_deref(),
            Some("http://vrcinema:s@127.0.0.1:9")
        );
        assert_eq!(
            after(&opts, "-protocol_whitelist").as_deref(),
            Some(PROXIED_PROTOCOLS)
        );
        // A file (an upload) never needs it; the owner's input has none.
        let mut file = input("/tmp/a.mp4", &[]);
        file.proxy = viewer.proxy.clone();
        assert!(!strs(&input_options(&file)).contains(&"-http_proxy".to_string()));
        let owner = strs(&input_options(&input("https://cdn.example/v.m3u8", &[])));
        assert!(!owner.contains(&"-http_proxy".to_string()));
    }

    #[test]
    fn each_kind_of_input_may_use_only_its_own_protocols() {
        let net = strs(&input_options(&input("https://cdn.example/v.m3u8", &[])));
        assert_eq!(
            after(&net, "-protocol_whitelist").as_deref(),
            Some("http,https,tcp,tls,crypto"),
            "no file, concat or data for an address (nor for its playlist)"
        );
        assert!(!net.contains(&"-format_whitelist".to_string()), "HLS plays");
        for local in [r"C:\Filmy\a.mkv", "/srv/films/a.mkv", "a.mp4"] {
            let opts = strs(&input_options(&input(local, &[])));
            assert_eq!(after(&opts, "-protocol_whitelist").as_deref(), Some("file"));
            assert!(
                !opts.contains(&"-f".to_string()),
                "{local}: probed as usual"
            );
        }
        let obs = strs(&input_options(&input("pipe:0", &[])));
        assert_eq!(after(&obs, "-protocol_whitelist").as_deref(), Some("pipe"));
    }

    #[test]
    fn a_viewers_file_is_read_with_its_own_demuxer_only() {
        let name = "0123456789abcdef0123456789abcdef";
        let path = Path::new("data")
            .join("uploads")
            .join(format!("{name}.mkv"));
        let opts = strs(&input_options(&input(&path.to_string_lossy(), &[])));
        assert_eq!(after(&opts, "-protocol_whitelist").as_deref(), Some("file"));
        assert_eq!(after(&opts, "-f").as_deref(), Some("matroska"));
        // A name this program did not make, or one outside the uploads folder: no forcing.
        for other in [
            Path::new("data").join("uploads").join("film.mkv"),
            Path::new("data").join("films").join(format!("{name}.mkv")),
        ] {
            let opts = strs(&input_options(&input(&other.to_string_lossy(), &[])));
            assert!(!opts.contains(&"-f".to_string()), "{other:?}");
        }
    }

    #[test]
    fn a_credential_header_allows_binary_containers_only() {
        let opts = strs(&input_options(&input(
            "https://pixeldrain.com/api/file/abc",
            &[("Authorization", "Basic OnNlY3JldA==")],
        )));
        let allowed = after(&opts, "-format_whitelist").unwrap();
        assert!(allowed.split(',').any(|d| d == "mov"), "{allowed}");
        assert!(
            !allowed.split(',').any(|d| d == "hls" || d == "dash"),
            "{allowed}"
        );
        // yt-dlp's ordinary headers keep HLS working.
        let opts = strs(&input_options(&input(
            "https://cdn.example/a.m3u8",
            &[("User-Agent", "Mozilla/5.0"), ("Referer", "https://x/")],
        )));
        assert!(!opts.contains(&"-format_whitelist".to_string()));
    }

    #[test]
    fn header_pairs_with_line_breaks_are_dropped() {
        let opts = strs(&input_options(&input(
            "https://cdn.example/v.mp4",
            &[
                ("User-Agent", "Mozilla/5.0"),
                ("Referer", "https://x/\r\nX-Injected: 1"),
                ("Bad\nName", "v"),
                ("Cookie:x", "v"),
            ],
        )));
        assert_eq!(
            after(&opts, "-headers").as_deref(),
            Some("User-Agent: Mozilla/5.0\r\n")
        );
        let only_bad = strs(&input_options(&input(
            "https://cdn.example/v.mp4",
            &[("Referer", "a\rb")],
        )));
        assert!(!only_bad.contains(&"-headers".to_string()));
    }

    #[test]
    fn input_format_goes_before_input() {
        let mut o = opts();
        o.input_format = Some("lavfi".into());
        o.inputs = vec![input("color=c=black:s=64x64", &[])];
        o.readrate = None;
        let args = build(&o);
        let f = pos(&args, "-f");
        assert_eq!(args[f + 1], "lavfi");
        assert_eq!(args[f + 2], "-i");
        assert_eq!(args[f + 3], "color=c=black:s=64x64");
    }

    #[test]
    fn global_flags_come_first() {
        let args = build(&opts());
        assert_eq!(
            &args[..5],
            ["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]
        );
    }

    #[test]
    fn non_ascii_paths_survive() {
        let mut o = opts();
        o.out_dir = PathBuf::from("C:\\dane\\żółć");
        let raw = build_clip_args(&o);
        let last = raw.last().unwrap();
        assert!(last.to_string_lossy().contains("żółć"));
        assert!(last.to_string_lossy().ends_with("seg_%05d.ts"));
    }

    /// A capture: each input gets its own options right before its `-i`, and the fit filter
    /// comes first in the converted chain.
    #[test]
    fn per_input_options_precede_their_input_and_the_pre_filter_comes_first() {
        let o = ClipArgsOptions {
            inputs: vec![input("desktop", &[]), input("audio=Mic", &[])],
            mode: VideoMode::Transcode,
            readrate: None,
            ..opts()
        };
        let x = ClipExtras {
            input_args: vec![
                vec![
                    "-f".into(),
                    "gdigrab".into(),
                    "-framerate".into(),
                    "30".into(),
                ],
                vec!["-f".into(), "dshow".into()],
            ],
            pre_filter: Some("scale=1920:1080".into()),
            ..ClipExtras::default()
        };
        let args = strs(&build_clip_args_ext(&o, &x));
        let first = pos(&args, "-i");
        assert_eq!(
            args[first - 4..=first + 1],
            ["-f", "gdigrab", "-framerate", "30", "-i", "desktop"]
        );
        let second = first + 2 + pos(&args[first + 2..], "-i");
        assert_eq!(
            args[second - 2..=second + 1],
            ["-f", "dshow", "-i", "audio=Mic"]
        );
        assert_eq!(value_after(&args, "-map", 1).as_deref(), Some("1:a:0"));
        let vf = value_after(&args, "-vf", 0).unwrap();
        assert!(vf.starts_with("scale=1920:1080,scale=-2:"), "{vf}");
        // Without them nothing changes.
        assert_eq!(
            build_clip_args_ext(&o, &ClipExtras::default()),
            build_clip_args(&o)
        );
    }
}

#[cfg(test)]
mod hdr_tests {
    use super::*;
    use std::path::PathBuf;

    fn hdr_opts() -> ClipArgsOptions {
        ClipArgsOptions {
            inputs: vec![StreamInput {
                url: "film.mkv".into(),
                headers: Vec::new(),
                proxy: None,
            }],
            input_format: None,
            mode: VideoMode::Transcode,
            info: VideoInfo {
                codec: "hevc".into(),
                height: 2160,
                pix_fmt: "yuv420p10le".into(),
                fps: 23.976,
                has_audio: true,
                hdr: true,
                ..VideoInfo::default()
            },
            encoder: VideoEncoder::H264Nvenc,
            segment_seconds: 4,
            out_dir: PathBuf::from("/tmp/clip"),
            start_at_s: 30.0,
            readrate: Some(ReadRate::new(1.5)),
            overlay: None,
            duration_limit_s: None,
        }
    }

    fn build(o: &ClipArgsOptions, x: &ClipExtras, path: HdrPath) -> Vec<String> {
        build_clip_args_hdr(o, x, path)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn vf(args: &[String]) -> String {
        let at = args.iter().position(|a| a == "-vf").expect("-vf");
        args[at + 1].clone()
    }

    fn uses_gpu(args: &[String]) -> bool {
        args.iter().any(|a| a == "-hwaccel")
    }

    #[test]
    fn vulkan_decodes_before_the_input_and_tonemaps_with_the_height_cap() {
        let x = ClipExtras {
            max_height: Some(720),
            ..ClipExtras::default()
        };
        let args = build(&hdr_opts(), &x, HdrPath::Vulkan);
        let i = args.iter().position(|a| a == "-i").unwrap();
        assert_eq!(
            args[i - 6..i],
            [
                "-init_hw_device",
                "vulkan=vk",
                "-hwaccel",
                "vulkan",
                "-hwaccel_output_format",
                "vulkan"
            ]
        );
        assert!(args.iter().position(|a| a == "-ss").unwrap() < i - 6);
        let vf = vf(&args);
        assert!(
            vf.starts_with("libplacebo=w=-2:h='min(720,ih)':colorspace=bt709:"),
            "{vf}"
        );
        assert!(vf.contains("tonemapping=hable"));
        assert!(!vf.contains("zscale") && !vf.contains("scale=-2"), "{vf}");
        // Back as software frames for every later filter; tagged BT.709 as before.
        assert_eq!(
            vf,
            format!("{},format=yuv420p", HdrPath::Vulkan.filter(720).unwrap())
        );
        assert!(args.windows(2).any(|w| w == ["-color_trc", "bt709"]));
    }

    #[test]
    fn cuda_opencl_chain() {
        let args = build(&hdr_opts(), &ClipExtras::default(), HdrPath::CudaOpencl);
        let i = args.iter().position(|a| a == "-i").unwrap();
        assert_eq!(args[i - 8..i - 6], ["-init_hw_device", "opencl=ocl"]);
        assert_eq!(args[i - 2..i], ["-hwaccel_output_format", "cuda"]);
        let vf = vf(&args);
        assert!(
            vf.starts_with("scale_cuda=w=-2:h='min(1080,ih)':format=p010le,"),
            "{vf}"
        );
        assert!(vf.contains("tonemap_opencl=tonemap=hable:desat=0:t=bt709:m=bt709:p=bt709:r=tv"));
        assert!(vf.contains("hwdownload,format=nv12,format=yuv420p"));
    }

    #[test]
    fn the_processor_chain_when_the_card_cannot_or_must_not() {
        let o = hdr_opts();
        let cpu = |o: &ClipArgsOptions, x: &ClipExtras, path: HdrPath| {
            let args = build(o, x, path);
            !uses_gpu(&args) && vf(&args).contains(TONEMAP)
        };
        let plain = ClipExtras::default();
        assert!(cpu(&o, &plain, HdrPath::Cpu));
        // A retry of the film.
        let retry = ClipExtras {
            cpu_hdr: true,
            ..ClipExtras::default()
        };
        assert!(cpu(&o, &retry, HdrPath::Vulkan));
        // Interlaced.
        let mut i = o.clone();
        i.info.interlaced = true;
        assert!(cpu(&i, &plain, HdrPath::Vulkan));
        // A capture's box.
        let boxed = ClipExtras {
            pre_filter: Some("scale=1920:1080".into()),
            ..ClipExtras::default()
        };
        assert!(cpu(&o, &boxed, HdrPath::Vulkan));
        // CUDA never with the VA-API encoder (Vulkan may).
        let mut v = o.clone();
        v.encoder = VideoEncoder::H264Vaapi;
        assert!(cpu(&v, &plain, HdrPath::CudaOpencl));
        assert!(uses_gpu(&build(&v, &plain, HdrPath::Vulkan)));
    }

    #[test]
    fn sdr_and_copied_films_are_unchanged() {
        let x = ClipExtras::default();
        let mut sdr = hdr_opts();
        sdr.info.hdr = false;
        assert_eq!(
            build(&sdr, &x, HdrPath::Vulkan),
            build(&sdr, &x, HdrPath::Cpu)
        );
        assert!(!uses_gpu(&build(&sdr, &x, HdrPath::Vulkan)));
        let mut copy = hdr_opts();
        copy.mode = VideoMode::Copy;
        assert_eq!(
            build(&copy, &x, HdrPath::Vulkan),
            build(&copy, &x, HdrPath::Cpu)
        );
    }

    #[test]
    fn audio_pictures_stay_on_the_processor() {
        let x = ClipExtras {
            audio_visual: Some("[0:a:0]showwaves=s=8x8".into()),
            ..ClipExtras::default()
        };
        assert!(!uses_gpu(&build(&hdr_opts(), &x, HdrPath::Vulkan)));
    }

    /// Runs the built picture chain of each card path on a real HDR film with the real ffmpeg
    /// (`VRC_FFMPEG`, `VRC_HDR_SAMPLE`) into NVENC and prints the speed.
    #[test]
    #[ignore]
    fn real_gpu_chains_on_a_sample() {
        let ffmpeg = std::env::var("VRC_FFMPEG").expect("VRC_FFMPEG");
        let sample = std::env::var("VRC_HDR_SAMPLE").expect("VRC_HDR_SAMPLE");
        for path in HdrPath::GPU {
            let mut o = hdr_opts();
            o.inputs[0].url = sample.clone();
            o.start_at_s = 0.0;
            o.readrate = None;
            let args = build(&o, &ClipExtras::default(), path);
            let i = args.iter().position(|a| a == "-i").unwrap();
            let mut cmd: Vec<String> =
                vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
            cmd.extend(args[i - path.input_args().len()..i + 2].iter().cloned());
            cmd.extend(["-vf".into(), vf(&args)]);
            cmd.extend(
                [
                    "-an",
                    "-t",
                    "20",
                    "-c:v",
                    "h264_nvenc",
                    "-b:v",
                    "6M",
                    "-f",
                    "null",
                    "-",
                ]
                .map(String::from),
            );
            let started = std::time::Instant::now();
            let out = std::process::Command::new(&ffmpeg)
                .args(&cmd)
                .output()
                .unwrap();
            let secs = started.elapsed().as_secs_f64();
            assert!(
                out.status.success(),
                "{path:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            eprintln!(
                "{path:?}: 20 s of film in {secs:.2} s = {:.2}x",
                20.0 / secs
            );
        }
    }
}

#[cfg(test)]
mod track_tests {
    use super::*;
    use std::path::PathBuf;

    fn film() -> ClipArgsOptions {
        ClipArgsOptions {
            inputs: vec![StreamInput {
                url: "film.mkv".into(),
                headers: Vec::new(),
                proxy: None,
            }],
            input_format: None,
            mode: VideoMode::Transcode,
            info: VideoInfo {
                codec: "h264".into(),
                height: 1080,
                pix_fmt: "yuv420p".into(),
                fps: 24.0,
                has_audio: true,
                ..VideoInfo::default()
            },
            encoder: VideoEncoder::Libx264,
            segment_seconds: 4,
            out_dir: PathBuf::from("/tmp/clip"),
            start_at_s: 0.0,
            readrate: None,
            overlay: None,
            duration_limit_s: None,
        }
    }

    fn build(o: &ClipArgsOptions, x: &ClipExtras, path: HdrPath) -> Vec<String> {
        build_clip_args_hdr(o, x, path)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn after(args: &[String], flag: &str) -> Option<String> {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).cloned()
    }

    fn maps(args: &[String]) -> Vec<String> {
        args.windows(2)
            .filter(|w| w[0] == "-map")
            .map(|w| w[1].clone())
            .collect()
    }

    #[test]
    fn ffmpeg_args_map_the_chosen_audio_stream() {
        let x = ClipExtras {
            audio_stream: 1,
            ..ClipExtras::default()
        };
        assert_eq!(maps(&build(&film(), &x, HdrPath::Cpu)), ["0:v:0", "0:a:1"]);
        // A second input brings the sound (yt-dlp): its first stream.
        let mut two = film();
        two.inputs.push(StreamInput {
            url: "audio.m4a".into(),
            headers: Vec::new(),
            proxy: None,
        });
        assert_eq!(maps(&build(&two, &x, HdrPath::Cpu)), ["0:v:0", "1:a:0"]);
    }

    #[test]
    fn ffmpeg_args_burn_text_subtitles_from_film_time() {
        let mut o = film();
        o.start_at_s = 754.5;
        let x = ClipExtras {
            subtitles: Some(("subs.ass".into(), 754.5)),
            audio_stream: 1,
            ..ClipExtras::default()
        };
        let args = build(&o, &x, HdrPath::Cpu);
        let vf = after(&args, "-vf").unwrap();
        assert!(
            vf.contains(
                "format=yuv420p,setpts=PTS+754.500/TB,subtitles=subs.ass,setpts=PTS-754.500/TB"
            ),
            "{vf}"
        );
        assert_eq!(after(&args, "-ss").as_deref(), Some("754.5"));
    }

    /// Live text subtitles: their drawtext filters where file subtitles go (before the ticker),
    /// reading the text files of the clip folder every frame, and a faster progress report.
    #[test]
    fn ffmpeg_args_draw_live_text_subtitles_from_the_clip_folder() {
        use crate::pipeline::live_subs::{BOTTOM_FILE, SubtitleLayout, TOP_FILE};
        let mut o = film();
        o.overlay = Some("drawbox=x=0".into());
        let text = SubtitleLayout::new(1080, true).filter("../_fonts/arial-1.ttf");
        let x = ClipExtras {
            text_overlay: Some(text.clone()),
            ..ClipExtras::default()
        };
        let args = build(&o, &x, HdrPath::Cpu);
        let vf = after(&args, "-vf").unwrap();
        assert!(
            vf.contains(&format!("format=yuv420p,{text},drawbox=x=0")),
            "{vf}"
        );
        for file in [TOP_FILE, BOTTOM_FILE] {
            assert!(
                vf.contains(&format!("textfile={file}:reload=1:expansion=none")),
                "{vf}"
            );
        }
        assert_eq!(after(&args, "-stats_period").as_deref(), Some("0.25"));
        // Without them, no extra report.
        let plain = build(&o, &ClipExtras::default(), HdrPath::Cpu);
        assert_eq!(after(&plain, "-stats_period"), None);
    }

    #[test]
    fn ffmpeg_args_overlay_image_subtitles_after_scaling() {
        let x = ClipExtras {
            image_subtitle: Some(3),
            max_height: Some(720),
            fade_in_s: Some(1.0),
            ..ClipExtras::default()
        };
        let args = build(&film(), &x, HdrPath::Cpu);
        assert!(!args.contains(&"-vf".to_string()));
        let graph = after(&args, "-filter_complex").unwrap();
        assert_eq!(
            graph,
            "[0:v:0]scale=-2:'min(720,ih)':out_color_matrix=bt709:out_range=tv,format=yuv420p[v];\
             [0:s:3]scale=w='trunc(iw*0.666667)':h='trunc(ih*0.666667)',format=yuva420p[sub];\
             [v][sub]overlay=x='(W-w)/2':y='H-h':eof_action=pass:format=yuv420,format=yuv420p[vs];\
             [vs]fade=t=in:st=0:d=1[vout]"
        );
        assert_eq!(maps(&args), ["[vout]", "0:a:0"]);
        // At the source size nothing is scaled, and no later filter: a plain pass-through.
        let x = ClipExtras {
            image_subtitle: Some(0),
            ..ClipExtras::default()
        };
        let graph = after(&build(&film(), &x, HdrPath::Cpu), "-filter_complex").unwrap();
        assert!(graph.contains("[0:s:0]format=yuva420p[sub]"), "{graph}");
        assert!(graph.ends_with("[vs]null[vout]"), "{graph}");
    }

    #[test]
    fn ffmpeg_args_overlay_image_subtitles_after_the_gpu_hdr_download() {
        let mut o = film();
        o.info.codec = "hevc".into();
        o.info.height = 2160;
        o.info.hdr = true;
        o.encoder = VideoEncoder::H264Nvenc;
        let x = ClipExtras {
            image_subtitle: Some(1),
            max_height: Some(1080),
            ..ClipExtras::default()
        };
        for path in HdrPath::GPU {
            let args = build(&o, &x, path);
            assert!(args.contains(&"-hwaccel".to_string()), "{path:?}");
            let graph = after(&args, "-filter_complex").unwrap();
            let gpu = path.filter(1080).unwrap();
            assert!(
                graph.starts_with(&format!("[0:v:0]{gpu},format=yuv420p[v];[0:s:1]scale=")),
                "{graph}"
            );
            assert!(graph.contains("trunc(iw*0.500000)"), "{graph}");
            assert!(graph.contains("[v][sub]overlay="), "{graph}");
        }
    }

    #[test]
    fn ffmpeg_args_image_subtitles_are_ignored_when_the_video_is_copied() {
        let mut o = film();
        o.mode = VideoMode::Copy;
        let x = ClipExtras {
            image_subtitle: Some(0),
            ..ClipExtras::default()
        };
        let args = build(&o, &x, HdrPath::Cpu);
        assert_eq!(after(&args, "-c:v").as_deref(), Some("copy"));
        assert_eq!(maps(&args), ["0:v:0", "0:a:0"]);
    }
}
