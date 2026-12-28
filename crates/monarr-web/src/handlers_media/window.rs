//! Opt-in, read-only Library windows. The lightweight list retains the fields
//! needed for local filters. The cursor identifies the order those positions
//! refer to, never the authority to read a title.
use super::*;
use crate::CatalogWindow;
use std::collections::{hash_map::DefaultHasher, BTreeSet};
use std::hash::{Hash, Hasher};

const PAGE: usize = 60;

pub(super) fn stale() -> Response {
    json_err(
        StatusCode::CONFLICT,
        "The library changed. Refresh to review the current titles.",
    )
}

pub(super) async fn verify(st: &WebAppState, expected: &str) -> std::result::Result<(), Response> {
    match st.control.catalog_revision().await {
        Ok(Some(revision)) if revision == expected => Ok(()),
        Ok(_) => Err(stale()),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

// Keep the same YouTube path heuristic as components/media_kind.rs without
// sending the private folder names in the search index.
fn youtube_path(path: &str) -> bool {
    path.split(['/', '\\'])
        .any(|seg| seg.eq_ignore_ascii_case("youtube") || seg.eq_ignore_ascii_case("yt"))
}

fn index_value(
    item: &CatalogItem,
    catalog: &CatalogWindow,
    now: chrono::DateTime<chrono::Utc>,
) -> Value {
    let mut val = json!({
        "id": item.id, "kind": item.kind, "title": item.title,
        "monitored": item.monitored, "status": item.status,
        "created_at": item.created_at,
    });
    if let Some(year) = item.year {
        val["year"] = json!(year);
    }
    if !item.quality_profile.is_empty() {
        val["quality_profile"] = json!(item.quality_profile);
    }
    if let Some(bucket) = catalog.buckets.get(&item.id) {
        val["bucket_id"] = json!(bucket);
    }
    if classify_movie_availability(item, now).0 == "on_disk" {
        val["availability_state"] = json!("on_disk");
    }
    let meta = &item.metadata_json;
    if youtube_path(&item.root_path.to_string_lossy())
        || meta["root_folder_path"].as_str().is_some_and(youtube_path)
    {
        val["is_youtube"] = json!(true);
    }
    for key in [
        "series_status",
        "seriesStatus",
        "network",
        "feed_type",
        "is_youtube",
        "percent_of_episodes",
        "completion_pct",
        "percent_complete",
        "episode_count",
        "episode_file_count",
        "has_file",
        "size_on_disk",
    ] {
        if let Some(field) = meta
            .get(key)
            .filter(|v| v.is_string() || v.is_boolean() || v.is_number())
        {
            val["metadata_json"][key] = field.clone();
        }
    }
    catalog.tags.apply(item, &mut val);
    sanitize_unsigned_artwork_urls(&mut val);
    val
}

fn select_positions(s: &str, total: usize) -> Option<Vec<usize>> {
    let mut seen = BTreeSet::new();
    let mut positions = Vec::new();
    for field in s.split(',') {
        let n = field.parse::<usize>().ok()?;
        if n >= total || positions.len() >= PAGE || !seen.insert(n) {
            return None;
        }
        positions.push(n);
    }
    Some(positions)
}

pub(super) async fn read(
    st: &WebAppState,
    cache: &WebReadCache,
    p: &LibraryParams,
    revision: String,
    matches_row: impl Fn(&CatalogItem, Option<&String>) -> bool,
) -> Response {
    if p.offset.is_some()
        || p.summary
        || (p.index && (p.cursor.is_some() || p.positions.is_some() || p.limit.is_some()))
        || (p.positions.is_some() && (p.limit.is_some() || p.cursor.is_none()))
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Use the index or its cursor to request a page.",
        );
    }
    let catalog = match cache.catalog_window(st).await {
        Ok(c) => c,
        Err(e) => return monarr_err_response(&e),
    };
    // Hash the ordered matches too. Time-dependent filters can change their
    // membership without a database write. Reapply permissions on every read.
    let mut hash = DefaultHasher::new();
    (&p.kind, &p.q, &p.availability, &p.status, &p.bucket_id).hash(&mut hash);
    let mut rows = Vec::with_capacity(catalog.order.len());
    for &pos in &catalog.order {
        let item = &catalog.items[pos];
        if matches_row(item, catalog.buckets.get(&item.id)) {
            item.id.hash(&mut hash);
            rows.push(item);
        }
    }
    let total = rows.len();
    let scope = format!("{revision}.{:x}", hash.finish());
    let now = chrono::Utc::now();
    let mut result = json!({"revision":revision, "total":total});
    if p.index {
        result["index"] = Value::Bool(true);
        result["cursor"] = Value::String(format!("{scope}.0"));
        result["tv_tags"] = catalog.tags.tv_tags.clone();
        result["movie_tags"] = catalog.tags.movie_tags.clone();
        result["items"] = Value::Array(
            rows.into_iter()
                .map(|it| index_value(it, &catalog, now))
                .collect(),
        );
    } else {
        let start = match p.cursor.as_deref() {
            Some("first") if p.positions.is_none() => 0,
            Some(cursor) => {
                let Some((key, start)) = cursor.rsplit_once('.') else {
                    return stale();
                };
                let Ok(start) = start.parse::<usize>() else {
                    return stale();
                };
                if key != scope || start > total {
                    return stale();
                }
                start
            }
            None => return stale(),
        };
        let page: Vec<_> = if let Some(positions) = &p.positions {
            let Some(indices) = select_positions(positions, total).filter(|_| start == 0) else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "Choose up to 60 different titles from the current list.",
                );
            };
            indices.into_iter().map(|i| rows[i]).collect()
        } else {
            let end = total.min(start.saturating_add(p.limit.unwrap_or(PAGE).clamp(1, PAGE)));
            result["next_cursor"] = json!((end < total).then(|| format!("{scope}.{end}")));
            rows[start..end].to_vec()
        };
        let ids = page.iter().map(|item| item.id.clone()).collect();
        let (artwork, quality) = tokio::join!(
            st.control.library_window_artwork(&page),
            st.control.library_window_quality(ids)
        );
        let artwork = artwork.unwrap_or_default();
        result["quality"] = quality.unwrap_or_default();
        result["items"] = Value::Array(
            page.into_iter()
                .map(|item| {
                    let mut val = enrich_library_item_value(item, now);
                    catalog.tags.apply(item, &mut val);
                    apply_plex_enrichment_to_value(&mut val, &item.id, &artwork);
                    val["bucket_id"] = json!(catalog.buckets.get(&item.id));
                    val
                })
                .collect(),
        );
    }
    if let Err(resp) = verify(st, &revision).await {
        return resp;
    }
    Json(result).into_response()
}
