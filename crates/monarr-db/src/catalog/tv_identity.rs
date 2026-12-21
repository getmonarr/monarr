//! Identify candidate TV owners before the caller checks files, nodes and activity.
//! Provider namespaces are independent. A title, a channel or an Arr row number
//! alone cannot identify a series.

use monarr_core::{MonarrError, Result};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

type Key = (&'static str, u64);

struct Series {
    id: String,
    keys: BTreeSet<Key>,
    channels: BTreeSet<String>,
}

impl Series {
    fn record(&mut self, scheme: &str, raw: &str) {
        let value = raw.trim();
        let scheme = scheme.trim().to_ascii_lowercase();
        let (provider, digits) = match scheme.as_str() {
            "tvdb" | "tvdb_id" | "tvdbid" => ("tvdb", value),
            "tmdb" | "tmdb_id" | "tmdbid" => ("tmdb", value),
            "tvmaze" | "tv_maze" | "tvmaze_id" | "tv_maze_id" | "tvmazeid" => ("tvmaze", value),
            "imdb" | "imdb_id" | "imdbid" => {
                let Some((prefix, digits)) = value.split_at_checked(2) else {
                    return;
                };
                if !prefix.eq_ignore_ascii_case("tt") || digits.len() < 7 {
                    return;
                }
                ("imdb", digits)
            }
            "youtube_channel" | "youtube_channel_id" => {
                // Compare the complete explicit link sets, preserving case.
                self.channels.insert(raw.to_owned());
                return;
            }
            _ => return,
        };
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return;
        }
        if let Some(number) = digits.parse::<u64>().ok().filter(|n| *n > 0) {
            self.keys.insert((provider, number));
        }
    }

    fn from_item(id: String, primary: Option<String>, metadata: &Value) -> Self {
        let mut series = Self {
            id,
            keys: BTreeSet::new(),
            channels: BTreeSet::new(),
        };
        if let Some(raw) = primary {
            if let Some((scheme, value)) = raw.split_once(':') {
                series.record(scheme, value);
            } else {
                // Only IMDb has a recognizable unprefixed title ID.
                series.record("imdb", &raw);
            }
        }
        if let Some(fields) = metadata.as_object() {
            for (name, value) in fields {
                match value {
                    Value::String(s) => series.record(name, s),
                    Value::Number(n) if n.is_u64() => series.record(name, &n.to_string()),
                    _ => {}
                }
            }
        }
        series
    }
}

pub(super) fn retain_provider_keys(c: &Connection, old: &str, owner: &str) -> rusqlite::Result<()> {
    let (primary, meta): (Option<String>, String) = c.query_row(
        "SELECT external_id, metadata_json FROM catalog_items WHERE id=?1",
        [old],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let meta = serde_json::from_str(&meta).map_err(|_| rusqlite::Error::InvalidQuery)?;
    for (scheme, n) in Series::from_item(old.to_owned(), primary, &meta).keys {
        let value = if scheme == "imdb" {
            format!("tt{n:07}")
        } else {
            n.to_string()
        };
        c.execute("INSERT OR IGNORE INTO external_ids(id,catalog_item_id,scheme,value) VALUES(?1,?2,?3,?4)",
            rusqlite::params![uuid::Uuid::new_v4().to_string(),owner,scheme,value])?;
    }
    Ok(())
}

fn load(conn: &Connection) -> rusqlite::Result<Vec<Series>> {
    // Keep all aliases, even several values for one scheme. Taking just the
    // first value can conceal a disagreement between primary provider IDs.
    let mut stmt = conn.prepare_cached(
        "SELECT c.id, c.external_id, c.metadata_json, e.scheme, e.value
         FROM catalog_items c LEFT JOIN external_ids e ON e.catalog_item_id = c.id
         WHERE c.kind = 'tv' AND lower(trim(c.status)) != 'retired'
           AND c.id NOT LIKE 'livetv:%'
         ORDER BY CASE WHEN c.id LIKE 'sonarr:%' THEN 0 WHEN c.id LIKE 'fs:%' THEN 2 ELSE 1 END,
                  julianday(c.created_at) IS NULL, julianday(c.created_at), c.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut series = Vec::<Series>::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if series.last().is_none_or(|s| s.id != id) {
            let Ok(meta) = serde_json::from_str::<Value>(&row.get::<_, String>(2)?) else {
                continue;
            };
            if ["source_app", "source"].iter().any(|key| {
                meta[*key]
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("livetv"))
            }) {
                continue;
            }
            series.push(Series::from_item(id, row.get(1)?, &meta));
        }
        if let (Some(item), Some(scheme)) = (series.last_mut(), row.get::<_, Option<String>>(3)?) {
            item.record(&scheme, &row.get::<_, String>(4)?);
        }
    }
    Ok(series)
}

fn unambiguous(series: &[Series], members: &[usize]) -> bool {
    let mut shared = series[members[0]].keys.clone();
    let mut values = HashMap::new();
    let mut links = None;
    for &i in members {
        let item = &series[i];
        shared.retain(|key| item.keys.contains(key));
        for &(provider, number) in &item.keys {
            if values
                .insert(provider, number)
                .is_some_and(|other| other != number)
            {
                return false;
            }
        }
        if !item.channels.is_empty() {
            if links.is_some_and(|prior| prior != &item.channels) {
                return false;
            }
            links = Some(&item.channels);
        }
    }
    !shared.is_empty()
}

pub(super) fn candidates(conn: &Connection) -> Result<Vec<(String, String)>> {
    let series = load(conn).map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut by_id = HashMap::<Key, Vec<usize>>::new();
    for (i, item) in series.iter().enumerate() {
        for &key in &item.keys {
            by_id.entry(key).or_default().push(i);
        }
    }

    // Visit the full connected component before choosing any pair. A third
    // conflicting row must veto a seemingly valid pair, even via another ID.
    let mut seen = vec![false; series.len()];
    let mut pairs = Vec::new();
    for (first, preferred) in series.iter().enumerate() {
        if seen[first] || preferred.keys.is_empty() {
            continue;
        }
        seen[first] = true;
        let mut members = vec![first];
        let mut cursor = 0;
        while cursor < members.len() {
            for key in &series[members[cursor]].keys {
                if let Some(peers) = by_id.remove(key) {
                    for i in peers {
                        if !seen[i] {
                            seen[i] = true;
                            members.push(i);
                        }
                    }
                }
            }
            cursor += 1;
        }
        if members.len() > 1 && unambiguous(&series, &members) {
            for &i in &members[1..] {
                pairs.push((series[i].id.clone(), preferred.id.clone()));
            }
        }
    }
    pairs.sort_unstable();
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use serde_json::json;

    fn catalog() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE catalog_items (
                 id TEXT PRIMARY KEY, kind TEXT DEFAULT 'tv', title TEXT DEFAULT 'Same title',
                 status TEXT DEFAULT 'wanted', external_id TEXT, metadata_json TEXT,
                 created_at TEXT DEFAULT '2020-01-01', root_path TEXT
             );
             CREATE TABLE external_ids (catalog_item_id TEXT, scheme TEXT, value TEXT);",
        )
        .unwrap();
        conn
    }

    fn add(conn: &Connection, id: &str, primary: Option<&str>, metadata: Value) {
        conn.execute(
            "INSERT INTO catalog_items(id, external_id, metadata_json, root_path)
             VALUES (?1, ?2, ?3, '/media/' || ?1)",
            params![id, primary, metadata.to_string()],
        )
        .unwrap();
    }

    fn link(conn: &Connection, id: &str, scheme: &str, value: &str) {
        conn.execute(
            "INSERT INTO external_ids VALUES (?1, ?2, ?3)",
            params![id, scheme, value],
        )
        .unwrap();
    }

    #[test]
    fn combines_providers_across_roots_and_prefers_sonarr() {
        let db = catalog();
        add(
            &db,
            "fs:tv:one",
            Some(" TvDb:0433067 "),
            json!({"tmdb_id":255552}),
        );
        add(
            &db,
            "sonarr:433067",
            None,
            json!({"tvdb_id":433067, "tmdb_id":"255552"}),
        );
        add(&db, "manual", None, json!({}));
        link(&db, "manual", "TVDB", "433067");
        link(
            &db,
            "sonarr:433067",
            "youtube_channel",
            "UCG2CL6EUjG8TVT1Tpl9nJdg",
        );
        db.execute(
            "UPDATE catalog_items SET created_at='2024-09-14' WHERE id='sonarr:433067'",
            [],
        )
        .unwrap();
        assert_eq!(
            candidates(&db).unwrap(),
            vec![
                ("fs:tv:one".into(), "sonarr:433067".into()),
                ("manual".into(), "sonarr:433067".into()),
            ]
        );
    }

    #[test]
    fn preserves_different_primary_tvdb_ids_even_with_explicit_alias() {
        let db = catalog();
        for (id, tvdb) in [("a", 322673), ("b", 419429)] {
            add(
                &db,
                id,
                Some("tt6594882"),
                json!({"tvdb_id":tvdb,"tmdb_id":125760}),
            );
            link(&db, id, "tvdb", &tvdb.to_string());
            link(&db, id, "youtube_channel", "UC1234567890abcdefghi-_J");
        }
        link(&db, "a", "tvdb", "419429");
        assert!(candidates(&db).unwrap().is_empty());
    }

    #[test]
    fn bridge_or_conflicting_peer_vetoes_entire_group() {
        let db = catalog();
        add(&db, "a", None, json!({"tvdb_id":33}));
        add(&db, "b", Some("tvdb:33"), json!({"tmdb_id":17}));
        add(&db, "c", Some("tmdb:17"), json!({}));
        assert!(candidates(&db).unwrap().is_empty());
        link(&db, "c", "tvdb", "34");
        assert!(candidates(&db).unwrap().is_empty());
    }

    #[test]
    fn channels_only_veto_and_provider_namespaces_are_distinct() {
        let db = catalog();
        add(&db, "a", Some("tmdb:4"), json!({}));
        add(&db, "b", Some("tvdb:4"), json!({}));
        for id in ["a", "b"] {
            link(&db, id, "youtube_channel", "UC1234567890abcdefghi-_J");
        }
        assert!(candidates(&db).unwrap().is_empty());
        link(&db, "a", "tv_maze", "0542");
        link(&db, "b", "tvmaze", "542");
        assert_eq!(candidates(&db).unwrap(), vec![("b".into(), "a".into())]);
        link(&db, "a", "youtube_channel", "UC1234567890abcdefghi-_j");
        assert!(candidates(&db).unwrap().is_empty());
    }

    #[test]
    fn ignores_unidentified_invalid_retired_livetv_and_other_domains() {
        let db = catalog();
        for id in ["sonarr:4", "fs:tv:4"] {
            add(
                &db,
                id,
                Some("4"),
                json!({"imdb_id":"tt0000000","tmdb_id":"-4","tvdb_id":0,"tvmaze_id":"4x"}),
            );
        }
        for id in ["retired", "movie", "livetv:recording", "native"] {
            add(&db, id, Some("tt1234567"), json!({}));
        }
        add(
            &db,
            "dvr",
            Some("tt1234567"),
            json!({"source_app":"livetv"}),
        );
        db.execute_batch(
            "UPDATE catalog_items SET status='retired' WHERE id='retired';
                          UPDATE catalog_items SET kind='movie' WHERE id='movie';",
        )
        .unwrap();
        assert!(candidates(&db).unwrap().is_empty());
        add(&db, "older", Some("imdb:TT1234567"), json!({}));
        db.execute(
            "UPDATE catalog_items SET created_at='2019-12-31' WHERE id='older'",
            [],
        )
        .unwrap();
        assert_eq!(
            candidates(&db).unwrap(),
            vec![("native".into(), "older".into())]
        );
    }
}
