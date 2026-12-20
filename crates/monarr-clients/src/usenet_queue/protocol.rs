//! The external queue protocol never receives an indexer URL. All downloads use
//! validated NZB bytes and an opaque, persisted per-submission file name.
use super::{Job, UsenetQueueBackend};
use crate::read_bounded_response_bytes;
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_core::{
    config::UsenetQueueDriver::*, MonarrError, Result, TransferAction, TransferState,
};
use reqwest::{
    multipart::{Form, Part},
    RequestBuilder,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::Duration;

const MAX_REPLY: usize = 16 * 1024 * 1024;
const PAGE: usize = 250;
const MAX_PAGES: usize = 40;
pub(super) const CONFIRM_BATCH: usize = 48;

#[derive(Debug, Clone)]
pub(super) struct Observation {
    pub priority: Option<i32>,
    pub id: String,
    marker: String,
    pub category: String,
    pub state: TransferState,
    pub status: String,
    pub reason: Option<&'static str>,
    pub progress: Option<f64>,
    pub destination: Option<String>,
    pub in_history: bool,
    pub(super) processing: Option<super::processing::Proof>,
}

impl Observation {
    /// A conflicting duplicate must not disappear just because the parser
    /// cannot decode its status, or because its marker or category changed.
    pub fn unique<'a>(rows: &'a [Self], job: &Job) -> Option<&'a Self> {
        let row = Self::unique_identity(rows, job)?;
        let expected = job.pending_category.as_ref().or(job.info.category.as_ref());
        (row.category == expected.map_or("", String::as_str)).then_some(row)
    }

    pub fn unique_identity<'a>(rows: &'a [Self], job: &Job) -> Option<&'a Self> {
        let mut possible = rows
            .iter()
            .filter(|row| row.marker == job.marker || job.remote_id.as_ref() == Some(&row.id));
        let row = possible.next()?;
        if possible.next().is_some()
            || row.status == "invalid"
            || row.marker != job.marker
            || job.remote_id.as_ref().is_some_and(|id| id != &row.id)
            || rows.iter().any(|r| !std::ptr::eq(r, row) && r.id == row.id)
        {
            return None;
        }
        Some(row)
    }

    fn invalid(row: &Value, history: bool) -> Self {
        Self {
            id: row["nzo_id"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| row["NZBID"].as_u64().map(|n| n.to_string()))
                .unwrap_or_default(),
            marker: marker(
                row,
                &[
                    "filename",
                    "name",
                    "nzb_name",
                    "NZBName",
                    "NZBFilename",
                    "Name",
                ],
            )
            .unwrap_or_default(),
            category: String::new(),
            priority: None,
            state: TransferState::Checking,
            status: "invalid".into(),
            reason: None,
            processing: None,
            progress: None,
            destination: None,
            in_history: history,
        }
    }
}

fn malformed() -> MonarrError {
    MonarrError::Parse("invalid or incomplete Usenet queue response".into())
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn marker(row: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| row[key].as_str())
        .find_map(|name| {
            let name = name.strip_suffix(".nzb").unwrap_or(name);
            let token = name.strip_prefix("monarr_")?;
            (token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| name.to_owned())
        })
}

fn parse_sab(row: &Value, history: bool, postprocessing: bool) -> Option<Observation> {
    let id = row["nzo_id"].as_str().filter(|id| valid_id(id))?;
    let status = row["status"].as_str()?;
    let terminal = history && !postprocessing && row["loaded"].as_bool() == Some(false);
    let state = match status {
        "Completed"
            if terminal
                && row["fail_message"]
                    .as_str()
                    .is_some_and(|s| s.trim().is_empty()) =>
        {
            TransferState::Completed
        }
        "Failed" if terminal => {
            // A submitted NZB has an opaque title and filename. Do not take a
            // failure from a URL fetch or a contradictory title as our own.
            let title = marker(row, &["name"])?;
            if row.get("report").is_some_and(|v| v.as_str() != Some(""))
                || row
                    .get("archive")
                    .is_some_and(|v| v.as_bool() != Some(false))
                || ["filename", "nzb_name"].iter().any(|key| {
                    row.get(*key).is_some() && marker(row, &[*key]).as_ref() != Some(&title)
                })
            {
                return None;
            }
            TransferState::Error
        }
        "Paused" if !history => TransferState::Paused,
        "Queued" | "Grabbing" | "Propagating" if !history => TransferState::Queued,
        "Checking" if !history => TransferState::Checking,
        "Downloading" if !history => TransferState::Downloading,
        "Queued" | "QuickCheck" | "Verifying" | "Repairing" | "Fetching" | "Extracting"
        | "Moving" | "Running" | "Unpacking" => TransferState::Checking,
        _ => return None,
    };
    let raw = &row["percentage"];
    let progress = raw
        .as_f64()
        .or_else(|| raw.as_str()?.parse().ok())
        .filter(|v| (0.0..=100.0).contains(v))
        .map(|p| p / 100.0);
    Some(Observation {
        id: id.into(),
        priority: match row["priority"].as_str() {
            Some("Low") => Some(-1),
            Some("Normal") => Some(0),
            Some("High") => Some(1),
            Some("Force" | "Forced") => Some(2),
            _ => row["priority"]
                .as_i64()
                .filter(|v| (-1..=2).contains(v))
                .map(|v| v as i32),
        },
        marker: marker(row, &["filename", "name", "nzb_name"])?,
        category: match row["category"].as_str().or_else(|| row["cat"].as_str())? {
            "*" => String::new(),
            c => c.to_string(),
        },
        state,
        status: status.into(),
        // SAB 5.1.3 sets timeleft to zero during propagation. It does not
        // provide a reliable delay duration, and action_line is untrusted.
        reason: (status == "Propagating").then_some("waiting for article propagation"),
        progress,
        destination: row["storage"].as_str().map(str::to_owned),
        processing: None,
        in_history: history,
    })
}

// NZBGet 26.3 DownloadInfo.cpp history status codes. Unknown suffixes must not
// terminate polling, authorize a retry or enter the durable checkpoint.
fn nzbget_issue(status: &str) -> Option<&'static str> {
    Some(match status {
        "WARNING/DAMAGED" => "external processing warning about damaged files",
        "WARNING/REPAIRABLE" => "external processing warning about files awaiting repair",
        "WARNING/HEALTH" => "external processing warning about download health",
        "WARNING/SPACE" => "external processing warning about insufficient space",
        "WARNING/PASSWORD" => "external processing warning about an archive password",
        "WARNING/SCRIPT" => "external processing warning about a failed script",
        "WARNING/SKIPPED" => "external processing warning about a skipped scan",
        "DELETED/DUPE" => "external client suppressed duplicate",
        "DELETED/GOOD" => "external client removed a duplicate marked good",
        "DELETED/COPY" => "external client deleted a copy",
        "DELETED/MANUAL" => "external client deleted the job manually",
        "FAILURE/BAD" => "external client marked the job bad",
        "FAILURE/HEALTH" => "external client reported insufficient download health",
        "FAILURE/SCAN" => "external client could not scan the NZB",
        "FAILURE/FETCH" => "external client could not fetch the NZB",
        "FAILURE/PAR" => "external client failed parity verification or repair",
        "FAILURE/UNPACK" => "external client failed to unpack the archive",
        "FAILURE/MOVE" => "external client failed to move the output",
        // Monarr's compatible endpoint uses the shorter spelling.
        "FAILURE/INTERNAL_ERROR" | "FAILURE/INTERNAL" => {
            "external client reported an internal error"
        }
        _ => return None,
    })
}

fn parse_nzbget(row: &Value, history: bool) -> Option<Observation> {
    let id = row["NZBID"].as_u64().filter(|&id| id > 0)?;
    let status = row["Status"].as_str()?;
    let reason = nzbget_issue(status);
    let state = match status {
        "SUCCESS/ALL" | "SUCCESS/UNPACK" | "SUCCESS/PAR" | "SUCCESS/HEALTH" if history => {
            // A deleted, marked, or hidden duplicate is not an output receipt.
            // Older and peer projections omit some of these fields.
            if row.get("Kind").is_some_and(|v| v.as_str() != Some("NZB"))
                || row
                    .get("Deleted")
                    .is_some_and(|v| v.as_bool() != Some(false))
                || ["DeleteStatus", "MarkStatus"]
                    .iter()
                    .any(|key| row.get(*key).is_some_and(|v| v.as_str() != Some("NONE")))
                || row.get("ScriptStatuses").is_some_and(|v| {
                    v.as_array().is_none_or(|scripts| {
                        scripts.iter().any(|script| {
                            !matches!(script["Status"].as_str(), Some("NONE" | "SUCCESS"))
                        })
                    })
                })
            {
                return None;
            }
            for key in ["ParStatus", "UnpackStatus", "MoveStatus", "ScriptStatus"] {
                if row.get(key).is_some()
                    && !matches!(row[key].as_str(), Some("NONE" | "SUCCESS" | "SKIPPED"))
                {
                    return None;
                }
            }
            TransferState::Completed
        }
        s if history && reason.is_some() && s.starts_with("WARNING/") => TransferState::Checking,
        _ if history && reason.is_some() => TransferState::Error,
        "PAUSED" if !history => TransferState::Paused,
        "QUEUED" | "FETCHING" if !history => TransferState::Queued,
        "DOWNLOADING" if !history => TransferState::Downloading,
        "PP_QUEUED"
        | "QS_QUEUED"
        | "QS_EXECUTING"
        | "LOADING_PARS"
        | "VERIFYING_SOURCES"
        | "REPAIRING"
        | "VERIFYING_REPAIRED"
        | "RENAMING"
        | "UNPACKING"
        | "MOVING"
        | "POST_UNPACK_RENAMING"
        | "EXECUTING_SCRIPT"
        | "PP_FINISHED"
            if !history =>
        {
            TransferState::Checking
        }
        _ => return None,
    };
    let count = |hi: &str, lo: &str| -> Option<u64> {
        let high = u32::try_from(row[hi].as_u64()?).ok()?;
        let low = u32::try_from(row[lo].as_u64()?).ok()?;
        Some((u64::from(high) << 32) | u64::from(low))
    };
    let progress = count("FileSizeHi", "FileSizeLo")
        .zip(count("RemainingSizeHi", "RemainingSizeLo"))
        .filter(|(all, left)| *all > 0 && left <= all)
        .map(|(all, left)| (all - left) as f64 / all as f64);
    Some(Observation {
        id: id.to_string(),
        processing: super::processing::Proof::parse(row, history),
        priority: row["MaxPriority"]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok()),
        marker: marker(row, &["NZBName", "NZBFilename", "Name"])?,
        category: row["Category"].as_str()?.to_owned(),
        state,
        reason,
        // Never copy free-form upstream error messages into the checkpoint.
        status: match status {
            "DELETED/DUPE" => "duplicate",
            s if s.starts_with("DELETED/") => "deleted",
            s if s.starts_with("FAILURE/") => "failed",
            s if s.starts_with("WARNING/") => "warning",
            _ => status,
        }
        .into(),
        progress,
        destination: row["FinalDir"]
            .as_str()
            .filter(|p| !p.is_empty())
            .or_else(|| row["DestDir"].as_str())
            .map(str::to_owned),
        in_history: history,
    })
}

// Retry-After accepts delay-seconds or an HTTP date. Bound malformed or
// implausible deadlines so a client cannot disable a queue permanently.
fn retry_ms(header: Option<&str>, now_ms: i64) -> i64 {
    let Some(raw) = header.map(str::trim) else {
        return 60_000;
    };
    let delay = if !raw.is_empty() && raw.bytes().all(|c| c.is_ascii_digit()) {
        raw.parse::<i64>().unwrap_or(i64::MAX).saturating_mul(1_000)
    } else if let Ok(when) = chrono::DateTime::parse_from_rfc2822(raw) {
        when.timestamp_millis().saturating_sub(now_ms)
    } else {
        return 60_000;
    };
    delay.clamp(1_000, 86_400_000)
}

#[cfg(test)]
#[test]
fn usenet_queue_retry_delay_handles_http_dates_and_invalid_values() {
    let now = chrono::DateTime::parse_from_rfc2822("Sat, 12 Dec 2026 05:00:00 GMT")
        .unwrap()
        .timestamp_millis();
    assert_eq!(retry_ms(Some("Sat, 12 Dec 2026 05:01:30 GMT"), now), 90_000);
    assert_eq!(retry_ms(Some("60"), now), 60_000);
    assert_eq!(retry_ms(Some("0"), now), 1_000);
    assert_eq!(retry_ms(Some("12345678901234567890"), now), 86_400_000);
    assert_eq!(retry_ms(Some("invalid"), now), 60_000);
    assert_eq!(retry_ms(None, now), 60_000);
}

impl UsenetQueueBackend {
    pub(super) fn throttle_key(&self) -> String {
        format!(
            "usenet.queue.retry_until.v1.{}",
            self.cfg.id.to_ascii_lowercase()
        )
    }

    pub(super) async fn check_throttle(&self) -> Result<()> {
        let mut until = self.retry_until.load(Ordering::Acquire);
        // A second handle or a freshly reloaded adapter can already have an
        // outstanding delay. Only store timing and the canonical instance ID.
        if until <= chrono::Utc::now().timestamp_millis() {
            if let Some(saved) = self.db.get_kv(&self.throttle_key()).await? {
                until = saved
                    .as_i64()
                    .ok_or_else(|| MonarrError::Database("invalid queue retry deadline".into()))?;
                self.retry_until.store(until, Ordering::Release);
            }
        }
        let remaining = until.saturating_sub(chrono::Utc::now().timestamp_millis());
        if remaining > 0 {
            return Err(MonarrError::RateLimited {
                retry_after_ms: remaining as u64,
            });
        }
        Ok(())
    }

    fn auth_failed(&self) -> MonarrError {
        self.auth_blocked.store(true, Ordering::Release);
        MonarrError::Policy(
            "Usenet queue authentication refused, check credentials and reload".into(),
        )
    }

    async fn request(&self, request: RequestBuilder) -> Result<Value> {
        if self.auth_blocked.load(Ordering::Acquire) {
            return Err(self.auth_failed());
        }
        self.check_throttle().await?;
        let request = if self.cfg.verified_handoff {
            request.header(monarr_core::USENET_HANDOFF_HEADER, "1")
        } else {
            request
        };
        let resp = request
            .timeout(Duration::from_secs(self.cfg.timeout_secs.clamp(1, 120)))
            .send()
            .await
            .map_err(|_| MonarrError::Network("Usenet queue request failed".into()))?;
        match resp.status().as_u16() {
            200..=299 => {}
            401 | 403 => return Err(self.auth_failed()),
            status
                if status == 429
                    || (status == 503
                        && resp.headers().contains_key(reqwest::header::RETRY_AFTER)) =>
            {
                let now = chrono::Utc::now().timestamp_millis();
                let delay = retry_ms(
                    resp.headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|h| h.to_str().ok()),
                    now,
                );
                let until = now.saturating_add(delay);
                // Force a fresh, read-only preflight before reserving a new
                // submission. A throttled write itself stays uncertain.
                self.reads_verified.store(false, Ordering::Release);
                self.retry_until.store(until, Ordering::Release);
                self.db.set_kv(&self.throttle_key(), &json!(until)).await?;
                return Err(MonarrError::RateLimited {
                    retry_after_ms: delay as u64,
                });
            }
            n => {
                return Err(MonarrError::Network(format!(
                    "Usenet queue returned HTTP {n}"
                )))
            }
        }
        let data = read_bounded_response_bytes(resp, MAX_REPLY, "Usenet queue")
            .await
            .map_err(|_| malformed())?;
        let value: Value = serde_json::from_slice(&data).map_err(|_| malformed())?;
        if !value["error"].is_null() {
            let err = &value["error"];
            if value["nzo_ids"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty())
                || (!value["result"].is_null() && value["result"] != false)
            {
                // Contradictory acknowledgements cannot release a reservation.
                return Err(malformed());
            }
            let detail = err
                .as_str()
                .or_else(|| err["message"].as_str())
                .unwrap_or_default()
                .to_lowercase();
            if matches!(err["code"].as_i64(), Some(401 | 403))
                || detail.contains("api key")
                || detail.contains("access denied")
                || detail.contains("authenticat")
            {
                return Err(self.auth_failed());
            }
            if value["status"] == false {
                // SAB addfile returns a status and an error message on refusal.
                // Let the add codec check for contradictory acceptance evidence.
                return Ok(value);
            }
            return Err(MonarrError::Policy("Usenet client rejected request".into()));
        }
        Ok(value)
    }

    pub(super) async fn sab(&self, mode: &str, params: &[(&str, &str)]) -> Result<Value> {
        // Keep the API key out of URLs, error messages and redirect targets.
        let mut fields = vec![
            ("mode", mode),
            ("output", "json"),
            ("apikey", self.secret()),
        ];
        fields.extend_from_slice(params);
        self.request(self.http.post(self.endpoint.clone()).form(&fields))
            .await
    }

    pub(super) async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let request = self
            .http
            .post(self.endpoint.clone())
            .basic_auth(
                self.cfg.username.as_deref().unwrap_or_default(),
                Some(self.secret()),
            )
            .json(&json!({"method": method, "params": params, "id": 1}));
        let mut reply = self.request(request).await?;
        if !reply["id"].is_null() && reply["id"] != 1 && reply["id"] != "1" {
            return Err(malformed());
        }
        reply
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(malformed)
    }

    pub(super) async fn version(&self) -> Result<String> {
        let version = match self.cfg.driver {
            Sabnzbd => self.sab("version", &[]).await?["version"].take(),
            Nzbget => self.rpc("version", json!([])).await?,
        };
        version
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 96
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".+-_ ".contains(&b))
                    && !s.contains(self.secret())
            })
            .map(str::to_owned)
            .ok_or_else(malformed)
    }

    /// Only a definitive negative acknowledgment returns None. A protocol or
    /// transport error after sending is ambiguous and retains the marker.
    pub(super) async fn submit(
        &self,
        job: &Job,
        raw: Vec<u8>,
        paused: bool,
    ) -> Result<Option<String>> {
        let name = format!("{}.nzb", job.marker);
        let category = job.info.category.as_deref().unwrap_or_default();
        match self.cfg.driver {
            Sabnzbd => {
                let mut data = Form::new()
                    .text("mode", "addfile")
                    .text("output", "json")
                    .text("apikey", self.secret().to_owned())
                    .text("nzbname", job.marker.clone())
                    .text("cat", category.to_owned())
                    .part("name", Part::bytes(raw).file_name(name));
                if paused {
                    data = data.text("priority", "-2");
                }
                let response = self
                    .request(self.http.post(self.endpoint.clone()).multipart(data))
                    .await?;
                match response["nzo_ids"].as_array().map(Vec::as_slice) {
                    Some([Value::String(id)]) if response["status"] == true && valid_id(id) => {
                        Ok(Some(id.clone()))
                    }
                    Some([]) if response["status"] == false => Ok(None),
                    None if response["status"] == false && response["nzo_ids"].is_null() => {
                        Ok(None)
                    }
                    _ => Err(malformed()),
                }
            }
            Nzbget => {
                let id = self
                    .rpc(
                        "append",
                        json!([
                            name,
                            STANDARD.encode(raw),
                            category,
                            0,
                            false,
                            paused,
                            job.marker,
                            0,
                            "SCORE",
                            false,
                            []
                        ]),
                    )
                    .await?;
                if id.as_i64().is_some_and(|n| n <= 0) {
                    return Ok(None);
                }
                id.as_u64()
                    .map(|n| Some(n.to_string()))
                    .ok_or_else(malformed)
            }
        }
    }

    async fn sab_observations(
        &self,
        history: bool,
        ids: Option<&str>,
        observations: &mut Vec<Observation>,
    ) -> Result<()> {
        let mode = if history { "history" } else { "queue" };
        let mut offset = 0;
        for _ in 0..MAX_PAGES {
            let start = offset.to_string();
            let limit = PAGE.to_string();
            let mut fields = vec![("start", start.as_str()), ("limit", limit.as_str())];
            if let Some(ids) = ids {
                fields.push(("nzo_ids", ids));
            }
            let response = self.sab(mode, &fields).await?;
            let rows = response[mode]["slots"].as_array().ok_or_else(malformed)?;
            let total = number(&response[mode]["noofslots"]);
            if rows.len() > PAGE {
                return Err(malformed());
            }
            // SAB 5.1.3 prepends active AND queued post-processing records
            // to database history. A queued record may have loaded=false.
            let processing = match response[mode].get("ppslots") {
                Some(value) if history && ids.is_none() => number(value).ok_or_else(malformed)?,
                _ => 0,
            };
            observations.extend(rows.iter().enumerate().map(|(index, r)| {
                parse_sab(r, history, ((offset + index) as u64) < processing)
                    .unwrap_or_else(|| Observation::invalid(r, history))
            }));
            offset += rows.len();
            if total.is_some_and(|t| (offset as u64) > t) {
                return Err(malformed());
            }
            if total.is_some_and(|t| offset as u64 >= t) || (total.is_none() && rows.len() < PAGE) {
                return Ok(());
            }
            if rows.is_empty() {
                return Err(malformed());
            }
        }
        Err(malformed())
    }

    pub(super) async fn verified_output(
        &self,
        id: &str,
        marker: &str,
        info_hash: &str,
    ) -> Result<monarr_usenet::handoff::VerifiedOutput> {
        let value = match self.cfg.driver {
            Sabnzbd => self
                .sab(
                    "monarr_output",
                    &[("nzo_id", id), ("marker", marker), ("info_hash", info_hash)],
                )
                .await?["output"]
                .take(),
            Nzbget => {
                let number = id.parse::<i32>().map_err(|_| malformed())?;
                self.rpc("monarr.output", json!([number, marker, info_hash]))
                    .await?
            }
        };
        serde_json::from_value(value).map_err(|_| malformed())
    }

    pub(super) async fn observations(&self, jobs: &[Job]) -> Result<Vec<Observation>> {
        // Unknown submissions require the unfiltered scan to find their marker.
        let ids = if self.cfg.driver == Sabnzbd {
            jobs.iter()
                .map(|j| j.remote_id.as_deref())
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.observations_for_ids(ids).await
    }

    pub(super) async fn observations_for_ids(
        &self,
        mut ids: Vec<&str>,
    ) -> Result<Vec<Observation>> {
        let mut out = Vec::new();
        if self.cfg.driver == Sabnzbd && !ids.is_empty() {
            if ids.iter().any(|id| !valid_id(id)) {
                return Err(malformed());
            }
            ids.sort_unstable();
            ids.dedup();
            for part in ids.chunks(CONFIRM_BATCH) {
                let filter = part.join(",");
                for history in [false, true] {
                    self.sab_observations(history, Some(&filter), &mut out)
                        .await?;
                }
            }
            return Ok(out);
        }
        for history in [false, true] {
            match self.cfg.driver {
                Sabnzbd => self.sab_observations(history, None, &mut out).await?,
                Nzbget => {
                    let data = if history {
                        self.rpc("history", json!([false])).await?
                    } else {
                        self.rpc("listgroups", json!([0])).await?
                    };
                    let rows = data
                        .as_array()
                        .filter(|a| a.len() <= MAX_PAGES * PAGE)
                        .ok_or_else(malformed)?;
                    out.extend(rows.iter().map(|r| {
                        parse_nzbget(r, history).unwrap_or_else(|| Observation::invalid(r, history))
                    }));
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn toggle(&self, id: &str, action: TransferAction) -> Result<()> {
        let pause = action == TransferAction::Pause;
        match self.cfg.driver {
            Sabnzbd => {
                let name = if pause { "pause" } else { "resume" };
                let result = self.sab("queue", &[("name", name), ("value", id)]).await?;
                if result["status"] != true || result["nzo_ids"] != json!([id]) {
                    return Err(malformed());
                }
            }
            Nzbget => {
                let name = if pause { "GroupPause" } else { "GroupResume" };
                let id = id.parse::<u64>().map_err(|_| malformed())?;
                if self.rpc("editqueue", json!([name, "", [id]])).await? != true {
                    return Err(malformed());
                }
            }
        }
        Ok(())
    }
}
