use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, MediaKind, ModuleId, MonarrError, MonarrEvent,
    PostImportProcessor, Result, SafetyVerdict, SubtitleTrackState,
};
use monarr_db::{Database, PostprocessJobRow};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

const OPENSUBTITLES_API_BASE: &str = "https://api.opensubtitles.com/api/v1";
const EMBEDDED_PROBE_MAX_BYTES: usize = 4 * 1024 * 1024;
const SCAN_CACHE_TTL: Duration = Duration::from_secs(60);
const SCAN_EMBEDDED_BUDGET_MS: u64 = 2_500;
const EMBEDDED_PROBE_CACHE_MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleScanReport {
    pub scanned_files: usize,
    pub missing_count: usize,
    pub items: Vec<SubtitleFileStatus>,
    #[serde(default)]
    pub truncated_embedded_probes: bool,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleFileStatus {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub path: String,
    pub present: Vec<SubtitleTrackState>,
    pub missing_languages: Vec<String>,
}

/// Subtitle Manager (Bazarr) scanning sidecar `.srt`/`.ass`/`.vtt` + embedded MKV/MP4 tracks,
/// querying OpenSubtitles v1 REST API when configured, and never touching video inodes.
#[derive(Clone)]
pub struct BazarrEngine {
    db: Database,
    languages: Arc<RwLock<Vec<String>>>,
    api_key: Arc<RwLock<Option<String>>>,
    http: reqwest::Client,
    events: Option<EventBus>,
    api_base_url: Option<String>,
    scan_cache: Arc<Mutex<Option<(Instant, SubtitleScanReport)>>>,
    embedded_probe_cache: Arc<Mutex<HashMap<String, (u64, Vec<SubtitleTrackState>)>>>,
}

impl BazarrEngine {
    pub fn new(db: Database, languages: Vec<String>) -> Self {
        let langs = if languages.is_empty() {
            vec!["en".to_string()]
        } else {
            languages
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(15))
            .user_agent("monarr-bazarr/1.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            db,
            languages: Arc::new(RwLock::new(langs)),
            api_key: Arc::new(RwLock::new(None)),
            http,
            events: None,
            api_base_url: None,
            scan_cache: Arc::new(Mutex::new(None)),
            embedded_probe_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_api_key(self, key: Option<String>) -> Self {
        if let Ok(mut guard) = self.api_key.write() {
            *guard = key.filter(|s| !s.trim().is_empty());
        }
        self
    }

    pub fn with_api_base_url(mut self, base: String) -> Self {
        self.api_base_url = Some(base);
        self
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self
    }

    pub fn update_config(&self, languages: Vec<String>, api_key: Option<String>) {
        if let Ok(mut guard) = self.languages.write() {
            *guard = if languages.is_empty() {
                vec!["en".to_string()]
            } else {
                languages
            };
        }
        if let Ok(mut guard) = self.api_key.write() {
            *guard = api_key.filter(|s| !s.trim().is_empty());
        }
        if let Ok(mut guard) = self.scan_cache.lock() {
            *guard = None;
        }
    }

    fn current_languages(&self) -> Vec<String> {
        self.languages
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn current_api_key(&self) -> Option<String> {
        self.api_key
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub(crate) fn parse_sidecars_from_names(
        media_file_id: &str,
        stem: &str,
        file_names: &[String],
    ) -> Vec<SubtitleTrackState> {
        let mut tracks = Vec::new();
        for fname in file_names {
            let ext = Path::new(fname)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !matches!(ext.as_str(), "srt" | "ass" | "vtt" | "sub") {
                continue;
            }
            let without_ext_len = fname.len().saturating_sub(ext.len() + 1);
            let Some(without_ext) = fname.get(..without_ext_len) else {
                continue;
            };
            if !without_ext.starts_with(stem) {
                continue;
            }
            let suffix = &without_ext[stem.len()..];
            if !suffix.is_empty() && !suffix.starts_with('.') {
                continue;
            }
            let parts: Vec<&str> = suffix.split('.').filter(|s| !s.is_empty()).collect();
            let lower_parts: Vec<String> = parts.iter().map(|s| s.to_ascii_lowercase()).collect();
            let forced = lower_parts.iter().any(|p| p == "forced");
            let sdh = lower_parts.iter().any(|p| p == "sdh" || p == "hi");
            let lang = parts
                .iter()
                .filter(|p| {
                    let lc = p.to_ascii_lowercase();
                    !matches!(lc.as_str(), "forced" | "sdh" | "hi" | "cc" | "default")
                })
                .find(|p| p.len() == 2 || p.len() == 3)
                .map(|s| normalize_lang_code(s))
                .unwrap_or_else(|| "und".to_string());
            tracks.push(SubtitleTrackState {
                media_file_id: media_file_id.to_string(),
                language: lang,
                forced,
                hearing_impaired: sdh,
                synced: true,
                provider: Some("sidecar".to_string()),
                id: None,
                path: None,
                format: None,
                score: None,
                hash_matched: false,
                sync_engine: None,
                sync_offset_ms: None,
                sync_error: None,
            });
        }
        tracks
    }

    pub fn probe_embedded_subtitle_languages(
        media_file_id: &str,
        video_path: &Path,
    ) -> Vec<SubtitleTrackState> {
        let Ok(file) = std::fs::File::open(video_path) else {
            return Vec::new();
        };
        let mut buf = Vec::new();
        let mut limited = file.take(EMBEDDED_PROBE_MAX_BYTES as u64);
        if limited.read_to_end(&mut buf).is_err() || buf.len() < 12 {
            return Vec::new();
        }
        if buf.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            probe_mkv_subtitles(media_file_id, &buf)
        } else if &buf[4..8] == b"ftyp" {
            probe_mp4_subtitles(media_file_id, &buf)
        } else {
            Vec::new()
        }
    }

    pub fn detect_sidecars(
        &self,
        media_file_id: &str,
        video_path: &Path,
    ) -> Vec<SubtitleTrackState> {
        let mut tracks = Vec::new();
        if let (Some(parent), Some(stem)) = (
            video_path.parent(),
            video_path.file_stem().and_then(|s| s.to_str()),
        ) {
            if let Ok(rd) = std::fs::read_dir(parent) {
                let file_names: Vec<String> = rd
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                tracks.extend(Self::parse_sidecars_from_names(
                    media_file_id,
                    stem,
                    &file_names,
                ));
            }
        }
        tracks.extend(Self::probe_embedded_subtitle_languages(
            media_file_id,
            video_path,
        ));
        tracks
    }

    pub async fn scan_library(&self, dry_run: bool) -> Result<SubtitleScanReport> {
        let started = Instant::now();
        if dry_run {
            if let Ok(guard) = self.scan_cache.lock() {
                if let Some((cached_at, report)) = guard.as_ref() {
                    if cached_at.elapsed() < SCAN_CACHE_TTL {
                        return Ok(report.clone());
                    }
                }
            }
        }

        let files = self.db.list_media_files(None).await?;
        let catalog = self.db.list_catalog_items(None).await?;
        let video_ids: HashSet<String> = catalog
            .into_iter()
            .filter(|c| matches!(c.kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult))
            .map(|c| c.id)
            .collect();
        let video_files: Vec<_> = files
            .into_iter()
            .filter(|f| video_ids.contains(&f.catalog_item_id))
            .collect();

        let langs = self.current_languages();
        let norm_langs: Vec<String> = langs.iter().map(|l| normalize_lang_code(l)).collect();
        let embedded_cache = Arc::clone(&self.embedded_probe_cache);
        let (scanned, truncated_embedded_probes) = tokio::task::spawn_blocking(move || {
            let probe_started = Instant::now();
            let mut dir_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
            let mut out = Vec::with_capacity(video_files.len());
            let mut truncated = false;
            for f in video_files {
                let mut present =
                    match (f.path.parent(), f.path.file_stem().and_then(|s| s.to_str())) {
                        (Some(parent), Some(stem)) => {
                            let names = dir_cache.entry(parent.to_path_buf()).or_insert_with(|| {
                                std::fs::read_dir(parent)
                                    .ok()
                                    .into_iter()
                                    .flat_map(|rd| {
                                        rd.flatten()
                                            .filter_map(|e| e.file_name().into_string().ok())
                                    })
                                    .collect()
                            });
                            Self::parse_sidecars_from_names(&f.id, stem, names)
                        }
                        _ => Vec::new(),
                    };

                let sidecars_cover_all = !norm_langs.is_empty()
                    && norm_langs.iter().all(|nl| {
                        present
                            .iter()
                            .any(|t| normalize_lang_code(&t.language) == *nl)
                    });

                if !sidecars_cover_all {
                    let cached_tracks = embedded_cache.lock().ok().and_then(|guard| {
                        guard.get(&f.id).and_then(|(sz, tracks)| {
                            if *sz == f.size_bytes {
                                Some(tracks.clone())
                            } else {
                                None
                            }
                        })
                    });

                    if let Some(tracks) = cached_tracks {
                        present.extend(tracks);
                    } else if probe_started.elapsed().as_millis() as u64 >= SCAN_EMBEDDED_BUDGET_MS
                    {
                        truncated = true;
                    } else {
                        let tracks = Self::probe_embedded_subtitle_languages(&f.id, &f.path);
                        if let Ok(mut guard) = embedded_cache.lock() {
                            if guard.len() >= EMBEDDED_PROBE_CACHE_MAX_ENTRIES {
                                guard.clear();
                            }
                            guard.insert(f.id.clone(), (f.size_bytes, tracks.clone()));
                        }
                        present.extend(tracks);
                    }
                }

                let missing_languages: Vec<String> = langs
                    .iter()
                    .filter(|lang| {
                        let norm = normalize_lang_code(lang);
                        !present.iter().any(|t| normalize_lang_code(&t.language) == norm)
                    })
                    .cloned()
                    .collect();
                out.push((f, present, missing_languages));
            }
            (out, truncated)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("subtitle scan task failed: {e}")))?;

        let now = Utc::now();
        let mut items = Vec::with_capacity(scanned.len());
        let mut db_jobs = Vec::new();
        let mut missing_count = 0usize;

        for (f, present, missing_languages) in scanned {
            if !missing_languages.is_empty() {
                missing_count += 1;
                db_jobs.push(PostprocessJobRow {
                    id: format!("bazarr:{}", f.id),
                    module_id: ModuleId::MediaSubtitles.as_str().to_string(),
                    catalog_item_id: f.catalog_item_id.clone(),
                    media_file_id: Some(f.id.clone()),
                    job_kind: "subtitle_fetch".to_string(),
                    status: if dry_run { "planned" } else { "queued" }.to_string(),
                    inode_lock_checked: true,
                    dry_run,
                    detail_json: serde_json::json!({ "missing_languages": missing_languages }),
                    created_at: now,
                    updated_at: now,
                });
            }
            items.push(SubtitleFileStatus {
                media_file_id: f.id,
                catalog_item_id: f.catalog_item_id,
                path: f.path.to_string_lossy().to_string(),
                present,
                missing_languages,
            });
        }

        let _ = self.db.insert_postprocess_jobs_batch(&db_jobs).await;

        let report = SubtitleScanReport {
            scanned_files: items.len(),
            missing_count,
            items,
            truncated_embedded_probes,
            duration_ms: started.elapsed().as_millis() as u64,
        };
        if let Ok(mut guard) = self.scan_cache.lock() {
            if dry_run {
                *guard = Some((Instant::now(), report.clone()));
            } else {
                *guard = None;
            }
        }
        Ok(report)
    }

    pub async fn fetch_missing_for_file(
        &self,
        media_file_id: &str,
        video_path: &Path,
        title: &str,
        dry_run: bool,
    ) -> Result<Vec<String>> {
        let Some(api_key) = self.current_api_key() else {
            return Ok(Vec::new());
        };
        let path_owned = video_path.to_path_buf();
        let id_owned = media_file_id.to_string();
        let eng_clone = self.clone();
        let present = tokio::task::spawn_blocking(move || eng_clone.detect_sidecars(&id_owned, &path_owned))
            .await
            .map_err(|e| MonarrError::Internal(format!("subtitle inspect failed: {e}")))?;
        let missing: Vec<String> = self
            .current_languages()
            .into_iter()
            .filter(|lang| {
                let norm = normalize_lang_code(lang);
                !present.iter().any(|t| normalize_lang_code(&t.language) == norm)
            })
            .collect();
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        let base = self
            .api_base_url
            .as_deref()
            .unwrap_or(OPENSUBTITLES_API_BASE)
            .trim_end_matches('/');
        let query = if title.trim().is_empty() {
            video_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("video")
                .to_string()
        } else {
            title.trim().to_string()
        };
        let encoded_query = percent_encoding::utf8_percent_encode(
            &query,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();

        let mut acquired = Vec::new();
        for lang in missing {
            let norm_lang = normalize_lang_code(&lang);
            let search_url = format!("{base}/subtitles?query={encoded_query}&languages={norm_lang}");
            let search_resp = match self
                .http
                .get(&search_url)
                .header("Api-Key", &api_key)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    warn!(lang = %norm_lang, status = %r.status(), "OpenSubtitles search non-2xx");
                    continue;
                }
                Err(e) => {
                    debug!(lang = %norm_lang, error = %e, "OpenSubtitles search failed");
                    continue;
                }
            };
            let val: Value = match search_resp.json().await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(file_id) = val
                .pointer("/data/0/attributes/files/0/file_id")
                .and_then(Value::as_u64)
            else {
                continue;
            };
            if dry_run {
                acquired.push(norm_lang);
                continue;
            }
            let dl_resp = match self
                .http
                .post(format!("{base}/download"))
                .header("Api-Key", &api_key)
                .json(&json!({ "file_id": file_id }))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r,
                _ => continue,
            };
            let dl_val: Value = match dl_resp.json().await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(link) = dl_val.get("link").and_then(Value::as_str) else {
                continue;
            };
            let resolved_link = if link.starts_with('/') {
                format!("{base}{link}")
            } else {
                link.to_string()
            };
            let bytes = match self.http.get(&resolved_link).send().await {
                Ok(r) if r.status().is_success() => match r.bytes().await {
                    Ok(b) => b,
                    Err(_) => continue,
                },
                _ => continue,
            };
            if let (Some(parent), Some(stem)) = (
                video_path.parent(),
                video_path.file_stem().and_then(|s| s.to_str()),
            ) {
                let sidecar = parent.join(format!("{stem}.{norm_lang}.srt"));
                if tokio::fs::write(&sidecar, &bytes).await.is_ok() {
                    acquired.push(norm_lang);
                }
            }
        }
        Ok(acquired)
    }
}

#[async_trait]
impl monarr_core::Module for BazarrEngine {
    fn id(&self) -> ModuleId {
        ModuleId::MediaSubtitles
    }

    fn display_name(&self) -> &'static str {
        "Subtitle Manager (Bazarr)"
    }

    fn description(&self) -> &'static str {
        "Sidecar + MKV/MP4 embedded subtitle inspector and OpenSubtitles v1 acquisition"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let Some(ref bus) = self.events else {
            cancel.cancelled().await;
            return Ok(());
        };
        let mut rx = bus.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::FileImported { catalog_item_id, dest_path, .. }) => {
                            let title = self
                                .db
                                .get_catalog_item(&catalog_item_id)
                                .await
                                .ok()
                                .flatten()
                                .map(|c| c.title)
                                .unwrap_or_default();
                            let _ = self
                                .fetch_missing_for_file(&catalog_item_id, &dest_path, &title, false)
                                .await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        debug!("bazarr subtitles module stopped");
        Ok(())
    }
}

fn normalize_lang_code(raw: &str) -> String {
    let lc = raw
        .split(['-', '_'])
        .next()
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    match lc.as_str() {
        "eng" => "en".to_string(),
        "spa" => "es".to_string(),
        "fra" | "fre" => "fr".to_string(),
        "deu" | "ger" => "de".to_string(),
        "ita" => "it".to_string(),
        "por" => "pt".to_string(),
        "jpn" => "ja".to_string(),
        "kor" => "ko".to_string(),
        "zho" | "chi" => "zh".to_string(),
        "rus" => "ru".to_string(),
        "nld" | "dut" => "nl".to_string(),
        "pol" => "pl".to_string(),
        "swe" => "sv".to_string(),
        "nor" => "no".to_string(),
        "dan" => "da".to_string(),
        "fin" => "fi".to_string(),
        "ara" => "ar".to_string(),
        _ if lc.is_empty() => "und".to_string(),
        _ => lc,
    }
}

fn read_ebml_vint_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > data.len() {
        return None;
    }
    let mut id = 0u32;
    for &b in &data[pos..pos + len] {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

fn read_ebml_vint_size(data: &[u8], pos: usize) -> Option<(Option<usize>, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > data.len() {
        return None;
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &b in &data[pos + 1..pos + len] {
        if b != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | u64::from(b);
    }
    if all_ones {
        Some((None, len))
    } else {
        Some((usize::try_from(val).ok(), len))
    }
}

fn probe_mkv_subtitles(media_file_id: &str, data: &[u8]) -> Vec<SubtitleTrackState> {
    let mut tracks = Vec::new();
    let mut i = 0usize;
    while i + 4 < data.len() {
        // TrackEntry element ID = 0xAE
        if data[i] == 0xAE {
            if let Some((Some(sz), sz_len)) = read_ebml_vint_size(data, i + 1) {
                let start = i + 1 + sz_len;
                let end = start.saturating_add(sz).min(data.len());
                if end > start {
                    if let Some(lang) = parse_mkv_track_entry(&data[start..end]) {
                        tracks.push(SubtitleTrackState {
                            media_file_id: media_file_id.to_string(),
                            language: lang,
                            forced: false,
                            hearing_impaired: false,
                            synced: true,
                            provider: Some("embedded".to_string()),
                            id: None,
                            path: None,
                            format: None,
                            score: None,
                            hash_matched: false,
                            sync_engine: None,
                            sync_offset_ms: None,
                            sync_error: None,
                        });
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    tracks
}

fn parse_mkv_track_entry(entry: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    let mut is_sub = false;
    let mut lang: Option<String> = None;
    let mut bcp47: Option<String> = None;
    while pos < entry.len() {
        let (id, id_len) = read_ebml_vint_id(entry, pos)?;
        let (sz_opt, sz_len) = read_ebml_vint_size(entry, pos + id_len)?;
        let sz = sz_opt?;
        let val_start = pos + id_len + sz_len;
        let val_end = val_start.checked_add(sz)?;
        if val_end > entry.len() {
            break;
        }
        let payload = &entry[val_start..val_end];
        match id {
            0x83 if payload.len() == 1 && payload[0] == 0x11 => is_sub = true,
            0x22B59C => {
                let s = String::from_utf8_lossy(payload).trim_matches('\0').to_string();
                if !s.is_empty() {
                    lang = Some(normalize_lang_code(&s));
                }
            }
            0x22B59D => {
                let s = String::from_utf8_lossy(payload).trim_matches('\0').to_string();
                if !s.is_empty() {
                    bcp47 = Some(normalize_lang_code(&s));
                }
            }
            _ => {}
        }
        pos = val_end;
    }
    if is_sub {
        Some(bcp47.or(lang).unwrap_or_else(|| "und".to_string()))
    } else {
        None
    }
}

fn probe_mp4_subtitles(media_file_id: &str, data: &[u8]) -> Vec<SubtitleTrackState> {
    let mut tracks = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let (box_type, payload, next) = match read_mp4_box(data, pos) {
            Some(v) => v,
            None => break,
        };
        if &box_type == b"moov" {
            collect_mp4_moov_subtitles(media_file_id, payload, &mut tracks);
        }
        pos = next;
    }
    tracks
}

fn read_mp4_box(data: &[u8], pos: usize) -> Option<([u8; 4], &[u8], usize)> {
    if pos + 8 > data.len() {
        return None;
    }
    let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let box_type = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
    let (hdr, total) = if size32 == 1 {
        if pos + 16 > data.len() {
            return None;
        }
        let sz64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
        (16usize, usize::try_from(sz64).ok()?)
    } else if size32 == 0 {
        (8usize, data.len() - pos)
    } else {
        (8usize, size32 as usize)
    };
    if total < hdr || pos + total > data.len() {
        return None;
    }
    Some((box_type, &data[pos + hdr..pos + total], pos + total))
}

fn collect_mp4_moov_subtitles(
    media_file_id: &str,
    moov: &[u8],
    out: &mut Vec<SubtitleTrackState>,
) {
    let mut pos = 0usize;
    while pos + 8 <= moov.len() {
        let Some((t, payload, next)) = read_mp4_box(moov, pos) else {
            break;
        };
        if &t == b"trak" {
            collect_mp4_trak_subtitle(media_file_id, payload, out);
        }
        pos = next;
    }
}

fn collect_mp4_trak_subtitle(
    media_file_id: &str,
    trak: &[u8],
    out: &mut Vec<SubtitleTrackState>,
) {
    let mut pos = 0usize;
    while pos + 8 <= trak.len() {
        let Some((t, mdia, next)) = read_mp4_box(trak, pos) else {
            break;
        };
        if &t == b"mdia" {
            let mut mpos = 0usize;
            let mut is_sub = false;
            let mut lang: Option<String> = None;
            while mpos + 8 <= mdia.len() {
                let Some((mt, mp, mnext)) = read_mp4_box(mdia, mpos) else {
                    break;
                };
                if &mt == b"hdlr" && mp.len() >= 12 {
                    let subtype = &mp[8..12];
                    if matches!(subtype, b"sbtl" | b"text" | b"tx3g") {
                        is_sub = true;
                    }
                } else if &mt == b"mdhd" && !mp.is_empty() {
                    let lang_off = if mp[0] == 1 { 32 } else { 20 };
                    if mp.len() >= lang_off + 2 {
                        let code = u16::from_be_bytes([mp[lang_off], mp[lang_off + 1]]);
                        let c1 = (((code >> 10) & 0x1F) as u8).saturating_add(0x60);
                        let c2 = (((code >> 5) & 0x1F) as u8).saturating_add(0x60);
                        let c3 = ((code & 0x1F) as u8).saturating_add(0x60);
                        if c1.is_ascii_lowercase() && c2.is_ascii_lowercase() && c3.is_ascii_lowercase() {
                            let s = String::from_utf8_lossy(&[c1, c2, c3]).to_string();
                            lang = Some(normalize_lang_code(&s));
                        }
                    }
                }
                mpos = mnext;
            }
            if is_sub {
                out.push(SubtitleTrackState {
                    media_file_id: media_file_id.to_string(),
                    language: lang.unwrap_or_else(|| "und".to_string()),
                    forced: false,
                    hearing_impaired: false,
                    synced: true,
                    provider: Some("embedded".to_string()),
                    id: None,
                    path: None,
                    format: None,
                    score: None,
                    hash_matched: false,
                    sync_engine: None,
                    sync_offset_ms: None,
                    sync_error: None,
                });
            }
        }
        pos = next;
    }
}

#[async_trait]
impl PostImportProcessor for BazarrEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaSubtitles)
            .expect("bazarr metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        // Sidecar subtitles never mutate the underlying video inode.
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        _safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value> {
        let id = Uuid::new_v4().to_string();
        let present = self.detect_sidecars(&id, file_path);
        let langs = self.current_languages();
        let missing: Vec<String> = langs
            .iter()
            .filter(|lang| {
                let norm = normalize_lang_code(lang);
                !present
                    .iter()
                    .any(|t| normalize_lang_code(&t.language) == norm)
            })
            .cloned()
            .collect();
        Ok(serde_json::json!({
            "module": "bazarr",
            "catalog_item_id": item.id,
            "path": file_path,
            "present_tracks": present,
            "missing_languages": missing,
            "dry_run": dry_run,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_db::MediaFileEntry;
    use tempfile::tempdir;

    #[tokio::test]
    async fn scan_library_caches_dry_run_and_skips_embedded_probe_when_sidecars_cover_langs() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("bazarr.db")).unwrap();

        let mkv_path = dir.path().join("Show.S01E01.mkv");
        // Write valid MKV header + no embedded tracks; if sidecar covers "en", embedded probe isn't needed.
        std::fs::write(&mkv_path, [0x1A, 0x45, 0xDF, 0xA3, 0x00, 0x00, 0x00, 0x00]).unwrap();
        std::fs::write(
            dir.path().join("Show.S01E01.en.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nHi\n",
        )
        .unwrap();

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-1".into(),
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-1".into(),
            catalog_item_id: "tv-1".into(),
            path: mkv_path.clone(),
            size_bytes: 8,
            dev: 1,
            ino: 1,
            quality_label: "WEB-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let bazarr = BazarrEngine::new(db.clone(), vec!["en".into()]);
        let rep1 = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep1.scanned_files, 1);
        assert_eq!(rep1.missing_count, 0);
        assert!(!rep1.truncated_embedded_probes);
        // Sidecar covered "en", so embedded_probe_cache should NOT have been populated.
        assert!(bazarr.embedded_probe_cache.lock().unwrap().is_empty());

        // Remove sidecar, update languages to ["en", "es"]; scan_cache must be invalidated and embedded probe runs.
        let _ = std::fs::remove_file(dir.path().join("Show.S01E01.en.srt"));
        bazarr.update_config(vec!["en".into(), "es".into()], None);
        let rep2 = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep2.missing_count, 1);
        assert!(bazarr.embedded_probe_cache.lock().unwrap().contains_key("mf-1"));

        // Repeated dry_run scan hits 60s scan_cache even if DB changes.
        db.delete_catalog_item("tv-1").await.unwrap();
        let rep3 = bazarr.scan_library(true).await.unwrap();
        assert_eq!(rep3.scanned_files, 1);

        // Non-dry-run bypasses and clears scan_cache.
        let rep4 = bazarr.scan_library(false).await.unwrap();
        assert_eq!(rep4.scanned_files, 0);
    }
}
