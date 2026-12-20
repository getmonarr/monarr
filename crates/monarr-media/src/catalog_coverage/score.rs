use super::*;
use monarr_core::{CatalogItem, TransferBindingState};
use monarr_scoring::ScoreExplanation;
use std::path::Path;

/// Canonicalize a verified 40 ASCII-hex torrent SHA1 to lowercase while keeping
/// opaque non-torrent identifiers case-sensitive.
pub(super) fn canonicalize_source_hash(raw: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        std::borrow::Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

/// Recover a verified `ScoreExplanation` from the durable `TransferBinding`
/// scoped by `crate::IMPORT_BINDING` for reviewed, approved catalog acquisitions.
pub(super) async fn recover_approved_binding_score(
    mgr: &MediaManager,
    item: &CatalogItem,
    source: &Path,
    source_hash: Option<&str>,
    ids: &[String],
) -> Result<Option<ScoreExplanation>> {
    let Ok(binding_id) = crate::IMPORT_BINDING.try_with(Clone::clone) else {
        return Ok(None);
    };
    let binding_id = binding_id.trim();
    let Some(hash) = source_hash.map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(None);
    };
    if binding_id.is_empty() || ids.is_empty() {
        return Ok(None);
    }

    let canonical_hash = canonicalize_source_hash(hash);
    let bindings = mgr.db.list_transfer_bindings_for_item(&item.id).await?;
    let Some(binding) = bindings.into_iter().find(|b| {
        b.id == binding_id
            && b.catalog_item_id == item.id
            && b.info_hash.trim() == canonical_hash.as_ref()
            && !b.blocklisted
            && !matches!(
                b.state,
                TransferBindingState::Blocklisted
                    | TransferBindingState::Held
                    | TransferBindingState::Failed
            )
    }) else {
        return Ok(None);
    };

    if binding.node_ids.is_empty()
        || !ids
            .iter()
            .all(|id| binding.node_ids.iter().any(|bn| bn == id))
    {
        return Ok(None);
    }

    let Ok(eval) = serde_json::from_value::<ScoreExplanation>(binding.grab_explanation) else {
        return Ok(None);
    };

    if !eval.accepted
        || !eval.reject_reasons.is_empty()
        || eval.base_quality_score <= 0
        || eval
            .base_quality_score
            .checked_add(eval.custom_format_score)
            != Some(eval.total_score)
        || binding.grab_score != Some(eval.total_score)
        || binding.grab_cf_score != eval.custom_format_score
        || eval
            .policy_revision
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        || !format_compatible_with_source(&eval.parsed.quality_label, source)
    {
        return Ok(None);
    }

    Ok(Some(eval))
}

fn format_compatible_with_source(quality_label: &str, source: &Path) -> bool {
    let Some(ext) = source
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_ascii_lowercase)
    else {
        return false;
    };
    let fmt = quality_label.trim().to_ascii_lowercase();
    if fmt.is_empty() || matches!(fmt.as_str(), "unknown" | "unknown-unknown" | "video") {
        return false;
    }
    let has_prefix = |token: &str| {
        fmt == token
            || fmt.starts_with(&format!("{token} "))
            || fmt.starts_with(&format!("{token}-"))
    };
    match ext.as_str() {
        "flac" | "mp3" | "m4b" | "m4a" | "alac" | "wav" | "aiff" | "aac" | "ogg" | "opus"
        | "wma" => has_prefix(&ext),
        "dsf" => has_prefix("dsf") || has_prefix("dsd"),
        "epub" | "azw3" | "mobi" | "pdf" | "djvu" | "fb2" | "cbz" | "cbr" => fmt == ext,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::config::MediaConfig;
    use monarr_core::{
        CatalogNode, CatalogNodeKind, EventBus, ImportMode, NodeStatus, TransferBinding,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;

    #[tokio::test]
    async fn recover_approved_binding_score_rejects_wrong_grants_and_preserves_none() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                music_root: dir.path().join("music"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Album".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(dir.path().join("music")),
            })
            .await?;
        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "t1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "Track 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let flac = dir.path().join("t1.flac");
        let ids = vec!["t1".to_string()];
        let hash = "0123456789abcdef0123456789abcdef01234567";

        // No IMPORT_BINDING scope -> Ok(None).
        assert!(
            recover_approved_binding_score(&mgr, &item, &flac, Some(hash), &ids)
                .await?
                .is_none()
        );

        let mut base_eval = monarr_scoring::parse_release("Artist - Album [FLAC]");
        base_eval.quality_label = "flac".into();
        let make_eval = |accepted: bool, rev: Option<&str>, label: &str, total: i32| {
            let mut parsed = base_eval.clone();
            parsed.quality_label = label.into();
            ScoreExplanation {
                policy_revision: rev.map(str::to_owned),
                parsed,
                profile: "lossless-flac".into(),
                accepted,
                meets_cutoff: true,
                base_quality_score: 1000,
                custom_format_score: 200,
                total_score: total,
                hits: vec![],
                reject_reasons: vec![],
            }
        };

        let cases = [
            (
                "tb-manual",
                serde_json::json!({ "source": "manual_override" }),
                None,
                0,
                flac.as_path(),
            ),
            (
                "tb-unapproved",
                serde_json::to_value(make_eval(false, Some("rev-1"), "flac", 1200))
                    .expect("serialize test score explanation"),
                Some(1200),
                200,
                flac.as_path(),
            ),
            (
                "tb-no-rev",
                serde_json::to_value(make_eval(true, None, "flac", 1200))
                    .expect("serialize test score explanation"),
                Some(1200),
                200,
                flac.as_path(),
            ),
            (
                "tb-score-mismatch",
                serde_json::to_value(make_eval(true, Some("rev-1"), "flac", 1200))
                    .expect("serialize test score explanation"),
                Some(999),
                200,
                flac.as_path(),
            ),
            (
                "tb-wrong-fmt",
                serde_json::to_value(make_eval(true, Some("rev-1"), "mp3", 1200))
                    .expect("serialize test score explanation"),
                Some(1200),
                200,
                flac.as_path(),
            ),
        ];

        for (idx, (bid, exp_json, grab_score, grab_cf_score, path)) in cases.into_iter().enumerate()
        {
            let case_hash = format!("0123456789abcdef0123456789abcdef0123456{idx}");
            db.upsert_transfer_binding(&TransferBinding {
                id: bid.into(),
                info_hash: case_hash.clone(),
                catalog_item_id: item.id.clone(),
                node_ids: ids.clone(),
                indexer_id: None,
                release_title: "Album [FLAC]".into(),
                grab_score,
                grab_cf_score,
                grab_explanation: exp_json,
                state: TransferBindingState::ReadyToImport,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await?;
            let got = crate::IMPORT_BINDING
                .scope(
                    bid.into(),
                    recover_approved_binding_score(&mgr, &item, path, Some(&case_hash), &ids),
                )
                .await?;
            assert!(got.is_none(), "expected None for {bid}");
        }

        // Wrong info_hash or wrong binding ID on a valid binding also returns None.
        let valid_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-valid".into(),
            info_hash: valid_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: ids.clone(),
            indexer_id: None,
            release_title: "Album [FLAC]".into(),
            grab_score: Some(1200),
            grab_cf_score: 200,
            grab_explanation: serde_json::to_value(make_eval(true, Some("rev-1"), "flac", 1200))
                .expect("serialize test score explanation"),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
        assert!(crate::IMPORT_BINDING
            .scope(
                "tb-valid".into(),
                recover_approved_binding_score(
                    &mgr,
                    &item,
                    &flac,
                    Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                    &ids
                ),
            )
            .await?
            .is_none());
        assert!(crate::IMPORT_BINDING
            .scope(
                "tb-other".into(),
                recover_approved_binding_score(&mgr, &item, &flac, Some(valid_hash), &ids),
            )
            .await?
            .is_none());

        Ok(())
    }
}
