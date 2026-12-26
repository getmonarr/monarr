//! Prefer an independently verified episode without retiring either copy.
//! This path does not change transfer bindings or authorize any cleanup.
use super::*;
use crate::withdrawal_proof::{change_time, probed_stream};
use monarr_core::MediaKind;
use monarr_db::MediaFileEntry;
use monarr_scoring::Language;
use monarr_storage::FileIdentity;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

/// One definite language from a track tag or file suffix. Containers use either
/// set of three-letter codes.
pub(super) fn tagged_language(tag: &str) -> Option<Language> {
    let language = match tag.to_ascii_lowercase().as_str() {
        "fra" => Language::French,
        "dut" => Language::Dutch,
        "ces" => Language::Czech,
        "ell" => Language::Greek,
        "ron" => Language::Romanian,
        "fas" => Language::Persian,
        "slk" => Language::Slovak,
        "sqi" => Language::Albanian,
        "ice" => Language::Icelandic,
        "mac" => Language::Macedonian,
        _ => Language::from_name(tag),
    };
    (!matches!(
        language,
        Language::Unknown | Language::Any | Language::Multi | Language::Original
    ))
    .then_some(language)
}

pub(crate) fn audio_languages(report: &Value, catalog: &str) -> Option<HashSet<Language>> {
    let expected = local::languages(catalog)?;
    let tracks: Vec<_> = report["streams"]
        .as_array()?
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .collect();
    let mut actual = HashSet::new();
    for track in &tracks {
        let tag = match &track["tags"]["language"] {
            Value::Null => "",
            Value::String(s) => s.trim(),
            _ => return None,
        };
        if tag.is_empty() || tag.eq_ignore_ascii_case("und") {
            // A single untagged track can use an unambiguous catalog language.
            return (tracks.len() == 1 && expected.len() == 1).then_some(expected);
        }
        actual.insert(tagged_language(tag)?);
    }
    expected.is_subset(&actual).then_some(actual)
}

// Bind the probe and the subsequent revision read to the same file, even
// when another process modifies a file without changing its size.
fn stamp(root: &PathBuf, file: &MediaFileEntry) -> Option<(FileIdentity, (i64, i64))> {
    if root.parent().is_none() || !root.is_absolute() || file.path.canonicalize().ok()? != file.path
    {
        return None;
    }
    let id = StorageEngine::catalog_source_identity(&file.path, std::slice::from_ref(root)).ok()?;
    if id.ino == 0
        || id.dev == 0
        || (file.dev, file.ino, file.size_bytes) != (id.dev, id.ino, id.size_bytes)
    {
        return None;
    }
    Some((id, change_time(&file.path)?))
}

impl GuardianEngine {
    /// Only the episode pointer may move. The caller supplies the reader
    /// guard for metadata work. The stricter cleanup guard is independent.
    pub async fn prefer_episode_replacement(
        &self,
        policy: &StoragePolicy,
        node_id: &str,
        original: &str,
        replacement: &str,
        bin: &Path,
        playback_hold: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<bool> {
        let permitted =
            || policy.enabled && self.storage_recycling_allowed(policy) && !playback_hold();
        if !permitted() || StoragePolicy::load(&self.db).await? != *policy {
            return Ok(false);
        }
        let Some(gate) = self.scheduled_write_gate() else {
            return Ok(false);
        };
        let target = policy.target_resolution;
        let Some(pair) = self
            .db
            .episode_preference_candidate(node_id, original, replacement, target)
            .await?
        else {
            return Ok(false);
        };
        let (a, b) = (&pair.original, &pair.replacement);
        if a.catalog_item_id != b.catalog_item_id || (a.dev, a.ino) == (b.dev, b.ino) {
            return Ok(false);
        }
        let episode = episode::Episode {
            series: pair.series_title.clone(),
            season: pair.season,
            number: pair.episode,
            title: pair.episode_title.clone(),
        };
        if !episode.can_prefer(&a.path, &b.path) {
            tracing::debug!(
                node_id,
                "Holding episode preference after checking episode labels"
            );
            return Ok(false);
        }
        self.db
            .ensure_catalog_acquisition_allowed(&a.catalog_item_id)
            .await?;
        StorageEngine::new(self.db.clone())
            .ensure_public_paths(&[&a.path, &b.path])
            .await?;
        let inspect = || {
            let (root, next_root) = (pair.root.clone(), pair.replacement_root.clone());
            let (old, new) = (a.clone(), b.clone());
            tokio::task::spawn_blocking(move || stamp(&root, &old).zip(stamp(&next_root, &new)))
        };
        let Some(before) = inspect()
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?
        else {
            return Ok(false);
        };
        let Some((old_px, old_duration, old_report)) = probed_stream(bin, &a.path).await else {
            return Ok(false);
        };
        if !target.is_mismatch(old_px) || !permitted() {
            return Ok(false);
        }
        let Some((px, duration, new_report)) = probed_stream(bin, &b.path).await else {
            return Ok(false);
        };
        let compatible = audio_languages(&old_report, &pair.original_languages)
            .zip(audio_languages(&new_report, &pair.replacement_languages))
            .is_some_and(|(prior, kept)| prior.is_subset(&kept));
        if px != target.px() || (duration / old_duration - 1.).abs() > 0.02 || !compatible {
            tracing::debug!(
                old_px,
                px,
                old_duration,
                duration,
                compatible,
                "Holding episode preference after media checks"
            );
            return Ok(false);
        }
        if !permitted() {
            return Ok(false);
        }
        let Some(ra) = self
            .db
            .check_episode_preference_revision(a, pair.original_digest.as_deref())
            .await?
        else {
            return Ok(false);
        };
        if !permitted() {
            return Ok(false);
        }
        let Some(rb) = self
            .db
            .check_episode_preference_revision(b, Some(&pair.replacement_digest))
            .await?
        else {
            return Ok(false);
        };
        if inspect()
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?
            != Some(before)
        {
            return Ok(false);
        }

        // Long file reads run outside the locks. Recheck the live authority,
        // policy and reader at the only mutation boundary.
        let _audit = self.audit_lock.lock().await;
        let _permit = ScheduledWritePermit::acquire(
            Some(gate.as_ref()),
            "library_storage",
            Some(MediaKind::Tv),
        )
        .await?;
        let _commit = self.lock_storage_policy().await;
        self.db
            .ensure_catalog_acquisition_allowed(&a.catalog_item_id)
            .await?;
        if StoragePolicy::load(&self.db).await? != *policy
            || self
                .scheduled_write_gate()
                .is_none_or(|current| !Arc::ptr_eq(&current, &gate))
            || !permitted()
        {
            return Ok(false);
        }
        self.db.prefer_episode_file(&pair, &ra, &rb).await
    }
}
