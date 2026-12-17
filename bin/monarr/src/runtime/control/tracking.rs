//! Local title membership only. Never include account data, catalog paths, IDs of
//! other users' requests, or guess identities from titles.
use super::*;
use monarr_core::{CatalogItem, MediaKind};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

fn provider_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

fn prefixed_id(value: Option<&str>, prefix: &str) -> Option<u64> {
    value?
        .strip_prefix(prefix)?
        .trim_start_matches('/')
        .parse()
        .ok()
        .filter(|&n| n > 0)
}

fn key(
    kind: MediaKind,
    tmdb: Option<u64>,
    tvdb: Option<u64>,
    tvmaze: Option<u64>,
    fallback: &str,
) -> String {
    let family = kind.as_str();
    if let Some(n) = tmdb {
        format!("{family}:tmdb:{n}")
    } else if let Some(n) = tvdb {
        format!("{family}:tvdb:{n}")
    } else if let Some(n) = tvmaze {
        format!("{family}:tvmaze:{n}")
    } else {
        format!("{family}:local:{fallback}")
    }
}

fn source(item: &CatalogItem) -> &'static str {
    match item.metadata_json["source_app"].as_str() {
        Some("monarr-collection-sync") => "Collection sync",
        Some("radarr") => "Radarr",
        Some("sonarr") => "Sonarr",
        _ => "Library",
    }
}

fn step(stage: &str) -> &'static str {
    match stage {
        "Available" => "Ready to watch.",
        "Partially available" => "Some episodes are ready. Check the remaining seasons.",
        "Action needed" => "Review the stalled or held transfer in Pipeline.",
        "Transferring" => "Wait for the download and import.",
        "Awaiting approval" => "A manager needs to review the request.",
        "Date unknown" => "Waiting for release information.",
        "In theaters" | "Upcoming" => "Waiting for an eligible release.",
        "Missing" => "Waiting for a matching copy.",
        _ => "Waiting for acquisition or a library update.",
    }
}

pub(super) async fn snapshot(rt: &MonarrRuntime) -> Result<Value> {
    let (catalog, requests, external, bindings, plex) = tokio::try_join!(
        rt.db.list_catalog_items(None),
        rt.seerr.compat_request_snapshot(),
        rt.db.list_all_external_ids(),
        rt.db.list_all_transfer_bindings(),
        rt.db.list_plex_items(None)
    )?;
    let index = DiscoverEnrichIndex::build(&catalog, &plex, &[]);
    let mut ids = HashMap::new();
    for external_id in external {
        if let Ok(n) = external_id.value.parse::<u64>() {
            if n > 0 {
                let scheme = match external_id.scheme.as_str() {
                    "tmdb" => "tmdb",
                    "tvdb" => "tvdb",
                    "tvmaze" => "tvmaze",
                    _ => continue,
                };
                ids.insert((external_id.catalog_item_id, scheme), n);
            }
        }
    }
    let mut transfers = HashMap::new();
    for b in bindings.into_iter().filter(|b| !b.blocklisted) {
        let priority = match b.state.as_str() {
            "stalled" | "held" => 1,
            "snatched" | "downloading" | "pending_unpack" | "ready_to_import" => 2,
            _ => continue,
        };
        let slot = transfers.entry(b.catalog_item_id).or_insert(priority);
        *slot = (*slot).max(priority);
    }
    let mut rows = BTreeMap::new();
    let mut links = HashMap::new();
    let mut tvdb_keys = HashMap::new();
    let now = chrono::Utc::now();
    for c in catalog
        .iter()
        .filter(|c| matches!(c.kind, MediaKind::Movie | MediaKind::Tv))
    {
        let tmdb = provider_id(&c.metadata_json["tmdb_id"])
            .or_else(|| provider_id(&c.metadata_json["tmdbId"]))
            .or_else(|| prefixed_id(c.external_id.as_deref(), "tmdb:"))
            .or_else(|| ids.get(&(c.id.clone(), "tmdb")).copied());
        let tvdb = provider_id(&c.metadata_json["tvdb_id"])
            .or_else(|| prefixed_id(c.external_id.as_deref(), "tvdb:"))
            .or_else(|| ids.get(&(c.id.clone(), "tvdb")).copied());
        let tvmaze = provider_id(&c.metadata_json["tvmaze_id"])
            .or_else(|| prefixed_id(c.external_id.as_deref(), "tvmaze:"))
            .or_else(|| ids.get(&(c.id.clone(), "tvmaze")).copied());
        let k = key(c.kind, tmdb, tvdb, tvmaze, &c.id);
        links.insert((c.kind, c.id.as_str()), k.clone());
        if let Some(id) = tvdb {
            tvdb_keys.insert((c.kind, id), k.clone());
        }
        let plex = index.plex_by_cat.contains_key(c.id.as_str())
            || tmdb.is_some_and(|id| index.plex_by_tmdb.contains_key(&(c.kind, id)))
            || tvdb.is_some_and(|id| index.plex_by_tvdb.contains_key(&(c.kind, id)));
        let (availability, date) = monarr_core::classify_movie_availability_state(c, now);
        let partial = c.status == "partial"
            || (c.kind == MediaKind::Tv
                && c.metadata_json["episode_file_count"].as_u64().unwrap_or(0) > 0);
        let transfer = transfers.get(&c.id).copied();
        let (stage, status) = if c.status == "available" {
            ("Available", "available")
        } else if partial {
            ("Partially available", "partially_available")
        } else if plex {
            ("Available", "available")
        } else if transfer == Some(2) {
            ("Transferring", "tracking")
        } else if transfer == Some(1) {
            ("Action needed", "tracking")
        } else {
            match availability {
                "unmonitored" => continue,
                "in_cinemas" => ("In theaters", "waiting_release"),
                "upcoming" => ("Upcoming", "waiting_release"),
                "tba" => ("Date unknown", "waiting_release"),
                _ => ("Missing", "tracking"),
            }
        };
        let visible = transfer.is_some() || (c.monitored && status != "available");
        rows.insert(
            k,
            json!({"kind":c.kind.as_str(), "title":c.title, "year":c.year,
            "tmdb_id":tmdb, "tvdb_id":tvdb, "tvmaze_id":tvmaze,
            "catalog_item_id":c.id, "source":source(c), "stage":stage,
            "monarr_status":status, "date":date, "visible":visible, "in_library":true,
            "available_on_plex":plex, "queued_hd":!partial, "queued_4k":false}),
        );
    }
    for &(kind, tmdb) in index.plex_by_tmdb.keys() {
        if matches!(kind, MediaKind::Movie | MediaKind::Tv) {
            rows.entry(key(kind, Some(tmdb), None, None, ""))
                .or_insert_with(|| {
                    json!({
                        "kind":kind.as_str(), "tmdb_id":tmdb, "visible":false, "stage":"Available",
                        "available_on_plex":true, "monarr_status":"available", "source":"Plex"
                    })
                });
        }
    }
    for r in requests
        .iter()
        .filter(|r| matches!(r.kind, MediaKind::Movie | MediaKind::Tv))
    {
        if !matches!(
            r.status.as_str(),
            "pending" | "approved" | "processing" | "available" | "partially_available"
        ) || r.media_status == "failed"
        {
            continue;
        }
        let tmdb = r
            .tmdb_id
            .filter(|&id| id > 0)
            .or_else(|| prefixed_id(r.external_id.as_deref(), "tmdb:"));
        let tvdb = r.tvdb_id.filter(|&id| id > 0);
        let tvmaze = prefixed_id(r.external_id.as_deref(), "tvmaze:");
        let k = r
            .catalog_item_id
            .as_deref()
            .and_then(|id| links.get(&(r.kind, id)))
            .or_else(|| tvdb.and_then(|id| tvdb_keys.get(&(r.kind, id))))
            .cloned()
            .unwrap_or_else(|| key(r.kind, tmdb, tvdb, tvmaze, &r.id));
        let row = rows.entry(k).or_insert_with(|| {
            json!({
                "kind":r.kind.as_str(), "tmdb_id":tmdb, "tvdb_id":tvdb, "source":"Request",
                "stage":"Awaiting approval", "monarr_status":"pending"
            })
        });
        if row["title"].is_null() {
            row["title"] = json!(r.title);
        }
        if row["year"].is_null() {
            row["year"] = json!(r.year);
        }
        if row["tmdb_id"].is_null() {
            row["tmdb_id"] = json!(tmdb);
        }
        if row["tvmaze_id"].is_null() && tvmaze.is_some() {
            row["tvmaze_id"] = json!(tvmaze);
        }
        row["visible"] = json!(true);
        row["has_request"] = json!(true);
        row[if r.is_4k { "queued_4k" } else { "queued_hd" }] = json!(true);
        if r.media_status == "available" || r.status == "available" {
            row["monarr_status"] = json!("available");
            row["stage"] = json!("Available");
        } else if row["monarr_status"] != "available" {
            if r.media_status == "partially_available" || r.status == "partially_available" {
                row["monarr_status"] = json!("partially_available");
                row["stage"] = json!("Partially available");
            } else if row["monarr_status"] != "partially_available" {
                if r.status != "pending" {
                    row["monarr_status"] = json!("processing");
                    if row["stage"] == "Awaiting approval" {
                        row["stage"] = json!("In queue");
                    }
                } else if row["monarr_status"] != "processing" {
                    row["monarr_status"] = json!("pending");
                }
            }
        }
    }
    let mut items: Vec<_> = rows.into_values().collect();
    for row in &mut items {
        row["next"] = json!(step(row["stage"].as_str().unwrap_or_default()));
    }
    items.sort_by_cached_key(|v| v["title"].as_str().unwrap_or_default().to_lowercase());
    Ok(json!({"items":items}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_respect_kind_and_provider() {
        assert_ne!(
            key(MediaKind::Movie, Some(4), None, None, ""),
            key(MediaKind::Tv, Some(4), None, None, "")
        );
        assert_ne!(
            key(MediaKind::Tv, Some(4), None, None, ""),
            key(MediaKind::Tv, None, Some(4), None, "")
        );
        assert_ne!(
            key(MediaKind::Tv, None, Some(4), None, ""),
            key(MediaKind::Tv, None, None, Some(4), "")
        );
        assert_eq!(prefixed_id(Some("tmdb:42"), "tmdb:"), Some(42));
        assert_eq!(prefixed_id(Some("42"), "tmdb:"), None);
        assert_eq!(prefixed_id(Some("tvmaze:42"), "tvmaze:"), Some(42));
    }
}
