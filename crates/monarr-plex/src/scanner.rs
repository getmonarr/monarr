use crate::client::{PlexClient, PlexSection};
use chrono::{DateTime, Utc};
use monarr_core::config::PlexPathMapping;
use monarr_core::{redact_embedded_urls, EventBus, MediaKind, MonarrError, MonarrEvent, Result};
use monarr_db::plex::PlexSectionRow;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathMappingPreview {
    pub monarr_path: String,
    pub mapped_plex_path: String,
    pub matched_section_key: Option<String>,
    pub matched_section_title: Option<String>,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexScanLogEntry {
    pub section_key: String,
    pub plex_path: Option<String>,
    pub batched_files: usize,
    pub dry_run: bool,
    pub status_code: Option<u16>,
    pub error: Option<String>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct PathMapper {
    mappings: Vec<PlexPathMapping>,
}

impl PathMapper {
    pub fn new(mut mappings: Vec<PlexPathMapping>) -> Self {
        // Longest monarr_prefix first for deterministic prefix matching.
        mappings.sort_by(|a, b| {
            b.monarr_prefix
                .trim_end_matches('/')
                .len()
                .cmp(&a.monarr_prefix.trim_end_matches('/').len())
        });
        Self { mappings }
    }

    pub fn map_to_plex(&self, monarr_path: &Path) -> String {
        let raw = monarr_path.to_string_lossy();
        for m in &self.mappings {
            let src = m.monarr_prefix.trim_end_matches('/');
            let dst = m.plex_prefix.trim_end_matches('/');
            if src.is_empty() || dst.is_empty() {
                continue;
            }
            if raw == src {
                return dst.to_string();
            }
            if let Some(rest) = raw.strip_prefix(src) {
                if rest.starts_with('/') || rest.starts_with('\\') {
                    return format!("{dst}{rest}");
                }
            }
        }
        raw.to_string()
    }

    pub fn map_to_monarr(&self, plex_path: &str) -> String {
        let mut best: Option<(usize, String)> = None;
        for m in &self.mappings {
            let src = m.monarr_prefix.trim_end_matches('/');
            let dst = m.plex_prefix.trim_end_matches('/');
            if src.is_empty() || dst.is_empty() {
                continue;
            }
            let mapped = if plex_path == dst {
                Some(src.to_string())
            } else if let Some(rest) = plex_path.strip_prefix(dst) {
                if rest.starts_with('/') || rest.starts_with('\\') {
                    Some(format!("{src}{rest}"))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(candidate) = mapped {
                let len = dst.len();
                if best.as_ref().is_none_or(|(best_len, _)| len > *best_len) {
                    best = Some((len, candidate));
                }
            }
        }
        best.map(|(_, s)| s)
            .unwrap_or_else(|| plex_path.to_string())
    }

    pub fn resolve_section<'a>(
        &self,
        plex_path: &str,
        sections: &'a [PlexSectionRow],
        fallback_section_ids: &[u32],
    ) -> Option<&'a PlexSectionRow> {
        let mut best: Option<(usize, &'a PlexSectionRow)> = None;
        for sec in sections {
            if !fallback_section_ids.is_empty()
                && !sec
                    .section_key
                    .parse::<u32>()
                    .is_ok_and(|k| fallback_section_ids.contains(&k))
            {
                continue;
            }
            for loc in &sec.locations {
                let loc_norm = loc.trim_end_matches('/');
                if loc_norm.is_empty() {
                    continue;
                }
                let matches = plex_path == loc_norm
                    || plex_path
                        .strip_prefix(loc_norm)
                        .is_some_and(|r| r.starts_with('/') || r.starts_with('\\'));
                if matches {
                    let len = loc_norm.len();
                    if best.is_none_or(|(b_len, _)| len > b_len) {
                        best = Some((len, sec));
                    }
                }
            }
        }
        best.map(|(_, s)| s)
    }

    pub fn preview_samples(
        &self,
        sample_paths: &[PathBuf],
        sections: &[PlexSection],
    ) -> Vec<PathMappingPreview> {
        let sec_rows: Vec<PlexSectionRow> = sections
            .iter()
            .map(|s| PlexSectionRow {
                section_key: s.key.clone(),
                title: s.title.clone(),
                section_type: s.section_type.clone(),
                uuid: s.uuid.clone(),
                locations: s.locations.clone(),
                item_count: 0,
                last_synced_at: Utc::now(),
            })
            .collect();
        sample_paths
            .iter()
            .take(5)
            .map(|p| {
                let mapped = self.map_to_plex(p);
                let matched = self.resolve_section(&mapped, &sec_rows, &[]);
                PathMappingPreview {
                    monarr_path: p.to_string_lossy().to_string(),
                    mapped_plex_path: mapped,
                    matched_section_key: matched.map(|s| s.section_key.clone()),
                    matched_section_title: matched.map(|s| s.title.clone()),
                    ok: matched.is_some(),
                }
            })
            .collect()
    }
}

const MAX_PENDING_DIRS_PER_SECTION: usize = 256;
const MAX_SCAN_RETRY_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone)]
struct PendingScan {
    section_key: String,
    plex_dir: Option<String>,
    batched_files: usize,
    last_enqueued: Instant,
    attempts: u8,
}

#[derive(Clone)]
pub struct ScanCoalescer {
    debounce: Arc<Mutex<Duration>>,
    pending: Arc<Mutex<BTreeMap<(String, String), PendingScan>>>,
    history: Arc<Mutex<VecDeque<PlexScanLogEntry>>>,
    bound_server_scope: Arc<Mutex<Option<String>>>,
}

fn normalized_origin(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw.trim()) {
        let scheme = parsed.scheme();
        let host = parsed.host_str().unwrap_or("");
        let path = parsed.path().trim_end_matches('/');
        return match parsed.port_or_known_default() {
            Some(port) => format!("{scheme}://{host}:{port}{path}"),
            None => format!("{scheme}://{host}{path}"),
        };
    }
    raw.trim().trim_end_matches('/').to_string()
}

async fn resolve_client_server_scope(client: &PlexClient) -> Result<String> {
    match client.identity().await {
        Ok(id) if !id.machine_identifier.trim().is_empty() => {
            Ok(format!("machine:{}", id.machine_identifier.trim()))
        }
        Ok(_) | Err(MonarrError::NotFound(_) | MonarrError::Parse(_)) => {
            Ok(format!("origin:{}", normalized_origin(client.base_url())))
        }
        Err(e) => Err(e),
    }
}

fn normalize_dir_key(plex_dir: Option<&str>) -> String {
    let Some(raw) = plex_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    if raw == "/" {
        return "/".to_string();
    }
    raw.trim_end_matches(['/', '\\']).to_string()
}

impl ScanCoalescer {
    pub fn new(debounce_secs: u64) -> Self {
        Self {
            debounce: Arc::new(Mutex::new(Duration::from_secs(debounce_secs.max(1)))),
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            history: Arc::new(Mutex::new(VecDeque::with_capacity(50))),
            bound_server_scope: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_debounce_secs(&self, debounce_secs: u64) {
        *self.debounce.lock().unwrap_or_else(|e| e.into_inner()) =
            Duration::from_secs(debounce_secs.max(1));
    }

    pub fn debounce(&self) -> Duration {
        *self.debounce.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn bind_server_scope(&self, server_scope: Option<String>) {
        let cleaned = server_scope
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        *self
            .bound_server_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = cleaned;
    }

    pub fn bound_server_scope(&self) -> Option<String> {
        self.bound_server_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn verify_server_scope(&self, client: &PlexClient) -> Result<()> {
        let Some(expected) = self.bound_server_scope() else {
            return Ok(());
        };
        let actual = resolve_client_server_scope(client).await?;
        if actual != expected {
            return Err(MonarrError::Policy(format!(
                "refusing Plex scan against '{actual}': coalescer is bound to '{expected}'"
            )));
        }
        Ok(())
    }

    pub fn enqueue(&self, section_key: String, plex_dir: Option<String>) {
        let dir_key = normalize_dir_key(plex_dir.as_deref());
        let normalized_dir = if dir_key.is_empty() {
            None
        } else {
            Some(dir_key.clone())
        };
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let section_root_key = (section_key.clone(), String::new());
        if let Some(root_entry) = guard.get_mut(&section_root_key) {
            root_entry.batched_files = root_entry.batched_files.saturating_add(1);
            root_entry.last_enqueued = Instant::now();
            return;
        }
        let target_key = (section_key.clone(), dir_key);
        if !guard.contains_key(&target_key) {
            let section_entries = guard.keys().filter(|(sk, _)| sk == &section_key).count();
            if section_entries >= MAX_PENDING_DIRS_PER_SECTION {
                let stale_keys: Vec<(String, String)> = guard
                    .keys()
                    .filter(|(sk, _)| sk == &section_key)
                    .cloned()
                    .collect();
                let mut total_files = 1usize;
                for k in stale_keys {
                    if let Some(old) = guard.remove(&k) {
                        total_files = total_files.saturating_add(old.batched_files);
                    }
                }
                guard.insert(
                    section_root_key,
                    PendingScan {
                        section_key,
                        plex_dir: None,
                        batched_files: total_files,
                        last_enqueued: Instant::now(),
                        attempts: 0,
                    },
                );
                return;
            }
        }
        let entry = guard.entry(target_key).or_insert_with(|| PendingScan {
            section_key,
            plex_dir: normalized_dir,
            batched_files: 0,
            last_enqueued: Instant::now(),
            attempts: 0,
        });
        entry.batched_files = entry.batched_files.saturating_add(1);
        entry.last_enqueued = Instant::now();
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn recent_logs(&self) -> Vec<PlexScanLogEntry> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn record_log(&self, entry: PlexScanLogEntry) {
        let mut hist = self.history.lock().unwrap_or_else(|e| e.into_inner());
        while hist.len() >= 50 {
            hist.pop_back();
        }
        hist.push_front(entry);
    }

    pub async fn flush_ready(
        &self,
        client: &PlexClient,
        events: &EventBus,
        dry_run: bool,
        force_all: bool,
    ) -> Result<usize> {
        let now = Instant::now();
        let debounce = self.debounce();
        let has_ready = {
            let guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .any(|p| force_all || now.duration_since(p.last_enqueued) >= debounce)
        };
        if !has_ready {
            return Ok(0);
        }
        if !dry_run {
            self.verify_server_scope(client).await?;
        }

        let ready: Vec<PendingScan> = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let ready_keys: Vec<(String, String)> = guard
                .iter()
                .filter(|(_, p)| force_all || now.duration_since(p.last_enqueued) >= debounce)
                .map(|(k, _)| k.clone())
                .collect();
            let mut out = Vec::with_capacity(ready_keys.len());
            for k in ready_keys {
                if let Some(item) = guard.remove(&k) {
                    out.push(item);
                }
            }
            out
        };

        let mut executed = 0usize;
        for mut scan in ready {
            let res = if dry_run {
                Ok(200)
            } else {
                client
                    .refresh_section_path(&scan.section_key, scan.plex_dir.as_deref())
                    .await
            };
            match res {
                Ok(code) => {
                    executed += 1;
                    let at = Utc::now();
                    self.record_log(PlexScanLogEntry {
                        section_key: scan.section_key.clone(),
                        plex_path: scan.plex_dir.clone(),
                        batched_files: scan.batched_files,
                        dry_run,
                        status_code: Some(code),
                        error: None,
                        at,
                    });
                    events.publish(MonarrEvent::PlexScanTriggered {
                        section_key: scan.section_key,
                        path: scan.plex_dir,
                        batched_files: scan.batched_files,
                        dry_run,
                        at,
                    });
                }
                Err(e) => {
                    let is_transient = matches!(e, MonarrError::Network(_));
                    self.record_log(PlexScanLogEntry {
                        section_key: scan.section_key.clone(),
                        plex_path: scan.plex_dir.clone(),
                        batched_files: scan.batched_files,
                        dry_run,
                        status_code: None,
                        error: Some(redact_embedded_urls(&e.to_string())),
                        at: Utc::now(),
                    });
                    if is_transient && scan.attempts < MAX_SCAN_RETRY_ATTEMPTS {
                        scan.attempts = scan.attempts.saturating_add(1);
                        scan.last_enqueued = Instant::now();
                        let dir_key = normalize_dir_key(scan.plex_dir.as_deref());
                        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                        let key = (scan.section_key.clone(), dir_key);
                        match guard.get_mut(&key) {
                            Some(existing) => {
                                existing.batched_files =
                                    existing.batched_files.saturating_add(scan.batched_files);
                            }
                            None => {
                                guard.insert(key, scan);
                            }
                        }
                    }
                }
            }
        }
        Ok(executed)
    }

    pub async fn scan_now(
        &self,
        client: &PlexClient,
        events: &EventBus,
        section_key: String,
        plex_path: Option<String>,
        dry_run: bool,
    ) -> Result<PlexScanLogEntry> {
        if !dry_run {
            self.verify_server_scope(client).await?;
        }
        let res = if dry_run {
            Ok(200)
        } else {
            client
                .refresh_section_path(&section_key, plex_path.as_deref())
                .await
        };
        let (status_code, error) = match res {
            Ok(code) => (Some(code), None),
            Err(e) => return Err(e),
        };
        let entry = PlexScanLogEntry {
            section_key: section_key.clone(),
            plex_path: plex_path.clone(),
            batched_files: 1,
            dry_run,
            status_code,
            error,
            at: Utc::now(),
        };
        if dry_run {
            return Ok(entry);
        }
        self.record_log(entry.clone());
        events.publish(MonarrEvent::PlexScanTriggered {
            section_key,
            path: plex_path,
            batched_files: 1,
            dry_run,
            at: entry.at,
        });
        Ok(entry)
    }
}

/// Resolve target Plex section keys for an imported Monarr file path.
/// Falls back cleanly to configured section IDs (and `/kids/` routing if multiple TV sections).
pub fn resolve_sections_for_import(
    mapper: &PathMapper,
    dest_path: &Path,
    sections: &[PlexSectionRow],
    configured_sections: &[u32],
    is_movie: bool,
) -> Vec<(String, Option<String>)> {
    let kind = if is_movie {
        MediaKind::Movie
    } else {
        MediaKind::Tv
    };
    resolve_sections_for_import_kind(mapper, dest_path, sections, configured_sections, kind)
}

/// Resolve target Plex section keys for an imported Monarr file path using full `MediaKind`.
/// Maps `MediaKind::ChannelFeed` (YouTube/podcast video feeds) cleanly into matching Plex TV/show sections.
pub fn resolve_sections_for_import_kind(
    mapper: &PathMapper,
    dest_path: &Path,
    sections: &[PlexSectionRow],
    configured_sections: &[u32],
    kind: MediaKind,
) -> Vec<(String, Option<String>)> {
    let dir_path = dest_path.parent().unwrap_or(dest_path);
    let mapped_dir = mapper.map_to_plex(dir_path);

    if let Some(sec) = mapper.resolve_section(&mapped_dir, sections, configured_sections) {
        return vec![(sec.section_key.clone(), Some(mapped_dir))];
    }

    // Fallback when sections haven't synced or locations don't match: pick matching section types.
    let target_type = match kind {
        MediaKind::Movie | MediaKind::Adult => "movie",
        MediaKind::Music => "artist",
        MediaKind::Tv | MediaKind::ChannelFeed => "show",
        MediaKind::Book
        | MediaKind::Audiobook
        | MediaKind::Comic
        | MediaKind::Manga
        | MediaKind::Subtitle
        | MediaKind::LiveChannel => return Vec::new(),
    };
    let typed: Vec<&PlexSectionRow> = sections
        .iter()
        .filter(|s| s.section_type.eq_ignore_ascii_case(target_type))
        .filter(|s| {
            configured_sections.is_empty()
                || s.section_key
                    .parse::<u32>()
                    .is_ok_and(|k| configured_sections.contains(&k))
        })
        .collect();
    if !typed.is_empty() {
        if kind == MediaKind::ChannelFeed && typed.len() > 1 {
            let feed_preferred: Vec<&PlexSectionRow> = typed
                .iter()
                .copied()
                .filter(|s| {
                    let t = s.title.to_ascii_lowercase();
                    t.contains("youtube")
                        || t.contains("feed")
                        || s.locations.iter().any(|l| {
                            let ll = l.to_ascii_lowercase();
                            ll.contains("youtube") || ll.contains("feeds")
                        })
                })
                .collect();
            if !feed_preferred.is_empty() {
                return feed_preferred
                    .into_iter()
                    .map(|s| (s.section_key.clone(), Some(mapped_dir.clone())))
                    .collect();
            }
        }
        return typed
            .into_iter()
            .map(|s| (s.section_key.clone(), Some(mapped_dir.clone())))
            .collect();
    }

    if !configured_sections.is_empty() {
        return configured_sections
            .iter()
            .map(|id| (id.to_string(), Some(mapped_dir.clone())))
            .collect();
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_section(key: &str, title: &str, section_type: &str, locs: &[&str]) -> PlexSectionRow {
        PlexSectionRow {
            section_key: key.to_string(),
            title: title.to_string(),
            section_type: section_type.to_string(),
            uuid: Some(format!("uuid-{key}")),
            locations: locs.iter().map(|s| (*s).to_string()).collect(),
            item_count: 0,
            last_synced_at: Utc::now(),
        }
    }

    #[test]
    fn resolves_channel_feed_imports_into_matching_show_sections() {
        let mapper = PathMapper::new(vec![PlexPathMapping {
            monarr_prefix: "/data/tv".into(),
            plex_prefix: "/media/tv".into(),
        }]);
        let sections = vec![
            sample_section("1", "Movies", "movie", &["/media/movies"]),
            sample_section("2", "TV Shows", "show", &["/media/tv"]),
            sample_section("3", "YouTube Feeds", "show", &["/media/tv/feeds"]),
        ];

        // Exact longest-prefix path match selects section 3 ("YouTube Feeds").
        let exact = resolve_sections_for_import_kind(
            &mapper,
            Path::new("/data/tv/feeds/Veritasium/Season 2026/Ep01.mkv"),
            &sections,
            &[],
            MediaKind::ChannelFeed,
        );
        assert_eq!(
            exact,
            vec![(
                "3".to_string(),
                Some("/media/tv/feeds/Veritasium/Season 2026".to_string())
            )]
        );

        // Fallback when path doesn't match location prefixes still prefers YouTube/Feeds show section.
        let fallback = resolve_sections_for_import_kind(
            &mapper,
            Path::new("/unmapped/channel/Ep02.mkv"),
            &sections,
            &[],
            MediaKind::ChannelFeed,
        );
        assert_eq!(
            fallback,
            vec![("3".to_string(), Some("/unmapped/channel".to_string()))]
        );
    }

    #[test]
    fn map_to_monarr_picks_longest_plex_prefix_even_when_monarr_prefix_is_shorter() {
        // monarr_prefix length order is intentionally opposite to plex_prefix length order:
        // "/mnt/very/long/root/media" (25) -> "/data" (5)
        // "/tv" (3) -> "/data/tv" (8)
        let mapper = PathMapper::new(vec![
            PlexPathMapping {
                monarr_prefix: "/mnt/very/long/root/media".into(),
                plex_prefix: "/data".into(),
            },
            PlexPathMapping {
                monarr_prefix: "/tv".into(),
                plex_prefix: "/data/tv".into(),
            },
        ]);
        assert_eq!(
            mapper.map_to_monarr("/data/tv/Show/Ep01.mkv"),
            "/tv/Show/Ep01.mkv"
        );
        assert_eq!(
            mapper.map_to_monarr("/data/movies/Film.mkv"),
            "/mnt/very/long/root/media/movies/Film.mkv"
        );
    }

    #[tokio::test]
    async fn coalescer_binds_server_identity_dedups_trailing_slashes_and_redacts_errors() {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use monarr_core::SecretString;
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let beta_refresh_hits = Arc::new(AtomicUsize::new(0));
        let beta_hits_srv = Arc::clone(&beta_refresh_hits);
        let alpha_fail_mode = Arc::new(AtomicUsize::new(0));
        let alpha_fail_srv = Arc::clone(&alpha_fail_mode);

        let alpha_app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-alpha",
                            "version": "1.41.0",
                            "friendlyName": "Alpha"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(move || {
                    let mode = alpha_fail_srv.load(Ordering::SeqCst);
                    async move {
                        if mode == 1 {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "upstream error at https://alice:supersecret-tok@plex.internal/refresh",
                            )
                                .into_response()
                        } else {
                            StatusCode::OK.into_response()
                        }
                    }
                }),
            );
        use axum::response::IntoResponse;

        let beta_app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-beta",
                            "version": "1.41.0",
                            "friendlyName": "Beta"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(move || {
                    beta_hits_srv.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::OK }
                }),
            );

        let alpha_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let alpha_addr = alpha_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(alpha_listener, alpha_app).await;
        });

        let beta_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let beta_addr = beta_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(beta_listener, beta_app).await;
        });

        let client_alpha = PlexClient::new(
            &format!("http://{alpha_addr}"),
            SecretString::new("tok-alpha-synthetic"),
            "cid-alpha".into(),
        )
        .unwrap();
        let client_beta = PlexClient::new(
            &format!("http://{beta_addr}"),
            SecretString::new("tok-beta-synthetic"),
            "cid-beta".into(),
        )
        .unwrap();

        let coalescer = ScanCoalescer::new(60);
        coalescer.bind_server_scope(Some("machine:srv-alpha".into()));
        coalescer.enqueue("1".into(), Some("/media/tv/Show/".into()));
        coalescer.enqueue("1".into(), Some("/media/tv/Show".into()));
        assert_eq!(coalescer.pending_count(), 1);

        let events = EventBus::new(16);

        // Flushing to a different server identity must fail closed without hitting refresh or dropping pending scans.
        let err = coalescer
            .flush_ready(&client_beta, &events, false, true)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(beta_refresh_hits.load(Ordering::SeqCst), 0);
        assert_eq!(coalescer.pending_count(), 1);

        // Flushing to the bound server succeeds.
        let flushed = coalescer
            .flush_ready(&client_alpha, &events, false, true)
            .await
            .unwrap();
        assert_eq!(flushed, 1);
        assert_eq!(coalescer.pending_count(), 0);

        // Error logs redact embedded URL credentials.
        alpha_fail_mode.store(1, Ordering::SeqCst);
        coalescer.enqueue("1".into(), Some("/media/tv/Show".into()));
        let flushed_err = coalescer
            .flush_ready(&client_alpha, &events, false, true)
            .await
            .unwrap();
        assert_eq!(flushed_err, 0);
        let logs = coalescer.recent_logs();
        let err_msg = logs[0].error.as_deref().expect("recorded error");
        assert!(!err_msg.contains("supersecret-tok"));
    }

    #[tokio::test]
    async fn coalescer_survives_poisoned_mutex_bounds_queue_and_omits_event_on_http_error() {
        use axum::{http::StatusCode, routing::get, Router};
        use monarr_core::SecretString;
        use tokio::net::TcpListener;

        let coalescer = ScanCoalescer::new(60);
        // Poison the pending mutex intentionally and assert recovery without panicking.
        let pending_ref = Arc::clone(&coalescer.pending);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = pending_ref.lock().unwrap();
            panic!("intentional poison");
        }));
        for i in 0..300 {
            coalescer.enqueue("1".into(), Some(format!("/media/tv/Show{i}")));
        }
        assert_eq!(coalescer.pending_count(), 1);
        let entry = coalescer
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .next()
            .cloned()
            .unwrap();
        assert!(entry.plex_dir.is_none());
        assert_eq!(entry.batched_files, 300);

        // Dynamic debounce update reflects immediately on clones.
        let clone = coalescer.clone();
        coalescer.set_debounce_secs(5);
        assert_eq!(clone.debounce(), Duration::from_secs(5));

        // Non-TV/Movie kinds must not fall back to show sections.
        let sections = vec![sample_section("2", "TV Shows", "show", &["/media/tv"])];
        let mapper = PathMapper::new(vec![]);
        assert!(resolve_sections_for_import_kind(
            &mapper,
            Path::new("/books/Dune.epub"),
            &sections,
            &[],
            MediaKind::Book
        )
        .is_empty());

        // HTTP 500 publishes zero PlexScanTriggered events and re-enqueues for transient retry.
        let app = Router::new().route(
            "/library/sections/{key}/refresh",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let events = EventBus::new(16);
        let mut rx = events.subscribe();
        let flushed = coalescer
            .flush_ready(&client, &events, false, true)
            .await
            .unwrap();
        assert_eq!(flushed, 0);
        assert_eq!(coalescer.pending_count(), 1);
        assert!(
            rx.try_recv().is_err(),
            "HTTP 500 must not emit PlexScanTriggered"
        );
    }
}
