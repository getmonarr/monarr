//! Catalog presentation and last-test evidence. Never send saved values, provider
//! payloads or the private version tags to clients.
use super::*;
use ring::hmac;
use std::collections::{HashMap, HashSet};

const CHECKS_KEY: &str = "vault:checks:v1";
pub(super) const OS_KEY: &str = "media.opensubtitles_api_key";
pub(super) const OS_USER: &str = "media.opensubtitles_username";
pub(super) const OS_PASS: &str = "media.opensubtitles_password";
const SUBDL: &str = "media.subdl_api_key";

fn companion(key: &str) -> Option<&'static str> {
    match key {
        OS_USER => Some(OS_PASS),
        OS_PASS => Some(OS_USER),
        "ptp.api_user" => Some("ptp.api_key"),
        "ptp.api_key" => Some("ptp.api_user"),
        "hdbits.username" => Some("hdbits.passkey"),
        "hdbits.passkey" => Some("hdbits.username"),
        "filelist.username" => Some("filelist.passkey"),
        "filelist.passkey" => Some("filelist.username"),
        _ => None,
    }
}

fn is_retired_prowlarr_key(key: &str) -> bool {
    key == "prowlarr.api_key" || key.starts_with("arr_sync.prowlarr.")
}

fn is_removable_entry(key: &str, updated_at: Option<&str>) -> bool {
    updated_at.is_some() && key != "artwork.hmac_secret" && key != "web.auth_token"
}

fn manage_mode(key: &str) -> &'static str {
    if is_retired_prowlarr_key(key) {
        "retired"
    } else if key.starts_with("youtube.oauth.") {
        "oauth_managed"
    } else if key == "plex.token" {
        "oauth_or_token"
    } else if key.ends_with(".passkey") {
        "passkey_import"
    } else if key.starts_with("livetv.source.")
        || key.starts_with("irc.")
        || key.starts_with("racer.")
        || key.starts_with("email.")
        || key.starts_with("clients.")
        || key.starts_with("indexer.")
        || key.starts_with("native_idx.")
        || key.starts_with("notif.")
        || key.starts_with("notifications.")
        || key.starts_with("notifiarr.")
    {
        "settings_managed"
    } else {
        "vault_direct"
    }
}

fn manage_route(key: &str) -> &'static str {
    if is_retired_prowlarr_key(key) {
        "/settings/vault"
    } else if key.starts_with("youtube.oauth.") {
        "/library/youtube"
    } else if key == "plex.token" {
        "/ops/plex"
    } else if key.starts_with("livetv.") {
        "/ops/livetv"
    } else if key.starts_with("irc.") || key.starts_with("racer.") {
        "/ops/automation"
    } else if key.ends_with(".passkey")
        || key.starts_with("btn.")
        || key.starts_with("ptp.")
        || key.starts_with("bhd.")
        || key.starts_with("hdbits.")
        || key.starts_with("filelist.")
        || key.starts_with("indexer.")
        || key.starts_with("native_idx.")
    {
        "/settings/indexers"
    } else if key.starts_with("media.") || key == "policy.github_token" {
        "/settings/profiles"
    } else if key.starts_with("email.")
        || key.starts_with("notif.")
        || key.starts_with("notifications.")
        || key.starts_with("notifiarr.")
    {
        "/settings/notifications"
    } else if key.starts_with("clients.") || key.starts_with("qbit.") || key.starts_with("usenet.")
    {
        "/settings/setup"
    } else if key.starts_with("web.") || key.starts_with("mcp.") {
        "/settings/system"
    } else {
        "/settings/vault"
    }
}

fn optional_detail<'a>(key: &str, description: &'a str) -> &'a str {
    match key {
        OS_KEY => "Add a free or paid application key. VIP membership is separate.",
        "bhd.rss_key" => "Only used for RSS downloads.",
        "policy.github_token" => "Raises the rate limit for guide updates.",
        "web.seerr_compat_api_key" => "Uses the web token unless you add a separate key.",
        _ if !description.trim().is_empty() => description,
        _ => "Optional credential slot.",
    }
}

fn check_kind(key: &str) -> &'static str {
    match key {
        k if is_retired_prowlarr_key(k) => "local",
        "email.password"
        | "email.muddlemail_provision_token"
        | "racer.irc_bridge.password"
        | "web.auth_token"
        | "mcp.auth_token"
        | "web.seerr_compat_api_key"
        | "web.usenet_compat.api_key"
        | "web.sonarr_compat_api_key"
        | "web.radarr_compat_api_key"
        | "web.lidarr_compat_api_key" => "runtime",
        k if k.starts_with("clients.qbittorrent.")
            && (k.ends_with(".password") || k.ends_with(".api_key")) =>
        {
            "service"
        }
        k if lookup_known_secret(k).is_some_and(|s| s.verifies_live) => "service",
        _ => "local",
    }
}

fn service_field<'a>(key: &str, label: &'a str) -> (&'static str, &'static str, &'a str) {
    match key {
        OS_KEY => ("OpenSubtitles", "Subtitles", "Application API key"),
        OS_USER => ("OpenSubtitles", "Subtitles", "Account username"),
        OS_PASS => ("OpenSubtitles", "Subtitles", "Account password"),
        SUBDL => ("SubDL", "Subtitles", "API key"),
        "media.addic7ed_username" => ("Addic7ed", "Subtitles", "Username"),
        "media.addic7ed_password" => ("Addic7ed", "Subtitles", "Password"),
        "media.podnapisi_username" => ("Podnapisi", "Subtitles", "Username"),
        "media.podnapisi_password" => ("Podnapisi", "Subtitles", "Password"),
        "media.tmdb_api_key" => ("TMDB", "Metadata", "API key"),
        "media.tvdb_api_key" => ("TheTVDB", "Metadata", "API key"),
        "plex.token" => ("Plex", "Media server", "Server token"),
        "btn.api_key" => ("BTN", "Indexers", "API key"),
        "btn.passkey" => ("BTN", "Indexers", "Tracker passkey"),
        "ptp.passkey" => ("PassThePopcorn", "Indexers", "Tracker passkey"),
        "ptp.api_user" => ("PassThePopcorn", "Indexers", "API user"),
        "ptp.api_key" => ("PassThePopcorn", "Indexers", "API key"),
        "bhd.api_key" => ("BeyondHD", "Indexers", "API key"),
        "bhd.rss_key" => ("BeyondHD", "Indexers", "RSS key"),
        "bhd.passkey" => ("BeyondHD", "Indexers", "Tracker passkey"),
        "blu.passkey" => ("Blutopia", "Indexers", "Tracker passkey"),
        "aither.passkey" => ("Aither", "Indexers", "Tracker passkey"),
        "red.passkey" => ("Redacted", "Indexers", "Tracker passkey"),
        "ops.passkey" => ("Orpheus", "Indexers", "Tracker passkey"),
        "mtv.passkey" => ("MoreThanTV", "Indexers", "Tracker passkey"),
        "tl.passkey" => ("TorrentLeech", "Indexers", "Tracker passkey"),
        "ipt.passkey" => ("IPTorrents", "Indexers", "Tracker passkey"),
        "ant.passkey" => ("Anthelion", "Indexers", "Tracker passkey"),
        "ggn.passkey" => ("GazelleGames", "Indexers", "Tracker passkey"),
        "mam.passkey" => ("MyAnonamouse", "Indexers", "Tracker passkey"),
        "hdbits.username" => ("HDBits", "Indexers", "Username"),
        "hdbits.passkey" => ("HDBits", "Indexers", "Passkey"),
        "filelist.username" => ("FileList", "Indexers", "Username"),
        "filelist.passkey" => ("FileList", "Indexers", "Passkey"),
        k if is_retired_prowlarr_key(k) => ("Prowlarr (Retired)", "Legacy", "Retired API key"),
        "policy.github_token" => ("GitHub", "Policy sync", "Access token"),
        "qbit.password" => ("qBittorrent", "Downloads", "Legacy password"),
        "qbit.api_key" => ("qBittorrent", "Downloads", "Legacy API key"),
        "clients.qbittorrent.password" => ("qBittorrent", "Downloads", "Web UI password"),
        "clients.qbittorrent.api_key" => ("qBittorrent", "Downloads", "API key"),
        "usenet.primary.password" => ("Usenet", "Downloads", "Provider password"),
        "web.usenet_compat.api_key" => ("Usenet", "Downloads", "Queue API key"),
        "web.auth_token" => ("Monarr", "Access", "Web and API token"),
        "mcp.auth_token" => ("Monarr", "Access", "MCP token"),
        "web.sonarr_compat_api_key"
        | "web.radarr_compat_api_key"
        | "web.lidarr_compat_api_key"
        | "web.torznab_api_key" => ("Monarr", "Access", label),
        "web.seerr_compat_api_key" => ("Seerr", "Requests", "API key"),
        "email.password" => ("Email", "Notifications", "Mailbox password"),
        "email.capmail_provision_token" | "email.muddlemail_provision_token" => {
            ("Email", "Notifications", "CapMail provisioning token")
        }
        "irc.nickserv_password" => ("IRC", "Announcements", "NickServ password"),
        "racer.irc_bridge.password" => ("IRC", "Announcements", "Bridge password"),
        k if k.starts_with("clients.qbittorrent.") => ("qBittorrent", "Downloads", label),
        k if k.starts_with("clients.transmission.") => ("Transmission", "Downloads", label),
        k if k.starts_with("clients.nzbget.") => ("NZBGet", "Downloads", label),
        k if k.starts_with("youtube.oauth.") => ("YouTube", "Sources", "OAuth tokens"),
        k if k.starts_with("irc.") || k.starts_with("racer.") => ("IRC", "Announcements", label),
        k if k.starts_with("livetv.") => ("Live TV", "Sources", label),
        k if k.starts_with("usenet.archive.") => ("Usenet archives", "Downloads", "ZIP password"),
        k if k.starts_with("usenet.") => ("Usenet", "Downloads", label),
        k if k.starts_with("email.") => ("Email", "Notifications", label),
        k if k.starts_with("notif.")
            || k.starts_with("notifications.")
            || k.starts_with("notifiarr.") =>
        {
            ("Notifications", "Notifications", label)
        }
        k if k.starts_with("native_idx.") => ("Indexers", "Indexers", label),
        k if k.starts_with("indexer.") => ("Other indexers", "Indexers", label),
        _ => ("Other credentials", "Custom", label),
    }
}

// Include related credentials and the authentication target. Config-only secrets
// have no updated_at, so bind them with a domain-separated MAC, never a plaintext
// value, public digest or last-four hint. No decryption during catalog reads.
fn version(
    vault: &SecretVault,
    cfg: &MonarrConfig,
    revisions: &HashMap<String, String>,
    key: &str,
) -> String {
    let material = vault.derive_subkey(b"monarr.vault.check.v1");
    let signing = hmac::Key::new(hmac::HMAC_SHA256, material.as_ref());
    let mut ctx = hmac::Context::with_key(&signing);
    let mut add = |v: &str| {
        ctx.update(&(v.len() as u64).to_be_bytes());
        ctx.update(v.as_bytes());
    };
    let other = companion(key);
    for field in [
        Some(key),
        other,
        matches!(key, OS_USER | OS_PASS).then_some(OS_KEY),
    ]
    .into_iter()
    .flatten()
    {
        add(field);
        add(revisions.get(field).map(String::as_str).unwrap_or(""));
        if !revisions.contains_key(field) || check_kind(field) == "runtime" {
            add(runtime_secret_fallback(cfg, field).as_deref().unwrap_or(""));
        }
    }
    match key {
        "plex.token" => add(cfg.effective_plex_config().url.as_deref().unwrap_or("")),
        "media.tmdb_api_key" => add(cfg.media.tmdb_base_url.as_deref().unwrap_or("")),
        _ => {
            if let Some(q) = qbit_vault_target(cfg, key) {
                add(&q.url);
                add(&q.username);
            }
        }
    }
    hex::encode(ctx.sign().as_ref())
}

// Membership belongs to the account, API access to the consumer key. Only
// retain typed evidence from successful checks, never a profile or login payload.
fn opensubtitles_evidence(slot: &str, source: &Value, target: &mut Value) {
    match slot {
        OS_KEY => target["consumer_vip"] = json!(source["consumer_vip"].as_bool()),
        OS_USER | OS_PASS => {
            target["account_vip"] = json!(source["account_vip"].as_bool());
            target["allowed_downloads"] = json!(source["allowed_downloads"].as_u64());
        }
        _ => {}
    }
}

impl MonarrRuntime {
    async fn vault_revisions(&self) -> Result<HashMap<String, String>> {
        Ok(self
            .db
            .list_vault_secrets_meta()
            .await?
            .into_iter()
            .map(|m| (m.key, m.updated_at.to_rfc3339()))
            .collect())
    }

    async fn credential_version(&self, key: &str) -> Result<String> {
        let revisions = self.vault_revisions().await?;
        Ok(version(
            &self.vault,
            &*self.config.read().await,
            &revisions,
            key,
        ))
    }

    async fn checks(&self) -> Result<tokio::sync::MutexGuard<'_, Option<Value>>> {
        let mut checks = self.vault_checks.lock().await;
        if checks.is_none() {
            let saved = self.db.get_kv(CHECKS_KEY).await?;
            *checks = Some(saved.filter(Value::is_object).unwrap_or_else(|| json!({})));
        }
        Ok(checks)
    }

    // A plan is an operator's annotation on one revision of the API key.
    // This action cannot replace credentials or assert that a test succeeded.
    pub(super) async fn set_opensubtitles_plan(&self, key: &str, req: &Value) -> Result<Value> {
        if key != OS_KEY
            || !matches!(req["api_plan"].as_str(), Some("unknown" | "free" | "paid"))
            || req
                .as_object()
                .is_none_or(|o| o.len() != 3 || !o.contains_key("updated_at"))
        {
            return Err(MonarrError::Parse(
                "Invalid OpenSubtitles API plan update.".into(),
            ));
        }
        self.ensure_mutations_allowed("set_api_plan").await?;
        let mut checks = self.checks().await?;
        let revisions = self.vault_revisions().await?;
        let cfg = self.config.read().await;
        if req["updated_at"] != json!(revisions.get(key))
            || (!revisions.contains_key(key) && runtime_secret_fallback(&cfg, key).is_none())
        {
            return Err(MonarrError::Policy(
                "Refresh the vault and select the current API key.".into(),
            ));
        }
        let revision = version(&self.vault, &cfg, &revisions, key);
        drop(cfg);
        let mut records = checks.as_ref().expect("initialized checks").clone();
        if records[key]["version"] != revision {
            records[key] = json!({"version":revision});
        }
        records[key]["api_plan"] = req["api_plan"].clone();
        self.db.set_kv(CHECKS_KEY, &records).await?;
        *checks = Some(records);
        Ok(json!({"key":key, "api_plan":req["api_plan"], "status":"plan_saved"}))
    }

    pub(super) async fn check_credential(&self, key: &str) -> Result<Value> {
        let before = self.credential_version(key).await?;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(25),
            self.probe_credential(key),
        )
        .await;
        let mut answer = match result {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => {
                json!({"ok":false,"error":"Could not read the credential. Check vault access and retry."})
            }
            Err(_) => {
                json!({"ok":false,"error":"Test timed out. Check connectivity and try again."})
            }
        };
        // Missing login inputs prevent a probe. Never record a failed check
        // against the other, saved credential when no sign-in was attempted.
        if answer["missing_credential"].is_string() {
            answer["status"] = "untested".into();
            answer["status_detail"] = answer["error"].clone();
            return Ok(answer);
        }
        let ok = answer["ok"] == true;
        let status = if answer["not_needed"] == true {
            "not_needed"
        } else if !ok {
            "attention"
        } else if check_kind(key) == "local"
            || matches!(
                key,
                "email.password" | "email.muddlemail_provision_token" | "racer.irc_bridge.password"
            )
        {
            "local"
        } else {
            "verified"
        };
        let checked = chrono::Utc::now().to_rfc3339();
        answer["status"] = json!(status);
        answer["status_detail"] = answer["message"]
            .as_str()
            .or_else(|| answer["error"].as_str())
            .unwrap_or("Test incomplete. Try again.")
            .into();
        answer["tested_at"] = json!(checked);

        // Never hold a lock over network I/O. A late reply cannot verify a replacement.
        let mut checks = self.checks().await?;
        let revisions = self.vault_revisions().await?;
        let cfg = self.config.read().await.clone();
        if before != version(&self.vault, &cfg, &revisions, key) {
            return Ok(
                json!({"ok":false,"status":"untested","error":"Credential changed during the test. Test the new value."}),
            );
        }
        let records = checks.as_mut().expect("initialized checks");
        // Drop removed custom keys. Never create state for arbitrary absent keys.
        records
            .as_object_mut()
            .expect("check map")
            .retain(|k, _| revisions.contains_key(k) || lookup_known_secret(k).is_some());
        for slot in [Some(key), companion(key)].into_iter().flatten() {
            if !revisions.contains_key(slot) && runtime_secret_fallback(&cfg, slot).is_none() {
                continue;
            }
            let revision = version(&self.vault, &cfg, &revisions, slot);
            let mut receipt = json!({"version":revision,
                "status":status,"detail":answer["status_detail"],"tested_at":checked});
            if slot == OS_KEY && records[slot]["version"] == revision {
                receipt["api_plan"] = records[slot]["api_plan"].clone();
            }
            if status == "verified" {
                opensubtitles_evidence(slot, &answer, &mut receipt);
            }
            records[slot] = receipt;
        }
        // In a locked or shadow runtime the result belongs to this process only.
        if let Ok(_gate) = self.try_acquire_transition_read_gate("vault_check") {
            if self.ensure_mutations_allowed("vault_check").await.is_ok() {
                self.db.set_kv(CHECKS_KEY, records).await?;
            }
        }
        Ok(answer)
    }

    async fn probe_credential(&self, key: &str) -> Result<Value> {
        match key {
            k if is_retired_prowlarr_key(k) => Ok(json!({
                "ok": false,
                "not_needed": true,
                "message": "Monarr replaces Prowlarr natively. You can safely remove this retired key.",
            })),
            OS_KEY | OS_USER | OS_PASS | SUBDL => self.verify_subtitle_credential(key).await,
            "media.tvdb_api_key" | "policy.github_token" => self.test_api_token(key).await,
            _ if check_kind(key) == "service" => self.verify_vault_secret_live(key).await,
            _ => {
                let stored = self.db.get_vault_secret_blob(key).await?;
                let active =
                    runtime_secret_fallback(&*self.config.read().await, key).map(SecretString::new);
                let value = match stored {
                    Some(b) => self.vault.open(key, &b.ciphertext, &b.nonce)?,
                    None => match active.clone() {
                        Some(v) => v,
                        None => {
                            return Ok(
                                json!({"ok":false,"error":"Save a credential before testing."}),
                            )
                        }
                    },
                };
                let raw = value.expose_secret();
                let archive = monarr_core::is_usenet_archive_slot(key);
                if raw.is_empty()
                    || (archive && raw.len() > 1024)
                    || (!archive
                        && (raw.trim().is_empty()
                            || raw == "[REDACTED]"
                            || raw.starts_with("${secret:")))
                {
                    return Ok(
                        json!({"ok":false,"error":"Replace the empty or unresolved value."}),
                    );
                }
                if check_kind(key) == "runtime" {
                    return Ok(if active.as_ref() == Some(&value) {
                        json!({"ok":true,"message":"Matches the active Monarr credential."})
                    } else {
                        json!({"ok":false,"error":"The saved value is not active. Check the configuration reference and restart Monarr."})
                    });
                }
                if (key.ends_with(".passkey") || key.ends_with(".rss_key"))
                    && raw.chars().any(char::is_whitespace)
                {
                    return Ok(
                        json!({"ok":false,"error":"Remove spaces or line breaks and save again."}),
                    );
                }
                Ok(
                    json!({"ok":true,"message":if archive {"Password decrypted. Resume the transfer to test the ZIP file."} else {"Storage check passed. No provider sign-in was attempted."}}),
                )
            }
        }
    }

    async fn test_api_token(&self, key: &str) -> Result<Value> {
        let token = self.open_vault_secret_opt(key).await?;
        let token = match token {
            Some(t) => t,
            None => match runtime_secret_fallback(&*self.config.read().await, key) {
                Some(s) => SecretString::new(s),
                None => return Ok(json!({"ok":false,"error":"Save a credential before testing."})),
            },
        };
        let http = self.http_pool.no_redirect_ssrf();
        let tvdb = key == "media.tvdb_api_key";
        let request = if tvdb {
            http.post("https://api4.thetvdb.com/v4/login")
                .json(&json!({"apikey":token.expose_secret()}))
        } else {
            http.get("https://api.github.com/user")
                .header("User-Agent", "Monarr")
                .bearer_auth(token.expose_secret())
        };
        let Ok(response) = request
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
        else {
            return Ok(
                json!({"ok":false,"error":"Could not reach the service. Check the connection and retry."}),
            );
        };
        if !response.status().is_success() {
            let error = match response.status().as_u16() {
                401 => "Credential rejected. Check the saved value.",
                403 | 429 => "Request blocked. Check access limits and retry later.",
                _ => "The service could not confirm access. Try again later.",
            };
            return Ok(json!({"ok":false,"error":error}));
        }
        let valid = monarr_kernel::read_bounded_json::<Value>(response, 256 * 1024)
            .await
            .is_ok_and(|v| {
                if tvdb {
                    v.pointer("/data/token")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                } else {
                    v["id"].as_u64().is_some()
                        && v["login"].as_str().is_some_and(|s| !s.trim().is_empty())
                }
            });
        Ok(if valid {
            json!({"ok":true,"message":"Service accepted the credential."})
        } else {
            json!({"ok":false,"error":"Unexpected service response. Test again later."})
        })
    }

    pub(super) async fn vault_catalog(
        &self,
        cfg: &MonarrConfig,
        entries: Vec<SecretCatalogEntry>,
    ) -> Result<(Vec<Value>, Value)> {
        let revisions: HashMap<_, _> = entries
            .iter()
            .filter_map(|e| Some((e.key.clone(), e.updated_at.clone()?)))
            .collect();
        let configured: HashSet<_> = entries
            .iter()
            .filter(|e| e.configured)
            .map(|e| e.key.clone())
            .collect();
        let mut providers = json!({});
        for p in &cfg.arr.subtitles.providers {
            providers[p.id.to_ascii_lowercase()] = json!(p.enabled);
        }
        #[cfg(feature = "media-subtitles")]
        for p in monarr_postprocess::providers::list_subtitle_provider_states(&self.db).await? {
            providers[p.provider] = json!(p.enabled);
        }
        let mut required = HashSet::new();
        if cfg.modules.indexers {
            for r in self
                .db
                .list_native_indexers()
                .await?
                .into_iter()
                .filter(|r| r.enabled)
            {
                required.extend(
                    [
                        r.api_key_slot,
                        r.api_user_slot,
                        r.passkey_slot,
                        r.cookie_slot,
                    ]
                    .into_iter()
                    .flatten(),
                );
            }
        }
        if cfg.web.usenet_compat.enabled {
            required.insert("web.usenet_compat.api_key".into());
        }
        if cfg.modules.web
            && !cfg.web.allow_unauthenticated_non_loopback
            && cfg
                .web
                .bind_addr
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| !a.ip().is_loopback())
        {
            required.insert("web.auth_token".into());
        }
        if cfg.modules.plex
            && cfg
                .effective_plex_config()
                .url
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            required.insert("plex.token".into());
        }
        let checks = self.checks().await?;
        let checks = checks.as_ref().expect("initialized checks");
        let mut output = Vec::with_capacity(entries.len());
        let mut priority = HashMap::new();
        for e in entries {
            let key = e.key.as_str();
            let (service, category, field) = service_field(key, &e.label);
            let kind = check_kind(key);
            let mut row =
                serde_json::to_value(&e).map_err(|e| MonarrError::Internal(e.to_string()))?;
            row["service"] = service.into();
            row["category"] = category.into();
            row["credential"] = field.into();
            row["test_kind"] = kind.into();
            row["verifies_live"] = (kind == "service").into();
            row["manage_mode"] = manage_mode(key).into();
            row["manage_route"] = manage_route(key).into();
            row["removable"] = is_removable_entry(key, e.updated_at.as_deref()).into();
            // Retain old names in the API for compatibility, but show only real
            // stored legacy values alongside the preferred primary slots.
            row["alias_only"] =
                (matches!(key, "qbit.password" | "qbit.api_key") && e.updated_at.is_none()).into();

            let saved = e.configured;
            let login = matches!(key, OS_USER | OS_PASS);
            let paired = companion(key).is_some_and(|other| configured.contains(other));
            // Exclude the field being edited. Saving the last missing field
            // can test the complete login immediately.
            let test_blocked = login && (!paired || !configured.contains(OS_KEY));
            if login {
                row["test_blocked"] = test_blocked.into();
            }
            let provider = match key {
                OS_KEY | OS_USER | OS_PASS => Some("opensubtitles"),
                SUBDL => Some("subdl"),
                _ => None,
            };
            let disabled = provider.is_some_and(|id| {
                !cfg.modules.media_subtitles || !cfg.arr.subtitles.enabled || providers[id] == false
            });
            let enabled = provider.is_some_and(|id| providers[id] == true);
            let record = &checks[key];
            // Ignore older failure receipts for incomplete logins.
            let current = saved
                && !test_blocked
                && record.is_object()
                && record["version"] == version(&self.vault, cfg, &revisions, key);
            if key == OS_KEY {
                row["api_plan"] = match record["api_plan"].as_str() {
                    Some(plan @ ("free" | "paid")) if current => plan.into(),
                    _ => "unknown".into(),
                };
            }
            let (status, detail) = if is_retired_prowlarr_key(key) {
                (
                    "not_needed",
                    if !e.description.is_empty() {
                        e.description.as_str()
                    } else {
                        "External Prowlarr integration is retired — Monarr runs native indexers and Prowlarr-compatible routes built in."
                    },
                )
            } else if current && record["status"].is_string() {
                row["tested_at"] = record["tested_at"].clone();
                if record["status"] == "verified" {
                    opensubtitles_evidence(key, record, &mut row);
                }
                (
                    record["status"].as_str().unwrap_or("untested"),
                    record["detail"].as_str().unwrap_or(""),
                )
            } else if monarr_core::is_usenet_archive_slot(key) && !saved {
                ("attention", "Add the ZIP password to resume this transfer.")
            } else if disabled {
                ("not_needed", "This subtitle provider is disabled.")
            } else if saved && test_blocked {
                ("untested", "Saved. Complete account setup to test sign-in.")
            } else if login && !saved && paired {
                (
                    "attention",
                    if key == OS_PASS {
                        "Add your password here to test account sign-in."
                    } else {
                        "Add your username here to test account sign-in."
                    },
                )
            } else if !saved
                && key == OS_KEY
                && (configured.contains(OS_USER) || configured.contains(OS_PASS))
            {
                ("attention", "Add an API key to use OpenSubtitles.")
            } else if !saved && (required.contains(key) || paired || (enabled && !login)) {
                ("attention", "Add this credential to finish setup.")
            } else if !saved && login {
                (
                    "optional",
                    "Add both account fields to use personal VIP benefits.",
                )
            } else if !saved
                && (key.starts_with("media.podnapisi_") || key.starts_with("media.addic7ed_"))
            {
                (
                    "not_needed",
                    "This provider works without account credentials.",
                )
            } else if !saved
                && (key.starts_with("clients.qbittorrent.")
                    && qbit_vault_target(cfg, key).is_none()
                    || key == "web.usenet_compat.api_key" && !cfg.web.usenet_compat.enabled)
            {
                ("not_needed", "This integration is not configured.")
            } else if !saved {
                ("optional", optional_detail(key, e.description.as_str()))
            } else if companion(key).is_some() && !paired {
                ("attention", "Add the missing credential to test this pair.")
            } else {
                (
                    "untested",
                    match (key, kind) {
                        (OS_KEY, _) => "Test API access. Paid API plans apply to this key.",
                        (OS_USER | OS_PASS, _) => "Test your account login and VIP membership.",
                        (_, "runtime") => "Compare with the active Monarr configuration.",
                        (_, "local") => "Check encrypted storage without contacting the provider.",
                        _ if e.updated_at.is_none() => {
                            "Loaded from configuration. Test to confirm access."
                        }
                        _ => "Test to confirm access.",
                    },
                )
            };
            row["status"] = status.into();
            row["status_detail"] = detail.into();
            let rank = if status == "attention" {
                0
            } else if saved {
                1
            } else {
                2
            };
            let service_rank = priority.entry(service).or_insert(rank);
            *service_rank = rank.min(*service_rank);
            output.push(row);
        }
        // Group each service once. Keep the API key above optional login fields.
        output.sort_by(|a, b| {
            let a = a["service"].as_str().unwrap_or("");
            let b = b["service"].as_str().unwrap_or("");
            (priority[a], a).cmp(&(priority[b], b))
        });
        Ok((output, providers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_and_dynamic_slots_map_to_specific_services() {
        for spec in monarr_core::vault::KNOWN_SECRETS {
            let (service, category, _) = service_field(spec.key, spec.label);
            assert_ne!(
                service, "Other credentials",
                "known secret {} fell into Other credentials",
                spec.key
            );
            assert_ne!(
                category, "Custom",
                "known secret {} fell into Custom category",
                spec.key
            );
        }
        for (key, expected_service, expected_category) in [
            ("ptp.passkey", "PassThePopcorn", "Indexers"),
            ("bhd.passkey", "BeyondHD", "Indexers"),
            ("blu.passkey", "Blutopia", "Indexers"),
            ("aither.passkey", "Aither", "Indexers"),
            ("red.passkey", "Redacted", "Indexers"),
            ("ops.passkey", "Orpheus", "Indexers"),
            ("mtv.passkey", "MoreThanTV", "Indexers"),
            ("tl.passkey", "TorrentLeech", "Indexers"),
            ("ipt.passkey", "IPTorrents", "Indexers"),
            ("ant.passkey", "Anthelion", "Indexers"),
            ("ggn.passkey", "GazelleGames", "Indexers"),
            ("mam.passkey", "MyAnonamouse", "Indexers"),
            ("youtube.oauth.tokens.yt-primary", "YouTube", "Sources"),
            ("native_idx.btn-1.api_key", "Indexers", "Indexers"),
            ("notif.discord.webhook", "Notifications", "Notifications"),
            (
                "notifications.smtp.password",
                "Notifications",
                "Notifications",
            ),
            ("notifiarr.api_key", "Notifications", "Notifications"),
            ("clients.nzbget.password", "NZBGet", "Downloads"),
            ("web.sonarr_compat_api_key", "Monarr", "Access"),
            ("web.radarr_compat_api_key", "Monarr", "Access"),
            ("web.lidarr_compat_api_key", "Monarr", "Access"),
            ("web.torznab_api_key", "Monarr", "Access"),
            ("email.capmail_provision_token", "Email", "Notifications"),
            ("email.muddlemail_provision_token", "Email", "Notifications"),
            ("livetv.source.src-1", "Live TV", "Sources"),
            ("irc.ann-1.nickserv_password", "IRC", "Announcements"),
            ("racer.irc_bridge.password", "IRC", "Announcements"),
            ("usenet.archive.job-1", "Usenet archives", "Downloads"),
            ("usenet.backup.password", "Usenet", "Downloads"),
        ] {
            let (service, category, _) = service_field(key, "Fallback label");
            assert_eq!(
                (service, category),
                (expected_service, expected_category),
                "unexpected grouping for {key}"
            );
        }
    }

    #[test]
    fn prowlarr_is_retired_and_anti_lockout_slots_are_not_removable() {
        for key in ["prowlarr.api_key", "arr_sync.prowlarr.legacy.api_key"] {
            assert_eq!(
                service_field(key, "Old label"),
                ("Prowlarr (Retired)", "Legacy", "Retired API key")
            );
            assert_eq!(manage_mode(key), "retired");
            assert_eq!(check_kind(key), "local");
            assert!(is_removable_entry(key, Some("2026-12-25T00:00:00Z")));
            assert!(!is_removable_entry(key, None));
        }
        assert!(!is_removable_entry(
            "web.auth_token",
            Some("2026-12-25T00:00:00Z")
        ));
        assert!(!is_removable_entry(
            "artwork.hmac_secret",
            Some("2026-12-25T00:00:00Z")
        ));
        assert!(is_removable_entry(
            "media.opensubtitles_username",
            Some("2026-12-25T00:00:00Z")
        ));
        assert!(!is_removable_entry("media.opensubtitles_username", None));
    }

    #[test]
    fn manage_metadata_and_optional_details_are_descriptive() {
        assert_eq!(
            manage_mode("youtube.oauth.tokens.yt-primary"),
            "oauth_managed"
        );
        assert_eq!(
            manage_route("youtube.oauth.tokens.yt-primary"),
            "/library/youtube"
        );
        assert_eq!(manage_mode("plex.token"), "oauth_or_token");
        assert_eq!(manage_route("plex.token"), "/ops/plex");
        assert_eq!(manage_mode("ptp.passkey"), "passkey_import");
        assert_eq!(manage_route("ptp.passkey"), "/settings/indexers");
        assert_eq!(manage_mode("livetv.source.src-1"), "settings_managed");
        assert_eq!(manage_route("livetv.source.src-1"), "/ops/livetv");
        assert_eq!(
            manage_mode("irc.ann-1.nickserv_password"),
            "settings_managed"
        );
        assert_eq!(
            manage_route("irc.ann-1.nickserv_password"),
            "/ops/automation"
        );
        assert_eq!(
            manage_mode("email.capmail_provision_token"),
            "settings_managed"
        );
        assert_eq!(
            manage_route("email.capmail_provision_token"),
            "/settings/notifications"
        );
        assert_eq!(manage_mode("clients.nzbget.password"), "settings_managed");
        assert_eq!(manage_route("clients.nzbget.password"), "/settings/setup");
        assert_eq!(manage_mode("media.tmdb_api_key"), "vault_direct");
        assert_eq!(manage_route("media.tmdb_api_key"), "/settings/profiles");
        assert_eq!(manage_route("web.auth_token"), "/settings/system");
        assert_eq!(
            optional_detail("media.tmdb_api_key", "Powers TMDB metadata."),
            "Powers TMDB metadata."
        );
        assert_ne!(optional_detail("custom.opt", ""), "No value saved.");
    }
}
