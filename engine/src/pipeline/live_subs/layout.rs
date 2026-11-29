//! How the subtitles are drawn: two lines at most, wrapped by the engine to the picture's
//! width, white with a dark outline and shadow, centred at the bottom (above the ticker's band
//! when the ticker is on).

use crate::pipeline::ticker::text_width_em;

/// The lower line (a one-line subtitle uses only this one), in the clip's folder.
pub const BOTTOM_FILE: &str = "subtitle_bottom.txt";
/// The upper line of a two-line subtitle.
pub const TOP_FILE: &str = "subtitle_top.txt";

// Layout in a 1080p frame; other heights scale it.
const REF_HEIGHT: f64 = 1080.0;
const FONT_PX: f64 = 46.0;
const LINE_GAP: f64 = 1.25;
/// Without the ticker: the lower line's bottom this far above the frame's.
const MARGIN_PX: f64 = 54.0;
/// With the ticker: above its band (its bottom 48 + height 60) and a gap.
const TICKER_MARGIN_PX: f64 = 48.0 + 60.0 + 16.0;
/// A line is at most this many frame heights wide: 90 % of a 4:3 picture (wider pictures
/// keep the same lines, as a reader's eye prefers).
const MAX_WIDTH_PER_HEIGHT: f64 = 1.2;
const OUTLINE_PX: f64 = 2.5;
const SHADOW_PX: f64 = 2.0;

/// Where and how large the subtitles of one clip are drawn (pixels of its output frame).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubtitleLayout {
    pub font_px: u32,
    pub line_px: u32,
    /// The lower line's bottom above the frame's bottom.
    pub bottom_px: u32,
    pub max_width_px: f64,
}

impl SubtitleLayout {
    /// For a converted frame `frame_height` tall; `ticker`: the info ticker is drawn too.
    pub fn new(frame_height: u32, ticker: bool) -> Self {
        let h = if frame_height == 0 {
            REF_HEIGHT
        } else {
            f64::from(frame_height)
        };
        let k = h / REF_HEIGHT;
        let px = |v: f64| ((v * k).round() as u32).max(1);
        let font_px = px(FONT_PX).max(10);
        Self {
            font_px,
            line_px: (f64::from(font_px) * LINE_GAP).round() as u32,
            bottom_px: px(if ticker { TICKER_MARGIN_PX } else { MARGIN_PX }),
            max_width_px: h * MAX_WIDTH_PER_HEIGHT,
        }
    }

    /// The text of `[top, bottom]` for a cue's text (`""` both between cues).
    pub fn lines(&self, text: &str) -> [String; 2] {
        let mut lines = wrap(text, f64::from(self.font_px), self.max_width_px);
        let bottom = lines.pop().unwrap_or_default();
        let top = lines.pop().unwrap_or_default();
        [top, bottom]
    }

    /// The two `drawtext` filters (one input, one output) reading [`TOP_FILE`] and
    /// [`BOTTOM_FILE`] from ffmpeg's working folder every frame, `font` named relative to it.
    pub fn filter(&self, font: &str) -> String {
        self.filter_fonts(&[FontArg::File(font.to_string())])
    }

    /// [`Self::filter`] for each slot's font (see [`super::fonts`]): two `drawtext` per slot,
    /// reading [`slot_files`]; with `text_shaping=1` where the bundled ffmpeg has it (Windows),
    /// so Arabic and Hebrew are joined and ordered right to left.
    pub fn filter_fonts(&self, fonts: &[FontArg]) -> String {
        let k = f64::from(self.font_px) / FONT_PX;
        let px = |v: f64| ((v * k).round() as u32).max(1);
        let bottom_top = self.bottom_px + self.font_px;
        let top_top = bottom_top + self.line_px;
        let shaping = if cfg!(windows) { ":text_shaping=1" } else { "" };
        let draw = |font: &FontArg, file: &str, from_bottom: u32| {
            format!(
                "drawtext={font}:textfile={file}:reload=1:expansion=none:\
                 fontsize={size}:fontcolor=white:borderw={outline}:bordercolor=black@0.85:\
                 shadowcolor=black@0.5:shadowx={shadow}:shadowy={shadow}:\
                 x=(w-text_w)/2:y=h-{from_bottom}{shaping}",
                font = font.option(),
                size = self.font_px,
                outline = px(OUTLINE_PX),
                shadow = px(SHADOW_PX),
            )
        };
        fonts
            .iter()
            .enumerate()
            .flat_map(|(slot, font)| {
                let (top, bottom) = slot_files(slot);
                [draw(font, &top, top_top), draw(font, &bottom, bottom_top)]
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// A slot's font in a `drawtext`: a file relative to ffmpeg's working folder, or (Linux) a
/// fontconfig name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontArg {
    File(String),
    Name(String),
}

impl FontArg {
    fn option(&self) -> String {
        match self {
            Self::File(file) => {
                debug_assert!(
                    file.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
                );
                format!("fontfile={file}")
            }
            Self::Name(name) => {
                debug_assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' '));
                format!("font='{name}'")
            }
        }
    }
}

/// The text files of slot `slot`: `(upper line, lower line)`; slot 0 is [`TOP_FILE`] and
/// [`BOTTOM_FILE`].
pub fn slot_files(slot: usize) -> (String, String) {
    if slot == 0 {
        (TOP_FILE.to_string(), BOTTOM_FILE.to_string())
    } else {
        (
            format!("subtitle_top_{slot}.txt"),
            format!("subtitle_bottom_{slot}.txt"),
        )
    }
}

fn width(text: &str, font_px: f64) -> f64 {
    text_width_em(text) * font_px
}

/// `text` in at most two lines of at most `max_px` at `font_px`: its own line breaks kept
/// when they fit, else the whole text wrapped again as one; what does not fit in two lines
/// ends the second with "…".
pub fn wrap(text: &str, font_px: f64, max_px: f64) -> Vec<String> {
    let paragraphs: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut lines: Vec<String> = paragraphs
        .iter()
        .flat_map(|p| wrap_paragraph(p, font_px, max_px))
        .collect();
    if lines.len() > 2 {
        lines = wrap_paragraph(&paragraphs.join(" "), font_px, max_px);
    }
    if lines.len() > 2 {
        let rest = lines[1..].join(" ");
        lines.truncate(1);
        lines.push(fit(&rest, font_px, max_px));
    }
    lines
}

/// Greedy wrapping at spaces; a word wider than the line is cut between characters (also
/// Japanese or Chinese text without spaces).
fn wrap_paragraph(text: &str, font_px: f64, max_px: f64) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let candidate = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if width(&candidate, font_px) <= max_px {
            line = candidate;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for c in word.chars() {
            let mut next = line.clone();
            next.push(c);
            if !line.is_empty() && width(&next, font_px) > max_px {
                lines.push(std::mem::take(&mut line));
                line.push(c);
            } else {
                line = next;
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// `text` cut with "…" to at most `max_px`.
fn fit(text: &str, font_px: f64, max_px: f64) -> String {
    if width(text, font_px) <= max_px {
        return text.to_string();
    }
    let room = max_px - width("…", font_px);
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if width(&out, font_px) > room {
            out.pop();
            break;
        }
    }
    format!("{}…", out.trim_end())
}
