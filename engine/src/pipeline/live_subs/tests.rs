use std::ffi::OsString;
use std::time::{Duration, Instant};

use super::cues::parse_time;
use super::*;
use crate::resolver::StreamInput;

fn strs(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn after(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().position(|a| a == flag)?;
    args.get(at + 1).cloned()
}

fn cue(start_s: f64, end_s: f64, text: &str) -> Cue {
    Cue {
        start_s,
        end_s,
        text: text.into(),
    }
}

#[test]
fn live_subs_parse_srt_cues_with_tags_and_entities() {
    let mut p = CueParser::new(CueFormat::Srt);
    let text = "1\r\n00:00:01,000 --> 00:00:02,500\r\n<i>Cześć,</i> {\\an8}świecie\r\n\
                drugi &amp; ostatni\r\n\r\n2\n00:01:02,250 --> 00:01:04,000\n<font color=\"#ff0\">Ż</font>\n\n";
    // In pieces cut anywhere (also inside a character of two bytes).
    let bytes = text.as_bytes();
    let mut cues = Vec::new();
    for piece in bytes.chunks(7) {
        cues.extend(p.push(piece));
    }
    cues.extend(p.finish());
    assert_eq!(
        cues,
        [
            cue(1.0, 2.5, "Cześć, świecie\ndrugi & ostatni"),
            cue(62.25, 64.0, "Ż")
        ]
    );
}

#[test]
fn live_subs_a_cue_comes_out_as_soon_as_its_block_ends() {
    let mut p = CueParser::new(CueFormat::Srt);
    assert!(
        p.push(b"1\n00:00:01,000 --> 00:00:02,000\nHello\n")
            .is_empty()
    );
    assert_eq!(p.push(b"\n"), [cue(1.0, 2.0, "Hello")]);
}

#[test]
fn live_subs_parse_webvtt_with_header_notes_and_settings() {
    let mut p = CueParser::new(CueFormat::WebVtt);
    let mut cues = p.push(
        b"WEBVTT\n\nNOTE a comment\nmore\n\n00:05.000 --> 00:07.500 align:start line:90%\n\
          <v Anna>Hi <c.yellow>there</c></v>\n\nid-2\n01:00:00.000 --> 01:00:01.000\n<00:00:01.000>Late\n",
    );
    cues.extend(p.finish());
    assert_eq!(
        cues,
        [cue(5.0, 7.5, "Hi there"), cue(3600.0, 3601.0, "Late")]
    );
}

#[test]
fn live_subs_parse_ass_dialogue_without_override_tags() {
    let mut p = CueParser::new(CueFormat::Ass);
    let head = "[Script Info]\nTitle: x\n\n[V4+ Styles]\n\
                Format: Name, Fontname, Fontsize\nStyle: Default,Arial,20\n\n[Events]\n\
                Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
    assert!(p.push(head.as_bytes()).is_empty());
    let cues = p.push(
        "Dialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,{\\i1}Pierwsza{\\i0} linia\\Ndruga, z przecinkiem\n\
         Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,{\\pos(10,20)\\an8}Na\\hgórze\n\
         Dialogue: 0,0:00:06.00,0:00:07.00,Default,,0,0,0,,{\\p1}m 0 0 l 100 0 100 100{\\p0}\n\
         Comment: 0,0:00:08.00,0:00:09.00,Default,,0,0,0,,not shown\n"
            .as_bytes(),
    );
    assert_eq!(
        cues,
        [
            cue(1.5, 3.0, "Pierwsza linia\ndruga, z przecinkiem"),
            cue(4.0, 5.0, "Na górze")
        ]
    );
}

#[test]
fn live_subs_ass_follows_its_own_format_line() {
    let mut p = CueParser::new(CueFormat::Ass);
    let cues =
        p.push(b"[Events]\nFormat: Start, End, Text\nDialogue: 0:00:10.00,0:00:11.00,Only, text\n");
    assert_eq!(cues, [cue(10.0, 11.0, "Only, text")]);
}

#[test]
fn live_subs_times_parse_in_every_format() {
    assert_eq!(parse_time("01:02:03,456"), Some(3723.456));
    assert_eq!(parse_time("0:00:01.50"), Some(1.5));
    assert_eq!(parse_time("02:03.5"), Some(123.5));
    assert_eq!(parse_time("x"), None);
    assert_eq!(parse_time("1:-2:00"), None);
}

#[test]
fn live_subs_timeline_shows_the_cues_on_screen() {
    let mut t = CueTimeline::default();
    t.add(cue(5.0, 8.0, "second"));
    t.add(cue(1.0, 3.0, "first"));
    t.add(cue(6.0, 7.0, "overlap"));
    t.add(cue(4.0, 4.0, "empty length"));
    assert_eq!(t.text_at(0.5), "");
    assert_eq!(t.text_at(1.0), "first");
    assert_eq!(t.text_at(2.999), "first");
    assert_eq!(t.text_at(3.0), "");
    assert_eq!(t.text_at(6.5), "second\noverlap");
    assert_eq!(t.text_at(7.5), "second");
    t.forget_before(4.0);
    assert_eq!(t.len(), 2);
    assert_eq!(t.text_at(5.5), "second");
}

#[test]
fn live_subs_wrap_fits_two_lines() {
    let layout = SubtitleLayout::new(1080, false);
    let font = f64::from(layout.font_px);
    let max = layout.max_width_px;
    let width = |s: &str| crate::pipeline::ticker::text_width_em(s) * font;
    // Short: one line, the lower one.
    assert_eq!(layout.lines("Hello"), [String::new(), "Hello".into()]);
    assert_eq!(layout.lines(""), [String::new(), String::new()]);
    // Its own two lines kept.
    assert_eq!(layout.lines("One\nTwo"), ["One".to_string(), "Two".into()]);
    // A long sentence wrapped into two lines that fit.
    let long = "To jest bardzo długie zdanie napisów, które na pewno nie zmieści się w jednej linii obrazu";
    let lines = wrap(long, font, max);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines.iter().all(|l| width(l) <= max), "{lines:?}");
    assert_eq!(lines.join(" "), long);
    // Three own lines that fit as two when joined.
    let lines = wrap("a\nb\nc", font, max);
    assert_eq!(lines, ["a b c"]);
    // Far too long: two lines, the second ending with "…".
    let lines = wrap(&"słowo ".repeat(100), font, max);
    assert_eq!(lines.len(), 2);
    assert!(lines[1].ends_with('…'), "{lines:?}");
    assert!(lines.iter().all(|l| width(l) <= max));
    // No spaces (Japanese): cut between characters.
    let lines = wrap(&"字".repeat(40), font, max);
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| width(l) <= max));
}

#[test]
fn live_subs_layout_scales_with_the_frame_and_sits_above_the_ticker() {
    let full = SubtitleLayout::new(1080, false);
    let small = SubtitleLayout::new(720, false);
    let ticker = SubtitleLayout::new(1080, true);
    assert_eq!(full.font_px, 46);
    assert_eq!(small.font_px, 31);
    assert!(small.max_width_px < full.max_width_px);
    assert!(ticker.bottom_px >= 48 + 60, "{ticker:?}");
    assert!(full.bottom_px < ticker.bottom_px);
    let f = full.filter("../_fonts/arial-1.ttf");
    assert!(
        f.contains("textfile=subtitle_top.txt:reload=1:expansion=none:fontsize=46"),
        "{f}"
    );
    assert!(f.contains("textfile=subtitle_bottom.txt:reload=1:expansion=none"));
    assert!(f.contains("fontcolor=white") && f.contains("x=(w-text_w)/2"));
    assert_eq!(f.matches("drawtext=").count(), 2);
}

#[test]
fn live_subs_text_files_are_rewritten_whole_and_never_empty_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    prepare_files(dir.path()).unwrap();
    let read = |name: &str| crate::pipeline::ticker::TickerText::read(&dir.path().join(name));
    let size = |name: &str| std::fs::metadata(dir.path().join(name)).unwrap().len();
    assert_eq!(read(TOP_FILE).unwrap(), "");
    assert_eq!(read(BOTTOM_FILE).unwrap(), "");
    let block = size(BOTTOM_FILE);
    assert!(block > 0);
    write_lines(dir.path(), &["Górna 100%".into(), "Dolna: 'x' \\N".into()]).unwrap();
    assert_eq!(read(TOP_FILE).unwrap(), "Górna 100%");
    assert_eq!(read(BOTTOM_FILE).unwrap(), "Dolna: 'x' \\N");
    // A shorter text leaves nothing of the longer one; the size never changes.
    write_lines(dir.path(), &[String::new(), "ok".into()]).unwrap();
    assert_eq!(read(TOP_FILE).unwrap(), "");
    assert_eq!(read(BOTTOM_FILE).unwrap(), "ok");
    assert_eq!(size(TOP_FILE), block);
    assert_eq!(size(BOTTOM_FILE), block);
}

#[test]
fn live_subs_sidecar_reads_only_the_chosen_stream_from_the_clip_position() {
    let torrent = StreamInput {
        url: "http://127.0.0.1:8080/internal/torrent/abc/0".into(),
        headers: Vec::new(),
        proxy: None,
    };
    let s = sidecar_args(&torrent, 2, 754.5);
    let args = strs(&s.args);
    assert_eq!(after(&args, "-map").as_deref(), Some("0:s:2"));
    assert_eq!(after(&args, "-ss").as_deref(), Some("752.500"));
    assert!((s.shift_s - 2.0).abs() < 1e-9);
    assert_eq!(after(&args, "-c:s").as_deref(), Some("ass"));
    assert_eq!(after(&args, "-f").as_deref(), Some("ass"));
    assert_eq!(after(&args, "-ignore_readorder").as_deref(), Some("1"));
    assert_eq!(after(&args, "-readrate").as_deref(), Some("2"));
    assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    // The input options come before the seek, the seek before the input.
    let ss = args.iter().position(|a| a == "-ss").unwrap();
    let i = args.iter().position(|a| a == "-i").unwrap();
    let reconnect = args.iter().position(|a| a == "-reconnect").unwrap();
    assert!(reconnect < ss && ss < i);
    assert_eq!(args[i + 1], torrent.url);
    // From the start: no seek, nothing to shift.
    let s = sidecar_args(&torrent, 0, 1.5);
    assert_eq!(after(&strs(&s.args), "-ss"), None);
    assert!((s.shift_s - 1.5).abs() < 1e-9);
    // A viewer's address goes through the egress proxy; a file reads only files.
    let viewer = StreamInput {
        url: "https://cdn.example/film.mkv".into(),
        headers: Vec::new(),
        proxy: Some("http://127.0.0.1:9000".into()),
    };
    let args = strs(&sidecar_args(&viewer, 1, 0.0).args);
    assert_eq!(
        after(&args, "-http_proxy").as_deref(),
        Some("http://127.0.0.1:9000")
    );
    let file = StreamInput {
        url: "D:/films/a.mkv".into(),
        headers: Vec::new(),
        proxy: None,
    };
    let args = strs(&sidecar_args(&file, 1, 0.0).args);
    assert_eq!(after(&args, "-protocol_whitelist").as_deref(), Some("file"));
}

/// A seek is a new clip: its sidecar starts from the new position (and maps its cues onto
/// the new clip's clock), the old one with its clip.
#[test]
fn live_subs_a_seek_restarts_the_sidecar_from_the_new_position() {
    let input = StreamInput {
        url: "http://127.0.0.1:8080/internal/torrent/abc/0".into(),
        headers: Vec::new(),
        proxy: None,
    };
    let first = sidecar_args(&input, 0, 0.0);
    let seeked = sidecar_args(&input, 0, 1800.0);
    assert_eq!(after(&strs(&first.args), "-ss"), None);
    assert_eq!(
        after(&strs(&seeked.args), "-ss").as_deref(),
        Some("1798.000")
    );
    // A cue the sidecar reports 7 s into its reading is 5 s into the new clip.
    let mut t = CueTimeline::default();
    let mut c = cue(7.0, 9.0, "after the seek");
    c.start_s -= seeked.shift_s;
    c.end_s -= seeked.shift_s;
    t.add(c);
    assert_eq!(t.text_at(5.5), "after the seek");
}

/// The owner's sync offset shifts the cue timeline: +1.5 s reads 1.5 s further back and shows
/// each cue 1.5 s later; −0.5 s shows it earlier.
#[test]
fn live_subs_the_sync_offset_shifts_the_cue_timeline() {
    let input = StreamInput {
        url: "http://127.0.0.1:8080/internal/torrent/abc/0".into(),
        headers: Vec::new(),
        proxy: None,
    };
    let later = sidecar_args_offset(&input, 0, 100.0, 1.5);
    assert_eq!(after(&strs(&later.args), "-ss").as_deref(), Some("96.500"));
    // A cue at film second 101 (sidecar second 4.5) is on screen at clip second 2.5.
    let mut t = CueTimeline::default();
    let mut c = cue(4.5, 6.0, "later");
    c.start_s -= later.shift_s;
    c.end_s -= later.shift_s;
    t.add(c);
    assert_eq!(t.text_at(2.0), "");
    assert_eq!(t.text_at(2.6), "later");
    let earlier = sidecar_args_offset(&input, 0, 100.0, -0.5);
    assert_eq!(
        after(&strs(&earlier.args), "-ss").as_deref(),
        Some("98.000")
    );
    assert!((earlier.shift_s - 2.5).abs() < 1e-9);
    assert_eq!(
        sidecar_args_offset(&input, 0, 100.0, 0.0),
        sidecar_args(&input, 0, 100.0)
    );
}

#[test]
fn live_subs_clock_follows_the_progress_and_never_goes_back() {
    let mut clock = ClipClock::default();
    let t0 = Instant::now();
    assert_eq!(clock.observe(None, t0), 0.0);
    assert_eq!(clock.observe(Some(10.0), t0), 10.0);
    // A report 0.5 s later at 1.5×.
    let t1 = t0 + Duration::from_millis(500);
    assert!((clock.observe(Some(10.75), t1) - 10.75).abs() < 1e-9);
    // Between reports it runs on at that rate…
    let mid = clock.observe(Some(10.75), t1 + Duration::from_millis(200));
    assert!((mid - 11.05).abs() < 1e-6, "{mid}");
    // …at most a little while (a stalled clip does not run away).
    let late = clock.observe(Some(10.75), t1 + Duration::from_secs(5));
    assert!((late - (10.75 + 0.6 * 1.5)).abs() < 1e-6, "{late}");
    // A report behind what was shown does not move it back.
    let back = clock.observe(Some(10.9), t1 + Duration::from_millis(5100));
    assert!(back >= late);
}

#[test]
fn live_subs_font_follows_the_script_of_the_cue() {
    use super::fonts::{script_of_lang, windows_font_file, windows_fonts};
    // The cue's own script.
    assert_eq!(script_of("Zażółć gęślą jaźń"), Script::Latin);
    assert_eq!(script_of("Привет, мир"), Script::Latin);
    assert_eq!(script_of("Γειά σου"), Script::Latin);
    assert_eq!(script_of("안녕하세요"), Script::Hangul);
    assert_eq!(script_of("こんにちは、世界"), Script::Japanese);
    assert_eq!(script_of("你好，世界"), Script::Han);
    assert_eq!(script_of("สวัสดี"), Script::Thai);
    assert_eq!(script_of("مرحبا بالعالم"), Script::Arabic);
    assert_eq!(script_of("שלום עולם"), Script::Hebrew);
    assert_eq!(script_of("- OK! 안녕"), Script::Hangul);
    // The track's language.
    assert_eq!(script_of_lang("kor"), Some(Script::Hangul));
    assert_eq!(script_of_lang("ZH"), Some(Script::Han));
    assert_eq!(script_of_lang("jpn"), Some(Script::Japanese));
    assert_eq!(script_of_lang("pol"), Some(Script::Latin));
    assert_eq!(script_of_lang("rus"), Some(Script::Latin));
    assert_eq!(script_of_lang("und"), None);
    assert_eq!(script_of_lang(""), None);
    // Slots: the default font first, the language's, or the usual ones when it is unknown.
    assert_eq!(slot_scripts("pol"), [Script::Latin]);
    assert_eq!(slot_scripts("ko"), [Script::Latin, Script::Hangul]);
    assert_eq!(slot_scripts("ara"), [Script::Latin, Script::Arabic]);
    assert!(slot_scripts("und").len() > 2);
    // A cue goes to its script's slot, or one whose font covers it, or the default one.
    let slots = [Script::Latin, Script::Han, Script::Hangul, Script::Arabic];
    assert_eq!(slot_for(Script::Hangul, &slots), 2);
    assert_eq!(slot_for(Script::Japanese, &slots), 1);
    assert_eq!(slot_for(Script::Hebrew, &slots), 3);
    assert_eq!(slot_for(Script::Thai, &slots), 0);
    assert_eq!(slot_for(Script::Latin, &slots), 0);
    assert_eq!(slot_for(Script::Han, &[Script::Latin, Script::Japanese]), 1);
    // Windows fonts: the first one there, none when missing.
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(windows_font_file(Script::Hangul, dir.path()), None);
    std::fs::write(dir.path().join("simsun.ttc"), b"x").unwrap();
    assert_eq!(
        windows_font_file(Script::Han, dir.path()),
        Some(dir.path().join("simsun.ttc"))
    );
    assert_eq!(windows_fonts(Script::Hangul)[0], "malgun.ttf");
    assert_eq!(windows_fonts(Script::Arabic)[0], "segoeui.ttf");
    assert_eq!(windows_fonts(Script::Thai)[0], "LeelawUI.ttf");
}

#[test]
fn live_subs_each_font_slot_has_its_own_files_and_filters() {
    let layout = SubtitleLayout::new(1080, false);
    let f = layout.filter_fonts(&[
        FontArg::File("../_fonts/arial-1.ttf".into()),
        FontArg::Name("Noto Sans CJK KR".into()),
    ]);
    assert_eq!(f.matches("drawtext=").count(), 4);
    assert!(f.contains("fontfile=../_fonts/arial-1.ttf:textfile=subtitle_top.txt"));
    assert!(f.contains("font='Noto Sans CJK KR':textfile=subtitle_top_1.txt"));
    assert!(f.contains("textfile=subtitle_bottom_1.txt"));
    assert_eq!(f.contains("text_shaping=1"), cfg!(windows));
    let dir = tempfile::tempdir().unwrap();
    prepare_slots(dir.path(), 3).unwrap();
    for slot in 0..3 {
        let (top, bottom) = slot_files(slot);
        assert!(dir.path().join(top).is_file());
        assert!(dir.path().join(bottom).is_file());
    }
    write_slot(dir.path(), 2, &[String::new(), "안녕".into()]).unwrap();
    let kept = std::fs::read(dir.path().join("subtitle_bottom_2.txt")).unwrap();
    assert!(kept.starts_with("안녕".as_bytes()));
}
#[test]
fn live_subs_ass_brace_without_its_close_stays_text() {
    use super::cues::clean_ass;
    assert_eq!(clean_ass(r"{\i1}Hi {there"), "Hi {there");
    assert_eq!(clean_ass("a{b}c{"), "ac{");
    assert_eq!(
        clean_ass(r"Zażółć {\b1}gęślą{\b0}\Njaźń"),
        "Zażółć gęślą\njaźń"
    );
    assert_eq!(clean_ass(r"{\p1}m 0 0 {x"), "");
}

#[test]
fn live_subs_hostile_braces_are_cleaned_in_one_pass() {
    use super::cues::clean_ass;
    let started = Instant::now();
    let opens = "{".repeat(200 * 1024);
    let cleaned = clean_ass(&opens);
    assert!(cleaned.len() <= 4096 && cleaned.chars().all(|c| c == '{'));
    let pairs = "{a}".repeat(70 * 1024);
    // Cut at 4096 bytes: the last brace there has lost its close and stays text.
    assert_eq!(clean_ass(&pairs), "{");
    let tail = format!("{}{}", "x".repeat(10_000), "{y}");
    assert_eq!(clean_ass(&tail).len(), 4096);
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "{:?}",
        started.elapsed()
    );
    // A multi-byte character at the cut is not split.
    let wide = "ż".repeat(3000);
    assert!(clean_ass(&wide).chars().all(|c| c == 'ż'));
}

#[test]
fn live_subs_only_a_web_source_is_a_second_reader() {
    assert!(run::is_web_source("https://cdn.example/film.mkv"));
    assert!(run::is_web_source("http://10.0.0.5/film.mkv"));
    assert!(!run::is_web_source(
        "http://127.0.0.1:8080/internal/torrent/abc/0"
    ));
    assert!(!run::is_web_source("http://localhost:8080/x"));
    assert!(!run::is_web_source("http://[::1]:8080/x"));
    assert!(!run::is_web_source(r"C:\Films\a.mkv"));
    assert!(!run::is_web_source("file:///C:/Films/a.mkv"));
    let web = StreamInput {
        url: "https://cdn.example/film.mkv".into(),
        headers: Vec::new(),
        proxy: None,
    };
    assert!(sidecar_args(&web, 0, 0.0).web_source);
}
