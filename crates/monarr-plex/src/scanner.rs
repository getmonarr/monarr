use crate::client::{PlexClient, PlexSection};
use chrono::{DateTime, Utc};
use monarr_core::config::PlexPathMapping;
use monarr_core::{EventBus, MonarrEvent, Result};
use monarr_db::plex::PlexSectionRow;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        for m in &self.mappings {
            let src = m.monarr_prefix.trim_end_matches('/');
            let dst = m.plex_prefix.trim_end_matches('/');
            if src.is_empty() || dst.is_empty() {
                continue;
            }
            if plex_path == dst {
                return src.to_string();
            }
            if let Some(rest) = plex_path.strip_prefix(dst) {
                if rest.starts_with('/') || rest.starts_with('\\') {
                    return format!("{src}{rest}");
                }
            }
        }
        plex_path.to_string()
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

#[derive(Debug, Clone)]
struct PendingScan {
    section_key: String,
    plex_dir: Option<String>,
    batched_files: usize,
    last_enqueued: Instant,
}

#[derive(Clone)]
pub struct ScanCoalescer {
    debounce: Duration,
    pending: Arc<Mutex<BTreeMap<(String, String), PendingScan>>>,
    history: Arc<Mutex<VecDeque<PlexScanLogEntry>>>,
}

impl ScanCoalescer {
    pub fn new(debounce_secs: u64) -> Self {
        Self {
            debounce: Duration::from_secs(debounce_secs.max(1)),
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            history: Arc::new(Mutex::new(VecDeque::with_capacity(50))),
        }
    }

    pub fn enqueue(&self, section_key: String, plex_dir: Option<String>) {
        let dir_key = plex_dir.clone().unwrap_or_default();
        let mut guard = self.pending.lock().expect("scan pending lock");
        let entry = guard
            .entry((section_key.clone(), dir_key))
            .or_insert_with(|| PendingScan {
                section_key,
                plex_dir,
                batched_files: 0,
                last_enqueued: Instant::now(),
            });
        entry.batched_files += 1;
        entry.last_enqueued = Instant::now();
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().expect("scan pending lock").len()
    }

    pub fn recent_logs(&self) -> Vec<PlexScanLogEntry> {
        self.history
            .lock()
            .expect("scan history lock")
            .iter()
            .cloned()
            .collect()
    }

    fn record_log(&self, entry: PlexScanLogEntry) {
        let mut hist = self.history.lock().expect("scan history lock");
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
        let ready: Vec<PendingScan> = {
            let mut guard = self.pending.lock().expect("scan pending lock");
            let ready_keys: Vec<(String, String)> = guard
                .iter()
                .filter(|(_, p)| force_all || now.duration_since(p.last_enqueued) >= self.debounce)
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
        for scan in ready {
            let res = if dry_run {
                Ok(200)
            } else {
                client
                    .refresh_section_path(&scan.section_key, scan.plex_dir.as_deref())
                    .await
            };
            let (status_code, error) = match res {
                Ok(code) => {
                    executed += 1;
                    (Some(code), None)
                }
                Err(e) => (None, Some(e.to_string())),
            };
            self.record_log(PlexScanLogEntry {
                section_key: scan.section_key.clone(),
                plex_path: scan.plex_dir.clone(),
                batched_files: scan.batched_files,
                dry_run,
                status_code,
                error,
                at: Utc::now(),
            });
            events.publish(MonarrEvent::PlexScanTriggered {
                section_key: scan.section_key,
                path: scan.plex_dir,
                batched_files: scan.batched_files,
                dry_run,
                at: Utc::now(),
            });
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
    let dir_path = dest_path.parent().unwrap_or(dest_path);
    let mapped_dir = mapper.map_to_plex(dir_path);

    if let Some(sec) = mapper.resolve_section(&mapped_dir, sections, configured_sections) {
        return vec![(sec.section_key.clone(), Some(mapped_dir))];
    }

    // Fallback when sections haven't synced or locations don't match: pick matching section types.
    let target_type = if is_movie { "movie" } else { "show" };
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
        return typed
            .into_iter()
            .map(|s| (s.section_key.clone(), Some(mapped_dir.clone())))
            .collect();
    }

    if !configured_sections.is_empty() {
        let p_lower = dest_path.to_string_lossy().to_ascii_lowercase();
        if !is_movie && configured_sections.len() > 1 {
            if p_lower.contains("/kids/") && configured_sections.contains(&6) {
                return vec![("6".to_string(), Some(mapped_dir))];
            }
            if !p_lower.contains("/kids/") && configured_sections.contains(&2) {
                return vec![("2".to_string(), Some(mapped_dir))];
            }
        }
        return configured_sections
            .iter()
            .map(|id| (id.to_string(), Some(mapped_dir.clone())))
            .collect();
    }
    Vec::new()
}
