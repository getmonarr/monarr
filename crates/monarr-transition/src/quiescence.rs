//! Built-in local `*arr` quiescence verifier for single-host and LAN migrations.
//!
//! Establishes cutover exclusivity and ongoing split-brain protection without requiring
//! an external 24/7 HTTP referee server by checking each retired `*arr` instance directly:
//! - **(a) Stopped**: the retired service/container is unreachable (`ECONNREFUSED` / host down)
//!   or confirmed stopped via read-only Docker socket inspection (and not restarting), OR
//! - **(b) API-quiesced**: the retired Servarr API authenticates cleanly and confirms that all
//!   automatic mutation vectors (RSS sync, automatic search/grab, enabled download clients,
//!   active Prowlarr sync targets, and in-flight grab/import commands) are disabled/idle.

use crate::eligibility::join_url_base;
use crate::fence::{
    ExternalHighWaterMark, FenceEvidenceInput, ObservedWriterStatus, WriterRuntimeState,
    DEFAULT_MAX_FENCE_AGE_SECONDS, LOCAL_QUIESCENCE_OBSERVER_ID, LOCAL_QUIESCENCE_OBSERVER_KIND,
};
use crate::harvesters::scrub_url_secrets;
use crate::types::{DiscoveredApp, UpstreamAppKind};
use chrono::{DateTime, Utc};
use monarr_core::SecretString;
use monarr_kernel::{
    read_bounded_json, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default per-request HTTP timeout for off-path local `*arr` quiescence probes.
pub const DEFAULT_LOCAL_QUIESCENCE_PROBE_TIMEOUT: Duration = Duration::from_millis(750);

/// High-level outcome of probing a single retired local `*arr` or companion app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalQuiescenceStatus {
    /// Endpoint is unreachable (connection refused / stopped container) or offline config-only.
    Stopped,
    /// Endpoint is reachable and its authenticated `*arr` API confirmed full write/grab quiescence.
    ApiQuiesced,
    /// Endpoint is reachable and actively unfenced (or unauthenticated / non-quiesceable live daemon).
    ActiveUnfenced,
    /// Container is restarting or TCP connected but timed out before quiescence could be verified.
    Unverifiable,
}

/// Options controlling an off-path local `*arr` quiescence probe pass.
#[derive(Debug, Clone)]
pub struct LocalQuiescenceProbeOptions {
    pub probe_timeout: Duration,
    pub docker_socket: Option<PathBuf>,
}

impl Default for LocalQuiescenceProbeOptions {
    fn default() -> Self {
        Self {
            probe_timeout: DEFAULT_LOCAL_QUIESCENCE_PROBE_TIMEOUT,
            docker_socket: default_docker_socket_if_present(),
        }
    }
}

fn default_docker_socket_if_present() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let sock = Path::new("/var/run/docker.sock");
        if std::fs::symlink_metadata(sock)
            .ok()
            .is_some_and(|m| m.file_type().is_socket())
        {
            return Some(sock.to_path_buf());
        }
    }
    None
}

/// Complete report returned by `probe_local_arr_quiescence_with_options`.
#[derive(Debug, Clone)]
pub struct LocalQuiescenceProbeReport {
    pub evidence: FenceEvidenceInput,
    pub statuses_by_app: BTreeMap<String, LocalQuiescenceStatus>,
    /// True if every non-quiesced observation was a post-connect HTTP read timeout rather than
    /// a confirmed `ActiveUnfenced` or `Restarting` writer.
    pub only_transient_read_timeouts: bool,
}

impl LocalQuiescenceProbeReport {
    pub fn all_quiesced_or_stopped(&self) -> bool {
        !self.statuses_by_app.is_empty()
            && self.statuses_by_app.values().all(|st| {
                matches!(
                    st,
                    LocalQuiescenceStatus::Stopped | LocalQuiescenceStatus::ApiQuiesced
                )
            })
    }

    pub fn has_active_split_brain(&self) -> bool {
        self.statuses_by_app
            .values()
            .any(|st| *st == LocalQuiescenceStatus::ActiveUnfenced)
    }
}

/// Build deterministic baseline high-water mark from discovered inventory metadata so that
/// transitioning a retired `*arr` container from `ApiQuiesced` -> `Stopped` keeps a stable HWM.
pub fn local_baseline_high_water_mark(app: &DiscoveredApp) -> BTreeMap<String, Value> {
    let mut hwm = BTreeMap::new();
    hwm.insert("kind".into(), json!(app.kind.as_str()));
    for key in [
        "db_series_count",
        "db_movies_count",
        "db_artists_count",
        "db_books_count",
        "db_requests_count",
        "subtitle_languages_count",
    ] {
        if let Some(val) = app.metadata.get(key) {
            hwm.insert(key.to_string(), val.clone());
        }
    }
    hwm.insert("root_folders_count".into(), json!(app.root_folders.len()));
    hwm
}

fn servarr_api_version(kind: UpstreamAppKind) -> Option<&'static str> {
    match kind {
        UpstreamAppKind::Sonarr | UpstreamAppKind::Radarr | UpstreamAppKind::Whisparr => Some("v3"),
        UpstreamAppKind::Prowlarr
        | UpstreamAppKind::Lidarr
        | UpstreamAppKind::Readarr
        | UpstreamAppKind::Chaptarr => Some("v1"),
        _ => None,
    }
}

fn candidate_base_urls(app: &DiscoveredApp) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_clean = |raw: &str| {
        let scrubbed = scrub_url_secrets(raw);
        if scrubbed.is_empty() {
            return;
        }
        let joined = join_url_base(&scrubbed, app.url_base.as_deref());
        if validate_http_url_with_policy(&joined, IpScopePolicy::AllowPrivateButBlockMetadata)
            .is_ok()
            && !out.contains(&joined)
        {
            out.push(joined);
        }
    };
    if let Some(ref primary) = app.url {
        push_clean(primary);
    }
    for cand in &app.candidate_urls {
        push_clean(cand);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DockerContainerLiveState {
    Running,
    Restarting,
    Stopped,
}

#[cfg(unix)]
async fn inspect_docker_container_state(
    sock_path: &Path,
    app: &DiscoveredApp,
) -> Option<DockerContainerLiveState> {
    let target = app
        .container_id
        .as_deref()
        .or(app.container_name.as_deref())?
        .trim();
    if target.is_empty()
        || !target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return None;
    }
    let path = format!("/containers/{target}/json");
    let inspect = crate::discover::docker_unix_get_json(sock_path, &path)
        .await
        .ok()?;
    let state = inspect.get("State")?;
    if state.get("Restarting").and_then(Value::as_bool) == Some(true)
        || state
            .get("Status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("restarting"))
    {
        return Some(DockerContainerLiveState::Restarting);
    }
    if state.get("Running").and_then(Value::as_bool) == Some(true) {
        return Some(DockerContainerLiveState::Running);
    }
    Some(DockerContainerLiveState::Stopped)
}

#[cfg(not(unix))]
async fn inspect_docker_container_state(
    _sock_path: &Path,
    _app: &DiscoveredApp,
) -> Option<DockerContainerLiveState> {
    None
}

async fn get_servarr_json(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    timeout: Duration,
) -> std::result::Result<(reqwest::StatusCode, Option<Value>), reqwest::Error> {
    let resp = client
        .get(url)
        .header("X-Api-Key", api_key)
        .header("Accept", "application/json")
        .timeout(timeout)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Ok((status, None));
    }
    let body = read_bounded_json::<Value>(resp, 1024 * 1024).await.ok();
    Ok((status, body))
}

fn is_valid_servarr_system_status(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    let has_non_empty_str = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    has_non_empty_str("version")
        || has_non_empty_str("appName")
        || has_non_empty_str("instanceName")
}

fn indexer_entry_active_reason(item: &Value, idx: usize) -> Option<String> {
    let Some(obj) = item.as_object() else {
        return Some(format!("indexer[{idx}] returned malformed non-object JSON"));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unnamed");
    let master_enable = obj.get("enable").and_then(Value::as_bool);
    if master_enable == Some(false) {
        return None;
    }
    let rss = obj.get("enableRss").and_then(Value::as_bool);
    let auto_search = obj.get("enableAutomaticSearch").and_then(Value::as_bool);
    if rss == Some(false) && auto_search == Some(false) {
        return None;
    }
    let mut enabled_flags = Vec::new();
    if rss == Some(true) {
        enabled_flags.push("enableRss=true");
    }
    if auto_search == Some(true) {
        enabled_flags.push("enableAutomaticSearch=true");
    }
    if enabled_flags.is_empty() {
        if master_enable == Some(true) {
            enabled_flags.push("enable=true");
        } else {
            enabled_flags.push("quiescence flags missing");
        }
    }
    Some(format!(
        "indexer '{name}' still active ({})",
        enabled_flags.join(", ")
    ))
}

fn download_client_active_reason(item: &Value, idx: usize) -> Option<String> {
    let Some(obj) = item.as_object() else {
        return Some(format!(
            "downloadclient[{idx}] returned malformed non-object JSON"
        ));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unnamed");
    match obj.get("enable").and_then(Value::as_bool) {
        Some(false) => None,
        Some(true) => Some(format!("download client '{name}' is still enabled")),
        None => Some(format!(
            "download client '{name}' did not confirm enable=false"
        )),
    }
}

fn prowlarr_application_active_reason(item: &Value, idx: usize) -> Option<String> {
    let Some(obj) = item.as_object() else {
        return Some(format!(
            "application[{idx}] returned malformed non-object JSON"
        ));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unnamed");
    if obj.get("enable").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let sync_level = obj
        .get("syncLevel")
        .and_then(Value::as_str)
        .unwrap_or("fullSync");
    if sync_level.eq_ignore_ascii_case("disabled") {
        return None;
    }
    Some(format!(
        "Prowlarr application sync target '{name}' is still active (syncLevel={sync_level})"
    ))
}

fn active_mutating_command_reason(item: &Value) -> Option<String> {
    let obj = item.as_object()?;
    let status = obj.get("status").and_then(Value::as_str)?.trim();
    if !matches!(
        status.to_ascii_lowercase().as_str(),
        "queued" | "started" | "processing"
    ) {
        return None;
    }
    let cmd_name = obj
        .get("commandName")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("command")
        .trim();
    let low = cmd_name.to_ascii_lowercase();
    let is_mutating = low.contains("rss")
        || low.contains("search")
        || low.contains("download")
        || low.contains("import")
        || low.contains("rename")
        || low.contains("move")
        || low.contains("sync");
    is_mutating.then(|| format!("in-flight *arr command '{cmd_name}' is {status}"))
}

struct SingleAppProbeOutcome {
    status: ObservedWriterStatus,
    quiescence: LocalQuiescenceStatus,
    transient_read_timeout: bool,
}

async fn probe_single_app(
    client: &reqwest::Client,
    app: &DiscoveredApp,
    api_key: Option<&SecretString>,
    opts: &LocalQuiescenceProbeOptions,
    now: DateTime<Utc>,
) -> SingleAppProbeOutcome {
    let hwm = local_baseline_high_water_mark(app);

    if let Some(ref sock) = opts.docker_socket {
        if let Some(DockerContainerLiveState::Restarting) =
            inspect_docker_container_state(sock, app).await
        {
            return SingleAppProbeOutcome {
                status: ObservedWriterStatus {
                    writer_id: app.id.clone(),
                    app_id: app.id.clone(),
                    state: WriterRuntimeState::Restarting,
                    cannot_write: false,
                    process_stopped: false,
                    schedule_disabled: false,
                    queue_quiesced: false,
                    pid: None,
                    endpoint: app.url.as_deref().map(scrub_url_secrets),
                    high_water_mark: hwm,
                    observed_at: now,
                    detail: Some(format!(
                        "Docker container for '{}' is currently restarting",
                        app.id
                    )),
                },
                quiescence: LocalQuiescenceStatus::Unverifiable,
                transient_read_timeout: false,
            };
        }
    }

    let bases = candidate_base_urls(app);
    if bases.is_empty() {
        return SingleAppProbeOutcome {
            status: ObservedWriterStatus {
                writer_id: app.id.clone(),
                app_id: app.id.clone(),
                state: WriterRuntimeState::Stopped,
                cannot_write: true,
                process_stopped: true,
                schedule_disabled: true,
                queue_quiesced: true,
                pid: None,
                endpoint: None,
                high_water_mark: hwm,
                observed_at: now,
                detail: Some("offline local source with no active network endpoint".into()),
            },
            quiescence: LocalQuiescenceStatus::Stopped,
            transient_read_timeout: false,
        };
    }

    let key_str = api_key
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty());

    let mut reachable_base: Option<(String, u16)> = None;
    let mut saw_post_connect_timeout = false;

    for base in &bases {
        let ping_url = format!("{}{}", base, app.kind.ping_path());
        if validate_http_url_with_policy(&ping_url, IpScopePolicy::AllowPrivateButBlockMetadata)
            .is_err()
        {
            continue;
        }
        let mut req = client.get(&ping_url).timeout(opts.probe_timeout);
        if let Some(k) = key_str {
            req = req.header("X-Api-Key", k);
        }
        match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                // 502/503/504 from a reverse proxy indicates the upstream container is down;
                // any < 500 or 500 indicates the service itself is reachable and listening.
                if !matches!(code, 502..=504) {
                    reachable_base = Some((base.clone(), code));
                    break;
                }
            }
            Err(err) => {
                if err.is_timeout() && !err.is_connect() {
                    saw_post_connect_timeout = true;
                }
            }
        }
    }

    let Some((active_base, ping_code)) = reachable_base else {
        if saw_post_connect_timeout {
            return SingleAppProbeOutcome {
                status: ObservedWriterStatus {
                    writer_id: app.id.clone(),
                    app_id: app.id.clone(),
                    state: WriterRuntimeState::Unverifiable,
                    cannot_write: false,
                    process_stopped: false,
                    schedule_disabled: false,
                    queue_quiesced: false,
                    pid: None,
                    endpoint: Some(bases[0].clone()),
                    high_water_mark: hwm,
                    observed_at: now,
                    detail: Some(format!(
                        "retired endpoint '{}' accepted TCP connection but timed out before quiescence could be verified",
                        bases[0]
                    )),
                },
                quiescence: LocalQuiescenceStatus::Unverifiable,
                transient_read_timeout: true,
            };
        }
        return SingleAppProbeOutcome {
            status: ObservedWriterStatus {
                writer_id: app.id.clone(),
                app_id: app.id.clone(),
                state: WriterRuntimeState::Stopped,
                cannot_write: true,
                process_stopped: true,
                schedule_disabled: true,
                queue_quiesced: true,
                pid: None,
                endpoint: Some(bases[0].clone()),
                high_water_mark: hwm,
                observed_at: now,
                detail: Some(format!(
                    "retired instance '{}' is stopped/unreachable at {}",
                    app.id, bases[0]
                )),
            },
            quiescence: LocalQuiescenceStatus::Stopped,
            transient_read_timeout: false,
        };
    };

    // Endpoint is reachable! Check if this is a Servarr instance whose API confirms full quiescence.
    let Some(api_ver) = servarr_api_version(app.kind) else {
        return SingleAppProbeOutcome {
            status: ObservedWriterStatus {
                writer_id: app.id.clone(),
                app_id: app.id.clone(),
                state: WriterRuntimeState::Active,
                cannot_write: false,
                process_stopped: false,
                schedule_disabled: false,
                queue_quiesced: false,
                pid: None,
                endpoint: Some(active_base.clone()),
                high_water_mark: hwm,
                observed_at: now,
                detail: Some(format!(
                    "Former writer '{}' is still active and responding (HTTP {}) at {}; stop external service before cutover",
                    app.id, ping_code, active_base
                )),
            },
            quiescence: LocalQuiescenceStatus::ActiveUnfenced,
            transient_read_timeout: false,
        };
    };

    let Some(k) = key_str else {
        return SingleAppProbeOutcome {
            status: ObservedWriterStatus {
                writer_id: app.id.clone(),
                app_id: app.id.clone(),
                state: WriterRuntimeState::Active,
                cannot_write: false,
                process_stopped: false,
                schedule_disabled: false,
                queue_quiesced: false,
                pid: None,
                endpoint: Some(active_base.clone()),
                high_water_mark: hwm,
                observed_at: now,
                detail: Some(format!(
                    "Former writer '{}' is still active at {} and no API key is available to verify quiescence; stop container or submit API key",
                    app.id, active_base
                )),
            },
            quiescence: LocalQuiescenceStatus::ActiveUnfenced,
            transient_read_timeout: false,
        };
    };

    let status_url = format!("{active_base}/api/{api_ver}/system/status");
    match get_servarr_json(client, &status_url, k, opts.probe_timeout).await {
        Ok((code, Some(ref val))) if code.is_success() && is_valid_servarr_system_status(val) => {}
        Ok((code, _)) => {
            return SingleAppProbeOutcome {
                status: ObservedWriterStatus {
                    writer_id: app.id.clone(),
                    app_id: app.id.clone(),
                    state: WriterRuntimeState::Active,
                    cannot_write: false,
                    process_stopped: false,
                    schedule_disabled: false,
                    queue_quiesced: false,
                    pid: None,
                    endpoint: Some(active_base.clone()),
                    high_water_mark: hwm,
                    observed_at: now,
                    detail: Some(format!(
                        "Former writer '{}' is still active and responding at {} (system/status HTTP {} did not confirm quiesced *arr API); stop external scheduler or disable RSS/auto-grab/download clients",
                        app.id, active_base, code.as_u16()
                    )),
                },
                quiescence: LocalQuiescenceStatus::ActiveUnfenced,
                transient_read_timeout: false,
            };
        }
        Err(err) => {
            let is_read_timeout = err.is_timeout() && !err.is_connect();
            return SingleAppProbeOutcome {
                status: ObservedWriterStatus {
                    writer_id: app.id.clone(),
                    app_id: app.id.clone(),
                    state: if is_read_timeout {
                        WriterRuntimeState::Unverifiable
                    } else {
                        WriterRuntimeState::Active
                    },
                    cannot_write: false,
                    process_stopped: false,
                    schedule_disabled: false,
                    queue_quiesced: false,
                    pid: None,
                    endpoint: Some(active_base.clone()),
                    high_water_mark: hwm,
                    observed_at: now,
                    detail: Some(format!(
                        "Former writer '{}' responded to ping at {} but system/status probe failed ({err})",
                        app.id, active_base
                    )),
                },
                quiescence: if is_read_timeout {
                    LocalQuiescenceStatus::Unverifiable
                } else {
                    LocalQuiescenceStatus::ActiveUnfenced
                },
                transient_read_timeout: is_read_timeout,
            };
        }
    }

    let mut active_reasons = Vec::new();
    let mut schedule_disabled = true;
    let mut queue_quiesced = true;

    // 1. Verify all indexers have RSS sync & automatic search/grab disabled.
    let indexer_url = format!("{active_base}/api/{api_ver}/indexer");
    match get_servarr_json(client, &indexer_url, k, opts.probe_timeout).await {
        Ok((code, Some(Value::Array(items)))) if code.is_success() => {
            for (idx, item) in items.iter().enumerate() {
                if let Some(reason) = indexer_entry_active_reason(item, idx) {
                    schedule_disabled = false;
                    active_reasons.push(reason);
                }
            }
        }
        Ok((code, _)) => {
            schedule_disabled = false;
            active_reasons.push(format!(
                "indexer endpoint returned HTTP {} without valid array",
                code.as_u16()
            ));
        }
        Err(err) => {
            let is_read_timeout = err.is_timeout() && !err.is_connect();
            return SingleAppProbeOutcome {
                status: ObservedWriterStatus {
                    writer_id: app.id.clone(),
                    app_id: app.id.clone(),
                    state: WriterRuntimeState::Unverifiable,
                    cannot_write: false,
                    process_stopped: false,
                    schedule_disabled: false,
                    queue_quiesced: false,
                    pid: None,
                    endpoint: Some(active_base),
                    high_water_mark: hwm,
                    observed_at: now,
                    detail: Some(format!(
                        "failed reading indexer quiescence state for '{}': {err}",
                        app.id
                    )),
                },
                quiescence: LocalQuiescenceStatus::Unverifiable,
                transient_read_timeout: is_read_timeout,
            };
        }
    }

    // 2. Verify all download clients are disabled so no grabs or completed-download imports can race.
    let dc_url = format!("{active_base}/api/{api_ver}/downloadclient");
    match get_servarr_json(client, &dc_url, k, opts.probe_timeout).await {
        Ok((code, Some(Value::Array(items)))) if code.is_success() => {
            for (idx, item) in items.iter().enumerate() {
                if let Some(reason) = download_client_active_reason(item, idx) {
                    queue_quiesced = false;
                    active_reasons.push(reason);
                }
            }
        }
        Ok((code, _)) => {
            queue_quiesced = false;
            active_reasons.push(format!(
                "downloadclient endpoint returned HTTP {} without valid array",
                code.as_u16()
            ));
        }
        Err(err) => {
            let is_read_timeout = err.is_timeout() && !err.is_connect();
            return SingleAppProbeOutcome {
                status: ObservedWriterStatus {
                    writer_id: app.id.clone(),
                    app_id: app.id.clone(),
                    state: WriterRuntimeState::Unverifiable,
                    cannot_write: false,
                    process_stopped: false,
                    schedule_disabled,
                    queue_quiesced: false,
                    pid: None,
                    endpoint: Some(active_base),
                    high_water_mark: hwm,
                    observed_at: now,
                    detail: Some(format!(
                        "failed reading downloadclient quiescence state for '{}': {err}",
                        app.id
                    )),
                },
                quiescence: LocalQuiescenceStatus::Unverifiable,
                transient_read_timeout: is_read_timeout,
            };
        }
    }

    // 3. For Prowlarr, also check `/api/v1/applications` if available (ignore 404).
    if app.kind == UpstreamAppKind::Prowlarr {
        let apps_url = format!("{active_base}/api/v1/applications");
        if let Ok((code, Some(Value::Array(items)))) =
            get_servarr_json(client, &apps_url, k, opts.probe_timeout).await
        {
            if code.is_success() {
                for (idx, item) in items.iter().enumerate() {
                    if let Some(reason) = prowlarr_application_active_reason(item, idx) {
                        schedule_disabled = false;
                        active_reasons.push(reason);
                    }
                }
            }
        }
    }

    // 4. Optional check of `/api/{ver}/command` for in-flight mutating commands (ignore 404).
    let cmd_url = format!("{active_base}/api/{api_ver}/command");
    if let Ok((code, Some(Value::Array(items)))) =
        get_servarr_json(client, &cmd_url, k, opts.probe_timeout).await
    {
        if code.is_success() {
            for item in &items {
                if let Some(reason) = active_mutating_command_reason(item) {
                    queue_quiesced = false;
                    active_reasons.push(reason);
                }
            }
        }
    }

    if active_reasons.is_empty() && schedule_disabled && queue_quiesced {
        SingleAppProbeOutcome {
            status: ObservedWriterStatus {
                writer_id: app.id.clone(),
                app_id: app.id.clone(),
                state: WriterRuntimeState::Quiesced,
                cannot_write: true,
                process_stopped: false,
                schedule_disabled: true,
                queue_quiesced: true,
                pid: None,
                endpoint: Some(active_base.clone()),
                high_water_mark: hwm,
                observed_at: now,
                detail: Some(format!(
                    "retired {} API at {} confirmed quiesced (RSS sync, automatic search, and download clients disabled)",
                    app.kind.display_name(),
                    active_base
                )),
            },
            quiescence: LocalQuiescenceStatus::ApiQuiesced,
            transient_read_timeout: false,
        }
    } else {
        SingleAppProbeOutcome {
            status: ObservedWriterStatus {
                writer_id: app.id.clone(),
                app_id: app.id.clone(),
                state: WriterRuntimeState::Active,
                cannot_write: false,
                process_stopped: false,
                schedule_disabled,
                queue_quiesced,
                pid: None,
                endpoint: Some(active_base.clone()),
                high_water_mark: hwm,
                observed_at: now,
                detail: Some(format!(
                    "split-brain risk: former writer '{}' is reachable and actively unfenced at {} ({})",
                    app.id,
                    active_base,
                    active_reasons.join("; ")
                )),
            },
            quiescence: LocalQuiescenceStatus::ActiveUnfenced,
            transient_read_timeout: false,
        }
    }
}

/// Probe retired local `*arr` instances directly (stopped container/endpoint OR API-quiesced)
/// and synthesize canonical `FenceEvidenceInput` for cutover or background health verification.
pub async fn probe_local_arr_quiescence(
    apps: &[DiscoveredApp],
    api_keys_by_app_id: &BTreeMap<String, SecretString>,
    expected_plan_digest: &str,
    expected_generation: u64,
    now: DateTime<Utc>,
) -> LocalQuiescenceProbeReport {
    probe_local_arr_quiescence_with_options(
        apps,
        api_keys_by_app_id,
        expected_plan_digest,
        expected_generation,
        &LocalQuiescenceProbeOptions::default(),
        now,
    )
    .await
}

/// Probe retired local `*arr` instances with explicit timeout and optional Docker socket path.
pub async fn probe_local_arr_quiescence_with_options(
    apps: &[DiscoveredApp],
    api_keys_by_app_id: &BTreeMap<String, SecretString>,
    expected_plan_digest: &str,
    expected_generation: u64,
    opts: &LocalQuiescenceProbeOptions,
    now: DateTime<Utc>,
) -> LocalQuiescenceProbeReport {
    let client = HttpClientPool::shared().no_redirect_lan_safe();
    let mut writer_statuses = Vec::with_capacity(apps.len());
    let mut writer_marks = BTreeMap::new();
    let mut statuses_by_app = BTreeMap::new();
    let mut any_non_quiesced = false;
    let mut all_non_quiesced_were_timeouts = true;

    for app in apps {
        let outcome =
            probe_single_app(client, app, api_keys_by_app_id.get(&app.id), opts, now).await;
        if !matches!(
            outcome.quiescence,
            LocalQuiescenceStatus::Stopped | LocalQuiescenceStatus::ApiQuiesced
        ) {
            any_non_quiesced = true;
            if !outcome.transient_read_timeout {
                all_non_quiesced_were_timeouts = false;
            }
        }
        writer_marks.insert(app.id.clone(), json!(&outcome.status.high_water_mark));
        statuses_by_app.insert(app.id.clone(), outcome.quiescence);
        writer_statuses.push(outcome.status);
    }

    let external_high_water_mark = ExternalHighWaterMark {
        observed_at: now,
        writer_marks,
        mark_digest: String::new(),
    }
    .with_digest();

    let mut evidence = FenceEvidenceInput {
        observer_id: LOCAL_QUIESCENCE_OBSERVER_ID.to_string(),
        observer_kind: LOCAL_QUIESCENCE_OBSERVER_KIND.to_string(),
        observed_at: now,
        max_age_seconds: Some(DEFAULT_MAX_FENCE_AGE_SECONDS),
        expected_plan_digest: Some(expected_plan_digest.to_string()),
        expected_generation: Some(expected_generation),
        writer_statuses,
        external_high_water_mark,
        evidence_digest: String::new(),
    };
    evidence.evidence_digest = evidence.compute_canonical_digest();

    LocalQuiescenceProbeReport {
        evidence,
        statuses_by_app,
        only_transient_read_timeouts: any_non_quiesced && all_non_quiesced_were_timeouts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fence::{validate_fence_observer_evidence, FenceValidationContext};
    use crate::types::{AuthHarvestStatus, DiscoverySource};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_sonarr_app(port: u16) -> DiscoveredApp {
        serde_json::from_value(json!({
            "id": "sonarr",
            "kind": "sonarr",
            "name": "Sonarr",
            "family": "core_arr",
            "sources": [DiscoverySource::LocalFilesystem],
            "url": format!("http://127.0.0.1:{port}"),
            "reachable": true,
            "mounts": [],
            "root_folders": ["/synthetic/tv"],
            "download_dirs": [],
            "vault_slots": ["web.sonarr_compat_api_key"],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig,
            "notes": [],
            "metadata": { "db_series_count": 7 }
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn stopped_instance_probe_succeeds_without_external_observer() {
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let app = sample_sonarr_app(closed_port);
        let now = Utc::now();
        let report = probe_local_arr_quiescence_with_options(
            &[app],
            &BTreeMap::new(),
            "plan-stopped-1",
            1,
            &LocalQuiescenceProbeOptions {
                probe_timeout: Duration::from_millis(300),
                docker_socket: None,
            },
            now,
        )
        .await;
        assert!(report.all_quiesced_or_stopped());
        assert!(!report.has_active_split_brain());
        assert_eq!(
            report.statuses_by_app.get("sonarr"),
            Some(&LocalQuiescenceStatus::Stopped)
        );
        assert_eq!(
            report.evidence.writer_statuses[0].state,
            WriterRuntimeState::Stopped
        );

        let req = BTreeSet::from(["sonarr".to_string()]);
        let validation = validate_fence_observer_evidence(
            &report.evidence,
            &FenceValidationContext {
                expected_plan_digest: "plan-stopped-1",
                expected_generation: 1,
                required_writer_ids: &req,
                committed_fence: None,
                committed_high_water_mark: None,
                now,
            },
        );
        assert!(validation.valid, "{:?}", validation.blockers);
    }

    #[tokio::test]
    async fn api_quiesced_servarr_succeeds_and_split_brain_active_flags_block() {
        let rss_enabled = Arc::new(AtomicBool::new(false));
        let auto_search_enabled = Arc::new(AtomicBool::new(false));
        let client_enabled = Arc::new(AtomicBool::new(false));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let rss_f = Arc::clone(&rss_enabled);
        let auto_f = Arc::clone(&auto_search_enabled);
        let dc_f = Arc::clone(&client_enabled);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let rss = rss_f.load(Ordering::SeqCst);
                let auto_s = auto_f.load(Ordering::SeqCst);
                let dc = dc_f.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let low = req.to_ascii_lowercase();
                    let authed = low.contains("x-api-key: sonarr-secret-key");
                    let (status_line, body) = if req.contains("GET /ping") {
                        ("HTTP/1.1 200 OK", r#"{"status":"OK"}"#.to_string())
                    } else if !authed {
                        (
                            "HTTP/1.1 401 Unauthorized",
                            r#"{"message":"Unauthorized"}"#.to_string(),
                        )
                    } else if req.contains("GET /api/v3/system/status") {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"appName":"Sonarr","version":"4.0.8.1874"}"#.to_string(),
                        )
                    } else if req.contains("GET /api/v3/indexer") {
                        (
                            "HTTP/1.1 200 OK",
                            format!(
                                r#"[{{"id":1,"name":"BTN","enableRss":{rss},"enableAutomaticSearch":{auto_s},"enableInteractiveSearch":true}}]"#
                            ),
                        )
                    } else if req.contains("GET /api/v3/downloadclient") {
                        (
                            "HTTP/1.1 200 OK",
                            format!(r#"[{{"id":1,"name":"qBit","enable":{dc}}}]"#),
                        )
                    } else if req.contains("GET /api/v3/command") {
                        ("HTTP/1.1 200 OK", "[]".to_string())
                    } else {
                        ("HTTP/1.1 404 Not Found", "{}".to_string())
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let app = sample_sonarr_app(port);
        let keys = BTreeMap::from([("sonarr".into(), SecretString::new("sonarr-secret-key"))]);
        let opts = LocalQuiescenceProbeOptions {
            probe_timeout: Duration::from_millis(500),
            docker_socket: None,
        };
        let now = Utc::now();
        let req_ids = BTreeSet::from(["sonarr".to_string()]);

        // 1. Fully quiesced via *arr API -> ApiQuiesced & valid fence evidence!
        let ok_rep = probe_local_arr_quiescence_with_options(
            std::slice::from_ref(&app),
            &keys,
            "plan-q",
            1,
            &opts,
            now,
        )
        .await;
        assert!(ok_rep.all_quiesced_or_stopped());
        assert_eq!(
            ok_rep.statuses_by_app.get("sonarr"),
            Some(&LocalQuiescenceStatus::ApiQuiesced)
        );
        assert_eq!(
            ok_rep.evidence.writer_statuses[0].state,
            WriterRuntimeState::Quiesced
        );
        let val_ok = validate_fence_observer_evidence(
            &ok_rep.evidence,
            &FenceValidationContext {
                expected_plan_digest: "plan-q",
                expected_generation: 1,
                required_writer_ids: &req_ids,
                committed_fence: None,
                committed_high_water_mark: None,
                now,
            },
        );
        assert!(val_ok.valid, "{:?}", val_ok.blockers);

        // 2. RSS sync enabled -> split-brain ActiveUnfenced!
        rss_enabled.store(true, Ordering::SeqCst);
        let rss_rep = probe_local_arr_quiescence_with_options(
            std::slice::from_ref(&app),
            &keys,
            "plan-q",
            1,
            &opts,
            now,
        )
        .await;
        assert!(rss_rep.has_active_split_brain());
        assert_eq!(
            rss_rep.evidence.writer_statuses[0].state,
            WriterRuntimeState::Active
        );
        rss_enabled.store(false, Ordering::SeqCst);

        // 3. Automatic search enabled -> split-brain ActiveUnfenced!
        auto_search_enabled.store(true, Ordering::SeqCst);
        let auto_rep = probe_local_arr_quiescence_with_options(
            std::slice::from_ref(&app),
            &keys,
            "plan-q",
            1,
            &opts,
            now,
        )
        .await;
        assert!(auto_rep.has_active_split_brain());
        auto_search_enabled.store(false, Ordering::SeqCst);

        // 4. Download client enabled -> split-brain ActiveUnfenced!
        client_enabled.store(true, Ordering::SeqCst);
        let dc_rep = probe_local_arr_quiescence_with_options(
            std::slice::from_ref(&app),
            &keys,
            "plan-q",
            1,
            &opts,
            now,
        )
        .await;
        assert!(dc_rep.has_active_split_brain());
        client_enabled.store(false, Ordering::SeqCst);

        // 5. Missing/wrong API key while reachable -> ActiveUnfenced!
        let nokey_rep = probe_local_arr_quiescence_with_options(
            std::slice::from_ref(&app),
            &BTreeMap::new(),
            "plan-q",
            1,
            &opts,
            now,
        )
        .await;
        assert!(nokey_rep.has_active_split_brain());

        server.abort();
        let _ = server.await;
    }
}
