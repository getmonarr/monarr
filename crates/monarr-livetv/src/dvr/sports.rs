//! Guarded sports-event DVR capture arbitration.
//!
//! Bridges `monarr_core::sports` revision/replay planning with `LiveTvEngine`'s
//! persisted DVR schedule and tuner reservation state without introducing
//! automatic timers or a parallel source of truth.

mod replay;
mod store;

use crate::LiveTvEngine;
use monarr_core::sports::{
    ProviderId, ReplayVariant, SportsCalendar, SportsEventRecord, SportsEventStatus,
};
use monarr_core::{MonarrError, Result};
use monarr_db::livetv::LiveTvDvrRecordingRow;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

static SPORTS_ARBITRATION_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Explicit synthetic sports event and variant capture request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SportsCaptureRequest {
    pub canonical_id: ProviderId,
    pub expected_revision: u64,
    pub variant: ReplayVariant,
    pub channel_id: String,
    pub pre_pad_mins: Option<i64>,
    pub post_pad_mins: Option<i64>,
    pub target_kind: Option<String>,
}

impl SportsCaptureRequest {
    pub fn new(
        canonical_id: ProviderId,
        expected_revision: u64,
        variant: ReplayVariant,
        channel_id: impl Into<String>,
    ) -> Self {
        Self {
            canonical_id,
            expected_revision,
            variant,
            channel_id: channel_id.into(),
            pre_pad_mins: None,
            post_pad_mins: None,
            target_kind: None,
        }
    }
}

/// Reason a sports capture request was held instead of authorizing a DVR start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SportsCaptureHoldReason {
    UnknownEvent,
    ObsoleteRevision {
        expected_revision: u64,
        active_revision: u64,
    },
    IneligibleEventStatus {
        status: SportsEventStatus,
    },
    EventHasActiveHold,
    VerifiedFullReplayExists {
        recording_id: String,
    },
    VerifiedVariantReplayExists {
        variant: ReplayVariant,
        recording_id: String,
    },
    CancelledTimer {
        recording_id: String,
    },
    InterruptedRecordingPreserved {
        recording_id: String,
        temp_ts_path: Option<String>,
    },
    BusyTuner {
        channel_id: String,
        conflicting_recording_id: Option<String>,
    },
    DuplicateActiveOrScheduled {
        recording_id: String,
        status: String,
    },
    UnsupportedVariant {
        variant: ReplayVariant,
    },
}

/// Result of guarded sports capture arbitration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SportsCaptureDecision {
    Authorized {
        recording_id: String,
        canonical_id: ProviderId,
        revision: u64,
        variant: ReplayVariant,
        channel_id: String,
    },
    Held {
        reason: SportsCaptureHoldReason,
    },
}

impl SportsCaptureDecision {
    pub fn is_authorized(&self) -> bool {
        matches!(self, Self::Authorized { .. })
    }

    pub fn recording_id(&self) -> Option<&str> {
        match self {
            Self::Authorized { recording_id, .. } => Some(recording_id.as_str()),
            Self::Held { .. } => None,
        }
    }

    pub fn hold_reason(&self) -> Option<&SportsCaptureHoldReason> {
        match self {
            Self::Authorized { .. } => None,
            Self::Held { reason } => Some(reason),
        }
    }
}

/// Reason a scheduled sports-marker DVR recording was held at launch admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SportsLaunchHoldReason {
    MissingPersistedCalendar,
    MalformedSportsMarker,
    ScheduleMismatch,
    CaptureHold(SportsCaptureHoldReason),
}

/// Launch-time admission outcome for a due sports-marker DVR recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SportsLaunchAdmission {
    Admitted {
        recording_id: String,
        canonical_id: ProviderId,
        revision: u64,
        variant: ReplayVariant,
    },
    Held {
        recording_id: String,
        reason: SportsLaunchHoldReason,
    },
}

/// Summary of a guarded DVR launch pass with explicit sports-calendar admission.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SportsLaunchReport {
    pub launched_recording_ids: Vec<String>,
    pub held_sports_recordings: Vec<SportsLaunchAdmission>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSportsMarker {
    canonical_id: ProviderId,
    revision: u64,
    variant: ReplayVariant,
}

fn parse_sports_marker(
    subtitle: Option<&str>,
) -> Option<std::result::Result<ParsedSportsMarker, SportsLaunchHoldReason>> {
    let sub = subtitle?.trim();
    let rest = sub.strip_prefix("sports:")?;
    let Some((canonical_str, rev_and_variant)) = rest.rsplit_once("@rev") else {
        return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker));
    };
    let Some((provider, external_id)) = canonical_str.split_once(':') else {
        return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker));
    };
    let Ok(canonical_id) = ProviderId::new(provider, external_id) else {
        return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker));
    };
    let Some((rev_str, variant_str)) = rev_and_variant.split_once(':') else {
        return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker));
    };
    let Ok(revision) = rev_str.parse::<u64>() else {
        return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker));
    };
    let variant = match variant_str {
        "full_event" => ReplayVariant::FullEvent,
        "highlights" => ReplayVariant::Highlights,
        _ => return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker)),
    };
    if variant.validate().is_err() {
        return Some(Err(SportsLaunchHoldReason::MalformedSportsMarker));
    }
    Some(Ok(ParsedSportsMarker {
        canonical_id,
        revision,
        variant,
    }))
}

pub(super) fn is_sports_marker_recording(row: &LiveTvDvrRecordingRow) -> bool {
    row.subtitle.as_deref().is_some_and(|s| {
        let trimmed = s.trim_start();
        trimmed.starts_with("sports:") && trimmed.contains("@rev")
    })
}

fn check_event_eligibility(
    event: &SportsEventRecord,
    expected_revision: u64,
    variant: &ReplayVariant,
) -> std::result::Result<(i64, i64, String, u64), SportsCaptureHoldReason> {
    let active_rev = event.active_revision.revision;
    if expected_revision != active_rev {
        return Err(SportsCaptureHoldReason::ObsoleteRevision {
            expected_revision,
            active_revision: active_rev,
        });
    }

    if event
        .holds
        .iter()
        .any(|h| h.held_revision.revision == active_rev)
    {
        return Err(SportsCaptureHoldReason::EventHasActiveHold);
    }

    let Some(intent) = event.timer_intent() else {
        return Err(SportsCaptureHoldReason::IneligibleEventStatus {
            status: event.active_revision.status,
        });
    };

    if intent.revision != expected_revision {
        return Err(SportsCaptureHoldReason::ObsoleteRevision {
            expected_revision,
            active_revision: intent.revision,
        });
    }

    if !matches!(
        variant,
        ReplayVariant::FullEvent | ReplayVariant::Highlights
    ) {
        return Err(SportsCaptureHoldReason::UnsupportedVariant {
            variant: variant.clone(),
        });
    }

    if variant.is_full_event() {
        if let Some(coverage) = event.full_event_coverage() {
            return Err(SportsCaptureHoldReason::VerifiedFullReplayExists {
                recording_id: coverage.recording.recording_id.clone(),
            });
        }
    } else if let Some(coverage) = event
        .replay_coverage
        .iter()
        .find(|c| c.approved_revision == active_rev && &c.variant == variant)
    {
        return Err(SportsCaptureHoldReason::VerifiedVariantReplayExists {
            variant: variant.clone(),
            recording_id: coverage.recording.recording_id.clone(),
        });
    }

    let start_utc = intent.start_utc.timestamp();
    let stop_utc = intent
        .end_utc
        .map(|end| end.timestamp())
        .unwrap_or_else(|| start_utc + 3600);
    let rec_title = variant_title(&intent.title, variant);
    Ok((start_utc, stop_utc, rec_title, intent.revision))
}

#[allow(clippy::too_many_arguments)]
fn check_existing_event_recordings(
    existing: &[LiveTvDvrRecordingRow],
    exclude_id: Option<&str>,
    event: &SportsEventRecord,
    canonical_id: &ProviderId,
    variant: &ReplayVariant,
    channel_id: &str,
    rec_title: &str,
    start_utc: i64,
) -> Option<SportsCaptureHoldReason> {
    for row in existing {
        if exclude_id == Some(row.id.as_str()) {
            continue;
        }
        if !recording_matches_event_variant(
            row,
            event,
            canonical_id,
            variant,
            channel_id,
            rec_title,
            start_utc,
        ) {
            continue;
        }

        if row.temp_ts_path.is_some()
            || (super::is_tuner_or_remux_active_status(&row.status)
                && !super::is_dvr_job_active(&row.id))
        {
            return Some(SportsCaptureHoldReason::InterruptedRecordingPreserved {
                recording_id: row.id.clone(),
                temp_ts_path: row.temp_ts_path.clone(),
            });
        }

        if row.status == "cancelled" {
            return Some(SportsCaptureHoldReason::CancelledTimer {
                recording_id: row.id.clone(),
            });
        }

        if super::is_active_or_scheduled_status(&row.status) || row.status == "completed" {
            return Some(SportsCaptureHoldReason::DuplicateActiveOrScheduled {
                recording_id: row.id.clone(),
                status: row.status.clone(),
            });
        }
    }
    None
}

/// Revalidate a scheduled sports-marker recording against a durable `SportsCalendar`
/// before it consumes a tuner. Returns `None` for ordinary (non-sports-marker) recordings.
pub(super) fn validate_sports_launch_admission(
    rec: &LiveTvDvrRecordingRow,
    calendar: Option<&SportsCalendar>,
    existing: &[LiveTvDvrRecordingRow],
) -> Option<SportsLaunchAdmission> {
    let parsed = match parse_sports_marker(rec.subtitle.as_deref())? {
        Ok(p) => p,
        Err(reason) => {
            return Some(SportsLaunchAdmission::Held {
                recording_id: rec.id.clone(),
                reason,
            });
        }
    };

    let Some(calendar) = calendar else {
        return Some(SportsLaunchAdmission::Held {
            recording_id: rec.id.clone(),
            reason: SportsLaunchHoldReason::MissingPersistedCalendar,
        });
    };

    let Some(event) = calendar.get(&parsed.canonical_id) else {
        return Some(SportsLaunchAdmission::Held {
            recording_id: rec.id.clone(),
            reason: SportsLaunchHoldReason::CaptureHold(SportsCaptureHoldReason::UnknownEvent),
        });
    };

    let (start_utc, stop_utc, rec_title, _intent_rev) =
        match check_event_eligibility(event, parsed.revision, &parsed.variant) {
            Ok(v) => v,
            Err(reason) => {
                return Some(SportsLaunchAdmission::Held {
                    recording_id: rec.id.clone(),
                    reason: SportsLaunchHoldReason::CaptureHold(reason),
                });
            }
        };

    if rec.start_utc != start_utc || rec.stop_utc != stop_utc || rec.title != rec_title {
        return Some(SportsLaunchAdmission::Held {
            recording_id: rec.id.clone(),
            reason: SportsLaunchHoldReason::ScheduleMismatch,
        });
    }

    if rec.temp_ts_path.is_some() {
        return Some(SportsLaunchAdmission::Held {
            recording_id: rec.id.clone(),
            reason: SportsLaunchHoldReason::CaptureHold(
                SportsCaptureHoldReason::InterruptedRecordingPreserved {
                    recording_id: rec.id.clone(),
                    temp_ts_path: rec.temp_ts_path.clone(),
                },
            ),
        });
    }

    if let Some(reason) = check_existing_event_recordings(
        existing,
        Some(rec.id.as_str()),
        event,
        &parsed.canonical_id,
        &parsed.variant,
        &rec.channel_id,
        &rec_title,
        start_utc,
    ) {
        return Some(SportsLaunchAdmission::Held {
            recording_id: rec.id.clone(),
            reason: SportsLaunchHoldReason::CaptureHold(reason),
        });
    }

    Some(SportsLaunchAdmission::Admitted {
        recording_id: rec.id.clone(),
        canonical_id: parsed.canonical_id,
        revision: parsed.revision,
        variant: parsed.variant,
    })
}

fn variant_slug(variant: &ReplayVariant) -> &'static str {
    match variant {
        ReplayVariant::FullEvent => "full_event",
        ReplayVariant::Highlights => "highlights",
        ReplayVariant::Feed { .. } => "feed",
        ReplayVariant::Multipart { .. } => "multipart",
    }
}

fn sports_marker(canonical_id: &ProviderId, revision: u64, variant: &ReplayVariant) -> String {
    format!(
        "sports:{}@rev{}:{}",
        canonical_id,
        revision,
        variant_slug(variant)
    )
}

fn variant_title(base_title: &str, variant: &ReplayVariant) -> String {
    match variant {
        ReplayVariant::FullEvent => base_title.to_string(),
        ReplayVariant::Highlights => format!("{base_title} [Highlights]"),
        ReplayVariant::Feed { label } => format!("{base_title} [{label}]"),
        ReplayVariant::Multipart { part, .. } => format!("{base_title} [Part {part}]"),
    }
}

fn recording_matches_event_variant(
    row: &LiveTvDvrRecordingRow,
    event: &SportsEventRecord,
    canonical_id: &ProviderId,
    variant: &ReplayVariant,
    channel_id: &str,
    expected_title: &str,
    start_utc: i64,
) -> bool {
    let event_prefix = format!("sports:{canonical_id}@");
    let expected_suffix = format!(":{}", variant_slug(variant));
    if let Some(sub) = row.subtitle.as_deref() {
        if sub.starts_with(&event_prefix) {
            return sub.ends_with(&expected_suffix);
        }
    }

    if variant.is_full_event()
        && event
            .recording_refs
            .iter()
            .any(|rf| rf.recording_id == row.id)
    {
        return true;
    }

    row.channel_id == channel_id && row.title == expected_title && row.start_utc == start_utc
}

impl LiveTvEngine {
    /// Arbitrate whether an explicit synthetic sports event and variant may authorize
    /// a persisted DVR capture through the existing DVR scheduler and tuner guards.
    pub async fn livetv_dvr_arbitrate_sports_capture(
        &self,
        calendar: &SportsCalendar,
        req: &SportsCaptureRequest,
    ) -> Result<SportsCaptureDecision> {
        req.variant.validate()?;
        let channel_id = req.channel_id.trim();
        if channel_id.is_empty() {
            return Err(MonarrError::Parse(
                "missing channel_id for sports DVR arbitration".into(),
            ));
        }

        // Serialize concurrent arbitration checks against persisted DVR state and active tuners.
        let _arbitration_guard = SPORTS_ARBITRATION_LOCK.lock().await;

        let Some(event) = calendar.get(&req.canonical_id) else {
            return Ok(SportsCaptureDecision::Held {
                reason: SportsCaptureHoldReason::UnknownEvent,
            });
        };

        let (start_utc, stop_utc, rec_title, intent_rev) =
            match check_event_eligibility(event, req.expected_revision, &req.variant) {
                Ok(v) => v,
                Err(reason) => {
                    return Ok(SportsCaptureDecision::Held { reason });
                }
            };

        let pre_pad_mins = req
            .pre_pad_mins
            .unwrap_or(self.cfg.dvr_default_pre_pad_mins)
            .clamp(0, 60);
        let post_pad_mins = req
            .post_pad_mins
            .unwrap_or(self.cfg.dvr_default_post_pad_mins)
            .clamp(0, 60);
        let (eff_win_start, eff_win_stop) =
            super::recording_window(start_utc, stop_utc, pre_pad_mins, post_pad_mins);

        let marker = sports_marker(&req.canonical_id, intent_rev, &req.variant);
        let existing = self.db.list_livetv_dvr_recordings(None).await?;

        if let Some(reason) = check_existing_event_recordings(
            &existing,
            None,
            event,
            &req.canonical_id,
            &req.variant,
            channel_id,
            &rec_title,
            start_utc,
        ) {
            return Ok(SportsCaptureDecision::Held { reason });
        }

        let now_ts = chrono::Utc::now().timestamp();
        let imminent = eff_win_start <= now_ts.saturating_add(60);

        if let Some(active_id) = super::ACTIVE_DVR_STATE
            .lock()
            .ok()
            .and_then(|g| g.capturing_channels.get(channel_id).cloned())
        {
            let blocks_window = match existing.iter().find(|r| r.id == active_id) {
                Some(row) => {
                    let (r_win_start, r_win_stop) = super::recording_window(
                        row.start_utc,
                        row.stop_utc,
                        row.pre_pad_mins,
                        row.post_pad_mins,
                    );
                    imminent
                        || super::windows_overlap(
                            r_win_start,
                            r_win_stop,
                            eff_win_start,
                            eff_win_stop,
                        )
                }
                // Unknown end time for an untracked in-memory active capture: hold within the next hour,
                // without blocking events scheduled further into the future.
                None => eff_win_start <= now_ts.saturating_add(3600),
            };
            if blocks_window {
                return Ok(SportsCaptureDecision::Held {
                    reason: SportsCaptureHoldReason::BusyTuner {
                        channel_id: channel_id.to_string(),
                        conflicting_recording_id: Some(active_id),
                    },
                });
            }
        }

        for row in &existing {
            if row.channel_id != channel_id {
                continue;
            }
            let (r_win_start, r_win_stop) = super::recording_window(
                row.start_utc,
                row.stop_utc,
                row.pre_pad_mins,
                row.post_pad_mins,
            );
            let overlaps =
                super::windows_overlap(r_win_start, r_win_stop, eff_win_start, eff_win_stop);
            if super::is_tuner_or_remux_active_status(&row.status) && (overlaps || imminent) {
                return Ok(SportsCaptureDecision::Held {
                    reason: SportsCaptureHoldReason::BusyTuner {
                        channel_id: channel_id.to_string(),
                        conflicting_recording_id: Some(row.id.clone()),
                    },
                });
            }
            if row.status == "scheduled" && overlaps {
                return Ok(SportsCaptureDecision::Held {
                    reason: SportsCaptureHoldReason::BusyTuner {
                        channel_id: channel_id.to_string(),
                        conflicting_recording_id: Some(row.id.clone()),
                    },
                });
            }
        }

        if imminent {
            let bound = self
                .db
                .list_livetv_channel_bound_streams(channel_id)
                .await?;
            let enabled_bound: Vec<_> = bound.into_iter().filter(|b| b.binding.enabled).collect();
            if !enabled_bound.is_empty() {
                let mut any_slot_available = false;
                for b in &enabled_bound {
                    if let Some(src) = self.db.get_livetv_source(&b.stream.source_id).await? {
                        let max_conns = usize::try_from(src.max_connections.max(1)).unwrap_or(1);
                        if self.hub().has_available_provider_slot(&src.id, max_conns) {
                            any_slot_available = true;
                            break;
                        }
                    }
                }
                if !any_slot_available {
                    return Ok(SportsCaptureDecision::Held {
                        reason: SportsCaptureHoldReason::BusyTuner {
                            channel_id: channel_id.to_string(),
                            conflicting_recording_id: None,
                        },
                    });
                }
            }
        }

        let scheduled = self
            .schedule_dvr_recording_inner(
                json!({
                    "channel_id": channel_id,
                    "title": rec_title,
                    "subtitle": marker,
                    "category": "Sports",
                    "start_utc": start_utc,
                    "stop_utc": stop_utc,
                    "pre_pad_mins": pre_pad_mins,
                    "post_pad_mins": post_pad_mins,
                    "target_kind": req.target_kind.as_deref().unwrap_or("tv"),
                }),
                false,
            )
            .await?;

        let recording_id = scheduled["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                MonarrError::Internal("DVR scheduler did not return recording id".into())
            })?;

        Ok(SportsCaptureDecision::Authorized {
            recording_id,
            canonical_id: req.canonical_id.clone(),
            revision: intent_rev,
            variant: req.variant.clone(),
            channel_id: channel_id.to_string(),
        })
    }

    /// Explicitly admit and launch due DVR recordings using a caller-supplied durable
    /// `SportsCalendar` to revalidate any scheduled sports-marker recordings before they
    /// consume a tuner.
    pub async fn livetv_dvr_launch_due_with_sports_calendar(
        &self,
        app_cancel: &CancellationToken,
        calendar: &SportsCalendar,
    ) -> SportsLaunchReport {
        self.launch_due_dvr_recordings_with_calendar(app_cancel, Some(calendar))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvr::tests::test_engine;
    use crate::dvr::{
        recover_interrupted_dvr_and_vod, ActiveChannelCaptureGuard, ActiveDvrGuard,
        ACTIVE_DVR_STATE,
    };
    use chrono::{Duration, Utc};
    use monarr_core::sports::{
        EventScheduleWindow, IncomingReplay, IncomingSportsEvent, RecordingRef, ReplayVerification,
        SportsEventRevision,
    };
    use monarr_core::LiveTvModuleConfig;
    use monarr_db::livetv::{
        encrypt_livetv_stream_url, LiveTvChannelRow, LiveTvChannelStreamRow, LiveTvSourceRow,
        LiveTvStreamProfileRow, LiveTvStreamRow,
    };
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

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

    fn valid_ts_chunk(packets: usize) -> Vec<u8> {
        let mut buf = vec![0u8; packets * 188];
        for i in 0..packets {
            let base = i * 188;
            buf[base] = 0x47;
            buf[base + 1] = 0x1F;
            buf[base + 2] = 0xFF;
            buf[base + 3] = 0x10;
        }
        buf
    }

    async fn spawn_loopback_ts_server(
        cancel: CancellationToken,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let chunk = Arc::new(valid_ts_chunk(16));

        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut sock, _)) = accepted else {
                            break;
                        };
                        let conn_cancel = cancel.child_token();
                        let chunk_c = Arc::clone(&chunk);
                        tokio::spawn(async move {
                            let mut req_buf = [0u8; 2048];
                            let mut read_total = 0usize;
                            while read_total < req_buf.len() {
                                let Ok(Ok(n)) = tokio::time::timeout(
                                    std::time::Duration::from_secs(2),
                                    sock.read(&mut req_buf[read_total..]),
                                )
                                .await
                                else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                read_total += n;
                                if req_buf[..read_total].windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            if sock
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n",
                                )
                                .await
                                .is_err()
                            {
                                return;
                            }
                            loop {
                                if sock.write_all(&chunk_c).await.is_err() {
                                    break;
                                }
                                if sock.flush().await.is_err() {
                                    break;
                                }
                                tokio::select! {
                                    _ = conn_cancel.cancelled() => break,
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                                }
                            }
                        });
                    }
                }
            }
        });

        (port, handle)
    }

    async fn seed_loopback_ts_channel(engine: &LiveTvEngine, id: &str, name: &str, port: u16) {
        let now = Utc::now().to_rfc3339();
        let profile_id = format!("prof-{id}");
        let source_id = format!("src-{id}");
        let stream_id = format!("stream-{id}");

        engine
            .db()
            .upsert_livetv_stream_profile(&LiveTvStreamProfileRow {
                id: profile_id.clone(),
                name: format!("{name} Direct TS"),
                kind: "direct_ts".into(),
                output_format: "mpegts".into(),
                audio_codec: "copy".into(),
                hw_accel_override: None,
                ffmpeg_args_json: "[]".into(),
                user_agent_override: None,
                startup_timeout_secs: 5,
                read_timeout_secs: 5,
                allow_redirect_expose: false,
                is_default: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();

        engine
            .db()
            .upsert_livetv_source(&LiveTvSourceRow {
                id: source_id.clone(),
                name: format!("{name} Loopback Source"),
                kind: "custom".into(),
                enabled: true,
                priority: 1,
                host_hint: Some("127.0.0.1".into()),
                vault_secret_key: None,
                user_agent: None,
                max_connections: 1,
                allow_private_ip: true,
                refresh_interval_secs: 3600,
                filter_groups_json: "[]".into(),
                max_streams_cap: 100,
                account_status: Some("active".into()),
                account_expires_at: None,
                upstream_max_conns: Some(1),
                last_sync_at: Some(now.clone()),
                last_sync_streams: 1,
                last_error: None,
                sync_vod: false,
                sync_series: false,
                filter_vod_categories_json: "[]".into(),
                filter_series_categories_json: "[]".into(),
                dvr_preempt_live: true,
                default_stream_format: "ts".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();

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
                stream_profile_id: Some(profile_id),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();

        let url = format!("http://127.0.0.1:{port}/{id}.ts");
        let (ct, nonce, hint) =
            encrypt_livetv_stream_url(engine.vault(), &stream_id, &url).unwrap();
        engine
            .db()
            .upsert_livetv_stream(&LiveTvStreamRow {
                id: stream_id.clone(),
                source_id,
                external_id: stream_id.clone(),
                stream_kind: "live".into(),
                name: name.into(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo_hint: None,
                group_title: None,
                tvg_chno: Some(10.0),
                container_ext: Some("ts".into()),
                url_ciphertext: Some(ct),
                url_nonce: Some(nonce),
                url_display_hint: Some(hint),
                codec_hint_json: None,
                catchup_meta_json: None,
                last_seen_at: now,
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            })
            .await
            .unwrap();

        engine
            .db()
            .set_livetv_channel_streams(
                id,
                &[LiveTvChannelStreamRow {
                    channel_id: id.into(),
                    stream_id,
                    priority: 0,
                    enabled: true,
                    profile_override_id: None,
                }],
            )
            .await
            .unwrap();
    }

    fn apply_synthetic_event(
        calendar: &mut SportsCalendar,
        canonical_id: &ProviderId,
        revision: u64,
        start_utc: chrono::DateTime<Utc>,
        status: SportsEventStatus,
    ) {
        let now = Utc::now();
        let incoming = IncomingSportsEvent {
            canonical_id: canonical_id.clone(),
            catalog_item_id: "cat-sports-1".into(),
            catalog_node_id: "node-sports-1".into(),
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
        };
        let plan = calendar.plan_apply(&incoming, now).unwrap();
        calendar.apply_planned(plan).unwrap();
    }

    #[tokio::test]
    async fn sports_arbitration_blocks_obsolete_revision_canceled_timer_verified_replay_and_busy_tuner(
    ) {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        seed_channel(&engine, "ch-sports-1", "Sports 1").await;
        seed_channel(&engine, "ch-sports-2", "Sports 2").await;

        let now = Utc::now();
        let event_id = ProviderId::new("sportradar", "match-100").unwrap();
        let mut calendar = SportsCalendar::new();
        apply_synthetic_event(
            &mut calendar,
            &event_id,
            1,
            now + Duration::minutes(30),
            SportsEventStatus::Scheduled,
        );
        apply_synthetic_event(
            &mut calendar,
            &event_id,
            2,
            now + Duration::minutes(45),
            SportsEventStatus::Scheduled,
        );

        // 1. Obsolete kickoff revision cannot authorize capture.
        let obsolete = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(
                    event_id.clone(),
                    1,
                    ReplayVariant::FullEvent,
                    "ch-sports-1",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            obsolete.hold_reason(),
            Some(&SportsCaptureHoldReason::ObsoleteRevision {
                expected_revision: 1,
                active_revision: 2,
            })
        );

        // 2. Unsupported variant stays held.
        let unsupported = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(
                    event_id.clone(),
                    2,
                    ReplayVariant::Feed {
                        label: "Alt Cam".into(),
                    },
                    "ch-sports-1",
                ),
            )
            .await
            .unwrap();
        assert!(matches!(
            unsupported.hold_reason(),
            Some(SportsCaptureHoldReason::UnsupportedVariant { .. })
        ));

        // 3. Verified Highlights replay stays distinct and does NOT block FullEvent.
        let hl_plan = calendar
            .plan_replay(
                &IncomingReplay {
                    canonical_id: event_id.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::Highlights,
                    recording: RecordingRef::new("rec-hl-1", Some("mf-hl-1".into()), None, now, 2)
                        .unwrap(),
                    verification: Some(
                        ReplayVerification::new(now, "sports-verifier", None).unwrap(),
                    ),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        calendar.apply_planned_replay(hl_plan).unwrap();
        assert!(!calendar.get(&event_id).unwrap().is_fulfilled());

        // 4. Busy tuner on ch-sports-1 blocks FullEvent capture.
        let (_job_guard, _cap_guard) = {
            let mut g = ACTIVE_DVR_STATE.lock().unwrap();
            g.jobs.insert("dvr-busy".into(), CancellationToken::new());
            g.capturing_channels
                .insert("ch-sports-1".into(), "dvr-busy".into());
            (
                ActiveDvrGuard("dvr-busy".into()),
                ActiveChannelCaptureGuard {
                    channel_id: "ch-sports-1".into(),
                    rec_id: "dvr-busy".into(),
                },
            )
        };
        let busy = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(
                    event_id.clone(),
                    2,
                    ReplayVariant::FullEvent,
                    "ch-sports-1",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            busy.hold_reason(),
            Some(&SportsCaptureHoldReason::BusyTuner {
                channel_id: "ch-sports-1".into(),
                conflicting_recording_id: Some("dvr-busy".into()),
            })
        );
        drop(_cap_guard);
        drop(_job_guard);

        // 5. Authorize FullEvent on free tuner, then cancel timer -> subsequent selection stays held.
        let auth = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(
                    event_id.clone(),
                    2,
                    ReplayVariant::FullEvent,
                    "ch-sports-1",
                ),
            )
            .await
            .unwrap();
        let rec_id = auth.recording_id().unwrap().to_string();
        engine.livetv_dvr_stop_recording(&rec_id).await.unwrap();

        let after_cancel = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(
                    event_id.clone(),
                    2,
                    ReplayVariant::FullEvent,
                    "ch-sports-1",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            after_cancel.hold_reason(),
            Some(&SportsCaptureHoldReason::CancelledTimer {
                recording_id: rec_id,
            })
        );

        // 6. Existing verified FullEvent replay blocks new FullEvent capture on another channel.
        let event_id_2 = ProviderId::new("sportradar", "match-200").unwrap();
        apply_synthetic_event(
            &mut calendar,
            &event_id_2,
            1,
            now + Duration::minutes(60),
            SportsEventStatus::Scheduled,
        );
        let full_plan = calendar
            .plan_replay(
                &IncomingReplay {
                    canonical_id: event_id_2.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-full-2",
                        Some("mf-full-2".into()),
                        None,
                        now,
                        1,
                    )
                    .unwrap(),
                    verification: Some(
                        ReplayVerification::new(now, "sports-verifier", None).unwrap(),
                    ),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        calendar.apply_planned_replay(full_plan).unwrap();

        let full_held = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(event_id_2, 1, ReplayVariant::FullEvent, "ch-sports-2"),
            )
            .await
            .unwrap();
        assert_eq!(
            full_held.hold_reason(),
            Some(&SportsCaptureHoldReason::VerifiedFullReplayExists {
                recording_id: "rec-full-2".into(),
            })
        );
    }

    #[tokio::test]
    async fn sports_arbitration_preserves_interrupted_recording_and_prevents_duplicate_on_concurrent_or_reopen(
    ) {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        seed_channel(&engine, "ch-race-1", "Race TV 1").await;
        seed_channel(&engine, "ch-race-2", "Race TV 2").await;

        let now = Utc::now();
        let event_id = ProviderId::new("sportradar", "race-1").unwrap();
        let mut calendar = SportsCalendar::new();
        apply_synthetic_event(
            &mut calendar,
            &event_id,
            1,
            now + Duration::minutes(30),
            SportsEventStatus::Scheduled,
        );

        // 1. Concurrent selection authorizes at most one start.
        let req =
            SportsCaptureRequest::new(event_id.clone(), 1, ReplayVariant::FullEvent, "ch-race-1");
        let (d1, d2) = tokio::join!(
            engine.livetv_dvr_arbitrate_sports_capture(&calendar, &req),
            engine.livetv_dvr_arbitrate_sports_capture(&calendar, &req),
        );
        let d1 = d1.unwrap();
        let d2 = d2.unwrap();
        assert_ne!(d1.is_authorized(), d2.is_authorized());
        assert_eq!(
            engine
                .db()
                .list_livetv_dvr_recordings(None)
                .await
                .unwrap()
                .len(),
            1
        );

        // Highlights on a separate channel stays distinct from FullEvent.
        let hl_auth = engine
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(
                    event_id.clone(),
                    1,
                    ReplayVariant::Highlights,
                    "ch-race-2",
                ),
            )
            .await
            .unwrap();
        assert!(hl_auth.is_authorized());
        assert_eq!(
            engine
                .db()
                .list_livetv_dvr_recordings(None)
                .await
                .unwrap()
                .len(),
            2
        );

        // 2. Repeated selection after reopen cannot authorize duplicate start.
        drop(engine);
        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        let after_reopen = reopened
            .livetv_dvr_arbitrate_sports_capture(&calendar, &req)
            .await
            .unwrap();
        assert!(matches!(
            after_reopen.hold_reason(),
            Some(SportsCaptureHoldReason::DuplicateActiveOrScheduled { .. })
        ));
        assert_eq!(
            reopened
                .db()
                .list_livetv_dvr_recordings(None)
                .await
                .unwrap()
                .len(),
            2
        );

        // 3. Interrupted recording with retained TS file is preserved and blocks new start.
        let event_int = ProviderId::new("sportradar", "race-int").unwrap();
        apply_synthetic_event(
            &mut calendar,
            &event_int,
            1,
            now + Duration::minutes(40),
            SportsEventStatus::Live,
        );
        let ts_dir = dir.path().join("staging").join("dvr");
        std::fs::create_dir_all(&ts_dir).unwrap();
        let ts_path = ts_dir.join("dvr-int-1.ts");
        std::fs::write(&ts_path, b"PARTIAL_SPORTS_TS").unwrap();
        let now_str = now.to_rfc3339();
        reopened
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "dvr-int-1".into(),
                channel_id: "ch-race-1".into(),
                channel_name: "Race TV 1".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "City vs United".into(),
                subtitle: Some("sports:sportradar:race-int@rev1:full_event".into()),
                category: Some("Sports".into()),
                kind: "manual".into(),
                target_kind: "tv".into(),
                start_utc: (now + Duration::minutes(40)).timestamp(),
                stop_utc: (now + Duration::minutes(160)).timestamp(),
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "remuxing".into(),
                temp_ts_path: Some(ts_path.to_string_lossy().into_owned()),
                output_path: None,
                bytes_written: 17,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();

        recover_interrupted_dvr_and_vod(&reopened).await;
        let held_int = reopened
            .livetv_dvr_arbitrate_sports_capture(
                &calendar,
                &SportsCaptureRequest::new(event_int, 1, ReplayVariant::FullEvent, "ch-race-1"),
            )
            .await
            .unwrap();
        assert_eq!(
            held_int.hold_reason(),
            Some(&SportsCaptureHoldReason::InterruptedRecordingPreserved {
                recording_id: "dvr-int-1".into(),
                temp_ts_path: Some(ts_path.to_string_lossy().into_owned()),
            })
        );
        assert_eq!(std::fs::read(&ts_path).unwrap(), b"PARTIAL_SPORTS_TS");
    }

    #[tokio::test]
    async fn sports_launch_revalidates_revised_start_and_verified_replay_without_blocking_ordinary_timers(
    ) {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        seed_channel(&engine, "ch-launch-1", "Sports Launch 1").await;
        seed_channel(&engine, "ch-launch-2", "Sports Launch 2").await;

        let now = Utc::now();
        let mut calendar = SportsCalendar::new();
        let event_revised = ProviderId::new("sportradar", "launch-rev-1").unwrap();
        let event_replay = ProviderId::new("sportradar", "launch-rep-1").unwrap();
        apply_synthetic_event(
            &mut calendar,
            &event_revised,
            1,
            now - Duration::minutes(5),
            SportsEventStatus::Scheduled,
        );
        apply_synthetic_event(
            &mut calendar,
            &event_replay,
            1,
            now - Duration::minutes(5),
            SportsEventStatus::Scheduled,
        );

        let mut req_rev = SportsCaptureRequest::new(
            event_revised.clone(),
            1,
            ReplayVariant::FullEvent,
            "ch-launch-1",
        );
        req_rev.pre_pad_mins = Some(0);
        req_rev.post_pad_mins = Some(0);
        let auth_rev = engine
            .livetv_dvr_arbitrate_sports_capture(&calendar, &req_rev)
            .await
            .unwrap();
        let rec_rev_id = auth_rev.recording_id().unwrap().to_string();

        let mut req_rep = SportsCaptureRequest::new(
            event_replay.clone(),
            1,
            ReplayVariant::FullEvent,
            "ch-launch-2",
        );
        req_rep.pre_pad_mins = Some(0);
        req_rep.post_pad_mins = Some(0);
        let auth_rep = engine
            .livetv_dvr_arbitrate_sports_capture(&calendar, &req_rep)
            .await
            .unwrap();
        let rec_rep_id = auth_rep.recording_id().unwrap().to_string();

        // Reopen engine and confirm missing calendar persistence holds sports-marker timers safely.
        drop(engine);
        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        let app_cancel = CancellationToken::new();
        reopened
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;

        for rec_id in [&rec_rev_id, &rec_rep_id] {
            let row = reopened
                .db()
                .get_livetv_dvr_recording(rec_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "scheduled");
            assert!(row.temp_ts_path.is_none());
        }

        // Revise event_revised to rev2 (moved start) and verify FullEvent replay on event_replay.
        apply_synthetic_event(
            &mut calendar,
            &event_revised,
            2,
            now + Duration::minutes(30),
            SportsEventStatus::Scheduled,
        );
        let full_plan = calendar
            .plan_replay(
                &IncomingReplay {
                    canonical_id: event_replay.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-full-launch",
                        Some("mf-full-launch".into()),
                        None,
                        now,
                        1,
                    )
                    .unwrap(),
                    verification: Some(
                        ReplayVerification::new(now, "sports-verifier", None).unwrap(),
                    ),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        calendar.apply_planned_replay(full_plan).unwrap();

        // Add an ordinary unrelated guide recording on ch-launch-1; stale sports timer must not block it.
        let now_str = now.to_rfc3339();
        reopened
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "dvr-ordinary-1".into(),
                channel_id: "ch-launch-1".into(),
                channel_name: "Sports Launch 1".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Ordinary News".into(),
                subtitle: None,
                category: Some("News".into()),
                kind: "epg".into(),
                target_kind: "tv".into(),
                start_utc: now.timestamp() - 60,
                stop_utc: now.timestamp() + 600,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "scheduled".into(),
                temp_ts_path: None,
                output_path: None,
                bytes_written: 0,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();

        let report = reopened
            .livetv_dvr_launch_due_with_sports_calendar(&app_cancel, &calendar)
            .await;

        assert_eq!(
            report.launched_recording_ids,
            vec!["dvr-ordinary-1".to_string()]
        );
        assert_eq!(report.held_sports_recordings.len(), 2);
        assert!(report
            .held_sports_recordings
            .contains(&SportsLaunchAdmission::Held {
                recording_id: rec_rev_id.clone(),
                reason: SportsLaunchHoldReason::CaptureHold(
                    SportsCaptureHoldReason::ObsoleteRevision {
                        expected_revision: 1,
                        active_revision: 2,
                    }
                ),
            }));
        assert!(report
            .held_sports_recordings
            .contains(&SportsLaunchAdmission::Held {
                recording_id: rec_rep_id.clone(),
                reason: SportsLaunchHoldReason::CaptureHold(
                    SportsCaptureHoldReason::VerifiedFullReplayExists {
                        recording_id: "rec-full-launch".into(),
                    }
                ),
            }));

        for rec_id in [&rec_rev_id, &rec_rep_id] {
            let row = reopened
                .db()
                .get_livetv_dvr_recording(rec_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "scheduled");
            assert!(row.temp_ts_path.is_none());
        }
        reopened.shutdown_dvr_tasks().await;
    }

    fn make_incoming_event(
        canonical_id: &ProviderId,
        revision: u64,
        start_utc: chrono::DateTime<Utc>,
        status: SportsEventStatus,
    ) -> IncomingSportsEvent {
        let now = Utc::now();
        IncomingSportsEvent {
            canonical_id: canonical_id.clone(),
            catalog_item_id: "cat-sports-store".into(),
            catalog_node_id: "node-sports-store".into(),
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
        }
    }

    #[tokio::test]
    async fn sports_calendar_store_persists_across_reopen_rejects_stale_and_fabricated_replay_and_gates_daemon_launch(
    ) {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        seed_channel(&engine, "ch-store-1", "Store Sports 1").await;
        seed_channel(&engine, "ch-store-2", "Store Sports 2").await;
        seed_channel(&engine, "ch-store-3", "Store Sports 3").await;
        seed_channel(&engine, "ch-store-4", "Store Ordinary 4").await;
        seed_channel(&engine, "ch-store-5", "Store Sports 5").await;
        seed_channel(&engine, "ch-store-6", "Store Ordinary 6").await;

        let now = Utc::now();
        let ev_current = ProviderId::new("sportradar", "store-current").unwrap();
        let ev_cancelled = ProviderId::new("sportradar", "store-cancelled").unwrap();
        let ev_changed = ProviderId::new("sportradar", "store-changed").unwrap();

        // 1. Incoming event with fabricated recording_refs is rejected.
        let mut fabricated = make_incoming_event(
            &ev_current,
            1,
            now - Duration::minutes(5),
            SportsEventStatus::Scheduled,
        );
        fabricated
            .recording_refs
            .push(RecordingRef::new("rec-fake", Some("mf-fake".into()), None, now, 1).unwrap());
        assert!(engine.livetv_sports_apply_event(fabricated).await.is_err());
        assert!(engine
            .livetv_sports_calendar()
            .await
            .unwrap()
            .get(&ev_current)
            .is_none());

        // 2. Apply initial rev 1 for all three events and schedule due sports-marker timers.
        for ev in [&ev_current, &ev_cancelled, &ev_changed] {
            engine
                .livetv_sports_apply_event(make_incoming_event(
                    ev,
                    1,
                    now - Duration::minutes(5),
                    SportsEventStatus::Scheduled,
                ))
                .await
                .unwrap();
        }
        let cal = engine.livetv_sports_calendar().await.unwrap();
        let mut req_current = SportsCaptureRequest::new(
            ev_current.clone(),
            1,
            ReplayVariant::FullEvent,
            "ch-store-1",
        );
        req_current.pre_pad_mins = Some(0);
        req_current.post_pad_mins = Some(0);
        let rec_current_id = engine
            .livetv_dvr_arbitrate_sports_capture(&cal, &req_current)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        let mut req_cancelled = SportsCaptureRequest::new(
            ev_cancelled.clone(),
            1,
            ReplayVariant::FullEvent,
            "ch-store-2",
        );
        req_cancelled.pre_pad_mins = Some(0);
        req_cancelled.post_pad_mins = Some(0);
        let rec_cancelled_id = engine
            .livetv_dvr_arbitrate_sports_capture(&cal, &req_cancelled)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        let mut req_changed = SportsCaptureRequest::new(
            ev_changed.clone(),
            1,
            ReplayVariant::FullEvent,
            "ch-store-3",
        );
        req_changed.pre_pad_mins = Some(0);
        req_changed.post_pad_mins = Some(0);
        let rec_changed_id = engine
            .livetv_dvr_arbitrate_sports_capture(&cal, &req_changed)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        // 3. Cancel ev_cancelled at rev 2 and reschedule ev_changed at rev 2.
        engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev_cancelled,
                2,
                now - Duration::minutes(5),
                SportsEventStatus::Cancelled,
            ))
            .await
            .unwrap();
        engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev_changed,
                2,
                now + Duration::minutes(30),
                SportsEventStatus::Scheduled,
            ))
            .await
            .unwrap();

        // 4. Stale revision (rev 1 < active rev 2) is rejected without mutating stored calendar.
        assert!(engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev_changed,
                1,
                now - Duration::minutes(5),
                SportsEventStatus::Scheduled,
            ))
            .await
            .is_err());

        // Add an ordinary due recording on ch-store-4.
        let now_str = now.to_rfc3339();
        engine
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "dvr-ordinary-store-1".into(),
                channel_id: "ch-store-4".into(),
                channel_name: "Store Ordinary 4".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Ordinary Store Show".into(),
                subtitle: None,
                category: Some("News".into()),
                kind: "epg".into(),
                target_kind: "tv".into(),
                start_utc: now.timestamp() - 60,
                stop_utc: now.timestamp() + 600,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "scheduled".into(),
                temp_ts_path: None,
                output_path: None,
                bytes_written: 0,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();

        // 5. Reopen DB and run normal daemon launch_due_dvr_recordings_with_cancel.
        drop(engine);
        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        let reopened_cal = reopened.livetv_sports_calendar().await.unwrap();
        assert_eq!(
            reopened_cal
                .get(&ev_changed)
                .unwrap()
                .active_revision
                .revision,
            2
        );
        assert_eq!(
            reopened_cal
                .get(&ev_cancelled)
                .unwrap()
                .active_revision
                .status,
            SportsEventStatus::Cancelled
        );

        let app_cancel = CancellationToken::new();
        reopened
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;

        // Canceled and changed sport timers stay held ("scheduled", no temp_ts_path).
        for held_id in [&rec_cancelled_id, &rec_changed_id] {
            let row = reopened
                .db()
                .get_livetv_dvr_recording(held_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "scheduled");
            assert!(row.temp_ts_path.is_none());
        }
        // Current sport timer and ordinary timer were both admitted and launched.
        for launched_id in [&rec_current_id, "dvr-ordinary-store-1"] {
            let row = reopened
                .db()
                .get_livetv_dvr_recording(launched_id)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(row.status, "scheduled");
        }

        // 6. Verified replay mutation via mutate_sports_calendar persists and holds future launch.
        let ev_replay = ProviderId::new("sportradar", "store-replay").unwrap();
        let mut replay_event = make_incoming_event(
            &ev_replay,
            1,
            now - Duration::minutes(4),
            SportsEventStatus::Scheduled,
        );
        replay_event.revision.title = "Rovers vs Athletic".into();
        replay_event.revision.home_competitor = Some("Rovers".into());
        replay_event.revision.away_competitor = Some("Athletic".into());
        reopened
            .livetv_sports_apply_event(replay_event)
            .await
            .unwrap();
        let cal_for_rep = reopened.livetv_sports_calendar().await.unwrap();
        let mut req_rep_busy =
            SportsCaptureRequest::new(ev_replay.clone(), 1, ReplayVariant::FullEvent, "ch-store-2");
        req_rep_busy.pre_pad_mins = Some(0);
        req_rep_busy.post_pad_mins = Some(0);
        let rep_busy = reopened
            .livetv_dvr_arbitrate_sports_capture(&cal_for_rep, &req_rep_busy)
            .await
            .unwrap();
        assert_eq!(
            rep_busy.hold_reason(),
            Some(&SportsCaptureHoldReason::BusyTuner {
                channel_id: "ch-store-2".into(),
                conflicting_recording_id: Some(rec_cancelled_id.clone()),
            })
        );

        let mut req_rep =
            SportsCaptureRequest::new(ev_replay.clone(), 1, ReplayVariant::FullEvent, "ch-store-5");
        req_rep.pre_pad_mins = Some(0);
        req_rep.post_pad_mins = Some(0);
        let rec_rep_id = reopened
            .livetv_dvr_arbitrate_sports_capture(&cal_for_rep, &req_rep)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        let ev_replay_clone = ev_replay.clone();
        reopened
            .mutate_sports_calendar(move |cal| {
                let plan = cal.plan_replay(
                    &IncomingReplay {
                        canonical_id: ev_replay_clone,
                        approved_revision: 1,
                        variant: ReplayVariant::FullEvent,
                        recording: RecordingRef::new(
                            "rec-store-verified",
                            Some("mf-store-verified".into()),
                            None,
                            now,
                            1,
                        )?,
                        verification: Some(ReplayVerification::new(now, "sports-verifier", None)?),
                        aliases: BTreeSet::new(),
                    },
                    now,
                )?;
                cal.apply_planned_replay(plan)
            })
            .await
            .unwrap();
        assert!(reopened
            .livetv_sports_calendar()
            .await
            .unwrap()
            .get(&ev_replay)
            .unwrap()
            .is_fulfilled());

        reopened
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;
        let rep_row = reopened
            .db()
            .get_livetv_dvr_recording(&rec_rep_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rep_row.status, "scheduled");
        assert!(rep_row.temp_ts_path.is_none());

        // 7. Corrupt persisted calendar holds sports-marker timers only, leaving ordinary timers free.
        reopened
            .db()
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE kv_settings SET value_json = ?1 WHERE key = ?2",
                    monarr_db::rusqlite::params!["{corrupt", store::SPORTS_CALENDAR_KV_KEY],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(reopened.livetv_sports_calendar().await.is_err());

        reopened
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "dvr-ordinary-corrupt-ok".into(),
                channel_id: "ch-store-6".into(),
                channel_name: "Store Ordinary 6".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Ordinary After Corrupt".into(),
                subtitle: None,
                category: Some("News".into()),
                kind: "epg".into(),
                target_kind: "tv".into(),
                start_utc: now.timestamp() - 60,
                stop_utc: now.timestamp() + 600,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "scheduled".into(),
                temp_ts_path: None,
                output_path: None,
                bytes_written: 0,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();

        reopened
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;

        let rep_row_after_corrupt = reopened
            .db()
            .get_livetv_dvr_recording(&rec_rep_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rep_row_after_corrupt.status, "scheduled");
        assert!(rep_row_after_corrupt.temp_ts_path.is_none());

        let ordinary_after_corrupt = reopened
            .db()
            .get_livetv_dvr_recording("dvr-ordinary-corrupt-ok")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(ordinary_after_corrupt.status, "scheduled");
        reopened.shutdown_dvr_tasks().await;
    }

    #[tokio::test]
    async fn sports_arbitration_is_schedule_only_and_does_not_launch_ordinary_due_timers() {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        seed_channel(&engine, "ch-arb-ord", "Ordinary Due").await;
        seed_channel(&engine, "ch-arb-sports", "Sports Due").await;

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        engine
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "dvr-arb-ordinary-due".into(),
                channel_id: "ch-arb-ord".into(),
                channel_name: "Ordinary Due".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Ordinary Due Show".into(),
                subtitle: None,
                category: Some("News".into()),
                kind: "epg".into(),
                target_kind: "tv".into(),
                start_utc: now.timestamp() - 60,
                stop_utc: now.timestamp() + 600,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "scheduled".into(),
                temp_ts_path: None,
                output_path: None,
                bytes_written: 0,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();

        let ev = ProviderId::new("sportradar", "arb-sched-only-1").unwrap();
        engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev,
                1,
                now - Duration::minutes(5),
                SportsEventStatus::Scheduled,
            ))
            .await
            .unwrap();
        let cal = engine.livetv_sports_calendar().await.unwrap();
        let mut req = SportsCaptureRequest::new(ev, 1, ReplayVariant::FullEvent, "ch-arb-sports");
        req.pre_pad_mins = Some(0);
        req.post_pad_mins = Some(0);
        let rec_sports_id = engine
            .livetv_dvr_arbitrate_sports_capture(&cal, &req)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        for id in ["dvr-arb-ordinary-due", rec_sports_id.as_str()] {
            let row = engine
                .db()
                .get_livetv_dvr_recording(id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "scheduled");
            assert!(row.temp_ts_path.is_none());
        }

        engine.shutdown_dvr_tasks().await;
        drop(engine);

        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        let app_cancel = CancellationToken::new();
        let report = reopened
            .livetv_dvr_launch_due_with_sports_calendar(&app_cancel, &cal)
            .await;
        assert!(report
            .launched_recording_ids
            .contains(&"dvr-arb-ordinary-due".to_string()));
        assert!(report.launched_recording_ids.contains(&rec_sports_id));
        reopened.shutdown_dvr_tasks().await;
    }

    async fn commit_verified_replay_tx(engine: &LiveTvEngine, incoming: IncomingReplay) {
        let now = Utc::now();
        engine
            .db()
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("begin replay tx: {e}")))?;
                let mut calendar = monarr_db::sports::load_calendar_opt(&tx)?.unwrap_or_default();
                let plan = calendar.plan_replay(&incoming, now)?;
                calendar.apply_planned_replay(plan)?;
                monarr_db::sports::save_calendar_tx(&tx, &calendar)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("commit replay tx: {e}")))?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sports_full_event_claim_race_with_atomic_replay_and_restart_before_play() {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        let server_cancel = CancellationToken::new();
        let (port, server_task) = spawn_loopback_ts_server(server_cancel.child_token()).await;
        for (id, name) in [
            ("ch-race-a", "Race A"),
            ("ch-race-b", "Race B"),
            ("ch-ordinary", "Ordinary"),
            ("ch-restart-1", "Restart 1"),
            ("ch-restart-2", "Restart 2"),
        ] {
            seed_channel(&engine, id, name).await;
        }
        seed_loopback_ts_channel(&engine, "ch-race-c", "Race C", port).await;

        let now = Utc::now();
        let zero_pad_req = |ev: &ProviderId, variant: ReplayVariant, ch: &str| {
            let mut req = SportsCaptureRequest::new(ev.clone(), 1, variant, ch);
            req.pre_pad_mins = Some(0);
            req.post_pad_mins = Some(0);
            req
        };
        let verified_full_replay = |ev: &ProviderId, rec_id: &str, mf_id: &str| IncomingReplay {
            canonical_id: ev.clone(),
            approved_revision: 1,
            variant: ReplayVariant::FullEvent,
            recording: RecordingRef::new(rec_id, Some(mf_id.into()), None, now, 1).unwrap(),
            verification: Some(ReplayVerification::new(now, "sports-verifier", None).unwrap()),
            aliases: BTreeSet::new(),
        };
        let shutdown_and_flush = |eng: LiveTvEngine, cancel: CancellationToken| async move {
            cancel.cancel();
            eng.hub().shutdown_all().await;
            eng.shutdown_dvr_tasks().await;
            for _ in 0..10_000 {
                if eng.hub().active_channel_ids().await.is_empty()
                    && eng.hub().telemetry_snapshot().await.active_clients == 0
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            tokio::task::yield_now().await;
            assert!(eng.hub().active_channel_ids().await.is_empty());
            assert_eq!(eng.hub().telemetry_snapshot().await.active_clients, 0);
            eng.db().checkpoint_truncate().await.unwrap();
            drop(eng);
        };

        // 1. Shared FullEvent claim under concurrent arbitration race across distinct channels.
        let app_cancel = CancellationToken::new();
        let ev_race = ProviderId::new("sportradar", "race-claim-1").unwrap();
        engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev_race,
                1,
                now - Duration::minutes(5),
                SportsEventStatus::Scheduled,
            ))
            .await
            .unwrap();
        let cal_race = engine.livetv_sports_calendar().await.unwrap();

        let req_a = zero_pad_req(&ev_race, ReplayVariant::FullEvent, "ch-race-a");
        let req_b = zero_pad_req(&ev_race, ReplayVariant::FullEvent, "ch-race-b");

        let (d1, d2) = tokio::join!(
            engine.livetv_dvr_arbitrate_sports_capture(&cal_race, &req_a),
            engine.livetv_dvr_arbitrate_sports_capture(&cal_race, &req_b),
        );
        let d1 = d1.unwrap();
        let d2 = d2.unwrap();
        assert_ne!(d1.is_authorized(), d2.is_authorized());
        let (winner, loser) = if d1.is_authorized() {
            (d1, d2)
        } else {
            (d2, d1)
        };
        let rec_winner_id = winner.recording_id().unwrap().to_string();
        assert_eq!(
            loser.hold_reason(),
            Some(&SportsCaptureHoldReason::DuplicateActiveOrScheduled {
                recording_id: rec_winner_id.clone(),
                status: "scheduled".into(),
            })
        );
        assert_eq!(
            engine
                .db()
                .list_livetv_dvr_recordings(None)
                .await
                .unwrap()
                .len(),
            1
        );

        // 2. Atomic SportsCalendar::plan_replay + save_calendar_tx during admission/launch
        //    suppresses obsolete launch while leaving ordinary timers free.
        commit_verified_replay_tx(
            &engine,
            verified_full_replay(&ev_race, "rec-atomic-1", "mf-atomic-1"),
        )
        .await;

        let now_str = now.to_rfc3339();
        engine
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: "dvr-ord-during-race".into(),
                channel_id: "ch-ordinary".into(),
                channel_name: "Ordinary".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Ordinary During Race".into(),
                subtitle: None,
                category: Some("News".into()),
                kind: "epg".into(),
                target_kind: "tv".into(),
                start_utc: now.timestamp() - 60,
                stop_utc: now.timestamp() + 600,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "scheduled".into(),
                temp_ts_path: None,
                output_path: None,
                bytes_written: 0,
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();

        engine
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;

        let winner_row = engine
            .db()
            .get_livetv_dvr_recording(&rec_winner_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(winner_row.status, "scheduled");
        assert!(winner_row.temp_ts_path.is_none());

        let ord_row = engine
            .db()
            .get_livetv_dvr_recording("dvr-ord-during-race")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(ord_row.status, "scheduled");

        let persisted_after_replay = engine.livetv_sports_calendar().await.unwrap();
        assert!(persisted_after_replay.get(&ev_race).unwrap().is_fulfilled());
        let all_rows = engine.db().list_livetv_dvr_recordings(None).await.unwrap();
        assert_eq!(
            validate_sports_launch_admission(&winner_row, Some(&persisted_after_replay), &all_rows),
            Some(SportsLaunchAdmission::Held {
                recording_id: rec_winner_id.clone(),
                reason: SportsLaunchHoldReason::CaptureHold(
                    SportsCaptureHoldReason::VerifiedFullReplayExists {
                        recording_id: "rec-atomic-1".into(),
                    }
                ),
            })
        );
        let after_replay_arb = engine
            .livetv_dvr_arbitrate_sports_capture(&persisted_after_replay, &req_a)
            .await
            .unwrap();
        assert_eq!(
            after_replay_arb.hold_reason(),
            Some(&SportsCaptureHoldReason::VerifiedFullReplayExists {
                recording_id: "rec-atomic-1".into(),
            })
        );

        // 3. Atomic SportsCalendar::plan_replay + save_calendar_tx after capture started
        //    retains interrupted capture marker and blocks subsequent starts across reopen.
        let ev_cap = ProviderId::new("sportradar", "race-capture-2").unwrap();
        engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev_cap,
                1,
                now - Duration::minutes(5),
                SportsEventStatus::Scheduled,
            ))
            .await
            .unwrap();
        let cal_cap = engine.livetv_sports_calendar().await.unwrap();
        let req_cap = zero_pad_req(&ev_cap, ReplayVariant::FullEvent, "ch-race-c");
        let rec_cap_id = engine
            .livetv_dvr_arbitrate_sports_capture(&cal_cap, &req_cap)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        engine
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;

        let cap_started = engine
            .db()
            .get_livetv_dvr_recording(&rec_cap_id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(cap_started.status, "scheduled");
        let temp_ts_str = cap_started
            .temp_ts_path
            .clone()
            .expect("launched capture should persist temp_ts_path");
        let temp_ts_path = PathBuf::from(&temp_ts_str);
        let mut wrote_bytes = false;
        for _ in 0..500 {
            if std::fs::metadata(&temp_ts_path).is_ok_and(|m| m.is_file() && m.len() > 0) {
                wrote_bytes = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            wrote_bytes,
            "expected DVR capture to write MPEG-TS bytes to {}",
            temp_ts_path.display()
        );

        commit_verified_replay_tx(
            &engine,
            verified_full_replay(&ev_cap, "rec-atomic-cap", "mf-atomic-cap"),
        )
        .await;

        shutdown_and_flush(engine, app_cancel).await;
        server_cancel.cancel();
        let _ = server_task.await;
        let expected_bytes = std::fs::read(&temp_ts_path).unwrap();
        assert!(!expected_bytes.is_empty());

        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        recover_interrupted_dvr_and_vod(&reopened).await;

        let cap_after_reopen = reopened
            .db()
            .get_livetv_dvr_recording(&rec_cap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cap_after_reopen.status, "failed");
        assert_eq!(
            cap_after_reopen.subtitle.as_deref(),
            Some("sports:sportradar:race-capture-2@rev1:full_event")
        );
        assert_eq!(
            cap_after_reopen.temp_ts_path.as_deref(),
            Some(temp_ts_str.as_str())
        );
        assert_eq!(
            cap_after_reopen.bytes_written,
            i64::try_from(expected_bytes.len()).unwrap()
        );
        assert!(cap_after_reopen.bytes_written > 0);
        assert_eq!(std::fs::read(&temp_ts_path).unwrap(), expected_bytes);

        // Pre-replay snapshot still holds on preserved interrupted capture; updated calendar holds on VerifiedFullReplayExists.
        let held_on_stale_cal = reopened
            .livetv_dvr_arbitrate_sports_capture(
                &cal_cap,
                &SportsCaptureRequest::new(
                    ev_cap.clone(),
                    1,
                    ReplayVariant::FullEvent,
                    "ch-race-a",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            held_on_stale_cal.hold_reason(),
            Some(&SportsCaptureHoldReason::InterruptedRecordingPreserved {
                recording_id: rec_cap_id.clone(),
                temp_ts_path: cap_after_reopen.temp_ts_path.clone(),
            })
        );
        let updated_cal = reopened.livetv_sports_calendar().await.unwrap();
        let held_on_updated_cal = reopened
            .livetv_dvr_arbitrate_sports_capture(
                &updated_cal,
                &SportsCaptureRequest::new(
                    ev_cap.clone(),
                    1,
                    ReplayVariant::FullEvent,
                    "ch-race-a",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            held_on_updated_cal.hold_reason(),
            Some(&SportsCaptureHoldReason::VerifiedFullReplayExists {
                recording_id: "rec-atomic-cap".into(),
            })
        );

        // 4. Scheduled across restart before play: preserves scheduled state, blocks duplicate FullEvent
        //    on another channel, allows distinct Highlights/non-overlapping channel use, and holds if replay commits.
        let ev_restart = ProviderId::new("sportradar", "restart-before-play-1").unwrap();
        reopened
            .livetv_sports_apply_event(make_incoming_event(
                &ev_restart,
                1,
                now + Duration::minutes(30),
                SportsEventStatus::Scheduled,
            ))
            .await
            .unwrap();
        let cal_restart = reopened.livetv_sports_calendar().await.unwrap();
        let req_restart = zero_pad_req(&ev_restart, ReplayVariant::FullEvent, "ch-restart-1");
        let rec_restart_id = reopened
            .livetv_dvr_arbitrate_sports_capture(&cal_restart, &req_restart)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        // Distinct Highlights variant on another channel is not blocked by global channel prohibition.
        let req_restart_hl = zero_pad_req(&ev_restart, ReplayVariant::Highlights, "ch-restart-2");
        assert!(reopened
            .livetv_dvr_arbitrate_sports_capture(&cal_restart, &req_restart_hl)
            .await
            .unwrap()
            .is_authorized());

        shutdown_and_flush(reopened, CancellationToken::new()).await;

        let reopened2 = test_engine(LiveTvModuleConfig::default(), dir.path());
        let app_cancel_2 = CancellationToken::new();
        recover_interrupted_dvr_and_vod(&reopened2).await;
        reopened2
            .launch_due_dvr_recordings_with_cancel(&app_cancel_2)
            .await;

        let restart_row = reopened2
            .db()
            .get_livetv_dvr_recording(&rec_restart_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restart_row.status, "scheduled");
        assert!(restart_row.temp_ts_path.is_none());

        let cal_reopened2 = reopened2.livetv_sports_calendar().await.unwrap();
        let dup_other_ch = reopened2
            .livetv_dvr_arbitrate_sports_capture(
                &cal_reopened2,
                &SportsCaptureRequest::new(
                    ev_restart.clone(),
                    1,
                    ReplayVariant::FullEvent,
                    "ch-restart-2",
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            dup_other_ch.hold_reason(),
            Some(&SportsCaptureHoldReason::DuplicateActiveOrScheduled {
                recording_id: rec_restart_id.clone(),
                status: "scheduled".into(),
            })
        );

        commit_verified_replay_tx(
            &reopened2,
            verified_full_replay(&ev_restart, "rec-atomic-restart", "mf-atomic-restart"),
        )
        .await;
        let cal_after_restart_replay = reopened2.livetv_sports_calendar().await.unwrap();
        let all_rows_2 = reopened2
            .db()
            .list_livetv_dvr_recordings(None)
            .await
            .unwrap();
        assert_eq!(
            validate_sports_launch_admission(
                &restart_row,
                Some(&cal_after_restart_replay),
                &all_rows_2,
            ),
            Some(SportsLaunchAdmission::Held {
                recording_id: rec_restart_id,
                reason: SportsLaunchHoldReason::CaptureHold(
                    SportsCaptureHoldReason::VerifiedFullReplayExists {
                        recording_id: "rec-atomic-restart".into(),
                    }
                ),
            })
        );

        shutdown_and_flush(reopened2, app_cancel_2).await;
    }

    #[tokio::test]
    async fn sports_no_real_capture_clears_temp_marker_and_allows_reauthorization() {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        seed_channel(&engine, "ch-empty-1", "Empty 1").await;
        seed_channel(&engine, "ch-empty-2", "Empty 2").await;

        let now = Utc::now();
        let app_cancel = CancellationToken::new();
        let ev = ProviderId::new("sportradar", "no-capture-1").unwrap();
        engine
            .livetv_sports_apply_event(make_incoming_event(
                &ev,
                1,
                now - Duration::minutes(5),
                SportsEventStatus::Scheduled,
            ))
            .await
            .unwrap();
        let cal = engine.livetv_sports_calendar().await.unwrap();
        let mut req =
            SportsCaptureRequest::new(ev.clone(), 1, ReplayVariant::FullEvent, "ch-empty-1");
        req.pre_pad_mins = Some(0);
        req.post_pad_mins = Some(0);
        let rec_id = engine
            .livetv_dvr_arbitrate_sports_capture(&cal, &req)
            .await
            .unwrap()
            .recording_id()
            .unwrap()
            .to_string();

        engine
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;
        engine.shutdown_dvr_tasks().await;
        drop(engine);

        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        recover_interrupted_dvr_and_vod(&reopened).await;

        let failed_row = reopened
            .db()
            .get_livetv_dvr_recording(&rec_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed_row.status, "failed");
        assert!(failed_row.temp_ts_path.is_none());
        assert_eq!(failed_row.bytes_written, 0);
        assert_eq!(
            failed_row.subtitle.as_deref(),
            Some("sports:sportradar:no-capture-1@rev1:full_event")
        );

        let reauth = reopened
            .livetv_dvr_arbitrate_sports_capture(
                &cal,
                &SportsCaptureRequest::new(ev, 1, ReplayVariant::FullEvent, "ch-empty-2"),
            )
            .await
            .unwrap();
        assert!(reauth.is_authorized());
        reopened.shutdown_dvr_tasks().await;
    }

    #[test]
    fn is_sports_marker_recording_requires_prefix_and_rev() {
        let mut row = LiveTvDvrRecordingRow {
            id: "r1".into(),
            channel_id: "ch1".into(),
            channel_name: "Sports".into(),
            epg_programme_id: None,
            rule_id: None,
            title: "Match".into(),
            subtitle: Some("Team A vs Team B sports: casual note".into()),
            category: None,
            kind: "manual".into(),
            target_kind: "tv".into(),
            start_utc: 0,
            stop_utc: 3600,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            status: "scheduled".into(),
            output_path: None,
            temp_ts_path: None,
            bytes_written: 0,
            error_msg: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert!(!is_sports_marker_recording(&row));
        row.subtitle = Some("sports:ev1@rev2:full_event".into());
        assert!(is_sports_marker_recording(&row));
        row.subtitle = Some("sports:missing-rev".into());
        assert!(!is_sports_marker_recording(&row));
    }
}
