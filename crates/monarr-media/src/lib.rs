use async_trait::async_trait;
use chrono::Utc;
use monarr_clients::TransferRouter;
use monarr_core::config::MediaConfig;
use monarr_core::{
    AddTransferRequest, CatalogItem, EventBus, ImportMode, MediaKind, Module, ModuleId,
    MonarrError, MonarrEvent, ReleaseCandidate, Result, SearchQuery, TransferBackend,
    TransferSource,
};
use monarr_db::{Database, MediaFileEntry};
use monarr_indexers::IndexerHub;
use monarr_scoring::{evaluate_release, QualityProfile, ScoreExplanation};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddCatalogRequest {
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub external_id: Option<String>,
    pub quality_profile: Option<String>,
    pub monitored: bool,
    pub root_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RankedCandidate {
    pub candidate: ReleaseCandidate,
    pub evaluation: ScoreExplanation,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaImportResult {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub dest_path: PathBuf,
    pub hardlinked: bool,
    pub quality_label: String,
    pub score: i32,
}

/// Polymorphic `*arr` catalog manager unifying TV, Movies, Music, Books, and Subtitles
/// over one shared DB, release scorer, indexer hub, transfer router, and atomic hardlink importer.
#[derive(Clone)]
pub struct MediaManager {
    cfg: MediaConfig,
    import_mode: ImportMode,
    db: Database,
    storage: StorageEngine,
    indexers: IndexerHub,
    transfers: TransferRouter,
    events: EventBus,
    http: reqwest::Client,
}

impl MediaManager {
    pub fn new(
        cfg: MediaConfig,
        import_mode: ImportMode,
        db: Database,
        storage: StorageEngine,
        indexers: IndexerHub,
        transfers: TransferRouter,
        events: EventBus,
    ) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("Monarr/0.1.0")
            .build()
            .unwrap_or_default();
        Self {
            cfg,
            import_mode,
            db,
            storage,
            indexers,
            transfers,
            events,
            http,
        }
    }

    pub fn default_root_for(&self, kind: MediaKind) -> PathBuf {
        match kind {
            MediaKind::Tv => self.cfg.tv_root.clone(),
            MediaKind::Movie => self.cfg.movie_root.clone(),
            MediaKind::Music => self.cfg.music_root.clone(),
            MediaKind::Book => self.cfg.book_root.clone(),
            MediaKind::Subtitle => self.cfg.tv_root.clone(),
        }
    }

    pub async fn add_item(&self, req: AddCatalogRequest) -> Result<CatalogItem> {
        let now = Utc::now();
        let default_profile = match req.kind {
            MediaKind::Music => "lossless-flac",
            _ => "default",
        };
        let item = CatalogItem {
            id: Uuid::new_v4().to_string(),
            kind: req.kind,
            title: req.title.trim().to_string(),
            year: req.year,
            external_id: req.external_id,
            monitored: req.monitored,
            quality_profile: req
                .quality_profile
                .unwrap_or_else(|| default_profile.to_string()),
            root_path: req
                .root_path
                .unwrap_or_else(|| self.default_root_for(req.kind)),
            status: "wanted".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_catalog_item(&item).await?;
        Ok(item)
    }

    pub async fn list_items(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        self.db.list_catalog_items(kind).await
    }

    pub async fn list_wanted(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        let items = self.db.list_catalog_items(kind).await?;
        Ok(items
            .into_iter()
            .filter(|i| i.monitored && i.status != "available")
            .collect())
    }

    pub async fn search_and_rank(&self, item_id: &str) -> Result<Vec<RankedCandidate>> {
        let items = self.db.list_catalog_items(None).await?;
        let item = items
            .into_iter()
            .find(|i| i.id == item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;

        let query = SearchQuery {
            text: Some(match item.year {
                Some(y) => format!("{} {y}", item.title),
                None => item.title.clone(),
            }),
            kind: Some(item.kind),
            imdb_id: item
                .external_id
                .as_ref()
                .filter(|id| id.starts_with("tt"))
                .cloned(),
            ..Default::default()
        };

        let report = self.indexers.search(&query).await;
        let profile = QualityProfile::preset(&item.quality_profile);
        let mut ranked: Vec<RankedCandidate> = report
            .results
            .into_iter()
            .map(|candidate| {
                let evaluation = evaluate_release(&candidate.title, &profile);
                RankedCandidate {
                    candidate,
                    evaluation,
                }
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.evaluation
                .accepted
                .cmp(&a.evaluation.accepted)
                .then_with(|| b.evaluation.total_score.cmp(&a.evaluation.total_score))
                .then_with(|| b.candidate.seeders.cmp(&a.candidate.seeders))
        });
        Ok(ranked)
    }

    pub async fn grab_candidate(
        &self,
        candidate: &ReleaseCandidate,
        category: Option<String>,
    ) -> Result<monarr_core::TransferInfo> {
        let source = if candidate.download_url.starts_with("magnet:") {
            TransferSource::Magnet(candidate.download_url.clone())
        } else {
            let bytes = self
                .http
                .get(&candidate.download_url)
                .send()
                .await
                .map_err(|e| MonarrError::Network(e.to_string()))?
                .bytes()
                .await
                .map_err(|e| MonarrError::Network(e.to_string()))?
                .to_vec();
            if candidate.protocol == "usenet" {
                TransferSource::NzbBytes(bytes)
            } else {
                TransferSource::TorrentBytes(bytes)
            }
        };

        let tracker_hint = reqwest::Url::parse(&candidate.download_url)
            .ok()
            .and_then(|u| u.host_str().map(ToOwned::to_owned));

        self.transfers
            .add_transfer(AddTransferRequest {
                source,
                save_path: None,
                category,
                tags: vec![candidate.indexer_id.clone()],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint,
            })
            .await
    }

    /// Compute canonical library destination path and atomically import (hardlink by default)
    /// into the catalog, recording inode and media_files entries.
    pub async fn import_file_for_item(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
    ) -> Result<MediaImportResult> {
        let items = self.db.list_catalog_items(None).await?;
        let mut item = items
            .into_iter()
            .find(|i| i.id == item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;

        let profile = QualityProfile::preset(&item.quality_profile);
        let eval = evaluate_release(release_title, &profile);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");

        let safe_title = sanitize_filename(&item.title);
        let dest_path = match item.kind {
            MediaKind::Movie => {
                let folder = match item.year {
                    Some(y) => format!("{safe_title} ({y})"),
                    None => safe_title.clone(),
                };
                item.root_path
                    .join(&folder)
                    .join(format!("{folder} [{}].{ext}", eval.parsed.quality_label))
            }
            MediaKind::Tv => {
                let season = eval.parsed.season.unwrap_or(1);
                let ep = eval.parsed.episode.unwrap_or(1);
                item.root_path
                    .join(&safe_title)
                    .join(format!("Season {season:02}"))
                    .join(format!(
                        "{safe_title} - S{season:02}E{ep:02} [{}].{ext}",
                        eval.parsed.quality_label
                    ))
            }
            MediaKind::Music => {
                let folder = match item.year {
                    Some(y) => format!("{safe_title} ({y})"),
                    None => safe_title.clone(),
                };
                let fname = source_path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("{safe_title}.{ext}"));
                item.root_path.join(folder).join(fname)
            }
            MediaKind::Book | MediaKind::Subtitle => {
                let fname = source_path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("{safe_title}.{ext}"));
                item.root_path.join(&safe_title).join(fname)
            }
        };

        let outcome = self
            .storage
            .import_file(
                source_path,
                &dest_path,
                self.import_mode,
                source_info_hash.clone(),
            )
            .await?;

        let mf_id = Uuid::new_v4().to_string();
        self.db
            .insert_media_file(&MediaFileEntry {
                id: mf_id.clone(),
                catalog_item_id: item.id.clone(),
                path: dest_path.clone(),
                size_bytes: outcome.identity.size_bytes,
                dev: outcome.identity.dev,
                ino: outcome.identity.ino,
                quality_label: eval.parsed.quality_label.clone(),
                score: eval.total_score,
                source_info_hash,
                imported_at: Utc::now(),
            })
            .await?;

        item.status = "available".to_string();
        item.updated_at = Utc::now();
        self.db.upsert_catalog_item(&item).await?;

        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: source_path.to_path_buf(),
            dest_path: dest_path.clone(),
            hardlinked: outcome.hardlinked,
            at: Utc::now(),
        });

        info!(
            item = %item.title,
            dest = %dest_path.display(),
            hardlinked = outcome.hardlinked,
            "imported media file"
        );

        Ok(MediaImportResult {
            media_file_id: mf_id,
            catalog_item_id: item.id,
            dest_path,
            hardlinked: outcome.hardlinked,
            quality_label: eval.parsed.quality_label,
            score: eval.total_score,
        })
    }

    /// Lookup TV metadata from TVMaze public API (no API key required).
    pub async fn lookup_tvmaze(&self, query: &str) -> Result<serde_json::Value> {
        let url = format!(
            "https://api.tvmaze.com/search/shows?q={}",
            urlencoding_simple(query)
        );
        self.http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(e.to_string()))?
            .json()
            .await
            .map_err(|e| MonarrError::Parse(e.to_string()))
    }
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn urlencoding_simple(s: &str) -> String {
    s.bytes()
        .flat_map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                vec![b as char]
            } else if b == b' ' {
                vec!['+']
            } else {
                format!("%{b:02X}").chars().collect()
            }
        })
        .collect()
}

// ---- Modular per-domain *arr Module Wrappers ----

macro_rules! define_media_module {
    ($struct_name:ident, $mod_id:expr, $kind:expr, $display:expr, $desc:expr) => {
        pub struct $struct_name {
            manager: Arc<MediaManager>,
        }
        impl $struct_name {
            pub fn new(manager: Arc<MediaManager>) -> Self {
                Self { manager }
            }
        }
        #[async_trait]
        impl Module for $struct_name {
            fn id(&self) -> ModuleId {
                $mod_id
            }
            fn display_name(&self) -> &'static str {
                $display
            }
            fn description(&self) -> &'static str {
                $desc
            }
            async fn run(&self, cancel: CancellationToken) -> Result<()> {
                let count = self
                    .manager
                    .list_items(Some($kind))
                    .await
                    .map(|v| v.len())
                    .unwrap_or(0);
                debug!(domain = ?$kind, items = count, "media domain module active");
                cancel.cancelled().await;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "tv")]
define_media_module!(
    TvMediaModule,
    ModuleId::MediaTv,
    MediaKind::Tv,
    "TV Manager (Sonarr)",
    "Series/season/episode tracking, release scoring, and atomic hardlink import"
);

#[cfg(feature = "movies")]
define_media_module!(
    MovieMediaModule,
    ModuleId::MediaMovies,
    MediaKind::Movie,
    "Movie Manager (Radarr)",
    "Movie tracking, custom-format quality scoring, and atomic hardlink import"
);

#[cfg(feature = "music")]
define_media_module!(
    MusicMediaModule,
    ModuleId::MediaMusic,
    MediaKind::Music,
    "Music Manager (Lidarr)",
    "Artist/album tracking with lossless FLAC/log/cue scoring"
);

#[cfg(feature = "books")]
define_media_module!(
    BookMediaModule,
    ModuleId::MediaBooks,
    MediaKind::Book,
    "Books & Audiobooks (Readarr)",
    "Author/book/audiobook catalog management"
);

#[cfg(feature = "subtitles")]
define_media_module!(
    SubtitleMediaModule,
    ModuleId::MediaSubtitles,
    MediaKind::Subtitle,
    "Subtitle Manager (Bazarr)",
    "Automated subtitle matching and language tracking for imported video files"
);

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;
    use tempfile::tempdir;

    #[tokio::test]
    async fn adds_catalog_item_and_imports_via_hardlink() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let media_cfg = MediaConfig {
            movie_root: dir.path().join("media/movies"),
            tv_root: dir.path().join("media/tv"),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            media_cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Blade Runner 2049".into(),
                year: Some(2017),
                external_id: Some("tt1856101".into()),
                quality_profile: Some("uhd-remux".into()),
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();

        let src = dir
            .path()
            .join("dl/Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX.mkv");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"movie payload").unwrap();

        let imported = mgr
            .import_file_for_item(
                &item.id,
                &src,
                "Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-GRP",
                Some("deadbeef".into()),
            )
            .await
            .unwrap();

        assert!(imported.hardlinked);
        assert!(imported.dest_path.exists());
        assert!(imported.score >= 2500);
        let files = db.list_media_files(Some(item.id)).await.unwrap();
        assert_eq!(files.len(), 1);
    }
}
