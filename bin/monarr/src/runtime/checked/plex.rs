//! Called only after the runtime's opt-in, scope and writer checks.
use monarr_core::Result;
use monarr_db::MediaFileEntry;
use monarr_plex::PlexEngine;
use serde_json::Value;

pub(super) async fn targets(plex: &PlexEngine, file: &MediaFileEntry) -> Result<Vec<String>> {
    plex.verified_label_targets(file).await
}

pub(super) async fn sync_for(
    plex: &PlexEngine,
    file: &MediaFileEntry,
    rating_key: &str,
    dry_run: bool,
) -> Result<Value> {
    plex.sync_verified_label(file, rating_key, dry_run).await
}
