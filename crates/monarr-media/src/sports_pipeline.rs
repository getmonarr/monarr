use crate::sports_replay::{evaluate_replay, replay_gate, ReplayGate};
use crate::{
    has_parent_dir_component, sanitize_filename, MediaImportResult, MediaManager, IMPORT_BINDING,
};
use chrono::Utc;
use monarr_arr::domains::sonarr::SonarrDomain;
use monarr_core::{
    BindingMatchSource, CatalogItem, CatalogNode, CatalogNodeKind, MediaInfoSummary, MediaKind,
    MonarrError, MonarrEvent, NodeStatus, ReleaseCandidate, Result, TransferBinding,
    TransferBindingState, TransferDetailView, TransferFileBinding,
};
use monarr_db::{MediaFileDetailsRow, MediaFileEntry, TorrentAttempt};
use monarr_scoring::{
    calculate_matching_custom_formats, parse_release, CustomFormatInput, IndexerFlags, ReleaseType,
    ScoreExplanation, UpgradableSpecification,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn tokenize_ascii_lower(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn validate_event_candidate_filename(path: &Path) -> Result<()> {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Policy("sports event candidate has invalid filename".into()))?;
    let tokens = tokenize_ascii_lower(fname);
    const REJECTED_TOKENS: &[&str] = &[
        "highlight",
        "highlights",
        "clip",
        "clips",
        "recap",
        "recaps",
        "summary",
        "summaries",
        "condensed",
        "teaser",
        "trailer",
        "preview",
        "pregame",
        "postgame",
        "halftime",
        "interview",
        "interviews",
        "sample",
        "excerpt",
        "snippet",
        "snippets",
        "partial",
        "incomplete",
        "split",
        "onboard",
        "pitlane",
        "multicam",
    ];
    for token in &tokens {
        if REJECTED_TOKENS.contains(&token.as_str()) {
            return Err(MonarrError::Policy(format!(
                "sports event candidate file rejected due to non-full marker '{token}'"
            )));
        }
        if let Some(rest) = token
            .strip_prefix("cd")
            .or_else(|| token.strip_prefix("disc"))
            .or_else(|| token.strip_prefix("part"))
            .or_else(|| token.strip_prefix("pt"))
        {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                return Err(MonarrError::Policy(format!(
                    "sports event candidate file rejected due to multipart marker '{token}'"
                )));
            }
        }
    }
    Ok(())
}

fn validate_video_payload(mediainfo: &MediaInfoSummary) -> Result<()> {
    let has_codec = mediainfo
        .video_codec
        .as_deref()
        .is_some_and(|c| !c.trim().is_empty());
    let has_dims = mediainfo.video_width.is_some_and(|w| w > 0)
        && mediainfo.video_height.is_some_and(|h| h > 0);
    if !has_codec || !has_dims {
        return Err(MonarrError::Policy(
            "sports event candidate probe lacks a genuine video payload".into(),
        ));
    }
    Ok(())
}

fn stable_event_key_hex(gate: &ReplayGate) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in [
        gate.event_id.provider(),
        "|",
        gate.event_id.external_id(),
        "|",
        gate.node_id.as_str(),
    ] {
        for &b in part.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

fn deterministic_event_dest_path(
    item: &CatalogItem,
    node: &CatalogNode,
    gate: &ReplayGate,
    source_path: &Path,
) -> Result<PathBuf> {
    let safe_title = sanitize_filename(&item.title);
    if safe_title.is_empty() || matches!(safe_title.as_str(), "." | "..") {
        return Err(MonarrError::Policy(
            "unsafe catalog item title for sports event path".into(),
        ));
    }
    if item.root_path.as_os_str().is_empty() || has_parent_dir_component(&item.root_path) {
        return Err(MonarrError::Policy(
            "unsafe catalog item root_path for sports event".into(),
        ));
    }
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("mkv");
    let raw_event = sanitize_filename(&node.title);
    let event_label: String = if raw_event.is_empty() || matches!(raw_event.as_str(), "." | "..") {
        "Event".to_string()
    } else {
        raw_event.chars().take(80).collect()
    };
    let date_prefix = node
        .air_or_release_at
        .map(|dt| dt.format("%Y-%m-%d ").to_string())
        .unwrap_or_default();
    let key_hex = stable_event_key_hex(gate);
    let folder_name = format!("{date_prefix}{event_label} [{key_hex}-r{}]", gate.revision);
    let file_name = format!("{folder_name}.{ext}");
    Ok(item
        .root_path
        .join("Events")
        .join(&folder_name)
        .join(file_name))
}

impl MediaManager {
    pub(crate) async fn prepare_sports_replay_grab(
        &self,
        item: &CatalogItem,
        nodes: &[CatalogNode],
        node_ids: &[String],
        candidate: &ReleaseCandidate,
        eval: &ScoreExplanation,
    ) -> Result<ReplayGate> {
        if !eval.accepted {
            return Err(MonarrError::Policy(
                "sports replay grab requires an approved evaluation".into(),
            ));
        }
        let approved_rev = eval
            .policy_revision
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(
                    "sports replay grab requires an explicit policy_revision".into(),
                )
            })?;

        let (gate, decision, fresh_eval) =
            evaluate_replay(&self.db, item, nodes, node_ids, candidate).await?;
        if !decision.approved || !fresh_eval.accepted {
            return Err(MonarrError::Policy(format!(
                "sports replay candidate rejected: {}",
                fresh_eval.reject_reasons.join("; ")
            )));
        }
        let fresh_rev = decision
            .policy_revision
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(
                    "sports replay evaluation did not produce a policy_revision".into(),
                )
            })?;
        if approved_rev != fresh_rev {
            return Err(MonarrError::Policy(format!(
                "sports replay policy_revision mismatch: expected '{fresh_rev}', got '{approved_rev}'"
            )));
        }
        Ok(gate)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn try_process_sports_event_binding(
        &self,
        binding: &TransferBinding,
        item: &CatalogItem,
        torrent: Option<&TorrentAttempt>,
        usenet_owner: Option<&str>,
        binding_detail: Option<&TransferDetailView>,
        slot_bindings: &mut [TransferFileBinding],
        candidates: &[PathBuf],
        missing_files: bool,
        imported_paths: &HashMap<PathBuf, &MediaFileEntry>,
    ) -> Result<Option<Vec<MediaImportResult>>> {
        let has_marker = binding.grab_explanation.get("sports_replay_v1").is_some();
        if !has_marker && binding.node_ids.is_empty() {
            return Ok(None);
        }

        let mut nodes = self.db.list_catalog_nodes(&item.id).await?;
        let has_event_node = binding.node_ids.iter().any(|nid| {
            nodes
                .iter()
                .any(|n| n.id == *nid && n.node_kind == CatalogNodeKind::Event)
        });
        if !has_marker && !has_event_node {
            return Ok(None);
        }

        if item.kind != MediaKind::Tv {
            return Err(MonarrError::Policy(
                "sports event transfer requires MediaKind::Tv".into(),
            ));
        }
        if usenet_owner.is_some() {
            return Err(MonarrError::Policy(
                "sports event transfer does not support Usenet".into(),
            ));
        }
        let attempt = torrent.ok_or_else(|| {
            MonarrError::Policy("sports event transfer requires an active torrent attempt".into())
        })?;
        if attempt.job_id != binding.id || attempt.remote_id.is_none() {
            return Err(MonarrError::Policy(
                "sports event transfer attempt ownership mismatch".into(),
            ));
        }
        let det = binding_detail.ok_or_else(|| {
            MonarrError::Policy(
                "sports event transfer requires verified live transfer detail".into(),
            )
        })?;
        if !attempt.owns_live_row(&det.info) {
            return Err(MonarrError::Policy(
                "sports event transfer live marker mismatch".into(),
            ));
        }
        if binding
            .grab_explanation
            .get("source")
            .and_then(Value::as_str)
            == Some("manual_override")
        {
            return Err(MonarrError::Policy(
                "manual override is forbidden for sports event transfers".into(),
            ));
        }
        let marker_val = binding
            .grab_explanation
            .get("sports_replay_v1")
            .ok_or_else(|| {
                MonarrError::Policy("sports event transfer missing sports_replay_v1 marker".into())
            })?;
        let marker_gate: ReplayGate = serde_json::from_value(marker_val.clone())
            .map_err(|e| MonarrError::Policy(format!("invalid sports_replay_v1 marker: {e}")))?;
        if binding.node_ids.len() != 1 || binding.node_ids[0] != marker_gate.node_id {
            return Err(MonarrError::Policy(
                "sports event transfer node_ids do not match sports_replay_v1 marker".into(),
            ));
        }
        let event_idx = nodes
            .iter()
            .position(|n| {
                n.id == marker_gate.node_id
                    && n.node_kind == CatalogNodeKind::Event
                    && n.catalog_item_id == item.id
            })
            .ok_or_else(|| {
                MonarrError::Policy("sports event transfer target node not found".into())
            })?;

        if missing_files || candidates.len() != 1 {
            return Err(MonarrError::Policy(format!(
                "sports event transfer requires exactly one regular video candidate (found {}, missing={missing_files})",
                candidates.len()
            )));
        }
        let file_path = &candidates[0];
        let meta = std::fs::symlink_metadata(file_path)
            .map_err(|e| MonarrError::Storage(format!("inspect event candidate: {e}")))?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            return Err(MonarrError::Policy(
                "sports event candidate must be a non-empty regular file".into(),
            ));
        }
        validate_event_candidate_filename(file_path)?;

        let fname = file_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let slot_index = det
            .info
            .files
            .iter()
            .enumerate()
            .find(|(_, f)| f.path == *file_path)
            .map(|(pos, f)| if f.index == 0 { pos } else { f.index });
        let matched_slot = slot_bindings.iter().find(|fb| {
            fb.catalog_item_id == binding.catalog_item_id
                && slot_index.is_none_or(|index| fb.file_index == index)
                && !fb.relative_path.is_empty()
                && (fb.relative_path == fname
                    || file_path
                        .to_string_lossy()
                        .ends_with(fb.relative_path.as_str()))
        });

        let parsed = parse_release(&binding.release_title);
        let qm = parsed.quality.clone().unwrap_or_default();
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Tv, &item.quality_profile)
            .await;
        let cutoff_met = !UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None);
        let now = Utc::now();

        if let Some(existing_file) = imported_paths.get(file_path) {
            if let Some(slot) = matched_slot {
                if slot.media_file_id.as_ref() != Some(&existing_file.id)
                    || (slot.dev, slot.ino) != (Some(existing_file.dev), Some(existing_file.ino))
                {
                    self.db
                        .stamp_target_slot(
                            Some(&binding.id),
                            &binding.info_hash,
                            slot.file_index,
                            &existing_file.id,
                            existing_file.dev,
                            existing_file.ino,
                            existing_file.imported_at,
                        )
                        .await?;
                }
            }
            if nodes[event_idx].status != NodeStatus::Available {
                nodes[event_idx].status = NodeStatus::Available;
                nodes[event_idx].cutoff_met = cutoff_met;
                nodes[event_idx].updated_at = now;
                self.db.upsert_catalog_node(&nodes[event_idx]).await?;
            }
            let mut updated_item = item.clone();
            updated_item.status =
                SonarrDomain::compute_tv_item_status(&nodes, item.monitored, now).to_string();
            updated_item.updated_at = now;
            self.db.upsert_catalog_item(&updated_item).await?;
            self.db
                .update_transfer_import_state(binding, TransferBindingState::Seeding)
                .await?;
            return Ok(Some(Vec::new()));
        }

        let gate = replay_gate(
            &self.db,
            item,
            &nodes,
            &binding.node_ids,
            &binding.release_title,
        )
        .await?
        .ok_or_else(|| MonarrError::Policy("sports event transfer failed replay_gate".into()))?;
        if gate != marker_gate {
            return Err(MonarrError::Policy(
                "sports event transfer marker mismatch with active event revision".into(),
            ));
        }

        let source_stamp = self.catalog_source(MediaKind::Tv, file_path).await?;
        let mediainfo = self
            .probe_mediainfo_with_manager_admission(file_path)
            .await?;
        validate_video_payload(&mediainfo)?;

        self.db.active_attempt(&attempt.reference()?).await?;

        let planned_dest =
            deterministic_event_dest_path(item, &nodes[event_idx], &marker_gate, file_path)?;
        let custom_formats = self.load_custom_formats_for(MediaKind::Tv).await;
        let cf_input = CustomFormatInput {
            release_title: binding.release_title.clone(),
            release_group: parsed.release_group.clone(),
            quality: qm.clone(),
            edition: None,
            languages: parsed.languages.clone(),
            original_language: None,
            indexer_flags: IndexerFlags::default(),
            size_bytes: source_stamp.size_bytes,
            release_type: ReleaseType::Unknown,
            year: item.year,
        };
        let matched_cfs = calculate_matching_custom_formats(&custom_formats, &cf_input);
        let cf_score = profile.calculate_custom_format_score(&matched_cfs);
        let cf_names: Vec<String> = matched_cfs.iter().map(|c| c.name.clone()).collect();
        let base_quality_score = profile
            .get_index(qm.quality, true)
            .index
            .saturating_mul(100);
        let mut eval_parsed = parsed.clone();
        eval_parsed.quality = Some(qm.clone());
        eval_parsed.quality_label = qm.quality.title().to_string();
        let eval_override = ScoreExplanation {
            policy_revision: None,
            parsed: eval_parsed,
            profile: profile.name.clone(),
            accepted: true,
            meets_cutoff: cutoff_met,
            base_quality_score,
            custom_format_score: cf_score,
            total_score: base_quality_score.saturating_add(cf_score),
            hits: Vec::new(),
            reject_reasons: Vec::new(),
        };

        let res = crate::DEFER_TRANSFER_FINISH
            .scope(
                (),
                IMPORT_BINDING.scope(
                    binding.id.clone(),
                    self.import_file_core(
                        &binding.catalog_item_id,
                        file_path,
                        &binding.release_title,
                        Some(binding.info_hash.clone()),
                        Some(planned_dest),
                        Some(eval_override),
                        None,
                        Some(mediainfo),
                        false,
                        Some(source_stamp),
                    ),
                ),
            )
            .await?;

        let disk_id = self
            .db
            .verified_media_file(&res.media_file_id)
            .await?
            .filter(|file| {
                file.catalog_item_id == binding.catalog_item_id
                    && file.path == res.dest_path
                    && file
                        .source_info_hash
                        .as_deref()
                        .is_some_and(|hash| hash.eq_ignore_ascii_case(&binding.info_hash))
            })
            .ok_or_else(|| {
                MonarrError::Storage("sports event imported file verification failed".into())
            })?;

        if let Some(sb) = matched_slot {
            self.db
                .stamp_target_slot(
                    Some(&binding.id),
                    &binding.info_hash,
                    sb.file_index,
                    &res.media_file_id,
                    disk_id.dev,
                    disk_id.ino,
                    now,
                )
                .await?;
        } else if let Some(actual_index) = slot_index {
            self.db
                .upsert_target_slots(
                    Some(&binding.id),
                    &[TransferFileBinding {
                        info_hash: binding.info_hash.to_ascii_lowercase(),
                        file_index: actual_index,
                        relative_path: fname.to_string(),
                        size_bytes: disk_id.size_bytes,
                        catalog_item_id: binding.catalog_item_id.clone(),
                        catalog_node_id: Some(marker_gate.node_id.clone()),
                        media_file_id: Some(res.media_file_id.clone()),
                        dev: Some(disk_id.dev),
                        ino: Some(disk_id.ino),
                        match_source: BindingMatchSource::GrabExact,
                        confidence: 1.0,
                        imported_at: Some(now),
                        updated_at: now,
                    }],
                )
                .await?;
        }

        let details = MediaFileDetailsRow {
            media_file_id: res.media_file_id.clone(),
            node_ids: vec![marker_gate.node_id.clone()],
            quality_json: json!(qm),
            custom_formats_json: json!(cf_names),
            release_group: parsed.release_group.clone(),
            scene_name: Some(binding.release_title.clone()),
            edition: None,
            languages_json: serde_json::to_value(&parsed.languages).unwrap_or_default(),
            original_file_path: Some(file_path.to_string_lossy().to_string()),
            updated_at: now,
        };
        self.db.upsert_media_file_details(&details).await?;

        nodes[event_idx].status = NodeStatus::Available;
        nodes[event_idx].cutoff_met = cutoff_met;
        nodes[event_idx].updated_at = now;
        self.db.upsert_catalog_node(&nodes[event_idx]).await?;

        let mut updated_item = item.clone();
        updated_item.status =
            SonarrDomain::compute_tv_item_status(&nodes, item.monitored, now).to_string();
        updated_item.updated_at = now;
        self.db.upsert_catalog_item(&updated_item).await?;

        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: file_path.to_path_buf(),
            dest_path: res.dest_path.clone(),
            hardlinked: res.hardlinked,
            media_file_id: Some(res.media_file_id.clone()),
            is_upgrade: false,
            quality_label: Some(res.quality_label.clone()),
            release_group: details.release_group,
            custom_format_score: Some(cf_score),
            season: None,
            episode: None,
            at: now,
        };
        self.db.record_import_event(&event).await?;
        self.events.publish(event);

        self.db
            .update_transfer_import_state(binding, TransferBindingState::Seeding)
            .await?;
        self.finish_transfer_import(item, &binding.info_hash, file_path, &res.media_file_id)
            .await?;

        Ok(Some(vec![res]))
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use chrono::TimeZone;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, MediaConfig};
    use monarr_core::sports::{
        EventScheduleWindow, IncomingSportsEvent, ProviderId, SportsCalendar, SportsEventRevision,
        SportsEventStatus,
    };
    use monarr_core::{EventBus, ImportMode};
    use monarr_db::rusqlite::TransactionBehavior;
    use monarr_db::sports::save_calendar_tx;
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    #[test]
    fn deterministic_event_dest_path_uses_events_dir_and_rejects_unsafe_root() {
        let now = Utc.with_ymd_and_hms(2026, 5, 1, 19, 0, 0).unwrap();
        let ev_id = ProviderId::new("sportradar", "ev-1").unwrap();
        let gate = ReplayGate {
            event_id: ev_id,
            revision: 1,
            node_id: "ev-node-1".into(),
        };
        let mut item = CatalogItem {
            id: "item-1".into(),
            kind: MediaKind::Tv,
            title: "Premier League".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/Premier League"),
            status: "continuing".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let node = CatalogNode {
            id: "ev-node-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: "City vs United".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };

        let dest =
            deterministic_event_dest_path(&item, &node, &gate, Path::new("/dl/event.mkv")).unwrap();
        assert!(dest.starts_with("/tv/Premier League/Events/"));
        assert!(dest
            .to_string_lossy()
            .contains("2026-05-01 City vs United ["));
        assert!(dest.to_string_lossy().ends_with("-r1].mkv"));

        item.root_path = PathBuf::from("/tv/../escape");
        assert!(
            deterministic_event_dest_path(&item, &node, &gate, Path::new("/dl/event.mkv")).is_err()
        );
    }

    #[tokio::test]
    async fn prepare_sports_replay_grab_rejects_stale_policy_revision() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("media/tv");
        std::fs::create_dir_all(&tv_root)?;

        let db = Database::open(&dir.path().join("sports_unit.db"))?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Premier League".into(),
                year: Some(2026),
                external_id: None,
                quality_profile: Some("HD-1080p".into()),
                monitored: true,
                root_path: Some(tv_root.join("Premier League")),
            })
            .await?;

        let start = Utc.with_ymd_and_hms(2026, 5, 1, 19, 0, 0).unwrap();
        let ev_node = CatalogNode {
            id: "ev-node-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: "City vs United".into(),
            monitored: true,
            air_or_release_at: Some(start),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: start,
            updated_at: start,
        };
        mgr.add_node(ev_node.clone()).await?;

        let ev_id = ProviderId::new("sportradar", "ev-1")?;
        let mut cal = SportsCalendar::new();
        let plan = cal.plan_apply(
            &IncomingSportsEvent {
                canonical_id: ev_id,
                catalog_item_id: item.id.clone(),
                catalog_node_id: ev_node.id.clone(),
                revision: SportsEventRevision {
                    revision: 1,
                    title: "City vs United".into(),
                    competition: "Premier League".into(),
                    home_competitor: Some("City".into()),
                    away_competitor: Some("United".into()),
                    doubleheader_game: None,
                    schedule: EventScheduleWindow::new(start, 0, Some("UTC".into()), Some(120))?,
                    status: SportsEventStatus::Completed,
                    postponed_to_utc: None,
                    aliases: BTreeSet::new(),
                    source_updated_at: start,
                },
                recording_refs: Vec::new(),
            },
            Utc::now(),
        )?;
        cal.apply_planned(plan)?;
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            save_calendar_tx(&tx, &cal)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let cand = ReleaseCandidate {
            id: "cand-ev-1".into(),
            indexer_id: "sports".into(),
            indexer_name: "Sports".into(),
            title: "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL".into(),
            download_url: "magnet:?xt=urn:btih:f001f001f001f001f001f001f001f001f001f001".into(),
            info_hash: Some("f001f001f001f001f001f001f001f001f001f001".into()),
            size_bytes: 1_000_000_000,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: Default::default(),
        };

        let (gate, _decision, eval) = evaluate_replay(
            &db,
            &item,
            std::slice::from_ref(&ev_node),
            std::slice::from_ref(&ev_node.id),
            &cand,
        )
        .await?;

        let mut bad_eval = eval.clone();
        bad_eval.policy_revision = Some("stale-rev".into());
        assert!(mgr
            .prepare_sports_replay_grab(
                &item,
                std::slice::from_ref(&ev_node),
                std::slice::from_ref(&ev_node.id),
                &cand,
                &bad_eval,
            )
            .await
            .is_err());

        let prepared = mgr
            .prepare_sports_replay_grab(
                &item,
                std::slice::from_ref(&ev_node),
                std::slice::from_ref(&ev_node.id),
                &cand,
                &eval,
            )
            .await?;
        assert_eq!(prepared, gate);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
