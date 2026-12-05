use crate::types::{
    AuthHarvestStatus, DiscoverRequest, DiscoveredApp, DiscoverySource, ManualRemoteApp,
    MountMapping, UpstreamAppKind,
};
use monarr_core::{MonarrError, Result};
use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use walkdir::WalkDir;

const MAX_DOCKER_HTTP_BYTES: usize = 8 * 1024 * 1024;
const DOCKER_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct RawDiscoveredStack {
    pub docker_available: bool,
    pub docker_error: Option<String>,
    pub apps: Vec<DiscoveredApp>,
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
    let mut warnings: Vec<String> = Vec::new();

    // 1. Docker Engine Socket / DOCKER_HOST (read-only GETs)
    let (docker_available, docker_error, docker_apps) = discover_docker(req).await;
    raw_apps.extend(docker_apps);

    // 2. Docker Compose + Unraid Templates + Local Filesystem config scan
    let search_roots = collect_search_roots(req);
    let compose_apps = discover_compose_and_unraid(req, &search_roots, &mut warnings);
    raw_apps.extend(compose_apps);

    let fs_apps = discover_local_filesystem(&search_roots);
    raw_apps.extend(fs_apps);

    // 3. Manual remote apps
    for remote in &req.remote_apps {
        raw_apps.push(build_remote_app(remote));
    }

    // 4. Localhost port probes (only for kinds not yet found or to verify live reachability)
    let mut merged = merge_discovered_apps(raw_apps);
    if req.probe_localhost {
        probe_apps_and_localhost(&mut merged).await;
    } else if !req.remote_apps.is_empty() {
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
    let trimmed = remote.url.trim().trim_end_matches('/').to_string();
    if let Ok(parsed) = url::Url::parse(&trimmed) {
        app.port = parsed.port_or_known_default();
        let path = parsed.path().trim_end_matches('/');
        if !path.is_empty() && path != "/" {
            app.url_base = Some(path.to_string());
        }
    }
    app.url = Some(trimmed);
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
    if clean.is_empty() || clean == kind.as_str() {
        kind.as_str().to_string()
    } else if clean.starts_with(kind.as_str()) {
        clean.to_string()
    } else {
        format!("{}-{clean}", kind.as_str())
    }
}

fn collect_search_roots(req: &DiscoverRequest) -> Vec<PathBuf> {
    let mut set = BTreeSet::new();
    for r in &req.search_roots {
        if r.exists() {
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

async fn discover_docker(req: &DiscoverRequest) -> (bool, Option<String>, Vec<DiscoveredApp>) {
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
            return discover_docker_http(&base).await;
        }
        if let Some(sock_path) = trimmed.strip_prefix("unix://") {
            return discover_docker_unix(Path::new(sock_path)).await;
        }
    }

    if let Some(ref sock) = req.docker_socket {
        return discover_docker_unix(sock).await;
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
            return discover_docker_unix(&sock).await;
        }
    }
    (false, None, Vec::new())
}

async fn discover_docker_http(base_url: &str) -> (bool, Option<String>, Vec<DiscoveredApp>) {
    let Ok(client) = Client::builder().timeout(DOCKER_TIMEOUT).build() else {
        return (
            false,
            Some("failed building HTTP client".into()),
            Vec::new(),
        );
    };
    let base = base_url.trim_end_matches('/');
    let Ok(resp) = client
        .get(format!("{base}/containers/json?all=1"))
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
    let Ok(containers) = resp.json::<Vec<Value>>().await else {
        return (
            false,
            Some("invalid docker containers JSON".into()),
            Vec::new(),
        );
    };
    let mut apps = Vec::new();
    for c in containers {
        let Some(cid) = c.get("Id").and_then(Value::as_str) else {
            continue;
        };
        let detail = client
            .get(format!("{base}/containers/{cid}/json"))
            .send()
            .await
            .ok();
        let inspect = if let Some(r) = detail {
            r.json::<Value>().await.ok()
        } else {
            None
        };
        if let Some(app) = parse_docker_container(&c, inspect.as_ref()) {
            apps.push(app);
        }
    }
    (true, None, apps)
}

#[cfg(unix)]
async fn discover_docker_unix(sock_path: &Path) -> (bool, Option<String>, Vec<DiscoveredApp>) {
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
    let mut apps = Vec::new();
    for c in containers {
        let Some(cid) = c.get("Id").and_then(Value::as_str) else {
            continue;
        };
        let inspect = docker_unix_get_json(sock_path, &format!("/containers/{cid}/json"))
            .await
            .ok();
        if let Some(app) = parse_docker_container(c, inspect.as_ref()) {
            apps.push(app);
        }
    }
    (true, None, apps)
}

#[cfg(not(unix))]
async fn discover_docker_unix(_sock_path: &Path) -> (bool, Option<String>, Vec<DiscoveredApp>) {
    (
        false,
        Some("Unix domain socket Docker discovery is only supported on Unix hosts".into()),
        Vec::new(),
    )
}

#[cfg(unix)]
async fn docker_unix_get_json(sock_path: &Path, path: &str) -> Result<Value> {
    let mut stream =
        tokio::time::timeout(DOCKER_TIMEOUT, tokio::net::UnixStream::connect(sock_path))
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
    tokio::time::timeout(DOCKER_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| MonarrError::Network("docker socket write timeout".into()))?
        .map_err(|e| MonarrError::Network(format!("docker socket write failed: {e}")))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = tokio::time::timeout(DOCKER_TIMEOUT, stream.read(&mut buf))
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
    loop {
        let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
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

fn parse_docker_container(summary: &Value, inspect: Option<&Value>) -> Option<DiscoveredApp> {
    let image = summary
        .get("Image")
        .and_then(Value::as_str)
        .or_else(|| {
            inspect
                .and_then(|i| i.pointer("/Config/Image"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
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

    // Extract published ports
    let mut candidate_port = None;
    if let Some(ports) = summary.get("Ports").and_then(Value::as_array) {
        for p in ports {
            let pub_port = p
                .get("PublicPort")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            let priv_port = p
                .get("PrivatePort")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            if let Some(hp) = pub_port {
                if priv_port == Some(kind.default_port()) || candidate_port.is_none() {
                    candidate_port = Some(hp);
                }
            }
        }
    }
    if candidate_port.is_none() {
        if let Some(pb) = inspect
            .and_then(|i| i.pointer("/NetworkSettings/Ports"))
            .and_then(Value::as_object)
        {
            for bindings in pb.values() {
                if let Some(arr) = bindings.as_array() {
                    for b in arr {
                        if let Some(hp) = b
                            .get("HostPort")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<u16>().ok())
                        {
                            candidate_port = Some(hp);
                            break;
                        }
                    }
                }
                if candidate_port.is_some() {
                    break;
                }
            }
        }
    }
    if let Some(port) = candidate_port {
        app.port = Some(port);
        app.url = Some(format!("http://127.0.0.1:{port}"));
    }

    // Extract mounts from inspect or summary
    let mounts_val = inspect
        .and_then(|i| i.get("Mounts"))
        .or_else(|| summary.get("Mounts"))
        .and_then(Value::as_array);
    if let Some(mounts) = mounts_val {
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
            if app.config_dir.is_none()
                && (dst_low == "/config"
                    || dst_low == "/data"
                    || dst_low == "/app/config"
                    || dst_low == "/etc/jellyfin"
                    || dst_low == "/var/lib/plexmediaserver"
                    || dst_low == "/root/.config/autobrr")
            {
                app.config_dir = Some(host_path.clone());
            }
            app.mounts.push(MountMapping {
                host_path,
                container_path,
                read_only: !rw,
            });
        }
    }

    // Extract compose labels & non-secret env metadata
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

    Some(app)
}

// ---- Docker Compose & Unraid Template Discovery ----

fn discover_compose_and_unraid(
    req: &DiscoverRequest,
    roots: &[PathBuf],
    warnings: &mut Vec<String>,
) -> Vec<DiscoveredApp> {
    let mut apps = Vec::new();
    let mut seen_compose = BTreeSet::new();

    for cf in &req.compose_files {
        if cf.exists() && seen_compose.insert(cf.clone()) {
            match parse_compose_file(cf) {
                Ok(parsed) => apps.extend(parsed),
                Err(e) => warnings.push(format!("failed parsing compose '{}': {e}", cf.display())),
            }
        }
    }

    for root in roots {
        for entry in WalkDir::new(root)
            .max_depth(4)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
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
                    match parse_compose_file(&pb) {
                        Ok(parsed) => apps.extend(parsed),
                        Err(e) => {
                            warnings.push(format!("failed parsing compose '{}': {e}", pb.display()))
                        }
                    }
                }
            } else if fname.starts_with("my-") && fname.ends_with(".xml") {
                if let Some(app) = parse_unraid_template(path) {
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
    let Ok(raw) = std::fs::read_to_string(env_path) else {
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
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("valid regex")
    });
    re.replace_all(input, |caps: &regex::Captures<'_>| {
        let key = &caps[1];
        if let Some(v) = env_map.get(key) {
            return v.clone();
        }
        if let Ok(v) = std::env::var(key) {
            return v;
        }
        caps.get(2)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default()
    })
    .to_string()
}

/// Lightweight structured line-indent parser for Docker Compose `services:` blocks.
/// Avoids pulling a YAML parser crate while cleanly extracting image, container_name, ports, volumes, env.
pub fn parse_compose_file(path: &Path) -> Result<Vec<DiscoveredApp>> {
    let raw = std::fs::read_to_string(path)?;
    let env_map = load_sibling_dotenv(path);
    let compose_dir = path.parent().unwrap_or_else(|| Path::new("."));

    #[derive(Default)]
    struct Svc {
        name: String,
        image: Option<String>,
        container_name: Option<String>,
        ports: Vec<u16>,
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
                _ => {}
            }
        }
    }
    if let Some(svc) = current.take() {
        services.push(svc);
    }

    let mut out = Vec::new();
    for svc in services {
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
        app.compose_service = Some(svc.name);
        app.container_image = svc.image;
        app.container_name = svc.container_name;
        app.url_base = svc.url_base;
        if let Some(&port) = svc.ports.first() {
            app.port = Some(port);
            app.url = Some(format!("http://127.0.0.1:{port}"));
        }
        for m in &svc.volumes {
            let dst_low = m.container_path.to_string_lossy().to_ascii_lowercase();
            if app.config_dir.is_none()
                && (dst_low == "/config" || dst_low == "/data" || dst_low == "/app/config")
            {
                app.config_dir = Some(m.host_path.clone());
            }
        }
        app.mounts = svc.volumes;
        out.push(app);
    }
    Ok(out)
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_compose_port(spec: &str) -> Option<u16> {
    let clean = spec.split('/').next().unwrap_or(spec).trim();
    let parts: Vec<&str> = clean.split(':').collect();
    match parts.len() {
        1 => parts[0].parse::<u16>().ok(),
        2 => parts[0].parse::<u16>().ok(),
        3 => parts[1].parse::<u16>().ok(),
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
    let raw = std::fs::read_to_string(path).ok()?;
    let name = extract_xml_tag(&raw, "Name").unwrap_or_default();
    let repo = extract_xml_tag(&raw, "Repository").unwrap_or_default();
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
    let mut reader = quick_xml::Reader::from_str(&raw);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut active_type = String::new();
    let mut active_target = String::new();
    let mut active_mode = String::new();
    let mut active_default = String::new();
    let mut in_config = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(e)) if e.name().as_ref() == b"Config" => {
                in_config = true;
                active_type.clear();
                active_target.clear();
                active_mode.clear();
                active_default.clear();
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_string();
                    let v = String::from_utf8_lossy(&attr.value).to_string();
                    match k.as_str() {
                        "Type" => active_type = v,
                        "Target" => active_target = v,
                        "Mode" => active_mode = v,
                        "Default" => active_default = v,
                        _ => {}
                    }
                }
            }
            Ok(quick_xml::events::Event::Text(t)) if in_config => {
                let text = t
                    .decode()
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(t.as_ref()).into_owned());
                let val = if text.trim().is_empty() {
                    active_default.trim().to_string()
                } else {
                    text.trim().to_string()
                };
                if active_type.eq_ignore_ascii_case("Port") && app.port.is_none() {
                    if let Ok(p) = val.parse::<u16>() {
                        app.port = Some(p);
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                } else if active_type.eq_ignore_ascii_case("Path")
                    && !val.is_empty()
                    && !active_target.is_empty()
                {
                    let host_path = PathBuf::from(&val);
                    let container_path = PathBuf::from(&active_target);
                    if app.config_dir.is_none() && active_target.eq_ignore_ascii_case("/config") {
                        app.config_dir = Some(host_path.clone());
                    }
                    app.mounts.push(MountMapping {
                        host_path,
                        container_path,
                        read_only: active_mode.eq_ignore_ascii_case("ro"),
                    });
                }
            }
            Ok(quick_xml::events::Event::End(e)) if e.name().as_ref() == b"Config" => {
                in_config = false;
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    Some(app)
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut inside = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(e)) if e.name().as_ref() == tag.as_bytes() => {
                inside = true;
            }
            Ok(quick_xml::events::Event::Text(t)) if inside => {
                return Some(
                    t.decode()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(t.as_ref()).into_owned()),
                );
            }
            Ok(quick_xml::events::Event::End(e)) if e.name().as_ref() == tag.as_bytes() => {
                inside = false;
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

// ---- Native Filesystem Config Discovery ----

fn discover_local_filesystem(roots: &[PathBuf]) -> Vec<DiscoveredApp> {
    let mut found = Vec::new();
    let mut seen_dirs = BTreeSet::new();

    for root in roots {
        for entry in WalkDir::new(root)
            .max_depth(4)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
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
                    Some((UpstreamAppKind::Bazarr, dir.to_path_buf()))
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
                    let id = slug_for(kind, kind.as_str());
                    let mut app = new_app_skeleton(
                        id,
                        kind,
                        kind.display_name().to_string(),
                        DiscoverySource::LocalFilesystem,
                    );
                    app.config_dir = Some(cfg_dir);
                    app.config_file = Some(path.to_path_buf());
                    found.push(app);
                }
            }
        }
    }
    found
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
    if let Ok(raw) = std::fs::read_to_string(config_xml) {
        if let Some(inst) = extract_xml_tag(&raw, "InstanceName") {
            if let Some(kind) = infer_app_kind(&inst) {
                return Some((kind, dir.to_path_buf()));
            }
        }
        if let Some(port_s) = extract_xml_tag(&raw, "Port") {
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
    if let Ok(raw) = std::fs::read_to_string(path) {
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

fn merge_discovered_apps(raw: Vec<DiscoveredApp>) -> Vec<DiscoveredApp> {
    let mut by_key: BTreeMap<(UpstreamAppKind, String), DiscoveredApp> = BTreeMap::new();
    for app in raw {
        // Group by (kind, config_dir) or (kind, canonical id) so Docker + Compose + FS coalesce cleanly.
        let group_key =
            if let Some(existing_key) = by_key.keys().find(|(k, _)| *k == app.kind).cloned() {
                let existing = &by_key[&existing_key];
                let same_dir = match (&existing.config_dir, &app.config_dir) {
                    (Some(a), Some(b)) => a == b,
                    (None, _) | (_, None) => true,
                };
                let same_port = match (existing.port, app.port) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                };
                if same_dir && same_port {
                    existing_key
                } else {
                    (app.kind, app.id.clone())
                }
            } else {
                (app.kind, app.id.clone())
            };

        if let Some(dst) = by_key.get_mut(&group_key) {
            for src in app.sources {
                if !dst.sources.contains(&src) {
                    dst.sources.push(src);
                }
            }
            if dst.url.is_none() {
                dst.url = app.url;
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
            for (k, v) in app.metadata {
                dst.metadata.entry(k).or_insert(v);
            }
        } else {
            by_key.insert(group_key, app);
        }
    }
    by_key.into_values().collect()
}

async fn probe_existing_apps(apps: &mut [DiscoveredApp]) {
    let Ok(client) = Client::builder()
        .timeout(Duration::from_millis(1200))
        .build()
    else {
        return;
    };
    for app in apps.iter_mut() {
        if let Some(ref base) = app.url {
            let url = format!(
                "{}{}{}",
                base.trim_end_matches('/'),
                app.url_base.as_deref().unwrap_or(""),
                app.kind.ping_path()
            );
            if let Ok(resp) = client.get(&url).send().await {
                let code = resp.status().as_u16();
                if code < 500 {
                    app.reachable = true;
                }
            }
        }
    }
}

async fn probe_apps_and_localhost(apps: &mut Vec<DiscoveredApp>) {
    let Ok(client) = Client::builder()
        .timeout(Duration::from_millis(900))
        .build()
    else {
        return;
    };
    probe_existing_apps(apps).await;

    let mut probed_ports: BTreeSet<u16> = apps.iter().filter_map(|a| a.port).collect();
    for kind in UpstreamAppKind::ALL {
        let port = kind.default_port();
        if port == 0 || probed_ports.contains(&port) {
            continue;
        }
        // Only probe distinct default ports once; Overseerr/Jellyseerr/Seerr share 5055.
        let url = format!("http://127.0.0.1:{port}{}", kind.ping_path());
        if let Ok(resp) = client.get(&url).send().await {
            let code = resp.status().as_u16();
            if code < 500 {
                probed_ports.insert(port);
                let mut app = new_app_skeleton(
                    kind.as_str().to_string(),
                    *kind,
                    kind.display_name().to_string(),
                    DiscoverySource::LocalPortProbe,
                );
                app.port = Some(port);
                app.url = Some(format!("http://127.0.0.1:{port}"));
                app.reachable = true;
                apps.push(app);
            }
        }
    }
}
