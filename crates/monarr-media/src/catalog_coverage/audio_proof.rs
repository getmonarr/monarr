use crate::MediaManager;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, Result};
use monarr_storage::FileIdentity;
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub(super) struct AudioPartEvidence<'a> {
    pub track: Option<u32>,
    pub total_tracks: Option<u32>,
    pub album: Option<&'a str>,
    pub language: Option<&'a str>,
    pub narrator: Option<&'a str>,
    pub duration_ms: u64,
}

pub(super) fn validate_optional_meta_str(
    node: &CatalogNode,
    key: &str,
    label: &str,
) -> Result<Option<String>> {
    match node.domain_meta.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(MonarrError::Policy(format!(
                    "empty {label} metadata on audiobook node '{}'",
                    node.id
                )))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(MonarrError::Policy(format!(
            "ambiguous {label} metadata on audiobook node '{}'",
            node.id
        ))),
    }
}

pub(super) fn validate_optional_meta_bool(
    node: &CatalogNode,
    key: &str,
    label: &str,
) -> Result<Option<bool>> {
    match node.domain_meta.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(MonarrError::Policy(format!(
            "ambiguous {label} metadata on audiobook node '{}'",
            node.id
        ))),
    }
}

pub(super) fn clean_opt_str(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn is_supported_audiobook_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3") || ext.eq_ignore_ascii_case("m4b"))
}

pub(super) fn positive_u32(val: Option<i32>, label: &str) -> Result<Option<u32>> {
    match val {
        None => Ok(None),
        Some(n) if n > 0 => Ok(Some(n as u32)),
        Some(n) => Err(MonarrError::Policy(format!(
            "invalid {label} position {n} for audiobook part proof"
        ))),
    }
}

pub(super) fn bind_chapter_and_edition<'a>(
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &'a [CatalogNode],
) -> Result<(&'a CatalogNode, Vec<&'a CatalogNode>)> {
    if node.catalog_item_id != item.id {
        return Err(MonarrError::Policy(
            "audiobook chapter belongs to a different catalog item".into(),
        ));
    }
    if node.node_kind != CatalogNodeKind::Chapter {
        return Err(MonarrError::Policy(
            "audiobook occurrence must target a Chapter node".into(),
        ));
    }
    let parent_id = node
        .parent_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MonarrError::Policy("audiobook chapter missing parent edition binding".into())
        })?;

    let edition = nodes
        .iter()
        .find(|n| {
            n.id == parent_id
                && n.catalog_item_id == item.id
                && n.node_kind == CatalogNodeKind::Edition
        })
        .ok_or_else(|| {
            MonarrError::Policy("audiobook chapter parent does not resolve to an Edition".into())
        })?;

    if let Some(meta_edition_id) = validate_optional_meta_str(node, "edition_id", "edition_id")? {
        if meta_edition_id != edition.id {
            return Err(MonarrError::Policy(
                "audiobook chapter edition_id metadata conflicts with parent edition".into(),
            ));
        }
    }
    if let Some(ed_meta_id) = validate_optional_meta_str(edition, "edition_id", "edition_id")? {
        if ed_meta_id != edition.id {
            return Err(MonarrError::Policy(
                "audiobook edition edition_id metadata conflicts with edition node".into(),
            ));
        }
    }

    // Count all sibling chapters under the same edition, including unmonitored ones,
    // so partial monitoring does not distort multipart total_tracks checks.
    let siblings: Vec<&CatalogNode> = nodes
        .iter()
        .filter(|n| {
            n.catalog_item_id == item.id
                && n.node_kind == CatalogNodeKind::Chapter
                && n.parent_node_id.as_deref().map(str::trim) == Some(edition.id.as_str())
        })
        .collect();

    if !siblings.iter().any(|n| n.id == node.id) {
        return Err(MonarrError::Policy(
            "audiobook chapter is not bound to the resolved edition".into(),
        ));
    }

    Ok((edition, siblings))
}

pub(super) fn normalize_title_tokens(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

pub(super) fn normalize_iso_language(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let primary = trimmed
        .split(['-', '_'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_ascii_lowercase();

    let canonical = match primary.as_str() {
        "und" | "undetermined" => "und",
        "en" | "eng" | "english" => "en",
        "es" | "spa" | "spanish" => "es",
        "fr" | "fra" | "fre" | "french" => "fr",
        "de" | "deu" | "ger" | "german" => "de",
        "it" | "ita" | "italian" => "it",
        "pt" | "por" | "portuguese" => "pt",
        "ru" | "rus" | "russian" => "ru",
        "ja" | "jpn" | "jp" | "japanese" => "ja",
        "zh" | "zho" | "chi" | "chinese" => "zh",
        "ko" | "kor" | "korean" => "ko",
        "ar" | "ara" | "arabic" => "ar",
        "nl" | "nld" | "dut" | "dutch" => "nl",
        "pl" | "pol" | "polish" => "pl",
        "sv" | "swe" | "swedish" => "sv",
        "no" | "nor" | "nob" | "nno" | "norwegian" => "no",
        "da" | "dan" | "danish" => "da",
        "fi" | "fin" | "finnish" => "fi",
        "cs" | "cze" | "ces" | "czech" => "cs",
        "tr" | "tur" | "turkish" => "tr",
        "el" | "gre" | "ell" | "greek" => "el",
        "he" | "heb" | "iw" | "hebrew" => "he",
        "hi" | "hin" | "hindi" => "hi",
        "uk" | "ukr" | "ukrainian" => "uk",
        "hu" | "hun" | "hungarian" => "hu",
        "ro" | "ron" | "rum" | "romanian" => "ro",
        "th" | "tha" | "thai" => "th",
        "vi" | "vie" | "vietnamese" => "vi",
        "id" | "ind" | "in" | "indonesian" => "id",
        "ca" | "cat" | "catalan" => "ca",
        "bg" | "bul" | "bulgarian" => "bg",
        "hr" | "hrv" | "scr" | "croatian" => "hr",
        "sk" | "slk" | "slo" | "slovak" => "sk",
        "sl" | "slv" | "slovenian" => "sl",
        "sr" | "srp" | "scc" | "serbian" => "sr",
        other
            if (2..=3).contains(&other.len()) && other.bytes().all(|b| b.is_ascii_lowercase()) =>
        {
            return Some(other.to_string());
        }
        _ => return None,
    };
    Some(canonical.to_string())
}

pub(super) fn validate_audio_part_evidence(
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    evidence: AudioPartEvidence<'_>,
) -> Result<()> {
    let (edition, siblings) = bind_chapter_and_edition(item, node, nodes)?;

    if evidence.duration_ms == 0 {
        return Err(MonarrError::Policy(
            "audiobook part has zero duration".into(),
        ));
    }

    let expected_track = positive_u32(node.index_number, "chapter")?;
    let sibling_count = u32::try_from(siblings.len())
        .map_err(|_| MonarrError::Policy("too many audiobook chapter siblings".into()))?;
    let is_multipart = sibling_count > 1;

    if let Some(total) = evidence.total_tracks {
        if total == 0 {
            return Err(MonarrError::Policy(
                "audiobook part has invalid zero total_tracks".into(),
            ));
        }
        if total != sibling_count {
            return Err(MonarrError::Policy(format!(
                "audiobook total_tracks {total} conflicts with edition chapter count {sibling_count}"
            )));
        }
    }

    if let Some(track) = evidence.track {
        if track == 0 {
            return Err(MonarrError::Policy(
                "audiobook part has invalid zero track number".into(),
            ));
        }
        if let Some(total) = evidence.total_tracks {
            if track > total {
                return Err(MonarrError::Policy(
                    "audiobook track number exceeds total_tracks".into(),
                ));
            }
        }
    }

    if is_multipart {
        let exp = expected_track.ok_or_else(|| {
            MonarrError::Policy("multipart audiobook chapter missing index_number".into())
        })?;
        let act = evidence.track.ok_or_else(|| {
            MonarrError::Policy(format!(
                "multipart audiobook part missing required track number {exp}"
            ))
        })?;
        if act != exp {
            return Err(MonarrError::Policy(format!(
                "audiobook track number {act} conflicts with expected chapter {exp}"
            )));
        }
    } else if let Some(act) = evidence.track {
        match expected_track {
            Some(exp) if act != exp => {
                return Err(MonarrError::Policy(format!(
                    "audiobook track number {act} conflicts with expected chapter {exp}"
                )));
            }
            None if act != 1 => {
                return Err(MonarrError::Policy(format!(
                    "audiobook track number {act} conflicts with unindexed single-part chapter"
                )));
            }
            _ => {}
        }
    }

    if let Some(actual_album) = clean_opt_str(evidence.album) {
        let actual_tokens = normalize_title_tokens(actual_album);
        if !actual_tokens.is_empty() {
            let item_tokens = normalize_title_tokens(&item.title);
            let edition_tokens = normalize_title_tokens(&edition.title);
            let matches_item = !item_tokens.is_empty() && actual_tokens == item_tokens;
            let matches_edition = !edition_tokens.is_empty() && actual_tokens == edition_tokens;
            if !matches_item && !matches_edition {
                return Err(MonarrError::Policy(
                    "audiobook album metadata conflicts with expected title or edition".into(),
                ));
            }
        }
    }

    let node_lang = validate_optional_meta_str(node, "language", "language")?
        .and_then(|s| normalize_iso_language(&s));
    let edition_lang = validate_optional_meta_str(edition, "language", "language")?
        .and_then(|s| normalize_iso_language(&s));
    if let (Some(nl), Some(el)) = (node_lang.as_deref(), edition_lang.as_deref()) {
        if nl != "und" && el != "und" && nl != el {
            return Err(MonarrError::Policy(
                "audiobook chapter language metadata conflicts with edition language".into(),
            ));
        }
    }
    let expected_lang = node_lang
        .filter(|l| l != "und")
        .or_else(|| edition_lang.filter(|l| l != "und"));

    if let (Some(exp), Some(raw_actual)) = (expected_lang, clean_opt_str(evidence.language)) {
        if let Some(actual) = normalize_iso_language(raw_actual) {
            if actual != "und" && actual != exp {
                return Err(MonarrError::Policy(
                    "audiobook language metadata conflicts with expected catalog language".into(),
                ));
            }
        }
    }

    let node_narrator = validate_optional_meta_str(node, "narrator", "narrator")?;
    let edition_narrator = validate_optional_meta_str(edition, "narrator", "narrator")?;
    if let (Some(nn), Some(en)) = (node_narrator.as_deref(), edition_narrator.as_deref()) {
        if normalize_title_tokens(nn) != normalize_title_tokens(en) {
            return Err(MonarrError::Policy(
                "audiobook chapter narrator metadata conflicts with edition narrator".into(),
            ));
        }
    }
    let expected_narrator = node_narrator.or(edition_narrator);
    if let (Some(exp), Some(act)) = (
        expected_narrator.as_deref(),
        clean_opt_str(evidence.narrator),
    ) {
        let exp_tokens = normalize_title_tokens(exp);
        let act_tokens = normalize_title_tokens(act);
        if !exp_tokens.is_empty() && act_tokens != exp_tokens {
            return Err(MonarrError::Policy(
                "audiobook narrator metadata conflicts with expected narrator".into(),
            ));
        }
    }

    let node_abridged = validate_optional_meta_bool(node, "abridged", "abridged")?;
    let edition_abridged = validate_optional_meta_bool(edition, "abridged", "abridged")?;
    if let (Some(na), Some(ea)) = (node_abridged, edition_abridged) {
        if na != ea {
            return Err(MonarrError::Policy(
                "audiobook chapter abridged metadata conflicts with edition".into(),
            ));
        }
    }

    Ok(())
}

/// Inspect an audiobook file using bounded FFprobe/FFmpeg decode and source-identity checks.
pub(super) async fn inspect_audio_part_bounded(
    mgr: &MediaManager,
    kind: MediaKind,
    source: &Path,
    source_hash: Option<&str>,
) -> Result<Option<(monarr_probe::audio_part::AudioPartProof, FileIdentity)>> {
    let Some((ffprobe, ffmpeg, cancel)) = mgr.audio_validation_tools() else {
        if mgr.requires_reader_validator() || source_hash.is_some() {
            return Err(MonarrError::Policy(
                "audiobook validation tools unavailable; holding import".into(),
            ));
        }
        return Ok(None);
    };

    if cancel.is_cancelled() {
        return Err(MonarrError::Policy("audiobook validation cancelled".into()));
    }

    let initial_identity = mgr.catalog_source(kind, source).await?;
    let permit = match mgr.admission_controller() {
        Some(admission) => Some(tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(MonarrError::Policy(
                    "audiobook validation cancelled".into(),
                ));
            }
            res = admission.acquire(monarr_kernel::AdmissionKind::OfflineTranscode) => res?,
        }),
        None => None,
    };

    let before = mgr.catalog_source(kind, source).await?;
    if !initial_identity.same_revision(&before) {
        return Err(MonarrError::Policy(
            "source file identity or revision changed before audiobook inspection".into(),
        ));
    }

    let proof = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(MonarrError::Policy(
                "audiobook validation cancelled".into(),
            ));
        }
        res = monarr_probe::audio_part::inspect_audio_part(&ffprobe, &ffmpeg, source) => {
            res.map_err(|e| MonarrError::Policy(format!("audiobook inspection failed: {e}")))?
        }
    };
    drop(permit);

    let after = mgr.catalog_source(kind, source).await?;
    if !before.same_revision(&after) {
        return Err(MonarrError::Policy(
            "source file identity or revision changed during audiobook inspection".into(),
        ));
    }

    Ok(Some((proof, after)))
}

fn validate_optional_meta_u64(node: &CatalogNode, key: &str, label: &str) -> Result<Option<u64>> {
    match node.domain_meta.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let val = n.as_u64().filter(|&v| v > 0).ok_or_else(|| {
                MonarrError::Policy(format!(
                    "invalid {label} metadata on audiobook node '{}'",
                    node.id
                ))
            })?;
            Ok(Some(val))
        }
        Some(_) => Err(MonarrError::Policy(format!(
            "ambiguous {label} metadata on audiobook node '{}'",
            node.id
        ))),
    }
}

fn resolve_consistent_u64_bound(
    edition: &CatalogNode,
    node: &CatalogNode,
    key: &str,
    label: &str,
) -> Result<Option<u64>> {
    let node_val = validate_optional_meta_u64(node, key, label)?;
    let ed_val = validate_optional_meta_u64(edition, key, label)?;
    match (node_val, ed_val) {
        (Some(nv), Some(ev)) if nv != ev => Err(MonarrError::Policy(format!(
            "audiobook chapter {label} metadata conflicts with edition"
        ))),
        (Some(v), _) | (None, Some(v)) => Ok(Some(v)),
        (None, None) => Ok(None),
    }
}

/// Enforce chapter count, duration bounds, and edition/format slot separation (M4B vs MP3
/// vs ebook) on a verified audiobook part.
pub(super) fn validate_audio_chapter_and_duration_bounds(
    edition: &CatalogNode,
    node: &CatalogNode,
    source: &Path,
    duration_ms: u64,
    chapters: usize,
) -> Result<()> {
    if duration_ms == 0 {
        return Err(MonarrError::Policy(
            "audiobook part has zero duration".into(),
        ));
    }

    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let is_m4b = ext == "m4b";
    let is_mp3 = ext == "mp3";
    if !is_m4b && !is_mp3 {
        return Err(MonarrError::Policy(
            "audiobook proof only supports MP3 and M4B files".into(),
        ));
    }

    let node_fmt = validate_optional_meta_str(node, "format", "format")?;
    let ed_fmt = validate_optional_meta_str(edition, "format", "format")?;
    if let (Some(nf), Some(ef)) = (node_fmt.as_deref(), ed_fmt.as_deref()) {
        if !nf.eq_ignore_ascii_case(ef) {
            return Err(MonarrError::Policy(
                "audiobook chapter format metadata conflicts with edition format".into(),
            ));
        }
    }
    if let Some(expected_fmt) = node_fmt.or(ed_fmt) {
        match expected_fmt.trim().to_ascii_lowercase().as_str() {
            "epub" | "pdf" | "cbz" | "cbr" => {
                return Err(MonarrError::Policy(
                    "audiobook edition cannot accept non-audio format slot".into(),
                ));
            }
            "m4b" if !is_m4b => {
                return Err(MonarrError::Policy(
                    "M4B audiobook edition slot rejects non-M4B source file".into(),
                ));
            }
            "mp3" | "multipart_mp3" | "multipart-mp3" if !is_mp3 => {
                return Err(MonarrError::Policy(
                    "multi-file MP3 audiobook edition slot rejects non-MP3 source file".into(),
                ));
            }
            _ => {}
        }
    }

    if let Some(expected_chapters) =
        resolve_consistent_u64_bound(edition, node, "expected_chapters", "expected_chapters")?
    {
        if chapters as u64 != expected_chapters {
            return Err(MonarrError::Policy(format!(
                "audiobook chapter count {chapters} conflicts with expected {expected_chapters}"
            )));
        }
    }

    let node_require_chapters =
        validate_optional_meta_bool(node, "require_chapters", "require_chapters")?;
    let edition_require_chapters =
        validate_optional_meta_bool(edition, "require_chapters", "require_chapters")?;
    if let (Some(nr), Some(er)) = (node_require_chapters, edition_require_chapters) {
        if nr != er {
            return Err(MonarrError::Policy(
                "audiobook chapter require_chapters metadata conflicts with edition".into(),
            ));
        }
    }
    let require_chapters = node_require_chapters
        .or(edition_require_chapters)
        .unwrap_or(false);
    if require_chapters && chapters == 0 {
        return Err(MonarrError::Policy(
            "audiobook stream missing required embedded chapter table".into(),
        ));
    }

    if let Some(min_ms) =
        resolve_consistent_u64_bound(edition, node, "min_duration_ms", "min_duration_ms")?
    {
        if duration_ms < min_ms {
            return Err(MonarrError::Policy(format!(
                "audiobook duration {duration_ms}ms is below minimum expected {min_ms}ms"
            )));
        }
    }

    if let Some(max_ms) =
        resolve_consistent_u64_bound(edition, node, "max_duration_ms", "max_duration_ms")?
    {
        if duration_ms > max_ms {
            return Err(MonarrError::Policy(format!(
                "audiobook duration {duration_ms}ms exceeds maximum expected {max_ms}ms"
            )));
        }
    }

    Ok(())
}

pub(super) async fn verify_audiobook_part_proof(
    mgr: &MediaManager,
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    source: &Path,
    source_hash: Option<&str>,
) -> Result<Option<FileIdentity>> {
    if item.kind != MediaKind::Audiobook {
        return Ok(None);
    }
    if node.node_kind != CatalogNodeKind::Chapter {
        return Err(MonarrError::Policy(
            "audiobook occurrence must target a Chapter node".into(),
        ));
    }

    if mgr.audio_validation_tools().is_some() && !is_supported_audiobook_path(source) {
        return Err(MonarrError::Policy(
            "audiobook proof only supports MP3 and M4B files".into(),
        ));
    }

    let (edition, _) = bind_chapter_and_edition(item, node, nodes)?;

    let Some((proof, after)) =
        inspect_audio_part_bounded(mgr, item.kind, source, source_hash).await?
    else {
        return Ok(None);
    };

    validate_audio_part_evidence(
        item,
        node,
        nodes,
        AudioPartEvidence {
            track: proof.track,
            total_tracks: proof.total_tracks,
            album: proof.album.as_deref(),
            language: proof.language.as_deref(),
            narrator: proof.narrator.as_deref(),
            duration_ms: proof.duration_ms,
        },
    )?;

    validate_audio_chapter_and_duration_bounds(
        edition,
        node,
        source,
        proof.duration_ms,
        proof.chapters,
    )?;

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
    use monarr_kernel::SharedAdmissionController;
    use monarr_storage::StorageEngine;
    use std::path::PathBuf;

    fn sample_item(title: &str) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: "book-1".into(),
            kind: MediaKind::Audiobook,
            title: title.into(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/tmp/audiobooks"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_edition(id: &str, title: &str, lang: Option<&str>) -> CatalogNode {
        let now = Utc::now();
        let domain_meta = match lang {
            Some(l) => serde_json::json!({"language": l}),
            None => serde_json::json!({}),
        };
        CatalogNode {
            id: id.into(),
            catalog_item_id: "book-1".into(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: title.into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta,
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_chapter(
        id: &str,
        edition_id: Option<&str>,
        index_number: Option<i32>,
        monitored: bool,
        lang: Option<&str>,
    ) -> CatalogNode {
        let now = Utc::now();
        let domain_meta = match lang {
            Some(l) => serde_json::json!({"language": l}),
            None => serde_json::json!({}),
        };
        CatalogNode {
            id: id.into(),
            catalog_item_id: "book-1".into(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: edition_id.map(str::to_owned),
            index_number,
            secondary_index: None,
            monitored,
            title: format!("Part {}", index_number.unwrap_or(0)),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn iso_language_normalization_handles_codes_locales_and_und() {
        assert_eq!(normalize_iso_language("en"), Some("en".into()));
        assert_eq!(normalize_iso_language("ENG"), Some("en".into()));
        assert_eq!(normalize_iso_language("en-US"), Some("en".into()));
        assert_eq!(normalize_iso_language("pt_BR"), Some("pt".into()));
        assert_eq!(normalize_iso_language("fre"), Some("fr".into()));
        assert_eq!(normalize_iso_language("fra"), Some("fr".into()));
        assert_eq!(normalize_iso_language("jp"), Some("ja".into()));
        assert_eq!(normalize_iso_language("jpn"), Some("ja".into()));
        assert_eq!(normalize_iso_language("und"), Some("und".into()));
        assert_eq!(normalize_iso_language("UNDETERMINED"), Some("und".into()));
        assert_eq!(normalize_iso_language("   "), None);
    }

    #[test]
    fn audio_proof_requires_exact_chapter_and_edition_binding() {
        let item = sample_item("Dune");
        let edition = sample_edition("ed-1", "Unabridged", Some("en"));
        let unbound = sample_chapter("ch-1", None, Some(1), true, Some("en"));
        let wrong_parent = sample_chapter("ch-1", Some("ed-missing"), Some(1), true, Some("en"));
        let mut conflicting_meta = sample_chapter("ch-1", Some("ed-1"), Some(1), true, Some("en"));
        conflicting_meta.domain_meta =
            serde_json::json!({"edition_id": "ed-other", "language": "en"});

        let ev = AudioPartEvidence {
            track: Some(1),
            total_tracks: Some(1),
            album: Some("Dune"),
            language: Some("eng"),
            narrator: None,
            duration_ms: 1000,
        };

        assert!(matches!(
            validate_audio_part_evidence(&item, &unbound, &[edition.clone(), unbound.clone()], ev),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &wrong_parent,
                &[edition.clone(), wrong_parent.clone()],
                ev
            ),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &conflicting_meta,
                &[edition.clone(), conflicting_meta.clone()],
                ev
            ),
            Err(MonarrError::Policy(_))
        ));
    }

    #[test]
    fn audio_proof_multipart_validates_track_and_all_siblings_including_unmonitored() {
        let item = sample_item("Foundation");
        let edition = sample_edition("ed-1", "Standard Edition", Some("en"));
        let ch1 = sample_chapter("ch-1", Some("ed-1"), Some(1), true, Some("en"));
        let ch2 = sample_chapter("ch-2", Some("ed-1"), Some(2), true, Some("en"));
        // Unmonitored 3rd sibling must still count toward total_tracks.
        let ch3 = sample_chapter("ch-3", Some("ed-1"), Some(3), false, Some("en"));
        let nodes = vec![edition, ch1, ch2.clone(), ch3];

        assert!(validate_audio_part_evidence(
            &item,
            &ch2,
            &nodes,
            AudioPartEvidence {
                track: Some(2),
                total_tracks: Some(3),
                album: Some("Foundation"),
                language: Some("eng"),
                narrator: None,
                duration_ms: 60_000,
            }
        )
        .is_ok());

        // Reject total_tracks matching only monitored count (2) instead of all siblings (3).
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch2,
                &nodes,
                AudioPartEvidence {
                    track: Some(2),
                    total_tracks: Some(2),
                    album: Some("Foundation"),
                    language: Some("eng"),
                    narrator: None,
                    duration_ms: 60_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));

        // Reject missing or mismatched track in multipart edition.
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch2,
                &nodes,
                AudioPartEvidence {
                    track: None,
                    total_tracks: Some(3),
                    album: Some("Foundation"),
                    language: Some("eng"),
                    narrator: None,
                    duration_ms: 60_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch2,
                &nodes,
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(3),
                    album: Some("Foundation"),
                    language: Some("eng"),
                    narrator: None,
                    duration_ms: 60_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));
    }

    #[test]
    fn audio_proof_rejects_contradictory_album_language_and_zero_duration_but_allows_und() {
        let item = sample_item("The Hobbit");
        let edition = sample_edition("ed-1", "The Hobbit (Unabridged)", Some("en"));
        let ch1 = sample_chapter("ch-1", Some("ed-1"), Some(1), true, Some("en"));
        let nodes = vec![edition, ch1.clone()];

        // Matches edition title and allows "und" language.
        assert!(validate_audio_part_evidence(
            &item,
            &ch1,
            &nodes,
            AudioPartEvidence {
                track: None,
                total_tracks: None,
                album: Some("The Hobbit - Unabridged"),
                language: Some("und"),
                narrator: None,
                duration_ms: 120_000,
            }
        )
        .is_ok());

        // Rejects contradictory album.
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch1,
                &nodes,
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(1),
                    album: Some("The Hobbit: Desolation"),
                    language: Some("en-US"),
                    narrator: None,
                    duration_ms: 120_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));

        // Rejects contradictory known language.
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch1,
                &nodes,
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(1),
                    album: Some("The Hobbit"),
                    language: Some("fre"),
                    narrator: None,
                    duration_ms: 120_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));

        // Rejects zero duration.
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch1,
                &nodes,
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(1),
                    album: Some("The Hobbit"),
                    language: Some("en"),
                    narrator: None,
                    duration_ms: 0,
                }
            ),
            Err(MonarrError::Policy(_))
        ));
    }

    #[test]
    fn audio_proof_validates_explicit_narrator_and_abridged_without_breaking_untagged() {
        let item = sample_item("Quiet Harbor");
        let mut edition = sample_edition("ed-en", "Unabridged", Some("en"));
        edition.domain_meta = serde_json::json!({
            "language": "en",
            "edition_id": "ed-en",
            "narrator": "River Reed",
            "abridged": false
        });
        let mut ch1 = sample_chapter("ch-1", Some("ed-en"), Some(1), true, Some("en"));
        ch1.domain_meta = serde_json::json!({
            "language": "en",
            "edition_id": "ed-en"
        });
        let nodes = vec![edition.clone(), ch1.clone()];

        // Matching explicit narrator passes.
        assert!(validate_audio_part_evidence(
            &item,
            &ch1,
            &nodes,
            AudioPartEvidence {
                track: Some(1),
                total_tracks: Some(1),
                album: Some("Quiet Harbor"),
                language: Some("eng"),
                narrator: Some("river reed"),
                duration_ms: 120_000,
            }
        )
        .is_ok());

        // Legacy untagged single part (narrator: None) still passes.
        assert!(validate_audio_part_evidence(
            &item,
            &ch1,
            &nodes,
            AudioPartEvidence {
                track: Some(1),
                total_tracks: Some(1),
                album: Some("Quiet Harbor"),
                language: Some("eng"),
                narrator: None,
                duration_ms: 120_000,
            }
        )
        .is_ok());

        // Mismatched explicit narrator is rejected.
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &ch1,
                &nodes,
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(1),
                    album: Some("Quiet Harbor"),
                    language: Some("eng"),
                    narrator: Some("Morgan Vale"),
                    duration_ms: 120_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));

        // Conflicting abridged flag between chapter and edition is rejected.
        let mut conflicting_abridged = ch1;
        conflicting_abridged.domain_meta = serde_json::json!({
            "language": "en",
            "edition_id": "ed-en",
            "abridged": true
        });
        assert!(matches!(
            validate_audio_part_evidence(
                &item,
                &conflicting_abridged,
                &[edition, conflicting_abridged.clone()],
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(1),
                    album: Some("Quiet Harbor"),
                    language: Some("eng"),
                    narrator: Some("River Reed"),
                    duration_ms: 120_000,
                }
            ),
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn missing_tools_hold_when_validator_required_or_automatic_and_allow_bare_manual(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );
        let item = sample_item("Bare Test");
        let edition = sample_edition("ed-1", "Edition 1", Some("en"));
        let ch1 = sample_chapter("ch-1", Some("ed-1"), Some(1), true, Some("en"));
        let nodes = vec![edition, ch1.clone()];
        let source = dir.path().join("part1.m4b");
        std::fs::write(&source, b"metadata-only-test-bytes")?;

        // Bare manager + manual (source_hash == None) allows existing metadata-only tests.
        assert!(!mgr.requires_reader_validator());
        assert!(
            verify_audiobook_part_proof(&mgr, &item, &ch1, &nodes, &source, None)
                .await?
                .is_none()
        );

        // Bare manager + automatic (source_hash == Some) holds without tools.
        assert!(matches!(
            verify_audiobook_part_proof(&mgr, &item, &ch1, &nodes, &source, Some("auto-hash"))
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Guarded manager (requires_reader_validator() == true) holds even for manual imports.
        mgr.set_admission(SharedAdmissionController::detect());
        assert!(mgr.requires_reader_validator());
        assert!(matches!(
            verify_audiobook_part_proof(&mgr, &item, &ch1, &nodes, &source, None).await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn chaptarr_dual_medium_work_fulfills_ebook_and_narration_independently_and_blocks_missing_audio_part(
    ) -> Result<()> {
        use crate::AddCatalogRequest;
        use monarr_core::MonarrEvent;
        use std::collections::BTreeSet;

        let dir = tempfile::tempdir()?;
        let book_root = dir.path().join("books");
        let audiobook_root = book_root.join("audiobooks");
        std::fs::create_dir_all(&book_root)?;
        std::fs::create_dir_all(&audiobook_root)?;

        let db = Database::open(&dir.path().join("monarr.db"))?;
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = MediaConfig {
            book_root: book_root.clone(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );

        let work_id = "ol-work-dune-1965";
        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: Some(1965),
                external_id: Some(work_id.into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;
        let audiobook = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Audiobook,
                title: "Dune".into(),
                year: Some(1965),
                external_id: Some(work_id.into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(audiobook_root.clone()),
            })
            .await?;
        assert_ne!(book.id, audiobook.id);
        assert_eq!(book.external_id.as_deref(), Some(work_id));
        assert_eq!(audiobook.external_id.as_deref(), Some(work_id));
        assert_eq!(book.root_path, book_root);
        assert_eq!(audiobook.root_path, audiobook_root);
        assert_eq!(
            audiobook.root_path,
            mgr.default_root_for(MediaKind::Audiobook)?
        );
        assert_ne!(book.root_path, audiobook.root_path);

        let now = Utc::now();
        let make_node = |id: &str,
                         item_id: &str,
                         kind: CatalogNodeKind,
                         parent: Option<&str>,
                         index: Option<i32>,
                         monitored: bool,
                         title: &str,
                         meta: Value| CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            node_kind: kind,
            parent_node_id: parent.map(str::to_owned),
            index_number: index,
            secondary_index: None,
            monitored,
            title: title.into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: meta,
            created_at: now,
            updated_at: now,
        };

        // Book: distinct monitored English edition and unmonitored Spanish edition.
        db.upsert_catalog_node(&make_node(
            "book-ed-en",
            &book.id,
            CatalogNodeKind::Edition,
            None,
            Some(1),
            true,
            "English Hardcover EPUB",
            serde_json::json!({"language": "en", "edition_id": "book-ed-en"}),
        ))
        .await?;
        db.upsert_catalog_node(&make_node(
            "book-ed-es",
            &book.id,
            CatalogNodeKind::Edition,
            None,
            Some(2),
            false,
            "Edicion Espanola EPUB",
            serde_json::json!({"language": "es", "edition_id": "book-ed-es"}),
        ))
        .await?;

        // Audiobook: distinct monitored English 2-part edition + unmonitored French edition.
        let ab_ed_en = make_node(
            "ab-ed-en",
            &audiobook.id,
            CatalogNodeKind::Edition,
            None,
            Some(1),
            true,
            "Unabridged English Audio",
            serde_json::json!({
                "language": "en",
                "edition_id": "ab-ed-en",
                "narrator": "River Reed"
            }),
        );
        let ab_ch_1 = make_node(
            "ab-ch-1",
            &audiobook.id,
            CatalogNodeKind::Chapter,
            Some("ab-ed-en"),
            Some(1),
            true,
            "Part 1",
            serde_json::json!({
                "language": "en",
                "edition_id": "ab-ed-en",
                "narrator": "River Reed"
            }),
        );
        let ab_ch_2 = make_node(
            "ab-ch-2",
            &audiobook.id,
            CatalogNodeKind::Chapter,
            Some("ab-ed-en"),
            Some(2),
            true,
            "Part 2",
            serde_json::json!({
                "language": "en",
                "edition_id": "ab-ed-en",
                "narrator": "River Reed"
            }),
        );
        let ab_ed_fr = make_node(
            "ab-ed-fr",
            &audiobook.id,
            CatalogNodeKind::Edition,
            None,
            Some(2),
            false,
            "Edition Francaise Audio",
            serde_json::json!({"language": "fr", "edition_id": "ab-ed-fr"}),
        );
        let ab_ch_fr_1 = make_node(
            "ab-ch-fr-1",
            &audiobook.id,
            CatalogNodeKind::Chapter,
            Some("ab-ed-fr"),
            Some(1),
            false,
            "Partie 1",
            serde_json::json!({"language": "fr", "edition_id": "ab-ed-fr"}),
        );
        for node in [&ab_ed_en, &ab_ch_1, &ab_ch_2, &ab_ed_fr, &ab_ch_fr_1] {
            db.upsert_catalog_node(node).await?;
        }
        let ab_nodes = vec![
            ab_ed_en,
            ab_ch_1.clone(),
            ab_ch_2.clone(),
            ab_ed_fr,
            ab_ch_fr_1,
        ];

        let drain_imported = |rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>| {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                if let MonarrEvent::FileImported {
                    catalog_item_id,
                    kind,
                    media_file_id,
                    ..
                } = ev
                {
                    out.push((catalog_item_id, kind, media_file_id));
                }
            }
            out
        };

        // 1. Fulfill the ebook edition with an actual local EPUB file.
        let ebook_src = dir.path().join("dune-en.epub");
        let ebook_bytes = b"real-local-epub-bytes-for-dune-en";
        std::fs::write(&ebook_src, ebook_bytes)?;
        let ebook_res = mgr
            .import_catalog_occurrences(
                &book.id,
                &ebook_src,
                "Dune English EPUB",
                None,
                &["book-ed-en".to_string()],
            )
            .await?;
        let ebook_stat = StorageEngine::inspect_file(&ebook_res.dest_path)?;

        let book_cov = db.catalog_coverage(&book.id).await?;
        assert!(book_cov.complete());
        assert_eq!(book_cov.covered, BTreeSet::from(["book-ed-en".to_string()]));
        assert!(book_cov.missing.is_empty());
        assert_eq!(
            db.get_catalog_item(&book.id).await?.unwrap().status,
            "available"
        );

        // Audiobook remains untouched and incomplete with zero files or cross-scoped events.
        let ab_cov_initial = db.catalog_coverage(&audiobook.id).await?;
        assert!(!ab_cov_initial.complete());
        assert!(ab_cov_initial.covered.is_empty());
        assert_eq!(
            ab_cov_initial.missing,
            BTreeSet::from(["ab-ch-1".to_string(), "ab-ch-2".to_string()])
        );
        assert_eq!(
            db.get_catalog_item(&audiobook.id).await?.unwrap().status,
            "wanted"
        );
        assert!(db
            .list_media_files(Some(audiobook.id.clone()))
            .await?
            .is_empty());
        assert_eq!(
            drain_imported(&mut rx),
            vec![(
                book.id.clone(),
                MediaKind::Book,
                Some(ebook_res.media_file_id.clone()),
            )]
        );

        // 2. Reject cross-medium, edition-level, and multi-part audio imports before any narration import.
        let part1_src = dir.path().join("dune-part-01.m4b");
        std::fs::write(&part1_src, b"real-local-m4b-part-1")?;
        let part2_src = dir.path().join("dune-part-02.m4b");
        std::fs::write(&part2_src, b"real-local-m4b-part-2")?;

        assert!(matches!(
            mgr.import_catalog_occurrences(
                &book.id,
                &part1_src,
                "Cross Medium Audio",
                None,
                &["book-ed-en".to_string()],
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            mgr.import_catalog_occurrences(
                &audiobook.id,
                &ebook_src,
                "Cross Medium Ebook",
                None,
                &["ab-ch-1".to_string()],
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            mgr.import_catalog_occurrences(
                &audiobook.id,
                &part1_src,
                "Edition Target Rejected",
                None,
                &["ab-ed-en".to_string()],
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            mgr.import_catalog_occurrences(
                &audiobook.id,
                &part1_src,
                "Multi Audio Target Rejected",
                None,
                &["ab-ch-1".to_string(), "ab-ch-2".to_string()],
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(drain_imported(&mut rx).is_empty());

        // 3. Validate audio part evidence and import only part 1; missing part 2 keeps narration partial.
        assert!(validate_audio_part_evidence(
            &audiobook,
            &ab_ch_1,
            &ab_nodes,
            AudioPartEvidence {
                track: Some(1),
                total_tracks: Some(2),
                album: Some("Dune"),
                language: Some("eng"),
                narrator: Some("River Reed"),
                duration_ms: 120_000,
            },
        )
        .is_ok());
        assert!(matches!(
            validate_audio_part_evidence(
                &audiobook,
                &ab_ch_1,
                &ab_nodes,
                AudioPartEvidence {
                    track: Some(1),
                    total_tracks: Some(1),
                    album: Some("Dune"),
                    language: Some("eng"),
                    narrator: Some("River Reed"),
                    duration_ms: 120_000,
                },
            ),
            Err(MonarrError::Policy(_))
        ));

        let res_p1 = mgr
            .import_catalog_occurrences(
                &audiobook.id,
                &part1_src,
                "Dune Unabridged Part 1 M4B",
                None,
                &["ab-ch-1".to_string()],
            )
            .await?;

        let ab_cov_partial = db.catalog_coverage(&audiobook.id).await?;
        assert!(!ab_cov_partial.complete());
        assert_eq!(
            ab_cov_partial.covered,
            BTreeSet::from(["ab-ch-1".to_string()])
        );
        assert_eq!(
            ab_cov_partial.missing,
            BTreeSet::from(["ab-ch-2".to_string()])
        );
        assert_eq!(
            db.get_catalog_item(&audiobook.id).await?.unwrap().status,
            "partial"
        );
        assert_eq!(
            drain_imported(&mut rx),
            vec![(
                audiobook.id.clone(),
                MediaKind::Audiobook,
                Some(res_p1.media_file_id.clone()),
            )]
        );

        // 4. Complete part 2, verify both mediums are independently complete and ebook bytes/inode are preserved.
        assert!(validate_audio_part_evidence(
            &audiobook,
            &ab_ch_2,
            &ab_nodes,
            AudioPartEvidence {
                track: Some(2),
                total_tracks: Some(2),
                album: Some("Dune"),
                language: Some("eng"),
                narrator: Some("River Reed"),
                duration_ms: 120_000,
            },
        )
        .is_ok());

        let res_p2 = mgr
            .import_catalog_occurrences(
                &audiobook.id,
                &part2_src,
                "Dune Unabridged Part 2 M4B",
                None,
                &["ab-ch-2".to_string()],
            )
            .await?;

        let ab_cov_done = db.catalog_coverage(&audiobook.id).await?;
        assert!(ab_cov_done.complete());
        assert_eq!(
            ab_cov_done.covered,
            BTreeSet::from(["ab-ch-1".to_string(), "ab-ch-2".to_string()])
        );
        assert!(ab_cov_done.missing.is_empty());
        assert_eq!(
            db.get_catalog_item(&audiobook.id).await?.unwrap().status,
            "available"
        );
        assert_eq!(
            db.list_media_files(Some(audiobook.id.clone())).await?.len(),
            2
        );
        assert_eq!(
            db.list_media_file_details_for_item(&audiobook.id)
                .await?
                .len(),
            2
        );
        assert_eq!(
            drain_imported(&mut rx),
            vec![(
                audiobook.id.clone(),
                MediaKind::Audiobook,
                Some(res_p2.media_file_id.clone()),
            )]
        );

        let book_cov_after = db.catalog_coverage(&book.id).await?;
        assert!(book_cov_after.complete());
        assert_eq!(
            db.get_catalog_item(&book.id).await?.unwrap().status,
            "available"
        );
        assert_eq!(db.list_media_files(Some(book.id.clone())).await?.len(), 1);
        assert_eq!(std::fs::read(&ebook_res.dest_path)?, ebook_bytes);
        let ebook_stat_after = StorageEngine::inspect_file(&ebook_res.dest_path)?;
        assert_eq!(
            (ebook_stat_after.dev, ebook_stat_after.ino),
            (ebook_stat.dev, ebook_stat.ino)
        );

        // 5. Removing one audio part on disk leaves narration incomplete while ebook remains complete.
        std::fs::remove_file(&res_p2.dest_path)?;
        let ab_cov_after_remove = db.catalog_coverage(&audiobook.id).await?;
        assert!(!ab_cov_after_remove.complete());
        assert_eq!(
            ab_cov_after_remove.covered,
            BTreeSet::from(["ab-ch-1".to_string()])
        );
        assert_eq!(
            ab_cov_after_remove.missing,
            BTreeSet::from(["ab-ch-2".to_string()])
        );
        assert!(db.catalog_coverage(&book.id).await?.complete());

        Ok(())
    }

    #[test]
    fn audiobook_chapter_duration_and_format_slot_bounds_enforce_m4b_vs_mp3_and_truncation() {
        let mut edition = sample_edition("ed-m4b", "Unabridged M4B", Some("en"));
        edition.domain_meta = serde_json::json!({
            "language": "en",
            "format": "m4b",
            "require_chapters": true,
            "expected_chapters": 12,
            "min_duration_ms": 600_000,
            "max_duration_ms": 720_000,
        });
        let chapter = sample_chapter("ch-1", Some("ed-m4b"), Some(1), true, Some("en"));

        // Exact M4B chapter count and duration bounds pass.
        assert!(validate_audio_chapter_and_duration_bounds(
            &edition,
            &chapter,
            Path::new("book.m4b"),
            650_000,
            12,
        )
        .is_ok());

        // Truncated duration below min_duration_ms fails closed.
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &edition,
                &chapter,
                Path::new("book.m4b"),
                120_000,
                12,
            ),
            Err(MonarrError::Policy(_))
        ));

        // Overlong duration above max_duration_ms fails closed.
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &edition,
                &chapter,
                Path::new("book.m4b"),
                900_000,
                12,
            ),
            Err(MonarrError::Policy(_))
        ));

        // Missing or mismatched chapter count fails closed.
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &edition,
                &chapter,
                Path::new("book.m4b"),
                650_000,
                0,
            ),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &edition,
                &chapter,
                Path::new("book.m4b"),
                650_000,
                11,
            ),
            Err(MonarrError::Policy(_))
        ));

        // MP3 source cannot satisfy an M4B edition slot; EPUB cannot satisfy any audio slot.
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &edition,
                &chapter,
                Path::new("part01.mp3"),
                650_000,
                12,
            ),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &edition,
                &chapter,
                Path::new("book.epub"),
                650_000,
                12,
            ),
            Err(MonarrError::Policy(_))
        ));

        // Multi-file MP3 edition accepts MP3 and rejects M4B.
        let mut mp3_edition = sample_edition("ed-mp3", "Multipart MP3", Some("en"));
        mp3_edition.domain_meta = serde_json::json!({
            "language": "en",
            "format": "multipart_mp3",
            "min_duration_ms": 30_000,
        });
        assert!(validate_audio_chapter_and_duration_bounds(
            &mp3_edition,
            &chapter,
            Path::new("part01.mp3"),
            45_000,
            0,
        )
        .is_ok());
        assert!(matches!(
            validate_audio_chapter_and_duration_bounds(
                &mp3_edition,
                &chapter,
                Path::new("whole.m4b"),
                45_000,
                0,
            ),
            Err(MonarrError::Policy(_))
        ));
    }
}
