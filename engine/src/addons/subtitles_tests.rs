use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::addons::{AddonHttp, Manifest};

/// A fake network: JSON answers and file bytes by address.
#[derive(Default)]
struct FakeNet {
    answers: HashMap<String, Result<Value, AddonError>>,
    files: HashMap<String, Vec<u8>>,
    downloads: AtomicUsize,
    asked: AtomicUsize,
}

#[async_trait]
impl AddonHttp for FakeNet {
    async fn get_json(&self, url: &str, _timeout: Duration) -> Result<Value, AddonError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.answers
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(AddonError::unreachable()))
    }

    async fn get_bytes(
        &self,
        url: &str,
        _timeout: Duration,
        _max: usize,
    ) -> Result<Vec<u8>, AddonError> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        self.files
            .get(url)
            .cloned()
            .ok_or_else(AddonError::unreachable)
    }
}

fn subs_manifest(name: &str) -> Manifest {
    Manifest::parse(&json!({
        "id": name, "name": name, "version": "1.0.0",
        "resources": ["subtitles"], "types": ["movie", "series"], "idPrefixes": ["tt"],
    }))
    .unwrap()
}

fn entry(base: &str, name: &str) -> (String, Manifest) {
    (format!("{base}/manifest.json"), subs_manifest(name))
}

fn sub(key: &str, lang: &str, title: &str) -> AddonSubtitle {
    AddonSubtitle {
        key: key.into(),
        addon: "Subs".into(),
        lang: lang.into(),
        url: format!("https://subs.example/{key}.srt"),
        title: title.into(),
    }
}

fn keys(subs: &[AddonSubtitle]) -> Vec<&str> {
    subs.iter().map(|s| s.key.as_str()).collect()
}

const SRT: &str = "1\n00:00:01,000 --> 00:00:02,500\nHello\n\n";

#[test]
fn subtitles_addon_url_carries_the_file_name_and_size() {
    let m = "https://os.example/manifest.json";
    let extra = SubtitleExtra {
        filename: Some("The Matrix (1999).mkv".into()),
        video_size: Some(123_456),
    };
    assert_eq!(
        subtitles_url(m, "movie", "tt0133093", &extra),
        "https://os.example/subtitles/movie/tt0133093/filename=The%20Matrix%20%281999%29.mkv&videoSize=123456.json"
    );
    assert_eq!(
        subtitles_url(m, "series", "tt1:1:2", &SubtitleExtra::default()),
        "https://os.example/subtitles/series/tt1:1:2.json"
    );
}

#[tokio::test]
async fn subtitles_addon_answers_are_read_and_a_bad_or_huge_one_is_skipped() {
    let extra = SubtitleExtra::default();
    let url = |base: &str| format!("{base}/subtitles/movie/tt1.json");
    let mut net = FakeNet::default();
    net.answers.insert(
        url("https://one.example"),
        Ok(json!({"subtitles": [
            {"id": "1", "url": "https://dl.example/1.srt", "lang": "pol"},
            {"id": "2", "url": "http://dl.example/2.srt", "lang": "pol"},
            {"id": "3", "url": "ftp://dl.example/3.srt", "lang": "eng"},
            {"id": "4", "url": "https://dl.example/4.srt", "lang": "<script>"},
            {"url": "https://dl.example/5.srt", "lang": "eng", "title": "The.Matrix.1080p"},
            "nonsense",
        ]})),
    );
    // Not the protocol's shape; a body over the size cap (the HTTP layer refuses it).
    net.answers
        .insert(url("https://bad.example"), Ok(json!({"subtitles": "x"})));
    net.answers
        .insert(url("https://huge.example"), Err(AddonError::invalid()));
    net.answers.insert(
        url("https://two.example"),
        Ok(json!({"subtitles": [
            {"id": "9", "url": "https://dl.example/1.srt", "lang": "pol"},
            {"id": "10", "url": "https://dl.example/10.srt", "lang": "eng"},
        ]})),
    );
    let client = AddonClient::new(Arc::new(net));
    let mut catalog = subs_manifest("Catalog");
    catalog.resources[0].name = "catalog".into();
    let addons = vec![
        entry("https://one.example", "One"),
        entry("https://bad.example", "Bad"),
        entry("https://huge.example", "Huge"),
        ("https://cat.example/manifest.json".into(), catalog),
        entry("https://two.example", "Two"),
    ];
    let found = client
        .subtitles(&addons, "movie", "tt1", &extra)
        .await
        .unwrap();
    let urls: Vec<&str> = found.iter().map(|s| s.url.as_str()).collect();
    // https only, each address once (the second addon's copy of 1.srt is dropped).
    assert_eq!(
        urls,
        [
            "https://dl.example/1.srt",
            "https://dl.example/4.srt",
            "https://dl.example/5.srt",
            "https://dl.example/10.srt"
        ]
    );
    assert_eq!(found[0].addon, "One");
    assert_eq!(found[0].lang, "pol");
    assert_eq!(
        found[1].lang, "",
        "a language that is not a code is dropped"
    );
    assert_eq!(found[2].title, "The.Matrix.1080p");
    assert_eq!(found[3].addon, "Two");
    assert!(
        found
            .iter()
            .all(|s| s.key.len() == 13 && s.key.starts_with('a'))
    );
    assert_ne!(found[0].key, found[1].key);
    // The keys stay the same for the same answer.
    let again = client
        .subtitles(&addons, "movie", "tt1", &extra)
        .await
        .unwrap();
    assert_eq!(keys(&again), keys(&found));
    // Nobody answered: nothing (kept lists stay as they were).
    let only_bad = vec![entry("https://huge.example", "Huge")];
    assert_eq!(
        client.subtitles(&only_bad, "movie", "tt1", &extra).await,
        None
    );
    // An id the addon does not take is never asked.
    assert_eq!(
        client.subtitles(&addons, "movie", "kitsu:1", &extra).await,
        None
    );
}

#[test]
fn subtitles_addon_ranking_follows_the_languages_then_the_file_name() {
    let prefs = vec!["pl".to_string(), "en".to_string()];
    let file = "The.Matrix.1999.1080p.BluRay.x264-GRP.mkv";
    let list = vec![
        sub("a1", "eng", ""),
        sub("a2", "fre", ""),
        sub("a3", "pol", "Matrix.1999.DVDRip"),
        sub("a4", "pol", "The.Matrix.1999.1080p.BluRay.x264-GRP"),
        sub("a5", "pol", ""),
        sub("a6", "eng", "The.Matrix.1999.1080p.BluRay"),
    ];
    let ranked = rank(list, &prefs, file);
    assert_eq!(keys(&ranked), ["a4", "a3", "a5", "a6", "a1", "a2"]);
    assert_eq!(
        auto_addon(&ranked, &prefs).map(|s| s.key.as_str()),
        Some("a4")
    );
    assert_eq!(
        auto_addon(&ranked, &["de".to_string(), "en".to_string()]).map(|s| s.key.as_str()),
        Some("a6")
    );
    assert_eq!(auto_addon(&ranked, &["de".to_string()]), None);
    assert_eq!(auto_addon(&ranked, &[]), None);
    assert_eq!(name_match("a.b", "a.b.mkv"), 1000);
    assert_eq!(name_match("", "x"), 0);
    // At most 60 kept.
    let many: Vec<AddonSubtitle> = (0..100).map(|i| sub(&format!("a{i}"), "pol", "")).collect();
    assert_eq!(rank(many, &prefs, file).len(), MAX_LISTED);
}

#[test]
fn subtitles_addon_file_name_comes_from_the_link() {
    assert_eq!(
        video_filename("https://cdn.example/films/The%20Matrix.1999.mkv?t=1", "T"),
        "The Matrix.1999.mkv"
    );
    assert_eq!(
        video_filename("https://www.youtube.com/watch?v=x", "Title"),
        "Title"
    );
    assert_eq!(
        video_filename("magnet:?xt=urn:btih:abc&dn=Film.2020.1080p.mkv", "T"),
        "Film.2020.1080p.mkv"
    );
    assert_eq!(
        video_filename("title:movie:tt1", "Film (2020)"),
        "Film (2020)"
    );
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(bytes).unwrap();
    gz.finish().unwrap()
}

fn zipped(name: &str, bytes: &[u8]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("readme.txt", options).unwrap();
    zip.write_all(b"not this one").unwrap();
    zip.start_file(name, options).unwrap();
    zip.write_all(bytes).unwrap();
    zip.finish().unwrap().into_inner()
}

#[test]
fn subtitles_addon_files_are_unpacked_decoded_and_converted() {
    // Plain SRT, gzip, zip.
    assert_eq!(
        subtitle_text(SRT.as_bytes(), "pol").unwrap(),
        (SRT.into(), "srt")
    );
    assert_eq!(
        subtitle_text(&gzip(SRT.as_bytes()), "pol").unwrap(),
        (SRT.into(), "srt")
    );
    assert_eq!(
        subtitle_text(&zipped("Film.PL.srt", SRT.as_bytes()), "pol").unwrap(),
        (SRT.into(), "srt")
    );
    // A packed file over 2 MB unpacked is refused.
    let bomb = gzip(&vec![b'a'; MAX_SUBTITLE_BYTES + 10]);
    assert!(bomb.len() < 100_000);
    assert!(subtitle_text(&bomb, "pol").is_err());
    // CRLF and a BOM.
    let crlf = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,500\r\nHello\r\n\r\n";
    assert_eq!(subtitle_text(crlf.as_bytes(), "").unwrap().0, SRT);
    // WebVTT becomes SRT (header, note and cue settings dropped, tags but i/b/u dropped).
    let vtt = "WEBVTT\n\nNOTE made by hand\n\n00:01.000 --> 00:02.500 line:90%\n<v Neo>Hello</v> <i>you</i> &amp; me\n\nid2\n1:00:00.5 --> 1:00:01.25\nSecond\n";
    assert_eq!(
        subtitle_text(vtt.as_bytes(), "en").unwrap(),
        (
            "1\n00:00:01,000 --> 00:00:02,500\nHello <i>you</i> & me\n\n2\n01:00:00,500 --> 01:00:01,250\nSecond\n\n".into(),
            "srt"
        )
    );
    // ASS stays ASS; anything else is refused.
    let ass = "[Script Info]\nTitle: x\n\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
    assert_eq!(subtitle_text(ass.as_bytes(), "").unwrap().1, "ass");
    assert!(subtitle_text(b"<html>not found</html>", "pol").is_err());
    assert!(subtitle_text(&zipped("film.nfo", b"x"), "pol").is_err());
}

#[test]
fn subtitles_addon_charset_utf8_or_windows_1250_1251() {
    // "Zażółć gęślą jaźń" in Windows-1250.
    let cp1250: &[u8] = b"Za\xbf\xf3\xb3\xe6 g\xea\x9cl\xb9 ja\x9f\xf1";
    assert_eq!(decode_text(cp1250, "pol"), "Zażółć gęślą jaźń");
    // Without a language: told by its bytes.
    assert_eq!(decode_text(cp1250, ""), "Zażółć gęślą jaźń");
    // "Привет, мир" in Windows-1251.
    let cp1251: &[u8] = b"\xcf\xf0\xe8\xe2\xe5\xf2, \xec\xe8\xf0";
    assert_eq!(decode_text(cp1251, "rus"), "Привет, мир");
    assert_eq!(decode_text(cp1251, ""), "Привет, мир");
    // UTF-8 as it is (the BOM dropped); UTF-16 with its BOM.
    assert_eq!(decode_text("\u{feff}Zażółć".as_bytes(), "rus"), "Zażółć");
    let utf16: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain("Gęś".encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    assert_eq!(decode_text(&utf16, ""), "Gęś");
    // Western text in Windows-1252: "Café à".
    assert_eq!(decode_text(b"Caf\xe9 \xe0", "fre"), "Café à");
    // The tables are whole.
    assert_eq!(CP1250.chars().count(), 128);
    assert_eq!(CP1251.chars().count(), 64);
    assert_eq!(CP1252.chars().count(), 32);
}

#[tokio::test]
async fn subtitles_addon_download_is_https_only_capped_and_cached() {
    let dir = tempfile::tempdir().unwrap();
    let mut net = FakeNet::default();
    net.files
        .insert("https://dl.example/1.srt".into(), gzip(SRT.as_bytes()));
    net.files.insert(
        "https://dl.example/big.srt".into(),
        vec![b'a'; MAX_SUBTITLE_BYTES + 1],
    );
    let net = Arc::new(net);
    let client = AddonClient::new(Arc::clone(&net) as Arc<dyn AddonHttp>);
    let mut good = sub("a1", "pol", "");
    good.url = "https://dl.example/1.srt".into();
    let path = ensure_file(&client, dir.path(), 7, &good, Ask::Now)
        .await
        .unwrap();
    assert_eq!(path, dir.path().join("7").join("a1.srt"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), SRT);
    // Downloaded once: the second time it is the cached file.
    ensure_file(&client, dir.path(), 7, &good, Ask::Now)
        .await
        .unwrap();
    assert_eq!(net.downloads.load(Ordering::SeqCst), 1);
    assert_eq!(cached_file(dir.path(), 7, "a1"), Some(path));
    // Plain http is never fetched; an answer over 2 MB is refused.
    let mut http = sub("a2", "pol", "");
    http.url = "http://dl.example/1.srt".into();
    assert!(
        ensure_file(&client, dir.path(), 7, &http, Ask::Now)
            .await
            .is_err()
    );
    assert_eq!(net.downloads.load(Ordering::SeqCst), 1);
    let mut big = sub("a3", "pol", "");
    big.url = "https://dl.example/big.srt".into();
    assert_eq!(
        ensure_file(&client, dir.path(), 7, &big, Ask::Now).await,
        Err(AddonError::invalid())
    );
    // A key that is not a plain name is no file name.
    let mut odd = good.clone();
    odd.key = "../x".into();
    assert!(
        ensure_file(&client, dir.path(), 7, &odd, Ask::Now)
            .await
            .is_err()
    );
    assert!(!dir.path().join("7").join("a3.srt").exists());
}

#[test]
fn subtitles_addon_redirect_goes_only_to_https() {
    let from = url::Url::parse("https://dl.example/a/1.srt").unwrap();
    assert_eq!(
        crate::addons::redirect_target(&from, "/b/2.srt")
            .unwrap()
            .as_str(),
        "https://dl.example/b/2.srt"
    );
    assert_eq!(
        crate::addons::redirect_target(&from, "https://cdn.example/3.srt")
            .unwrap()
            .as_str(),
        "https://cdn.example/3.srt"
    );
    for bad in [
        "http://dl.example/1.srt",
        "http://127.0.0.1/1.srt",
        "file:///etc/passwd",
        "ftp://dl.example/1.srt",
    ] {
        assert!(crate::addons::redirect_target(&from, bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn subtitles_addon_download_goes_through_the_egress_guard() {
    // Something listening on this computer that an addon would like the channel to air.
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = target.local_addr().unwrap().port();
    let resolver = Arc::new(crate::rules::TableHostResolver::new(&[
        ("subs.evil", &["127.0.0.1"]),
        ("lan.evil", &["192.168.1.10"]),
    ]));
    let egress = crate::egress::EgressProxy::start(resolver, None)
        .await
        .unwrap();
    let http = crate::addons::ReqwestAddonHttp::new(&egress.url()).unwrap();
    let client = AddonClient::new(Arc::new(http));
    // Plain http is refused before any request.
    assert!(
        client
            .download_subtitle(&format!("http://127.0.0.1:{port}/x.srt"))
            .await
            .is_err()
    );
    assert_eq!(egress.served(), 0);
    for url in [
        format!("https://127.0.0.1:{port}/x.srt"),
        format!("https://subs.evil:{port}/x.srt"),
        "https://lan.evil/x.srt".to_string(),
    ] {
        assert!(client.download_subtitle(&url).await.is_err(), "{url}");
    }
    // Each went to the guard, and none reached this computer's listener.
    assert_eq!(egress.served(), 3);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), target.accept())
            .await
            .is_err()
    );
}

/// A database with one film (`tt1`) and one subtitle addon at `https://subs.example`.
fn film_db() -> (Mutex<Connection>, i64) {
    let conn = crate::db::open_database(Path::new(":memory:")).unwrap();
    let item = crate::db::QueueRepo::new(&conn)
        .add(&crate::db::NewItem {
            channel_id: 1,
            source_url: "https://a.example/Film.2020.mkv".into(),
            title: "Film".into(),
            duration_s: None,
            is_live: false,
            status: crate::db::ItemStatus::Queued,
            added_by: crate::db::AddedBy::Admin,
            requester_name: None,
            requester_ip: None,
            requester_key_hash: None,
        })
        .unwrap();
    crate::db::queue::set_item_meta(&conn, item.id, "movie", "tt1").unwrap();
    let manifest = serde_json::to_string(&subs_manifest("Subs")).unwrap();
    crate::db::AddonRepo::new(&conn)
        .add("https://subs.example/manifest.json", &manifest)
        .unwrap();
    (Mutex::new(conn), item.id)
}

fn film_list_url() -> String {
    subtitles_url(
        "https://subs.example/manifest.json",
        "movie",
        "tt1",
        &SubtitleExtra {
            filename: Some("Film.2020.mkv".into()),
            video_size: None,
        },
    )
}

async fn list_film(client: &AddonClient, db: &Mutex<Connection>, id: i64, ask: Ask) -> bool {
    let prefs = vec!["pl".to_string()];
    list_for_item(
        client,
        db,
        id,
        "https://a.example/Film.2020.mkv",
        "Film",
        &prefs,
        None,
        ask,
    )
    .await
    .is_some()
}

#[tokio::test]
async fn subtitles_addon_failed_listing_is_not_asked_again_by_clips() {
    let (db, id) = film_db();
    let net = Arc::new(FakeNet::default());
    let client = AddonClient::new(Arc::clone(&net) as Arc<dyn AddonHttp>);
    // The addon is down: asked once, then a clip start does not wait for it again.
    assert!(!list_film(&client, &db, id, Ask::Remembered).await);
    assert!(!list_film(&client, &db, id, Ask::Remembered).await);
    assert_eq!(net.asked.load(Ordering::SeqCst), 1);
    // The owner's dialog asks again at once.
    assert!(!list_film(&client, &db, id, Ask::Now).await);
    assert_eq!(net.asked.load(Ordering::SeqCst), 2);
    // Remembered for a while only.
    client
        .subtitle_misses
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|at| *at = at.checked_sub(RETRY_AFTER).unwrap_or(*at));
    assert!(!list_film(&client, &db, id, Ask::Remembered).await);
    assert_eq!(net.asked.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn subtitles_addon_failed_download_is_not_tried_again_by_clips() {
    let dir = tempfile::tempdir().unwrap();
    let net = Arc::new(FakeNet::default());
    let client = AddonClient::new(Arc::clone(&net) as Arc<dyn AddonHttp>);
    let down = sub("a1", "pol", "");
    assert!(
        ensure_file(&client, dir.path(), 7, &down, Ask::Remembered)
            .await
            .is_err()
    );
    assert!(
        ensure_file(&client, dir.path(), 7, &down, Ask::Remembered)
            .await
            .is_err()
    );
    assert_eq!(net.downloads.load(Ordering::SeqCst), 1);
    // Another film's same key is its own; the owner tries at once.
    assert!(
        ensure_file(&client, dir.path(), 8, &down, Ask::Remembered)
            .await
            .is_err()
    );
    assert!(
        ensure_file(&client, dir.path(), 7, &down, Ask::Now)
            .await
            .is_err()
    );
    assert_eq!(net.downloads.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn subtitles_addon_relisting_keeps_the_owners_choice() {
    let (db, id) = film_db();
    let old = sub("a1", "pol", "Old");
    {
        let conn = db.lock().unwrap();
        crate::db::tracks::save_addon_subs(&conn, id, std::slice::from_ref(&old)).unwrap();
        crate::db::tracks::set_choice(&conn, id, None, None, Some("a1")).unwrap();
    }
    let mut net = FakeNet::default();
    net.answers.insert(
        film_list_url(),
        Ok(json!({"subtitles": [{"id": "n", "url": "https://subs.example/new.srt", "lang": "pol"}]})),
    );
    let client = AddonClient::new(Arc::new(net) as Arc<dyn AddonHttp>);
    assert!(list_film(&client, &db, id, Ask::Now).await);
    let kept = crate::db::tracks::item_tracks(&db.lock().unwrap(), id).unwrap();
    let keys: Vec<String> = kept
        .addon_subs
        .unwrap()
        .into_iter()
        .map(|s| s.key)
        .collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], "a1");
    assert_eq!(kept.subtitle_addon.as_deref(), Some("a1"));
}

#[test]
fn subtitles_addon_cache_of_removed_items_is_swept() {
    let (db, id) = film_db();
    let dir = tempfile::tempdir().unwrap();
    for name in [id.to_string(), "999".to_string(), "notes".to_string()] {
        std::fs::create_dir_all(dir.path().join(&name)).unwrap();
        std::fs::write(dir.path().join(&name).join("a1.srt"), SRT).unwrap();
    }
    assert_eq!(sweep_cache(dir.path(), &db), 1);
    assert!(dir.path().join(id.to_string()).is_dir());
    assert!(!dir.path().join("999").exists());
    assert!(dir.path().join("notes").is_dir());
    assert_eq!(sweep_cache(&dir.path().join("none"), &db), 0);
}
