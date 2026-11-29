//! Subtitles from subtitle addons (spec 2026-11-29 §B): the catalog title kept on every way an
//! item comes from the catalog, the addon subtitles in the item's `tracks`, the choice (the
//! file downloaded first) and the sync offset — with a fake network (`subs.example`).

use std::time::Duration;

use super::*;
use crate::addons::{AddonClient, AddonError, AddonHttp};
use crate::db::addons::CINEMETA_URL;
use crate::db::queue::{item_meta, set_item_meta};

const SUBS_URL: &str = "https://subs.example/os/manifest.json";
const SRT: &str = "1\n00:00:01,000 --> 00:00:02,500\nCześć\n\n";

#[derive(Default)]
struct FakeNet {
    answers: Mutex<HashMap<String, Value>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl AddonHttp for FakeNet {
    async fn get_json(&self, url: &str, _timeout: Duration) -> Result<Value, AddonError> {
        self.seen.lock().unwrap().push(url.to_string());
        let answers = self.answers.lock().unwrap();
        // A key ending in `*` answers every address it starts.
        answers
            .get(url)
            .or_else(|| {
                answers
                    .iter()
                    .find(|(k, _)| k.strip_suffix('*').is_some_and(|p| url.starts_with(p)))
                    .map(|(_, v)| v)
            })
            .cloned()
            .ok_or_else(AddonError::unreachable)
    }

    async fn get_bytes(
        &self,
        url: &str,
        _timeout: Duration,
        _max: usize,
    ) -> Result<Vec<u8>, AddonError> {
        self.seen.lock().unwrap().push(url.to_string());
        self.files
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(AddonError::unreachable)
    }
}

fn net() -> Arc<FakeNet> {
    let n = FakeNet::default();
    {
        let mut a = n.answers.lock().unwrap();
        a.insert(
            CINEMETA_URL.into(),
            json!({"id": "cinemeta", "name": "Cinemeta", "version": "1",
                   "types": ["movie", "series"], "idPrefixes": ["tt"],
                   "resources": ["catalog", "meta"], "catalogs": []}),
        );
        let base = crate::addons::base_url(CINEMETA_URL).to_string();
        a.insert(
            format!("{base}/meta/movie/tt1.json"),
            json!({"meta": {"id": "tt1", "type": "movie", "name": "Example Film", "releaseInfo": "1999"}}),
        );
        a.insert(
            format!("{base}/meta/series/tt2.json"),
            json!({"meta": {"id": "tt2", "type": "series", "name": "Example Show", "videos": [
                {"id": "tt2:1:2", "season": 1, "episode": 2, "title": "Second"},
            ]}}),
        );
        a.insert(
            SUBS_URL.into(),
            json!({"id": "os", "name": "OpenSubtitles v3", "version": "1",
                   "types": ["movie", "series"], "idPrefixes": ["tt"],
                   "resources": ["subtitles"], "catalogs": []}),
        );
        a.insert(
            "https://subs.example/os/subtitles/movie/tt1*".into(),
            json!({"subtitles": [
                {"id": "e1", "url": "https://dl.example/eng.srt", "lang": "eng"},
                {"id": "p1", "url": "https://dl.example/pol.srt", "lang": "pol"},
            ]}),
        );
    }
    n.files
        .lock()
        .unwrap()
        .insert("https://dl.example/pol.srt".into(), SRT.as_bytes().to_vec());
    Arc::new(n)
}

fn harness(n: Arc<FakeNet>, dir: &std::path::Path) -> Harness {
    let dir = dir.to_path_buf();
    Harness::with_state(config(), |s| {
        s.with_addons(Arc::new(AddonClient::new(n)))
            .with_subtitles_dir(dir)
    })
}

#[tokio::test]
async fn subtitles_the_catalog_title_is_kept_on_every_add_path() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(net(), dir.path());
    let cookie = h.login().await;
    // From the window's Search: the title it was found as.
    let add = |body: Value| {
        h.send(
            call("POST", "/api/admin/channels/main/items")
                .cookie(&cookie)
                .json(body),
        )
    };
    let r = add(json!({"url": "https://youtu.be/b", "meta": {"type": "movie", "id": "tt1"}})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let searched = r.json()["itemId"].as_i64().unwrap();
    assert_eq!(
        h.with_db(|c| item_meta(c, searched).unwrap()),
        Some(("movie".into(), "tt1".into()))
    );
    // A link without one, or with a bad one, has none.
    for body in [
        json!({"url": "https://youtu.be/c"}),
        json!({"url": "https://youtu.be/d", "meta": {"type": "movie", "id": "tt1/../x"}}),
        json!({"url": "https://youtu.be/a", "meta": "tt1"}),
    ] {
        let r = add(body.clone()).await;
        assert_eq!(r.status, StatusCode::CREATED, "{body}");
        let id = r.json()["itemId"].as_i64().unwrap();
        assert_eq!(h.with_db(|c| item_meta(c, id).unwrap()), None, "{body}");
    }
    // A viewer's title request, then the source the owner chose for it.
    let r = h
        .send(
            call("POST", "/api/channels/main/requests")
                .ip("1.1.1.1")
                .json(json!({"title": {"type": "series", "id": "tt2:1:2"}})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let id = h.list(ItemStatus::PendingApproval)[0].id;
    assert_eq!(
        h.with_db(|c| item_meta(c, id).unwrap()),
        Some(("series".into(), "tt2:1:2".into()))
    );
    let r = h
        .send(
            call(
                "POST",
                &format!("/api/admin/channels/main/items/{id}/source"),
            )
            .cookie(&cookie)
            .json(json!({"url": "https://youtu.be/b"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(h.item(id).source_url, "https://youtu.be/b");
    assert_eq!(
        h.with_db(|c| item_meta(c, id).unwrap()),
        Some(("series".into(), "tt2:1:2".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn subtitles_from_an_addon_are_listed_chosen_downloaded_and_offset() {
    use crate::pipeline::probe::{StreamTracks, SubtitleKind, SubtitleTrack};
    let dir = tempfile::tempdir().unwrap();
    let n = net();
    let mut h = harness(Arc::clone(&n), dir.path());
    let cookie = h.login().await;
    let r = h
        .send(
            call("POST", "/api/admin/addons")
                .cookie(&cookie)
                .json(json!({"url": SUBS_URL})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["provides"]["subtitles"], true);
    let film = h.add("Film", ItemStatus::Playing);
    let plain = h.add("Plain", ItemStatus::Queued);
    h.with_db(|c| {
        set_item_meta(c, film.id, "movie", "tt1").unwrap();
        crate::db::tracks::save_streams(
            c,
            film.id,
            &StreamTracks {
                audio: Vec::new(),
                subtitles: vec![SubtitleTrack {
                    index: 0,
                    lang: "eng".into(),
                    codec: "subrip".into(),
                    kind: SubtitleKind::Text,
                    ..SubtitleTrack::default()
                }],
            },
        )
        .unwrap();
    });
    h.update_settings(
        crate::db::sanitize_settings_patch(&json!({"preferredSubtitleLangs": "pl, en"})).unwrap(),
    );
    let mut control = film_control(Some(100.0), false);
    control.item_id = Some(film.id);
    h.set_control(control);
    let list = |id: i64| {
        h.send(
            call(
                "POST",
                &format!("/api/admin/channels/main/items/{id}/addon-subtitles"),
            )
            .cookie(&cookie),
        )
    };

    // Listed: the film's own, then the addon's ranked by the preferred languages.
    let r = list(film.id).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["listed"], true);
    let tracks = r.json()["tracks"].clone();
    let subs = tracks["subtitles"].as_array().unwrap().clone();
    assert_eq!(subs.len(), 3);
    assert_eq!(
        (&subs[0]["source"], &subs[0]["id"], &subs[0]["lang"]),
        (&json!("file"), &json!("0"), &json!("eng"))
    );
    assert_eq!(subs[1]["source"], "addon");
    assert_eq!(subs[1]["addon"], "OpenSubtitles v3");
    assert_eq!(subs[1]["lang"], "pol");
    assert_eq!(subs[2]["lang"], "eng");
    let pol = subs[1]["id"].as_str().unwrap().to_string();
    assert!(pol.starts_with("addon:a"), "{pol}");
    // Language first: the addon's Polish beats the file's own English text ("pl, en").
    assert_eq!(tracks["autoSubtitle"], json!(pol));
    assert_eq!(tracks["chosenSubtitle"], Value::Null);
    assert_eq!(tracks["subtitleOffsetMs"], 0);
    // The film was asked by its file name or title (and the addon's answer is kept).
    assert!(
        n.seen
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.starts_with("https://subs.example/os/subtitles/movie/tt1/filename="))
    );
    let panel = h
        .send(get("/api/admin/channels/main").cookie(&cookie))
        .await
        .json();
    assert_eq!(panel["playing"][0]["tracks"]["subtitles"][1]["id"], pol);
    // An item without a catalog title has nothing to ask.
    let r = list(plain.id).await;
    assert_eq!(r.json()["listed"], false);
    assert_eq!(r.json()["tracks"], Value::Null);

    // Chosen: downloaded first, then the film on air restarts with it.
    h.commands();
    let tracks_url = format!("/api/admin/channels/main/items/{}/tracks", film.id);

    let r = post(&h, &tracks_url, &cookie, json!({"subtitle": pol})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["restart"], true);
    assert_eq!(r.json()["tracks"]["chosenSubtitle"], pol);
    let key = pol.strip_prefix("addon:").unwrap();
    let file = dir
        .path()
        .join(film.id.to_string())
        .join(format!("{key}.srt"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SRT);
    assert_eq!(h.commands(), [Command::ApplyTracks { item_id: film.id }]);
    // One the addon cannot deliver: refused, the choice stays.
    let eng = subs[2]["id"].as_str().unwrap().to_string();
    let r = post(&h, &tracks_url, &cookie, json!({"subtitle": eng})).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.text());
    assert_eq!(r.json()["code"], "subtitle_download_failed");
    let kept = h.with_db(|c| crate::db::tracks::item_tracks(c, film.id).unwrap());
    assert_eq!(kept.subtitle_addon.as_deref(), Some(key));

    // The sync offset: half a second at a time, the film restarts from its position.
    let r = post(&h, &tracks_url, &cookie, json!({"subtitleOffsetMs": 500})).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["restart"], true);
    assert_eq!(r.json()["tracks"]["subtitleOffsetMs"], 500);
    assert_eq!(
        r.json()["tracks"]["chosenSubtitle"],
        pol,
        "the choice stays"
    );
    assert_eq!(h.commands(), [Command::ApplyTracks { item_id: film.id }]);
    let r = post(&h, &tracks_url, &cookie, json!({"subtitleOffsetMs": -1500})).await;
    assert_eq!(r.json()["tracks"]["subtitleOffsetMs"], -1500);
    // A stream of the file again: the addon choice goes, the offset stays.
    let r = post(&h, &tracks_url, &cookie, json!({"subtitle": 0})).await;
    assert_eq!(r.json()["tracks"]["chosenSubtitle"], 0);
    assert_eq!(r.json()["tracks"]["subtitleOffsetMs"], -1500);
    for bad in [
        json!({"subtitle": "addon:nope"}),
        json!({"subtitle": "pol"}),
        json!({"subtitleOffsetMs": 0.5}),
        json!({"subtitleOffsetMs": 600_001}),
        json!({"subtitleOffsetMs": "500"}),
    ] {
        let r = post(&h, &tracks_url, &cookie, bad.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

async fn post(h: &Harness, url: &str, cookie: &str, body: Value) -> Resp {
    h.send(call("POST", url).cookie(cookie).json(body)).await
}
