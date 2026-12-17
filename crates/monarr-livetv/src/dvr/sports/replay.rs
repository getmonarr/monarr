//! Verified completed sports DVR recording replay linking.
//!
//! Resolves only a caller-supplied DVR `recording_id`, verifies its trusted
//! `sports:` marker, `completed` status, registered `livetv:<id>` catalog
//! ownership, and on-disk `media_file_revisions` proof, then binds coverage
//! transactionally through [`SportsCalendar::plan_replay`] and
//! [`SportsCalendar::apply_planned_replay`].

use super::parse_sports_marker;
use crate::LiveTvEngine;
use chrono::{DateTime, Utc};
use monarr_core::sports::{IncomingReplay, RecordingRef, ReplayOutcome, ReplayVerification};
use monarr_core::{MonarrError, Result};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

impl LiveTvEngine {
    /// Link a verified, completed sports-marker DVR recording to its exact
    /// event, approved revision, and replay variant in the persisted
    /// [`SportsCalendar`].
    pub async fn livetv_sports_link_completed_recording(
        &self,
        recording_id: &str,
    ) -> Result<ReplayOutcome> {
        let rec_id = recording_id.trim();
        if rec_id.is_empty() {
            return Err(MonarrError::Parse(
                "missing recording_id for sports replay link".into(),
            ));
        }

        let rec = self
            .db
            .get_livetv_dvr_recording(rec_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("DVR recording '{rec_id}' not found")))?;

        let parsed = match parse_sports_marker(rec.subtitle.as_deref()) {
            Some(Ok(parsed)) => parsed,
            Some(Err(_)) => {
                return Err(MonarrError::Policy(format!(
                    "DVR recording '{rec_id}' has malformed sports marker"
                )));
            }
            None => {
                return Err(MonarrError::Policy(format!(
                    "DVR recording '{rec_id}' has no trusted sports marker"
                )));
            }
        };

        if rec.status != "completed" || rec.temp_ts_path.is_some() {
            return Err(MonarrError::Policy(format!(
                "DVR recording '{rec_id}' is not completed (status '{}')",
                rec.status
            )));
        }
        let out_str = rec.output_path.as_deref().ok_or_else(|| {
            MonarrError::Policy(format!(
                "completed DVR recording '{rec_id}' has no output_path"
            ))
        })?;
        let final_path = Path::new(out_str);

        let owner = format!("livetv:{rec_id}");
        let item = self.db.get_catalog_item(&owner).await?.ok_or_else(|| {
            MonarrError::Policy(format!(
                "completed DVR recording '{rec_id}' has no registered catalog owner"
            ))
        })?;
        if item.metadata_json["source_app"] != "livetv"
            || item.metadata_json["job_id"] != rec_id
            || item.root_path != final_path
            || self.db.catalog_item_has_identity_hold(&owner).await?
        {
            return Err(MonarrError::Policy(format!(
                "completed DVR recording '{rec_id}' failed registered media ownership check"
            )));
        }

        let files = self.db.list_media_files(Some(owner.clone())).await?;
        let [file] = files.as_slice() else {
            return Err(MonarrError::Policy(format!(
                "completed DVR recording '{rec_id}' must own exactly one active media file"
            )));
        };
        if file.path != final_path {
            return Err(MonarrError::Policy(format!(
                "completed DVR recording '{rec_id}' media file path mismatch"
            )));
        }

        let verified_file = self
            .db
            .verified_media_file(&file.id)
            .await?
            .ok_or_else(|| {
                MonarrError::Policy(format!(
                    "completed DVR recording '{rec_id}' failed on-disk media revision verification"
                ))
            })?;
        if verified_file.id != file.id
            || verified_file.catalog_item_id != owner
            || verified_file.path != final_path
        {
            return Err(MonarrError::Policy(format!(
                "completed DVR recording '{rec_id}' verified media file identity mismatch"
            )));
        }
        let media_rev = self.db.capture_file_revision(&verified_file).await?;

        let now = Utc::now();
        let recorded_at = DateTime::parse_from_rfc3339(&rec.updated_at)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or(verified_file.imported_at);
        let recording = RecordingRef::new(
            rec.id,
            Some(verified_file.id),
            None,
            recorded_at,
            parsed.revision,
        )?;
        let verification = ReplayVerification::new(now, "livetv-dvr", Some(media_rev.sha256()))?;
        let incoming = IncomingReplay {
            canonical_id: parsed.canonical_id,
            approved_revision: parsed.revision,
            variant: parsed.variant,
            recording,
            verification: Some(verification),
            aliases: BTreeSet::new(),
        };

        let outcome_slot = Arc::new(Mutex::new(None));
        let outcome_capture = Arc::clone(&outcome_slot);
        self.mutate_sports_calendar(move |cal| {
            let plan = cal.plan_replay(&incoming, now)?;
            let outcome = plan.outcome.clone();
            cal.apply_planned_replay(plan)?;
            let mut guard = outcome_capture
                .lock()
                .map_err(|_| MonarrError::Internal("replay outcome lock poisoned".into()))?;
            *guard = Some(outcome);
            Ok(())
        })
        .await?;

        let outcome = outcome_slot
            .lock()
            .map_err(|_| MonarrError::Internal("replay outcome lock poisoned".into()))?
            .take()
            .ok_or_else(|| {
                MonarrError::Internal("sports replay mutation did not produce an outcome".into())
            })?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvr::register_livetv_output;
    use crate::dvr::sports::{SportsCaptureHoldReason, SportsCaptureRequest};
    use crate::dvr::tests::test_engine;
    use crate::ingest::store_source_secret;
    use axum::http::header;
    use chrono::Duration;
    use monarr_core::sports::{
        EventScheduleWindow, IncomingSportsEvent, ProviderId, ReplayHoldReason, ReplayVariant,
        SportsEventRevision, SportsEventStatus,
    };
    use monarr_core::{LiveTvModuleConfig, MediaKind, MonarrEvent};
    use monarr_db::livetv::{
        LiveTvChannelRow, LiveTvDvrRecordingRow, LiveTvSourceRow, LiveTvVodMappingRow,
    };
    use serde_json::json;
    use std::path::PathBuf;
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    async fn seed_channel(engine: &LiveTvEngine, id: &str, name: &str) {
        let now = Utc::now().to_rfc3339();
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: id.into(),
                xc_stream_id: None,
                channel_number: Some(10.0),
                name: name.into(),
                slug: id.into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "none".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: Some("direct".into()),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now.clone(),
                updated_at: now,
            })
            .await
            .unwrap();
    }

    async fn apply_event(
        engine: &LiveTvEngine,
        canonical_id: &ProviderId,
        revision: u64,
        start_utc: DateTime<Utc>,
        status: SportsEventStatus,
    ) {
        let now = Utc::now();
        engine
            .livetv_sports_apply_event(IncomingSportsEvent {
                canonical_id: canonical_id.clone(),
                catalog_item_id: "cat-sports-replay".into(),
                catalog_node_id: "node-sports-replay".into(),
                revision: SportsEventRevision {
                    revision,
                    title: "City vs United".into(),
                    competition: "Premier League".into(),
                    home_competitor: Some("City".into()),
                    away_competitor: Some("United".into()),
                    doubleheader_game: None,
                    schedule: EventScheduleWindow::new(start_utc, 0, Some("UTC".into()), Some(120))
                        .unwrap(),
                    status,
                    postponed_to_utc: None,
                    aliases: BTreeSet::new(),
                    source_updated_at: now,
                },
                recording_refs: Vec::new(),
            })
            .await
            .unwrap();
    }

    async fn create_completed_sports_recording(
        engine: &LiveTvEngine,
        tv_root: &Path,
        rec_id: &str,
        channel_id: &str,
        title: &str,
        marker: &str,
        payload: &[u8],
    ) -> PathBuf {
        std::fs::create_dir_all(tv_root).unwrap();
        let out_path = tv_root.join(format!("{rec_id}.mkv"));
        std::fs::write(&out_path, payload).unwrap();
        register_livetv_output(engine, rec_id, title, MediaKind::Tv, &out_path)
            .await
            .unwrap();

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        engine
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: rec_id.into(),
                channel_id: channel_id.into(),
                channel_name: channel_id.into(),
                epg_programme_id: None,
                rule_id: None,
                title: title.into(),
                subtitle: Some(marker.into()),
                category: Some("Sports".into()),
                kind: "manual".into(),
                target_kind: "tv".into(),
                start_utc: (now - Duration::minutes(120)).timestamp(),
                stop_utc: now.timestamp(),
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "completed".into(),
                temp_ts_path: None,
                output_path: Some(out_path.to_string_lossy().into_owned()),
                bytes_written: i64::try_from(payload.len()).unwrap(),
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();
        out_path
    }

    #[tokio::test]
    async fn verified_replay_links_real_media_highlights_do_not_fulfill_and_holds_sibling_stale_and_reopen(
    ) {
        let dir = tempdir().unwrap();
        let movie_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        let staging = dir.path().join("staging");
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path()).with_media_roots(
            movie_root.clone(),
            tv_root.clone(),
            staging.clone(),
        );
        seed_channel(&engine, "ch-rep-1", "Replay Sports 1").await;
        seed_channel(&engine, "ch-rep-2", "Replay Sports 2").await;

        let now = Utc::now();
        let ev_main = ProviderId::new("sportradar", "replay-main").unwrap();
        let ev_stale = ProviderId::new("sportradar", "replay-stale").unwrap();
        apply_event(
            &engine,
            &ev_main,
            1,
            now + Duration::minutes(30),
            SportsEventStatus::Scheduled,
        )
        .await;
        apply_event(
            &engine,
            &ev_stale,
            1,
            now + Duration::minutes(30),
            SportsEventStatus::Scheduled,
        )
        .await;
        apply_event(
            &engine,
            &ev_stale,
            2,
            now + Duration::minutes(45),
            SportsEventStatus::Scheduled,
        )
        .await;

        create_completed_sports_recording(
            &engine,
            &tv_root,
            "rec-hl-real-1",
            "ch-rep-1",
            "City vs United [Highlights]",
            "sports:sportradar:replay-main@rev1:highlights",
            b"HIGHLIGHTS_REAL_MEDIA_BYTES",
        )
        .await;
        create_completed_sports_recording(
            &engine,
            &tv_root,
            "rec-full-real-1",
            "ch-rep-1",
            "City vs United",
            "sports:sportradar:replay-main@rev1:full_event",
            b"FULL_EVENT_REAL_MEDIA_BYTES",
        )
        .await;
        create_completed_sports_recording(
            &engine,
            &tv_root,
            "rec-full-sibling-1",
            "ch-rep-2",
            "City vs United",
            "sports:sportradar:replay-main@rev1:full_event",
            b"SIBLING_EVENT_REAL_MEDIA_BYTES",
        )
        .await;
        create_completed_sports_recording(
            &engine,
            &tv_root,
            "rec-full-stale-1",
            "ch-rep-2",
            "City vs United",
            "sports:sportradar:replay-stale@rev1:full_event",
            b"STALE_EVENT_REAL_MEDIA_BYTES",
        )
        .await;

        // 1. Highlights link succeeds but does NOT fulfill FullEvent.
        let hl_outcome = engine
            .livetv_sports_link_completed_recording("rec-hl-real-1")
            .await
            .unwrap();
        assert_eq!(
            hl_outcome,
            ReplayOutcome::Recorded {
                approved_revision: 1,
                variant: ReplayVariant::Highlights,
                fulfilled: false,
            }
        );
        let cal_after_hl = engine.livetv_sports_calendar().await.unwrap();
        assert!(!cal_after_hl.get(&ev_main).unwrap().is_fulfilled());

        let hl_arbitration = engine
            .livetv_dvr_arbitrate_sports_capture(
                &cal_after_hl,
                &SportsCaptureRequest::new(
                    ev_main.clone(),
                    1,
                    ReplayVariant::Highlights,
                    "ch-rep-2",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            hl_arbitration.hold_reason(),
            Some(&SportsCaptureHoldReason::VerifiedVariantReplayExists {
                variant: ReplayVariant::Highlights,
                recording_id: "rec-hl-real-1".into(),
            })
        );

        // 2. FullEvent link fulfills the event with verified checksum & media_file_id.
        let full_outcome = engine
            .livetv_sports_link_completed_recording("rec-full-real-1")
            .await
            .unwrap();
        assert_eq!(
            full_outcome,
            ReplayOutcome::Recorded {
                approved_revision: 1,
                variant: ReplayVariant::FullEvent,
                fulfilled: true,
            }
        );
        let cal_after_full = engine.livetv_sports_calendar().await.unwrap();
        let main_rec = cal_after_full.get(&ev_main).unwrap();
        assert!(main_rec.is_fulfilled());
        let cov = main_rec.full_event_coverage().unwrap();
        assert_eq!(cov.recording.recording_id, "rec-full-real-1");
        assert!(cov.recording.media_file_id.is_some());
        assert!(cov.verification.checksum.is_some());

        // 3. Duplicate link is idempotent and stable.
        let dup_outcome = engine
            .livetv_sports_link_completed_recording("rec-full-real-1")
            .await
            .unwrap();
        assert_eq!(
            dup_outcome,
            ReplayOutcome::IdempotentReplay {
                approved_revision: 1,
                variant: ReplayVariant::FullEvent,
                fulfilled: true,
            }
        );

        // 4. Sibling full recording is held without overwriting coverage.
        let sibling_outcome = engine
            .livetv_sports_link_completed_recording("rec-full-sibling-1")
            .await
            .unwrap();
        assert_eq!(
            sibling_outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::ConflictingFullCoverage {
                    approved_revision: 1,
                    existing_recording_id: "rec-full-real-1".into(),
                    incoming_recording_id: "rec-full-sibling-1".into(),
                },
            }
        );

        // 5. Stale revision recording is held and does not fulfill rev 2.
        let stale_outcome = engine
            .livetv_sports_link_completed_recording("rec-full-stale-1")
            .await
            .unwrap();
        assert_eq!(
            stale_outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::StaleReplay {
                    approved_revision: 1,
                    active_revision: 2,
                },
            }
        );

        // 6. Reopen persists fulfillment, holds, idempotency, and capture blocking.
        drop(engine);
        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path())
            .with_media_roots(movie_root, tv_root, staging);
        let reopened_cal = reopened.livetv_sports_calendar().await.unwrap();
        let reopened_main = reopened_cal.get(&ev_main).unwrap();
        assert!(reopened_main.is_fulfilled());
        assert_eq!(reopened_main.replay_coverage.len(), 2);
        assert_eq!(reopened_main.replay_holds.len(), 1);
        let reopened_stale = reopened_cal.get(&ev_stale).unwrap();
        assert!(!reopened_stale.is_fulfilled());
        assert_eq!(reopened_stale.replay_holds.len(), 1);

        let reopened_dup = reopened
            .livetv_sports_link_completed_recording("rec-full-real-1")
            .await
            .unwrap();
        assert_eq!(
            reopened_dup,
            ReplayOutcome::IdempotentReplay {
                approved_revision: 1,
                variant: ReplayVariant::FullEvent,
                fulfilled: true,
            }
        );

        let held_capture = reopened
            .livetv_dvr_arbitrate_sports_capture(
                &reopened_cal,
                &SportsCaptureRequest::new(ev_main, 1, ReplayVariant::FullEvent, "ch-rep-2"),
            )
            .await
            .unwrap();
        assert_eq!(
            held_capture.hold_reason(),
            Some(&SportsCaptureHoldReason::VerifiedFullReplayExists {
                recording_id: "rec-full-real-1".into(),
            })
        );
    }

    #[tokio::test]
    async fn verified_replay_rejects_tampered_media_unmarked_dvr_and_vod_publication() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/movie/u1/p1/901.mp4",
                axum::routing::get(|| async {
                    (
                        [
                            (header::CONTENT_TYPE, "video/mp4"),
                            (header::CONTENT_LENGTH, "14"),
                        ],
                        b"VODREPLAYBYTES".as_slice(),
                    )
                }),
            );
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let movie_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        let staging = dir.path().join("staging");
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path()).with_media_roots(
            movie_root,
            tv_root.clone(),
            staging,
        );
        seed_channel(&engine, "ch-sec-1", "Secure Sports 1").await;

        let now = Utc::now();
        let ev_tamper = ProviderId::new("sportradar", "replay-tamper").unwrap();
        apply_event(
            &engine,
            &ev_tamper,
            1,
            now + Duration::minutes(30),
            SportsEventStatus::Scheduled,
        )
        .await;

        // 1. Tampered on-disk file fails revision verification and cannot link.
        let tampered_path = create_completed_sports_recording(
            &engine,
            &tv_root,
            "rec-tamper-1",
            "ch-sec-1",
            "City vs United",
            "sports:sportradar:replay-tamper@rev1:full_event",
            b"ORIGINAL_MEDIA_BYTES",
        )
        .await;
        std::fs::write(&tampered_path, b"TAMPERED_MEDIA_BYTES").unwrap();
        assert!(engine
            .livetv_sports_link_completed_recording("rec-tamper-1")
            .await
            .is_err());
        assert!(!engine
            .livetv_sports_calendar()
            .await
            .unwrap()
            .get(&ev_tamper)
            .unwrap()
            .is_fulfilled());

        // 2. Unmarked completed DVR recording is rejected.
        std::fs::write(tv_root.join("rec-unmarked-1.mkv"), b"UNMARKED_BYTES").unwrap();
        register_livetv_output(
            &engine,
            "rec-unmarked-1",
            "Ordinary Show",
            MediaKind::Tv,
            &tv_root.join("rec-unmarked-1.mkv"),
        )
        .await
        .unwrap();
        let now_str = now.to_rfc3339();
        engine
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "rec-unmarked-1".into(),
                channel_id: "ch-sec-1".into(),
                channel_name: "ch-sec-1".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Ordinary Show".into(),
                subtitle: None,
                category: None,
                kind: "manual".into(),
                target_kind: "tv".into(),
                start_utc: (now - Duration::minutes(60)).timestamp(),
                stop_utc: now.timestamp(),
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "completed".into(),
                temp_ts_path: None,
                output_path: Some(
                    tv_root
                        .join("rec-unmarked-1.mkv")
                        .to_string_lossy()
                        .into_owned(),
                ),
                bytes_written: 14,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();
        assert!(engine
            .livetv_sports_link_completed_recording("rec-unmarked-1")
            .await
            .is_err());

        // 3. Verified VOD publication succeeds on disk/catalog but cannot be linked as a DVR replay.
        let mut ev_rx = engine.events().subscribe();
        engine
            .db()
            .upsert_livetv_source(&LiveTvSourceRow {
                id: "xc-vod-sec".into(),
                name: "XC VOD".into(),
                kind: "xtream".into(),
                enabled: true,
                priority: 1,
                host_hint: Some("127.0.0.1".into()),
                vault_secret_key: Some("livetv.source.xc-vod-sec".into()),
                user_agent: None,
                max_connections: 1,
                allow_private_ip: true,
                refresh_interval_secs: 3600,
                filter_groups_json: "[]".into(),
                max_streams_cap: 100,
                account_status: None,
                account_expires_at: None,
                upstream_max_conns: None,
                last_sync_at: None,
                last_sync_streams: 0,
                last_error: None,
                sync_vod: true,
                sync_series: true,
                filter_vod_categories_json: "[]".into(),
                filter_series_categories_json: "[]".into(),
                dvr_preempt_live: true,
                default_stream_format: "ts".into(),
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();
        store_source_secret(
            engine.db(),
            engine.vault(),
            "xc-vod-sec",
            "XC VOD",
            &crate::ingest::SourceSecretPayload {
                url: None,
                file_path: None,
                server_url: Some(format!("http://{addr}")),
                username: Some("u1".into()),
                password: Some("p1".into()),
                headers: Default::default(),
            },
        )
        .await
        .unwrap();
        engine
            .db()
            .upsert_livetv_vod_mappings_batch(&[LiveTvVodMappingRow {
                id: "vod-sec-1".into(),
                source_id: "xc-vod-sec".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "901".into(),
                title: "Sports Doc".into(),
                year: Some(2025),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: None,
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now_str.clone(),
                updated_at: now_str,
            }])
            .await
            .unwrap();
        let queued = engine
            .livetv_vod_queue_download(json!({ "vod_id": "vod-sec-1" }))
            .await
            .unwrap();
        let vdl_id = queued["id"].as_str().unwrap().to_string();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if matches!(
                    ev_rx.recv().await,
                    Ok(MonarrEvent::LiveTvVodDownloaded { ref download_id, .. }) if download_id == &vdl_id
                ) {
                    break;
                }
            }
        })
        .await
        .expect("VOD download timed out");
        assert!(engine
            .livetv_sports_link_completed_recording(&vdl_id)
            .await
            .is_err());

        srv.abort();
    }
}
