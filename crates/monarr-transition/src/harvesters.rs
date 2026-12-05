use crate::discover::infer_app_kind;
use crate::types::{
    AuthHarvestStatus, DiscoveredApp, DiscoverySource, HarvestedDownloadClient,
    HarvestedEcosystemData, HarvestedIndexer, HarvestedIrcNetwork, HarvestedNotification,
    HarvestedRemotePathMapping, HarvestedRetentionRule, HarvestedSecretEntry,
    HarvestedUsenetServer, UpstreamAppKind,
};
use monarr_core::{MonarrError, Result, SecretString};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tempfile::TempDir;

const MAX_SNAPSHOT_DB_BYTES: u64 = 512 * 1024 * 1024;

pub const STRICT_WHITELIST_TRACKERS: &[&str] =
    &["broadcasthe.net", "landof.tv", "passthepopcorn.me"];

pub fn is_strict_whitelist_domain(domain: &str) -> bool {
    let d = domain
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_string();
    !d.is_empty()
        && STRICT_WHITELIST_TRACKERS
            .iter()
            .any(|r| d == *r || d.ends_with(&format!(".{r}")))
}

#[derive(Default)]
pub struct HarvestOutput {
    pub ecosystem: HarvestedEcosystemData,
    pub secrets: Vec<HarvestedSecretEntry>,
    pub warnings: Vec<String>,
}

/// Safely open a read-only SQLite snapshot by copying the database file (and optional `-wal`)
/// into a temporary directory so the live upstream database is never opened or locked.
pub fn open_sqlite_snapshot(src_db: &Path) -> Result<Option<(TempDir, Connection)>> {
    if !src_db.exists() || !src_db.is_file() {
        return Ok(None);
    }
    let meta = std::fs::metadata(src_db)?;
    if meta.len() > MAX_SNAPSHOT_DB_BYTES {
        return Err(MonarrError::Parse(format!(
            "upstream SQLite DB '{}' exceeds 512 MiB snapshot cap",
            src_db.display()
        )));
    }
    let tmp = TempDir::new()?;
    let fname = src_db
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("snapshot.db");
    let dst_db = tmp.path().join(fname);
    std::fs::copy(src_db, &dst_db)?;

    let wal_src = PathBuf::from(format!("{}-wal", src_db.display()));
    if wal_src.exists() && wal_src.is_file() {
        let wal_dst = PathBuf::from(format!("{}-wal", dst_db.display()));
        let _ = std::fs::copy(&wal_src, &wal_dst);
    }

    let conn = Connection::open_with_flags(
        &dst_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MonarrError::Database(format!("snapshot open '{}': {e}", src_db.display())))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| MonarrError::Database(format!("snapshot query_only failed: {e}")))?;
    Ok(Some((tmp, conn)))
}

pub fn harvest_all_apps(apps: &mut Vec<DiscoveredApp>) -> HarvestOutput {
    let mut out = HarvestOutput::default();
    let mut synthesized: Vec<DiscoveredApp> = Vec::new();
    let mut cross_secrets: Vec<CrossSecretHint> = Vec::new();

    for app in apps.iter_mut() {
        match app.kind {
            UpstreamAppKind::Sonarr
            | UpstreamAppKind::Radarr
            | UpstreamAppKind::Prowlarr
            | UpstreamAppKind::Lidarr
            | UpstreamAppKind::Readarr
            | UpstreamAppKind::Chaptarr
            | UpstreamAppKind::Whisparr => harvest_servarr(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Jackett => harvest_jackett(app, &mut out),
            UpstreamAppKind::Bazarr => harvest_bazarr(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Qbittorrent => harvest_qbittorrent(app, &mut out),
            UpstreamAppKind::Transmission => harvest_transmission(app, &mut out),
            UpstreamAppKind::Sabnzbd => harvest_sabnzbd(app, &mut out),
            UpstreamAppKind::Nzbget => harvest_nzbget(app, &mut out),
            UpstreamAppKind::Plex => harvest_plex(app, &mut out),
            UpstreamAppKind::Jellyfin => harvest_jellyfin(app, &mut out),
            UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr => {
                harvest_seerr(app, &mut out, &mut cross_secrets)
            }
            UpstreamAppKind::Autobrr => harvest_autobrr(app, &mut out),
            UpstreamAppKind::CrossSeed => harvest_crossseed(app, &mut out),
            UpstreamAppKind::Recyclarr => harvest_recyclarr(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Kapowarr => harvest_kapowarr(app, &mut out),
            UpstreamAppKind::Maintainerr => harvest_maintainerr(app, &mut out),
            UpstreamAppKind::Tautulli => harvest_tautulli(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Dispatcharr => harvest_dispatcharr_local(app, &mut out),
        }
    }

    // Apply cross-enrichment hints to existing apps or synthesize missing apps
    apply_cross_enrichment(apps, &mut synthesized, &cross_secrets, &mut out);
    apps.extend(synthesized);
    out
}

#[derive(Clone)]
struct CrossSecretHint {
    kind: UpstreamAppKind,
    url: Option<String>,
    username: Option<String>,
    secret_field: String,
    secret_value: Option<SecretString>,
    discovered_from: String,
}

fn push_secret(
    out: &mut HarvestOutput,
    app: &mut DiscoveredApp,
    vault_key: String,
    label: String,
    field: &str,
    plaintext: &str,
) {
    let trimmed = plaintext.trim();
    if trimmed.is_empty() {
        return;
    }
    if !app.vault_slots.contains(&vault_key) {
        app.vault_slots.push(vault_key.clone());
    }
    if !out.secrets.iter().any(|s| s.vault_key == vault_key) {
        out.secrets.push(HarvestedSecretEntry {
            vault_key,
            label,
            app_id: app.id.clone(),
            field: field.to_string(),
            value: SecretString::new(trimmed.to_string()),
        });
    }
}

fn sanitize_slot_fragment(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
            s.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !s.is_empty() {
            s.push('-');
            prev_dash = true;
        }
    }
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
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
                let s = t
                    .decode()
                    .map(|v| v.trim().to_string())
                    .unwrap_or_else(|_| String::from_utf8_lossy(t.as_ref()).trim().to_string());
                return if s.is_empty() { None } else { Some(s) };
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

// ---- 1. Servarr Harvester (Sonarr/Radarr/Prowlarr/Lidarr/Readarr/Chaptarr/Whisparr) ----

fn harvest_servarr(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["api_key".into()],
        };
        return;
    };

    let cfg_xml = dir.join("config.xml");
    if cfg_xml.exists() {
        app.config_file = Some(cfg_xml.clone());
        if let Ok(raw) = std::fs::read_to_string(&cfg_xml) {
            if let Some(port) = extract_xml_tag(&raw, "Port").and_then(|s| s.parse::<u16>().ok()) {
                if app.port.is_none() {
                    app.port = Some(port);
                }
                if app.url.is_none() {
                    app.url = Some(format!("http://127.0.0.1:{port}"));
                }
            }
            if let Some(ub) = extract_xml_tag(&raw, "UrlBase") {
                let clean = format!("/{}", ub.trim_matches('/'));
                if clean != "/" {
                    app.url_base = Some(clean);
                }
            }
            if let Some(inst) = extract_xml_tag(&raw, "InstanceName") {
                app.name = inst;
            }
            if let Some(key) = extract_xml_tag(&raw, "ApiKey") {
                let slot = format!("arr_sync.{}.api_key", sanitize_slot_fragment(&app.id));
                push_secret(
                    out,
                    app,
                    slot,
                    format!("{} API Key", app.name),
                    "api_key",
                    &key,
                );
                // Also reserve compat key slot if Sonarr/Radarr
                if app.kind == UpstreamAppKind::Sonarr {
                    push_secret(
                        out,
                        app,
                        "web.sonarr_compat_api_key".into(),
                        "Sonarr Compat Legacy API Key".into(),
                        "compat_api_key",
                        &key,
                    );
                } else if app.kind == UpstreamAppKind::Radarr {
                    push_secret(
                        out,
                        app,
                        "web.radarr_compat_api_key".into(),
                        "Radarr Compat Legacy API Key".into(),
                        "compat_api_key",
                        &key,
                    );
                }
                app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
            }
        }
    }

    let db_name = match app.kind {
        UpstreamAppKind::Sonarr => "sonarr.db",
        UpstreamAppKind::Radarr => "radarr.db",
        UpstreamAppKind::Prowlarr => "prowlarr.db",
        UpstreamAppKind::Lidarr => "lidarr.db",
        UpstreamAppKind::Readarr => "readarr.db",
        UpstreamAppKind::Chaptarr => "chaptarr.db",
        UpstreamAppKind::Whisparr => "whisparr.db",
        _ => "",
    };
    let db_path = dir.join(db_name);
    if !db_path.exists() {
        if app.vault_slots.is_empty() {
            app.auth_status = AuthHarvestStatus::NeedsManualSecret {
                missing_fields: vec!["api_key".into()],
            };
        }
        return;
    }

    app.db_file = Some(db_path.clone());
    match open_sqlite_snapshot(&db_path) {
        Ok(Some((_tmp, conn))) => {
            harvest_servarr_db(app, &conn, out, cross);
            if app.vault_slots.is_empty() {
                app.auth_status = AuthHarvestStatus::NeedsManualSecret {
                    missing_fields: vec!["api_key".into()],
                };
            }
        }
        Ok(None) => {}
        Err(e) => out.warnings.push(format!("{} DB snapshot: {e}", app.name)),
    }
}

fn harvest_servarr_db(
    app: &mut DiscoveredApp,
    conn: &Connection,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    // RootFolders
    if let Ok(mut stmt) = conn.prepare("SELECT Path FROM RootFolders") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for p in rows.flatten() {
                let pb = PathBuf::from(p);
                if !app.root_folders.contains(&pb) {
                    app.root_folders.push(pb);
                }
            }
        }
    }

    // RemotePathMappings
    if let Ok(mut stmt) = conn.prepare("SELECT Host, RemotePath, LocalPath FROM RemotePathMappings")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (host, remote, local) in rows.flatten() {
                out.ecosystem
                    .remote_path_mappings
                    .push(HarvestedRemotePathMapping {
                        source_app_id: app.id.clone(),
                        host,
                        remote_path: PathBuf::from(remote),
                        local_path: PathBuf::from(local),
                    });
            }
        }
    }

    // Catalog item count estimate
    let catalog_tables = match app.kind {
        UpstreamAppKind::Sonarr => &["Series"][..],
        UpstreamAppKind::Radarr => &["Movies"][..],
        UpstreamAppKind::Lidarr => &["Artists"][..],
        UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr => &["Books", "Authors"][..],
        UpstreamAppKind::Whisparr => &["Movies", "Series"][..],
        _ => &[][..],
    };
    for tbl in catalog_tables {
        let q = format!("SELECT COUNT(*) FROM {tbl}");
        if let Ok(cnt) = conn.query_row(&q, [], |r| r.get::<_, i64>(0)) {
            out.ecosystem.estimated_catalog_items += usize::try_from(cnt).unwrap_or(0);
            app.metadata.insert(
                format!("db_{}_count", tbl.to_ascii_lowercase()),
                Value::from(cnt),
            );
        }
    }
    if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM QualityProfiles", [], |r| {
        r.get::<_, i64>(0)
    }) {
        out.ecosystem.quality_profile_count += usize::try_from(cnt).unwrap_or(0);
    }
    if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM CustomFormats", [], |r| {
        r.get::<_, i64>(0)
    }) {
        out.ecosystem.custom_format_count += usize::try_from(cnt).unwrap_or(0);
    }

    // Indexers (unredacted Settings JSON!)
    if let Ok(mut stmt) =
        conn.prepare("SELECT Id, Name, Implementation, Settings, Enable, Priority FROM Indexers")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4).unwrap_or(1) != 0,
                r.get::<_, i32>(5).unwrap_or(25),
            ))
        }) {
            for (idx_id, name, imp, settings_raw, enabled, priority) in rows.flatten() {
                if let Some(hi) = parse_servarr_indexer(
                    app,
                    idx_id,
                    &name,
                    &imp,
                    &settings_raw,
                    enabled,
                    priority,
                    out,
                ) {
                    out.ecosystem.indexers.push(hi);
                }
            }
        }
    }

    // DownloadClients (discovers qBit/Transmission/SABnzbd/NZBGet credentials!)
    if let Ok(mut stmt) =
        conn.prepare("SELECT Name, Implementation, Settings, Enable FROM DownloadClients")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3).unwrap_or(1) != 0,
            ))
        }) {
            for (name, imp, settings_raw, enabled) in rows.flatten() {
                if !enabled {
                    continue;
                }
                let Ok(s) = serde_json::from_str::<Value>(&settings_raw) else {
                    continue;
                };
                let Some(client_kind) = infer_app_kind(&imp).or_else(|| infer_app_kind(&name))
                else {
                    continue;
                };
                let host = json_str(&s, &["host", "Host"]).unwrap_or_else(|| "127.0.0.1".into());
                let port =
                    json_u16(&s, &["port", "Port"]).unwrap_or_else(|| client_kind.default_port());
                let use_ssl = s
                    .get("useSsl")
                    .or_else(|| s.get("UseSsl"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let scheme = if use_ssl { "https" } else { "http" };
                let url_base = json_str(&s, &["urlBase", "UrlBase"])
                    .map(|u| format!("/{}", u.trim_matches('/')))
                    .filter(|u| u != "/");
                let url = format!(
                    "{scheme}://{host}:{port}{}",
                    url_base.as_deref().unwrap_or("")
                );
                let username = json_str(&s, &["username", "Username"]);
                let category = json_str(
                    &s,
                    &[
                        "tvCategory",
                        "movieCategory",
                        "musicCategory",
                        "bookCategory",
                        "category",
                    ],
                );
                let password = json_str(&s, &["password", "Password"]);
                let api_key = json_str(&s, &["apiKey", "ApiKey"]);

                let slot_base = sanitize_slot_fragment(client_kind.as_str());
                let pw_slot = password.as_deref().map(|pw| {
                    let k = format!("clients.{slot_base}.password");
                    push_secret(
                        out,
                        app,
                        k.clone(),
                        format!("{} Password", client_kind.display_name()),
                        "password",
                        pw,
                    );
                    k
                });
                let key_slot = api_key.as_deref().map(|ak| {
                    let k = format!("arr_sync.{slot_base}.api_key");
                    push_secret(
                        out,
                        app,
                        k.clone(),
                        format!("{} API Key", client_kind.display_name()),
                        "api_key",
                        ak,
                    );
                    k
                });

                out.ecosystem
                    .download_clients
                    .push(HarvestedDownloadClient {
                        source_app_id: app.id.clone(),
                        kind: client_kind,
                        name: name.clone(),
                        url: url.clone(),
                        username: username.clone(),
                        category,
                        password_slot: pw_slot,
                        api_key_slot: key_slot,
                    });

                if let Some(secret_val) = password.or(api_key) {
                    let field = if matches!(client_kind, UpstreamAppKind::Sabnzbd) {
                        "api_key"
                    } else {
                        "password"
                    };
                    cross.push(CrossSecretHint {
                        kind: client_kind,
                        url: Some(url),
                        username,
                        secret_field: field.into(),
                        secret_value: Some(SecretString::new(secret_val)),
                        discovered_from: app.id.clone(),
                    });
                }
            }
        }
    }

    // Notifications
    if let Ok(mut stmt) = conn.prepare("SELECT Name, Implementation, Settings FROM Notifications") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (name, imp, settings_raw) in rows.flatten() {
                out.ecosystem.notifications.push(HarvestedNotification {
                    source_app_id: app.id.clone(),
                    name: name.clone(),
                    implementation: imp.clone(),
                    enabled: true,
                });
                if let Ok(s) = serde_json::from_str::<Value>(&settings_raw) {
                    if imp.to_ascii_lowercase().contains("plex") {
                        if let Some(tok) = json_str(&s, &["authToken", "AuthToken"]) {
                            let host = json_str(&s, &["host", "Host"])
                                .unwrap_or_else(|| "127.0.0.1".into());
                            let port = json_u16(&s, &["port", "Port"]).unwrap_or(32400);
                            cross.push(CrossSecretHint {
                                kind: UpstreamAppKind::Plex,
                                url: Some(format!("http://{host}:{port}")),
                                username: None,
                                secret_field: "token".into(),
                                secret_value: Some(SecretString::new(tok)),
                                discovered_from: app.id.clone(),
                            });
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_servarr_indexer(
    app: &mut DiscoveredApp,
    idx_id: i64,
    name: &str,
    imp: &str,
    settings_raw: &str,
    enabled: bool,
    priority: i32,
    out: &mut HarvestOutput,
) -> Option<HarvestedIndexer> {
    let settings: Value = serde_json::from_str(settings_raw).ok()?;
    let base_url = json_str(&settings, &["baseUrl", "BaseUrl", "url", "Url"]).unwrap_or_default();
    let api_path = json_str(&settings, &["apiPath", "ApiPath"]).unwrap_or_default();
    let full_url = if !api_path.is_empty() && !base_url.ends_with(&api_path) && !base_url.is_empty()
    {
        format!(
            "{}/{}",
            base_url.trim_end_matches('/'),
            api_path.trim_start_matches('/')
        )
    } else {
        base_url.clone()
    };

    let mut combined_hint = format!("{name} {imp} {full_url}").to_ascii_lowercase();
    if let Some(extra) = settings.get("extraFields") {
        combined_hint.push(' ');
        combined_hint.push_str(&extra.to_string().to_ascii_lowercase());
    }

    let (kind, preset_id, privacy, default_url, max_qph) =
        detect_native_indexer_type(&combined_hint, imp);
    let effective_url = if full_url.is_empty() {
        default_url.unwrap_or_default()
    } else {
        full_url
    };
    if effective_url.is_empty() {
        return None;
    }

    let tracker_domain = url::Url::parse(&effective_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let strict_wl = tracker_domain
        .as_deref()
        .is_some_and(is_strict_whitelist_domain)
        || kind == "btn_json_rpc"
        || kind == "ptp";

    let slug = sanitize_slot_fragment(&format!("{}-{}-{idx_id}", app.id, name));
    let api_key_val = json_str(&settings, &["apiKey", "ApiKey", "key", "Key"]);
    let api_user_val = json_str(&settings, &["apiUser", "ApiUser", "user", "User"]);
    let passkey_val = json_str(&settings, &["passkey", "Passkey", "torrentPass", "authkey"]);
    let cookie_val = json_str(&settings, &["cookie", "Cookie"]);

    let api_key_slot = api_key_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.api_key");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} API Key"),
            "api_key",
            v,
        );
        slot
    });
    let api_user_slot = api_user_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.api_user");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} API User"),
            "api_user",
            v,
        );
        slot
    });
    let passkey_slot = passkey_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.passkey");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} Passkey"),
            "passkey",
            v,
        );
        slot
    });
    let cookie_slot = cookie_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.cookie");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} Cookie"),
            "cookie",
            v,
        );
        slot
    });

    let cats = settings
        .get("categories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(HarvestedIndexer {
        id: format!("tx-{slug}"),
        source_app_id: app.id.clone(),
        name: name.to_string(),
        implementation: imp.to_string(),
        preset_id: preset_id.map(str::to_string),
        kind: kind.to_string(),
        url: effective_url,
        privacy: privacy.to_string(),
        enabled,
        priority,
        categories: cats,
        tracker_domain,
        strict_whitelist: strict_wl,
        max_queries_per_hour: max_qph,
        api_key_slot,
        api_user_slot,
        passkey_slot,
        cookie_slot,
        extra_params: BTreeMap::new(),
    })
}

fn detect_native_indexer_type(
    hint: &str,
    imp: &str,
) -> (
    &'static str,
    Option<&'static str>,
    &'static str,
    Option<String>,
    Option<u32>,
) {
    if hint.contains("broadcasthe") || hint.contains("btn") {
        return (
            "btn_json_rpc",
            Some("btn"),
            "private",
            Some("https://api.broadcasthe.net/".into()),
            Some(150),
        );
    }
    if hint.contains("passthepopcorn") || hint.contains("ptp") {
        return (
            "ptp",
            Some("ptp"),
            "private",
            Some("https://passthepopcorn.me".into()),
            Some(150),
        );
    }
    if hint.contains("hdbits") {
        return (
            "hdbits",
            Some("hdbits"),
            "private",
            Some("https://hdbits.org".into()),
            None,
        );
    }
    if hint.contains("beyond-hd") || hint.contains("beyondhd") {
        return (
            "beyond_hd",
            Some("bhd"),
            "private",
            Some("https://beyond-hd.me".into()),
            None,
        );
    }
    if hint.contains("filelist") {
        return (
            "file_list",
            Some("filelist"),
            "private",
            Some("https://filelist.io".into()),
            None,
        );
    }
    if hint.contains("avistaz") || hint.contains("cinemaz") || hint.contains("exoticaz") {
        return ("avistaz", Some("avistaz"), "private", None, None);
    }
    if hint.contains("nyaa") {
        return (
            "nyaa",
            Some("nyaa"),
            "public",
            Some("https://nyaa.si".into()),
            None,
        );
    }
    if imp.to_ascii_lowercase().contains("newznab") {
        return ("newznab", None, "private", None, None);
    }
    ("torznab", Some("torznab-generic"), "private", None, None)
}

// ---- 2. Jackett ----

fn harvest_jackett(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["api_key".into()],
        };
        return;
    };
    let srv_cfg = dir.join("ServerConfig.json");
    if srv_cfg.exists() {
        app.config_file = Some(srv_cfg.clone());
        if let Ok(raw) = std::fs::read_to_string(&srv_cfg) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(p) = v
                    .get("Port")
                    .and_then(Value::as_u64)
                    .and_then(|n| u16::try_from(n).ok())
                {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
                if let Some(k) = v.get("APIKey").and_then(Value::as_str) {
                    push_secret(
                        out,
                        app,
                        format!("arr_sync.{}.api_key", sanitize_slot_fragment(&app.id)),
                        "Jackett API Key".into(),
                        "api_key",
                        k,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                }
            }
        }
    }
    let idx_dir = dir.join("Indexers");
    if idx_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&idx_dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().is_some_and(|e| e == "json") {
                    if let Ok(raw) = std::fs::read_to_string(&p) {
                        if let Ok(arr) = serde_json::from_str::<Value>(&raw) {
                            let name = p
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("jackett")
                                .to_string();
                            let slug = sanitize_slot_fragment(&format!("jackett-{name}"));
                            let url = arr
                                .as_array()
                                .and_then(|items| {
                                    items.iter().find_map(|entry| {
                                        if entry.get("id").and_then(Value::as_str)
                                            == Some("sitelink")
                                        {
                                            entry
                                                .get("value")
                                                .and_then(Value::as_str)
                                                .map(ToOwned::to_owned)
                                        } else {
                                            None
                                        }
                                    })
                                })
                                .unwrap_or_default();
                            if !url.is_empty() {
                                let (kind, preset_id, privacy, _, max_qph) =
                                    detect_native_indexer_type(
                                        &format!("{name} {url}").to_ascii_lowercase(),
                                        "Torznab",
                                    );
                                let tracker_domain = url::Url::parse(&url)
                                    .ok()
                                    .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
                                let strict_wl = tracker_domain
                                    .as_deref()
                                    .is_some_and(is_strict_whitelist_domain);
                                out.ecosystem.indexers.push(HarvestedIndexer {
                                    id: format!("tx-{slug}"),
                                    source_app_id: app.id.clone(),
                                    name,
                                    implementation: "Jackett".into(),
                                    preset_id: preset_id.map(str::to_string),
                                    kind: kind.to_string(),
                                    url,
                                    privacy: privacy.to_string(),
                                    enabled: true,
                                    priority: 25,
                                    categories: Vec::new(),
                                    tracker_domain,
                                    strict_whitelist: strict_wl,
                                    max_queries_per_hour: max_qph,
                                    api_key_slot: None,
                                    api_user_slot: None,
                                    passkey_slot: None,
                                    cookie_slot: None,
                                    extra_params: BTreeMap::new(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---- 3. Bazarr ----

fn harvest_bazarr(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg_yaml = [dir.join("config/config.yaml"), dir.join("config.yaml")]
        .into_iter()
        .find(|p| p.exists());
    let Some(cfg_path) = cfg_yaml else {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
        return;
    };
    app.config_file = Some(cfg_path.clone());
    let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
        return;
    };

    // Simple indented key/section scanner for Bazarr config.yaml
    let mut section = String::new();
    let mut sonarr_ip: Option<String> = None;
    let mut sonarr_port: Option<u16> = None;
    let mut sonarr_key: Option<String> = None;
    let mut radarr_ip: Option<String> = None;
    let mut radarr_port: Option<u16> = None;
    let mut radarr_key: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        if indent == 0 && trimmed.ends_with(':') {
            section = trimmed.trim_end_matches(':').to_ascii_lowercase();
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if val.is_empty() {
                continue;
            }
            match (section.as_str(), key.as_str()) {
                ("general", "port") => {
                    if let Ok(p) = val.parse::<u16>() {
                        app.port = Some(p);
                        if app.url.is_none() {
                            app.url = Some(format!("http://127.0.0.1:{p}"));
                        }
                    }
                }
                ("auth", "apikey") => {
                    push_secret(
                        out,
                        app,
                        format!("arr_sync.{}.api_key", sanitize_slot_fragment(&app.id)),
                        "Bazarr API Key".into(),
                        "api_key",
                        &val,
                    );
                }
                ("opensubtitlescom" | "opensubtitles", "password" | "apikey") => {
                    push_secret(
                        out,
                        app,
                        "media.opensubtitles_api_key".into(),
                        "OpenSubtitles API Key".into(),
                        "opensubtitles_api_key",
                        &val,
                    );
                }
                ("sonarr", "ip") => sonarr_ip = Some(val),
                ("sonarr", "port") => sonarr_port = val.parse().ok(),
                ("sonarr", "apikey") => sonarr_key = Some(val),
                ("radarr", "ip") => radarr_ip = Some(val),
                ("radarr", "port") => radarr_port = val.parse().ok(),
                ("radarr", "apikey") => radarr_key = Some(val),
                _ => {}
            }
        } else if let Some(lang) = trimmed.strip_prefix("- ") {
            if section.contains("language") {
                let l = lang.trim().trim_matches('"').trim_matches('\'').to_string();
                if l.len() >= 2 && l.len() <= 5 && !out.ecosystem.subtitle_languages.contains(&l) {
                    out.ecosystem.subtitle_languages.push(l);
                }
            }
        }
    }

    if let Some(k) = sonarr_key {
        cross.push(CrossSecretHint {
            kind: UpstreamAppKind::Sonarr,
            url: Some(format!(
                "http://{}:{}",
                sonarr_ip.as_deref().unwrap_or("127.0.0.1"),
                sonarr_port.unwrap_or(8989)
            )),
            username: None,
            secret_field: "api_key".into(),
            secret_value: Some(SecretString::new(k)),
            discovered_from: app.id.clone(),
        });
    }
    if let Some(k) = radarr_key {
        cross.push(CrossSecretHint {
            kind: UpstreamAppKind::Radarr,
            url: Some(format!(
                "http://{}:{}",
                radarr_ip.as_deref().unwrap_or("127.0.0.1"),
                radarr_port.unwrap_or(7878)
            )),
            username: None,
            secret_field: "api_key".into(),
            secret_value: Some(SecretString::new(k)),
            discovered_from: app.id.clone(),
        });
    }
    app.auth_status = if app.vault_slots.is_empty() {
        AuthHarvestStatus::NoAuthRequired
    } else {
        AuthHarvestStatus::HarvestedFromConfig
    };
}

// ---- 4. qBittorrent ----

fn harvest_qbittorrent(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".into()],
        };
        return;
    };
    let candidates = [
        dir.join("qBittorrent/qBittorrent.conf"),
        dir.join("qBittorrent.conf"),
        dir.join("config/qBittorrent.conf"),
    ];
    if let Some(conf) = candidates.into_iter().find(|p| p.exists()) {
        app.config_file = Some(conf.clone());
        if let Ok(raw) = std::fs::read_to_string(&conf) {
            for line in raw.lines() {
                let t = line.trim();
                if let Some((k, v)) = t.split_once('=') {
                    let key = k.trim();
                    let val = v.trim();
                    match key {
                        "WebUI\\Port" | "WebUIPort" => {
                            if let Ok(p) = val.parse::<u16>() {
                                app.port = Some(p);
                                if app.url.is_none() {
                                    app.url = Some(format!("http://127.0.0.1:{p}"));
                                }
                            }
                        }
                        "WebUI\\Username" => {
                            if !val.is_empty() {
                                app.username = Some(val.to_string());
                            }
                        }
                        "Downloads\\SavePath" | "Session\\DefaultSavePath" => {
                            if !val.is_empty() {
                                let pb = PathBuf::from(val);
                                if !app.download_dirs.contains(&pb) {
                                    app.download_dirs.push(pb);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let cats_candidates = [
        dir.join("qBittorrent/categories.json"),
        dir.join("categories.json"),
    ];
    if let Some(cats_path) = cats_candidates.into_iter().find(|p| p.exists()) {
        if let Ok(raw) = std::fs::read_to_string(&cats_path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                for v in map.values() {
                    if let Some(sp) = v.get("save_path").and_then(Value::as_str) {
                        if !sp.trim().is_empty() {
                            let pb = PathBuf::from(sp);
                            if !app.download_dirs.contains(&pb) {
                                app.download_dirs.push(pb);
                            }
                        }
                    }
                }
            }
        }
    }

    for bt_dir in [dir.join("qBittorrent/BT_backup"), dir.join("BT_backup")] {
        if bt_dir.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&bt_dir) {
                let count = rd
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "torrent"))
                    .count();
                out.ecosystem.qbittorrent_backup_torrents += count;
                app.metadata
                    .insert("bt_backup_torrents".into(), Value::from(count));
            }
        }
    }

    // qBittorrent hashes its password with PBKDF2 in qBittorrent.conf; plaintext comes via cross-enrichment or user prompt
    if app.vault_slots.is_empty() {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".into()],
        };
    }
}

// ---- 5. Transmission ----

fn harvest_transmission(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg = [dir.join("settings.json"), dir.join("config/settings.json")]
        .into_iter()
        .find(|p| p.exists());
    let Some(cfg_path) = cfg else {
        return;
    };
    app.config_file = Some(cfg_path.clone());
    if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(p) = v
                .get("rpc-port")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
            {
                app.port = Some(p);
                if app.url.is_none() {
                    app.url = Some(format!("http://127.0.0.1:{p}"));
                }
            }
            if let Some(dd) = v.get("download-dir").and_then(Value::as_str) {
                let pb = PathBuf::from(dd);
                if !app.download_dirs.contains(&pb) {
                    app.download_dirs.push(pb);
                }
            }
            if let Some(u) = v.get("rpc-username").and_then(Value::as_str) {
                if !u.is_empty() {
                    app.username = Some(u.to_string());
                }
            }
            let auth_req = v
                .get("rpc-authentication-required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(pw) = v.get("rpc-password").and_then(Value::as_str) {
                // Transmission hashes passwords starting with '{' once started; plaintext doesn't start with '{'
                if !pw.is_empty() && !pw.starts_with('{') {
                    push_secret(
                        out,
                        app,
                        "clients.transmission.password".into(),
                        "Transmission RPC Password".into(),
                        "password",
                        pw,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                } else if auth_req {
                    app.auth_status = AuthHarvestStatus::NeedsManualSecret {
                        missing_fields: vec!["password".into()],
                    };
                }
            } else if !auth_req {
                app.auth_status = AuthHarvestStatus::NoAuthRequired;
            }
        }
    }
}

// ---- 6. SABnzbd ----

fn harvest_sabnzbd(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let ini = [dir.join("sabnzbd.ini"), dir.join("config/sabnzbd.ini")]
        .into_iter()
        .find(|p| p.exists());
    let Some(ini_path) = ini else {
        return;
    };
    app.config_file = Some(ini_path.clone());
    let Ok(raw) = std::fs::read_to_string(&ini_path) else {
        return;
    };

    let mut section = String::new();
    let mut sub_section = String::new();
    let mut srv_host: Option<String> = None;
    let mut srv_port: u16 = 563;
    let mut srv_ssl = true;
    let mut srv_user: Option<String> = None;
    let mut srv_pass: Option<String> = None;
    let mut srv_conns: u16 = 8;
    let mut srv_prio: i32 = 0;
    let mut srv_ret: Option<u32> = None;
    let mut srv_enabled = true;

    let flush_server = |srv_name: &str,
                        host: &mut Option<String>,
                        port: &mut u16,
                        ssl: &mut bool,
                        user: &mut Option<String>,
                        pass: &mut Option<String>,
                        conns: &mut u16,
                        prio: &mut i32,
                        ret: &mut Option<u32>,
                        enabled: &mut bool,
                        app: &mut DiscoveredApp,
                        out: &mut HarvestOutput| {
        if let Some(h) = host.take() {
            if *enabled && !h.is_empty() {
                let slot = pass.take().map(|pw| {
                    let k = format!("usenet.{}.password", sanitize_slot_fragment(&h));
                    push_secret(
                        out,
                        app,
                        k.clone(),
                        format!("Usenet ({h}) Password"),
                        "password",
                        &pw,
                    );
                    k
                });
                out.ecosystem.usenet_servers.push(HarvestedUsenetServer {
                    source_app_id: app.id.clone(),
                    name: srv_name.to_string(),
                    host: h,
                    port: *port,
                    tls: *ssl,
                    username: user.take(),
                    connections: *conns,
                    priority: *prio,
                    retention_days: ret.take(),
                    password_slot: slot,
                });
            }
        }
        *port = 563;
        *ssl = true;
        *user = None;
        *pass = None;
        *conns = 8;
        *prio = 0;
        *ret = None;
        *enabled = true;
    };

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with("[[") && t.ends_with("]]") {
            if section == "servers" && !sub_section.is_empty() {
                flush_server(
                    &sub_section,
                    &mut srv_host,
                    &mut srv_port,
                    &mut srv_ssl,
                    &mut srv_user,
                    &mut srv_pass,
                    &mut srv_conns,
                    &mut srv_prio,
                    &mut srv_ret,
                    &mut srv_enabled,
                    app,
                    out,
                );
            }
            sub_section = t.trim_start_matches('[').trim_end_matches(']').to_string();
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            if section == "servers" && !sub_section.is_empty() {
                flush_server(
                    &sub_section,
                    &mut srv_host,
                    &mut srv_port,
                    &mut srv_ssl,
                    &mut srv_user,
                    &mut srv_pass,
                    &mut srv_conns,
                    &mut srv_prio,
                    &mut srv_ret,
                    &mut srv_enabled,
                    app,
                    out,
                );
            }
            section = t.trim_matches(['[', ']']).to_ascii_lowercase();
            sub_section.clear();
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if section == "misc" {
            match key.as_str() {
                "port" => {
                    if let Ok(p) = val.parse::<u16>() {
                        app.port = Some(p);
                        if app.url.is_none() {
                            app.url = Some(format!("http://127.0.0.1:{p}"));
                        }
                    }
                }
                "url_base" if !val.is_empty() => {
                    app.url_base = Some(format!("/{}", val.trim_matches('/')));
                }
                "api_key" if !val.is_empty() => {
                    push_secret(
                        out,
                        app,
                        "arr_sync.sabnzbd.api_key".into(),
                        "SABnzbd API Key".into(),
                        "api_key",
                        val,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                }
                "complete_dir" | "download_dir" if !val.is_empty() => {
                    let pb = PathBuf::from(val);
                    if !app.download_dirs.contains(&pb) {
                        app.download_dirs.push(pb);
                    }
                }
                _ => {}
            }
        } else if section == "servers" && !sub_section.is_empty() {
            match key.as_str() {
                "host" => srv_host = Some(val.to_string()),
                "port" => srv_port = val.parse().unwrap_or(563),
                "ssl" => srv_ssl = val == "1" || val.eq_ignore_ascii_case("true"),
                "username" if !val.is_empty() => srv_user = Some(val.to_string()),
                "password" if !val.is_empty() => srv_pass = Some(val.to_string()),
                "connections" => srv_conns = val.parse().unwrap_or(8),
                "priority" => srv_prio = val.parse().unwrap_or(0),
                "retention" => srv_ret = val.parse().ok(),
                "enable" => srv_enabled = val != "0" && !val.eq_ignore_ascii_case("false"),
                _ => {}
            }
        }
    }
    if section == "servers" && !sub_section.is_empty() {
        flush_server(
            &sub_section,
            &mut srv_host,
            &mut srv_port,
            &mut srv_ssl,
            &mut srv_user,
            &mut srv_pass,
            &mut srv_conns,
            &mut srv_prio,
            &mut srv_ret,
            &mut srv_enabled,
            app,
            out,
        );
    }
}

// ---- 7. NZBGet ----

fn harvest_nzbget(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let conf = [dir.join("nzbget.conf"), dir.join("config/nzbget.conf")]
        .into_iter()
        .find(|p| p.exists());
    let Some(conf_path) = conf else {
        return;
    };
    app.config_file = Some(conf_path.clone());
    let Ok(raw) = std::fs::read_to_string(&conf_path) else {
        return;
    };

    #[derive(Default)]
    struct NzbSrv {
        name: Option<String>,
        host: Option<String>,
        port: Option<u16>,
        tls: bool,
        user: Option<String>,
        pass: Option<String>,
        conns: Option<u16>,
        level: Option<i32>,
        retention: Option<u32>,
        active: Option<bool>,
    }
    let mut servers: BTreeMap<String, NzbSrv> = BTreeMap::new();

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "ControlPort" => {
                if let Ok(p) = val.parse::<u16>() {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
            }
            "ControlUsername" if !val.is_empty() => app.username = Some(val.to_string()),
            "ControlPassword" if !val.is_empty() => {
                push_secret(
                    out,
                    app,
                    "clients.nzbget.password".into(),
                    "NZBGet Control Password".into(),
                    "password",
                    val,
                );
                app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
            }
            "DestDir" if !val.is_empty() => {
                let pb = PathBuf::from(val);
                if !app.download_dirs.contains(&pb) {
                    app.download_dirs.push(pb);
                }
            }
            _ if key.starts_with("Server") => {
                if let Some((prefix, prop)) = key.split_once('.') {
                    let entry = servers.entry(prefix.to_string()).or_default();
                    match prop {
                        "Name" if !val.is_empty() => entry.name = Some(val.to_string()),
                        "Host" if !val.is_empty() => entry.host = Some(val.to_string()),
                        "Port" => entry.port = val.parse().ok(),
                        "Encryption" => entry.tls = val.eq_ignore_ascii_case("yes") || val == "1",
                        "Username" if !val.is_empty() => entry.user = Some(val.to_string()),
                        "Password" if !val.is_empty() => entry.pass = Some(val.to_string()),
                        "Connections" => entry.conns = val.parse().ok(),
                        "Level" => entry.level = val.parse().ok(),
                        "Retention" => entry.retention = val.parse().ok(),
                        "Active" => {
                            entry.active = Some(!val.eq_ignore_ascii_case("no") && val != "0")
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    for (prefix, srv) in servers {
        if srv.active == Some(false) {
            continue;
        }
        let Some(host) = srv.host else {
            continue;
        };
        let slot = srv.pass.map(|pw| {
            let k = format!("usenet.{}.password", sanitize_slot_fragment(&host));
            push_secret(
                out,
                app,
                k.clone(),
                format!("Usenet ({host}) Password"),
                "password",
                &pw,
            );
            k
        });
        out.ecosystem.usenet_servers.push(HarvestedUsenetServer {
            source_app_id: app.id.clone(),
            name: srv.name.unwrap_or(prefix),
            host,
            port: srv.port.unwrap_or(563),
            tls: srv.tls,
            username: srv.user,
            connections: srv.conns.unwrap_or(8),
            priority: srv.level.unwrap_or(0),
            retention_days: srv.retention,
            password_slot: slot,
        });
    }
}

// ---- 8. Plex ----

fn harvest_plex(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["token".into()],
        };
        return;
    };
    let candidates = [
        dir.join("Preferences.xml"),
        dir.join("Library/Application Support/Plex Media Server/Preferences.xml"),
        dir.join("Plex Media Server/Preferences.xml"),
    ];
    let Some(pref) = candidates.into_iter().find(|p| p.exists()) else {
        return;
    };
    app.config_file = Some(pref.clone());
    let Ok(raw) = std::fs::read_to_string(&pref) else {
        return;
    };
    let mut reader = quick_xml::Reader::from_str(&raw);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Empty(e)) | Ok(quick_xml::events::Event::Start(e))
                if e.name().as_ref() == b"Preferences" =>
            {
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_string();
                    let v = String::from_utf8_lossy(&attr.value).to_string();
                    match k.as_str() {
                        "PlexOnlineToken" if !v.trim().is_empty() => {
                            push_secret(
                                out,
                                app,
                                "plex.token".into(),
                                "Plex X-Plex-Token".into(),
                                "token",
                                &v,
                            );
                            app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                        }
                        "FriendlyName" if !v.trim().is_empty() => {
                            app.name = v;
                        }
                        "ManualPortMappingPort" => {
                            if let Ok(p) = v.parse::<u16>() {
                                if app.port.is_none() {
                                    app.port = Some(p);
                                    if app.url.is_none() {
                                        app.url = Some(format!("http://127.0.0.1:{p}"));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if app.url.is_none() {
        app.port = Some(32400);
        app.url = Some("http://127.0.0.1:32400".into());
    }
}

// ---- 9. Jellyfin ----

fn harvest_jellyfin(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let net_xml = [dir.join("config/network.xml"), dir.join("network.xml")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(np) = net_xml {
        app.config_file = Some(np.clone());
        if let Ok(raw) = std::fs::read_to_string(&np) {
            if let Some(p) = extract_xml_tag(&raw, "InternalHttpPort")
                .or_else(|| extract_xml_tag(&raw, "HttpServerPortNumber"))
                .and_then(|s| s.parse::<u16>().ok())
            {
                app.port = Some(p);
                if app.url.is_none() {
                    app.url = Some(format!("http://127.0.0.1:{p}"));
                }
            }
            if let Some(bu) = extract_xml_tag(&raw, "BaseUrl") {
                app.url_base = Some(format!("/{}", bu.trim_matches('/')));
            }
        }
    }
    let db_path = [dir.join("data/jellyfin.db"), dir.join("jellyfin.db")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(dp) = db_path {
        app.db_file = Some(dp.clone());
        if let Ok(Some((_tmp, conn))) = open_sqlite_snapshot(&dp) {
            if let Ok(tok) = conn.query_row(
                "SELECT AccessToken FROM ApiKeys ORDER BY DateCreated DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            ) {
                push_secret(
                    out,
                    app,
                    "jellyfin.api_key".into(),
                    "Jellyfin API Key".into(),
                    "api_key",
                    &tok,
                );
                app.auth_status = AuthHarvestStatus::HarvestedFromDb;
            }
        }
    }
    if app.vault_slots.is_empty() {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

// ---- 10. Overseerr / Jellyseerr / Seerr ----

fn harvest_seerr(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let settings = [dir.join("settings.json"), dir.join("config/settings.json")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(sp) = settings {
        app.config_file = Some(sp.clone());
        if let Ok(raw) = std::fs::read_to_string(&sp) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(ak) = v.pointer("/main/apiKey").and_then(Value::as_str) {
                    push_secret(
                        out,
                        app,
                        format!("arr_sync.{}.api_key", sanitize_slot_fragment(&app.id)),
                        format!("{} API Key", app.name),
                        "api_key",
                        ak,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                }
                if let Some(arr) = v.get("sonarr").and_then(Value::as_array) {
                    for s in arr {
                        if let Some(ak) = s.get("apiKey").and_then(Value::as_str) {
                            let host = s
                                .get("hostname")
                                .and_then(Value::as_str)
                                .unwrap_or("127.0.0.1");
                            let port = s.get("port").and_then(Value::as_u64).unwrap_or(8989);
                            cross.push(CrossSecretHint {
                                kind: UpstreamAppKind::Sonarr,
                                url: Some(format!("http://{host}:{port}")),
                                username: None,
                                secret_field: "api_key".into(),
                                secret_value: Some(SecretString::new(ak.to_string())),
                                discovered_from: app.id.clone(),
                            });
                        }
                    }
                }
                if let Some(arr) = v.get("radarr").and_then(Value::as_array) {
                    for s in arr {
                        if let Some(ak) = s.get("apiKey").and_then(Value::as_str) {
                            let host = s
                                .get("hostname")
                                .and_then(Value::as_str)
                                .unwrap_or("127.0.0.1");
                            let port = s.get("port").and_then(Value::as_u64).unwrap_or(7878);
                            cross.push(CrossSecretHint {
                                kind: UpstreamAppKind::Radarr,
                                url: Some(format!("http://{host}:{port}")),
                                username: None,
                                secret_field: "api_key".into(),
                                secret_value: Some(SecretString::new(ak.to_string())),
                                discovered_from: app.id.clone(),
                            });
                        }
                    }
                }
            }
        }
    }
    let db_path = [dir.join("db/db.sqlite3"), dir.join("db.sqlite3")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(dp) = db_path {
        app.db_file = Some(dp.clone());
        if let Ok(Some((_tmp, conn))) = open_sqlite_snapshot(&dp) {
            if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM media_request", [], |r| {
                r.get::<_, i64>(0)
            }) {
                out.ecosystem.seerr_pending_requests += usize::try_from(cnt).unwrap_or(0);
            }
        }
    }
}

// ---- 11. autobrr ----

fn harvest_autobrr(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg_toml = [dir.join("config.toml"), dir.join("config/config.toml")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(cp) = cfg_toml {
        app.config_file = Some(cp.clone());
        if let Ok(raw) = std::fs::read_to_string(&cp) {
            if let Ok(val) = toml::from_str::<toml::Value>(&raw) {
                if let Some(p) = val
                    .get("port")
                    .and_then(|v| v.as_integer())
                    .and_then(|n| u16::try_from(n).ok())
                {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
            }
        }
    }

    let db_path = [dir.join("autobrr.db"), dir.join("config/autobrr.db")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(dp) = db_path {
        app.db_file = Some(dp.clone());
        if let Ok(Some((_tmp, conn))) = open_sqlite_snapshot(&dp) {
            if let Ok(mut stmt) = conn
                .prepare("SELECT id, name, server, port, tls, nick, pass, enabled FROM irc_network")
            {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4).unwrap_or(1) != 0,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7).unwrap_or(1) != 0,
                    ))
                }) {
                    for (net_id, name, server, port, tls, nick, pass, enabled) in rows.flatten() {
                        let mut channels = Vec::new();
                        if let Ok(mut cstmt) = conn.prepare(
                            "SELECT name FROM irc_channel WHERE network_id = ?1 AND enabled = 1",
                        ) {
                            if let Ok(crows) = cstmt.query_map([net_id], |r| r.get::<_, String>(0))
                            {
                                channels.extend(crows.flatten());
                            }
                        }
                        let slug = sanitize_slot_fragment(&name);
                        let nickserv_slot = pass.as_deref().filter(|p| !p.is_empty()).map(|p| {
                            let k = format!("racer.{slug}.nickserv_password");
                            push_secret(
                                out,
                                app,
                                k.clone(),
                                format!("IRC ({name}) NickServ Password"),
                                "nickserv_password",
                                p,
                            );
                            k
                        });
                        out.ecosystem.irc_networks.push(HarvestedIrcNetwork {
                            source_app_id: app.id.clone(),
                            name,
                            server,
                            port: u16::try_from(port).unwrap_or(6697),
                            tls,
                            nick,
                            channels,
                            enabled,
                            nickserv_password_slot: nickserv_slot,
                            sasl_password_slot: None,
                        });
                        app.auth_status = AuthHarvestStatus::HarvestedFromDb;
                    }
                }
            }
        }
    }
    if app.auth_status != AuthHarvestStatus::HarvestedFromDb {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

// ---- 12. cross-seed (Safe Static Parser — NEVER Executed) ----

fn harvest_crossseed(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg_js = [dir.join("config.js"), dir.join("config/config.js")]
        .into_iter()
        .find(|p| p.exists());
    let Some(js_path) = cfg_js else {
        return;
    };
    app.config_file = Some(js_path.clone());
    let Ok(raw) = std::fs::read_to_string(&js_path) else {
        return;
    };

    for p in extract_js_string_array(&raw, "linkDirs") {
        let pb = PathBuf::from(&p);
        if !out.ecosystem.cross_seed_link_dirs.contains(&pb) {
            out.ecosystem.cross_seed_link_dirs.push(pb.clone());
        }
        if !app.root_folders.contains(&pb) {
            app.root_folders.push(pb);
        }
    }
    for p in extract_js_string_array(&raw, "dataDirs") {
        let pb = PathBuf::from(&p);
        if !out.ecosystem.cross_seed_data_dirs.contains(&pb) {
            out.ecosystem.cross_seed_data_dirs.push(pb.clone());
        }
        if !app.download_dirs.contains(&pb) {
            app.download_dirs.push(pb);
        }
    }
    if let Some(od) = extract_js_string_prop(&raw, "outputDir") {
        out.ecosystem.cross_seed_output_dir = Some(PathBuf::from(od));
    }
    if let Some(api_key) = extract_js_string_prop(&raw, "apiKey") {
        push_secret(
            out,
            app,
            "arr_sync.cross_seed.api_key".into(),
            "cross-seed API Key".into(),
            "api_key",
            &api_key,
        );
        app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
    } else {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

fn extract_js_string_prop(js: &str, key: &str) -> Option<String> {
    let pat = format!(r#"(?m)\b{}\s*:\s*["']([^"']+)["']"#, regex::escape(key));
    let re = Regex::new(&pat).ok()?;
    re.captures(js)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_js_string_array(js: &str, key: &str) -> Vec<String> {
    let pat = format!(r#"(?s)\b{}\s*:\s*\[(.*?)\]"#, regex::escape(key));
    let Ok(re) = Regex::new(&pat) else {
        return Vec::new();
    };
    let Some(body) = re.captures(js).and_then(|c| c.get(1)).map(|m| m.as_str()) else {
        return Vec::new();
    };
    static STR_RE: OnceLock<Regex> = OnceLock::new();
    let str_re = STR_RE.get_or_init(|| Regex::new(r#"["']([^"']+)["']"#).expect("valid regex"));
    str_re
        .captures_iter(body)
        .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

// ---- 13. Recyclarr ----

fn harvest_recyclarr(
    app: &mut DiscoveredApp,
    _out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let yml = [dir.join("recyclarr.yml"), dir.join("config/recyclarr.yml")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(yp) = yml {
        app.config_file = Some(yp.clone());
        if let Ok(raw) = std::fs::read_to_string(&yp) {
            let mut active_kind: Option<UpstreamAppKind> = None;
            let mut cur_url: Option<String> = None;
            for line in raw.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                let indent = line.chars().take_while(|c| *c == ' ').count();
                if indent == 0 {
                    if t.starts_with("sonarr:") {
                        active_kind = Some(UpstreamAppKind::Sonarr);
                    } else if t.starts_with("radarr:") {
                        active_kind = Some(UpstreamAppKind::Radarr);
                    }
                }
                if let Some((k, v)) = t.split_once(':') {
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    match k.trim() {
                        "base_url" if !val.is_empty() => cur_url = Some(val.to_string()),
                        "api_key" if !val.is_empty() && !val.starts_with('!') => {
                            if let Some(kind) = active_kind {
                                cross.push(CrossSecretHint {
                                    kind,
                                    url: cur_url.clone(),
                                    username: None,
                                    secret_field: "api_key".into(),
                                    secret_value: Some(SecretString::new(val.to_string())),
                                    discovered_from: app.id.clone(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    app.auth_status = AuthHarvestStatus::NoAuthRequired;
}

// ---- 14. Kapowarr ----

fn harvest_kapowarr(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let dp = [dir.join("Kapowarr.db"), dir.join("db/Kapowarr.db")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(db_path) = dp {
        app.db_file = Some(db_path.clone());
        if let Ok(Some((_tmp, conn))) = open_sqlite_snapshot(&db_path) {
            if let Ok(ak) =
                conn.query_row("SELECT value FROM config WHERE key = 'api_key'", [], |r| {
                    r.get::<_, String>(0)
                })
            {
                push_secret(
                    out,
                    app,
                    "arr_sync.kapowarr.api_key".into(),
                    "Kapowarr API Key".into(),
                    "api_key",
                    &ak,
                );
                app.auth_status = AuthHarvestStatus::HarvestedFromDb;
            }
            if let Ok(mut stmt) = conn.prepare("SELECT folder FROM root_folders") {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for f in rows.flatten() {
                        let pb = PathBuf::from(f);
                        if !app.root_folders.contains(&pb) {
                            app.root_folders.push(pb);
                        }
                    }
                }
            }
        }
    }
}

// ---- 15. Maintainerr ----

fn harvest_maintainerr(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let dp = [
        dir.join("maintainerr.sqlite"),
        dir.join("data/maintainerr.sqlite"),
    ]
    .into_iter()
    .find(|p| p.exists());
    if let Some(db_path) = dp {
        app.db_file = Some(db_path.clone());
        if let Ok(Some((_tmp, conn))) = open_sqlite_snapshot(&db_path) {
            if let Ok(ak) = conn.query_row("SELECT apikey FROM settings LIMIT 1", [], |r| {
                r.get::<_, String>(0)
            }) {
                push_secret(
                    out,
                    app,
                    "arr_sync.maintainerr.api_key".into(),
                    "Maintainerr API Key".into(),
                    "api_key",
                    &ak,
                );
                app.auth_status = AuthHarvestStatus::HarvestedFromDb;
            }
            if let Ok(mut stmt) = conn.prepare("SELECT name, isActive FROM rule_group") {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1).unwrap_or(1) != 0))
                }) {
                    for (name, enabled) in rows.flatten() {
                        out.ecosystem.retention_rules.push(HarvestedRetentionRule {
                            source_app_id: app.id.clone(),
                            name,
                            media_type: "all".into(),
                            min_unwatched_days: Some(60),
                            enabled,
                        });
                    }
                }
            }
        }
    }
    if app.vault_slots.is_empty() {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

// ---- 16. Tautulli ----

fn harvest_tautulli(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let ini = [dir.join("config.ini"), dir.join("config/config.ini")]
        .into_iter()
        .find(|p| p.exists());
    let Some(ini_path) = ini else {
        return;
    };
    app.config_file = Some(ini_path.clone());
    let Ok(raw) = std::fs::read_to_string(&ini_path) else {
        return;
    };

    let mut pms_ip: Option<String> = None;
    let mut pms_port: u16 = 32400;
    let mut pms_token: Option<String> = None;

    for line in raw.lines() {
        let t = line.trim();
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "api_key" => {
                push_secret(
                    out,
                    app,
                    "arr_sync.tautulli.api_key".into(),
                    "Tautulli API Key".into(),
                    "api_key",
                    val,
                );
                app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
            }
            "http_port" => {
                if let Ok(p) = val.parse::<u16>() {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
            }
            "http_root" => app.url_base = Some(format!("/{}", val.trim_matches('/'))),
            "pms_ip" => pms_ip = Some(val.to_string()),
            "pms_port" => pms_port = val.parse().unwrap_or(32400),
            "pms_token" => pms_token = Some(val.to_string()),
            _ => {}
        }
    }

    if let Some(tok) = pms_token {
        cross.push(CrossSecretHint {
            kind: UpstreamAppKind::Plex,
            url: Some(format!(
                "http://{}:{pms_port}",
                pms_ip.as_deref().unwrap_or("127.0.0.1")
            )),
            username: None,
            secret_field: "token".into(),
            secret_value: Some(SecretString::new(tok)),
            discovered_from: app.id.clone(),
        });
    }
}

// ---- Cross-Enrichment ----

fn apply_cross_enrichment(
    apps: &mut [DiscoveredApp],
    synthesized: &mut Vec<DiscoveredApp>,
    hints: &[CrossSecretHint],
    out: &mut HarvestOutput,
) {
    let mut existing_kinds: BTreeSet<UpstreamAppKind> = apps.iter().map(|a| a.kind).collect();

    for hint in hints {
        if let Some(target) = apps.iter_mut().find(|a| a.kind == hint.kind) {
            if !target.sources.contains(&DiscoverySource::CrossEnriched) {
                target.sources.push(DiscoverySource::CrossEnriched);
            }
            if target.url.is_none() {
                target.url = hint.url.clone();
            }
            if target.username.is_none() {
                target.username = hint.username.clone();
            }
            if let Some(ref sv) = hint.secret_value {
                let slot = canonical_slot_for(hint.kind, &target.id, &hint.secret_field);
                push_secret(
                    out,
                    target,
                    slot,
                    format!("{} {}", target.name, hint.secret_field),
                    &hint.secret_field,
                    sv.expose_secret(),
                );
                target.auth_status = AuthHarvestStatus::HarvestedFromDb;
            }
        } else if !existing_kinds.contains(&hint.kind) {
            existing_kinds.insert(hint.kind);
            let mut app = DiscoveredApp {
                id: hint.kind.as_str().to_string(),
                kind: hint.kind,
                name: hint.kind.display_name().to_string(),
                family: hint.kind.family(),
                sources: vec![DiscoverySource::CrossEnriched],
                url: hint.url.clone(),
                url_base: None,
                port: hint
                    .url
                    .as_deref()
                    .and_then(|u| url::Url::parse(u).ok())
                    .and_then(|u| u.port_or_known_default()),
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
                username: hint.username.clone(),
                vault_slots: Vec::new(),
                auth_status: AuthHarvestStatus::HarvestedFromDb,
                recommended_modules: hint.kind.recommended_modules().to_vec(),
                notes: vec![format!("Synthesized via {}", hint.discovered_from)],
                metadata: BTreeMap::new(),
            };
            if let Some(ref sv) = hint.secret_value {
                let slot = canonical_slot_for(hint.kind, &app.id, &hint.secret_field);
                let label = format!("{} {}", app.name, hint.secret_field);
                push_secret(
                    out,
                    &mut app,
                    slot,
                    label,
                    &hint.secret_field,
                    sv.expose_secret(),
                );
            }
            synthesized.push(app);
        }
    }
}

fn canonical_slot_for(kind: UpstreamAppKind, app_id: &str, field: &str) -> String {
    match (kind, field) {
        (UpstreamAppKind::Plex, "token") => "plex.token".into(),
        (UpstreamAppKind::Qbittorrent, "password") => "clients.qbittorrent.password".into(),
        (UpstreamAppKind::Transmission, "password") => "clients.transmission.password".into(),
        (UpstreamAppKind::Sonarr, "api_key") => {
            format!("arr_sync.{}.api_key", sanitize_slot_fragment(app_id))
        }
        (UpstreamAppKind::Radarr, "api_key") => {
            format!("arr_sync.{}.api_key", sanitize_slot_fragment(app_id))
        }
        _ => format!(
            "arr_sync.{}.{}",
            sanitize_slot_fragment(app_id),
            sanitize_slot_fragment(field)
        ),
    }
}

fn json_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn json_u16(v: &Value, keys: &[&str]) -> Option<u16> {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(Value::as_u64) {
            if let Ok(p) = u16::try_from(n) {
                return Some(p);
            }
        }
    }
    None
}

fn harvest_dispatcharr_local(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    // Check optional local `.env` / `config.json` in Dispatcharr config_dir for an API token or
    // credentials; full M3U/channel/group/EPG import is executed via `harvest_dispatcharr_api`.
    let mut harvested_any = false;
    if let Some(ref cfg_dir) = app.config_dir.clone() {
        let env_path = cfg_dir.join(".env");
        if let Ok(raw) = std::fs::read_to_string(&env_path) {
            for line in raw.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let key = k.trim();
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    if val.is_empty() {
                        continue;
                    }
                    if key.eq_ignore_ascii_case("DISPATCHARR_API_TOKEN")
                        || key.eq_ignore_ascii_case("DISPATCHARR_TOKEN")
                    {
                        let slot = format!(
                            "dispatcharr.{}.bearer_token",
                            sanitize_slot_fragment(&app.id)
                        );
                        push_secret(
                            out,
                            app,
                            slot,
                            format!("{} API Token", app.name),
                            "bearer_token",
                            val,
                        );
                        harvested_any = true;
                    }
                }
            }
        }
    }

    if harvested_any {
        app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
    } else if matches!(app.auth_status, AuthHarvestStatus::NoAuthRequired) {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".to_string()],
        };
    }
    app.notes.push(
        "Use Dispatcharr API harvester (/api/accounts/token/, /api/m3u/accounts/, /api/channels/groups/, /api/channels/channels/, /api/epg/sources/) to import sources, channels, and EPG into Monarr Live TV."
            .to_string(),
    );
}
