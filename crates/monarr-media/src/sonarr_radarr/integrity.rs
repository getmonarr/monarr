//! Scoped TV/movie replacement discovery for integrity-flagged media files.
use super::{InteractiveSearchRequest, MediaManager};
use crate::is_restricted_catalog_path;
use monarr_core::{CatalogNodeKind, MediaKind, MonarrError, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

struct ReplacementSearchTarget {
    catalog_item_id: String,
    kind: MediaKind,
    node_id: Option<String>,
}

fn has_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    clean
}

fn resolve_path_for_containment(path: &Path) -> PathBuf {
    let clean = normalize_lexical_path(path);
    let mut existing = clean.clone();
    let mut suffix: Vec<OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|s| s.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !existing.pop() {
            break;
        }
    }
    if existing.exists() {
        if let Ok(mut canon) = std::fs::canonicalize(&existing) {
            for seg in suffix.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
    }
    clean
}

fn file_contained_without_symlink_alias_sync(item_root: &Path, file_path: &Path) -> bool {
    if item_root.as_os_str().is_empty()
        || file_path.as_os_str().is_empty()
        || has_parent_dir_component(item_root)
        || has_parent_dir_component(file_path)
        || is_restricted_catalog_path(item_root)
        || is_restricted_catalog_path(file_path)
    {
        return false;
    }

    let norm_root = normalize_lexical_path(item_root);
    let norm_file = normalize_lexical_path(file_path);
    let Ok(rel) = norm_file.strip_prefix(&norm_root) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }

    // Reject symlink aliases anywhere below the item root so a linked path cannot
    // alias another file or escape containment, even if dangling.
    let mut cur = norm_root.clone();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return false,
        }
    }

    let resolved_root = resolve_path_for_containment(&norm_root);
    let resolved_file = resolve_path_for_containment(&norm_file);
    resolved_file.starts_with(&resolved_root) && resolved_file != resolved_root
}

async fn file_contained_without_symlink_alias(item_root: &Path, file_path: &Path) -> Result<bool> {
    let root = item_root.to_path_buf();
    let file = file_path.to_path_buf();
    tokio::task::spawn_blocking(move || file_contained_without_symlink_alias_sync(&root, &file))
        .await
        .map_err(|e| MonarrError::Internal(format!("integrity path validation task failed: {e}")))
}

impl MediaManager {
    async fn resolve_replacement_search_target(
        &self,
        file_id: &str,
    ) -> Result<Option<ReplacementSearchTarget>> {
        if file_id.trim().is_empty() {
            return Ok(None);
        }
        let Some(file) = self.db.get_media_file(file_id).await? else {
            return Ok(None);
        };
        // `get_media_file` returns both active (0) and superseded (1) rows;
        // verify the file is still active for its catalog item.
        let active_files = self
            .db
            .list_media_files(Some(file.catalog_item_id.clone()))
            .await?;
        if !active_files.iter().any(|active| active.id == file.id) {
            return Ok(None);
        }

        let details = self.db.get_media_file_details(&file.id).await?;
        let Some(item) = self.db.get_catalog_item(&file.catalog_item_id).await? else {
            return Ok(None);
        };
        if !item.monitored {
            return Ok(None);
        }

        let node_id = match item.kind {
            MediaKind::Tv if cfg!(feature = "tv") => {
                let Some(details) = details else {
                    return Ok(None);
                };
                if details.node_ids.len() != 1 {
                    return Ok(None);
                }
                let episode_id = details.node_ids[0].clone();
                let nodes = self.db.list_catalog_nodes(&item.id).await?;
                let Some(ep) = nodes.iter().find(|n| n.id == episode_id) else {
                    return Ok(None);
                };
                if ep.node_kind != CatalogNodeKind::Episode || !ep.monitored {
                    return Ok(None);
                }
                if ep
                    .parent_node_id
                    .as_ref()
                    .is_some_and(|pid| nodes.iter().any(|p| p.id == *pid && !p.monitored))
                {
                    return Ok(None);
                }
                Some(episode_id)
            }
            MediaKind::Movie if cfg!(feature = "movies") => None,
            _ => return Ok(None),
        };

        if !self.failed_search_root_available(&item).await {
            return Ok(None);
        }
        if !file_contained_without_symlink_alias(&item.root_path, &file.path).await? {
            return Ok(None);
        }

        Ok(Some(ReplacementSearchTarget {
            catalog_item_id: item.id,
            kind: item.kind,
            node_id,
        }))
    }

    /// Resolve whether `file_id` is eligible for scoped TV or movie integrity replacement search.
    pub async fn replacement_search_kind(&self, file_id: &str) -> Result<Option<MediaKind>> {
        Ok(self
            .resolve_replacement_search_target(file_id)
            .await?
            .map(|target| target.kind))
    }

    /// Re-verify `file_id` against `expected_catalog_item_id` and run one scoped
    /// `interactive_search` lookup without grabbing, downloading, or writing files.
    pub async fn search_integrity_replacement(
        &self,
        file_id: &str,
        expected_catalog_item_id: &str,
    ) -> Result<bool> {
        if expected_catalog_item_id.trim().is_empty() {
            return Ok(false);
        }
        let Some(target) = self.resolve_replacement_search_target(file_id).await? else {
            return Ok(false);
        };
        if target.catalog_item_id != expected_catalog_item_id {
            return Ok(false);
        }
        if target.kind == MediaKind::Tv && target.node_id.is_none() {
            return Ok(false);
        }
        let req = InteractiveSearchRequest {
            node_id: target.node_id,
            user_invoked: Some(false),
            include_youtube: Some(false),
            ..Default::default()
        };
        let _report = self
            .interactive_search(&target.catalog_item_id, req)
            .await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::RawQuery, routing::get, Router};
    use chrono::Utc;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::{
        CatalogItem, CatalogNode, CatalogNodeKind, EventBus, ImportMode, MediaKind, NodeStatus,
    };
    use monarr_db::{Database, MediaFileDetailsRow, MediaFileEntry};
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    fn make_item(
        id: &str,
        kind: MediaKind,
        title: &str,
        monitored: bool,
        root_path: PathBuf,
    ) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind,
            title: title.to_string(),
            year: Some(2024),
            external_id: None,
            monitored,
            quality_profile: "default".to_string(),
            root_path,
            status: "available".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_node(
        id: &str,
        item_id: &str,
        parent_node_id: Option<&str>,
        node_kind: CatalogNodeKind,
        monitored: bool,
        index_number: i32,
        secondary_index: Option<i32>,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: parent_node_id.map(str::to_string),
            node_kind,
            index_number: Some(index_number),
            secondary_index,
            title: format!("Node {id}"),
            monitored,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_file(id: &str, item_id: &str, path: PathBuf) -> MediaFileEntry {
        MediaFileEntry {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            path,
            size_bytes: 1_024,
            dev: 1,
            ino: 1,
            quality_label: "WEBDL-1080p".to_string(),
            score: 0,
            source_info_hash: None,
            imported_at: Utc::now(),
        }
    }

    fn make_details(file_id: &str, node_ids: Vec<&str>) -> MediaFileDetailsRow {
        MediaFileDetailsRow {
            media_file_id: file_id.to_string(),
            node_ids: node_ids.into_iter().map(str::to_string).collect(),
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: None,
            updated_at: Utc::now(),
        }
    }

    async fn setup_test_manager(
        dir: &Path,
        create_roots: bool,
    ) -> (
        MediaManager,
        Database,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let seen_queries = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = provider_calls.clone();
        let queries_ref = seen_queries.clone();

        let app = Router::new().route(
            "/api",
            get(move |RawQuery(raw): RawQuery| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                queries_ref.lock().unwrap().push(raw.unwrap_or_default());
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Test.Show.S01E01.1080p.WEB-DL-GROUP</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("{base}/api"),
                kind: IndexerKind::Torznab,
                categories: Vec::new(),
                burst: 30,
                requests_per_minute: 120,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )
        .unwrap();

        let tv_root = dir.join("tv");
        let movie_root = dir.join("movies");
        let music_root = dir.join("music");
        let book_root = dir.join("books");
        if create_roots {
            std::fs::create_dir_all(&tv_root).unwrap();
            std::fs::create_dir_all(&movie_root).unwrap();
            std::fs::create_dir_all(&music_root).unwrap();
            std::fs::create_dir_all(&book_root).unwrap();
        }

        let cfg = MediaConfig {
            tv_root,
            movie_root,
            music_root,
            book_root,
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        (mgr, db, provider_calls, seen_queries, server)
    }

    #[tokio::test]
    async fn integrity_replacement_search_scopes_tv_to_exact_monitored_episode_and_movie_without_writes(
    ) {
        let dir = tempdir().unwrap();
        let (mgr, db, provider_calls, seen_queries, server) =
            setup_test_manager(dir.path(), true).await;

        let show_root = dir.path().join("tv/Test Show");
        let season_dir = show_root.join("Season 1");
        std::fs::create_dir_all(&season_dir).unwrap();
        let ep_path = season_dir.join("Test.Show.S01E01.mkv");
        std::fs::write(&ep_path, b"corrupt-tv-bytes").unwrap();

        let tv_item = make_item("tv-1", MediaKind::Tv, "Test Show", true, show_root.clone());
        db.upsert_catalog_item(&tv_item).await.unwrap();
        for node in [
            make_node(
                "season-1",
                "tv-1",
                None,
                CatalogNodeKind::Season,
                true,
                1,
                None,
            ),
            make_node(
                "ep-1",
                "tv-1",
                Some("season-1"),
                CatalogNodeKind::Episode,
                true,
                1,
                Some(1),
            ),
            make_node(
                "ep-2",
                "tv-1",
                Some("season-1"),
                CatalogNodeKind::Episode,
                true,
                1,
                Some(2),
            ),
        ] {
            db.upsert_catalog_node(&node).await.unwrap();
        }
        let tv_file = make_file("file-tv-1", "tv-1", ep_path.clone());
        db.insert_media_file(&tv_file).await.unwrap();
        db.upsert_media_file_details(&make_details("file-tv-1", vec!["ep-1"]))
            .await
            .unwrap();

        assert_eq!(
            mgr.replacement_search_kind(&tv_file.id).await.unwrap(),
            Some(MediaKind::Tv)
        );
        assert!(mgr
            .search_integrity_replacement(&tv_file.id, "tv-1")
            .await
            .unwrap());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        {
            let queries = seen_queries.lock().unwrap();
            assert_eq!(queries.len(), 1);
            assert!(
                queries[0].contains("season=1") && queries[0].contains("ep=1"),
                "expected episode-scoped TV query, got {:?}",
                queries[0]
            );
        }

        let movie_dir = dir.path().join("movies/Test Movie (2024)");
        std::fs::create_dir_all(&movie_dir).unwrap();
        let movie_path = movie_dir.join("Test.Movie.2024.mkv");
        std::fs::write(&movie_path, b"corrupt-movie-bytes").unwrap();
        let movie_item = make_item(
            "movie-1",
            MediaKind::Movie,
            "Test Movie",
            true,
            movie_dir.clone(),
        );
        db.upsert_catalog_item(&movie_item).await.unwrap();
        let movie_file = make_file("file-movie-1", "movie-1", movie_path);
        db.insert_media_file(&movie_file).await.unwrap();

        assert_eq!(
            mgr.replacement_search_kind(&movie_file.id).await.unwrap(),
            Some(MediaKind::Movie)
        );
        assert!(mgr
            .search_integrity_replacement(&movie_file.id, "movie-1")
            .await
            .unwrap());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
        assert!(db
            .list_transfer_bindings_for_item("tv-1")
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .list_transfer_bindings_for_item("movie-1")
            .await
            .unwrap()
            .is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn integrity_replacement_holds_removed_absent_unlinked_ambiguous_superseded_and_unsupported_before_fetch(
    ) {
        let dir = tempdir().unwrap();
        let (mgr, db, provider_calls, _seen_queries, server) =
            setup_test_manager(dir.path(), true).await;

        // 1. Absent / removed file id
        assert_eq!(
            mgr.replacement_search_kind("missing-file").await.unwrap(),
            None
        );
        assert!(!mgr
            .search_integrity_replacement("missing-file", "tv-1")
            .await
            .unwrap());

        // 2. Superseded file
        let show_root = dir.path().join("tv/Held Show");
        std::fs::create_dir_all(&show_root).unwrap();
        let tv_item = make_item(
            "tv-held",
            MediaKind::Tv,
            "Held Show",
            true,
            show_root.clone(),
        );
        db.upsert_catalog_item(&tv_item).await.unwrap();
        db.upsert_catalog_node(&make_node(
            "s1",
            "tv-held",
            None,
            CatalogNodeKind::Season,
            true,
            1,
            None,
        ))
        .await
        .unwrap();
        db.upsert_catalog_node(&make_node(
            "e1",
            "tv-held",
            Some("s1"),
            CatalogNodeKind::Episode,
            true,
            1,
            Some(1),
        ))
        .await
        .unwrap();
        db.upsert_catalog_node(&make_node(
            "e2",
            "tv-held",
            Some("s1"),
            CatalogNodeKind::Episode,
            true,
            1,
            Some(2),
        ))
        .await
        .unwrap();
        db.upsert_catalog_node(&make_node(
            "e3-unmon",
            "tv-held",
            Some("s1"),
            CatalogNodeKind::Episode,
            false,
            1,
            Some(3),
        ))
        .await
        .unwrap();

        let sup_path = show_root.join("S01E01.sup.mkv");
        std::fs::write(&sup_path, b"superseded").unwrap();
        let sup_file = make_file("file-sup", "tv-held", sup_path);
        db.insert_media_file(&sup_file).await.unwrap();
        db.upsert_media_file_details(&make_details("file-sup", vec!["e1"]))
            .await
            .unwrap();
        db.mark_media_file_superseded("file-sup").await.unwrap();
        assert_eq!(mgr.replacement_search_kind("file-sup").await.unwrap(), None);
        assert!(!mgr
            .search_integrity_replacement("file-sup", "tv-held")
            .await
            .unwrap());

        // 3. Unlinked TV file (no details) and ambiguous multi-episode TV file
        let unlinked_path = show_root.join("S01E01.unlinked.mkv");
        std::fs::write(&unlinked_path, b"unlinked").unwrap();
        db.insert_media_file(&make_file("file-unlinked", "tv-held", unlinked_path))
            .await
            .unwrap();
        assert_eq!(
            mgr.replacement_search_kind("file-unlinked").await.unwrap(),
            None
        );

        let multi_path = show_root.join("S01E01E02.mkv");
        std::fs::write(&multi_path, b"multi").unwrap();
        db.insert_media_file(&make_file("file-multi", "tv-held", multi_path))
            .await
            .unwrap();
        db.upsert_media_file_details(&make_details("file-multi", vec!["e1", "e2"]))
            .await
            .unwrap();
        assert_eq!(
            mgr.replacement_search_kind("file-multi").await.unwrap(),
            None
        );

        // 4. Unmonitored episode
        let unmon_path = show_root.join("S01E03.mkv");
        std::fs::write(&unmon_path, b"unmon").unwrap();
        db.insert_media_file(&make_file("file-unmon", "tv-held", unmon_path))
            .await
            .unwrap();
        db.upsert_media_file_details(&make_details("file-unmon", vec!["e3-unmon"]))
            .await
            .unwrap();
        assert_eq!(
            mgr.replacement_search_kind("file-unmon").await.unwrap(),
            None
        );

        // 5. Unsupported MediaKind (Music)
        let music_dir = dir.path().join("music/Artist");
        std::fs::create_dir_all(&music_dir).unwrap();
        let music_path = music_dir.join("01.flac");
        std::fs::write(&music_path, b"flac").unwrap();
        db.upsert_catalog_item(&make_item(
            "music-1",
            MediaKind::Music,
            "Artist",
            true,
            music_dir,
        ))
        .await
        .unwrap();
        db.insert_media_file(&make_file("file-music", "music-1", music_path))
            .await
            .unwrap();
        assert_eq!(
            mgr.replacement_search_kind("file-music").await.unwrap(),
            None
        );
        assert!(!mgr
            .search_integrity_replacement("file-music", "music-1")
            .await
            .unwrap());

        // 6. Symlink alias and expected_catalog_item_id mismatch
        #[cfg(unix)]
        {
            let outside_file = dir.path().join("outside.mkv");
            std::fs::write(&outside_file, b"outside").unwrap();
            let alias_path = show_root.join("S01E01.alias.mkv");
            std::os::unix::fs::symlink(&outside_file, &alias_path).unwrap();
            db.insert_media_file(&make_file("file-alias", "tv-held", alias_path))
                .await
                .unwrap();
            db.upsert_media_file_details(&make_details("file-alias", vec!["e1"]))
                .await
                .unwrap();
            assert_eq!(
                mgr.replacement_search_kind("file-alias").await.unwrap(),
                None
            );
        }

        let valid_path = show_root.join("S01E01.valid.mkv");
        std::fs::write(&valid_path, b"valid").unwrap();
        db.insert_media_file(&make_file("file-valid", "tv-held", valid_path))
            .await
            .unwrap();
        db.upsert_media_file_details(&make_details("file-valid", vec!["e1"]))
            .await
            .unwrap();
        assert!(!mgr
            .search_integrity_replacement("file-valid", "wrong-item-id")
            .await
            .unwrap());

        // 7. Offline / absent configured root holds before fetch
        let offline_dir = dir.path().join("movies/Offline Movie");
        std::fs::create_dir_all(&offline_dir).unwrap();
        let offline_path = offline_dir.join("Offline.Movie.2024.mkv");
        std::fs::write(&offline_path, b"offline").unwrap();
        db.upsert_catalog_item(&make_item(
            "movie-offline",
            MediaKind::Movie,
            "Offline Movie",
            true,
            offline_dir,
        ))
        .await
        .unwrap();
        db.insert_media_file(&make_file("file-offline", "movie-offline", offline_path))
            .await
            .unwrap();
        std::fs::remove_dir_all(dir.path().join("movies")).unwrap();
        assert_eq!(
            mgr.replacement_search_kind("file-offline").await.unwrap(),
            None
        );
        assert!(!mgr
            .search_integrity_replacement("file-offline", "movie-offline")
            .await
            .unwrap());

        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        server.abort();
    }
}
