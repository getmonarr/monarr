use crate::store;
use monarr_clients::{is_strict_whitelist_tracker_domain, TransferRouter};
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    CrossSeedLinkType, CrossSeedMatchMode, InodeRecord, MonarrError, Result, TransferBackend,
    TransferFilePriority,
};
use monarr_db::Database;
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_scoring::{normalize_search_title, parse_release};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use sha1::{Digest as Sha1Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    #[default]
    Manual,
    Complete,
    Announce,
    Rss,
    Search,
    Webhook,
    Upload,
}

impl TriggerSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Complete => "complete",
            Self::Announce => "announce",
            Self::Rss => "rss",
            Self::Search => "search",
            Self::Webhook => "webhook",
            Self::Upload => "upload",
        }
    }
}

pub fn link_type_as_str(lt: CrossSeedLinkType) -> &'static str {
    match lt {
        CrossSeedLinkType::HardlinkStrict => "hardlink_strict",
        CrossSeedLinkType::Reflink => "reflink",
        CrossSeedLinkType::Symlink => "symlink",
    }
}

pub fn match_mode_as_str(mm: CrossSeedMatchMode) -> &'static str {
    match mm {
        CrossSeedMatchMode::Strict => "strict",
        CrossSeedMatchMode::Flexible => "flexible",
        CrossSeedMatchMode::Partial => "partial",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkSafetyRootDiagnostic {
    pub root: PathBuf,
    pub exists: bool,
    pub dev_id: Option<u64>,
    pub same_filesystem: bool,
    pub hardlink_safe: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkSafetyDiagnostics {
    pub link_dir: PathBuf,
    pub link_dir_exists: bool,
    pub link_dir_dev_id: Option<u64>,
    pub link_type: CrossSeedLinkType,
    pub reflink_supported: Option<bool>,
    pub all_hardlink_safe: bool,
    pub roots: Vec<LinkSafetyRootDiagnostic>,
    pub warnings: Vec<String>,
}

/// Inspect `link_dir` vs configured download/media roots to surface cross-filesystem (`EXDEV`)
/// risks before an operator disables `dry_run`.
pub fn diagnose_link_safety(
    link_dir: &Path,
    candidate_roots: &[PathBuf],
    link_type: CrossSeedLinkType,
) -> LinkSafetyDiagnostics {
    let link_dir_exists = link_dir.exists();
    let link_dir_dev_id = StorageEngine::inspect_file(existing_ancestor(link_dir))
        .ok()
        .map(|id| id.dev);

    let reflink_supported = probe_reflink_support(link_dir);
    let mut roots = Vec::with_capacity(candidate_roots.len());
    let mut warnings = Vec::new();
    let mut all_hardlink_safe = true;

    for root in candidate_roots {
        let exists = root.exists();
        let dev_id = StorageEngine::inspect_file(existing_ancestor(root))
            .ok()
            .map(|id| id.dev);
        let same_fs = StorageEngine::same_filesystem(root, link_dir).unwrap_or(false);
        let hardlink_safe = same_fs;
        if !same_fs {
            all_hardlink_safe = false;
        }
        let note = if same_fs {
            "same filesystem (hardlink safe)".to_string()
        } else {
            let msg = format!(
                "cross-filesystem boundary (root dev={dev_id:?}, link_dir dev={link_dir_dev_id:?}): HardlinkStrict/Reflink will fail closed with EXDEV; configure same-FS link_dir or explicit link_type='symlink'"
            );
            warnings.push(format!("{}: {msg}", root.display()));
            msg
        };
        roots.push(LinkSafetyRootDiagnostic {
            root: root.clone(),
            exists,
            dev_id,
            same_filesystem: same_fs,
            hardlink_safe,
            note,
        });
    }

    if link_type == CrossSeedLinkType::Reflink && reflink_supported == Some(false) {
        warnings.push(format!(
            "link_type='reflink' configured, but '{}' does not support copy-on-write reflinks",
            link_dir.display()
        ));
    }

    LinkSafetyDiagnostics {
        link_dir: link_dir.to_path_buf(),
        link_dir_exists,
        link_dir_dev_id,
        link_type,
        reflink_supported,
        all_hardlink_safe,
        roots,
        warnings,
    }
}

fn existing_ancestor(path: &Path) -> &Path {
    let mut cur = path;
    while !cur.exists() {
        match cur.parent() {
            Some(p) => cur = p,
            None => return Path::new("/"),
        }
    }
    cur
}

fn probe_reflink_support(link_dir: &Path) -> Option<bool> {
    if !link_dir.exists() {
        return None;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let src = link_dir.join(format!(".monarr-reflink-probe-src-{stamp}"));
    let dst = link_dir.join(format!(".monarr-reflink-probe-dst-{stamp}"));
    if std::fs::write(&src, b"probe").is_err() {
        return None;
    }
    let res = StorageEngine::link_file_strict(&src, &dst, CrossSeedLinkType::Reflink).is_ok();
    let _ = std::fs::remove_file(&dst);
    let _ = std::fs::remove_file(&src);
    Some(res)
}

#[derive(Debug, Clone)]
pub struct PreFetchCandidate<'a> {
    pub info_hash: Option<&'a str>,
    pub title: &'a str,
    pub tracker_domain: Option<&'a str>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreFetchDecision {
    pub should_fetch: bool,
    pub reason: String,
}

/// Fast local pre-fetch filter executed BEFORE spending private-tracker download quota
/// on announce / RSS / search candidates.
pub async fn should_fetch_candidate(
    db: &Database,
    transfers: &TransferRouter,
    cfg: &CrossSeedConfig,
    candidate: &PreFetchCandidate<'_>,
) -> Result<PreFetchDecision> {
    if let Some(raw_ih) = candidate.info_hash {
        let ih = raw_ih.trim().to_ascii_lowercase();
        if !ih.is_empty() {
            if let Ok(Some(existing)) = transfers.get_transfer(&ih).await {
                let same_tracker =
                    match (existing.tracker_domain.as_deref(), candidate.tracker_domain) {
                        (Some(a), Some(b)) => crate::same_tracker_domain(a, b),
                        _ => true,
                    };
                if same_tracker || cfg.separate_client_backend_name.is_none() {
                    return Ok(PreFetchDecision {
                        should_fetch: false,
                        reason: format!(
                            "pre-fetch skip: infohash '{}' already loaded on '{}'",
                            ih, existing.backend
                        ),
                    });
                }
            }
            if let Some(tracker) = candidate.tracker_domain {
                if is_strict_whitelist_tracker_domain(tracker) {
                    match crate::has_been_snatched_canonical(db, tracker, Some(&ih), None).await {
                        Ok(true) => {
                            return Ok(PreFetchDecision {
                                should_fetch: false,
                                reason: format!(
                                    "pre-fetch skip: infohash '{ih}' already snatched on strict tracker '{tracker}'"
                                ),
                            });
                        }
                        Ok(false) => {}
                        Err(err) => {
                            tracing::warn!(
                                tracker,
                                info_hash = %ih,
                                error = %err,
                                "strict tracker snatch ledger lookup failed; failing closed to prevent repeat snatch"
                            );
                            return Ok(PreFetchDecision {
                                should_fetch: false,
                                reason: format!(
                                    "pre-fetch fail-closed: unable to verify snatch history for strict tracker '{tracker}' ({err})"
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    if candidate.size_bytes == 0 {
        return Ok(PreFetchDecision {
            should_fetch: true,
            reason: "candidate omitted size_bytes; allowing fetch".into(),
        });
    }

    let (min_sz, max_sz) = match cfg.match_mode {
        CrossSeedMatchMode::Strict => (candidate.size_bytes, candidate.size_bytes),
        CrossSeedMatchMode::Flexible | CrossSeedMatchMode::Partial => (
            candidate.size_bytes.saturating_sub(cfg.max_size_diff_bytes),
            candidate.size_bytes.saturating_add(cfg.max_size_diff_bytes),
        ),
    };

    let size_hits = store::count_size_candidates(db, min_sz, max_sz, 32).await?;
    if size_hits > 0 {
        return Ok(PreFetchDecision {
            should_fetch: true,
            reason: format!("pre-fetch hit: {size_hits} inode size candidate(s)"),
        });
    }

    // Multi-file season packs / data_dir releases have aggregate size_bytes > any single local
    // file inode; check indexed data_dir targets and active completed transfers.
    if cfg.data_based_search {
        if let Ok(data_dir_hits) =
            store::list_data_dir_candidates_for_prefetch(db, min_sz, max_sz, 32).await
        {
            if !data_dir_hits.is_empty() {
                return Ok(PreFetchDecision {
                    should_fetch: true,
                    reason: format!(
                        "pre-fetch hit: {} data_dir size candidate(s)",
                        data_dir_hits.len()
                    ),
                });
            }
        }
    }

    let parsed_cand = parse_release(candidate.title);
    let cand_norm = normalize_search_title(&parsed_cand.clean_title);
    if !cand_norm.is_empty() {
        if cfg.data_based_search {
            if let Ok(all_dirs) =
                store::list_data_dir_candidates_for_prefetch(db, 0, u64::MAX, 200).await
            {
                for (dir_name, _dir_size) in all_dirs {
                    let parsed_dir = parse_release(&dir_name);
                    let dir_norm = normalize_search_title(&parsed_dir.clean_title);
                    if dir_norm == cand_norm
                        && (parsed_cand.season.is_none()
                            || parsed_dir.season.is_none()
                            || parsed_cand.season == parsed_dir.season)
                    {
                        return Ok(PreFetchDecision {
                            should_fetch: true,
                            reason: format!(
                                "pre-fetch hit: release title '{}' matches indexed data_dir '{dir_name}'",
                                candidate.title
                            ),
                        });
                    }
                }
            }
        }
        if let Ok(active) = transfers.list_transfers().await {
            for t in active {
                if t.progress < 0.99 {
                    continue;
                }
                let parsed_tx = parse_release(&t.name);
                let tx_norm = normalize_search_title(&parsed_tx.clean_title);
                if tx_norm == cand_norm
                    && (parsed_cand.season.is_none()
                        || parsed_tx.season.is_none()
                        || parsed_cand.season == parsed_tx.season)
                {
                    return Ok(PreFetchDecision {
                        should_fetch: true,
                        reason: format!(
                            "pre-fetch hit: release title '{}' matches active transfer '{}'",
                            candidate.title, t.name
                        ),
                    });
                }
            }
        }
    }

    Ok(PreFetchDecision {
        should_fetch: false,
        reason: format!(
            "pre-fetch skip: no local inode within [{min_sz}, {max_sz}] bytes or matching active transfer"
        ),
    })
}

#[derive(Debug, Clone)]
pub struct MatchedFilePlan {
    pub matched_paths: Vec<Option<PathBuf>>,
    pub alternate_plans: Vec<Vec<Option<PathBuf>>>,
    pub alternate_provenance: Vec<(Option<String>, Option<PathBuf>)>,
    pub matched_files: usize,
    pub total_files: usize,
    pub matched_bytes: u64,
    pub missing_bytes: u64,
    pub skipped_indices: Vec<usize>,
    pub source_hash_opt: Option<String>,
    pub primary_source_path: Option<PathBuf>,
}

const MAX_CANDIDATES_PER_FILE: usize = 4;
const MAX_ALTERNATE_PLANS: usize = 8;

fn is_media_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("mkv" | "mp4" | "m4v" | "avi" | "ts" | "m2ts" | "iso" | "flac" | "mp3")
    )
}

fn score_candidate(expected_rel: &Path, rec: &InodeRecord, anchor_dirs: &HashSet<PathBuf>) -> i32 {
    let mut score = 0i32;
    let exp_name = expected_rel
        .file_name()
        .map(|f| f.to_string_lossy().to_ascii_lowercase());
    let rec_name = rec
        .path
        .file_name()
        .map(|f| f.to_string_lossy().to_ascii_lowercase());
    if let (Some(en), Some(rn)) = (exp_name.as_deref(), rec_name.as_deref()) {
        if en == rn {
            score += 100;
        }
        let exp_stem = expected_rel
            .file_stem()
            .map(|s| normalize_search_title(&s.to_string_lossy()))
            .unwrap_or_default();
        let rec_stem = rec
            .path
            .file_stem()
            .map(|s| normalize_search_title(&s.to_string_lossy()))
            .unwrap_or_default();
        if !exp_stem.is_empty() && exp_stem == rec_stem {
            score += 20;
        }
    }
    if let Some(parent) = rec.path.parent() {
        if anchor_dirs.contains(parent) {
            score += 50;
        }
    }
    if rec.nlink > 1 {
        score += 10;
    }
    score
}

fn ranked_candidates_for_file(
    expected_rel: &Path,
    candidates: &[InodeRecord],
    anchor_dirs: &HashSet<PathBuf>,
    require_exact_name: bool,
) -> Vec<InodeRecord> {
    let exp_name = expected_rel
        .file_name()
        .map(|f| f.to_string_lossy().to_ascii_lowercase());
    let mut filtered: Vec<(i32, &InodeRecord)> = candidates
        .iter()
        .filter(|c| {
            if !require_exact_name {
                return true;
            }
            match (&exp_name, c.path.file_name()) {
                (Some(en), Some(rn)) => rn.to_string_lossy().eq_ignore_ascii_case(en),
                _ => false,
            }
        })
        .map(|c| (score_candidate(expected_rel, c, anchor_dirs), c))
        .collect();
    filtered.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
    filtered
        .into_iter()
        .take(MAX_CANDIDATES_PER_FILE)
        .map(|(_, r)| r.clone())
        .collect()
}

/// Match torrent files against `candidates_by_size` respecting `CrossSeedMatchMode`,
/// co-located directory preference, and alternate candidate generation for collision retries.
pub fn match_torrent_files(
    meta: &TorrentMetainfo,
    candidates_by_size: &HashMap<u64, Vec<InodeRecord>>,
    cfg: &CrossSeedConfig,
) -> std::result::Result<MatchedFilePlan, String> {
    let total_files = meta.files.len();
    let allow_missing = match cfg.match_mode {
        CrossSeedMatchMode::Strict => false,
        CrossSeedMatchMode::Flexible => cfg.allow_partial_match,
        CrossSeedMatchMode::Partial => true,
    };
    let require_exact_name = cfg.match_mode == CrossSeedMatchMode::Strict;

    // Two-pass co-location anchoring: anchor unique/media files first to learn parent dirs,
    // then score all files preferring siblings in the same parent directory.
    let allow_missing = if meta.protocol_version != monarr_metainfo::metainfo::TorrentVersion::V1
        || meta.files.iter().any(|f| f.is_padding)
    {
        false
    } else {
        allow_missing
    };
    let mut anchor_dirs: HashSet<PathBuf> = HashSet::new();
    for mf in &meta.files {
        if mf.is_padding {
            continue;
        }
        let cands = candidates_by_size
            .get(&mf.length)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if cands.len() == 1 || is_media_extension(&mf.relative_path) {
            let ranked = ranked_candidates_for_file(
                &mf.relative_path,
                cands,
                &anchor_dirs,
                require_exact_name,
            );
            if let Some(best) = ranked.first() {
                if let Some(parent) = best.path.parent() {
                    anchor_dirs.insert(parent.to_path_buf());
                }
            }
        }
    }

    let mut per_file_ranked: Vec<Vec<InodeRecord>> = Vec::with_capacity(total_files);
    let mut matched_paths: Vec<Option<PathBuf>> = Vec::with_capacity(total_files);
    let mut skipped_indices = Vec::new();
    let mut matched_files = 0usize;
    let mut matched_bytes = 0u64;
    let mut missing_bytes = 0u64;

    for (idx, mf) in meta.files.iter().enumerate() {
        if mf.is_padding {
            // BEP-47 padding entries are virtual zero-filled slots and must never match disk files.
            matched_paths.push(None);
            per_file_ranked.push(Vec::new());
            continue;
        }
        let cands = candidates_by_size
            .get(&mf.length)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let ranked =
            ranked_candidates_for_file(&mf.relative_path, cands, &anchor_dirs, require_exact_name);
        if let Some(best) = ranked.first() {
            if let Some(parent) = best.path.parent() {
                anchor_dirs.insert(parent.to_path_buf());
            }
            matched_paths.push(Some(best.path.clone()));
            matched_files += 1;
            matched_bytes = matched_bytes.saturating_add(mf.length);
        } else if allow_missing
            && missing_bytes.saturating_add(mf.length) <= cfg.max_size_diff_bytes
        {
            missing_bytes = missing_bytes.saturating_add(mf.length);
            matched_paths.push(None);
            skipped_indices.push(idx);
        } else {
            return Err(format!(
                "no local file matching '{}' ({} bytes)",
                mf.relative_path.display(),
                mf.length
            ));
        }
        per_file_ranked.push(ranked);
    }

    if matched_files == 0 {
        return Err("no local files matched candidate torrent".into());
    }

    // A same-size file whose every piece also covers a missing file was never compared with the
    // torrent. Linked, the client would write the real bytes into the source, so skip it instead.
    // This settles in one pass: its pieces are already unprovable for the files next to it.
    if missing_bytes > 0 && !meta.pieces_v1.is_empty() && meta.piece_length > 0 {
        let provable =
            crate::injection::expected_min_verified_bytes_for_v1_partial(meta, &matched_paths);
        let mut unproven = Vec::new();
        for (idx, mf) in meta.files.iter().enumerate() {
            if matched_paths[idx].is_some() && mf.length > 0 && provable[idx] == 0 {
                unproven.push(idx);
                matched_paths[idx] = None;
                per_file_ranked[idx].clear();
                matched_files -= 1;
                matched_bytes = matched_bytes.saturating_sub(mf.length);
                missing_bytes = missing_bytes.saturating_add(mf.length);
            }
        }
        if let Some(&idx) = unproven.first() {
            let name = meta.files[idx].relative_path.display();
            if matched_bytes == 0 {
                return Err(format!(
                    "no matched file can be verified: every piece of '{name}' also covers a missing file"
                ));
            }
            if missing_bytes > cfg.max_size_diff_bytes {
                return Err(format!(
                    "'{name}' cannot be verified next to a missing file, which leaves {missing_bytes} missing bytes"
                ));
            }
            skipped_indices.extend(unproven);
            skipped_indices.sort_unstable();
        }
    }

    // Build bounded alternate plans when files have multiple same-size candidates,
    // tracking each winning plan's own provenance (source hash + primary source path).
    let primary_records: Vec<Option<&InodeRecord>> = per_file_ranked
        .iter()
        .map(|ranked| ranked.first())
        .collect();
    let compute_provenance = |records: &[Option<&InodeRecord>]| {
        let mut src_hash: Option<String> = None;
        let mut prim_path: Option<PathBuf> = None;
        for rec in records.iter().flatten() {
            if src_hash.is_none() {
                src_hash = rec.source_transfer_hash.clone();
            }
            if prim_path.is_none() || is_media_extension(&rec.path) {
                prim_path = Some(rec.path.clone());
            }
        }
        (src_hash, prim_path)
    };
    let (source_hash_opt, primary_source_path) = compute_provenance(&primary_records);
    let mut alternate_plans = Vec::new();
    let mut alternate_provenance = Vec::new();
    for (file_idx, ranked) in per_file_ranked.iter().enumerate() {
        if ranked.len() <= 1 {
            continue;
        }
        for alt in ranked.iter().skip(1) {
            if alternate_plans.len() >= MAX_ALTERNATE_PLANS {
                break;
            }
            let mut variant = matched_paths.clone();
            variant[file_idx] = Some(alt.path.clone());
            let mut variant_recs = primary_records.clone();
            variant_recs[file_idx] = Some(alt);
            alternate_provenance.push(compute_provenance(&variant_recs));
            alternate_plans.push(variant);
        }
        if alternate_plans.len() >= MAX_ALTERNATE_PLANS {
            break;
        }
    }

    Ok(MatchedFilePlan {
        matched_paths,
        alternate_plans,
        alternate_provenance,
        matched_files,
        total_files,
        matched_bytes,
        missing_bytes,
        skipped_indices,
        source_hash_opt,
        primary_source_path,
    })
}

/// Verify all pieces whose byte ranges fall strictly within matched (`Some`) files,
/// caching open `File` handles per `file_idx` so each physical file is opened at most once.
/// Returns `(verified_pieces, checked_pieces, file_open_count)`.
pub fn verify_partial_pieces_with_stats(
    meta: &TorrentMetainfo,
    matched_paths: &[Option<PathBuf>],
) -> Result<(usize, usize, usize)> {
    if meta.files.len() != matched_paths.len() || meta.pieces_v1.is_empty() {
        return Ok((0, 0, 0));
    }

    let mut spans = Vec::with_capacity(meta.files.len());
    let mut cursor = 0u64;
    for (mf, path_opt) in meta.files.iter().zip(matched_paths.iter()) {
        if mf.is_padding && path_opt.is_some() {
            return Err(MonarrError::Policy(
                "BEP-47 padding file must not map to a physical disk source".into(),
            ));
        }
        if let Some(p) = path_opt {
            let fs_meta = std::fs::metadata(p)?;
            if fs_meta.len() != mf.length {
                return Ok((0, 1, 0));
            }
        }
        let end = cursor.saturating_add(mf.length);
        spans.push((cursor, end, mf.is_padding, path_opt.as_ref()));
        cursor = end;
    }

    static ZERO_BUF: [u8; 64 * 1024] = [0u8; 64 * 1024];
    let mut open_files: Vec<Option<File>> = (0..meta.files.len()).map(|_| None).collect();
    let mut open_count = 0usize;
    let mut ok = 0usize;
    let mut checked = 0usize;
    let mut buf = vec![0u8; 64 * 1024];
    let mut hasher = Sha1::new();

    for (piece_idx, expected_hash) in meta.pieces_v1.iter().enumerate() {
        let p_start = (piece_idx as u64).saturating_mul(meta.piece_length);
        let p_end = ((piece_idx as u64).saturating_add(1))
            .saturating_mul(meta.piece_length)
            .min(meta.total_size);
        if p_start >= p_end {
            continue;
        }

        // Check without allocating per piece if all non-padding overlapping files are present.
        let mut any_overlap = false;
        let mut has_missing = false;
        for (f_start, f_end, is_padding, path_opt) in &spans {
            if *f_end > p_start && *f_start < p_end {
                any_overlap = true;
                if !*is_padding && path_opt.is_none() {
                    has_missing = true;
                    break;
                }
            } else if *f_start >= p_end {
                break;
            }
        }
        if !any_overlap || has_missing {
            continue;
        }

        hasher.reset();
        for (file_idx, (f_start, f_end, is_padding, path_opt)) in spans.iter().enumerate() {
            if *f_end <= p_start {
                continue;
            }
            if *f_start >= p_end {
                break;
            }
            let o_start = p_start.max(*f_start);
            let o_end = p_end.min(*f_end);
            let mut remaining = usize::try_from(o_end - o_start).unwrap_or(0);
            if *is_padding {
                while remaining > 0 {
                    let to_feed = remaining.min(ZERO_BUF.len());
                    hasher.update(&ZERO_BUF[..to_feed]);
                    remaining -= to_feed;
                }
                continue;
            }
            let Some(path) = path_opt else {
                continue;
            };
            if open_files[file_idx].is_none() {
                open_files[file_idx] = Some(File::open(path)?);
                open_count += 1;
            }
            let f = open_files[file_idx]
                .as_mut()
                .ok_or_else(|| MonarrError::Internal("cached file handle missing".into()))?;
            f.seek(SeekFrom::Start(o_start - *f_start))?;
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                f.read_exact(&mut buf[..to_read])?;
                hasher.update(&buf[..to_read]);
                remaining -= to_read;
            }
        }

        checked += 1;
        let digest = hasher.finalize_reset();
        if digest.as_slice() == expected_hash {
            ok += 1;
        }
    }

    Ok((ok, checked, open_count))
}

pub fn verify_partial_pieces(
    meta: &TorrentMetainfo,
    matched_paths: &[Option<PathBuf>],
) -> Result<(usize, usize)> {
    let (ok, checked, _) = verify_partial_pieces_with_stats(meta, matched_paths)?;
    Ok((ok, checked))
}

/// Build `initial_file_priorities` mapping every missing (`None`) file index to
/// `TransferFilePriority::DoNotDownload` (skip), preventing qBittorrent from
/// preallocating or downloading missing sidecars.
pub fn build_partial_file_priorities(
    matched_paths: &[Option<PathBuf>],
) -> BTreeMap<usize, TransferFilePriority> {
    let mut map = BTreeMap::new();
    for (idx, p) in matched_paths.iter().enumerate() {
        if p.is_none() {
            map.insert(idx, TransferFilePriority::DoNotDownload);
        }
    }
    map
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LinkedFileSet {
    pub created: Vec<PathBuf>,
    pub preexisting: Vec<PathBuf>,
}

/// Link matched files into `link_root`, preserving pre-existing matching links on disk and
/// recording only links newly created by this attempt so rollback never deletes pre-existing links.
pub(crate) fn link_matched_files_preserving_existing(
    link_root: &Path,
    matched_paths: &[Option<PathBuf>],
    target_paths: &[(PathBuf, u64)],
    link_type: CrossSeedLinkType,
) -> Result<LinkedFileSet> {
    if matched_paths.len() != target_paths.len() {
        return Err(MonarrError::Storage(format!(
            "matched path count ({}) != target path count ({})",
            matched_paths.len(),
            target_paths.len()
        )));
    }

    let root_existed = link_root.try_exists()?;
    if root_existed {
        let root_meta = std::fs::symlink_metadata(link_root)?;
        if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
            return Err(MonarrError::Storage(format!(
                "link root '{}' is a symlink or non-directory",
                link_root.display()
            )));
        }
    }

    if matches!(
        link_type,
        CrossSeedLinkType::HardlinkStrict | CrossSeedLinkType::Reflink
    ) {
        for src in matched_paths.iter().flatten() {
            let same_fs = StorageEngine::same_filesystem(src, link_root).map_err(|e| {
                MonarrError::Storage(format!(
                    "hardlink precheck failed for '{}': {e}",
                    src.display()
                ))
            })?;
            if !same_fs {
                return Err(MonarrError::Storage(format!(
                    "cross-filesystem {} refused (EXDEV guard): '{}' and '{}' are on different mounts — configure same-FS link_dir or explicit link_type='symlink'",
                    link_type_as_str(link_type),
                    src.display(),
                    link_root.display()
                )));
            }
        }
    }

    let mut out = LinkedFileSet::default();
    for (src_opt, (dest, expected_len)) in matched_paths.iter().zip(target_paths.iter()) {
        let Some(src) = src_opt else {
            if dest.try_exists()? {
                rollback_links(
                    &out.created,
                    link_root,
                    !root_existed && out.preexisting.is_empty(),
                );
                return Err(MonarrError::Storage(format!(
                    "unexpected file exists in skipped/padding slot '{}'",
                    dest.display()
                )));
            }
            continue;
        };
        let src_id = match StorageEngine::inspect_file(src) {
            Ok(id) => id,
            Err(e) => {
                rollback_links(
                    &out.created,
                    link_root,
                    !root_existed && out.preexisting.is_empty(),
                );
                return Err(MonarrError::Storage(format!(
                    "hardlink/inspect failed for '{}': {e}",
                    src.display()
                )));
            }
        };
        if src_id.size_bytes != *expected_len {
            rollback_links(
                &out.created,
                link_root,
                !root_existed && out.preexisting.is_empty(),
            );
            return Err(MonarrError::Storage(format!(
                "source size mismatch for '{}': expected {expected_len}, got {}",
                src.display(),
                src_id.size_bytes
            )));
        }
        if dest.try_exists()? {
            let dest_sym = std::fs::symlink_metadata(dest)?;
            if dest_sym.file_type().is_symlink() || !dest_sym.file_type().is_file() {
                rollback_links(
                    &out.created,
                    link_root,
                    !root_existed && out.preexisting.is_empty(),
                );
                return Err(MonarrError::Storage(format!(
                    "existing destination '{}' is unsafe",
                    dest.display()
                )));
            }
            let dest_id = StorageEngine::inspect_file(dest)?;
            let matches_existing = dest_id.size_bytes == *expected_len
                && match link_type {
                    CrossSeedLinkType::HardlinkStrict => {
                        dest_id.dev == src_id.dev && dest_id.ino == src_id.ino && dest_id.nlink >= 2
                    }
                    CrossSeedLinkType::Reflink => {
                        dest_id.dev == src_id.dev
                            && dest_id.size_bytes == src_id.size_bytes
                            && dest_id.nlink == 1
                    }
                    CrossSeedLinkType::Symlink => false,
                };
            if matches_existing {
                out.preexisting.push(dest.clone());
                continue;
            }
            rollback_links(
                &out.created,
                link_root,
                !root_existed && out.preexisting.is_empty(),
            );
            return Err(MonarrError::Storage(format!(
                "existing destination link identity mismatch for '{}'",
                dest.display()
            )));
        }

        if let Err(err) = StorageEngine::link_file_strict(src, dest, link_type) {
            rollback_links(
                &out.created,
                link_root,
                !root_existed && out.preexisting.is_empty(),
            );
            return Err(MonarrError::Storage(format!(
                "link failed for '{}' -> '{}': {err}",
                src.display(),
                dest.display()
            )));
        }
        out.created.push(dest.clone());
    }
    Ok(out)
}

/// Link matched files into `link_root` using `StorageEngine::link_file_strict` with
/// pre-flight cross-device (`EXDEV`) refusal and atomic rollback on any mid-link error.
pub fn link_matched_files(
    link_root: &Path,
    matched_paths: &[Option<PathBuf>],
    target_paths: &[(PathBuf, u64)],
    link_type: CrossSeedLinkType,
) -> Result<Vec<PathBuf>> {
    if matched_paths.len() != target_paths.len() {
        return Err(MonarrError::Storage(format!(
            "matched path count ({}) != target path count ({})",
            matched_paths.len(),
            target_paths.len()
        )));
    }

    let root_existed = link_root.exists();
    if matches!(
        link_type,
        CrossSeedLinkType::HardlinkStrict | CrossSeedLinkType::Reflink
    ) {
        for src in matched_paths.iter().flatten() {
            let same_fs = StorageEngine::same_filesystem(src, link_root).map_err(|e| {
                MonarrError::Storage(format!(
                    "hardlink precheck failed for '{}': {e}",
                    src.display()
                ))
            })?;
            if !same_fs {
                return Err(MonarrError::Storage(format!(
                    "cross-filesystem {} refused (EXDEV guard): '{}' and '{}' are on different mounts — configure same-FS link_dir or explicit link_type='symlink'",
                    link_type_as_str(link_type),
                    src.display(),
                    link_root.display()
                )));
            }
        }
    }

    let mut created: Vec<PathBuf> = Vec::with_capacity(matched_paths.len());
    for (src_opt, (dest, _)) in matched_paths.iter().zip(target_paths.iter()) {
        let Some(src) = src_opt else {
            continue;
        };
        if let Err(err) = StorageEngine::link_file_strict(src, dest, link_type) {
            rollback_links(&created, link_root, !root_existed);
            return Err(MonarrError::Storage(format!(
                "link failed for '{}' -> '{}': {err}",
                src.display(),
                dest.display()
            )));
        }
        created.push(dest.clone());
    }
    Ok(created)
}

pub(crate) fn rollback_links(created: &[PathBuf], link_root: &Path, remove_root: bool) {
    for dest in created.iter().rev() {
        let _ = std::fs::remove_file(dest);
        let mut cur = dest.parent();
        while let Some(dir) = cur {
            if dir == link_root || !dir.starts_with(link_root) {
                break;
            }
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            cur = dir.parent();
        }
    }
    if remove_root {
        // A concurrent writer may have populated the root after our preflight.
        let _ = std::fs::remove_dir(link_root);
    }
}

pub fn resolve_crossseed_category(cfg: &CrossSeedConfig, source_category: Option<&str>) -> String {
    if let (Some(src_cat), Some(suffix)) = (
        source_category.map(str::trim).filter(|s| !s.is_empty()),
        cfg.category_suffix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        if src_cat.ends_with(suffix) {
            return src_cat.to_string();
        }
        return format!("{src_cat}{suffix}");
    }
    cfg.category.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;

    #[tokio::test]
    async fn should_fetch_candidate_fails_closed_when_strict_snatch_db_lookup_errors() {
        let db = Database::open_in_memory().unwrap();
        // Drop tracker_snatches table to force Database::has_been_snatched to return Err.
        db.with_conn(|conn| {
            conn.execute_batch("DROP TABLE tracker_snatches;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let transfers = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = CrossSeedConfig::default();
        let cand = PreFetchCandidate {
            info_hash: Some("0123456789abcdef0123456789abcdef01234567"),
            title: "Show.S01E01.1080p.WEB-DL-NTb",
            tracker_domain: Some("broadcasthe.net"),
            // size_bytes == 0 would normally return should_fetch = true if the snatch check failed open!
            size_bytes: 0,
        };

        let decision = should_fetch_candidate(&db, &transfers, &cfg, &cand)
            .await
            .unwrap();
        assert!(
            !decision.should_fetch,
            "DB error during strict tracker snatch check must fail closed"
        );
        assert!(
            decision.reason.contains("fail-closed"),
            "unexpected reason: {}",
            decision.reason
        );
    }
}
