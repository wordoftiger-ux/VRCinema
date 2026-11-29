//! The audio track and the subtitles of each film (spec `2026-11-22-viewer-and-tracks-design.md`
//! §4, and `2026-11-29-subtitles-and-list-design.md` §B for the subtitle addons): the streams
//! the engine found in it, the subtitles the subtitle addons offer, the owner's choice, the
//! sync offset and what the preferred languages pick. Behind the session cookie, like the
//! other owner routes.

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, AppState, JsonBody, json_ok};
use crate::addons::subtitles::{ADDON_PREFIX, AddonSubtitle, Ask, ensure_file, list_for_item};
use crate::db::tracks::{ItemTracks, item_tracks, set_choice, set_offset, tracks_of};
use crate::db::{ChannelSettings, QueueItem, QueueRepo};
use crate::engine::Command;
use crate::pipeline::tracks::{
    SUBTITLES_OFF, SubtitlePick, auto_audio, auto_subtitle_any, lang_list,
};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/admin/channels/main/items/{id}/tracks",
            post(set_tracks),
        )
        .route(
            "/api/admin/channels/main/items/{id}/addon-subtitles",
            post(list_addon_subtitles),
        )
}

/// Highest stream number accepted (no film has more streams of one kind).
const MAX_TRACK: i64 = 99;
/// The sync offset is at most this far either way (ms).
pub const MAX_OFFSET_MS: i64 = 600_000;

fn pick_json(pick: Option<SubtitlePick<'_>>) -> Value {
    match pick {
        Some(SubtitlePick::File(i)) => json!(i),
        Some(SubtitlePick::Addon(sub)) => json!(sub.value()),
        None => Value::Null,
    }
}

fn addon_json(sub: &AddonSubtitle) -> Value {
    json!({
        "id": sub.value(),
        "source": "addon",
        "addon": sub.addon,
        "lang": sub.lang,
        "title": sub.title,
        "kind": "text",
    })
}

/// The panel's `tracks` of one item: `{audio, subtitles, chosenAudio, chosenSubtitle,
/// autoAudio, autoSubtitle, subtitleOffsetMs}`; `null` while the film was never analysed and
/// nothing is chosen or offered. `subtitles` lists the film's own streams (`source: "file"`,
/// `id`: the stream number as text) then the addons' (`source: "addon"`, `addon`: its name,
/// `id`: `addon:<key>`); a subtitle choice is a stream number, `-1` (off) or such an `id`.
pub(crate) fn tracks_json(t: &ItemTracks, settings: &ChannelSettings) -> Value {
    let addons = t.addon_subs.as_deref().unwrap_or_default();
    if t.streams.is_none()
        && t.audio_track.is_none()
        && t.subtitle_track.is_none()
        && t.subtitle_addon.is_none()
        && addons.is_empty()
        && t.subtitle_offset_ms == 0
    {
        return Value::Null;
    }
    let streams = t.streams.clone().unwrap_or_default();
    let adv = &settings.advanced;
    let mut subtitles: Vec<Value> = streams
        .subtitles
        .iter()
        .map(|s| {
            let mut v = json!(s);
            if let Value::Object(map) = &mut v {
                map.insert("source".into(), json!("file"));
                map.insert("id".into(), json!(s.index.to_string()));
            }
            v
        })
        .collect();
    subtitles.extend(addons.iter().map(addon_json));
    let chosen_subtitle = match &t.subtitle_addon {
        Some(key) => json!(format!("{ADDON_PREFIX}{key}")),
        None => json!(t.subtitle_track),
    };
    json!({
        "audio": streams.audio,
        "subtitles": subtitles,
        "chosenAudio": t.audio_track,
        "chosenSubtitle": chosen_subtitle,
        "autoAudio": auto_audio(&streams.audio, &lang_list(&adv.preferred_audio_langs)),
        "autoSubtitle": pick_json(auto_subtitle_any(
            &streams.subtitles,
            addons,
            &lang_list(&adv.preferred_subtitle_langs)
        )),
        "subtitleOffsetMs": t.subtitle_offset_ms,
    })
}

/// Adds `tracks` to the JSON of `items` (as listed, same order).
pub(crate) fn add_tracks(
    state: &AppState,
    settings: &ChannelSettings,
    items: &[QueueItem],
    json: &mut Value,
) {
    let ids: Vec<i64> = items.iter().map(|i| i.id).collect();
    let kept = state.with_db(|c| tracks_of(c, &ids)).unwrap_or_default();
    let Value::Array(rows) = json else { return };
    for (item, row) in items.iter().zip(rows.iter_mut()) {
        if let Value::Object(map) = row {
            let t = kept.get(&item.id).cloned().unwrap_or_default();
            map.insert("tracks".into(), tracks_json(&t, settings));
        }
    }
}

fn bad() -> ApiError {
    ApiError::bad_request("bad_tracks")
}

/// One field of the body: absent keeps the stored choice, `null` is automatic; otherwise a
/// stream number (`allow_off`: or `-1`, subtitles off).
fn track_field(
    body: &Value,
    key: &str,
    kept: Option<i64>,
    allow_off: bool,
) -> ApiResult<Option<i64>> {
    match body.get(key) {
        None => Ok(kept),
        Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_i64().ok_or_else(bad)?;
            let off = allow_off && n == SUBTITLES_OFF;
            if off || (0..=MAX_TRACK).contains(&n) {
                Ok(Some(n))
            } else {
                Err(bad())
            }
        }
    }
}

/// The subtitle field: `(stream, addon key)`. A text `addon:<key>` names one of the addon
/// subtitles listed for the item; anything else is [`track_field`]'s.
fn subtitle_field(body: &Value, kept: &ItemTracks) -> ApiResult<(Option<i64>, Option<String>)> {
    match body.get("subtitle") {
        None => Ok((kept.subtitle_track, kept.subtitle_addon.clone())),
        Some(Value::String(s)) => {
            let key = s.strip_prefix(ADDON_PREFIX).ok_or_else(bad)?;
            let listed = kept
                .addon_subs
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|a| a.key == key);
            if listed {
                Ok((None, Some(key.to_string())))
            } else {
                Err(bad())
            }
        }
        Some(_) => Ok((
            track_field(body, "subtitle", kept.subtitle_track, true)?,
            None,
        )),
    }
}

/// `subtitleOffsetMs`: absent keeps it; else a whole number of ms within ±10 minutes.
fn offset_field(body: &Value, kept: i64) -> ApiResult<i64> {
    match body.get("subtitleOffsetMs") {
        None => Ok(kept),
        Some(v) => v
            .as_i64()
            .filter(|n| n.abs() <= MAX_OFFSET_MS)
            .ok_or_else(bad),
    }
}

fn owned_item(state: &AppState, id: &str) -> ApiResult<QueueItem> {
    let no_item = || ApiError::coded(StatusCode::NOT_FOUND, "no_such_item", &[]);
    let id: i64 = id.trim().parse().map_err(|_| no_item())?;
    state
        .with_db(|c| QueueRepo::new(c).get(id))?
        .filter(|i| i.channel_id == state.channel_id)
        .ok_or_else(no_item)
}

/// `POST /api/admin/channels/main/items/{id}/tracks` `{"audio": n|null, "subtitle":
/// n|null|-1|"addon:<key>", "subtitleOffsetMs": ms}`: the owner's audio stream, subtitles
/// (`null`: automatic; `-1`: none; `addon:<key>`: a subtitle addon's file, downloaded now) and
/// the sync offset of text subtitles (positive: later); a key left out stays as it was. The
/// film on air starts again from where it is. Answers `{tracks, restart}` (`restart`: the
/// film on air starts again).
async fn set_tracks(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    JsonBody(body): JsonBody,
) -> ApiResult {
    let item = owned_item(&state, &id)?;
    if !body.is_object() {
        return Err(bad());
    }
    let kept = state.with_db(|c| item_tracks(c, item.id))?;
    let audio = track_field(&body, "audio", kept.audio_track, false)?;
    let (subtitle, addon) = subtitle_field(&body, &kept)?;
    let offset = offset_field(&body, kept.subtitle_offset_ms)?;
    // A newly chosen addon file is fetched before the film restarts with it (a failure is
    // the answer, the choice stays as it was).
    if let (Some(key), Some(dir)) = (&addon, &state.subtitles_dir)
        && kept.subtitle_addon.as_ref() != Some(key)
        && let Some(sub) = kept
            .addon_subs
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|a| &a.key == key)
    {
        ensure_file(&state.addons, dir, item.id, sub, Ask::Now)
            .await
            .map_err(|e| {
                ApiError::coded(StatusCode::BAD_GATEWAY, "subtitle_download_failed", &[])
                    .with_msg_arg("reason", e.0)
            })?;
    }
    state.with_db(|c| {
        set_choice(c, item.id, audio, subtitle, addon.as_deref())?;
        set_offset(c, item.id, offset)
    })?;
    let snapshot = state.snapshot();
    let control = &snapshot.state.control;
    let restart = control.item_id == Some(item.id) && !control.is_live && !snapshot.state.paused;
    state.send_command(Command::ApplyTracks { item_id: item.id });
    let settings = state.settings()?;
    let t = state.with_db(|c| item_tracks(c, item.id))?;
    Ok(json_ok(&json!({
        "tracks": tracks_json(&t, &settings),
        "restart": restart,
    })))
}

/// `POST /api/admin/channels/main/items/{id}/addon-subtitles`: asks the subtitle addons for
/// the item's title again (the window does when its Subtitles list opens) and keeps the
/// ranked answer. Answers `{tracks, listed}` (`listed`: some addon answered; an item without a
/// catalog title or no subtitle addon: `false`).
async fn list_addon_subtitles(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult {
    let item = owned_item(&state, &id)?;
    let settings = state.settings()?;
    let prefs = lang_list(&settings.advanced.preferred_subtitle_langs);
    let listed = list_for_item(
        &state.addons,
        &state.db,
        item.id,
        &item.source_url,
        &item.title,
        &prefs,
        crate::addons::subtitles::local_size(&item.source_url),
        Ask::Now,
    )
    .await
    .is_some();
    let t = state.with_db(|c| item_tracks(c, item.id))?;
    Ok(json_ok(&json!({
        "tracks": tracks_json(&t, &settings),
        "listed": listed,
    })))
}
