//! The audio and subtitle streams of each item (kept when the film is analysed, so the panel
//! lists them before and while it plays), the subtitles the subtitle addons offer for it and
//! the owner's choice among them.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::addons::subtitles::AddonSubtitle;
use crate::pipeline::probe::StreamTracks;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS item_tracks (
  item_id INTEGER PRIMARY KEY,
  streams TEXT,
  audio_track INTEGER,
  subtitle_track INTEGER
);
";

/// What is kept for one item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemTracks {
    /// The streams of the last analysis (`None`: not analysed yet).
    pub streams: Option<StreamTracks>,
    /// The owner's audio stream (`None`: automatic).
    pub audio_track: Option<i64>,
    /// The owner's subtitle stream (`-1`: off; `None`: automatic or an addon's subtitles).
    pub subtitle_track: Option<i64>,
    /// The subtitles the subtitle addons offered, ranked (`None`: never asked).
    pub addon_subs: Option<Vec<AddonSubtitle>>,
    /// The owner's choice among [`Self::addon_subs`] (its `key`).
    pub subtitle_addon: Option<String>,
    /// The sync offset of the text subtitles (ms; positive: later).
    pub subtitle_offset_ms: i64,
}

/// Keeps the streams of the item's latest analysis (the owner's choice stays).
pub fn save_streams(
    conn: &Connection,
    item_id: i64,
    streams: &StreamTracks,
) -> rusqlite::Result<()> {
    let json = serde_json::to_string(streams).unwrap_or_default();
    conn.execute(
        "INSERT INTO item_tracks (item_id, streams) VALUES (?1, ?2)
         ON CONFLICT(item_id) DO UPDATE SET streams = excluded.streams",
        params![item_id, json],
    )?;
    Ok(())
}

/// Keeps the subtitles the subtitle addons offer for the item (ranked; the choice stays).
pub fn save_addon_subs(
    conn: &Connection,
    item_id: i64,
    subs: &[AddonSubtitle],
) -> rusqlite::Result<()> {
    let json = serde_json::to_string(subs).unwrap_or_default();
    conn.execute(
        "INSERT INTO item_tracks (item_id, addon_subs) VALUES (?1, ?2)
         ON CONFLICT(item_id) DO UPDATE SET addon_subs = excluded.addon_subs",
        params![item_id, json],
    )?;
    Ok(())
}

/// Stores the owner's choice for the item (`None`: automatic). `subtitle_addon`: an addon's
/// subtitles (the key of one of [`ItemTracks::addon_subs`]) instead of a stream of the file.
pub fn set_choice(
    conn: &Connection,
    item_id: i64,
    audio: Option<i64>,
    subtitle: Option<i64>,
    subtitle_addon: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO item_tracks (item_id, audio_track, subtitle_track, subtitle_addon)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(item_id) DO UPDATE SET audio_track = excluded.audio_track,
           subtitle_track = excluded.subtitle_track, subtitle_addon = excluded.subtitle_addon",
        params![item_id, audio, subtitle, subtitle_addon],
    )?;
    Ok(())
}

/// Stores the sync offset of the item's text subtitles (ms).
pub fn set_offset(conn: &Connection, item_id: i64, offset_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO item_tracks (item_id, subtitle_offset_ms) VALUES (?1, ?2)
         ON CONFLICT(item_id) DO UPDATE SET subtitle_offset_ms = excluded.subtitle_offset_ms",
        params![item_id, offset_ms],
    )?;
    Ok(())
}

const COLUMNS: &str =
    "item_id, streams, audio_track, subtitle_track, addon_subs, subtitle_addon, subtitle_offset_ms";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ItemTracks> {
    let streams: Option<String> = r.get(1)?;
    let addon_subs: Option<String> = r.get(4)?;
    Ok(ItemTracks {
        streams: streams.and_then(|s| serde_json::from_str(&s).ok()),
        audio_track: r.get(2)?,
        subtitle_track: r.get(3)?,
        addon_subs: addon_subs.and_then(|s| serde_json::from_str(&s).ok()),
        subtitle_addon: r.get(5)?,
        subtitle_offset_ms: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
    })
}

pub fn item_tracks(conn: &Connection, item_id: i64) -> rusqlite::Result<ItemTracks> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM item_tracks WHERE item_id = ?"),
            [item_id],
            row,
        )
        .optional()?
        .unwrap_or_default())
}

/// What is kept for each of `ids` that has anything.
pub fn tracks_of(conn: &Connection, ids: &[i64]) -> rusqlite::Result<HashMap<i64, ItemTracks>> {
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM item_tracks WHERE item_id IN ({marks})"
        ))?;
        let rows = stmt.query_map(params_from_iter(chunk), |r| Ok((r.get(0)?, row(r)?)))?;
        for r in rows {
            let (id, t) = r?;
            out.insert(id, t);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::probe::AudioTrack;

    #[test]
    fn tracks_streams_and_choice_are_kept_apart() {
        let conn = crate::db::open_database(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(item_tracks(&conn, 5).unwrap(), ItemTracks::default());
        set_choice(&conn, 5, Some(1), Some(-1), None).unwrap();
        let streams = StreamTracks {
            audio: vec![AudioTrack {
                index: 0,
                lang: "pol".into(),
                ..AudioTrack::default()
            }],
            subtitles: Vec::new(),
        };
        save_streams(&conn, 5, &streams).unwrap();
        save_streams(&conn, 6, &StreamTracks::default()).unwrap();
        let t = item_tracks(&conn, 5).unwrap();
        assert_eq!(t.streams.as_ref(), Some(&streams));
        assert_eq!((t.audio_track, t.subtitle_track), (Some(1), Some(-1)));
        set_choice(&conn, 5, None, Some(2), None).unwrap();
        let all = tracks_of(&conn, &[5, 6, 7]).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[&5].streams.as_ref(), Some(&streams));
        assert_eq!(
            (all[&5].audio_track, all[&5].subtitle_track),
            (None, Some(2))
        );
        assert_eq!(all[&6].audio_track, None);
    }

    #[test]
    fn tracks_addon_subtitles_choice_and_offset_are_kept() {
        let conn = crate::db::open_database(std::path::Path::new(":memory:")).unwrap();
        let sub = AddonSubtitle {
            key: "a0123456789ab".into(),
            addon: "OpenSubtitles".into(),
            lang: "pol".into(),
            url: "https://subs.example/1.srt".into(),
            title: String::new(),
        };
        save_addon_subs(&conn, 5, std::slice::from_ref(&sub)).unwrap();
        set_offset(&conn, 5, -1500).unwrap();
        set_choice(&conn, 5, None, None, Some("a0123456789ab")).unwrap();
        save_streams(&conn, 5, &StreamTracks::default()).unwrap();
        let t = item_tracks(&conn, 5).unwrap();
        assert_eq!(t.addon_subs, Some(vec![sub]));
        assert_eq!(t.subtitle_addon.as_deref(), Some("a0123456789ab"));
        assert_eq!(t.subtitle_offset_ms, -1500);
        // A stream of the file chosen again: the addon choice goes, the offset stays.
        set_choice(&conn, 5, None, Some(1), None).unwrap();
        let t = item_tracks(&conn, 5).unwrap();
        assert_eq!((t.subtitle_track, t.subtitle_addon), (Some(1), None));
        assert_eq!(t.subtitle_offset_ms, -1500);
    }

    #[test]
    fn tracks_meta_of_an_item_is_stored() {
        let conn = crate::db::open_database(std::path::Path::new(":memory:")).unwrap();
        let item = crate::db::QueueRepo::new(&conn)
            .add(&crate::db::NewItem {
                channel_id: 1,
                source_url: "https://a.example/film.mkv".into(),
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
        assert_eq!(crate::db::queue::item_meta(&conn, item.id).unwrap(), None);
        crate::db::queue::set_item_meta(&conn, item.id, "series", "tt1:1:2").unwrap();
        assert_eq!(
            crate::db::queue::item_meta(&conn, item.id).unwrap(),
            Some(("series".into(), "tt1:1:2".into()))
        );
    }
}
