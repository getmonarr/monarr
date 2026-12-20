use crate::MediaManager;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, Result};
use monarr_probe::FlacTrackTags;
use monarr_storage::{FileIdentity, StorageEngine};
use serde_json::Value;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAX_OPUS_HEADER_SCAN_BYTES: u64 = 512 * 1024;
const MAX_OPUS_TAGS_COMMENTS: usize = 1024;
const MAX_OPUS_TAG_ENTRY_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioTrackFormat {
    Flac,
    Opus,
    Mp3,
}

impl AudioTrackFormat {
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension().and_then(|e| e.to_str())?;
        if ext.eq_ignore_ascii_case("flac") {
            Some(Self::Flac)
        } else if ext.eq_ignore_ascii_case("opus") {
            Some(Self::Opus)
        } else if ext.eq_ignore_ascii_case("mp3") {
            Some(Self::Mp3)
        } else {
            None
        }
    }

    const fn expected_codec_name(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Opus => "opus",
            Self::Mp3 => "mp3",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Flac => "FLAC",
            Self::Opus => "Opus",
            Self::Mp3 => "MP3",
        }
    }
}

fn clean_meta_str(node: &CatalogNode, key: &str) -> Option<String> {
    node.domain_meta
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn clean_opt_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_musicbrainz_provider(node: &CatalogNode) -> bool {
    clean_meta_str(node, "provider").is_some_and(|p| p.eq_ignore_ascii_case("musicbrainz"))
}

fn parent_edition<'a>(node: &CatalogNode, nodes: &'a [CatalogNode]) -> Option<&'a CatalogNode> {
    let parent_id = node.parent_node_id.as_deref()?.trim();
    if parent_id.is_empty() {
        return None;
    }
    nodes
        .iter()
        .find(|n| n.id == parent_id && n.node_kind == CatalogNodeKind::Edition)
}

fn positive_u32(val: Option<i32>, label: &str) -> Result<Option<u32>> {
    match val {
        None => Ok(None),
        Some(n) if n > 0 => Ok(Some(n as u32)),
        Some(n) => Err(MonarrError::Policy(format!(
            "invalid {label} position {n} for music track proof"
        ))),
    }
}

fn parse_canonical_nonzero_u32(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let val = trimmed.parse::<u32>().ok()?;
    (val > 0).then_some(val)
}

fn parse_position_tag(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if let Some((num, total)) = trimmed.split_once('/') {
        let number = parse_canonical_nonzero_u32(num)?;
        let total = parse_canonical_nonzero_u32(total)?;
        (number <= total).then_some(number)
    } else {
        parse_canonical_nonzero_u32(trimmed)
    }
}

fn parse_mbid_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(trimmed.to_ascii_lowercase())
}

fn set_unique_tag<T>(slot: &mut Option<T>, value: Option<T>) -> Option<()> {
    if slot.is_some() {
        return None;
    }
    *slot = Some(value?);
    Some(())
}

/// Extract bounded Vorbis-comment music identifiers from the second Ogg page (`OpusTags`)
/// of an already-verified Ogg/Opus file.
fn parse_opus_track_tags(path: &Path) -> std::io::Result<Option<FlacTrackTags>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_OPUS_HEADER_SCAN_BYTES)
        .read_to_end(&mut bytes)?;

    let read_ogg_page = |offset: usize| -> Option<(u8, &[u8], usize)> {
        let header = bytes.get(offset..offset + 27)?;
        if &header[..5] != b"OggS\0" {
            return None;
        }
        let flags = header[5];
        let seg_count = usize::from(header[26]);
        let table_start = offset + 27;
        let table_end = table_start.checked_add(seg_count)?;
        let seg_table = bytes.get(table_start..table_end)?;
        let payload_len: usize = seg_table.iter().map(|&n| usize::from(n)).sum();
        let payload_end = table_end.checked_add(payload_len)?;
        let payload = bytes.get(table_end..payload_end)?;
        Some((flags, payload, payload_end))
    };

    let (flags0, payload0, next_offset) = match read_ogg_page(0) {
        Some(v) => v,
        None => return Ok(None),
    };
    if (flags0 & 0x02) == 0 || !payload0.starts_with(b"OpusHead\x01") {
        return Ok(None);
    }

    let (flags1, payload1, mut next_offset) = match read_ogg_page(next_offset) {
        Some(v) => v,
        None => return Ok(None),
    };
    let mut tags_packet = payload1.to_vec();
    let mut last_flags = flags1;
    let mut page_end_continued = (last_flags & 0x01) != 0;
    // Reassemble multi-page OpusTags header packets when a page finishes with a 255-byte lace.
    // Determine continuation directly by reading the following page's header continuation flag (0x01).
    let mut pages_read = 2usize;
    let last_page_ended_full = |offset: usize| -> bool {
        bytes
            .get(offset..offset + 27)
            .and_then(|hdr| {
                let seg_count = usize::from(hdr[26]);
                if seg_count == 0 {
                    return Some(false);
                }
                bytes
                    .get(offset + 27 + seg_count - 1)
                    .map(|&last_lace| last_lace == 255)
            })
            .unwrap_or(false)
    };
    let mut prev_page_offset = {
        let (_, _, end0) = match read_ogg_page(0) {
            Some(v) => v,
            None => return Ok(None),
        };
        end0
    };
    while (last_page_ended_full(prev_page_offset) || page_end_continued)
        && pages_read < 32
        && next_offset < bytes.len()
    {
        let Some((cont_flags, cont_payload, cont_end)) = read_ogg_page(next_offset) else {
            break;
        };
        if (cont_flags & 0x01) == 0 {
            break;
        }
        if tags_packet.len().saturating_add(cont_payload.len())
            > MAX_OPUS_HEADER_SCAN_BYTES as usize
        {
            return Ok(None);
        }
        tags_packet.extend_from_slice(cont_payload);
        prev_page_offset = next_offset;
        next_offset = cont_end;
        last_flags = cont_flags;
        page_end_continued = (last_flags & 0x01) != 0;
        pages_read += 1;
    }
    let Some(mut rest) = tags_packet.strip_prefix(b"OpusTags") else {
        return Ok(None);
    };

    let Some(vendor_len_bytes) = rest.get(..4) else {
        return Ok(None);
    };
    let vendor_len = u32::from_le_bytes([
        vendor_len_bytes[0],
        vendor_len_bytes[1],
        vendor_len_bytes[2],
        vendor_len_bytes[3],
    ]) as usize;
    rest = match rest.get(4 + vendor_len..) {
        Some(r) => r,
        None => return Ok(None),
    };

    let Some(count_bytes) = rest.get(..4) else {
        return Ok(None);
    };
    let count = u32::from_le_bytes([
        count_bytes[0],
        count_bytes[1],
        count_bytes[2],
        count_bytes[3],
    ]) as usize;
    if count > MAX_OPUS_TAGS_COMMENTS {
        return Ok(None);
    }
    rest = &rest[4..];

    let mut tags = FlacTrackTags::default();
    for _ in 0..count {
        let Some(len_bytes) = rest.get(..4) else {
            return Ok(None);
        };
        let entry_len =
            u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        if entry_len == 0 {
            return Ok(None);
        }
        let Some(entry_end) = 4usize.checked_add(entry_len) else {
            return Ok(None);
        };
        let Some(entry_raw) = rest.get(4..entry_end) else {
            return Ok(None);
        };
        rest = &rest[entry_end..];
        if entry_len > MAX_OPUS_TAG_ENTRY_BYTES {
            // Skip oversized embedded artwork (METADATA_BLOCK_PICTURE) rather than rejecting valid files.
            if entry_raw
                .get(..23)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"METADATA_BLOCK_PICTURE="))
            {
                continue;
            }
            return Ok(None);
        }
        let Ok(entry_str) = std::str::from_utf8(entry_raw) else {
            return Ok(None);
        };
        if entry_str.contains('\0') {
            return Ok(None);
        }
        let Some((key, val)) = entry_str.split_once('=') else {
            return Ok(None);
        };
        let parsed = if key.eq_ignore_ascii_case("TRACKNUMBER") {
            set_unique_tag(&mut tags.track, parse_position_tag(val))
        } else if key.eq_ignore_ascii_case("DISCNUMBER") {
            set_unique_tag(&mut tags.disc, parse_position_tag(val))
        } else if key.eq_ignore_ascii_case("MUSICBRAINZ_TRACKID")
            || key.eq_ignore_ascii_case("MUSICBRAINZ_RECORDINGID")
        {
            set_unique_tag(&mut tags.recording_id, parse_mbid_tag(val))
        } else if key.eq_ignore_ascii_case("MUSICBRAINZ_ALBUMID") {
            set_unique_tag(&mut tags.release_id, parse_mbid_tag(val))
        } else if key.eq_ignore_ascii_case("MUSICBRAINZ_RELEASETRACKID") {
            set_unique_tag(&mut tags.release_track_id, parse_mbid_tag(val))
        } else {
            Some(())
        };
        if parsed.is_none() {
            return Ok(None);
        }
    }

    Ok(Some(tags))
}

fn extract_mp3_track_tags(report: &Value) -> Option<FlacTrackTags> {
    let mut tags = FlacTrackTags::default();
    let Some(tag_map) = report
        .get("format")
        .and_then(|f| f.get("tags"))
        .and_then(Value::as_object)
    else {
        return Some(tags);
    };

    if let Some(raw_track) = tag_map.get("track").and_then(Value::as_str) {
        tags.track = Some(parse_position_tag(raw_track)?);
    }
    if let Some(raw_disc) = tag_map.get("disc").and_then(Value::as_str) {
        tags.disc = Some(parse_position_tag(raw_disc)?);
    }
    Some(tags)
}

fn verify_probe_stream_matches_format(report: &Value, fmt: AudioTrackFormat) -> Result<()> {
    let streams = report
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "{} probe report missing audio stream metadata",
                fmt.label()
            ))
        })?;
    let first_stream = streams.first().ok_or_else(|| {
        MonarrError::Policy(format!(
            "{} probe report contains zero streams",
            fmt.label()
        ))
    })?;
    let codec_type = first_stream
        .get("codec_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let codec_name = first_stream
        .get("codec_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if codec_type != "audio" || codec_name != fmt.expected_codec_name() {
        return Err(MonarrError::Policy(format!(
            "{} stream codec mismatch: expected audio/{}, got {codec_type}/{codec_name}",
            fmt.label(),
            fmt.expected_codec_name()
        )));
    }
    let duration = report
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| {
            d.as_f64()
                .or_else(|| d.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .unwrap_or(0.0);
    if !duration.is_finite() || duration <= 0.0 {
        return Err(MonarrError::Policy(format!(
            "{} stream has missing or zero duration",
            fmt.label()
        )));
    }
    Ok(())
}

fn match_remote_id(
    fmt_label: &str,
    label: &str,
    expected: Option<&str>,
    actual: Option<&str>,
    require_presence: bool,
) -> Result<()> {
    match (expected, actual) {
        (Some(exp), Some(act)) if exp.eq_ignore_ascii_case(act) => Ok(()),
        (Some(_), Some(_)) => Err(MonarrError::Policy(format!(
            "{fmt_label} {label} conflicts with expected catalog identity"
        ))),
        (Some(_), None) => Err(MonarrError::Policy(format!(
            "{fmt_label} missing required {label}"
        ))),
        (None, Some(_)) => Err(MonarrError::Policy(format!(
            "{fmt_label} {label} has no matching remote catalog identity"
        ))),
        (None, None) if require_presence => Err(MonarrError::Policy(format!(
            "catalog node missing required {label} for provider-qualified acquisition"
        ))),
        (None, None) => Ok(()),
    }
}

/// Probe and verify audio stream framing and embedded tags for a `.flac`, `.opus`, or `.mp3`
/// track against the target catalog node before import, with TOCTOU revision checking.
pub(crate) async fn verify_audio_stream_and_tags_proof(
    mgr: &MediaManager,
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    source: &Path,
    require_complete_auto: bool,
) -> Result<FileIdentity> {
    let fmt = AudioTrackFormat::from_path(source).ok_or_else(|| {
        MonarrError::Policy("music track proof only supports FLAC, Opus, and MP3 files".into())
    })?;
    let fmt_label = fmt.label();

    let edition = parent_edition(node, nodes);
    let expected_recording_id = clean_meta_str(node, "recording_id");
    let expected_release_track_id = clean_meta_str(node, "foreign_track_id");
    let expected_release_id = edition.and_then(|ed| clean_meta_str(ed, "foreign_release_id"));

    let expected_track = positive_u32(node.index_number, "track")?;
    let expected_disc = positive_u32(node.secondary_index, "disc")?;

    let initial_identity = mgr.catalog_source(item.kind, source).await?;
    let permit = match mgr.admission_controller() {
        Some(admission) => Some(
            admission
                .acquire(monarr_kernel::AdmissionKind::DiskProbe)
                .await?,
        ),
        None => None,
    };

    let probe_path = source.to_path_buf();
    let download_roots = mgr.storage_download_roots();
    let ffprobe_bin = mgr.media_cfg().ffprobe_bin.clone();
    let (before, mut report_opt, middle_ok, mut tags_opt, mut after) = {
        let probe_path = probe_path.clone();
        let download_roots = download_roots.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let before = StorageEngine::catalog_source_identity(&probe_path, &download_roots)?;
            let report = monarr_probe::probe(&probe_path)?;
            let middle_ok = if report.is_none() {
                // Deferral path (e.g., cover art, >8 MiB Opus, >32 MiB MP3): verify middle frame
                // integrity before consulting bounded ffprobe asynchronously.
                monarr_probe::verify_audio_middle_frame(&probe_path).is_ok()
            } else {
                false
            };
            let tags = match fmt {
                AudioTrackFormat::Flac => monarr_probe::flac_track_tags(&probe_path)?,
                AudioTrackFormat::Opus => {
                    if report.is_some() || middle_ok {
                        parse_opus_track_tags(&probe_path)?
                    } else {
                        None
                    }
                }
                AudioTrackFormat::Mp3 => report.as_ref().and_then(extract_mp3_track_tags),
            };
            let after = StorageEngine::catalog_source_identity(&probe_path, &download_roots)?;
            Ok((before, report, middle_ok, tags, after))
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("{fmt_label} track proof task failed: {e}")))??
    };

    if report_opt.is_none() && middle_ok {
        let bin = Path::new(ffprobe_bin.trim());
        let bin_path = if bin.as_os_str().is_empty() {
            Path::new("ffprobe")
        } else {
            bin
        };
        if let Ok(out) =
            monarr_probe::ffprobe(bin_path, &probe_path, monarr_probe::Profile::Metadata).await
        {
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                    if fmt == AudioTrackFormat::Mp3 && tags_opt.is_none() {
                        tags_opt = extract_mp3_track_tags(&val);
                    }
                    report_opt = Some(val);
                }
            }
        }
        let dl_roots = download_roots.clone();
        let p = probe_path.clone();
        after = tokio::task::spawn_blocking(move || {
            StorageEngine::catalog_source_identity(&p, &dl_roots)
        })
        .await
        .map_err(|e| {
            MonarrError::Internal(format!("{fmt_label} track proof identity task failed: {e}"))
        })??;
    }
    drop(permit);

    if !initial_identity.same_revision(&before) || !before.same_revision(&after) {
        return Err(MonarrError::Policy(format!(
            "source file identity or revision changed during {fmt_label} stream and tag inspection"
        )));
    }

    let report = report_opt.ok_or_else(|| {
        MonarrError::Policy(format!(
            "{fmt_label} stream failed structural probe verification before import"
        ))
    })?;
    verify_probe_stream_matches_format(&report, fmt)?;

    let tags = tags_opt.ok_or_else(|| {
        MonarrError::Policy(format!(
            "{fmt_label} track metadata missing, malformed, or unreadable"
        ))
    })?;

    match (expected_track, tags.track) {
        (Some(exp), Some(act)) if exp == act => {}
        (Some(exp), Some(act)) => {
            return Err(MonarrError::Policy(format!(
                "{fmt_label} track number {act} conflicts with expected {exp}"
            )));
        }
        (Some(exp), None) => {
            return Err(MonarrError::Policy(format!(
                "{fmt_label} missing required track number {exp}"
            )));
        }
        (None, Some(act)) => {
            return Err(MonarrError::Policy(format!(
                "{fmt_label} track number {act} conflicts with unindexed track node"
            )));
        }
        (None, None) if require_complete_auto => {
            return Err(MonarrError::Policy(
                "catalog track missing index_number for provider-qualified acquisition".into(),
            ));
        }
        (None, None) => {}
    }

    match (expected_disc, tags.disc) {
        (Some(exp), Some(act)) if exp == act => {}
        (Some(exp), Some(act)) => {
            return Err(MonarrError::Policy(format!(
                "{fmt_label} disc number {act} conflicts with expected {exp}"
            )));
        }
        (Some(exp), None) => {
            return Err(MonarrError::Policy(format!(
                "{fmt_label} missing required disc number {exp}"
            )));
        }
        (None, Some(act)) if require_complete_auto || act != 1 => {
            return Err(MonarrError::Policy(format!(
                "{fmt_label} disc number {act} conflicts with track node without disc index"
            )));
        }
        (None, _) if require_complete_auto => {
            return Err(MonarrError::Policy(
                "catalog track missing secondary_index for provider-qualified acquisition".into(),
            ));
        }
        (None, _) => {}
    }

    let actual_recording_id = clean_opt_str(tags.recording_id.as_deref());
    let actual_release_id = clean_opt_str(tags.release_id.as_deref());
    let actual_release_track_id = clean_opt_str(tags.release_track_id.as_deref());

    let enforce_mbids = require_complete_auto
        || expected_recording_id.is_some()
        || expected_release_id.is_some()
        || expected_release_track_id.is_some()
        || actual_recording_id.is_some()
        || actual_release_id.is_some()
        || actual_release_track_id.is_some();

    if enforce_mbids {
        match_remote_id(
            fmt_label,
            "recording_id",
            expected_recording_id.as_deref(),
            actual_recording_id.as_deref(),
            require_complete_auto,
        )?;
        match_remote_id(
            fmt_label,
            "release_id",
            expected_release_id.as_deref(),
            actual_release_id.as_deref(),
            require_complete_auto,
        )?;
        match_remote_id(
            fmt_label,
            "release_track_id",
            expected_release_track_id.as_deref(),
            actual_release_track_id.as_deref(),
            require_complete_auto,
        )?;
    }

    Ok(after)
}

pub(super) async fn verify_music_track_proof(
    mgr: &MediaManager,
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    source: &Path,
    source_hash: Option<&str>,
) -> Result<Option<FileIdentity>> {
    if item.kind != MediaKind::Music || node.node_kind != CatalogNodeKind::Track {
        return Ok(None);
    }

    let edition = parent_edition(node, nodes);
    let expected_recording_id = clean_meta_str(node, "recording_id");
    let expected_release_track_id = clean_meta_str(node, "foreign_track_id");
    let expected_release_id = edition.and_then(|ed| clean_meta_str(ed, "foreign_release_id"));

    let provider_qualified =
        is_musicbrainz_provider(node) || edition.is_some_and(is_musicbrainz_provider);
    let has_foreign_identity = expected_recording_id.is_some()
        || expected_release_track_id.is_some()
        || expected_release_id.is_some();

    if !provider_qualified && !has_foreign_identity {
        return Ok(None);
    }

    let Some(fmt) = AudioTrackFormat::from_path(source) else {
        if source_hash.is_some() {
            return Err(MonarrError::Policy(
                "music track proof requires FLAC, Opus, or MP3 for automatic provider-qualified or foreign-identity acquisition"
                    .into(),
            ));
        }
        return Ok(None);
    };

    // Preserve unbound manual lossy MP3 seed imports when no automatic transfer hash is present;
    // automatic MP3 imports still fail closed without MusicBrainz stream+tag proof.
    if fmt == AudioTrackFormat::Mp3 {
        if source_hash.is_some() {
            return Err(MonarrError::Policy(
                "music track proof requires FLAC or Opus with MusicBrainz tags for automatic provider-qualified or foreign-identity acquisition"
                    .into(),
            ));
        }
        return Ok(None);
    }

    let require_complete_auto = provider_qualified && source_hash.is_some();
    let after =
        verify_audio_stream_and_tags_proof(mgr, item, node, nodes, source, require_complete_auto)
            .await?;

    Ok(Some(after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_clients::TransferRouter;
    use monarr_core::config::MediaConfig;
    use monarr_core::{EventBus, ImportMode, NodeStatus};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;

    #[tokio::test]
    async fn provider_qualified_automatic_non_flac_extension_is_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                discovery_roots: vec![std::env::temp_dir()],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Disguised Format Album".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let edition = CatalogNode {
            id: "ed-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Edition 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": "12121212-1212-1212-1212-121212121212",
            }),
            created_at: now,
            updated_at: now,
        };
        let track = CatalogNode {
            id: "track-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: Some("ed-1".into()),
            index_number: Some(1),
            secondary_index: Some(1),
            monitored: true,
            title: "Track 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-1",
                "recording_id": "34343434-3434-3434-3434-343434343434",
                "foreign_track_id": "56565656-5656-5656-5656-565656565656",
            }),
            created_at: now,
            updated_at: now,
        };
        let nodes = vec![edition, track.clone()];

        let mp3_path = root_dir.join("01 - disguised.mp3");
        std::fs::write(&mp3_path, b"ID3-fake-mp3-payload")?;

        let err = verify_music_track_proof(
            &mgr,
            &item,
            &track,
            &nodes,
            &mp3_path,
            Some("auto-source-hash"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let unqualified_track = CatalogNode {
            parent_node_id: None,
            domain_meta: serde_json::json!({}),
            ..track
        };
        let unqualified_res = verify_music_track_proof(
            &mgr,
            &item,
            &unqualified_track,
            std::slice::from_ref(&unqualified_track),
            &mp3_path,
            None,
        )
        .await?;
        assert!(unqualified_res.is_none());

        Ok(())
    }

    #[test]
    fn match_remote_id_errors_do_not_echo_ids_and_distinguish_reasons() {
        let exp = "expected-secret-id";
        let act = "actual-secret-id";

        let conflict =
            match_remote_id("FLAC", "recording_id", Some(exp), Some(act), true).unwrap_err();
        let missing = match_remote_id("FLAC", "recording_id", Some(exp), None, true).unwrap_err();
        let unexpected =
            match_remote_id("FLAC", "recording_id", None, Some(act), true).unwrap_err();

        let conflict_msg = conflict.to_string();
        let missing_msg = missing.to_string();
        let unexpected_msg = unexpected.to_string();

        assert!(!conflict_msg.contains(exp) && !conflict_msg.contains(act));
        assert!(!missing_msg.contains(exp));
        assert!(!unexpected_msg.contains(act));
        assert_ne!(conflict_msg, missing_msg);
        assert_ne!(conflict_msg, unexpected_msg);
        assert_ne!(missing_msg, unexpected_msg);
    }

    fn ogg_crc(data: &[u8]) -> u32 {
        const TABLE: [u32; 256] = {
            let mut table = [0u32; 256];
            let mut i = 0;
            while i < 256 {
                let mut word = (i as u32) << 24;
                let mut bit = 0;
                while bit < 8 {
                    word = (word << 1) ^ if word >> 31 != 0 { 0x04c1_1db7 } else { 0 };
                    bit += 1;
                }
                table[i] = word;
                i += 1;
            }
            table
        };
        data.iter().fold(0u32, |v, &b| {
            (v << 8) ^ TABLE[((v >> 24) as u8 ^ b) as usize]
        })
    }

    fn build_ogg_page(flags: u8, seq: u32, granule: u64, packet: &[u8]) -> Vec<u8> {
        let mut data = b"OggS\0".to_vec();
        data.push(flags);
        data.extend_from_slice(&granule.to_le_bytes());
        data.extend_from_slice(&42u32.to_le_bytes());
        data.extend_from_slice(&seq.to_le_bytes());
        data.extend_from_slice(&[0u8; 4]);
        let mut segments = Vec::new();
        let mut rem = packet.len();
        while rem >= 255 {
            segments.push(255u8);
            rem -= 255;
        }
        segments.push(rem as u8);
        data.push(segments.len() as u8);
        data.extend_from_slice(&segments);
        data.extend_from_slice(packet);
        let sum = ogg_crc(&data);
        data[22..26].copy_from_slice(&sum.to_le_bytes());
        data
    }

    fn build_valid_opus(tags: &[(&str, &str)]) -> Vec<u8> {
        let mut out = build_ogg_page(2, 0, 0, b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0");
        let mut opus_tags = b"OpusTags".to_vec();
        opus_tags.extend_from_slice(&0u32.to_le_bytes()); // vendor len
        opus_tags.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for (k, v) in tags {
            let entry = format!("{k}={v}");
            opus_tags.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            opus_tags.extend_from_slice(entry.as_bytes());
        }
        out.extend_from_slice(&build_ogg_page(0, 1, 0, &opus_tags));
        let silence = b"\xf8\xff\xfe";
        out.extend_from_slice(&build_ogg_page(0, 2, 960, silence));
        out.extend_from_slice(&build_ogg_page(4, 3, 1752, silence));
        out
    }

    fn encode_syncsafe_u32(val: usize) -> [u8; 4] {
        [
            ((val >> 21) & 0x7f) as u8,
            ((val >> 14) & 0x7f) as u8,
            ((val >> 7) & 0x7f) as u8,
            (val & 0x7f) as u8,
        ]
    }

    fn build_valid_mp3(track: Option<&str>, disc: Option<&str>) -> Vec<u8> {
        let mut frames_body = Vec::new();
        for (id, val_opt) in [(b"TRCK", track), (b"TPOS", disc)] {
            if let Some(val) = val_opt {
                let mut payload = vec![3u8]; // UTF-8 encoding for ID3v2.4
                payload.extend_from_slice(val.as_bytes());
                frames_body.extend_from_slice(id);
                frames_body.extend_from_slice(&encode_syncsafe_u32(payload.len()));
                frames_body.extend_from_slice(&[0u8, 0u8]);
                frames_body.extend_from_slice(&payload);
            }
        }
        let mut out = Vec::new();
        if !frames_body.is_empty() {
            out.extend_from_slice(b"ID3\x04\x00\x00");
            out.extend_from_slice(&encode_syncsafe_u32(frames_body.len()));
            out.extend_from_slice(&frames_body);
        }
        let mut packet = [0u8; 384];
        packet[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x00]);
        for _ in 0..6 {
            out.extend_from_slice(&packet);
        }
        out
    }

    fn build_valid_flac(tags: &[(&str, &str)]) -> Vec<u8> {
        const SILENCE: &[u8] = b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
            kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";
        let mut bytes = SILENCE.to_vec();
        if tags.is_empty() {
            return bytes;
        }
        bytes[4] = 0;
        let mut comment_block = Vec::new();
        comment_block.extend_from_slice(&0u32.to_le_bytes());
        comment_block.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for (k, v) in tags {
            let entry = format!("{k}={v}");
            comment_block.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comment_block.extend_from_slice(entry.as_bytes());
        }
        let len = comment_block.len() as u32;
        let header = [
            0x84,
            ((len >> 16) & 0xff) as u8,
            ((len >> 8) & 0xff) as u8,
            (len & 0xff) as u8,
        ];
        bytes.splice(42..42, header.into_iter().chain(comment_block));
        bytes
    }

    #[tokio::test]
    async fn opus_provider_qualified_stream_and_tag_proof_validates_mbids_and_rejects_mismatch(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                discovery_roots: vec![std::env::temp_dir()],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;
        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Opus Edition Artist".into(),
                year: Some(2025),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let release_id = "11111111-1111-1111-1111-111111111111";
        let rec_id = "22222222-2222-2222-2222-222222222222";
        let trk_id = "33333333-3333-3333-3333-333333333333";
        let edition = CatalogNode {
            id: "ed-opus".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Opus 2CD".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": release_id,
            }),
            created_at: now,
            updated_at: now,
        };
        let track = CatalogNode {
            id: "trk-d2-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: Some("ed-opus".into()),
            index_number: Some(1),
            secondary_index: Some(2),
            monitored: true,
            title: "Disc 2 Track 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-opus",
                "recording_id": rec_id,
                "foreign_track_id": trk_id,
            }),
            created_at: now,
            updated_at: now,
        };
        let nodes = vec![edition, track.clone()];

        let good_opus = root_dir.join("01 - good.opus");
        std::fs::write(
            &good_opus,
            build_valid_opus(&[
                ("TITLE", "Disc 2 Track 1"),
                ("TRACKNUMBER", "1/10"),
                ("DISCNUMBER", "2/2"),
                ("MUSICBRAINZ_RECORDINGID", rec_id),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", trk_id),
            ]),
        )?;
        let proved = verify_music_track_proof(
            &mgr,
            &item,
            &track,
            &nodes,
            &good_opus,
            Some("auto-opus-hash"),
        )
        .await?;
        assert!(proved.is_some());

        // Wrong disc number fails closed.
        let wrong_disc = root_dir.join("01 - wrong-disc.opus");
        std::fs::write(
            &wrong_disc,
            build_valid_opus(&[
                ("TRACKNUMBER", "1/10"),
                ("DISCNUMBER", "1/2"),
                ("MUSICBRAINZ_RECORDINGID", rec_id),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", trk_id),
            ]),
        )?;
        assert!(matches!(
            verify_music_track_proof(
                &mgr,
                &item,
                &track,
                &nodes,
                &wrong_disc,
                Some("auto-opus-hash"),
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Disguised MP3 bytes renamed `.opus` fail closed on codec/magic check.
        let disguised = root_dir.join("01 - disguised.opus");
        std::fs::write(&disguised, build_valid_mp3(Some("1"), Some("2")))?;
        assert!(matches!(
            verify_music_track_proof(
                &mgr,
                &item,
                &track,
                &nodes,
                &disguised,
                Some("auto-opus-hash"),
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn mp3_and_flac_stream_and_tag_proof_validate_positions_and_reject_disguised_bytes(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                discovery_roots: vec![std::env::temp_dir()],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;
        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Stream Proof Artist".into(),
                year: Some(2025),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let track = CatalogNode {
            id: "trk-d2-3".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: Some("ed-1".into()),
            index_number: Some(3),
            secondary_index: Some(2),
            monitored: true,
            title: "Track 3".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "edition_id": "ed-1" }),
            created_at: now,
            updated_at: now,
        };
        let nodes = vec![track.clone()];

        let good_mp3 = root_dir.join("03 - valid.mp3");
        std::fs::write(&good_mp3, build_valid_mp3(Some("3/10"), Some("2/2")))?;
        assert!(
            verify_audio_stream_and_tags_proof(&mgr, &item, &track, &nodes, &good_mp3, false,)
                .await
                .is_ok()
        );

        // Conflicting ID3 track tag rejected.
        let wrong_mp3 = root_dir.join("03 - wrong-track.mp3");
        std::fs::write(&wrong_mp3, build_valid_mp3(Some("4/10"), Some("2/2")))?;
        assert!(matches!(
            verify_audio_stream_and_tags_proof(&mgr, &item, &track, &nodes, &wrong_mp3, false,)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Valid FLAC stream disguised with `.mp3` extension fails closed.
        let flac_as_mp3 = root_dir.join("03 - flac-in-mp3.mp3");
        std::fs::write(
            &flac_as_mp3,
            build_valid_flac(&[("TRACKNUMBER", "3"), ("DISCNUMBER", "2")]),
        )?;
        assert!(matches!(
            verify_audio_stream_and_tags_proof(&mgr, &item, &track, &nodes, &flac_as_mp3, false,)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Valid FLAC with matching tags passes stream + tag proof; MP3 bytes named `.flac` fail.
        let good_flac = root_dir.join("03 - valid.flac");
        std::fs::write(
            &good_flac,
            build_valid_flac(&[("TRACKNUMBER", "3"), ("DISCNUMBER", "2")]),
        )?;
        assert!(
            verify_audio_stream_and_tags_proof(&mgr, &item, &track, &nodes, &good_flac, false,)
                .await
                .is_ok()
        );

        let mp3_as_flac = root_dir.join("03 - mp3-in-flac.flac");
        std::fs::write(&mp3_as_flac, build_valid_mp3(Some("3"), Some("2")))?;
        assert!(matches!(
            verify_audio_stream_and_tags_proof(&mgr, &item, &track, &nodes, &mp3_as_flac, false,)
                .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }
}
