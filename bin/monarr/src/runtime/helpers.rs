#[allow(unused_imports)]
use super::*;

#[derive(Debug)]
pub(super) struct LocalProbeOutcome {
    pub(super) reachable: bool,
    pub(super) status_code: Option<u16>,
    pub(super) body: Option<String>,
    pub(super) error: Option<String>,
}

pub(super) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub(super) fn parse_content_length(headers: &str) -> Option<usize> {
    for line in headers.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = val.trim().parse::<usize>() {
                    return Some(len);
                }
            }
        }
    }
    None
}

pub(super) async fn probe_local_http(
    port: u16,
    path: &str,
    api_key: Option<&str>,
) -> LocalProbeOutcome {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;

        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: Monarr/0.1.0\r\nAccept: application/json, */*\r\nConnection: close\r\n"
        );
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            req.push_str(&format!("X-Api-Key: {key}\r\n"));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write 127.0.0.1:{port}{path}: {e}"))?;

        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("read 127.0.0.1:{port}{path}: {e}"))?;
            if n == 0 {
                break;
            }
            let remaining = 65536usize.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n.min(remaining)]);
            if let Some(hdr_end) = find_header_end(&buf) {
                let head = String::from_utf8_lossy(&buf[..hdr_end]);
                if let Some(cl) = parse_content_length(&head) {
                    if buf.len() >= hdr_end + 4 + cl {
                        break;
                    }
                } else if buf[hdr_end + 4..].ends_with(b"\r\n0\r\n\r\n") {
                    break;
                }
            }
            if buf.len() >= 65536 {
                break;
            }
        }
        Ok::<Vec<u8>, String>(buf)
    };

    match tokio::time::timeout(std::time::Duration::from_millis(1200), fut).await {
        Ok(Ok(raw)) => {
            let text = String::from_utf8_lossy(&raw);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                return LocalProbeOutcome {
                    reachable: false,
                    status_code: None,
                    body: None,
                    error: Some("invalid HTTP response".into()),
                };
            };
            let status_code = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse::<u16>().ok());
            let reachable = status_code
                .map(|c| (200..400).contains(&c) || c == 401 || c == 403)
                .unwrap_or(false);
            LocalProbeOutcome {
                reachable,
                status_code,
                body: Some(body.to_string()),
                error: None,
            }
        }
        Ok(Err(e)) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(e),
        },
        Err(_) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(format!("timeout probing 127.0.0.1:{port}{path}")),
        },
    }
}

pub(super) fn parse_loopback_port(raw_url: &str) -> Option<u16> {
    let rest = raw_url
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw_url.trim().strip_prefix("https://"))?;
    let authority = rest.split('/').next()?.split('@').next_back()?;
    let (host, port_str) = if let Some(stripped) = authority.strip_prefix('[') {
        let (h, tail) = stripped.split_once(']')?;
        let p = tail.strip_prefix(':')?;
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p)
    } else {
        return None;
    };
    if host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
    {
        port_str.parse::<u16>().ok()
    } else {
        None
    }
}

pub(super) fn parse_url_port(raw_url: &str) -> Option<u16> {
    reqwest::Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.port_or_known_default())
}

pub(super) async fn probe_url_http(client: &reqwest::Client, url: &str) -> LocalProbeOutcome {
    match client
        .get(url)
        .timeout(std::time::Duration::from_millis(1200))
        .send()
        .await
    {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let reachable = (200..400).contains(&code) || code == 401 || code == 403;
            let body = if code == 200 {
                resp.text().await.ok()
            } else {
                None
            };
            LocalProbeOutcome {
                reachable,
                status_code: Some(code),
                body,
                error: None,
            }
        }
        Err(e) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(e.to_string()),
        },
    }
}

pub(super) fn arr_kind_for_slug(slug: &str) -> Option<ArrAppKind> {
    match slug {
        "prowlarr" => Some(ArrAppKind::Prowlarr),
        "sonarr" => Some(ArrAppKind::Sonarr),
        "radarr" => Some(ArrAppKind::Radarr),
        "lidarr" => Some(ArrAppKind::Lidarr),
        "bazarr" => Some(ArrAppKind::Bazarr),
        "chaptarr" => Some(ArrAppKind::Chaptarr),
        "kapowarr" => Some(ArrAppKind::Kapowarr),
        "whisparr" => Some(ArrAppKind::Whisparr),
        "seerr" => Some(ArrAppKind::Seerr),
        "maintainerr" => Some(ArrAppKind::Maintainerr),
        "tautulli" => Some(ArrAppKind::Tautulli),
        "tdarr" => Some(ArrAppKind::Tdarr),
        _ => None,
    }
}

pub(super) fn arr_status_path_for_slug(slug: &str) -> Option<&'static str> {
    match slug {
        "prowlarr" | "lidarr" | "chaptarr" => Some("/api/v1/system/status"),
        "sonarr" | "radarr" | "whisparr" => Some("/api/v3/system/status"),
        "bazarr" | "kapowarr" => Some("/api/system/status"),
        "seerr" => Some("/api/v1/status"),
        _ => None,
    }
}

pub(super) fn extract_xml_attr(body: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find('"')?;
    let val = body[start..start + end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[derive(Debug, Default)]
#[allow(dead_code)]
pub(super) struct PortLocalArrRequest {
    pub(super) dry_run: bool,
    pub(super) enable_matching_modules: bool,
    pub(super) roots: Vec<std::path::PathBuf>,
}

impl PortLocalArrRequest {
    pub(super) fn from_value(req: Value) -> Result<Self> {
        if req.is_null() {
            return Ok(Self::default());
        }
        let obj = req
            .as_object()
            .ok_or_else(|| MonarrError::Parse("arr port request must be a JSON object".into()))?;
        let dry_run = obj.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        let enable_matching_modules = obj
            .get("enable_matching_modules")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let roots = obj
            .get("roots")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(std::path::PathBuf::from))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            dry_run,
            enable_matching_modules,
            roots,
        })
    }
}

#[cfg(all(
    feature = "racer",
    any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    )
))]
pub(super) struct RuntimeRacerFreeSpaceProvider {
    pub(super) transfers: TransferRouter,
}

#[cfg(all(
    feature = "racer",
    any(
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    )
))]
#[async_trait]
impl monarr_racer::RacerFreeSpaceProvider for RuntimeRacerFreeSpaceProvider {
    async fn free_space_bytes(&self, instance_id: Option<&str>) -> Option<u64> {
        let qb = self.transfers.qbit_backend(instance_id).await.ok()?;
        let freshness = qb.sync_freshness().await;
        freshness.last_sync_at?;
        Some(qb.cached_server_state().await.free_space_on_disk)
    }

    async fn free_space_bytes_at_path(
        &self,
        instance_id: Option<&str>,
        save_path: Option<&str>,
    ) -> Option<u64> {
        let qb = self.transfers.qbit_backend(instance_id).await.ok()?;
        if let Some(path) = save_path.map(str::trim).filter(|s| !s.is_empty()) {
            let remote = self
                .transfers
                .translate_local_to_remote_for_instance(instance_id, std::path::Path::new(path))
                .await
                .unwrap_or_else(|_| std::path::PathBuf::from(path));
            let remote_s = remote.to_string_lossy();
            if qb
                .ensure_capabilities()
                .await
                .is_ok_and(|c| c.supports_get_free_space_at_path)
            {
                if let Ok(free) = qb.get_free_space_at_path(&remote_s).await {
                    return Some(free);
                }
            }
        }
        let freshness = qb.sync_freshness().await;
        freshness.last_sync_at?;
        Some(qb.cached_server_state().await.free_space_on_disk)
    }
}

#[cfg(feature = "media-subtitles")]
pub(super) fn futures_config_os_key(cfg: &Arc<RwLock<MonarrConfig>>) -> Option<String> {
    cfg.try_read().ok().and_then(|g| {
        g.media
            .opensubtitles_api_key
            .as_ref()
            .map(|s| s.expose_secret().to_string())
    })
}

pub(super) fn build_indexer_display_map(
    report: &Value,
) -> std::collections::HashMap<String, (String, String)> {
    let mut map = std::collections::HashMap::new();
    let Some(arr) = report.get("indexers").and_then(Value::as_array) else {
        return map;
    };
    for idx in arr {
        let Some(id) = idx
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = idx
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let kind = idx.get("kind").and_then(Value::as_str).unwrap_or("");
        let source_app = idx.get("source_app").and_then(Value::as_str).unwrap_or("");
        let id_lower = id.to_ascii_lowercase();
        let channel = if id_lower.starts_with("prowlarr:")
            || source_app.eq_ignore_ascii_case("prowlarr")
        {
            "Prowlarr"
        } else if id_lower.starts_with("sonarr:") || source_app.eq_ignore_ascii_case("sonarr") {
            "Sonarr"
        } else if id_lower.starts_with("radarr:") || source_app.eq_ignore_ascii_case("radarr") {
            "Radarr"
        } else if kind.eq_ignore_ascii_case("btn_json_rpc")
            || id_lower == "btn-rpc"
            || id_lower == "btn"
        {
            "API"
        } else if kind.eq_ignore_ascii_case("torznab") {
            "Torznab"
        } else if kind.eq_ignore_ascii_case("newznab") {
            "Newznab"
        } else if kind.eq_ignore_ascii_case("torrent_rss") || kind.eq_ignore_ascii_case("nyaa") {
            "RSS"
        } else if kind.eq_ignore_ascii_case("cardigann") {
            "Cardigann"
        } else if !kind.is_empty() {
            "API"
        } else {
            ""
        };
        map.insert(id_lower, (name.to_string(), channel.to_string()));
    }
    map
}

pub(super) fn resolve_indexer_display(
    raw_id: &str,
    map: &std::collections::HashMap<String, (String, String)>,
) -> (String, String) {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(slug) = lower.strip_prefix("irc:") {
        let s = slug.trim();
        let name = match s {
            "btn" | "broadcasthe.net" => "BTN".to_string(),
            "ptp" | "passthepopcorn.me" => "PTP".to_string(),
            "bhd" | "beyond-hd.me" => "BHD".to_string(),
            "hdb" | "hdbits" | "hdbits.org" => "HDB".to_string(),
            "tl" | "torrentleech" => "TL".to_string(),
            "fl" | "filelist" => "FL".to_string(),
            "avz" | "avistaz" => "AvistaZ".to_string(),
            "mtv" | "morethantv" => "MTV".to_string(),
            "ar" | "alpharatio" => "AlphaRatio".to_string(),
            "ipt" | "iptorrents" => "IPT".to_string(),
            "" => "IRC".to_string(),
            other => other.to_ascii_uppercase(),
        };
        return (name, "IRC".to_string());
    }
    if lower == "btn-rpc" || lower == "btn" {
        return ("BTN".to_string(), "API".to_string());
    }
    if let Some((name, channel)) = map.get(&lower) {
        return (name.clone(), channel.clone());
    }
    if let Some(rest) = lower.strip_prefix("prowlarr:") {
        let label = if rest.is_empty() {
            "Prowlarr".to_string()
        } else {
            format!("Prowlarr #{rest}")
        };
        return (label, "Prowlarr".to_string());
    }
    if let Some(rest) = lower.strip_prefix("sonarr:") {
        let label = if rest.is_empty() {
            "Sonarr".to_string()
        } else {
            format!("Sonarr #{rest}")
        };
        return (label, "Sonarr".to_string());
    }
    if let Some(rest) = lower.strip_prefix("radarr:") {
        let label = if rest.is_empty() {
            "Radarr".to_string()
        } else {
            format!("Radarr #{rest}")
        };
        return (label, "Radarr".to_string());
    }
    if let Some(rest) = trimmed
        .strip_prefix("racer:")
        .or_else(|| trimmed.strip_prefix("RACER:"))
    {
        let suffix = rest.trim();
        return (
            if suffix.is_empty() {
                "Racer".to_string()
            } else {
                suffix.to_string()
            },
            "IRC".to_string(),
        );
    }
    (trimmed.to_string(), String::new())
}

pub(super) fn enrich_indexer_rows(
    rows: &mut Value,
    map: &std::collections::HashMap<String, (String, String)>,
    id_key: &str,
) {
    let Some(arr) = rows.as_array_mut() else {
        return;
    };
    for item in arr {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let raw_id = obj
            .get(id_key)
            .or_else(|| obj.get("indexer_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let (name, channel) = resolve_indexer_display(raw_id, map);
        obj.insert("indexer_name".to_string(), json!(name));
        obj.insert("indexer_channel".to_string(), json!(channel));
    }
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
pub(super) fn arr_domain_kind(domain: &str) -> MediaKind {
    if domain.eq_ignore_ascii_case("radarr") {
        MediaKind::Movie
    } else {
        MediaKind::Tv
    }
}

#[allow(dead_code)]
pub(super) fn apply_detail_artwork(detail: &mut Value, meta_field: &str, entry: &Value) {
    let Some(meta_obj) = detail.get_mut(meta_field).and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(p) = entry.get("signed_poster_url").and_then(Value::as_str) {
        meta_obj.insert("poster_url".to_string(), json!(p));
    }
    if let Some(f) = entry.get("signed_fanart_url").and_then(Value::as_str) {
        meta_obj.insert("fanart_url".to_string(), json!(f));
    }
    if let Some(s) = entry.get("poster_source").and_then(Value::as_str) {
        meta_obj.insert("poster_source".to_string(), json!(s));
    }
    if let Some(s) = entry.get("fanart_source").and_then(Value::as_str) {
        meta_obj.insert("fanart_source".to_string(), json!(s));
    }
    if let Some(b) = entry.get("poster_pinned").and_then(Value::as_bool) {
        meta_obj.insert("poster_pinned".to_string(), json!(b));
    }
    if let Some(b) = entry.get("fanart_pinned").and_then(Value::as_bool) {
        meta_obj.insert("fanart_pinned".to_string(), json!(b));
    }
}

fn memory_kib(raw: &str, field: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let mut words = line.strip_prefix(field)?.split_whitespace();
        let kib = words.next()?.parse::<u64>().ok()?;
        (words.next()? == "kB")
            .then(|| kib.checked_mul(1024))
            .flatten()
    })
}

pub(super) fn readiness_memory() -> Value {
    let process = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let host = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let total = memory_kib(&host, "MemTotal:");
    let available = memory_kib(&host, "MemAvailable:");
    json!({
        "rss_bytes": memory_kib(&process, "VmRSS:"),
        "peak_rss_bytes": memory_kib(&process, "VmHWM:"),
        "host_total_bytes": total, "host_available_bytes": available,
        "host_used_bytes": total.zip(available).and_then(|(t,a)| t.checked_sub(a)),
        "cgroup": monarr_kernel::memory::cgroup_diagnostics()
    })
}

pub(super) fn rss_check(rss_mib: Option<f64>) -> (&'static str, String) {
    let Some(v) = rss_mib.filter(|v| v.is_finite() && *v > 0.0) else {
        return (
            "warn",
            "Process RSS unavailable. Check Linux /proc/self/status before handoff.".into(),
        );
    };
    let level = if v >= 180.0 {
        "block"
    } else if v >= 140.0 {
        "warn"
    } else {
        "ok"
    };
    // Round down to avoid displaying the next threshold while the result is still below it.
    (level, format!("{:.1} MiB resident. Warning at 140 MiB, handoff blocked at 180 MiB. These are process targets, not container limits.", (v * 10.0).floor() / 10.0))
}

#[test]
fn readiness_memory_boundaries_and_missing_readings() {
    assert_eq!(memory_kib("VmRSS:  121 kB", "VmRSS:"), Some(121 * 1024));
    assert_eq!(memory_kib("VmRSS: 121 pages", "VmRSS:"), None);
    assert_eq!(rss_check(None).0, "warn");
    for (v, level) in [
        (139.999, "ok"),
        (140.0, "warn"),
        (140.01, "warn"),
        (179.999, "warn"),
        (180.0, "block"),
        (180.01, "block"),
    ] {
        assert_eq!(rss_check(Some(v)).0, level);
    }
    assert!(rss_check(Some(179.999)).1.starts_with("179.9"));
}

pub(super) async fn open_vault_secret_helper(
    db: &Database,
    vault: &SecretVault,
    key: &str,
) -> Result<Option<SecretString>> {
    let Some(blob) = db.get_vault_secret_blob(key).await? else {
        return Ok(None);
    };
    let secret = vault.open(key, &blob.ciphertext, &blob.nonce)?;
    if secret.expose_secret().trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(secret))
}

#[allow(dead_code)]
pub(super) async fn read_vault_secret_opt(
    db: &Database,
    vault: &SecretVault,
    key: &str,
) -> Option<String> {
    open_vault_secret_helper(db, vault, key)
        .await
        .ok()
        .flatten()
        .map(|s| s.expose_secret().to_string())
}

#[cfg(feature = "crossseed")]
pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= usize::from(*x ^ *y);
    }
    diff == 0
}

#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "requests",
    feature = "collections"
))]
#[allow(dead_code)]
pub(super) async fn resolve_tmdb_api_key_and_base(
    config: &Arc<RwLock<MonarrConfig>>,
    db: &Database,
    vault: &SecretVault,
) -> Option<(SecretString, String)> {
    let (cfg_key, base) = {
        let cfg = config.read().await;
        let base = cfg
            .media
            .tmdb_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.themoviedb.org/3")
            .trim_end_matches('/')
            .to_string();
        (cfg.media.tmdb_api_key.clone(), base)
    };
    if let Some(k) = cfg_key.filter(|k| !k.expose_secret().trim().is_empty()) {
        return Some((k, base));
    }
    if let Ok(Some(blob)) = db.get_vault_secret_blob("media.tmdb_api_key").await {
        if let Ok(secret) = vault.open("media.tmdb_api_key", &blob.ciphertext, &blob.nonce) {
            if !secret.expose_secret().trim().is_empty() {
                return Some((secret, base));
            }
        }
    }
    None
}

#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "requests",
    feature = "collections"
))]
#[allow(dead_code)]
pub(super) async fn fetch_tmdb_json_with_config(
    http_pool: &HttpClientPool,
    api_key: &SecretString,
    base_url: &str,
    path: &str,
    query: &[(String, String)],
    allow_private: bool,
) -> Result<Value> {
    let path_clean = path.trim_start_matches('/');
    let raw_url = format!("{}/{path_clean}", base_url.trim_end_matches('/'));
    let mut url = monarr_kernel::http::validate_http_url(&raw_url, allow_private)?;
    let secret = api_key.expose_secret().trim();
    let is_bearer = secret.len() > 40 && secret.contains('.');
    {
        let mut pairs = url.query_pairs_mut();
        if !is_bearer {
            pairs.append_pair("api_key", secret);
        }
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    let client = if allow_private {
        http_pool.no_redirect_lan_safe()
    } else {
        http_pool.public_no_redirect()
    };
    let mut req = client.get(url).timeout(std::time::Duration::from_secs(10));
    if is_bearer {
        req = req.bearer_auth(secret);
    }
    let resp = req.send().await.map_err(|e| {
        MonarrError::Network(format!(
            "TMDB GET '{path_clean}' failed: {}",
            e.without_url()
        ))
    })?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(MonarrError::Policy(
            "TMDB rejected API key (401 Unauthorized)".into(),
        ));
    }
    if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(MonarrError::RateLimited {
            retry_after_ms: 5_000,
        });
    }
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(MonarrError::NotFound(format!(
            "TMDB returned HTTP 404 for '{path_clean}'"
        )));
    }
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "TMDB returned HTTP {} for '{path_clean}'",
            resp.status().as_u16()
        )));
    }
    // Collection and credit lists can be large. Never include the search
    // terms or query key from the provider URL in a read/decode failure.
    monarr_kernel::read_bounded_json(resp, 8 * 1024 * 1024)
        .await
        .map_err(|_| {
            MonarrError::Network("TMDB returned an unreadable or oversized response".into())
        })
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
#[async_trait]
impl monarr_arr::postops::kometa::connectors::CollectionMetadataProvider
    for RuntimeCollectionMetadataProvider
{
    async fn tmdb_discover(
        &self,
        kind: MediaKind,
        params: &Value,
        max_pages: u32,
    ) -> Result<Vec<u64>> {
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let mut base_params = Vec::new();
        if let Some(obj) = params.as_object() {
            for (k, v) in obj {
                if k == "page" {
                    continue;
                }
                if let Some(s) = v.as_str() {
                    base_params.push((k.clone(), s.to_string()));
                } else if let Some(n) = v.as_i64() {
                    base_params.push((k.clone(), n.to_string()));
                } else if let Some(b) = v.as_bool() {
                    base_params.push((k.clone(), b.to_string()));
                }
            }
        }
        let mut ids = Vec::new();
        let pages = max_pages.clamp(1, 5);
        for page in 1..=pages {
            let mut q = base_params.clone();
            q.push(("page".to_string(), page.to_string()));
            let val = fetch_tmdb_json_with_config(
                &self.http_pool,
                &api_key,
                &base,
                &format!("discover/{mt}"),
                &q,
                false,
            )
            .await?;
            let arr = val
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                break;
            }
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_u64) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        Ok(ids)
    }

    async fn tmdb_chart(&self, kind: MediaKind, chart: &str, max_pages: u32) -> Result<Vec<u64>> {
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
        let endpoint = match chart.trim().to_ascii_lowercase().as_str() {
            "trending_daily" | "trending_day" => format!("trending/{mt}/day"),
            "trending_weekly" | "trending_week" => format!("trending/{mt}/week"),
            "top_rated" => format!("{mt}/top_rated"),
            _ => format!("{mt}/popular"),
        };
        let mut ids = Vec::new();
        for page in 1..=max_pages.clamp(1, 5) {
            let val = fetch_tmdb_json_with_config(
                &self.http_pool,
                &api_key,
                &base,
                &endpoint,
                &[("page".to_string(), page.to_string())],
                false,
            )
            .await?;
            let arr = val
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                break;
            }
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_u64) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        Ok(ids)
    }

    async fn tmdb_list(
        &self,
        list_id: &str,
    ) -> Result<(Option<String>, Option<String>, Vec<(MediaKind, u64)>)> {
        let (api_key, base) = resolve_tmdb_api_key_and_base(&self.config, &self.db, &self.vault)
            .await
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        let val = fetch_tmdb_json_with_config(
            &self.http_pool,
            &api_key,
            &base,
            &format!("list/{}", list_id.trim()),
            &[],
            false,
        )
        .await?;
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let desc = val
            .get("description")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let items = val
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|it| {
                let id = it.get("id").and_then(Value::as_u64)?;
                let kind = match it.get("media_type").and_then(Value::as_str) {
                    Some("tv") => MediaKind::Tv,
                    _ => MediaKind::Movie,
                };
                Some((kind, id))
            })
            .collect();
        Ok((name, desc, items))
    }

    async fn sync_import_list(&self, list_id: &str) -> Result<()> {
        let _ = self.media.sync_import_list(list_id, None).await?;
        Ok(())
    }
}

pub(super) fn is_secret_config_key(key: &str) -> bool {
    matches!(
        key,
        "auth_token"
            | "api_key"
            | "password"
            | "token"
            | "cookie"
            | "nickserv_password"
            | "sasl_password"
            | "invite_command"
            | "sonarr_compat_api_key"
            | "radarr_compat_api_key"
            | "lidarr_compat_api_key"
            | "seerr_compat_api_key"
            | "torznab_api_key"
            | "tmdb_api_key"
            | "tvdb_api_key"
            | "opensubtitles_api_key"
            | "opensubtitles_password"
            | "subdl_api_key"
            | "plex_token"
            | "webhook_secret"
            | "client_secret"
            | "passkey"
            | "api_user"
            | "muddlemail_provision_token"
            | "capmail_provision_token"
            | "secret"
            | "server_password"
    )
}

fn is_forbidden_runtime_media_root(path: &std::path::Path, data_dir: &std::path::Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path.parent().is_none() {
        return true;
    }
    const FORBIDDEN_PREFIXES: &[&str] = &[
        "/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/usr", "/bin", "/sbin",
    ];
    if FORBIDDEN_PREFIXES
        .iter()
        .any(|p| path.starts_with(std::path::Path::new(p)))
    {
        return true;
    }
    if data_dir.is_absolute() && path.starts_with(data_dir) {
        return true;
    }
    false
}

pub(crate) fn validate_config_patch_policy(
    current: &MonarrConfig,
    candidate: &MonarrConfig,
    _patch: &Value,
) -> Result<()> {
    crate::email::validate_mail_overlay(current, candidate)?;
    if current.horizon.curator.cli_program != candidate.horizon.curator.cli_program
        || current.horizon.curator.cli_args != candidate.horizon.curator.cli_args
    {
        return Err(MonarrError::Policy(
            "horizon.curator.cli_program and cli_args cannot be changed at runtime; edit monarr.toml and restart"
                .into(),
        ));
    }
    if current.media.tmdb_base_url != candidate.media.tmdb_base_url {
        let has_tmdb_key = current
            .media
            .tmdb_api_key
            .as_ref()
            .is_some_and(|k| !k.is_empty());
        if has_tmdb_key {
            return Err(MonarrError::Policy(
                "cannot change media.tmdb_base_url at runtime while a TMDB API key is configured"
                    .into(),
            ));
        }
        if let Some(ref raw) = candidate.media.tmdb_base_url {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                monarr_kernel::validate_http_url_with_policy(
                    trimmed,
                    monarr_kernel::IpScopePolicy::PublicOnly,
                )
                .map_err(|e| MonarrError::Policy(format!("invalid media.tmdb_base_url: {e}")))?;
            }
        }
    }
    if current.storage.media_roots != candidate.storage.media_roots {
        for p in &candidate.storage.media_roots {
            if !current.storage.media_roots.contains(p)
                && is_forbidden_runtime_media_root(p, &candidate.general.data_dir)
            {
                return Err(MonarrError::Policy(format!(
                    "media root '{}' is forbidden",
                    p.display()
                )));
            }
        }
    }
    if current.media.discovery_roots != candidate.media.discovery_roots {
        for p in &candidate.media.discovery_roots {
            if !current.media.discovery_roots.contains(p)
                && is_forbidden_runtime_media_root(p, &candidate.general.data_dir)
            {
                return Err(MonarrError::Policy(format!(
                    "media discovery root '{}' is forbidden",
                    p.display()
                )));
            }
        }
    }
    if current.media.movie_root != candidate.media.movie_root
        && is_forbidden_runtime_media_root(&candidate.media.movie_root, &candidate.general.data_dir)
    {
        return Err(MonarrError::Policy(format!(
            "media.movie_root '{}' is forbidden",
            candidate.media.movie_root.display()
        )));
    }
    if current.media.tv_root != candidate.media.tv_root
        && is_forbidden_runtime_media_root(&candidate.media.tv_root, &candidate.general.data_dir)
    {
        return Err(MonarrError::Policy(format!(
            "media.tv_root '{}' is forbidden",
            candidate.media.tv_root.display()
        )));
    }
    // Both Plex endpoints can fall back to an existing vault credential. A
    // runtime URL change cannot carry that credential to another server.
    if (current.plex.url != candidate.plex.url
        || current.media.plex_refresh_url != candidate.media.plex_refresh_url)
        && [
            current.plex.token.as_ref(),
            current.media.plex_token.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|token| !token.is_empty())
    {
        return Err(MonarrError::Policy(
            "Plex server changes with a saved token require offline credential rebinding".into(),
        ));
    }
    // Allow runtime-safe Usenet scheduler fields (speed limit / pause) to stay in sync
    // with UsenetEngine's persisted LiveScheduleState while keeping servers/queues/processing locked.
    let mut prev_usenet_locked = current.usenet.clone();
    prev_usenet_locked.speed_limit_bytes_per_second = candidate.usenet.speed_limit_bytes_per_second;
    prev_usenet_locked.pause_until = candidate.usenet.pause_until;
    if prev_usenet_locked != candidate.usenet {
        return Err(MonarrError::Policy(
            "Usenet providers, queue mappings and processing changes require editing monarr.toml and restarting the daemon".into(),
        ));
    }
    if current.mcp.read_only && !candidate.mcp.read_only {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.read_only from true to false via runtime config patch; edit monarr.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.require_explicit_confirm_for_destructive
        && !candidate.mcp.require_explicit_confirm_for_destructive
    {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.require_explicit_confirm_for_destructive from true to false via runtime config patch; edit monarr.toml directly and restart"
                .into(),
        ));
    }
    if current.mcp.fence_untrusted_data && !candidate.mcp.fence_untrusted_data {
        return Err(MonarrError::Policy(
            "cannot weaken mcp.fence_untrusted_data from true to false via runtime config patch; edit monarr.toml directly and restart"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    feature = "media-library",
    test
))]
pub(super) fn configured_download_roots_for_config(cfg: &MonarrConfig) -> Vec<std::path::PathBuf> {
    let mut roots: Vec<std::path::PathBuf> = cfg
        .storage
        .download_roots
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .cloned()
        .collect();
    for qb in cfg.clients.all_qbittorrent_configs() {
        for m in qb.path_mappings {
            let local = std::path::PathBuf::from(m.local_prefix.trim());
            if !local.as_os_str().is_empty() && !roots.contains(&local) {
                roots.push(local);
            }
        }
    }
    if !cfg.usenet.download_dir.as_os_str().is_empty() && !roots.contains(&cfg.usenet.download_dir)
    {
        roots.push(cfg.usenet.download_dir.clone());
    }
    if roots.is_empty() {
        let mut def = MonarrConfig::default();
        if !cfg.general.data_dir.as_os_str().is_empty() {
            def.general.data_dir = cfg.general.data_dir.clone();
            def.rebase_default_data_paths();
        }
        roots.extend(def.storage.download_roots);
        roots.push(def.usenet.download_dir);
    }
    roots
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
pub(super) fn lexical_normalize_location(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(MonarrError::Policy(
                    "location path must not contain '..' traversal segments".into(),
                ));
            }
            std::path::Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
pub(super) fn canonicalize_with_existing_ancestor(
    path: &std::path::Path,
) -> Result<std::path::PathBuf> {
    let normalized = lexical_normalize_location(path)?;
    let abs = if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .map_err(|_| MonarrError::Policy("failed to resolve working directory".into()))?
            .join(&normalized)
    };
    let mut existing = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let target = std::fs::canonicalize(existing).map_err(|_| {
                        MonarrError::Policy(
                            "location path traverses a broken or unresolvable symlink".into(),
                        )
                    })?;
                    let mut resolved = target;
                    for seg in suffix.into_iter().rev() {
                        resolved.push(seg);
                    }
                    return Ok(resolved);
                }
                break;
            }
            Err(_) => {
                let Some(name) = existing.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent;
            }
        }
    }
    let mut resolved = if existing.exists() {
        std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf())
    } else {
        existing.to_path_buf()
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian",
    test
))]
pub(crate) fn validate_and_resolve_transfer_location(
    raw: &str,
    download_roots: &[std::path::PathBuf],
) -> Result<std::path::PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config("location path cannot be empty".into()));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(MonarrError::Policy(
            "location path contains invalid control or null characters".into(),
        ));
    }
    let req_path = std::path::Path::new(trimmed);
    let _ = lexical_normalize_location(req_path)?;

    let mut resolved_roots = Vec::with_capacity(download_roots.len());
    for root in download_roots {
        if let Ok(r) = canonicalize_with_existing_ancestor(root) {
            resolved_roots.push(r);
        }
    }
    if resolved_roots.is_empty() {
        return Err(MonarrError::Policy(
            "no configured download directories available".into(),
        ));
    }

    if req_path.is_absolute() {
        let candidate = canonicalize_with_existing_ancestor(req_path)?;
        if resolved_roots
            .iter()
            .any(|root| candidate.starts_with(root))
        {
            return Ok(candidate);
        }
        return Err(MonarrError::Policy(
            "location path is outside configured download directories".into(),
        ));
    }

    if let Ok(direct) = canonicalize_with_existing_ancestor(req_path) {
        if resolved_roots.iter().any(|root| direct.starts_with(root)) {
            return Ok(direct);
        }
    }
    let anchored = download_roots[0].join(req_path);
    let candidate = canonicalize_with_existing_ancestor(&anchored)?;
    if resolved_roots
        .iter()
        .any(|root| candidate.starts_with(root))
    {
        Ok(candidate)
    } else {
        Err(MonarrError::Policy(
            "location path is outside configured download directories".into(),
        ))
    }
}

/// Vault slot holding the sealed primary Transmission password.
pub(crate) const PRIMARY_TRANSMISSION_PASSWORD_SLOT: &str = "clients.transmission.password";

/// Overlay entry naming the endpoint the primary password slot was last
/// sealed or cleared for. Only the runtime writes it, in the same SQLite
/// transaction as the slot, and user patches can never supply it.
pub(crate) const PRIMARY_TRANSMISSION_BINDING_KEY: &str = "transmission_password_binding";

pub(super) fn remove_assistant_backend_fields(web: &mut serde_json::Map<String, Value>) {
    for key in [
        "assistant_builtin_diagnosis",
        "assistant_native_incidents",
        "assistant_ollama",
        "assistant_url",
    ] {
        web.remove(key);
    }
}

pub(crate) fn sanitize_config_patch_for_overlay(val: &Value) -> Value {
    let normalized = monarr_core::normalize_config_patch_module_aliases(val);
    let mut sanitized = sanitize_config_patch_for_overlay_inner(&normalized);
    if let Some(root) = sanitized.as_object_mut() {
        root.remove(PRIMARY_TRANSMISSION_BINDING_KEY);
        if let Some(mods) = root.get_mut("modules").and_then(Value::as_object_mut) {
            mods.remove("swarm");
        }
    }
    sanitized
}

/// Binding written next to a sealed or cleared primary password slot.
pub(crate) fn primary_transmission_binding(
    state: &str,
    tr: &monarr_core::config::TransmissionConfig,
) -> Value {
    json!({"state": state, "url": tr.url, "username": tr.username})
}

// Reloading applies the overlay over the file config and then refills an
// empty primary password from the vault slot. A sealed or cleared binding for
// the resulting endpoint removes the file password, so the rotated slot or the
// explicit clear wins even on the same endpoint. Without a matching binding an
// overlay endpoint that differs from the file keeps the file endpoint, so
// neither the file password nor a legacy slot reaches another client.
fn bind_primary_transmission_overlay(
    root: &mut serde_json::Map<String, Value>,
    binding: Option<Value>,
    base: &MonarrConfig,
) {
    let base_tr = base.clients.transmission.as_ref();
    let overlay_tr = root
        .get("clients")
        .and_then(|c| c.get("transmission"))
        .cloned();
    let fields = match &overlay_tr {
        Some(Value::Object(map)) => map.clone(),
        None => serde_json::Map::new(),
        Some(_) => return,
    };
    let Some(url) = fields
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| base_tr.map(|t| t.url.clone()))
    else {
        return;
    };
    let username = match fields.get("username") {
        Some(v) => v.as_str().map(str::to_owned),
        None => base_tr.and_then(|t| t.username.clone()),
    };
    let trusted = binding.as_ref().is_some_and(|b| {
        matches!(b["state"].as_str(), Some("sealed" | "cleared"))
            && b["url"].as_str() == Some(url.as_str())
            && b["username"].as_str() == username.as_deref()
    });
    let moved = base_tr.is_some_and(|t| t.url != url || t.username != username);
    if !trusted && !moved {
        return;
    }
    let clients = root.entry("clients").or_insert_with(|| json!({}));
    let Some(clients) = clients.as_object_mut() else {
        return;
    };
    let tr = clients.entry("transmission").or_insert_with(|| json!({}));
    let Some(tr) = tr.as_object_mut() else {
        return;
    };
    if trusted {
        tr.insert("password".into(), Value::Null);
    } else {
        tr.remove("url");
        tr.remove("username");
        tr.remove("password");
    }
}

pub(super) fn sanitize_config_patch_for_overlay_inner(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if is_secret_config_key(k) || v.as_str() == Some("[REDACTED]") {
                    continue;
                }
                let cleaned = sanitize_config_patch_for_overlay_inner(v);
                if matches!(&cleaned, Value::Object(m) if m.is_empty()) {
                    continue;
                }
                out.insert(k.clone(), cleaned);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(sanitize_config_patch_for_overlay_inner)
                .collect(),
        ),
        other => other.clone(),
    }
}

fn qb_overlay_rebinds_endpoint(
    qb: &serde_json::Map<String, Value>,
    base_qb: Option<&monarr_core::config::QbittorrentConfig>,
) -> bool {
    let Some(base) = base_qb else {
        return true;
    };
    let url_changed = qb
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|u| u.trim() != base.url.trim());
    let user_changed = qb
        .get("username")
        .and_then(Value::as_str)
        .is_some_and(|u| u != base.username);
    url_changed || user_changed
}

fn prepare_qbit_overlay_entry(
    qb: &mut serde_json::Map<String, Value>,
    base_qb: Option<&monarr_core::config::QbittorrentConfig>,
) {
    let pw_missing_or_redacted = !qb.contains_key("password")
        || qb.get("password") == Some(&Value::Null)
        || qb.get("password").and_then(Value::as_str) == Some("[REDACTED]");
    let api_key_missing_or_redacted = !qb.contains_key("api_key")
        || qb.get("api_key").and_then(Value::as_str) == Some("[REDACTED]");

    if qb_overlay_rebinds_endpoint(qb, base_qb) {
        // Never preserve a base plaintext password or API key onto a changed
        // qBittorrent endpoint or username; clear both so only an explicit
        // vault secret can hydrate the rebound instance.
        if pw_missing_or_redacted {
            qb.insert("password".into(), json!(""));
        }
        if api_key_missing_or_redacted {
            qb.insert("api_key".into(), Value::Null);
        }
    } else if qb.contains_key("url") && pw_missing_or_redacted {
        qb.insert("password".into(), json!("[REDACTED]"));
    }
}

pub(crate) fn prepare_overlay_for_apply(overlay: &Value, base: &MonarrConfig) -> Value {
    let mut prepared = overlay.clone();
    let Some(root) = prepared.as_object_mut() else {
        return prepared;
    };
    // A stale live toggle must not override the startup network policy.
    if let Some(mods) = root.get_mut("modules").and_then(Value::as_object_mut) {
        mods.retain(|key, _| ModuleId::parse(key) != Some(ModuleId::Swarm));
    }
    if let Some(web) = root.get_mut("web").and_then(Value::as_object_mut) {
        // The new built-in switch is file-only. Preserve older live provider
        // settings unless the operator has explicitly opted into local rules.
        if base.web.assistant_builtin_diagnosis {
            remove_assistant_backend_fields(web);
            web.remove("assistant_auto_repair");
            web.remove("assistant_allow_ui_merge");
        } else {
            web.remove("assistant_builtin_diagnosis");
        }
    }
    let binding = root.remove(PRIMARY_TRANSMISSION_BINDING_KEY);
    if let Some(arr_sync) = root.get_mut("arr_sync").and_then(Value::as_array_mut) {
        for item in arr_sync {
            if let Some(obj) = item.as_object_mut() {
                if obj.contains_key("url")
                    && (!obj.contains_key("api_key") || obj.get("api_key") == Some(&Value::Null))
                {
                    obj.insert("api_key".into(), json!("[REDACTED]"));
                }
            }
        }
    }
    if let Some(clients) = root.get_mut("clients").and_then(Value::as_object_mut) {
        let drop_qb = match clients.get_mut("qbittorrent") {
            Some(Value::Object(qb)) => {
                if !qb.contains_key("url") && base.clients.qbittorrent.is_none() {
                    true
                } else {
                    prepare_qbit_overlay_entry(qb, base.clients.qbittorrent.as_ref());
                    false
                }
            }
            _ => false,
        };
        if drop_qb {
            clients.remove("qbittorrent");
        }
        if let Some(instances) = clients
            .get_mut("qbittorrent_instances")
            .and_then(Value::as_array_mut)
        {
            for item in instances {
                if let Some(qb) = item.as_object_mut() {
                    let base_match = qb
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .and_then(|id| {
                            base.clients
                                .qbittorrent_instances
                                .iter()
                                .find(|b| b.effective_instance_id().eq_ignore_ascii_case(id))
                        })
                        .or_else(|| {
                            qb.get("url")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .and_then(|u| {
                                    base.clients
                                        .qbittorrent_instances
                                        .iter()
                                        .find(|b| b.url.trim() == u)
                                })
                        });
                    prepare_qbit_overlay_entry(qb, base_match);
                }
            }
        }
        let drop_tr = match clients.get("transmission") {
            Some(Value::Object(tr)) => {
                !tr.contains_key("url") && base.clients.transmission.is_none()
            }
            _ => false,
        };
        if drop_tr {
            clients.remove("transmission");
        }
    }
    bind_primary_transmission_overlay(root, binding, base);
    prepared
}

pub(crate) fn merge_json_overlay(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t_map), Value::Object(p_map)) => {
            for (k, v) in p_map {
                match t_map.get_mut(k) {
                    Some(existing) => merge_json_overlay(existing, v),
                    None => {
                        t_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (t, p) => *t = p.clone(),
    }
}

#[cfg(feature = "indexers")]
pub(super) fn extract_cred_from_req(req: &Value, keys: &[&str]) -> Option<String> {
    let read_from_map = |obj: &serde_json::Map<String, Value>| -> Option<String> {
        for k in keys {
            if let Some(val) = obj
                .get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "***")
            {
                return Some(val.to_string());
            }
        }
        None
    };
    if let Some(creds) = req.get("credentials").and_then(Value::as_object) {
        if let Some(val) = read_from_map(creds) {
            return Some(val);
        }
    }
    req.as_object().and_then(read_from_map)
}

#[cfg(feature = "indexers")]
pub(super) fn take_non_redacted_extra(
    extra: &mut std::collections::BTreeMap<String, String>,
    key: &str,
) -> Option<String> {
    extra
        .remove(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "***")
}

#[cfg(feature = "indexers")]
pub(super) fn parse_indexer_kind(raw: &str) -> Result<monarr_core::config::IndexerKind> {
    use monarr_core::config::IndexerKind;
    match raw.trim().to_ascii_lowercase().as_str() {
        "torznab" => Ok(IndexerKind::Torznab),
        "newznab" => Ok(IndexerKind::Newznab),
        "gazelle" => Ok(IndexerKind::Gazelle),
        "unit3d" => Ok(IndexerKind::Unit3d),
        "btn" | "btn_json_rpc" => Ok(IndexerKind::BtnJsonRpc),
        "ptp" => Ok(IndexerKind::Ptp),
        "hdbits" => Ok(IndexerKind::Hdbits),
        "bhd" | "beyondhd" | "beyond_hd" => Ok(IndexerKind::BeyondHd),
        "filelist" | "file_list" => Ok(IndexerKind::FileList),
        "avistaz" => Ok(IndexerKind::Avistaz),
        "torrent_rss" => Ok(IndexerKind::TorrentRss),
        "nyaa" => Ok(IndexerKind::Nyaa),
        "monarr_swarm" | "mycelium" => Ok(IndexerKind::MonarrSwarm),
        other => Err(MonarrError::Parse(format!(
            "unsupported indexer kind '{other}'"
        ))),
    }
}

#[cfg(feature = "indexers")]
pub(super) fn indexer_kind_str(kind: monarr_core::config::IndexerKind) -> &'static str {
    use monarr_core::config::IndexerKind;
    match kind {
        IndexerKind::Torznab => "torznab",
        IndexerKind::Newznab => "newznab",
        IndexerKind::Gazelle => "gazelle",
        IndexerKind::Unit3d => "unit3d",
        IndexerKind::BtnJsonRpc => "btn_json_rpc",
        IndexerKind::Ptp => "ptp",
        IndexerKind::Hdbits => "hdbits",
        IndexerKind::BeyondHd => "beyond_hd",
        IndexerKind::FileList => "file_list",
        IndexerKind::Avistaz => "avistaz",
        IndexerKind::TorrentRss => "torrent_rss",
        IndexerKind::Nyaa => "nyaa",
        IndexerKind::MonarrSwarm => "monarr_swarm",
    }
}

#[cfg(feature = "indexers")]
pub(super) fn normalize_indexer_slug(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "custom-indexer".to_string()
    } else {
        slug
    }
}

#[cfg(feature = "indexers")]
pub(super) struct CanonicalIndexerSlots {
    pub(super) api_key: String,
    pub(super) api_user: String,
    pub(super) passkey: String,
    pub(super) cookie: String,
}

#[cfg(feature = "indexers")]
pub(super) fn canonical_slots_for_indexer(
    id: &str,
    preset_id: Option<&str>,
    kind: monarr_core::config::IndexerKind,
) -> CanonicalIndexerSlots {
    use monarr_core::config::IndexerKind;
    let mut slots = CanonicalIndexerSlots {
        api_key: format!("indexer.{id}.api_key"),
        api_user: format!("indexer.{id}.api_user"),
        passkey: format!("indexer.{id}.passkey"),
        cookie: format!("indexer.{id}.cookie"),
    };
    let preset_lower = preset_id.map(|s| s.trim().to_ascii_lowercase());
    let id_lower = id.trim().to_ascii_lowercase();
    match preset_lower.as_deref() {
        Some("ptp") => {
            slots.api_user = "ptp.api_user".to_string();
            slots.api_key = "ptp.api_key".to_string();
        }
        Some("btn") => {
            slots.api_key = "btn.api_key".to_string();
        }
        Some("hdbits") => {
            slots.api_user = "hdbits.username".to_string();
            slots.passkey = "hdbits.passkey".to_string();
        }
        Some("bhd" | "beyondhd" | "beyond_hd" | "beyond-hd") => {
            slots.api_key = "bhd.api_key".to_string();
            slots.passkey = "bhd.rss_key".to_string();
        }
        Some("filelist") => {
            slots.api_user = "filelist.username".to_string();
            slots.passkey = "filelist.passkey".to_string();
        }
        None => match kind {
            IndexerKind::Ptp if matches!(id_lower.as_str(), "ptp" | "ptp-native") => {
                slots.api_user = "ptp.api_user".to_string();
                slots.api_key = "ptp.api_key".to_string();
            }
            IndexerKind::BtnJsonRpc if matches!(id_lower.as_str(), "btn" | "btn-rpc") => {
                slots.api_key = "btn.api_key".to_string();
            }
            IndexerKind::Hdbits if id_lower == "hdbits" => {
                slots.api_user = "hdbits.username".to_string();
                slots.passkey = "hdbits.passkey".to_string();
            }
            IndexerKind::BeyondHd
                if matches!(
                    id_lower.as_str(),
                    "bhd" | "beyondhd" | "beyond_hd" | "beyond-hd"
                ) =>
            {
                slots.api_key = "bhd.api_key".to_string();
                slots.passkey = "bhd.rss_key".to_string();
            }
            IndexerKind::FileList if matches!(id_lower.as_str(), "filelist" | "file_list") => {
                slots.api_user = "filelist.username".to_string();
                slots.passkey = "filelist.passkey".to_string();
            }
            _ => {}
        },
        _ => {}
    }
    slots
}

#[allow(dead_code)]
pub(super) fn parse_exclusion_tmdb_id(external_id: &str) -> Value {
    let trimmed = external_id.trim();
    let raw = trimmed.strip_prefix("tmdb:").unwrap_or(trimmed).trim();
    if let Ok(n) = raw.parse::<u64>() {
        Value::Number(n.into())
    } else if let Ok(n) = raw.parse::<i64>() {
        Value::Number(n.into())
    } else {
        Value::String(trimmed.to_string())
    }
}

pub(super) fn non_template_secret(secret: Option<&SecretString>) -> Option<String> {
    secret
        .map(|s| s.expose_secret().trim().to_string())
        .filter(|s| !s.is_empty() && s != "[REDACTED]" && !s.starts_with("${secret:"))
}

// A named credential must never be sent to another instance when its target is missing.
pub(super) fn qbit_vault_target(
    cfg: &MonarrConfig,
    key: &str,
) -> Option<monarr_core::config::QbittorrentConfig> {
    let (prefix, field) = key.rsplit_once('.')?;
    if !matches!(field, "api_key" | "password") {
        return None;
    }
    if matches!(prefix, "qbit" | "clients.qbittorrent") {
        return cfg.clients.qbittorrent.clone();
    }
    let id = prefix.strip_prefix("clients.qbittorrent.")?;
    cfg.clients
        .all_qbittorrent_configs()
        .into_iter()
        .find(|q| q.effective_instance_id().eq_ignore_ascii_case(id))
}

pub(super) fn runtime_secret_fallback(cfg: &MonarrConfig, key: &str) -> Option<String> {
    match key {
        "plex.token" => non_template_secret(cfg.effective_plex_config().token.as_ref()),
        "media.tmdb_api_key" => non_template_secret(cfg.media.tmdb_api_key.as_ref()),
        "media.tvdb_api_key" => non_template_secret(cfg.media.tvdb_api_key.as_ref()),
        "media.opensubtitles_api_key" => {
            non_template_secret(cfg.media.opensubtitles_api_key.as_ref())
        }
        k if k.starts_with("clients.qbittorrent.") || k.starts_with("qbit.") => {
            let target = qbit_vault_target(cfg, k)?;
            if k.ends_with(".api_key") {
                non_template_secret(target.api_key.as_ref())
            } else {
                non_template_secret(Some(&target.password))
            }
        }
        "irc.nickserv_password" => cfg
            .racer
            .irc_networks
            .iter()
            .find_map(|n| non_template_secret(n.nickserv_password.as_ref())),
        "email.password" => non_template_secret(cfg.email.password.as_ref()),
        "email.capmail_provision_token" | "email.muddlemail_provision_token" => {
            non_template_secret(cfg.email.muddlemail_provision_token.as_ref())
        }
        "racer.irc_bridge.password" => non_template_secret(cfg.racer.irc_bridge.password.as_ref()),
        "web.auth_token" => non_template_secret(cfg.web.auth_token.as_ref()),
        "web.usenet_compat.api_key" => non_template_secret(cfg.web.usenet_compat.api_key.as_ref()),
        "web.sonarr_compat_api_key" => non_template_secret(cfg.web.sonarr_compat_api_key.as_ref()),
        "web.radarr_compat_api_key" => non_template_secret(cfg.web.radarr_compat_api_key.as_ref()),
        "web.lidarr_compat_api_key" => non_template_secret(cfg.web.lidarr_compat_api_key.as_ref()),
        "web.seerr_compat_api_key" => non_template_secret(cfg.web.seerr_compat_api_key.as_ref()),
        "mcp.auth_token" => non_template_secret(cfg.mcp.auth_token.as_ref()),
        _ => None,
    }
}

#[allow(dead_code)]
pub(super) fn wanted_source_priority(catalog_item_id: &str) -> u8 {
    let lower = catalog_item_id.trim().to_ascii_lowercase();
    if lower.starts_with("sonarr:")
        || lower.starts_with("radarr:")
        || lower.starts_with("lidarr:")
        || lower.starts_with("chaptarr:")
        || lower.starts_with("whisparr:")
    {
        2
    } else if lower.starts_with("fs:") {
        0
    } else {
        1
    }
}

#[cfg(feature = "media-library")]
#[allow(dead_code)]
pub(super) fn is_youtube_catalog_item(item: &CatalogItem) -> bool {
    if item.kind == MediaKind::ChannelFeed {
        return true;
    }
    if item
        .metadata_json
        .get("is_youtube")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    if item
        .metadata_json
        .get("network")
        .and_then(Value::as_str)
        .is_some_and(|n| n.trim().eq_ignore_ascii_case("youtube"))
    {
        return true;
    }
    item.root_path.components().any(|c| {
        c.as_os_str().to_str().is_some_and(|s| {
            let l = s.trim().to_ascii_lowercase();
            l == "youtube" || l == "yt"
        })
    })
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
pub(super) fn normalize_discover_detail_value(val: &mut Value, mt: &str, tmdb_id: u64) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    obj.entry("media_type".to_string())
        .or_insert_with(|| json!(mt));
    obj.entry("kind".to_string()).or_insert_with(|| json!(mt));
    if tmdb_id > 0 {
        obj.entry("tmdb_id".to_string())
            .or_insert_with(|| json!(tmdb_id));
        obj.entry("id".to_string())
            .or_insert_with(|| json!(tmdb_id));
    }
    if obj
        .get("title")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(name) = obj
            .get("name")
            .or_else(|| obj.get("original_title"))
            .or_else(|| obj.get("original_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        {
            obj.insert("title".to_string(), json!(name));
        }
    }
    if obj.get("year").and_then(Value::as_u64).is_none() {
        let yr = obj
            .get("release_date")
            .or_else(|| obj.get("first_air_date"))
            .and_then(Value::as_str)
            .and_then(|s| s.get(..4))
            .and_then(|s| s.parse::<u16>().ok());
        if let Some(y) = yr {
            obj.insert("year".to_string(), json!(y));
        }
    }
    if obj
        .get("poster_url")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(p) = obj
            .get("poster_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with('/'))
        {
            obj.insert(
                "poster_url".to_string(),
                json!(format!("https://image.tmdb.org/t/p/w342{p}")),
            );
        }
    }
    if obj
        .get("backdrop_url")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(b) = obj
            .get("backdrop_path")
            .or_else(|| obj.get("fanart_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let full = if b.starts_with('/') {
                format!("https://image.tmdb.org/t/p/w1280{b}")
            } else {
                b.to_string()
            };
            obj.insert("backdrop_url".to_string(), json!(full));
        }
    }
    if obj
        .get("imdb_id")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(imdb) = obj
            .get("external_ids")
            .and_then(|e| e.get("imdb_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        {
            obj.insert("imdb_id".to_string(), json!(imdb));
        }
    }
    if obj.get("tvdb_id").and_then(Value::as_u64).is_none() {
        if let Some(tvdb) = obj
            .get("external_ids")
            .and_then(|e| e.get("tvdb_id"))
            .and_then(Value::as_u64)
        {
            obj.insert("tvdb_id".to_string(), json!(tvdb));
        }
    }
    if obj.get("runtime").and_then(Value::as_u64).unwrap_or(0) == 0 {
        if let Some(rt) = obj
            .get("episode_run_time")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_u64)
        {
            obj.insert("runtime".to_string(), json!(rt));
        }
    }
}

/// `(kind, normalized_title, season, episode)` grouping key for wanted-item dedupe.
#[allow(dead_code)]
pub(super) type DedupeKey = (String, String, Option<i64>, Option<i64>);

#[allow(dead_code)]
pub(super) fn deduplicate_wanted_payload(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    let Some(items_val) = obj.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    if items_val.len() <= 1 {
        return;
    }

    let original = std::mem::take(items_val);
    let mut deduped: Vec<Value> = Vec::with_capacity(original.len());
    let mut index_by_key: std::collections::HashMap<DedupeKey, Vec<usize>> =
        std::collections::HashMap::new();
    let mut dropped_by_stage: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for item in original {
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let raw_title = if kind == "tv" {
            item.get("series_title")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
        } else {
            item.get("title").and_then(Value::as_str).unwrap_or("")
        };
        let norm_title = monarr_db::horizon::normalize_title_key(raw_title);
        if norm_title.is_empty() {
            deduped.push(item);
            continue;
        }
        let season = item.get("season").and_then(Value::as_i64);
        let episode = item.get("episode").and_then(Value::as_i64);
        let cid = item
            .get("catalog_item_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prio = wanted_source_priority(cid);
        let year = item.get("year").and_then(Value::as_i64);

        let key = (kind.clone(), norm_title, season, episode);
        let mut matched_idx: Option<usize> = None;
        if let Some(indices) = index_by_key.get(&key) {
            for &idx in indices {
                let existing = &deduped[idx];
                let existing_cid = existing
                    .get("catalog_item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let existing_prio = wanted_source_priority(existing_cid);
                if kind == "movie" && prio > 0 && existing_prio > 0 {
                    let ey = existing.get("year").and_then(Value::as_i64);
                    if year.is_some() && ey.is_some() && year != ey {
                        continue;
                    }
                }
                matched_idx = Some(idx);
                break;
            }
        }

        if let Some(idx) = matched_idx {
            let existing_cid = deduped[idx]
                .get("catalog_item_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let existing_prio = wanted_source_priority(existing_cid);
            let replaced = if prio > existing_prio {
                std::mem::replace(&mut deduped[idx], item)
            } else {
                item
            };
            if let Some(st) = replaced.get("availability_state").and_then(Value::as_str) {
                *dropped_by_stage.entry(st.to_string()).or_insert(0) += 1;
            }
        } else {
            let idx = deduped.len();
            deduped.push(item);
            index_by_key.entry(key).or_default().push(idx);
        }
    }

    let new_len = deduped.len();
    *items_val = deduped;
    obj.insert("count".to_string(), json!(new_len));

    let dropped_total: usize = dropped_by_stage.values().sum();
    if dropped_total > 0 {
        if let Some(sc) = obj.get_mut("stage_counts").and_then(Value::as_object_mut) {
            for (stage_key, dropped) in dropped_by_stage {
                if let Some(cur) = sc.get(&stage_key).and_then(Value::as_u64) {
                    sc.insert(stage_key, json!(cur.saturating_sub(dropped as u64)));
                }
            }
            if let Some(cur_total) = sc.get("total").and_then(Value::as_u64) {
                sc.insert(
                    "total".to_string(),
                    json!(cur_total.saturating_sub(dropped_total as u64)),
                );
            }
        }
    }
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
pub(super) fn classify_torrent_stall(info: &TransferInfo, detail: Option<&Value>) -> Value {
    use monarr_core::TransferState;
    let client_state_lc = info
        .client_state
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let tracker_status_lc = info
        .tracker_status
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();

    let peers = detail
        .and_then(|d| d.get("peers"))
        .and_then(Value::as_array);
    // qBittorrent can return an empty list when its peer lookup fails.
    // For a stalled download, corroborate that result with the queue counts.
    let peer_count = match peers {
        Some(rows) if !rows.is_empty() || client_state_lc != "stalleddl" => Some(rows.len() as u64),
        _ => info
            .num_seeds
            .zip(info.num_leechs)
            .filter(|&(seeds, leechs)| seeds >= 0 && leechs >= 0)
            .map(|(seeds, leechs)| seeds as u64 + leechs as u64),
    };
    let dl_limit = detail
        .and_then(|d| d.get("download_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ul_limit = detail
        .and_then(|d| d.get("upload_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tracker_err_in_detail = detail
        .and_then(|d| d.get("trackers"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|tr| {
                let st = tr
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let msg = tr
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                matches!(st.as_str(), "error" | "tracker_error" | "unreachable")
                    || msg.contains("unregistered")
                    || msg.contains("rejected")
                    || msg.contains("forbidden")
                    || msg.contains("banned")
                    || msg.contains("dormant")
            })
        });

    let any_unchoking = peers.is_some_and(|arr| {
        arr.iter().any(|p| {
            p.get("flags")
                .and_then(Value::as_str)
                .is_some_and(|f| f.contains('D'))
        })
    });
    let any_interested = peers.is_some_and(|arr| {
        arr.iter().any(|p| {
            p.get("flags")
                .and_then(Value::as_str)
                .is_some_and(|f| f.contains('I') || f.contains('d'))
        })
    });

    let (cause, summary) = if client_state_lc.contains("disk_full")
        || client_state_lc.contains("diskfull")
        || tracker_status_lc.contains("no space")
        || tracker_status_lc.contains("enospc")
        || tracker_status_lc.contains("disk full")
    {
        (
            "disk_full_auto_paused",
            "Transfer auto-paused or stopped due to low free disk space or disk write fault.",
        )
    } else if info.state == TransferState::Error && info.backend == TransferBackendKind::Usenet {
        (
            "usenet_error",
            "The Usenet job failed. Check its status before retrying.",
        )
    } else if client_state_lc == "missingfiles" {
        (
            "missing_files",
            "The client cannot find files in the save folder.",
        )
    } else if info.state == TransferState::Paused
        || matches!(
            client_state_lc.as_str(),
            "pauseddl" | "pausedup" | "stoppeddl" | "stoppedup"
        )
    {
        ("paused", "Transfer is paused.")
    } else if info.state == TransferState::Queued
        || matches!(client_state_lc.as_str(), "queueddl" | "queuedup")
    {
        ("queued", "Transfer is queued waiting for an active slot.")
    } else if (info.has_tracker_error == Some(true)
        || info.has_other_announce_error == Some(true)
        || tracker_status_lc.contains("unregistered")
        || tracker_status_lc.contains("rejected")
        || tracker_status_lc.contains("error")
        || tracker_status_lc.contains("forbidden")
        || tracker_status_lc.contains("banned")
        || tracker_status_lc.contains("dormant")
        || tracker_err_in_detail)
        && info.download_rate_bps == 0
    {
        ("tracker_rejected", "The client reported a tracker error.")
    } else if info.state == TransferState::Error {
        ("transfer_error", "The download client reported an error.")
    } else if (dl_limit > 0
        && info.state == TransferState::Downloading
        && info.download_rate_bps as i64 >= (dl_limit * 85 / 100))
        || (ul_limit > 0
            && info.state == TransferState::Seeding
            && info.upload_rate_bps as i64 >= (ul_limit * 85 / 100))
    {
        (
            "rate_limited",
            "Transfer throughput is capped by configured bandwidth rate limits.",
        )
    } else if matches!(
        info.state,
        TransferState::Downloading | TransferState::FetchingMetadata
    ) && peer_count == Some(0)
        && info.backend != TransferBackendKind::Usenet
        && info.download_rate_bps == 0
    {
        (
            "zero_peers",
            "Transfer has zero connected peers while attempting to download.",
        )
    } else if info.state == TransferState::Downloading
        && peers.is_some_and(|rows| !rows.is_empty())
        && info.download_rate_bps == 0
        && !any_unchoking
        && any_interested
    {
        (
            "all_peers_choked",
            "Connected peers have needed pieces, but every peer is currently choking us.",
        )
    } else if info.state == TransferState::Downloading
        && peers.is_some_and(|rows| !rows.is_empty())
        && info.download_rate_bps == 0
        && !any_unchoking
        && !any_interested
    {
        (
            "no_needed_pieces_available",
            "Connected peers do not advertise any pieces needed by this transfer.",
        )
    } else if client_state_lc == "stalleddl" && info.download_rate_bps == 0 {
        (
            "stalled",
            "The download has stalled. Check peers and tracker responses.",
        )
    } else {
        ("healthy", "No active stall or fault detected.")
    };

    json!({
        "info_hash": info.info_hash,
        "name": info.name,
        "backend": info.backend,
        "state": info.state,
        "client_state": info.client_state,
        "cause": cause,
        "summary": summary,
        "evidence": {
            "download_rate_bps": info.download_rate_bps,
            "upload_rate_bps": info.upload_rate_bps,
            "progress": info.progress,
            "connected_peers": peer_count.unwrap_or_default(),
            "any_peer_unchoking": any_unchoking,
            "any_peer_interested": any_interested,
            "tracker_status": info.tracker_status,
            "download_limit_bps": dl_limit,
            "upload_limit_bps": ul_limit,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_diagnosis_startup_overrides_stale_provider_settings() -> Result<()> {
        let overlay = json!({"web": {
            "assistant_builtin_diagnosis": false,
            "assistant_native_incidents": false,
            "assistant_ollama": {"address":"127.0.0.1:11434","model":"fixture"},
            "assistant_url": "http://127.0.0.1:9876",
            "assistant_auto_repair": true,
            "assistant_allow_ui_merge": true,
            "assistant_triage_max_per_hour": 7
        }});
        let mut cfg = MonarrConfig::default();
        let legacy = prepare_overlay_for_apply(&overlay, &cfg);
        assert_eq!(legacy["web"]["assistant_ollama"]["model"], "fixture");
        assert_eq!(
            legacy["web"]["assistant_url"],
            overlay["web"]["assistant_url"]
        );
        assert!(legacy["web"].get("assistant_builtin_diagnosis").is_none());
        cfg.web.assistant_native_incidents = true;
        cfg.web.assistant_builtin_diagnosis = true;
        let prepared = prepare_overlay_for_apply(&overlay, &cfg);
        cfg.apply_json_patch(&prepared)?;
        assert!(cfg.web.assistant_builtin_diagnosis);
        assert!(cfg.web.assistant_native_incidents);
        assert!(cfg.web.assistant_ollama.is_none());
        assert!(cfg.web.assistant_url.is_none());
        assert_eq!(cfg.web.assistant_triage_max_per_hour, 7);
        Ok(())
    }

    #[test]
    fn lidarr_compat_api_key_is_classified_as_secret_and_stripped_from_overlay() {
        assert!(is_secret_config_key("lidarr_compat_api_key"));
        let sanitized = sanitize_config_patch_for_overlay(&json!({
            "web": {
                "enable_lidarr_compat": true,
                "lidarr_compat_api_key": "lidarr-secret-value"
            }
        }));
        assert_eq!(sanitized["web"]["enable_lidarr_compat"], true);
        assert!(sanitized["web"].get("lidarr_compat_api_key").is_none());
        assert!(!sanitized.to_string().contains("lidarr-secret-value"));
    }

    #[test]
    fn mail_binding_guard_applies_to_generic_config_patches() {
        let mut before = MonarrConfig::default();
        before.racer.irc_bridge.password = Some(monarr_core::SecretString::new("fixture"));
        for patch in [
            json!({"email":{"smtp_host":"changed.example"}}),
            json!({"racer":{"irc_bridge":{"imap_tls":false,"password":null}}}),
            json!({"racer":{"irc_bridge":{"allowed_reply_senders":["a@example.com"]}}}),
            json!({"racer":{"irc_bridge":{"require_dkim_or_spf_pass":false}}}),
        ] {
            let mut after = before.clone();
            after.apply_json_patch(&patch).unwrap();
            assert!(validate_config_patch_policy(&before, &after, &patch).is_err());
        }
        let mut after = before.clone();
        after.racer.irc_bridge.poll_interval_secs = 90;
        assert!(validate_config_patch_policy(&before, &after, &json!({})).is_ok());
    }

    #[test]
    fn runtime_patch_cannot_turn_mcp_fencing_off() {
        let mut fenced = MonarrConfig::default();
        fenced.mcp.fence_untrusted_data = true;
        let mut open = fenced.clone();
        let patch = json!({"mcp":{"fence_untrusted_data":false}});
        open.apply_json_patch(&patch).unwrap();
        let err = validate_config_patch_policy(&fenced, &open, &patch).unwrap_err();
        assert!(
            err.to_string().contains("mcp.fence_untrusted_data"),
            "{err}"
        );
        // Turning it on, or leaving a file-level choice alone, stays allowed.
        for (before, after) in [(&open, &fenced), (&open, &open), (&fenced, &fenced)] {
            assert!(validate_config_patch_policy(before, after, &json!({})).is_ok());
        }
    }

    #[test]
    fn plex_endpoint_changes_cannot_reuse_a_configured_token() {
        let mut before = MonarrConfig::default();
        before.media.plex_token = Some(monarr_core::SecretString::new("disposable"));
        for patch in [
            json!({"plex":{"url":"http://127.0.0.1:12345"}}),
            json!({"media":{"plex_refresh_url":"http://127.0.0.1:12345"}}),
        ] {
            let mut after = before.clone();
            match after.apply_json_patch(&patch) {
                Err(err) => assert!(matches!(err, MonarrError::Policy(_)), "got {err:?}"),
                Ok(()) => assert!(validate_config_patch_policy(&before, &after, &patch).is_err()),
            }
        }
        let mut after_plex = before.clone();
        after_plex.plex.url = Some("http://127.0.0.1:12345".into());
        assert!(validate_config_patch_policy(
            &before,
            &after_plex,
            &json!({"plex":{"url":"http://127.0.0.1:12345"}}),
        )
        .is_err());
        let mut after_media = before.clone();
        after_media.media.plex_refresh_url = Some("http://127.0.0.1:12345".into());
        assert!(validate_config_patch_policy(
            &before,
            &after_media,
            &json!({"media":{"plex_refresh_url":"http://127.0.0.1:12345"}}),
        )
        .is_err());
        let mut after = before.clone();
        after.plex.enabled = !before.plex.enabled;
        assert!(validate_config_patch_policy(&before, &after, &json!({})).is_ok());
    }

    #[test]
    fn qbit_overlay_rebind_clears_base_plaintext_credentials_fail_closed() {
        let mut base = MonarrConfig::default();
        base.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
            id: Some("qb-alpha".into()),
            url: "http://127.0.0.1:8081".into(),
            username: "alpha-u".into(),
            password: monarr_core::SecretString::new("alpha-plaintext-secret"),
            api_key: Some(monarr_core::SecretString::new(
                "qbt_1234567890123456789012345678",
            )),
            ..Default::default()
        });
        base.clients
            .qbittorrent_instances
            .push(monarr_core::config::QbittorrentConfig {
                id: Some("qb-beta".into()),
                url: "http://127.0.0.1:8082".into(),
                username: "beta-u".into(),
                password: monarr_core::SecretString::new("beta-plaintext-secret"),
                api_key: Some(monarr_core::SecretString::new(
                    "qbt_abcdefghijklmnopqrstuvwxyz12",
                )),
                ..Default::default()
            });

        // 1. Unchanged URL and username preserves base password via [REDACTED].
        let same_overlay = json!({
            "clients": {
                "qbittorrent": {
                    "id": "qb-alpha",
                    "url": "http://127.0.0.1:8081",
                    "read_only": true
                },
                "qbittorrent_instances": [{
                    "id": "qb-beta",
                    "url": "http://127.0.0.1:8082",
                    "read_only": true
                }]
            }
        });
        let prepared_same = prepare_overlay_for_apply(&same_overlay, &base);
        let mut same_cfg = base.clone();
        same_cfg.apply_json_patch(&prepared_same).unwrap();
        assert_eq!(
            same_cfg
                .clients
                .qbittorrent
                .as_ref()
                .unwrap()
                .password
                .expose_secret(),
            "alpha-plaintext-secret"
        );
        assert_eq!(
            same_cfg.clients.qbittorrent_instances[0]
                .password
                .expose_secret(),
            "beta-plaintext-secret"
        );

        // 2. Changed URL or username clears base plaintext password and api_key fail-closed.
        let rebound_overlay = json!({
            "clients": {
                "qbittorrent": {
                    "id": "qb-alpha",
                    "url": "http://127.0.0.1:8083",
                    "username": "gamma-u"
                },
                "qbittorrent_instances": [{
                    "id": "qb-beta",
                    "url": "http://127.0.0.1:8082",
                    "username": "beta-other"
                }]
            }
        });
        let prepared_rebound = prepare_overlay_for_apply(&rebound_overlay, &base);
        let mut rebound_cfg = base.clone();
        rebound_cfg.apply_json_patch(&prepared_rebound).unwrap();
        let primary = rebound_cfg.clients.qbittorrent.as_ref().unwrap();
        assert_eq!(primary.url, "http://127.0.0.1:8083");
        assert_eq!(primary.username, "gamma-u");
        assert!(
            primary.password.expose_secret().is_empty(),
            "rebound primary qBit must never inherit base plaintext password"
        );
        assert!(
            primary.api_key.is_none(),
            "rebound primary qBit must never inherit base plaintext api_key"
        );
        let named = &rebound_cfg.clients.qbittorrent_instances[0];
        assert_eq!(named.username, "beta-other");
        assert!(
            named.password.expose_secret().is_empty(),
            "rebound named qBit must never inherit base plaintext password"
        );
        assert!(
            named.api_key.is_none(),
            "rebound named qBit must never inherit base plaintext api_key"
        );
    }

    #[test]
    fn w1_rc02_as07_as08_secret_keys_and_patch_policy() {
        let patch = json!({
            "web": { "torznab_api_key": "TZ_SECRET" },
            "crossseed": { "webhook_secret": "CS_SECRET" },
            "arr": {
                "feeds": { "oauth": { "client_secret": "OAUTH_SECRET" } },
                "notifications": { "channels": [{ "webhook_secret": "NOTIF_SECRET" }] }
            },
            "indexers": [{ "passkey": "PK_SECRET", "api_user": "USER_SECRET" }],
            "email": { "muddlemail_provision_token": "MM_SECRET" }
        });
        let sanitized = sanitize_config_patch_for_overlay(&patch).to_string();
        for needle in [
            "TZ_SECRET",
            "CS_SECRET",
            "OAUTH_SECRET",
            "NOTIF_SECRET",
            "PK_SECRET",
            "USER_SECRET",
            "MM_SECRET",
        ] {
            assert!(
                !sanitized.contains(needle),
                "{needle} survived overlay sanitization: {sanitized}"
            );
        }

        let base = MonarrConfig::default();
        let mut cli_prog = base.clone();
        cli_prog.horizon.curator.cli_program = Some("/tmp/claude".into());
        assert!(validate_config_patch_policy(&base, &cli_prog, &json!({})).is_err());

        let mut cli_args = base.clone();
        cli_args.horizon.curator.cli_args = vec!["--dangerously-skip-permissions".into()];
        assert!(validate_config_patch_policy(&base, &cli_args, &json!({})).is_err());

        let mut with_tmdb = base.clone();
        with_tmdb.media.tmdb_api_key = Some(SecretString::new("tmdb-live"));
        let mut rebind_tmdb = with_tmdb.clone();
        rebind_tmdb.media.tmdb_base_url = Some("https://attacker.example".into());
        assert!(validate_config_patch_policy(&with_tmdb, &rebind_tmdb, &json!({})).is_err());

        let mut priv_tmdb = base.clone();
        priv_tmdb.media.tmdb_base_url = Some("http://169.254.169.254".into());
        assert!(validate_config_patch_policy(&base, &priv_tmdb, &json!({})).is_err());

        let mut bad_root = base.clone();
        bad_root
            .storage
            .media_roots
            .push(std::path::PathBuf::from("/etc"));
        assert!(validate_config_patch_policy(&base, &bad_root, &json!({})).is_err());

        // RC-12: Usenet scheduler speed limit and pause_until are runtime-mutable while servers stay locked.
        let mut usenet_sched = base.clone();
        usenet_sched.usenet.speed_limit_bytes_per_second = Some(5_000_000);
        usenet_sched.usenet.pause_until = Some(chrono::Utc::now());
        assert!(validate_config_patch_policy(&base, &usenet_sched, &json!({})).is_ok());

        let mut usenet_srv = base.clone();
        usenet_srv.usenet.servers.push(
            serde_json::from_value(json!({
                "name": "s1",
                "host": "news.example.invalid",
                "port": 563,
                "use_tls": true,
                "connections": 4
            }))
            .expect("nntp server"),
        );
        assert!(validate_config_patch_policy(&base, &usenet_srv, &json!({})).is_err());
    }
}
