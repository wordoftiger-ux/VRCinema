//! Subtitle cues read as they come (SRT, WebVTT, ASS) and the timeline the drawn text follows.

/// One subtitle: plain text (lines split by `\n`) shown from `start_s` until `end_s`.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub start_s: f64,
    pub end_s: f64,
    pub text: String,
}

/// The text formats a parser reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueFormat {
    /// SubRip; WebVTT reads the same way (its header, notes and cue settings are skipped).
    Srt,
    WebVtt,
    /// ASS / SSA `Dialogue:` lines (override tags stripped, `\N` a line break).
    Ass,
}

/// A cue without an end of its own (a stream without durations) shows this long.
const DEFAULT_CUE_S: f64 = 4.0;
/// Longest line kept (a longer one is cut there): bounded memory for any input.
const MAX_LINE_BYTES: usize = 64 * 1024;
/// Most characters of one cue's text.
const MAX_CUE_CHARS: usize = 1000;
/// The raw text of a cue read at most (bytes; the rest is dropped before cleaning).
const MAX_RAW_CUE_BYTES: usize = 4096;
/// Most cues the timeline keeps (the oldest go first).
pub const MAX_CUES: usize = 5000;

/// Reads cues from a text that arrives in pieces (ffmpeg's output on a pipe): only whole lines
/// are read, the rest waits for the next piece.
#[derive(Debug)]
pub struct CueParser {
    format: CueFormat,
    partial: Vec<u8>,
    /// SRT/WebVTT: the cue being read (its times and lines so far).
    pending: Option<(f64, f64, Vec<String>)>,
    /// ASS: inside `[Events]`.
    events: bool,
    /// ASS: positions of Start, End and Text in a `Dialogue:` line, and its field count.
    fields: (usize, usize, usize, usize),
}

impl CueParser {
    pub fn new(format: CueFormat) -> Self {
        Self {
            format,
            partial: Vec::new(),
            pending: None,
            events: false,
            // ASS's usual `Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV,
            // Effect, Text`.
            fields: (1, 2, 9, 10),
        }
    }

    /// The cues completed by `bytes`.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Cue> {
        let mut cues = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                let line = std::mem::take(&mut self.partial);
                let text = String::from_utf8_lossy(&line);
                self.line(text.trim_end_matches('\r'), &mut cues);
            } else if self.partial.len() < MAX_LINE_BYTES {
                self.partial.push(b);
            }
        }
        cues
    }

    /// The cues left when the input has ended (a last line without its line break).
    pub fn finish(&mut self) -> Vec<Cue> {
        let mut cues = self.push(b"\n");
        if let Some(cue) = self.pending.take().and_then(block_cue) {
            cues.push(cue);
        }
        cues
    }

    fn line(&mut self, line: &str, cues: &mut Vec<Cue>) {
        match self.format {
            CueFormat::Srt | CueFormat::WebVtt => self.block_line(line, cues),
            CueFormat::Ass => self.ass_line(line, cues),
        }
    }

    fn block_line(&mut self, line: &str, cues: &mut Vec<Cue>) {
        let trimmed = line.trim();
        if let Some((start, end)) = timing_line(trimmed) {
            if let Some(cue) = self.pending.take().and_then(block_cue) {
                cues.push(cue);
            }
            self.pending = Some((start, end, Vec::new()));
        } else if trimmed.is_empty() {
            if let Some(cue) = self.pending.take().and_then(block_cue) {
                cues.push(cue);
            }
        } else if let Some((_, _, lines)) = &mut self.pending {
            lines.push(trimmed.to_string());
        }
    }

    fn ass_line(&mut self, line: &str, cues: &mut Vec<Cue>) {
        let trimmed = line.trim_start_matches('\u{feff}').trim_start();
        if trimmed.starts_with('[') {
            self.events = trimmed.eq_ignore_ascii_case("[events]");
            return;
        }
        if let Some(format) = strip_prefix_ci(trimmed, "format:") {
            if self.events {
                let names: Vec<String> = format
                    .split(',')
                    .map(|f| f.trim().to_ascii_lowercase())
                    .collect();
                let at = |name: &str| names.iter().position(|n| n == name);
                if let (Some(s), Some(e), Some(t)) = (at("start"), at("end"), at("text")) {
                    self.fields = (s, e, t, names.len());
                }
            }
            return;
        }
        let Some(rest) = strip_prefix_ci(trimmed, "dialogue:") else {
            return;
        };
        let (start_at, end_at, text_at, count) = self.fields;
        let parts: Vec<&str> = rest.splitn(count, ',').collect();
        let (Some(start), Some(end), Some(text)) = (
            parts.get(start_at).and_then(|s| parse_time(s)),
            parts.get(end_at).and_then(|s| parse_time(s)),
            parts.get(text_at),
        ) else {
            return;
        };
        if let Some(cue) = make_cue(start, end, &clean_ass(text)) {
            cues.push(cue);
        }
    }
}

fn strip_prefix_ci<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let head = line.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &line[prefix.len()..])
}

/// `00:00:01,000 --> 00:00:02,500` (SRT) or `00:01.000 --> 00:02.500 align:start` (WebVTT).
fn timing_line(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    let start = parse_time(left.trim())?;
    let end = parse_time(right.split_whitespace().next()?)?;
    Some((start, end))
}

/// `H:MM:SS.cc`, `HH:MM:SS,mmm` or `MM:SS.mmm` in seconds.
pub fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim().replace(',', ".");
    let parts: Vec<&str> = text.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [h, m, s] => (*h, *m, *s),
        [m, s] => ("0", *m, *s),
        _ => return None,
    };
    let h: f64 = h.trim().parse().ok()?;
    let m: f64 = m.trim().parse().ok()?;
    let s: f64 = s.trim().parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    (total.is_finite() && total >= 0.0 && h >= 0.0 && m >= 0.0 && s >= 0.0).then_some(total)
}

fn block_cue((start, end, lines): (f64, f64, Vec<String>)) -> Option<Cue> {
    make_cue(start, end, &clean_markup(&lines.join("\n")))
}

fn make_cue(start: f64, end: f64, text: &str) -> Option<Cue> {
    let text = tidy(text);
    if text.is_empty() {
        return None;
    }
    let end = if end > start {
        end
    } else {
        start + DEFAULT_CUE_S
    };
    Some(Cue {
        start_s: start,
        end_s: end,
        text,
    })
}

/// Lines trimmed, empty ones dropped, control characters gone, at most [`MAX_CUE_CHARS`].
fn tidy(text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(|l| {
            l.chars()
                .map(|c| if c == '\t' { ' ' } else { c })
                .filter(|c| !c.is_control() && *c != '\u{feff}')
                .collect::<String>()
        })
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    lines.join("\n").chars().take(MAX_CUE_CHARS).collect()
}

/// SRT/WebVTT text without its tags (`<i>`, `<font …>`, `<c.x>`, `<00:01.000>`), ASS tags some
/// SRT files carry (`{\an8}`), and with the usual entities decoded.
pub fn clean_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let closing = match c {
            '<' => Some('>'),
            '{' if rest[1..].starts_with('\\') => Some('}'),
            _ => None,
        };
        if let Some(end) = closing.and_then(|close| rest.find(close)) {
            rest = &rest[end + 1..];
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    decode_entities(&out)
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = text.to_string();
    for (entity, plain) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&nbsp;", " "),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&lrm;", ""),
        ("&rlm;", ""),
        ("&amp;", "&"),
    ] {
        out = out.replace(entity, plain);
    }
    out
}

/// ASS text as plain text: override blocks (`{\i1}`, `{\pos(…)}`) dropped, drawings
/// (`{\p1}` … `{\p0}`) dropped whole, `\N` / `\n` line breaks, `\h` a space. Only the first
/// [`MAX_RAW_CUE_BYTES`] are read; one pass (each brace's close is looked for once).
pub fn clean_ass(text: &str) -> String {
    let mut cut = text.len().min(MAX_RAW_CUE_BYTES);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let text = &text[..cut];
    let mut out = String::with_capacity(text.len());
    let mut drawing = false;
    // Set once no `}` is left: every later `{` is text.
    let mut no_close = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                let rest = chars.as_str();
                let close = if no_close { None } else { rest.find('}') };
                let Some(close) = close else {
                    // No closing brace: no override block, the text as it is.
                    no_close = true;
                    if !drawing {
                        out.push('{');
                    }
                    continue;
                };
                if let Some(scale) = drawing_scale(&rest[..close]) {
                    drawing = scale > 0;
                }
                chars = rest[close + 1..].chars();
            }
            _ if drawing => {}
            '\\' => match chars.clone().next() {
                Some('N' | 'n') => {
                    chars.next();
                    out.push('\n');
                }
                Some('h') => {
                    chars.next();
                    out.push(' ');
                }
                _ => out.push('\\'),
            },
            c => out.push(c),
        }
    }
    out
}

/// The last `\p<n>` of an override block (`\pos`, `\pbo` are other tags).
fn drawing_scale(block: &str) -> Option<u32> {
    let mut found = None;
    for tag in block.split('\\').skip(1) {
        if let Some(n) = tag.strip_prefix('p') {
            let digits: String = n.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty() && digits.len() == n.trim_end().len() {
                found = digits.parse().ok();
            }
        }
    }
    found
}

/// The cues of a clip, in clip seconds, ordered by start.
#[derive(Debug, Default)]
pub struct CueTimeline {
    cues: Vec<Cue>,
}

impl CueTimeline {
    pub fn add(&mut self, cue: Cue) {
        if !(cue.start_s.is_finite() && cue.end_s.is_finite() && cue.end_s > cue.start_s) {
            return;
        }
        if self.cues.len() >= MAX_CUES {
            self.cues.remove(0);
        }
        let at = self.cues.partition_point(|c| c.start_s <= cue.start_s);
        self.cues.insert(at, cue);
    }

    /// The text shown at `t`: every cue on screen then (in their order), one per line.
    pub fn text_at(&self, t: f64) -> String {
        let mut texts: Vec<&str> = Vec::new();
        for cue in self
            .cues
            .iter()
            .take_while(|c| c.start_s <= t)
            .filter(|c| t < c.end_s)
        {
            if !texts.contains(&cue.text.as_str()) {
                texts.push(&cue.text);
            }
        }
        texts.join("\n")
    }

    /// Forgets the cues that ended before `t`.
    pub fn forget_before(&mut self, t: f64) {
        self.cues.retain(|c| c.end_s >= t);
    }

    pub fn len(&self) -> usize {
        self.cues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }
}
