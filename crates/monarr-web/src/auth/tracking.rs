//! Shared membership is projected on every read, outside the metadata caches.
use super::*;
use monarr_core::ExternalIdScheme;
use std::collections::{HashMap, HashSet};

pub(super) async fn list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let keep_catalog_link = principal
        .as_ref()
        .is_some_and(AuthPrincipal::allows_media_playback);
    match st.control.request_tracking().await {
        Ok(Some(mut snapshot)) => {
            if let Some(items) = snapshot.get_mut("items").and_then(Value::as_array_mut) {
                items.retain(|v| v["visible"] == true);
                for item in items.iter_mut().filter_map(Value::as_object_mut) {
                    let valid_cat = keep_catalog_link
                        && item
                            .get("catalog_item_id")
                            .and_then(Value::as_str)
                            .is_some_and(super::is_single_media_segment);
                    if !valid_cat {
                        item.remove("catalog_item_id");
                    }
                }
                return with_no_store_private(
                    Json(json!({"items":items, "total":items.len()})).into_response(),
                );
            }
            unavailable()
        }
        _ => unavailable(),
    }
}

fn unavailable() -> Response {
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "Shared queue unavailable. Retry to check tracking.",
    )
}

fn num(id: &Value) -> Option<u64> {
    id.as_u64()
        .or_else(|| id.as_str()?.parse().ok())
        .filter(|&n| n > 0)
}

fn tmdb(v: &Value) -> Option<u64> {
    num(&v["tmdb_id"])
        .or_else(|| num(&v["tmdbId"]))
        .or_else(|| num(v.pointer("/external_ids/tmdb")?))
        .or_else(|| num(v.pointer("/external_ids/tmdb_id")?))
        .or_else(|| {
            v["external_id"]
                .as_str()?
                .strip_prefix("tmdb:")?
                .trim_start_matches('/')
                .parse()
                .ok()
                .filter(|&n| n > 0)
        })
}

fn tvdb(v: &Value) -> Option<u64> {
    num(&v["tvdb_id"])
        .or_else(|| num(&v["tvdbId"]))
        .or_else(|| num(v.pointer("/external_ids/tvdb")?))
        .or_else(|| num(v.pointer("/external_ids/tvdb_id")?))
}

fn kind(v: &Value, fallback: &str) -> Option<MediaKind> {
    MediaKind::parse(
        v["media_type"]
            .as_str()
            .or_else(|| v["mediaType"].as_str())
            .or_else(|| v["kind"].as_str())
            .unwrap_or(fallback),
    )
}

pub(super) fn clear(row: &mut Value, status: &str) {
    if let Some(o) = row.as_object_mut() {
        for key in [
            "request_status",
            "request_id",
            "mediaInfo",
            "catalog_item_id",
            "requested_by",
            "user_id",
            "requests",
            "queued_hd",
            "queued_4k",
            "has_request",
            "plex_rating_key",
        ] {
            o.remove(key);
        }
        for k in ["monarr_status", "availability_status", "availability"] {
            o.insert(k.to_string(), json!(status));
        }
        o.insert("in_library".into(), json!(false));
        o.insert("available_on_plex".into(), json!(false));
    }
}

pub(super) struct Index<'a> {
    providers: HashMap<(MediaKind, ExternalIdScheme, u64), &'a Value>,
    catalog: HashSet<(MediaKind, &'a str)>,
}

impl<'a> Index<'a> {
    pub(super) fn new(snapshot: &'a Value) -> Self {
        let mut map = HashMap::new();
        let mut catalog = HashSet::new();
        for row in snapshot["items"].as_array().into_iter().flatten() {
            let Some(k) = kind(row, "") else { continue };
            if let Some(id) = tmdb(row) {
                map.insert((k, ExternalIdScheme::Tmdb, id), row);
            }
            if let Some(id) = tvdb(row) {
                map.insert((k, ExternalIdScheme::Tvdb, id), row);
            }
            if let Some(id) = num(&row["tvmaze_id"]) {
                map.insert((k, ExternalIdScheme::TvMaze, id), row);
            }
            if let Some(id) = row["catalog_item_id"].as_str() {
                catalog.insert((k, id));
            }
        }
        Self {
            providers: map,
            catalog,
        }
    }

    fn matched(&self, row: &Value, k: MediaKind, id: Option<u64>) -> Option<&Value> {
        let lookup = |scheme, n: Option<u64>| self.providers.get(&(k, scheme, n?)).copied();
        if let Some(found) = lookup(ExternalIdScheme::Tmdb, id) {
            return Some(found);
        }
        let tvdb_id = tvdb(row);
        let found = lookup(ExternalIdScheme::Tvdb, tvdb_id)
            .or_else(|| lookup(ExternalIdScheme::TvMaze, num(&row["tvmaze_id"])))?;
        // A reused or stale secondary ID cannot supersede a conflicting primary ID.
        if matches!((id, tmdb(found)), (Some(a), Some(b)) if a != b)
            || matches!((tvdb_id, tvdb(found)), (Some(a), Some(b)) if a != b)
        {
            return None;
        }
        Some(found)
    }

    pub(super) fn enrich(&self, row: &mut Value, fallback: &str) {
        let found = kind(row, fallback).and_then(|k| self.matched(row, k, tmdb(row)));
        let status = found
            .and_then(|v| v["monarr_status"].as_str())
            .unwrap_or("not_requested");
        clear(row, status);
        if let Some(r) = found {
            for field in [
                "queued_hd",
                "queued_4k",
                "has_request",
                "in_library",
                "available_on_plex",
            ] {
                row[field] = json!(r[field] == true);
            }
            // Restore the library link only from a provider-keyed match, never
            // from the metadata candidate's weaker title/year lookup.
            if let Some(id) = r["catalog_item_id"].as_str() {
                row["catalog_item_id"] = json!(id);
            }
            if tmdb(row).is_none() {
                row["tmdb_id"] = r["tmdb_id"].clone();
            }
        }
    }

    // All browse surfaces pass through this predicate. Only provider pages
    // have a bare TMDB "id". Catalog and watchlist identifiers are local.
    fn retain(&self, rows: &mut Vec<Value>, fallback: &str, source: Source) {
        let mut seen = HashSet::new();
        rows.retain_mut(|row| {
            let Some(k @ (MediaKind::Movie | MediaKind::Tv)) = kind(row, fallback) else {
                return false;
            };
            let id = tmdb(row).or_else(|| source.provider().then(|| num(&row["id"])).flatten());
            if self.matched(row, k, id).is_some()
                || (!source.provider()
                    && row["catalog_item_id"]
                        .as_str()
                        .is_some_and(|c| self.catalog.contains(&(k, c))))
                || id.is_some_and(|n| !seen.insert((k, n)))
            {
                return false;
            }
            if source != Source::Raw {
                clear(row, "not_requested");
                if let Some(id) = id {
                    row["tmdb_id"] = json!(id);
                }
                row["media_type"] = json!(k.as_str());
                if source == Source::Seerr {
                    row["mediaInfo"] = json!({"status":1, "requests":[]});
                }
            }
            true
        });
    }

    fn filter(
        &self,
        value: &mut Value,
        fallback: &str,
        source: Source,
        query: Option<&DiscoverQuery>,
    ) {
        let apply = |rows: &mut Vec<Value>, kind: &str| {
            self.retain(rows, kind, source);
            // Provider pages already have filters, ordering and boundaries.
            let Some(q) = query else { return rows.len() };
            filter_sort(rows, q);
            let total = rows.len();
            if let Some(page) = q.page {
                *rows = std::mem::take(rows)
                    .into_iter()
                    .skip(page.saturating_sub(1) as usize * 20)
                    .take(20)
                    .collect();
            }
            total
        };
        if let Some(rows) = value.as_array_mut() {
            apply(rows, fallback);
            return;
        }
        for key in [
            "results",
            "candidates",
            "items",
            "recommendations",
            "movies",
            "new_tv",
            "returning_tv",
        ] {
            let Some(rows) = value.get_mut(key).and_then(Value::as_array_mut) else {
                continue;
            };
            let kind = match key {
                "movies" => "movie",
                "new_tv" | "returning_tv" => "tv",
                _ => fallback,
            };
            let total = apply(rows, kind);
            if matches!(key, "new_tv" | "returning_tv" | "movies") {
                continue;
            }
            let count = rows.len();
            if let Some(q) = query {
                value["total_results"] = json!(total);
                value["page"] = json!(q.page.unwrap_or(1).max(1));
            }
            if value.get("count").is_some() {
                value["count"] = json!(count);
            }
            // Preserve upstream page boundaries and totals when more pages
            // exist. Locally paged lists can report exact filtered counts.
            let pages = num(&value["total_pages"])
                .or_else(|| num(&value["totalPages"]))
                .unwrap_or(1);
            if !source.provider() || pages == 1 {
                for field in ["total_results", "totalResults", "total"] {
                    if value.get(field).is_some() {
                        value[field] = json!(total);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Source {
    Tmdb,
    Local,
    Seerr,
    // Saved watchlist entries and import list cards keep their native payloads.
    Raw,
}
impl Source {
    fn provider(self) -> bool {
        matches!(self, Self::Tmdb | Self::Seerr)
    }
}

async fn snapshot(st: &WebAppState) -> std::result::Result<Value, Response> {
    match st.control.request_tracking().await {
        Ok(Some(v)) if v["items"].is_array() => return Ok(v),
        Ok(None) => {}
        _ => return Err(unavailable()),
    }
    // Legacy adapters without the joint projection still have formal
    // requests and the catalog. Never use a title/year guess to hide a row.
    let (requests, library, plex) = tokio::join!(
        st.control.list_requests(),
        st.control.list_library(None),
        st.control.plex_library_enrichment()
    );
    let mut items = match requests {
        Ok(Value::Array(rows)) => rows,
        Ok(v) => v["items"]
            .as_array()
            .or_else(|| v["requests"].as_array())
            .cloned()
            .ok_or_else(unavailable)?,
        Err(e) if e.is_module_unavailable() => Vec::new(),
        Err(_) => return Err(unavailable()),
    };
    items.retain(|r| {
        matches!(
            r["status"].as_str(),
            Some("approved" | "processing" | "pending" | "available" | "partially_available")
        ) && r["media_status"] != "failed"
    });
    for c in library.unwrap_or_default() {
        if c.monitored || matches!(c.status.as_str(), "available" | "partial") {
            items.push(
                json!({"kind":c.kind.as_str(), "catalog_item_id":c.id, "external_id":c.external_id,
                "tmdb_id":tmdb(&c.metadata_json), "tvdb_id":tvdb(&c.metadata_json)}),
            );
        }
    }
    if let Ok(mut v) = plex {
        if let Some(rows) = v.get_mut("items").and_then(Value::as_array_mut) {
            items.append(rows);
        }
    }
    Ok(json!({"items":items}))
}

pub(crate) async fn filter_feed(
    st: &WebAppState,
    v: &mut Value,
    kind: &str,
    source: Source,
) -> std::result::Result<(), Response> {
    let snapshot = snapshot(st).await?;
    Index::new(&snapshot).filter(v, kind, source, None);
    Ok(())
}

pub(super) async fn movies_or_recent(st: &WebAppState) -> Result<Value> {
    match st.control.movie_discover_recommendations().await {
        Err(e) if e.is_module_unavailable() => {
            st.control
                .horizon_recent(json!({"kind":"movie","limit":60}))
                .await
        }
        res => res,
    }
}

pub(super) async fn browse(
    st: &WebAppState,
    mut v: Value,
    kind: &str,
    q: &DiscoverQuery,
    provider: bool,
) -> Response {
    let snapshot = match snapshot(st).await {
        Ok(snapshot) => snapshot,
        Err(r) => return r,
    };
    let (source, query) = if provider {
        (Source::Tmdb, None)
    } else {
        (Source::Local, Some(q))
    };
    Index::new(&snapshot).filter(&mut v, kind, source, query);
    with_no_store_private(Json(v).into_response())
}

pub(super) async fn trending(st: &WebAppState, requested_page: Option<u32>) -> Response {
    let snapshot = match snapshot(st).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let index = Index::new(&snapshot);
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut feed = false;
    let page = requested_page.unwrap_or(1).max(1);
    // Fill the unpaged home rail. Explicit page requests never borrow from
    // the following provider page, which would repeat titles on navigation.
    let lookahead = if requested_page.is_some() { 1 } else { 3 };
    for n in page..page.saturating_add(lookahead) {
        let payload = json!({"mode":"trending", "kind":"movie", "page":n});
        let Some(mut v) = try_seerr_discover(st, payload).await else {
            break;
        };
        feed = true;
        index.filter(&mut v, "movie", Source::Tmdb, None);
        results.extend(
            v["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| {
                    kind(r, "movie") == Some(MediaKind::Movie)
                        && tmdb(r).is_some_and(|id| seen.insert(id))
                })
                .take(20 - results.len())
                .cloned(),
        );
        if results.len() == 20 || v["total_pages"].as_u64().is_some_and(|max| n as u64 >= max) {
            break;
        }
    }
    if !feed {
        let mut v = match movies_or_recent(st).await {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        index.filter(&mut v, "movie", Source::Local, None);
        let rows = ["results", "items", "recommendations", "candidates"]
            .iter()
            .find_map(|&k| v[k].as_array())
            .or_else(|| v.as_array());
        results.extend(
            rows.into_iter()
                .flatten()
                .filter(|r| kind(r, "movie") == Some(MediaKind::Movie) && tmdb(r).is_some())
                .skip(page.saturating_sub(1) as usize * 20)
                .take(20)
                .cloned(),
        );
    }
    with_no_store_private(
        Json(json!({"page":page, "total_results":results.len(), "results":results}))
            .into_response(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_filter_is_stable_and_private_across_pages() {
        let mut rows: Vec<Value> = (1..=510)
            .map(|id| json!({"kind":"movie","tmdb_id":id, "monarr_status":"waiting_release"}))
            .collect();
        rows.push(json!({"kind":"tv","tmdb_id":511,"monarr_status":"pending"}));
        rows[509]["catalog_item_id"] = json!("matched");
        let snapshot = json!({"items":rows});
        let index = Index::new(&snapshot);
        let mut page = json!({"results":[{"id":510},{"id":3}]});
        index.filter(&mut page, "movie", Source::Tmdb, None);
        assert_eq!(page["results"], json!([]));
        let mut page = json!({"items":[{"tmdb_id":511},{"tmdb_id":511},{"kind":"tv","tmdb_id":511},{"tmdb_id":514}]});
        index.filter(&mut page, "movie", Source::Local, None);
        let output = page["items"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["tmdb_id"], 511);
        let mut direct = json!({"title":"Same", "tmdb_id":510,"request_id":"private","mediaInfo":{"requests":[1]}});
        index.enrich(&mut direct, "movie");
        assert_eq!(direct["monarr_status"], "waiting_release");
        assert_eq!(direct["catalog_item_id"], "matched");
        assert!(direct.get("request_id").is_none() && direct.get("mediaInfo").is_none());
        direct["tmdb_id"] = json!(515);
        index.enrich(&mut direct, "movie");
        assert_eq!(direct["monarr_status"], "not_requested");
        assert!(direct.get("catalog_item_id").is_none());
    }

    #[test]
    fn discover_feed_keys_by_provider_and_kind_and_redacts_requests() {
        let snapshot = json!({"items":[
            {"kind":"movie","tmdb_id":7,"visible":false},
            {"kind":"tv","tmdb_id":8,"tvdb_id":100},
            {"kind":"tv","tvdb_id":101},
            {"kind":"tv","tvmaze_id":7,"monarr_status":"pending","queued_hd":true},
        ]});
        let index = Index::new(&snapshot);
        let mut maze = json!({"kind":"tv","tvmaze_id":7});
        index.enrich(&mut maze, "tv");
        assert_eq!(maze["monarr_status"], "pending");
        assert_eq!(maze["queued_hd"], true);
        assert!(maze["tmdb_id"].is_null());
        let mut local = json!({"movies":[{"external_id":"tmdb://7"},{"id":7,"title":"Different local record"}],
            "new_tv":[{"tvdbId":101},{"tmdb_id":9,"tvdb_id":100}],
            "returning_tv":[{"external_ids":{"tvdb_id":100}}]});
        index.filter(&mut local, "movie", Source::Local, None);
        assert_eq!(local["movies"].as_array().unwrap().len(), 1);
        assert_eq!(local["movies"][0]["title"], "Different local record");
        assert_eq!(local["new_tv"].as_array().unwrap().len(), 1);
        assert_eq!(local["new_tv"][0]["tmdb_id"], 9);
        assert_eq!(local["returning_tv"], json!([]));
        let mut seerr = json!({"results":[{"mediaType":"movie","id":7},
            {"mediaType":"tv","id":7,"request_id":"private","mediaInfo":{"requests":[1]}}]});
        index.filter(&mut seerr, "movie", Source::Seerr, None);
        assert_eq!(seerr["results"].as_array().unwrap().len(), 1);
        assert_eq!(seerr["results"][0]["mediaType"], "tv");
        assert_eq!(seerr["results"][0]["mediaInfo"]["requests"], json!([]));
        assert!(seerr["results"][0].get("request_id").is_none());
    }

    #[test]
    fn discover_feed_filters_before_local_paging_and_preserves_import_list_shape() {
        let snapshot =
            json!({"items":[{"kind":"movie", "tmdb_id":1},{"kind":"movie","tmdb_id":2}]});
        let index = Index::new(&snapshot);
        let rows: Vec<_> = (1..=23).map(|n| json!({"tmdbId":n})).collect();
        let mut page = json!({"items":rows,"count":23,"total":23});
        let query = DiscoverQuery {
            page: Some(2),
            ..Default::default()
        };
        index.filter(&mut page, "movie", Source::Local, Some(&query));
        assert_eq!(page["count"], 1);
        assert_eq!(page["total"], 21);
        assert_eq!(page["items"][0]["tmdb_id"], 23);

        let mut raw = json!([{"tmdbId":1},{"tmdbId":9,"inLibrary":false}]);
        index.filter(&mut raw, "movie", Source::Raw, None);
        assert_eq!(raw, json!([{"tmdbId":9,"inLibrary":false}]));
    }
}
