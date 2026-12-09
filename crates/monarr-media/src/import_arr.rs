use chrono::Utc;
use monarr_core::{CatalogItem, MediaKind, MonarrError, Result};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_json, redact_error, redact_url, validate_http_url_with_policy, HttpClientPool,
    IpScopePolicy,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrSourceKind {
    Sonarr,
    Radarr,
    Prowlarr,
}

impl ArrSourceKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sonarr" => Some(Self::Sonarr),
            "radarr" => Some(Self::Radarr),
            "prowlarr" => Some(Self::Prowlarr),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sonarr => "sonarr",
            Self::Radarr => "radarr",
            Self::Prowlarr => "prowlarr",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ArrImportSummary {
    pub source: String,
    pub dry_run: bool,
    pub discovered: usize,
    pub imported: usize,
    pub indexers: Vec<Value>,
    pub items: Vec<CatalogItem>,
}

/// Non-destructively import catalog items (Sonarr v3 / Radarr v3) or redacted
/// indexer configs (Prowlarr v1) via strictly read-only HTTP `GET` requests.
/// Defaults to `dry_run = true`; only persists to `db` when `dry_run = false`.
pub async fn import_from_arr(
    kind: ArrSourceKind,
    base_url: &str,
    api_key: &str,
    db: &Database,
    dry_run: bool,
) -> Result<ArrImportSummary> {
    let validated_base =
        validate_http_url_with_policy(base_url, IpScopePolicy::AllowPrivateButBlockMetadata)?;
    let base = validated_base.as_str().trim_end_matches('/');
    let endpoint = match kind {
        ArrSourceKind::Sonarr => format!("{base}/api/v3/series"),
        ArrSourceKind::Radarr => format!("{base}/api/v3/movie"),
        ArrSourceKind::Prowlarr => format!("{base}/api/v1/indexer"),
    };
    let endpoint_url =
        validate_http_url_with_policy(&endpoint, IpScopePolicy::AllowPrivateButBlockMetadata)?;
    let safe_endpoint = redact_url(endpoint_url.as_str());

    let resp = HttpClientPool::shared()
        .no_redirect_lan_safe()
        .get(endpoint_url)
        .header("X-Api-Key", api_key)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| {
            MonarrError::Network(format!(
                "{} GET '{safe_endpoint}': {}",
                kind.as_str(),
                redact_error(&e)
            ))
        })?;
    if resp.status().is_redirection() {
        return Err(MonarrError::Policy(format!(
            "{} GET '{safe_endpoint}' refused HTTP redirect {} (redirect following disabled to protect X-Api-Key)",
            kind.as_str(),
            resp.status()
        )));
    }
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "{} GET '{safe_endpoint}' HTTP {}",
            kind.as_str(),
            resp.status()
        )));
    }
    let rows: Vec<Value> = read_bounded_json(resp, 16 * 1024 * 1024).await?;

    let now = Utc::now();
    let mut items = Vec::new();
    let mut indexers = Vec::new();

    match kind {
        ArrSourceKind::Sonarr => {
            for r in rows {
                let Some(title) = r.get("title").and_then(|v| v.as_str()) else {
                    continue;
                };
                let external_id = r
                    .get("imdbId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        r.get("tvdbId")
                            .and_then(|v| v.as_u64())
                            .map(|id| format!("tvdb:{id}"))
                    });
                let release_date = r
                    .get("nextAiring")
                    .or_else(|| r.get("firstAired"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.chars().take(10).collect::<String>());
                let has_file = r
                    .pointer("/statistics/episodeFileCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    > 0;
                let (poster_url, fanart_url) = crate::extract_arr_artwork_urls(&r);
                items.push(CatalogItem {
                    id: Uuid::new_v4().to_string(),
                    kind: MediaKind::Tv,
                    title: title.to_string(),
                    year: r
                        .get("year")
                        .and_then(|v| v.as_u64())
                        .and_then(|y| u16::try_from(y).ok()),
                    external_id,
                    monitored: r.get("monitored").and_then(|v| v.as_bool()).unwrap_or(true),
                    quality_profile: "default".into(),
                    root_path: PathBuf::from(r.get("path").and_then(|v| v.as_str()).unwrap_or("")),
                    status: if has_file { "available" } else { "wanted" }.into(),
                    metadata_json: json!({
                        "imported_from": "sonarr",
                        "release_date": release_date,
                        "poster_url": poster_url,
                        "fanart_url": fanart_url,
                    }),
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        ArrSourceKind::Radarr => {
            for r in rows {
                let Some(title) = r.get("title").and_then(|v| v.as_str()) else {
                    continue;
                };
                let imdb_id = r
                    .get("imdbId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let tmdb_id = r.get("tmdbId").and_then(|v| v.as_u64()).filter(|&v| v > 0);
                let external_id = imdb_id
                    .clone()
                    .or_else(|| tmdb_id.map(|id| format!("tmdb:{id}")));
                let release_date = r
                    .get("digitalRelease")
                    .or_else(|| r.get("inCinemas"))
                    .or_else(|| r.get("physicalRelease"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.chars().take(10).collect::<String>());
                let has_file = r.get("hasFile").and_then(|v| v.as_bool()).unwrap_or(false);
                let monitored = r.get("monitored").and_then(|v| v.as_bool()).unwrap_or(true);
                let (poster_url, fanart_url) = crate::extract_arr_artwork_urls(&r);
                let min_avail_raw = r
                    .get("minimumAvailability")
                    .and_then(|v| v.as_str())
                    .unwrap_or("released");
                let min_avail_norm = match min_avail_raw
                    .trim()
                    .to_ascii_lowercase()
                    .replace(['-', '_'], "")
                    .as_str()
                {
                    "tba" => "tba",
                    "announced" => "announced",
                    "incinemas" => "in_cinemas",
                    _ => "released",
                };
                let runtime = r.get("runtime").and_then(|v| v.as_u64()).unwrap_or(0);
                let studio = r
                    .get("studio")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let studios: Vec<String> = studio.iter().cloned().collect();
                let genres: Vec<String> = r
                    .get("genres")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|g| g.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let collection_tmdb_id = r.pointer("/collection/tmdbId").and_then(|v| v.as_u64());
                let collection_title = r
                    .pointer("/collection/title")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let orig_lang = r
                    .pointer("/originalLanguage/name")
                    .or_else(|| r.get("originalLanguage"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let root_folder_path = r
                    .get("rootFolderPath")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let quality_profile = r
                    .get("qualityProfileName")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("default")
                    .to_string();

                let mut meta = json!({
                    "imported_from": "radarr",
                    "tmdb_id": tmdb_id,
                    "imdb_id": imdb_id,
                    "original_title": r.get("originalTitle").and_then(|v| v.as_str()),
                    "movie_status": r.get("status").and_then(|v| v.as_str()).unwrap_or("released"),
                    "minimum_availability": min_avail_norm,
                    "minimumAvailability": min_avail_raw,
                    "in_cinemas": r.get("inCinemas").and_then(|v| v.as_str()),
                    "digital_release": r.get("digitalRelease").and_then(|v| v.as_str()),
                    "physical_release": r.get("physicalRelease").and_then(|v| v.as_str()),
                    "release_date": release_date,
                    "runtime": runtime,
                    "runtime_mins": runtime,
                    "certification": r.get("certification").and_then(|v| v.as_str()),
                    "studio": studio,
                    "studios": studios,
                    "overview": r.get("overview").and_then(|v| v.as_str()),
                    "genres": genres,
                    "collection_tmdb_id": collection_tmdb_id,
                    "collection_title": collection_title,
                    "original_language": orig_lang,
                    "poster_url": poster_url,
                    "fanart_url": fanart_url,
                    "root_folder_path": root_folder_path,
                });
                if let Some(alt) = r.get("alternateTitles").and_then(|v| v.as_array()) {
                    let alts: Vec<String> = alt
                        .iter()
                        .filter_map(|a| a.get("title").and_then(|t| t.as_str()))
                        .map(ToOwned::to_owned)
                        .take(12)
                        .collect();
                    if !alts.is_empty() {
                        meta["alternative_titles"] = json!(alts);
                    }
                }
                items.push(CatalogItem {
                    id: Uuid::new_v4().to_string(),
                    kind: MediaKind::Movie,
                    title: title.to_string(),
                    year: r
                        .get("year")
                        .and_then(|v| v.as_u64())
                        .and_then(|y| u16::try_from(y).ok()),
                    external_id,
                    monitored,
                    quality_profile,
                    root_path: PathBuf::from(r.get("path").and_then(|v| v.as_str()).unwrap_or("")),
                    status: if has_file {
                        "available"
                    } else if monitored {
                        "wanted"
                    } else {
                        "unmonitored"
                    }
                    .into(),
                    metadata_json: meta,
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        ArrSourceKind::Prowlarr => {
            for r in rows {
                let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("indexer");
                let protocol = r
                    .get("protocol")
                    .and_then(|v| v.as_str())
                    .unwrap_or("torrent");
                let enabled = r.get("enable").and_then(|v| v.as_bool()).unwrap_or(true);
                let id_num = r.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let idx_kind = if protocol.eq_ignore_ascii_case("usenet") {
                    "newznab"
                } else {
                    "torznab"
                };
                indexers.push(json!({
                    "id": format!("prowlarr-{id_num}"),
                    "name": name,
                    "kind": idx_kind,
                    "url": format!("{base}/{id_num}/api"),
                    "api_key": "[REDACTED]",
                    "enabled": enabled,
                }));
            }
        }
    }

    let discovered = match kind {
        ArrSourceKind::Prowlarr => indexers.len(),
        _ => items.len(),
    };
    let mut imported = 0usize;
    if !dry_run {
        for item in &items {
            db.upsert_catalog_item(item).await?;
            imported += 1;
        }
    }

    Ok(ArrImportSummary {
        source: kind.as_str().to_string(),
        dry_run,
        discovered,
        imported,
        indexers,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Json, Router};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn imports_sonarr_radarr_and_prowlarr_non_destructively() {
        let app = Router::new()
            .route(
                "/api/v3/series",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers.get("X-Api-Key").unwrap(), "arr-key");
                    Json(json!([{
                        "title": "Severance",
                        "year": 2022,
                        "imdbId": "tt11280740",
                        "monitored": true,
                        "path": "/data/tv/Severance",
                        "nextAiring": "2026-01-17T00:00:00Z",
                        "statistics": { "episodeFileCount": 9 }
                    }]))
                }),
            )
            .route(
                "/api/v3/movie",
                get(|| async {
                    Json(json!([{
                        "title": "Arrival",
                        "year": 2016,
                        "tmdbId": 329865,
                        "imdbId": "tt2543164",
                        "monitored": true,
                        "path": "/data/movies/Arrival (2016)",
                        "rootFolderPath": "/data/movies",
                        "minimumAvailability": "inCinemas",
                        "inCinemas": "2016-11-11T00:00:00Z",
                        "hasFile": false,
                        "digitalRelease": "2017-01-31T00:00:00Z",
                        "runtime": 116,
                        "certification": "PG-13",
                        "studio": "Paramount Pictures",
                        "originalLanguage": { "name": "English" },
                        "collection": { "tmdbId": 422837, "title": "Sci-Fi Collection" },
                        "images": [{ "coverType": "poster", "remoteUrl": "https://image.tmdb.org/t/p/original/arrival-poster.jpg" }]
                    }]))
                }),
            )
            .route(
                "/api/v1/indexer",
                get(|| async {
                    Json(json!([{
                        "id": 7,
                        "name": "ExampleTracker",
                        "protocol": "torrent",
                        "enable": true
                    }]))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let base = format!("http://{addr}");

        // Dry-run Sonarr does not persist.
        let dry = import_from_arr(ArrSourceKind::Sonarr, &base, "arr-key", &db, true)
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.discovered, 1);
        assert_eq!(dry.imported, 0);
        assert!(db.list_catalog_items(None).await.unwrap().is_empty());

        // Apply Radarr persists movie with release_date metadata.
        let applied = import_from_arr(ArrSourceKind::Radarr, &base, "arr-key", &db, false)
            .await
            .unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.imported, 1);
        let stored = db.list_catalog_items(Some(MediaKind::Movie)).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].title, "Arrival");
        assert_eq!(stored[0].metadata_json["release_date"], "2017-01-31");
        assert_eq!(
            stored[0].metadata_json["minimum_availability"],
            "in_cinemas"
        );
        assert_eq!(stored[0].metadata_json["minimumAvailability"], "inCinemas");
        assert_eq!(stored[0].metadata_json["collection_tmdb_id"], 422837);
        assert_eq!(stored[0].metadata_json["certification"], "PG-13");
        assert_eq!(stored[0].metadata_json["runtime_mins"], 116);
        assert_eq!(
            stored[0].metadata_json["poster_url"],
            "https://image.tmdb.org/t/p/original/arrival-poster.jpg"
        );

        // Prowlarr returns redacted Torznab config stub.
        let prowl = import_from_arr(ArrSourceKind::Prowlarr, &base, "arr-key", &db, true)
            .await
            .unwrap();
        assert_eq!(prowl.discovered, 1);
        assert_eq!(prowl.indexers[0]["kind"], "torznab");
        assert_eq!(prowl.indexers[0]["api_key"], "[REDACTED]");
    }

    #[tokio::test]
    async fn import_arr_never_follows_redirects_or_leaks_api_key() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let trap_hits = Arc::new(AtomicUsize::new(0));
        let trap_hits_c = Arc::clone(&trap_hits);
        let trap_app = Router::new().fallback(get(move |headers: HeaderMap| {
            let hits = Arc::clone(&trap_hits_c);
            async move {
                let _ = headers.get("X-Api-Key");
                hits.fetch_add(1, Ordering::SeqCst);
                Json(json!([]))
            }
        }));
        let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(trap_listener, trap_app).await;
        });

        let trap_url = format!("http://{trap_addr}/steal");
        let redirect_app = Router::new().fallback(get(move || {
            let loc = trap_url.clone();
            async move { (StatusCode::FOUND, [("Location", loc)], "").into_response() }
        }));
        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(redirect_listener, redirect_app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let base = format!("http://{redirect_addr}");
        for kind in [
            ArrSourceKind::Sonarr,
            ArrSourceKind::Radarr,
            ArrSourceKind::Prowlarr,
        ] {
            let res = import_from_arr(kind, &base, "secret-arr-key", &db, true).await;
            assert!(res.is_err(), "redirect must fail closed for {kind:?}");
        }
        assert_eq!(
            trap_hits.load(Ordering::SeqCst),
            0,
            "redirect must NEVER be followed or leak X-Api-Key"
        );

        // Metadata endpoints must be blocked even under LAN opt-in.
        for blocked in [
            "http://169.254.169.254/latest/meta-data",
            "http://metadata.google.internal",
        ] {
            let err = import_from_arr(ArrSourceKind::Sonarr, blocked, "secret-arr-key", &db, true)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for '{blocked}', got {err}"
            );
        }
    }
}
