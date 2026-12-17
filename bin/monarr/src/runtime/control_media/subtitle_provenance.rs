use monarr_core::{MediaSubtitleTrack, MonarrError, Result};
use monarr_db::{rusqlite, Database};
use monarr_postprocess::subtitle_coverage::{language_flags_with_sidecars, LanguageFlag};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
struct Evidence {
    probe: Option<String>,
    sidecars: Vec<(String, bool, bool)>,
}

#[derive(Deserialize)]
struct AudioTag {
    language: Option<String>,
}

// Import labels can come from release names. Only use recorded stream evidence.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Probe {
    audio_tracks: Vec<AudioTag>,
    audio_languages: Vec<String>,
    subtitle_tracks: Vec<MediaSubtitleTrack>,
}

impl Evidence {
    fn flags(&self) -> Vec<LanguageFlag> {
        let probe: Probe = self
            .probe
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let audio = if probe.audio_tracks.is_empty() {
            probe.audio_languages
        } else {
            probe
                .audio_tracks
                .into_iter()
                .map(|track| track.language.unwrap_or_else(|| "und".into()))
                .collect()
        };
        language_flags_with_sidecars(
            &audio,
            &probe.subtitle_tracks,
            self.sidecars
                .iter()
                .map(|(lang, forced, hi)| (lang.as_str(), *forced, *hi)),
            &[],
        )
    }
}

fn load_evidence(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> rusqlite::Result<HashMap<String, Evidence>> {
    // Read one snapshot. A separate arm avoids copying the probe for each sidecar.
    let mut stmt = conn.prepare_cached(
        "WITH visible AS (
             SELECT f.id FROM media_files f JOIN catalog_items c ON c.id = f.catalog_item_id
             WHERE f.catalog_item_id = ?1 AND f.superseded = 0 AND NOT monarr_restricted_kind(c.kind)
         )
         SELECT v.id, d.mediainfo_json, NULL, 0, 0
         FROM visible v JOIN media_file_details d ON d.media_file_id = v.id
         WHERE d.mediainfo_json IS NOT NULL
         UNION ALL
         SELECT v.id, NULL, t.language, t.forced, t.hearing_impaired
         FROM visible v JOIN subtitle_tracks t ON t.media_file_id = v.id
         WHERE t.catalog_item_id = ?1",
    )?;
    let mut rows = stmt.query([item_id])?;
    let mut files = HashMap::<String, Evidence>::new();
    while let Some(row) = rows.next()? {
        let evidence = files.entry(row.get(0)?).or_default();
        if let Some(lang) = row.get(2)? {
            evidence.sidecars.push((lang, row.get(3)?, row.get(4)?));
        } else {
            evidence.probe = row.get(1)?;
        }
    }
    Ok(files)
}

pub(super) async fn add_language_flags(
    db: &Database,
    item_id: &str,
    files: &mut [Value],
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let item_id = item_id.to_owned();
    let evidence = db
        .with_conn(move |conn| {
            load_evidence(conn, &item_id).map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    for file in files.iter_mut().filter_map(Value::as_object_mut) {
        let flags = file
            .get("media_file_id")
            .and_then(Value::as_str)
            .and_then(|id| evidence.get(id))
            .map(Evidence::flags)
            .unwrap_or_default();
        file.insert(
            "language_flags".into(),
            serde_json::to_value(flags).map_err(|e| MonarrError::Internal(e.to_string()))?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn fixture() -> Database {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                r#"INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                   VALUES ('show','tv','Show','/missing','now','now'),
                          ('other','tv','Other','/other','now','now'),
                          ('private','adult','Private','/private','now','now');
                   INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at, superseded)
                   VALUES ('episode','show','/missing/show.mkv',1,'now',0),
                          ('second','show','/missing/second.mkv',1,'now',0),
                          ('old','show','/missing/old.mkv',1,'now',1),
                          ('foreign','other','/other/show.mkv',1,'now',0),
                          ('restricted','private','/private/show.mkv',1,'now',0);
                   INSERT INTO media_file_details (media_file_id, languages_json, mediainfo_json, updated_at)
                   VALUES ('episode','["es"]','{"audio_tracks":[{"language":"fra"},{}],
                            "subtitle_tracks":[{"language":"jpn","forced":true}]}','now'),
                          ('second','["es"]','{"audio_languages":["eng"]}','now'),
                          ('old','[]','{"audio_languages":["fr"]}','now'),
                          ('foreign','[]','{"audio_languages":["fr"]}','now'),
                          ('restricted','[]','{"audio_languages":["fr"]}','now');
                   INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language,
                         format, hearing_impaired, created_at, updated_at)
                   VALUES ('valid','episode','show','/missing/show.ru.sdh.srt','rus','srt',1,'now','now'),
                          ('mismatch','episode','other','/other/show.de.srt','de','srt',0,'now','now');"#,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn provenance_flags_preserve_stream_variants_and_scope_by_owner() {
        let db = fixture().await;
        let mut files = ["episode", "second", "old", "foreign", "restricted"]
            .map(|id| json!({"media_file_id": id}));
        add_language_flags(&db, "show", &mut files).await.unwrap();
        let flags = files[0]["language_flags"].as_array().unwrap();
        let get = |code: &str| flags.iter().find(|f| f["code"] == code).unwrap();
        assert_eq!(flags.len(), 4);
        assert_eq!(get("fr")["audio"], true);
        assert_eq!(get("und")["audio"], true);
        assert_eq!(get("ja")["embedded"], true);
        assert_eq!(get("ja")["forced"], true);
        assert_ne!(get("ja")["full"], true);
        assert_eq!(get("ru")["sidecar"], true);
        assert_eq!(get("ru")["hearing_impaired"], true);
        assert_eq!(get("ru")["full"], true);
        assert!(flags.iter().all(|f| f["wanted"] != true));
        assert_eq!(files[1]["language_flags"][0]["code"], "en");
        for file in &files[2..] {
            assert_eq!(file["language_flags"], json!([]));
        }
        add_language_flags(&db, "private", &mut files)
            .await
            .unwrap();
        assert!(files.iter().all(|f| f["language_flags"] == json!([])));
    }

    #[tokio::test]
    async fn provenance_flags_are_isolated_between_database_instances() {
        let first = fixture().await;
        let second = fixture().await;
        second
            .with_conn(|conn| {
                conn.execute("UPDATE media_file_details SET mediainfo_json = NULL", [])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        let mut files = [json!({"media_file_id": "second"})];
        add_language_flags(&first, "show", &mut files)
            .await
            .unwrap();
        assert_eq!(files[0]["language_flags"][0]["code"], "en");
        add_language_flags(&second, "show", &mut files)
            .await
            .unwrap();
        assert_eq!(files[0]["language_flags"], json!([]));
    }
}
