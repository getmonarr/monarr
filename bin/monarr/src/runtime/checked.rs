//! A display flag is always derived from local proof. Never import verification
//! from a client tag, a media server label or an API request.
#[cfg(any(
    feature = "plex",
    feature = "media-library",
    feature = "media-subtitles",
    feature = "media-feeds"
))]
use super::*;

#[cfg(all(feature = "bt-external", feature = "media-library"))]
mod library_links;
#[cfg(feature = "plex")]
mod plex;
#[cfg(all(feature = "bt-external", feature = "media-library"))]
mod qbit;
#[cfg(all(feature = "bt-external", feature = "media-library"))]
pub(super) use library_links::{annotate_rows, link_episode_torrents};

#[cfg(any(
    feature = "media-library",
    feature = "media-subtitles",
    feature = "media-feeds",
    feature = "plex"
))]
pub(super) async fn annotate_files(
    db: &Database,
    result: &mut Value,
    field: &str,
    owner: Option<&str>,
) -> Result<()> {
    let Some(rows) = result.get_mut(field).and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let ids = rows
        .iter()
        .filter_map(|r| r["media_file_id"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let badges = db.monarr_verified_files(&ids).await?;
    for row in rows {
        let Some(id) = row["media_file_id"].as_str() else {
            continue;
        };
        let path = row["path"].as_str().or_else(|| row["file_path"].as_str());
        let current = badges.get(id).is_some_and(|f| {
            path.is_some_and(|p| f.path == std::path::Path::new(p))
                && owner.is_none_or(|c| c == f.catalog_item_id)
                && row["catalog_item_id"]
                    .as_str()
                    .is_none_or(|c| c == f.catalog_item_id)
                && row["dev"].as_u64().is_none_or(|v| v == f.dev)
                && row["ino"].as_u64().is_none_or(|v| v == f.ino)
                && row["size_bytes"].as_u64().is_none_or(|v| v == f.size_bytes)
        });
        row["monarr_verified"] = json!(current);
    }
    Ok(())
}

#[cfg(feature = "plex")]
pub(super) async fn annotate_drift(db: &Database, result: &mut Value) -> Result<()> {
    // Only exact paths and owners. A show, directory or unmatched title is
    // never sufficient evidence for one of its episodes.
    let fields = ["unmatched_in_plex", "plex_only", "stale_in_plex"];
    let owners = fields
        .iter()
        .filter_map(|f| result[*f].as_array())
        .flatten()
        .filter_map(|r| r["catalog_item_id"].as_str().map(str::to_owned))
        .collect::<std::collections::HashSet<_>>();
    if owners.is_empty() {
        return Ok(());
    }
    let files = db
        .list_media_files_for_items(&owners.into_iter().collect::<Vec<_>>())
        .await?;
    let mut paths = std::collections::HashMap::new();
    for f in &files {
        if let Some(path) = f.path.to_str() {
            paths
                .entry((f.catalog_item_id.as_str(), path))
                .and_modify(|x| *x = None)
                .or_insert(Some(f));
        }
    }
    for field in fields {
        if let Some(rows) = result.get_mut(field).and_then(Value::as_array_mut) {
            for row in rows {
                if let (Some(id), Some(path)) =
                    (row["catalog_item_id"].as_str(), row["file_path"].as_str())
                {
                    if let Some(Some(file)) = paths.get(&(id, path)) {
                        row["media_file_id"] = json!(file.id);
                    }
                }
            }
        }
        annotate_files(db, result, field, None).await?;
    }
    Ok(())
}

#[cfg(all(feature = "bt-external", feature = "media-library"))]
pub(super) async fn annotate_transfer(rt: &MonarrRuntime, result: &mut Value) -> Result<()> {
    let Some(info) = result.get_mut("info").filter(|v| v.is_object()) else {
        return Ok(());
    };
    qbit::annotate(rt, info).await?;
    let flags = info["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row["index"].as_u64()?, row["monarr_verified"].as_bool()?)))
        .collect::<std::collections::HashMap<_, _>>();
    if let Some(rows) = result
        .get_mut("provenance")
        .and_then(|v| v.get_mut("files"))
        .and_then(Value::as_array_mut)
    {
        for row in rows {
            if let Some(v) = row["file_index"].as_u64().and_then(|key| flags.get(&key)) {
                row["monarr_verified"] = json!(v);
            }
        }
    }
    Ok(())
}

#[cfg(any(
    feature = "plex",
    all(feature = "bt-external", feature = "media-library")
))]
mod labels;
