use crate::types::{
    AuthHarvestStatus, ClientEvidence, DiscoverRequest, DiscoveredApp, DiscoverySource,
    ManualRemoteApp, MountMapping, PreservedDownloadClient, UpstreamAppKind,
};
use monarr_core::{MonarrError, Result};
use monarr_kernel::{
    read_bounded_json, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinSet;
use walkdir::WalkDir;

const MAX_DOCKER_HTTP_BYTES: usize = 8 * 1024 * 1024;
const MAX_DISCOVERY_CONFIG_BYTES: usize = 4 * 1024 * 1024;
const MAX_PARALLEL_PROBES: usize = 16;
const DOCKER_TIMEOUT: Duration = Duration::from_secs(3);

fn is_valid_docker_cid(cid: &str) -> bool {
    (1..=64).contains(&cid.len()) && cid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_proc_bounded(path: &str, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    let n = file
        .take((max_bytes as u64).saturating_add(1))
        .read_to_string(&mut buf)
        .ok()?;
    (n <= max_bytes).then_some(buf)
}

fn mount_config_priority(dst_low: &str) -> Option<u8> {
    match dst_low {
        "/config" | "/etc/jellyfin" | "/var/lib/plexmediaserver" | "/root/.config/autobrr" => {
            Some(0)
        }
        "/app/config" => Some(1),
        "/data" => Some(2),
        _ => None,
    }
}

/// Detect whether Monarr is executing inside a Linux container (Docker/Podman/containerd/LXC).
pub fn is_running_in_container() -> bool {
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return true;
    }
    if let Some(cgroup) = read_proc_bounded("/proc/1/cgroup", 64 * 1024) {
        let low = cgroup.to_ascii_lowercase();
        if low.contains("docker")
            || low.contains("containerd")
            || low.contains("kubepods")
            || low.contains("lxc")
            || low.contains("podman")
        {
            return true;
        }
    }
    false
}

fn detect_container_default_gateway() -> Option<String> {
    let raw = read_proc_bounded("/proc/net/route", 64 * 1024)?;
    parse_proc_net_route_gateway(&raw)
}

fn parse_proc_net_route_gateway(raw: &str) -> Option<String> {
    for line in raw.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 3 && fields[1] == "00000000" {
            if let Ok(gw_le) = u32::from_str_radix(fields[2], 16) {
                if gw_le != 0 {
                    let ip = std::net::Ipv4Addr::from(u32::from_be(gw_le));
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

fn validate_probe_url(raw: &str) -> std::result::Result<url::Url, String> {
    validate_http_url_with_policy(raw, IpScopePolicy::AllowPrivateButBlockMetadata)
        .map_err(|e| format!("SSRF guard: {e}"))
}

fn append_unique_url(list: &mut Vec<String>, candidate: String) {
    let clean = crate::harvesters::scrub_url_secrets(&candidate);
    if !clean.is_empty() && !list.contains(&clean) {
        list.push(clean);
    }
}

#[derive(Debug, Clone)]
pub struct RawDiscoveredStack {
    pub docker_available: bool,
    pub docker_error: Option<String>,
    pub apps: Vec<DiscoveredApp>,
    pub preserved_download_clients: Vec<PreservedDownloadClient>,
    pub warnings: Vec<String>,
}

/// Infer `UpstreamAppKind` from a container image, service name, or Unraid template name.
pub fn infer_app_kind(hint: &str) -> Option<UpstreamAppKind> {
    let low = hint.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    // Check more specific variants before general substrings.
    let checks: &[(&str, UpstreamAppKind)] = &[
        ("jellyseerr", UpstreamAppKind::Jellyseerr),
        ("overseerr", UpstreamAppKind::Overseerr),
        ("qbittorrent", UpstreamAppKind::Qbittorrent),
        ("plexmediaserver", UpstreamAppKind::Plex),
        ("pms-docker", UpstreamAppKind::Plex),
        ("linuxserver/plex", UpstreamAppKind::Plex),
        ("cross-seed", UpstreamAppKind::CrossSeed),
        ("cross_seed", UpstreamAppKind::CrossSeed),
        ("crossseed", UpstreamAppKind::CrossSeed),
        ("transmission", UpstreamAppKind::Transmission),
        ("maintainerr", UpstreamAppKind::Maintainerr),
        ("dispatcharr", UpstreamAppKind::Dispatcharr),
        ("recyclarr", UpstreamAppKind::Recyclarr),
        ("prowlarr", UpstreamAppKind::Prowlarr),
        ("jackett", UpstreamAppKind::Jackett),
        ("sonarr", UpstreamAppKind::Sonarr),
        ("radarr", UpstreamAppKind::Radarr),
        ("lidarr", UpstreamAppKind::Lidarr),
        ("bazarr", UpstreamAppKind::Bazarr),
        ("sabnzbd", UpstreamAppKind::Sabnzbd),
        ("nzbget", UpstreamAppKind::Nzbget),
        ("jellyfin", UpstreamAppKind::Jellyfin),
        ("autobrr", UpstreamAppKind::Autobrr),
        ("readarr", UpstreamAppKind::Readarr),
        ("chaptarr", UpstreamAppKind::Chaptarr),
        ("whisparr", UpstreamAppKind::Whisparr),
        ("kapowarr", UpstreamAppKind::Kapowarr),
        ("tautulli", UpstreamAppKind::Tautulli),
        ("seerr", UpstreamAppKind::Seerr),
        ("qbit", UpstreamAppKind::Qbittorrent),
        ("plex", UpstreamAppKind::Plex),
    ];
    for (needle, kind) in checks {
        if low.contains(needle) {
            return Some(*kind);
        }
    }
    None
}

pub async fn discover_raw_stack(req: &DiscoverRequest) -> RawDiscoveredStack {
    let mut raw_apps: Vec<DiscoveredApp> = Vec::new();
    let mut preserved_download_clients = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 1. Docker Engine Socket / DOCKER_HOST (read-only GETs)
    let (docker_available, docker_error, docker_apps) =
        discover_docker(req, &mut preserved_download_clients).await;
    raw_apps.extend(docker_apps);

    // 2. Docker Compose + Unraid Templates + Local Filesystem config scan (blocking WalkDir/IO off Tokio workers)
    let req_for_fs = req.clone();
    let in_container = is_running_in_container();
    let default_gw = if in_container {
        detect_container_default_gateway()
    } else {
        None
    };
    match tokio::task::spawn_blocking(move || {
        let mut fs_warnings = Vec::new();
        let search_roots = collect_search_roots(&req_for_fs);
        let (local_apps, mut preserved) = discover_local_filesystem(&search_roots);
        crate::client_inventory::inventory_exports(
            &req_for_fs.search_roots,
            &mut preserved,
            &mut fs_warnings,
        );
        let mut apps = discover_compose_and_unraid_with_env(
            &req_for_fs,
            &search_roots,
            &mut fs_warnings,
            in_container,
            default_gw.as_deref(),
            &mut preserved,
        );
        apps.extend(local_apps);
        (apps, preserved, fs_warnings)
    })
    .await
    {
        Ok((fs_apps, preserved, fs_warnings)) => {
            raw_apps.extend(fs_apps);
            preserved_download_clients.extend(preserved);
            warnings.extend(fs_warnings);
        }
        Err(e) => warnings.push(format!("filesystem discovery task failed: {e}")),
    }

    // 3. Manual remote apps (validated + scrubbed)
    for remote in &req.remote_apps {
        raw_apps.push(build_remote_app(remote));
    }

    // 4. Merge multi-source instances cleanly & probe reachability
    let mut merged = merge_discovered_apps(raw_apps);
    if req.probe_localhost {
        probe_apps_and_localhost(&mut merged).await;
    } else if !req.remote_apps.is_empty() || in_container {
        probe_existing_apps(&mut merged).await;
    }

    // Sort deterministically by family, then kind, then id
    merged.sort_by(|a, b| {
        a.family
            .cmp(&b.family)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });

    RawDiscoveredStack {
        docker_available,
        docker_error,
        apps: merged,
        preserved_download_clients,
        warnings,
    }
}

fn new_app_skeleton(
    id: String,
    kind: UpstreamAppKind,
    name: String,
    source: DiscoverySource,
) -> DiscoveredApp {
    DiscoveredApp {
        id,
        kind,
        name,
        family: kind.family(),
        sources: vec![source],
        url: None,
        candidate_urls: Vec::new(),
        url_base: None,
        port: None,
        reachable: false,
        container_id: None,
        container_name: None,
        container_image: None,
        container_running: None,
        compose_file: None,
        compose_service: None,
        unraid_template: None,
        config_dir: None,
        config_file: None,
        db_file: None,
        mounts: Vec::new(),
        root_folders: Vec::new(),
        download_dirs: Vec::new(),
        username: None,
        vault_slots: Vec::new(),
        auth_status: AuthHarvestStatus::NoAuthRequired,
        recommended_modules: kind.recommended_modules().to_vec(),
        notes: Vec::new(),
        metadata: BTreeMap::new(),
    }
}

fn build_remote_app(remote: &ManualRemoteApp) -> DiscoveredApp {
    let name = remote
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| remote.kind.display_name().to_string());
    let id = slug_for(remote.kind, &name);
    let mut app = new_app_skeleton(id, remote.kind, name, DiscoverySource::ManualRemote);
    let scrubbed = crate::harvesters::scrub_url_secrets(&remote.url)
        .trim_end_matches('/')
        .to_string();
    match validate_probe_url(&scrubbed) {
        Ok(mut parsed) => {
            app.port = parsed.port_or_known_default();
            let path = parsed.path().trim_end_matches('/').to_string();
            if !path.is_empty() && path != "/" {
                app.url_base = Some(path);
                parsed.set_path("");
            }
            let origin = parsed.as_str().trim_end_matches('/').to_string();
            app.url = Some(origin.clone());
            append_unique_url(&mut app.candidate_urls, origin);
        }
        Err(reason) => {
            app.notes
                .push(format!("Rejected unsafe remote URL: {reason}"));
        }
    }
    app.config_dir = remote.config_dir.clone();
    app
}

fn slug_for(kind: UpstreamAppKind, name: &str) -> String {
    let mut s = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            s.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !s.is_empty() {
            s.push('-');
            prev_dash = true;
        }
    }
    let clean = s.trim_matches('-');
    let raw_id = if clean.is_empty() || clean == kind.as_str() {
        kind.as_str().to_string()
    } else if clean.starts_with(kind.as_str()) {
        clean.to_string()
    } else {
        format!("{}-{clean}", kind.as_str())
    };
    if raw_id.len() <= 60 {
        return raw_id;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let suffix = format!("{:08x}", (hash ^ (hash >> 32)) as u32);
    let prefix = raw_id.get(..51).unwrap_or(&raw_id).trim_end_matches('-');
    format!("{prefix}-{suffix}")
}

const MAX_DISCOVERY_WALK_ENTRIES: usize = 50_000;

fn should_traverse_discovery_entry(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return true;
    }
    let name = entry.file_name().to_string_lossy();
    !matches!(
        name.as_ref(),
        "overlay2" | "containerd" | "Caches" | ".Trash" | ".git" | "node_modules" | "target"
    )
}

fn collect_search_roots(req: &DiscoverRequest) -> Vec<PathBuf> {
    let mut set = BTreeSet::new();
    for r in &req.search_roots {
        if !crate::client_inventory::is_export(r) && r.exists() {
            set.insert(r.clone());
        }
    }
    if req.use_default_paths {
        let mut defaults = vec![
            PathBuf::from("/opt"),
            PathBuf::from("/srv"),
            PathBuf::from("/mnt/user/appdata"),
            PathBuf::from("/boot/config/plugins/dockerMan/templates-user"),
            PathBuf::from("/var/lib"),
            PathBuf::from("/etc"),
        ];
        if let Ok(home) = std::env::var("HOME") {
            let h = PathBuf::from(home);
            defaults.push(h.join(".config"));
            defaults.push(h.join("Library/Application Support"));
            defaults.push(h.join("docker"));
            defaults.push(h.join("stacks"));
        }
        for d in defaults {
            if d.exists() {
                set.insert(d);
            }
        }
    }
    set.into_iter().collect()
}

// ---- Docker Engine Socket / HTTP Client ----

async fn discover_docker(
    req: &DiscoverRequest,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> (bool, Option<String>, Vec<DiscoveredApp>) {
    let docker_host = req
        .docker_host
        .clone()
        .or_else(|| std::env::var("DOCKER_HOST").ok());

    if let Some(ref host) = docker_host {
        let trimmed = host.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("tcp://") {
            let base = if let Some(rest) = trimmed.strip_prefix("tcp://") {
                format!("http://{rest}")
            } else {
                trimmed.to_string()
            };
            return discover_docker_http(&base, preserved).await;
        }
        if let Some(sock_path) = trimmed.strip_prefix("unix://") {
            return discover_docker_unix(Path::new(sock_path), preserved).await;
        }
    }

    if let Some(ref sock) = req.docker_socket {
        return discover_docker_unix(sock, preserved).await;
    }

    if !req.use_default_paths {
        return (false, None, Vec::new());
    }

    let default_socks = [
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
    ];
    for sock in default_socks {
        if sock.exists() {
            return discover_docker_unix(&sock, preserved).await;
        }
    }
    (false, None, Vec::new())
}

async fn discover_docker_http(
    base_url: &str,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> (bool, Option<String>, Vec<DiscoveredApp>) {
    if let Err(reason) = validate_probe_url(base_url) {
        return (false, Some(reason), Vec::new());
    }
    let client = HttpClientPool::shared().no_redirect_lan_safe();
    let base = crate::harvesters::scrub_url_secrets(base_url)
        .trim_end_matches('/')
        .to_string();
    let Ok(resp) = client
        .get(format!("{base}/containers/json?all=1"))
        .timeout(DOCKER_TIMEOUT)
        .send()
        .await
    else {
        return (
            false,
            Some(format!("docker TCP endpoint '{base}' unreachable")),
            Vec::new(),
        );
    };
    if !resp.status().is_success() {
        return (
            false,
            Some(format!("docker HTTP {}", resp.status())),
            Vec::new(),
        );
    }
    let Ok(containers) = read_bounded_json::<Vec<Value>>(resp, MAX_DOCKER_HTTP_BYTES).await else {
        return (
            false,
            Some("invalid docker containers JSON".into()),
            Vec::new(),
        );
    };
    let mut pending: Vec<(usize, Value, String)> = Vec::new();
    for c in containers {
        let Some(cid) = c.get("Id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_docker_cid(cid) {
            continue;
        }
        let idx = pending.len();
        let cid = cid.to_string();
        pending.push((idx, c, cid));
    }

    let mut inspected: Vec<(usize, Value, Option<Value>)> = Vec::with_capacity(pending.len());
    let mut set = JoinSet::new();
    for (idx, c, cid) in pending {
        if set.len() >= MAX_PARALLEL_PROBES {
            if let Some(Ok(item)) = set.join_next().await {
                inspected.push(item);
            }
        }
        let client = client.clone();
        let base = base.clone();
        set.spawn(async move {
            let detail = client
                .get(format!("{base}/containers/{cid}/json"))
                .timeout(DOCKER_TIMEOUT)
                .send()
                .await
                .ok();
            let inspect = if let Some(r) = detail {
                read_bounded_json::<Value>(r, MAX_DOCKER_HTTP_BYTES)
                    .await
                    .ok()
            } else {
                None
            };
            (idx, c, inspect)
        });
    }
    while let Some(res) = set.join_next().await {
        if let Ok(item) = res {
            inspected.push(item);
        }
    }
    inspected.sort_by_key(|(idx, _, _)| *idx);

    let mut apps = Vec::new();
    for (_, c, inspect) in inspected {
        if let Some(app) = parse_docker_container(&c, inspect.as_ref(), preserved) {
            apps.push(app);
        }
    }
    (true, None, apps)
}

#[cfg(unix)]
async fn discover_docker_unix(
    sock_path: &Path,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> (bool, Option<String>, Vec<DiscoveredApp>) {
    let list_json = match docker_unix_get_json(sock_path, "/containers/json?all=1").await {
        Ok(v) => v,
        Err(e) => return (false, Some(e.to_string()), Vec::new()),
    };
    let Some(containers) = list_json.as_array() else {
        return (
            true,
            Some("docker /containers/json did not return an array".into()),
            Vec::new(),
        );
    };
    let mut pending: Vec<(usize, Value, String)> = Vec::new();
    for c in containers {
        let Some(cid) = c.get("Id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_docker_cid(cid) {
            continue;
        }
        let idx = pending.len();
        pending.push((idx, c.clone(), cid.to_string()));
    }

    let mut inspected: Vec<(usize, Value, Option<Value>)> = Vec::with_capacity(pending.len());
    let mut set = JoinSet::new();
    for (idx, c, cid) in pending {
        if set.len() >= MAX_PARALLEL_PROBES {
            if let Some(Ok(item)) = set.join_next().await {
                inspected.push(item);
            }
        }
        let sock = sock_path.to_path_buf();
        set.spawn(async move {
            let inspect = docker_unix_get_json(&sock, &format!("/containers/{cid}/json"))
                .await
                .ok();
            (idx, c, inspect)
        });
    }
    while let Some(res) = set.join_next().await {
        if let Ok(item) = res {
            inspected.push(item);
        }
    }
    inspected.sort_by_key(|(idx, _, _)| *idx);

    let mut apps = Vec::new();
    for (_, c, inspect) in inspected {
        if let Some(app) = parse_docker_container(&c, inspect.as_ref(), preserved) {
            apps.push(app);
        }
    }
    (true, None, apps)
}

#[cfg(not(unix))]
async fn discover_docker_unix(
    _sock_path: &Path,
    _preserved: &mut Vec<PreservedDownloadClient>,
) -> (bool, Option<String>, Vec<DiscoveredApp>) {
    (
        false,
        Some("Unix domain socket Docker discovery is only supported on Unix hosts".into()),
        Vec::new(),
    )
}

#[cfg(unix)]
pub(crate) async fn docker_unix_get_json(sock_path: &Path, path: &str) -> Result<Value> {
    if !path.starts_with('/')
        || path.contains("..")
        || path
            .bytes()
            .any(|b| b <= b' ' || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err(MonarrError::Policy(
            "rejected invalid docker socket request path".to_string(),
        ));
    }
    let deadline = tokio::time::Instant::now() + DOCKER_TIMEOUT;
    let mut stream = tokio::time::timeout_at(deadline, tokio::net::UnixStream::connect(sock_path))
        .await
        .map_err(|_| {
            MonarrError::Network(format!(
                "docker socket '{}' connect timeout",
                sock_path.display()
            ))
        })?
        .map_err(|e| {
            MonarrError::Network(format!(
                "docker socket '{}' connect failed: {e}",
                sock_path.display()
            ))
        })?;

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout_at(deadline, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| MonarrError::Network("docker socket write timeout".into()))?
        .map_err(|e| MonarrError::Network(format!("docker socket write failed: {e}")))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = tokio::time::timeout_at(deadline, stream.read(&mut buf))
            .await
            .map_err(|_| MonarrError::Network("docker socket read timeout".into()))?
            .map_err(|e| MonarrError::Network(format!("docker socket read failed: {e}")))?;
        if n == 0 {
            break;
        }
        if raw.len() + n > MAX_DOCKER_HTTP_BYTES {
            return Err(MonarrError::Parse(
                "docker socket response exceeded 8 MiB cap".into(),
            ));
        }
        raw.extend_from_slice(&buf[..n]);
    }

    let Some(split_pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(MonarrError::Parse(
            "malformed HTTP response from docker socket".into(),
        ));
    };
    let head = String::from_utf8_lossy(&raw[..split_pos]);
    let status_line = head.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(MonarrError::Network(format!(
            "docker GET '{path}' returned HTTP {status_code}"
        )));
    }

    let is_chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    let body_raw = &raw[split_pos + 4..];
    let body = if is_chunked {
        decode_http_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };
    serde_json::from_slice(&body)
        .map_err(|e| MonarrError::Parse(format!("invalid docker JSON: {e}")))
}

#[cfg(unix)]
fn decode_http_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") {
        let size_line = std::str::from_utf8(&data[..crlf])
            .map_err(|_| MonarrError::Parse("invalid chunked encoding header".into()))?;
        let hex_len = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_len, 16)
            .map_err(|_| MonarrError::Parse(format!("invalid chunk size '{hex_len}'")))?;
        data = &data[crlf + 2..];
        if chunk_len == 0 {
            break;
        }
        if data.len() < chunk_len {
            return Err(MonarrError::Parse("truncated HTTP chunk body".into()));
        }
        out.extend_from_slice(&data[..chunk_len]);
        data = &data[chunk_len..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

fn parse_docker_container(
    summary: &Value,
    inspect: Option<&Value>,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> Option<DiscoveredApp> {
    let in_container = is_running_in_container();
    let default_gw = if in_container {
        detect_container_default_gateway()
    } else {
        None
    };
    parse_docker_container_with_env(
        summary,
        inspect,
        in_container,
        default_gw.as_deref(),
        preserved,
    )
}

fn parse_docker_container_with_env(
    summary: &Value,
    inspect: Option<&Value>,
    in_container: bool,
    default_gw: Option<&str>,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> Option<DiscoveredApp> {
    let image = summary
        .get("Image")
        .and_then(Value::as_str)
        .or_else(|| {
            inspect
                .and_then(|i| i.pointer("/Config/Image"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let cid = summary
        .get("Id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let inspect_image = inspect.and_then(|v| v.pointer("/Config/Image")?.as_str());
    for reference in [Some(image), inspect_image].into_iter().flatten() {
        if let Some(source) = crate::client_inventory::deployment(
            reference,
            cid.as_bytes(),
            ClientEvidence::DockerImage,
        ) {
            preserved.push(source);
            return None;
        }
    }
    let raw_name = summary
        .get("Names")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .or_else(|| inspect.and_then(|i| i.get("Name")).and_then(Value::as_str))
        .unwrap_or("")
        .trim_start_matches('/');

    let kind = infer_app_kind(image).or_else(|| infer_app_kind(raw_name))?;
    let name = if raw_name.is_empty() {
        kind.display_name().to_string()
    } else {
        raw_name.to_string()
    };
    let id = slug_for(kind, &name);
    let mut app = new_app_skeleton(id, kind, name, DiscoverySource::DockerSocket);
    app.container_id = summary
        .get("Id")
        .and_then(Value::as_str)
        .map(|s| s.chars().take(12).collect());
    app.container_name = if raw_name.is_empty() {
        None
    } else {
        Some(raw_name.to_string())
    };
    app.container_image = if image.is_empty() {
        None
    } else {
        Some(image.to_string())
    };
    app.container_running = summary
        .get("State")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("running"))
        .or_else(|| {
            inspect
                .and_then(|i| i.pointer("/State/Running"))
                .and_then(Value::as_bool)
        });

    // Extract compose labels & non-secret env metadata first (so compose_service is available for URLs)
    if let Some(labels) = inspect
        .and_then(|i| i.pointer("/Config/Labels"))
        .or_else(|| summary.get("Labels"))
        .and_then(Value::as_object)
    {
        if let Some(cf) = labels
            .get("com.docker.compose.project.config_files")
            .and_then(Value::as_str)
        {
            if let Some(first) = cf.split(',').next() {
                app.compose_file = Some(PathBuf::from(first.trim()));
            }
        }
        if let Some(svc) = labels
            .get("com.docker.compose.service")
            .and_then(Value::as_str)
        {
            app.compose_service = Some(svc.to_string());
        }
    }
    if let Some(envs) = inspect
        .and_then(|i| i.pointer("/Config/Env"))
        .and_then(Value::as_array)
    {
        for e in envs.iter().filter_map(Value::as_str) {
            if let Some((k, v)) = e.split_once('=') {
                let ku = k.trim().to_ascii_uppercase();
                if matches!(ku.as_str(), "URL_BASE" | "BASE_URL" | "SUBFOLDER")
                    && !v.trim().is_empty()
                {
                    app.url_base = Some(format!("/{}", v.trim().trim_matches('/')));
                }
                if matches!(ku.as_str(), "PUID" | "PGID" | "TZ") {
                    app.metadata.insert(ku, Value::String(v.trim().to_string()));
                }
            }
        }
    }

    // Extract published AND private container ports
    let mut public_port: Option<u16> = None;
    let mut private_port: Option<u16> = None;
    if let Some(ports) = summary.get("Ports").and_then(Value::as_array) {
        for p in ports {
            let pub_p = p
                .get("PublicPort")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            let priv_p = p
                .get("PrivatePort")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            if let Some(pp) = priv_p {
                if pp == kind.default_port() || private_port.is_none() {
                    private_port = Some(pp);
                }
            }
            if let Some(hp) = pub_p {
                if priv_p == Some(kind.default_port()) || public_port.is_none() {
                    public_port = Some(hp);
                }
            }
        }
    }
    if let Some(pb) = inspect
        .and_then(|i| i.pointer("/NetworkSettings/Ports"))
        .and_then(Value::as_object)
    {
        for (port_spec, bindings) in pb {
            let priv_p = port_spec
                .split('/')
                .next()
                .and_then(|s| s.parse::<u16>().ok());
            if let Some(pp) = priv_p {
                if pp == kind.default_port() || private_port.is_none() {
                    private_port = Some(pp);
                }
            }
            if let Some(arr) = bindings.as_array() {
                for b in arr {
                    if let Some(hp) = b
                        .get("HostPort")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u16>().ok())
                    {
                        if priv_p == Some(kind.default_port()) || public_port.is_none() {
                            public_port = Some(hp);
                        }
                    }
                }
            }
        }
    }
    if private_port.is_none() {
        if let Some(exposed) = inspect
            .and_then(|i| i.pointer("/Config/ExposedPorts"))
            .and_then(Value::as_object)
        {
            for spec in exposed.keys() {
                if let Some(pp) = spec.split('/').next().and_then(|s| s.parse::<u16>().ok()) {
                    if pp == kind.default_port() || private_port.is_none() {
                        private_port = Some(pp);
                    }
                }
            }
        }
    }

    // Extract /HostConfig/NetworkMode and /NetworkSettings/Networks
    let network_mode = inspect
        .and_then(|i| i.pointer("/HostConfig/NetworkMode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref nm) = network_mode {
        app.metadata
            .insert("docker_network_mode".into(), Value::String(nm.clone()));
    }

    let mut net_names: Vec<String> = Vec::new();
    let mut net_ips: Vec<String> = Vec::new();
    let mut net_gateways: Vec<String> = Vec::new();
    let mut net_aliases: Vec<String> = Vec::new();

    if let Some(nets) = inspect
        .and_then(|i| i.pointer("/NetworkSettings/Networks"))
        .or_else(|| summary.pointer("/NetworkSettings/Networks"))
        .and_then(Value::as_object)
    {
        for (net_name, net_val) in nets {
            if !net_names.contains(net_name) {
                net_names.push(net_name.clone());
            }
            if let Some(ip) = net_val
                .get("IPAddress")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !net_ips.contains(&ip.to_string()) {
                    net_ips.push(ip.to_string());
                }
            }
            if let Some(gw) = net_val
                .get("Gateway")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !net_gateways.contains(&gw.to_string()) {
                    net_gateways.push(gw.to_string());
                }
            }
            if let Some(aliases) = net_val.get("Aliases").and_then(Value::as_array) {
                for alias in aliases.iter().filter_map(Value::as_str) {
                    let a = alias.trim();
                    if !a.is_empty() && !net_aliases.contains(&a.to_string()) {
                        net_aliases.push(a.to_string());
                    }
                }
            }
        }
    }
    if let Some(ip) = inspect
        .and_then(|i| i.pointer("/NetworkSettings/IPAddress"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !net_ips.contains(&ip.to_string()) {
            net_ips.push(ip.to_string());
        }
    }
    if let Some(gw) = inspect
        .and_then(|i| i.pointer("/NetworkSettings/Gateway"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !net_gateways.contains(&gw.to_string()) {
            net_gateways.push(gw.to_string());
        }
    }
    if !net_names.is_empty() {
        app.metadata
            .insert("docker_networks".into(), serde_json::json!(net_names));
    }
    if !net_ips.is_empty() {
        app.metadata
            .insert("docker_ips".into(), serde_json::json!(net_ips));
    }
    if !net_gateways.is_empty() {
        app.metadata
            .insert("docker_gateways".into(), serde_json::json!(net_gateways));
    }
    if let Some(pp) = private_port {
        app.metadata.insert("private_port".into(), Value::from(pp));
    }
    if let Some(hp) = public_port {
        app.metadata.insert("public_port".into(), Value::from(hp));
    }

    let is_host_net = network_mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("host"));
    let container_port = private_port.or_else(|| {
        let dp = kind.default_port();
        (dp > 0).then_some(dp)
    });
    let host_port = public_port.or(if is_host_net { container_port } else { None });
    app.port = host_port.or(private_port);

    let mut candidate_urls: Vec<String> = Vec::new();
    if in_container {
        if !is_host_net {
            if let Some(pp) = container_port {
                if let Some(ref svc) = app.compose_service {
                    append_unique_url(&mut candidate_urls, format!("http://{svc}:{pp}"));
                }
                if let Some(ref cname) = app.container_name {
                    append_unique_url(&mut candidate_urls, format!("http://{cname}:{pp}"));
                }
                for alias in &net_aliases {
                    append_unique_url(&mut candidate_urls, format!("http://{alias}:{pp}"));
                }
                for ip in &net_ips {
                    append_unique_url(&mut candidate_urls, format!("http://{ip}:{pp}"));
                }
            }
        }
        if let Some(hp) = host_port {
            append_unique_url(
                &mut candidate_urls,
                format!("http://host.docker.internal:{hp}"),
            );
            for gw in &net_gateways {
                append_unique_url(&mut candidate_urls, format!("http://{gw}:{hp}"));
            }
            if let Some(gw) = default_gw {
                append_unique_url(&mut candidate_urls, format!("http://{gw}:{hp}"));
            }
            append_unique_url(&mut candidate_urls, format!("http://127.0.0.1:{hp}"));
        } else if let Some(pp) = private_port {
            append_unique_url(&mut candidate_urls, format!("http://127.0.0.1:{pp}"));
        }
    } else {
        if let Some(hp) = host_port {
            append_unique_url(&mut candidate_urls, format!("http://127.0.0.1:{hp}"));
        }
        if let Some(pp) = container_port {
            for ip in &net_ips {
                append_unique_url(&mut candidate_urls, format!("http://{ip}:{pp}"));
            }
            if let Some(ref svc) = app.compose_service {
                append_unique_url(&mut candidate_urls, format!("http://{svc}:{pp}"));
            }
            if let Some(ref cname) = app.container_name {
                append_unique_url(&mut candidate_urls, format!("http://{cname}:{pp}"));
            }
        }
    }
    app.url = candidate_urls.first().cloned();
    app.candidate_urls = candidate_urls;

    // Extract mounts from inspect or summary
    let mounts_val = inspect
        .and_then(|i| i.get("Mounts"))
        .or_else(|| summary.get("Mounts"))
        .and_then(Value::as_array);
    if let Some(mounts) = mounts_val {
        let mut best_cfg: Option<(u8, PathBuf)> = None;
        for m in mounts {
            let Some(src) = m.get("Source").and_then(Value::as_str) else {
                continue;
            };
            let Some(dst) = m.get("Destination").and_then(Value::as_str) else {
                continue;
            };
            let rw = m.get("RW").and_then(Value::as_bool).unwrap_or(true);
            let host_path = PathBuf::from(src);
            let container_path = PathBuf::from(dst);
            let dst_low = dst.to_ascii_lowercase();
            if let Some(prio) = mount_config_priority(&dst_low) {
                if best_cfg.as_ref().is_none_or(|(cur, _)| prio < *cur) {
                    best_cfg = Some((prio, host_path.clone()));
                }
            }
            app.mounts.push(MountMapping {
                host_path,
                container_path,
                read_only: !rw,
            });
        }
        if app.config_dir.is_none() {
            app.config_dir = best_cfg.map(|(_, p)| p);
        }
    }

    Some(app)
}

// ---- Docker Compose & Unraid Template Discovery ----

fn discover_compose_and_unraid_with_env(
    req: &DiscoverRequest,
    roots: &[PathBuf],
    warnings: &mut Vec<String>,
    in_container: bool,
    default_gw: Option<&str>,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> Vec<DiscoveredApp> {
    let mut apps = Vec::new();
    let mut seen_compose = BTreeSet::new();

    for cf in &req.compose_files {
        if cf.exists() && seen_compose.insert(cf.clone()) {
            match parse_compose_file_with_env(cf, in_container, default_gw, preserved) {
                Ok(parsed) => apps.extend(parsed),
                Err(e) => warnings.push(format!("failed parsing compose '{}': {e}", cf.display())),
            }
        }
    }

    let mut visited = 0usize;
    'compose_roots: for root in roots {
        for entry in WalkDir::new(root)
            .max_depth(5)
            .follow_links(false)
            .into_iter()
            .filter_entry(should_traverse_discovery_entry)
            .filter_map(|e| e.ok())
        {
            visited += 1;
            if visited > MAX_DISCOVERY_WALK_ENTRIES {
                warnings.push(format!(
                    "compose discovery capped at {MAX_DISCOVERY_WALK_ENTRIES} filesystem entries"
                ));
                break 'compose_roots;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy();
            if matches!(
                fname.as_ref(),
                "docker-compose.yml" | "docker-compose.yaml" | "compose.yml" | "compose.yaml"
            ) {
                let pb = path.to_path_buf();
                if seen_compose.insert(pb.clone()) {
                    match parse_compose_file_with_env(&pb, in_container, default_gw, preserved) {
                        Ok(parsed) => apps.extend(parsed),
                        Err(e) => {
                            warnings.push(format!("failed parsing compose '{}': {e}", pb.display()))
                        }
                    }
                }
            } else if fname.starts_with("my-") && fname.ends_with(".xml") {
                if let Some(app) = parse_unraid_with_inventory(path, preserved) {
                    apps.push(app);
                }
            }
        }
    }
    apps
}

fn load_sibling_dotenv(compose_path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(dir) = compose_path.parent() else {
        return map;
    };
    let env_path = dir.join(".env");
    let Ok(raw) = crate::harvesters::read_file_bounded_no_symlink(&env_path, 256 * 1024) else {
        return map;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(k.trim().to_string(), val);
        }
    }
    map
}

fn substitute_env(input: &str, env_map: &HashMap<String, String>) -> String {
    static ENV_RE: OnceLock<Regex> = OnceLock::new();
    let re = ENV_RE.get_or_init(|| {
        // `$$` is a literal `$`; the others are `${VAR}`, `${VAR:-default}`, `${VAR-default}`,
        // `${VAR:?message}` and `$VAR`.
        Regex::new(
            r"\$\$|\$\{([A-Za-z_][A-Za-z0-9_]*)(?:(:?[-?+])([^}]*))?\}|\$([A-Za-z_][A-Za-z0-9_]*)",
        )
        .expect("valid regex")
    });
    re.replace_all(input, |caps: &regex::Captures<'_>| {
        let Some(key) = caps.get(1).or_else(|| caps.get(4)) else {
            return "$".to_string();
        };
        let key = key.as_str();
        // Never leak daemon process secrets (MONARR_VAULT_KEY, MONARR_AUTH_TOKEN, etc.)
        let value = env_map.get(key).cloned().or_else(|| {
            matches!(key, "PUID" | "PGID" | "TZ")
                .then(|| std::env::var(key).ok())
                .flatten()
        });
        let operator = caps.get(2).map_or("", |m| m.as_str());
        let word = caps.get(3).map_or("", |m| m.as_str());
        // With a colon an empty variable counts as unset.
        let value = value.filter(|v| !(v.is_empty() && operator.starts_with(':')));
        match (value, operator.trim_start_matches(':')) {
            (Some(_), "+") => word.to_string(),
            (Some(value), _) => value,
            (None, "-") => word.to_string(),
            (None, _) => String::new(),
        }
    })
    .to_string()
}

/// Lightweight structured line-indent parser for Docker Compose `services:` blocks.
/// Avoids pulling a YAML parser crate while cleanly extracting image, container_name, ports, volumes, env.
pub fn parse_compose_file(path: &Path) -> Result<Vec<DiscoveredApp>> {
    let in_container = is_running_in_container();
    let default_gw = if in_container {
        detect_container_default_gateway()
    } else {
        None
    };
    parse_compose_file_with_env(path, in_container, default_gw.as_deref(), &mut Vec::new())
}

fn parse_compose_file_with_env(
    path: &Path,
    in_container: bool,
    default_gw: Option<&str>,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> Result<Vec<DiscoveredApp>> {
    let raw = crate::harvesters::read_file_bounded_no_symlink(path, MAX_DISCOVERY_CONFIG_BYTES)?;
    let env_map = load_sibling_dotenv(path);
    let compose_dir = path.parent().unwrap_or_else(|| Path::new("."));

    #[derive(Default)]
    struct Svc {
        name: String,
        image: Option<String>,
        container_name: Option<String>,
        network_mode: Option<String>,
        ports: Vec<(Option<u16>, Option<u16>)>,
        volumes: Vec<MountMapping>,
        url_base: Option<String>,
    }

    let mut services: Vec<Svc> = Vec::new();
    let mut in_services = false;
    let mut services_indent: usize = 0;
    let mut current: Option<Svc> = None;
    let mut current_indent: usize = 0;
    let mut sub_section: Option<&'static str> = None;

    for raw_line in raw.lines() {
        let no_comment = strip_yaml_comment(raw_line);
        if no_comment.trim().is_empty() {
            continue;
        }
        let indent = no_comment.chars().take_while(|c| *c == ' ').count();
        let trimmed = no_comment.trim();

        if !in_services {
            if trimmed == "services:" {
                in_services = true;
                services_indent = indent;
            }
            continue;
        }

        // Top-level key ended services block
        if indent <= services_indent && trimmed.ends_with(':') {
            if let Some(svc) = current.take() {
                services.push(svc);
            }
            in_services = false;
            continue;
        }

        // New service entry under services:
        if indent > services_indent && trimmed.ends_with(':') && !trimmed.starts_with('-') {
            let is_known_sub = matches!(
                trimmed,
                "ports:" | "volumes:" | "environment:" | "labels:" | "networks:" | "depends_on:"
            );
            if current.is_none() || (indent <= current_indent && !is_known_sub) {
                if let Some(svc) = current.take() {
                    services.push(svc);
                }
                current_indent = indent;
                sub_section = None;
                current = Some(Svc {
                    name: trimmed.trim_end_matches(':').trim().to_string(),
                    ..Default::default()
                });
                continue;
            }
        }

        let Some(ref mut svc) = current else {
            continue;
        };

        if let Some(rest) = trimmed.strip_prefix("- ") {
            let item = substitute_env(rest.trim().trim_matches('"').trim_matches('\''), &env_map);
            match sub_section {
                Some("ports") => {
                    if let Some(p) = parse_compose_port(&item) {
                        svc.ports.push(p);
                    }
                }
                Some("volumes") => {
                    if let Some(m) = parse_compose_volume(&item, compose_dir) {
                        svc.volumes.push(m);
                    }
                }
                Some("environment") => {
                    if let Some((k, v)) = item.split_once('=') {
                        if matches!(
                            k.trim().to_ascii_uppercase().as_str(),
                            "URL_BASE" | "BASE_URL"
                        ) && !v.trim().is_empty()
                        {
                            svc.url_base = Some(format!("/{}", v.trim().trim_matches('/')));
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        if trimmed == "ports:" {
            sub_section = Some("ports");
            continue;
        }
        if trimmed == "volumes:" {
            sub_section = Some("volumes");
            continue;
        }
        if trimmed == "environment:" {
            sub_section = Some("environment");
            continue;
        }
        if trimmed.ends_with(':') {
            sub_section = None;
            continue;
        }

        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = substitute_env(v.trim().trim_matches('"').trim_matches('\''), &env_map);
            if sub_section == Some("environment") {
                if matches!(key.to_ascii_uppercase().as_str(), "URL_BASE" | "BASE_URL")
                    && !val.is_empty()
                {
                    svc.url_base = Some(format!("/{}", val.trim_matches('/')));
                }
                continue;
            }
            sub_section = None;
            match key {
                "image" => svc.image = Some(val),
                "container_name" => svc.container_name = Some(val),
                "network_mode" => svc.network_mode = Some(val),
                _ => {}
            }
        }
    }
    if let Some(svc) = current.take() {
        services.push(svc);
    }

    let mut out = Vec::new();
    for svc in services {
        if let Some(source) = crate::client_inventory::deployment(
            svc.image.as_deref().unwrap_or_default(),
            format!("{}\0{}", path.display(), svc.name).as_bytes(),
            ClientEvidence::ComposeService,
        ) {
            preserved.push(source);
            continue;
        }
        let kind = svc
            .image
            .as_deref()
            .and_then(infer_app_kind)
            .or_else(|| infer_app_kind(&svc.name))
            .or_else(|| svc.container_name.as_deref().and_then(infer_app_kind));
        let Some(kind) = kind else {
            continue;
        };
        let display = svc
            .container_name
            .clone()
            .unwrap_or_else(|| svc.name.clone());
        let id = slug_for(kind, &display);
        let mut app = new_app_skeleton(id, kind, display, DiscoverySource::DockerCompose);
        app.compose_file = Some(path.to_path_buf());
        app.compose_service = Some(svc.name.clone());
        app.container_image = svc.image;
        app.container_name = svc.container_name.clone();
        app.url_base = svc.url_base;

        let is_host_net = svc
            .network_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("host"));
        if let Some(ref nm) = svc.network_mode {
            app.metadata
                .insert("docker_network_mode".into(), Value::String(nm.clone()));
        }
        // The web port need not be listed first: torrent clients publish their peer port too.
        let (host_port, container_port) = svc
            .ports
            .iter()
            .find(|(_, container)| *container == Some(kind.default_port()))
            .or_else(|| svc.ports.first())
            .copied()
            .unwrap_or((None, None));
        let priv_port = container_port.or_else(|| {
            let dp = kind.default_port();
            (dp > 0).then_some(dp)
        });
        let eff_host_port = host_port.or(if is_host_net { priv_port } else { None });
        app.port = eff_host_port.or(container_port);

        let mut candidate_urls = Vec::new();
        if in_container {
            if !is_host_net {
                if let Some(pp) = priv_port {
                    append_unique_url(&mut candidate_urls, format!("http://{}:{pp}", svc.name));
                    if let Some(ref cname) = app.container_name {
                        append_unique_url(&mut candidate_urls, format!("http://{cname}:{pp}"));
                    }
                }
            }
            if let Some(hp) = eff_host_port {
                append_unique_url(
                    &mut candidate_urls,
                    format!("http://host.docker.internal:{hp}"),
                );
                if let Some(gw) = default_gw {
                    append_unique_url(&mut candidate_urls, format!("http://{gw}:{hp}"));
                }
                append_unique_url(&mut candidate_urls, format!("http://127.0.0.1:{hp}"));
            }
        } else {
            if let Some(hp) = eff_host_port {
                append_unique_url(&mut candidate_urls, format!("http://127.0.0.1:{hp}"));
            }
            if let Some(pp) = priv_port {
                append_unique_url(&mut candidate_urls, format!("http://{}:{pp}", svc.name));
                if let Some(ref cname) = app.container_name {
                    append_unique_url(&mut candidate_urls, format!("http://{cname}:{pp}"));
                }
            }
        }
        app.url = candidate_urls.first().cloned();
        app.candidate_urls = candidate_urls;

        let mut best_cfg: Option<(u8, PathBuf)> = None;
        for m in &svc.volumes {
            let dst_low = m.container_path.to_string_lossy().to_ascii_lowercase();
            if let Some(prio) = mount_config_priority(&dst_low) {
                if best_cfg.as_ref().is_none_or(|(cur, _)| prio < *cur) {
                    best_cfg = Some((prio, m.host_path.clone()));
                }
            }
        }
        if app.config_dir.is_none() {
            app.config_dir = best_cfg.map(|(_, p)| p);
        }
        app.mounts = svc.volumes;
        out.push(app);
    }
    Ok(out)
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut after_space = true;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            // Without a space before it, `#` belongs to the value.
            '#' if after_space && !in_single && !in_double => return &line[..idx],
            _ => {}
        }
        after_space = ch.is_whitespace();
    }
    line
}

fn parse_compose_port(spec: &str) -> Option<(Option<u16>, Option<u16>)> {
    let clean = spec.split('/').next().unwrap_or(spec).trim();
    let parts: Vec<&str> = clean.split(':').collect();
    match parts.len() {
        1 => {
            let p = parts[0].parse::<u16>().ok()?;
            Some((Some(p), Some(p)))
        }
        2 => {
            let hp = parts[0].parse::<u16>().ok();
            let cp = parts[1].parse::<u16>().ok();
            (hp.is_some() || cp.is_some()).then_some((hp, cp))
        }
        3 => {
            let hp = parts[1].parse::<u16>().ok();
            let cp = parts[2].parse::<u16>().ok();
            (hp.is_some() || cp.is_some()).then_some((hp, cp))
        }
        _ => None,
    }
}

fn parse_compose_volume(spec: &str, compose_dir: &Path) -> Option<MountMapping> {
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    let host_raw = parts[0].trim();
    let container_raw = parts[1].trim();
    if host_raw.is_empty() || container_raw.is_empty() {
        return None;
    }
    // Skip named docker volumes unless relative or absolute host path
    if !host_raw.starts_with('/') && !host_raw.starts_with('.') {
        return None;
    }
    let host_path = if host_raw.starts_with('.') {
        compose_dir.join(host_raw)
    } else {
        PathBuf::from(host_raw)
    };
    let read_only = parts
        .get(2)
        .is_some_and(|mode| mode.split(',').any(|f| f.trim() == "ro"));
    Some(MountMapping {
        host_path,
        container_path: PathBuf::from(container_raw),
        read_only,
    })
}

pub fn parse_unraid_template(path: &Path) -> Option<DiscoveredApp> {
    parse_unraid_with_inventory(path, &mut Vec::new())
}

fn parse_unraid_with_inventory(
    path: &Path,
    preserved: &mut Vec<PreservedDownloadClient>,
) -> Option<DiscoveredApp> {
    let raw =
        crate::harvesters::read_file_bounded_no_symlink(path, MAX_DISCOVERY_CONFIG_BYTES).ok()?;
    let name = crate::harvesters::extract_xml_tag(&raw, "Name").unwrap_or_default();
    let repo = crate::harvesters::extract_xml_tag(&raw, "Repository").unwrap_or_default();
    if let Some(source) = crate::client_inventory::deployment(
        &repo,
        path.as_os_str().as_encoded_bytes(),
        ClientEvidence::UnraidTemplate,
    ) {
        preserved.push(source);
        return None;
    }
    let kind = infer_app_kind(&repo).or_else(|| infer_app_kind(&name))?;

    let display = if name.trim().is_empty() {
        kind.display_name().to_string()
    } else {
        name.trim().to_string()
    };
    let mut app = new_app_skeleton(
        slug_for(kind, &display),
        kind,
        display,
        DiscoverySource::UnraidTemplate,
    );
    app.unraid_template = Some(path.to_path_buf());
    app.container_image = if repo.trim().is_empty() {
        None
    } else {
        Some(repo.trim().to_string())
    };

    // Parse <Config ... Type="Path|Port" Target="..." Default="...">value</Config>
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(&raw);
    // The open <Config> and its text so far.
    let mut active: Option<(UnraidConfig, String)> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Empty(e)) if e.name().as_ref() == b"Config" => {
                UnraidConfig::from_tag(&e).apply(&mut app, "");
            }
            Ok(Event::Start(e)) if e.name().as_ref() == b"Config" => {
                active = Some((UnraidConfig::from_tag(&e), String::new()));
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"Config" => {
                if let Some((config, text)) = active.take() {
                    config.apply(&mut app, &text);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            Ok(event) => {
                if let Some((_, text)) = &mut active {
                    text.push_str(&crate::harvesters::xml_text(&event).unwrap_or_default());
                }
            }
        }
    }

    Some(app)
}

/// One `<Config>` of an Unraid template.
#[derive(Default)]
struct UnraidConfig {
    kind: String,
    target: String,
    mode: String,
    default: String,
}

impl UnraidConfig {
    fn from_tag(tag: &quick_xml::events::BytesStart<'_>) -> Self {
        let mut config = Self::default();
        for attr in tag.attributes().flatten() {
            let value = crate::harvesters::xml_attr(&attr);
            match attr.key.as_ref() {
                b"Type" => config.kind = value,
                b"Target" => config.target = value,
                b"Mode" => config.mode = value,
                b"Default" => config.default = value,
                _ => {}
            }
        }
        config
    }

    /// Take over the port or path. The default counts when the template sets no value.
    fn apply(&self, app: &mut DiscoveredApp, value: &str) {
        let value = match value.trim() {
            "" => self.default.trim(),
            set => set,
        };
        if value.is_empty() {
            return;
        }
        if self.kind.eq_ignore_ascii_case("Port") && app.port.is_none() {
            if let Ok(p) = value.parse::<u16>() {
                app.port = Some(p);
                app.url = Some(format!("http://127.0.0.1:{p}"));
            }
        } else if self.kind.eq_ignore_ascii_case("Path") && !self.target.is_empty() {
            let host_path = PathBuf::from(value);
            if app.config_dir.is_none() && self.target.eq_ignore_ascii_case("/config") {
                app.config_dir = Some(host_path.clone());
            }
            app.mounts.push(MountMapping {
                host_path,
                container_path: PathBuf::from(&self.target),
                read_only: self.mode.eq_ignore_ascii_case("ro"),
            });
        }
    }
}

// ---- Native Filesystem Config Discovery ----

fn derive_fs_instance_hint(
    cfg_dir: &Path,
    config_file: &Path,
    kind: UpstreamAppKind,
) -> (String, String, Option<u16>) {
    let mut xml_name: Option<String> = None;
    let mut xml_port: Option<u16> = None;
    if config_file.file_name().is_some_and(|n| n == "config.xml") {
        if let Ok(raw) =
            crate::harvesters::read_file_bounded_no_symlink(config_file, MAX_DISCOVERY_CONFIG_BYTES)
        {
            xml_name = crate::harvesters::extract_xml_tag(&raw, "InstanceName")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            xml_port = crate::harvesters::extract_xml_tag(&raw, "Port")
                .and_then(|s| s.trim().parse::<u16>().ok());
        }
    }

    let dir_name = cfg_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !matches!(
                    s.to_ascii_lowercase().as_str(),
                    "config" | "data" | "db" | "app" | "appdata"
                )
        })
        .or_else(|| {
            cfg_dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(ToOwned::to_owned);

    let slug_hint = dir_name
        .clone()
        .or_else(|| xml_name.clone())
        .unwrap_or_else(|| kind.as_str().to_string());
    let id = slug_for(kind, &slug_hint);
    let display_name = xml_name.unwrap_or_else(|| {
        if id == kind.as_str() {
            kind.display_name().to_string()
        } else {
            dir_name.unwrap_or_else(|| kind.display_name().to_string())
        }
    });
    (id, display_name, xml_port)
}

pub(crate) fn discover_local_filesystem(
    roots: &[PathBuf],
) -> (Vec<DiscoveredApp>, Vec<PreservedDownloadClient>) {
    let mut found = Vec::new();
    let mut seen_dirs = BTreeSet::new();
    let mut preserved = BTreeMap::new();

    let mut visited = 0usize;
    'fs_roots: for root in roots {
        for entry in WalkDir::new(root)
            .max_depth(5)
            .follow_links(false)
            .into_iter()
            .filter_entry(should_traverse_discovery_entry)
            .filter_map(|e| e.ok())
        {
            visited += 1;
            if visited > MAX_DISCOVERY_WALK_ENTRIES {
                break 'fs_roots;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if let Some(source) = crate::client_inventory::local_config(path) {
                preserved.insert(path.to_path_buf(), source);
                continue;
            }
            let fname = entry.file_name().to_string_lossy();
            let Some(dir) = path.parent() else {
                continue;
            };
            let dir_hint = dir.to_string_lossy();

            let matched = match fname.as_ref() {
                "config.xml" => detect_servarr_dir(path, dir),
                "ServerConfig.json" => Some((UpstreamAppKind::Jackett, dir.to_path_buf())),
                "config.yaml"
                    if dir.join("db").join("bazarr.db").exists()
                        || dir_hint.to_ascii_lowercase().contains("bazarr") =>
                {
                    let cfg_dir = if dir.file_name().is_some_and(|n| n == "config") {
                        dir.parent().unwrap_or(dir).to_path_buf()
                    } else {
                        dir.to_path_buf()
                    };
                    Some((UpstreamAppKind::Bazarr, cfg_dir))
                }
                "qBittorrent.conf" => {
                    let cfg_dir = if dir.file_name().is_some_and(|n| n == "qBittorrent") {
                        dir.parent().unwrap_or(dir).to_path_buf()
                    } else {
                        dir.to_path_buf()
                    };
                    Some((UpstreamAppKind::Qbittorrent, cfg_dir))
                }
                "settings.json" => detect_settings_json_app(path, dir),
                "sabnzbd.ini" => Some((UpstreamAppKind::Sabnzbd, dir.to_path_buf())),
                "nzbget.conf" => Some((UpstreamAppKind::Nzbget, dir.to_path_buf())),
                "Preferences.xml" => Some((UpstreamAppKind::Plex, dir.to_path_buf())),
                "network.xml" if dir_hint.to_ascii_lowercase().contains("jellyfin") => {
                    let root_dir = if dir.file_name().is_some_and(|n| n == "config") {
                        dir.parent().unwrap_or(dir).to_path_buf()
                    } else {
                        dir.to_path_buf()
                    };
                    Some((UpstreamAppKind::Jellyfin, root_dir))
                }
                "autobrr.db" => Some((UpstreamAppKind::Autobrr, dir.to_path_buf())),
                "config.toml"
                    if dir.join("autobrr.db").exists()
                        || dir_hint.to_ascii_lowercase().contains("autobrr") =>
                {
                    Some((UpstreamAppKind::Autobrr, dir.to_path_buf()))
                }
                "config.js" if dir_hint.to_ascii_lowercase().contains("cross") => {
                    Some((UpstreamAppKind::CrossSeed, dir.to_path_buf()))
                }
                "recyclarr.yml" => Some((UpstreamAppKind::Recyclarr, dir.to_path_buf())),
                "Kapowarr.db" => Some((UpstreamAppKind::Kapowarr, dir.to_path_buf())),
                "maintainerr.sqlite" => Some((UpstreamAppKind::Maintainerr, dir.to_path_buf())),
                "config.ini"
                    if dir.join("tautulli.db").exists()
                        || dir_hint.to_ascii_lowercase().contains("tautulli") =>
                {
                    Some((UpstreamAppKind::Tautulli, dir.to_path_buf()))
                }
                _ => None,
            };

            if let Some((kind, cfg_dir)) = matched {
                if seen_dirs.insert((kind, cfg_dir.clone())) {
                    let (id, display_name, xml_port) =
                        derive_fs_instance_hint(&cfg_dir, path, kind);
                    let mut app =
                        new_app_skeleton(id, kind, display_name, DiscoverySource::LocalFilesystem);
                    app.port = xml_port;
                    if let Some(p) = xml_port {
                        let u = format!("http://127.0.0.1:{p}");
                        app.url = Some(u.clone());
                        append_unique_url(&mut app.candidate_urls, u);
                    }
                    app.config_dir = Some(cfg_dir);
                    app.config_file = Some(path.to_path_buf());
                    found.push(app);
                }
            }
        }
    }
    (found, preserved.into_values().collect())
}

fn detect_servarr_dir(config_xml: &Path, dir: &Path) -> Option<(UpstreamAppKind, PathBuf)> {
    let dir_low = dir.to_string_lossy().to_ascii_lowercase();
    let candidates = [
        ("sonarr.db", UpstreamAppKind::Sonarr),
        ("radarr.db", UpstreamAppKind::Radarr),
        ("prowlarr.db", UpstreamAppKind::Prowlarr),
        ("lidarr.db", UpstreamAppKind::Lidarr),
        ("readarr.db", UpstreamAppKind::Readarr),
        ("chaptarr.db", UpstreamAppKind::Chaptarr),
        ("whisparr.db", UpstreamAppKind::Whisparr),
    ];
    for (db_name, kind) in candidates {
        if dir.join(db_name).exists() {
            return Some((kind, dir.to_path_buf()));
        }
    }
    if let Ok(raw) =
        crate::harvesters::read_file_bounded_no_symlink(config_xml, MAX_DISCOVERY_CONFIG_BYTES)
    {
        if let Some(inst) = crate::harvesters::extract_xml_tag(&raw, "InstanceName") {
            if let Some(kind) = infer_app_kind(&inst) {
                return Some((kind, dir.to_path_buf()));
            }
        }
        if let Some(port_s) = crate::harvesters::extract_xml_tag(&raw, "Port") {
            if let Ok(port) = port_s.trim().parse::<u16>() {
                for kind in [
                    UpstreamAppKind::Sonarr,
                    UpstreamAppKind::Radarr,
                    UpstreamAppKind::Prowlarr,
                    UpstreamAppKind::Lidarr,
                    UpstreamAppKind::Readarr,
                    UpstreamAppKind::Chaptarr,
                    UpstreamAppKind::Whisparr,
                ] {
                    if kind.default_port() == port {
                        return Some((kind, dir.to_path_buf()));
                    }
                }
            }
        }
    }
    infer_app_kind(&dir_low).map(|k| (k, dir.to_path_buf()))
}

fn detect_settings_json_app(path: &Path, dir: &Path) -> Option<(UpstreamAppKind, PathBuf)> {
    let dir_low = dir.to_string_lossy().to_ascii_lowercase();
    if let Ok(raw) =
        crate::harvesters::read_file_bounded_no_symlink(path, MAX_DISCOVERY_CONFIG_BYTES)
    {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if v.get("rpc-port").is_some() || v.get("download-dir").is_some() {
                return Some((UpstreamAppKind::Transmission, dir.to_path_buf()));
            }
            if v.get("sonarr").is_some() && v.get("radarr").is_some() {
                let kind = if dir_low.contains("jellyseerr") {
                    UpstreamAppKind::Jellyseerr
                } else if dir_low.contains("overseerr") {
                    UpstreamAppKind::Overseerr
                } else {
                    UpstreamAppKind::Seerr
                };
                return Some((kind, dir.to_path_buf()));
            }
        }
    }
    None
}

// ---- Merge & Live HTTP Probe ----

fn normalize_dir_for_eq(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        if !matches!(comp, std::path::Component::CurDir) {
            out.push(comp);
        }
    }
    out
}

fn find_merge_target(merged: &[DiscoveredApp], app: &DiscoveredApp) -> Option<usize> {
    let app_dir = app.config_dir.as_deref().map(normalize_dir_for_eq);
    // 1. Match by container_id
    if let Some(ref cid) = app.container_id {
        if let Some(idx) = merged
            .iter()
            .position(|e| e.kind == app.kind && e.container_id.as_deref() == Some(cid.as_str()))
        {
            return Some(idx);
        }
    }
    // 2. Match by config_dir across ALL existing instances of app.kind
    if let Some(ref dir) = app_dir {
        if let Some(idx) = merged.iter().position(|e| {
            e.kind == app.kind
                && e.config_dir.as_deref().map(normalize_dir_for_eq).as_ref() == Some(dir)
                && match (e.port, app.port) {
                    (Some(p1), Some(p2)) => p1 == p2,
                    _ => true,
                }
        }) {
            return Some(idx);
        }
    }
    // 3. Match by port across ALL existing instances of app.kind (when config_dir does not conflict)
    if let Some(port) = app.port {
        if let Some(idx) = merged.iter().position(|e| {
            if e.kind != app.kind || e.port != Some(port) {
                return false;
            }
            match (e.config_dir.as_deref().map(normalize_dir_for_eq), &app_dir) {
                (Some(a), Some(b)) => a == *b,
                _ => true,
            }
        }) {
            return Some(idx);
        }
    }
    // 4. Match by exact id when neither config_dir nor port conflicts
    merged.iter().position(|e| {
        if e.kind != app.kind || e.id != app.id {
            return false;
        }
        let dir_ok = match (e.config_dir.as_deref().map(normalize_dir_for_eq), &app_dir) {
            (Some(a), Some(b)) => a == *b,
            _ => true,
        };
        let port_ok = match (e.port, app.port) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        dir_ok && port_ok
    })
}

fn ensure_unique_app_id(merged: &[DiscoveredApp], candidate: &str, port: Option<u16>) -> String {
    if !merged.iter().any(|e| e.id == candidate) {
        return candidate.to_string();
    }
    if let Some(p) = port {
        let with_port = format!("{candidate}-{p}");
        if !merged.iter().any(|e| e.id == with_port) {
            return with_port;
        }
    }
    for n in 2usize..1000 {
        let numbered = format!("{candidate}-{n}");
        if !merged.iter().any(|e| e.id == numbered) {
            return numbered;
        }
    }
    format!("{candidate}-extra")
}

fn merge_discovered_apps(raw: Vec<DiscoveredApp>) -> Vec<DiscoveredApp> {
    let mut merged: Vec<DiscoveredApp> = Vec::new();
    for mut app in raw {
        if let Some(idx) = find_merge_target(&merged, &app) {
            let dst = &mut merged[idx];
            for src in app.sources {
                if !dst.sources.contains(&src) {
                    dst.sources.push(src);
                }
            }
            if dst.name == dst.kind.display_name() && app.name != app.kind.display_name() {
                dst.name = app.name;
            }
            if dst.url.is_none() {
                dst.url = app.url.clone();
            }
            if let Some(u) = app.url {
                append_unique_url(&mut dst.candidate_urls, u);
            }
            for cu in app.candidate_urls {
                append_unique_url(&mut dst.candidate_urls, cu);
            }
            if dst.url_base.is_none() {
                dst.url_base = app.url_base;
            }
            if dst.port.is_none() {
                dst.port = app.port;
            }
            dst.reachable = dst.reachable || app.reachable;
            if dst.container_id.is_none() {
                dst.container_id = app.container_id;
            }
            if dst.container_name.is_none() {
                dst.container_name = app.container_name;
            }
            if dst.container_image.is_none() {
                dst.container_image = app.container_image;
            }
            if dst.container_running.is_none() {
                dst.container_running = app.container_running;
            }
            if dst.compose_file.is_none() {
                dst.compose_file = app.compose_file;
            }
            if dst.compose_service.is_none() {
                dst.compose_service = app.compose_service;
            }
            if dst.unraid_template.is_none() {
                dst.unraid_template = app.unraid_template;
            }
            if dst.config_dir.is_none() {
                dst.config_dir = app.config_dir;
            }
            if dst.config_file.is_none() {
                dst.config_file = app.config_file;
            }
            if dst.db_file.is_none() {
                dst.db_file = app.db_file;
            }
            for m in app.mounts {
                if !dst.mounts.contains(&m) {
                    dst.mounts.push(m);
                }
            }
            for rf in app.root_folders {
                if !dst.root_folders.contains(&rf) {
                    dst.root_folders.push(rf);
                }
            }
            for dd in app.download_dirs {
                if !dst.download_dirs.contains(&dd) {
                    dst.download_dirs.push(dd);
                }
            }
            for note in app.notes {
                if !dst.notes.contains(&note) {
                    dst.notes.push(note);
                }
            }
            for (k, v) in app.metadata {
                dst.metadata.entry(k).or_insert(v);
            }
        } else {
            if let Some(ref u) = app.url {
                append_unique_url(&mut app.candidate_urls, u.clone());
            }
            app.id = ensure_unique_app_id(&merged, &app.id, app.port);
            merged.push(app);
        }
    }
    merged
}

pub(crate) fn is_retired_probe_kind(kind: UpstreamAppKind) -> bool {
    matches!(
        kind,
        UpstreamAppKind::Sabnzbd
            | UpstreamAppKind::Nzbget
            | UpstreamAppKind::Sonarr
            | UpstreamAppKind::Radarr
    )
}

fn default_port_probe_targets(apps: &[DiscoveredApp]) -> Vec<(UpstreamAppKind, u16)> {
    let mut probed_ports: BTreeSet<u16> = apps.iter().filter_map(|a| a.port).collect();
    let mut targets: Vec<(UpstreamAppKind, u16)> = Vec::new();
    for kind in UpstreamAppKind::ALL {
        if is_retired_probe_kind(*kind) {
            continue;
        }
        let port = kind.default_port();
        if port == 0 || probed_ports.contains(&port) {
            continue;
        }
        // Only probe distinct default ports once; Overseerr/Jellyseerr/Seerr share 5055.
        probed_ports.insert(port);
        targets.push((*kind, port));
    }
    targets
}

async fn probe_existing_apps(apps: &mut [DiscoveredApp]) {
    let client = HttpClientPool::shared().no_redirect_lan_safe().clone();
    let in_container = is_running_in_container();
    let default_gw = if in_container {
        detect_container_default_gateway()
    } else {
        None
    };

    let mut tasks: JoinSet<(usize, Vec<String>, Option<String>)> = JoinSet::new();
    let mut results: Vec<(usize, Vec<String>, Option<String>)> = Vec::new();
    let spawn_one = |set: &mut JoinSet<(usize, Vec<String>, Option<String>)>,
                     idx: usize,
                     app: &DiscoveredApp| {
        let mut bases: Vec<String> = Vec::new();
        if let Some(ref u) = app.url {
            append_unique_url(&mut bases, u.clone());
        }
        for cu in &app.candidate_urls {
            append_unique_url(&mut bases, cu.clone());
        }
        if in_container {
            if let Some(port) = app.port {
                if let Some(ref svc) = app.compose_service {
                    append_unique_url(&mut bases, format!("http://{svc}:{port}"));
                }
                if let Some(ref cname) = app.container_name {
                    append_unique_url(&mut bases, format!("http://{cname}:{port}"));
                }
                append_unique_url(&mut bases, format!("http://host.docker.internal:{port}"));
                if let Some(ref gw) = default_gw {
                    append_unique_url(&mut bases, format!("http://{gw}:{port}"));
                }
                append_unique_url(&mut bases, format!("http://127.0.0.1:{port}"));
            }
        }
        let client = client.clone();
        let url_base = app.url_base.clone();
        let ping_path = app.kind.ping_path();
        set.spawn(async move {
            let mut matched = None;
            for base in &bases {
                let effective = crate::eligibility::join_url_base(base, url_base.as_deref());
                let probe_url = format!("{effective}{ping_path}");
                if validate_probe_url(&probe_url).is_err() {
                    continue;
                }
                if let Ok(resp) = client
                    .get(&probe_url)
                    .timeout(Duration::from_millis(1200))
                    .send()
                    .await
                {
                    let code = resp.status().as_u16();
                    if (200..300).contains(&code) || code == 401 || code == 403 {
                        matched = Some(base.clone());
                        break;
                    }
                }
            }
            (idx, bases, matched)
        });
    };

    for (idx, app) in apps.iter().enumerate() {
        if is_retired_probe_kind(app.kind) {
            continue;
        }
        if tasks.len() >= MAX_PARALLEL_PROBES {
            if let Some(Ok(done)) = tasks.join_next().await {
                results.push(done);
            }
        }
        spawn_one(&mut tasks, idx, app);
    }

    while let Some(res) = tasks.join_next().await {
        if let Ok(done) = res {
            results.push(done);
        }
    }
    for (done_idx, bases, matched) in results {
        if let Some(base) = matched {
            apps[done_idx].reachable = true;
            apps[done_idx].url = Some(base);
        }
        apps[done_idx].candidate_urls = bases;
    }
}

async fn probe_apps_and_localhost(apps: &mut Vec<DiscoveredApp>) {
    let client = HttpClientPool::shared().no_redirect_lan_safe();
    probe_existing_apps(apps).await;

    let mut probe_hosts: Vec<String> = vec!["127.0.0.1".to_string()];
    if is_running_in_container() {
        probe_hosts.push("host.docker.internal".to_string());
        if let Some(gw) = detect_container_default_gateway() {
            if !probe_hosts.contains(&gw) {
                probe_hosts.push(gw);
            }
        }
    }

    let targets = default_port_probe_targets(apps);

    let mut set = JoinSet::new();
    for (kind, port) in targets {
        let hosts = probe_hosts.clone();
        set.spawn(async move {
            for host in hosts {
                let base = format!("http://{host}:{port}");
                let url = format!("{base}{}", kind.ping_path());
                if validate_probe_url(&url).is_err() {
                    continue;
                }
                if let Ok(resp) = client
                    .get(&url)
                    .timeout(Duration::from_millis(900))
                    .send()
                    .await
                {
                    let status = resp.status();
                    if status.is_success() {
                        // Guard against self-discovering Monarr (which defaults to Readarr's :8787).
                        let is_monarr = resp
                            .headers()
                            .keys()
                            .any(|k| k.as_str().to_ascii_lowercase().starts_with("x-monarr"));
                        if !is_monarr {
                            let body_ok = if kind == UpstreamAppKind::Readarr {
                                read_bounded_json::<Value>(resp, 64 * 1024)
                                    .await
                                    .ok()
                                    .and_then(|v| {
                                        v.get("status")
                                            .and_then(Value::as_str)
                                            .map(|s| s.eq_ignore_ascii_case("ok"))
                                    })
                                    .unwrap_or(false)
                            } else {
                                true
                            };
                            if body_ok {
                                return Some((kind, port, base));
                            }
                        }
                    }
                }
            }
            None
        });
    }

    while let Some(res) = set.join_next().await {
        if let Ok(Some((kind, port, base))) = res {
            let unique_id = ensure_unique_app_id(apps, kind.as_str(), Some(port));
            let mut app = new_app_skeleton(
                unique_id,
                kind,
                kind.display_name().to_string(),
                DiscoverySource::LocalPortProbe,
            );
            app.port = Some(port);
            app.url = Some(base.clone());
            append_unique_url(&mut app.candidate_urls, base);
            app.reachable = true;
            apps.push(app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserved_clients_image_precedes_misleading_deployment_names() {
        let root = tempfile::tempdir().unwrap();
        let compose = root.path().join("compose.yml");
        std::fs::write(
            &compose,
            r#"services:
  qbittorrent:
    image: lscr.io/linuxserver/deluge:latest
    environment:
      - PASSWORD=sensitive
  deluge:
    image: lscr.io/linuxserver/transmission:latest
"#,
        )
        .unwrap();
        let unraid = root.path().join("my-transmission.xml");
        std::fs::write(&unraid, "<Container><Name>Transmission</Name><Repository>local/aria2-pro:1</Repository><Config>sensitive</Config></Container>").unwrap();
        let mut preserved = Vec::new();
        let mut warnings = Vec::new();
        let apps = discover_compose_and_unraid_with_env(
            &DiscoverRequest::default(),
            &[root.path().to_owned()],
            &mut warnings,
            false,
            None,
            &mut preserved,
        );
        assert!(warnings.is_empty());
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].kind, UpstreamAppKind::Transmission);
        assert_eq!(parse_compose_file(&compose).unwrap().len(), 1);
        assert!(parse_unraid_template(&unraid).is_none());
        let summary =
            json!({"Id":"sensitive", "Names":["/qbittorrent"], "Image":"sha256:deadbeef"});
        let inspect =
            json!({"Config":{"Image":"local/rtorrent@sha256:deadbeef","Env":["PASS=sensitive"]}});
        assert!(parse_docker_container_with_env(
            &summary,
            Some(&inspect),
            false,
            None,
            &mut preserved
        )
        .is_none());
        assert_eq!(preserved.len(), 3);
        assert!(preserved
            .iter()
            .any(|s| s.evidence == ClientEvidence::ComposeService));
        assert!(preserved
            .iter()
            .any(|s| s.evidence == ClientEvidence::UnraidTemplate));
        assert!(preserved
            .iter()
            .any(|s| s.evidence == ClientEvidence::DockerImage));
        assert!(!serde_json::to_string(&preserved)
            .unwrap()
            .contains("sensitive"));
    }

    #[test]
    fn compose_variables_ports_and_comments_are_read_as_compose_does() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".env"), "DOCKERDIR=/srv/docker\nEMPTY=\n").unwrap();
        let compose = root.path().join("compose.yml");
        std::fs::write(
            &compose,
            r#"services:
  qbittorrent:
    image: ghcr.io/hotio/qbittorrent
    ports:
      - "6881:6881"
      - "18080:8080" # web
    volumes:
      - $DOCKERDIR/qbit:/config
      - ${EMPTY:-/mnt/disk#1}:/data
      - ${EMPTY-/unused}/srv/$$cash:/cash
"#,
        )
        .unwrap();
        let app = parse_compose_file(&compose).unwrap().remove(0);
        assert_eq!(app.port, Some(18080));
        assert_eq!(app.config_dir, Some(PathBuf::from("/srv/docker/qbit")));
        let hosts: Vec<_> = app.mounts.iter().map(|m| m.host_path.clone()).collect();
        assert_eq!(
            hosts,
            ["/srv/docker/qbit", "/mnt/disk#1", "/srv/$cash"].map(PathBuf::from)
        );
    }

    #[test]
    fn container_docker_bridge_and_proc_route_parsing() {
        assert_eq!(
            parse_proc_net_route_gateway(
                "Iface\tDestination\tGateway\tFlags\neth0\t00000000\t010011AC\t0003\n"
            )
            .as_deref(),
            Some("172.17.0.1")
        );

        let summary = json!({
            "Id": "deadbeef123456",
            "Names": ["/sonarr-bridge"],
            "Image": "lscr.io/linuxserver/sonarr:latest",
            "State": "running",
            "Ports": [{"PrivatePort": 8989}]
        });
        let inspect = json!({
            "Id": "deadbeef123456",
            "Name": "/sonarr-bridge",
            "Config": {
                "Image": "lscr.io/linuxserver/sonarr:latest",
                "Labels": { "com.docker.compose.service": "sonarr-4k" }
            },
            "HostConfig": { "NetworkMode": "media_net" },
            "NetworkSettings": {
                "Networks": {
                    "media_net": {
                        "IPAddress": "172.22.0.5",
                        "Gateway": "172.22.0.1",
                        "Aliases": ["sonarr-4k"]
                    }
                }
            },
            "State": { "Running": true },
            "Mounts": []
        });

        let app_in_container = parse_docker_container_with_env(
            &summary,
            Some(&inspect),
            true,
            Some("172.17.0.1"),
            &mut Vec::new(),
        )
        .expect("bridge-only container without PublicPort discovered");
        assert_eq!(
            app_in_container.url.as_deref(),
            Some("http://sonarr-4k:8989")
        );
        assert!(app_in_container
            .candidate_urls
            .contains(&"http://172.22.0.5:8989".to_string()));
        assert!(app_in_container
            .candidate_urls
            .contains(&"http://sonarr-bridge:8989".to_string()));
    }

    #[tokio::test]
    async fn discover_ssrf_matrix_allows_lan_blocks_metadata_port_zero_and_redirects() {
        for allowed in [
            "http://127.0.0.1:8989/ping",
            "http://10.0.0.12:7878/ping",
            "http://192.168.1.50:9696/ping",
            "http://[fc00::1]:8989/ping",
            "http://sonarr:8989/ping",
            "http://host.docker.internal:8989/ping",
        ] {
            assert!(
                validate_probe_url(allowed).is_ok(),
                "expected LAN/local transition probe URL to be allowed: {allowed}"
            );
        }

        for blocked in [
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.100.200/latest/meta-data",
            "http://0.0.0.0:2375/containers/json",
            "http://255.255.255.255/containers/json",
            "http://[::]/containers/json",
            "http://[fe80::1]/containers/json",
            "http://[fd00:ec2::254]/latest/meta-data",
            "http://[::ffff:169.254.169.254]/latest/meta-data",
            "http://[::ffff:0:169.254.169.254]/latest/meta-data",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data",
            "http://[2002:a9fe:a9fe::1]/latest/meta-data",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.goog/",
            "http://metadata/",
            "http://127.0.0.1:0/containers/json",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_probe_url(blocked).is_err(),
                "expected transition probe SSRF guard to block {blocked}"
            );
        }

        // Verify discover_docker_http does not follow HTTP 302 redirects (no_redirect_lan_safe).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let trap_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let trap_hits_srv = std::sync::Arc::clone(&trap_hits);
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits = std::sync::Arc::clone(&trap_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /containers/json") {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/trap/containers/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
                            .await;
                    }
                });
            }
        });

        let (ok, err, apps) =
            discover_docker_http(&format!("http://{addr}"), &mut Vec::new()).await;
        assert!(!ok);
        assert!(err.is_some());
        assert!(apps.is_empty());
        assert_eq!(trap_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        srv.abort();
    }

    async fn spawn_loopback_recorder() -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = std::sync::Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits = std::sync::Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        (addr, hits, handle)
    }

    #[tokio::test]
    async fn retired_discovery_skips_live_probes_for_retired_services_and_probes_qbit() {
        let (sab_addr, sab_hits, sab_srv) = spawn_loopback_recorder().await;
        let (nzb_addr, nzb_hits, nzb_srv) = spawn_loopback_recorder().await;
        let (sonarr_addr, sonarr_hits, sonarr_srv) = spawn_loopback_recorder().await;
        let (radarr_addr, radarr_hits, radarr_srv) = spawn_loopback_recorder().await;
        let (qbit_addr, qbit_hits, qbit_srv) = spawn_loopback_recorder().await;

        let req = DiscoverRequest {
            probe_localhost: false,
            use_default_paths: false,
            remote_apps: vec![
                ManualRemoteApp {
                    kind: UpstreamAppKind::Sabnzbd,
                    url: format!("http://{sab_addr}"),
                    name: None,
                    config_dir: None,
                },
                ManualRemoteApp {
                    kind: UpstreamAppKind::Nzbget,
                    url: format!("http://{nzb_addr}"),
                    name: None,
                    config_dir: None,
                },
                ManualRemoteApp {
                    kind: UpstreamAppKind::Sonarr,
                    url: format!("http://{sonarr_addr}"),
                    name: None,
                    config_dir: None,
                },
                ManualRemoteApp {
                    kind: UpstreamAppKind::Radarr,
                    url: format!("http://{radarr_addr}"),
                    name: None,
                    config_dir: None,
                },
                ManualRemoteApp {
                    kind: UpstreamAppKind::Qbittorrent,
                    url: format!("http://{qbit_addr}"),
                    name: None,
                    config_dir: None,
                },
            ],
            ..Default::default()
        };

        let stack = discover_raw_stack(&req).await;

        for kind in [
            UpstreamAppKind::Sabnzbd,
            UpstreamAppKind::Nzbget,
            UpstreamAppKind::Sonarr,
            UpstreamAppKind::Radarr,
        ] {
            let app = stack
                .apps
                .iter()
                .find(|a| a.kind == kind)
                .expect("retired app offline inventory must be preserved");
            assert!(
                !app.reachable,
                "retired app {kind:?} must not be marked reachable"
            );
        }

        assert_eq!(sab_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(nzb_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(sonarr_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(radarr_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        let qbit = stack
            .apps
            .iter()
            .find(|a| a.kind == UpstreamAppKind::Qbittorrent)
            .expect("qBittorrent must be discovered");
        assert!(qbit.reachable, "explicitly configured qBit must be probed");
        assert_eq!(
            qbit.url.as_deref(),
            Some(format!("http://{qbit_addr}").as_str())
        );
        assert!(qbit_hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);

        // Also verify direct probe_existing_apps with candidate_urls populated.
        let mut direct_apps = vec![
            {
                let mut a = new_app_skeleton(
                    "sabnzbd".into(),
                    UpstreamAppKind::Sabnzbd,
                    "SABnzbd".into(),
                    DiscoverySource::DockerCompose,
                );
                a.port = Some(sab_addr.port());
                a.url = Some(format!("http://{sab_addr}"));
                a.candidate_urls = vec![format!("http://{sab_addr}")];
                a
            },
            {
                let mut a = new_app_skeleton(
                    "nzbget".into(),
                    UpstreamAppKind::Nzbget,
                    "NZBGet".into(),
                    DiscoverySource::DockerCompose,
                );
                a.port = Some(nzb_addr.port());
                a.url = Some(format!("http://{nzb_addr}"));
                a.candidate_urls = vec![format!("http://{nzb_addr}")];
                a
            },
            {
                let mut a = new_app_skeleton(
                    "sonarr".into(),
                    UpstreamAppKind::Sonarr,
                    "Sonarr".into(),
                    DiscoverySource::DockerCompose,
                );
                a.port = Some(sonarr_addr.port());
                a.url = Some(format!("http://{sonarr_addr}"));
                a.candidate_urls = vec![format!("http://{sonarr_addr}")];
                a
            },
            {
                let mut a = new_app_skeleton(
                    "radarr".into(),
                    UpstreamAppKind::Radarr,
                    "Radarr".into(),
                    DiscoverySource::DockerCompose,
                );
                a.port = Some(radarr_addr.port());
                a.url = Some(format!("http://{radarr_addr}"));
                a.candidate_urls = vec![format!("http://{radarr_addr}")];
                a
            },
        ];
        probe_existing_apps(&mut direct_apps).await;
        assert!(direct_apps.iter().all(|a| !a.reachable));
        assert_eq!(sab_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(nzb_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(sonarr_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(radarr_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        sab_srv.abort();
        nzb_srv.abort();
        sonarr_srv.abort();
        radarr_srv.abort();
        qbit_srv.abort();
    }

    #[test]
    fn retired_discovery_default_port_targets_exclude_retired_services() {
        let targets = default_port_probe_targets(&[]);
        for retired in [
            UpstreamAppKind::Sabnzbd,
            UpstreamAppKind::Nzbget,
            UpstreamAppKind::Sonarr,
            UpstreamAppKind::Radarr,
        ] {
            assert!(
                !targets.iter().any(|(kind, _)| *kind == retired),
                "retired kind {retired:?} must not be in default port probe targets"
            );
            assert!(
                !targets
                    .iter()
                    .any(|(_, port)| *port == retired.default_port()),
                "retired default port {} must not be in default port probe targets",
                retired.default_port()
            );
        }

        for active in [
            UpstreamAppKind::Qbittorrent,
            UpstreamAppKind::Prowlarr,
            UpstreamAppKind::Transmission,
            UpstreamAppKind::Plex,
        ] {
            assert!(
                targets.contains(&(active, active.default_port())),
                "active kind {active:?} must remain in default port probe targets"
            );
        }

        let mut existing_qbit = new_app_skeleton(
            "qbittorrent".into(),
            UpstreamAppKind::Qbittorrent,
            "qBittorrent".into(),
            DiscoverySource::ManualRemote,
        );
        existing_qbit.port = Some(UpstreamAppKind::Qbittorrent.default_port());
        let deduped = default_port_probe_targets(&[existing_qbit]);
        assert!(!deduped
            .iter()
            .any(|(kind, _)| *kind == UpstreamAppKind::Qbittorrent));
        assert!(deduped.contains(&(
            UpstreamAppKind::Prowlarr,
            UpstreamAppKind::Prowlarr.default_port()
        )));
    }

    #[test]
    fn wave_a_discover_cid_env_mount_priority_url_base_and_unraid_default() {
        // CDS-08: strict hex CID validation
        assert!(is_valid_docker_cid("deadbeef01234567"));
        assert!(!is_valid_docker_cid(""));
        assert!(!is_valid_docker_cid("abc\r\nX-Injected: 1"));
        assert!(!is_valid_docker_cid("../containers"));

        // CDS-15: substitute_env must never leak daemon secrets like MONARR_VAULT_KEY
        std::env::set_var("MONARR_VAULT_KEY", "SUPER_SECRET_SENTINEL");
        let expanded = substitute_env("sonarr-${MONARR_VAULT_KEY:-fallback}", &HashMap::new());
        assert_eq!(expanded, "sonarr-fallback");
        assert!(!expanded.contains("SUPER_SECRET_SENTINEL"));

        // CDS-47: build_remote_app splits origin and url_base without double concatenation
        let remote = build_remote_app(&ManualRemoteApp {
            kind: UpstreamAppKind::Prowlarr,
            url: "http://prowlarr.local:9696/prowlarr".into(),
            name: None,
            config_dir: None,
        });
        assert_eq!(remote.url.as_deref(), Some("http://prowlarr.local:9696"));
        assert_eq!(remote.url_base.as_deref(), Some("/prowlarr"));
        assert_eq!(
            crate::eligibility::join_url_base(
                "http://prowlarr.local:9696/prowlarr",
                remote.url_base.as_deref()
            ),
            "http://prowlarr.local:9696/prowlarr"
        );

        // CDS-56: /config beats /data even when /data is listed first
        let summary =
            json!({"Id": "0123456789abcdef", "Names": ["/sonarr"], "Image": "linuxserver/sonarr"});
        let inspect = json!({
            "Mounts": [
                {"Source": "/mnt/media", "Destination": "/data", "RW": true},
                {"Source": "/mnt/appdata/sonarr", "Destination": "/config", "RW": true}
            ]
        });
        let app =
            parse_docker_container_with_env(&summary, Some(&inspect), false, None, &mut Vec::new())
                .expect("sonarr discovered");
        assert_eq!(app.config_dir, Some(PathBuf::from("/mnt/appdata/sonarr")));

        // CDS-94: Unraid self-closing & empty <Config Default="..."> fallback
        let tmp = tempfile::tempdir().unwrap();
        let xml_path = tmp.path().join("my-prowlarr.xml");
        std::fs::write(
            &xml_path,
            "<Container><Name>Prowlarr</Name><Repository>lscr.io/linuxserver/prowlarr</Repository>\
             <Config Type=\"Port\" Target=\"9696\" Default=\"9696\" />\
             <Config Type=\"Path\" Target=\"/config\" Default=\"/mnt/user/appdata/prowlarr\"></Config>\
             <Config Type=\"Path\" Target=\"/tv &amp; film\" Mode=\"ro\">/mnt/user/TV &amp; Bob&#39;s</Config></Container>",
        )
        .unwrap();
        let unraid = parse_unraid_template(&xml_path).expect("unraid parsed");
        assert_eq!(unraid.port, Some(9696));
        assert_eq!(
            unraid.config_dir,
            Some(PathBuf::from("/mnt/user/appdata/prowlarr"))
        );
        let media = &unraid.mounts[1..];
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].host_path, Path::new("/mnt/user/TV & Bob's"));
        assert_eq!(media[0].container_path, Path::new("/tv & film"));
        assert!(media[0].read_only);

        // P1-17: WalkDir filter skips overlay2/Caches/.Trash directories.
        for skipped_dir in ["overlay2", "Caches", ".Trash", "containerd"] {
            let sub = tmp.path().join(skipped_dir).join("sonarr");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("sonarr.db"), b"sqlite").unwrap();
            std::fs::write(sub.join("config.xml"), "<Config><Port>8989</Port></Config>").unwrap();
        }
        let valid_dir = tmp.path().join("appdata").join("radarr");
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::write(valid_dir.join("radarr.db"), b"sqlite").unwrap();
        std::fs::write(
            valid_dir.join("config.xml"),
            "<Config><Port>7878</Port></Config>",
        )
        .unwrap();
        let (apps, _) = discover_local_filesystem(&[tmp.path().to_path_buf()]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].kind, UpstreamAppKind::Radarr);
    }
}
