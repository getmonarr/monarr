//! Non-runnable transfer evidence. No endpoint, name, category or credential
//! crosses from an unsupported client into a transition session.
use crate::types::{
    ClientDisposition, ClientEvidence, DiscoveredApp, PreservedClientKind as Kind,
    PreservedDownloadClient, UpstreamAppKind as App,
};
use std::io::Read;
use std::path::Path;

mod offline;
pub(crate) use offline::{inventory_exports, is_export};

// Opaque display reference only. Use the discovery slug's stable FNV scheme,
// never hash the credential-bearing client settings or use this for writes.
fn source_ref(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

impl PreservedDownloadClient {
    fn new(
        engine: Kind,
        origin: &[u8],
        evidence: ClientEvidence,
        source_enabled: Option<bool>,
    ) -> Self {
        Self {
            engine,
            source_ref: source_ref(origin),
            evidence,
            source_enabled,
            disposition: if matches!(
                evidence,
                ClientEvidence::OfflineSnapshot { .. } | ClientEvidence::CompactStateV1 { .. }
            ) {
                ClientDisposition::HistoricalHeldReadOnly
            } else if engine == Kind::MonarrBt {
                ClientDisposition::HistoricalDisabledReadOnly
            } else {
                ClientDisposition::UnsupportedDisabledReadOnly
            },
        }
    }

    pub(crate) fn unresolved_for(&self, app: &DiscoveredApp) -> bool {
        self.source_enabled != Some(false)
            && matches!(self.evidence, ClientEvidence::Servarr { application, .. } if application == app.kind)
            && self.source_ref == source_ref(app.id.as_bytes())
    }
}

/// The implementation is authoritative. Display names may contain anything,
/// including another driver's name or a URL.
pub(crate) fn servarr_client(
    app: &DiscoveredApp,
    row_id: i64,
    implementation: &str,
    enabled: Option<bool>,
) -> Result<App, PreservedDownloadClient> {
    let token = implementation
        .trim()
        .to_ascii_lowercase()
        .replace(['-', '_', ' '], "");
    let kind = match token.strip_suffix("settings").unwrap_or(&token) {
        "qbittorrent" | "qbit" => return Ok(App::Qbittorrent),
        "transmission" => return Ok(App::Transmission),
        "sabnzbd" => return Ok(App::Sabnzbd),
        "nzbget" => return Ok(App::Nzbget),
        "deluge" | "delugerpc" => Kind::Deluge,
        "rtorrent" | "rtorrentxmlrpc" => Kind::Rtorrent,
        "aria2" | "aria2c" | "aria2rpc" => Kind::Aria2,
        "monarrbt" | "nativebt" | "btnative" => Kind::MonarrBt,
        _ => Kind::Unknown,
    };
    Err(PreservedDownloadClient::new(
        kind,
        app.id.as_bytes(),
        ClientEvidence::Servarr {
            application: app.kind,
            row_id,
        },
        enabled,
    ))
}

/// Match only an exact container image basename. An arbitrary service label
/// must neither identify a legacy client nor override its known image.
pub(crate) fn deployment(
    image: &str,
    origin: &[u8],
    evidence: ClientEvidence,
) -> Option<PreservedDownloadClient> {
    let name = image.trim().rsplit('/').next()?.split([':', '@']).next()?;
    let engine = match name.to_ascii_lowercase().as_str() {
        "deluge" | "delugevpn" | "arch-delugevpn" => Kind::Deluge,
        "rtorrent" | "rtorrent-rutorrent" | "rtorrentvpn" | "arch-rtorrentvpn" => Kind::Rtorrent,
        "aria2" | "aria2c" | "aria2-pro" => Kind::Aria2,
        "monarr-bt" | "monarr_bt" => Kind::MonarrBt,
        _ => return None,
    };
    Some(PreservedDownloadClient::new(engine, origin, evidence, None))
}

fn config(path: &Path) -> Option<zeroize::Zeroizing<String>> {
    const MAX: u64 = 1024 * 1024;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = zeroize::Zeroizing::new(String::new());
    let bytes = std::fs::File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_string(&mut text)
        .ok()?;
    (bytes as u64 <= MAX).then_some(text)
}

// Preserve the raw legacy aliases before TransferBackendKind maps them to qBittorrent.
fn historical_backend(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "native_bt" | "native-bt" | "monarr_bt" | "monarr-bt" | "monarrbt"
    )
}

/// Only explicit local artifacts qualify. A directory name, a generic [bt]
/// section or a stray tracker URL is insufficient evidence.
pub(crate) fn local_config(path: &Path) -> Option<PreservedDownloadClient> {
    let mut enabled = None;
    let kind = match path.file_name()?.to_str()? {
        "aria2.conf" => {
            if !std::fs::symlink_metadata(path).ok()?.is_file() {
                return None;
            }
            Kind::Aria2
        }
        ".rtorrent.rc" | "rtorrent.rc" => {
            if !std::fs::symlink_metadata(path).ok()?.is_file() {
                return None;
            }
            Kind::Rtorrent
        }
        "core.conf" => {
            // Deluge can prefix its settings with a separate JSON version object.
            let raw = config(path)?;
            let mut values =
                serde_json::Deserializer::from_str(&raw).into_iter::<serde_json::Value>();
            let first = values.next()?.ok()?;
            let settings = if first.get("file").is_some() {
                values.next()?.ok()?
            } else {
                first
            };
            settings.get("daemon_port")?.as_u64()?;
            settings.get("listen_ports")?.as_array()?;
            Kind::Deluge
        }
        "monarr.toml" => {
            // Do not deserialize into the runtime config. Its legacy aliases
            // intentionally map the historical backend to qBittorrent.
            let raw = config(path)?;
            let doc = toml::from_str::<toml::Value>(&raw).ok()?;
            let legacy = |value: &toml::Value| value.as_str().is_some_and(historical_backend);
            let client = doc.get("clients");
            if !["bt_native", "monarr_bt"]
                .iter()
                .any(|key| doc.get(*key).is_some_and(toml::Value::is_table))
                && !client
                    .and_then(|v| v.get("default_backend"))
                    .is_some_and(legacy)
                && !client
                    .and_then(|v| v.get("tracker_routes")?.as_table())
                    .is_some_and(|routes| routes.values().any(legacy))
            {
                return None;
            }
            enabled = doc
                .get("modules")
                .and_then(|v| v.get("bt_native"))
                .and_then(toml::Value::as_bool);
            Kind::MonarrBt
        }
        _ => return None,
    };
    Some(PreservedDownloadClient::new(
        kind,
        path.as_os_str().as_encoded_bytes(),
        ClientEvidence::LocalConfig,
        enabled,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AppFamily, AuthHarvestStatus};
    use std::collections::BTreeMap;
    use std::fs;

    fn test_app(id: &str, kind: App) -> DiscoveredApp {
        DiscoveredApp {
            id: id.to_string(),
            kind,
            name: id.to_string(),
            family: AppFamily::CoreArr,
            sources: Vec::new(),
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
            recommended_modules: Vec::new(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn local_config_rejects_missing_and_truncated_client_configs_and_keeps_unsupported_read_only() {
        let root = tempfile::tempdir().unwrap();
        assert!(local_config(&root.path().join("aria2.conf")).is_none());
        assert!(local_config(&root.path().join(".rtorrent.rc")).is_none());

        let truncated_deluge = root.path().join("truncated/core.conf");
        fs::create_dir_all(truncated_deluge.parent().unwrap()).unwrap();
        fs::write(&truncated_deluge, r#"{"file":1}"#).unwrap();
        assert!(local_config(&truncated_deluge).is_none());

        let partial_deluge = root.path().join("partial/core.conf");
        fs::create_dir_all(partial_deluge.parent().unwrap()).unwrap();
        fs::write(&partial_deluge, r#"{"daemon_port":58846"#).unwrap();
        assert!(local_config(&partial_deluge).is_none());

        let truncated_toml = root.path().join("truncated/monarr.toml");
        fs::create_dir_all(truncated_toml.parent().unwrap()).unwrap();
        fs::write(&truncated_toml, "[clients]\ndefault_backend =").unwrap();
        assert!(local_config(&truncated_toml).is_none());

        let deluge_conf = root.path().join("deluge/core.conf");
        let rtorrent_rc = root.path().join(".rtorrent.rc");
        let aria2_conf = root.path().join("aria2.conf");
        fs::create_dir_all(deluge_conf.parent().unwrap()).unwrap();
        let deluge_body =
            r#"{"file":1}{"daemon_port":58846,"listen_ports":[6881,6891],"password":"secret"}"#;
        fs::write(&deluge_conf, deluge_body).unwrap();
        fs::write(&rtorrent_rc, "network.port_range.set = 50000-50000\n").unwrap();
        fs::write(&aria2_conf, "rpc-secret=secret\n").unwrap();
        for path in [&deluge_conf, &rtorrent_rc, &aria2_conf] {
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_readonly(true);
            fs::set_permissions(path, perms).unwrap();
            assert!(!is_export(path));
        }

        let deluge = local_config(&deluge_conf).expect("deluge config");
        let rtorrent = local_config(&rtorrent_rc).expect("rtorrent config");
        let aria2 = local_config(&aria2_conf).expect("aria2 config");
        assert_eq!(deluge.engine, Kind::Deluge);
        assert_eq!(rtorrent.engine, Kind::Rtorrent);
        assert_eq!(aria2.engine, Kind::Aria2);
        for entry in [&deluge, &rtorrent, &aria2] {
            assert_eq!(
                entry.disposition,
                ClientDisposition::UnsupportedDisabledReadOnly
            );
            assert_eq!(entry.evidence, ClientEvidence::LocalConfig);
        }
        assert_eq!(fs::read_to_string(&deluge_conf).unwrap(), deluge_body);

        #[cfg(unix)]
        {
            let link_dir = root.path().join("links");
            fs::create_dir_all(&link_dir).unwrap();
            let linked_aria = link_dir.join("aria2.conf");
            let linked_deluge = link_dir.join("core.conf");
            std::os::unix::fs::symlink(&aria2_conf, &linked_aria).unwrap();
            std::os::unix::fs::symlink(&deluge_conf, &linked_deluge).unwrap();
            assert!(local_config(&linked_aria).is_none());
            assert!(local_config(&linked_deluge).is_none());
        }
    }

    #[test]
    fn deployment_and_servarr_inventory_keep_unsupported_clients_disabled() {
        assert_eq!(
            deployment(
                "linuxserver/deluge:latest",
                b"svc-1",
                ClientEvidence::DockerImage
            )
            .map(|c| (c.engine, c.disposition)),
            Some((Kind::Deluge, ClientDisposition::UnsupportedDisabledReadOnly))
        );
        assert_eq!(
            deployment(
                "jesec/rtorrent:latest",
                b"svc-2",
                ClientEvidence::ComposeService
            )
            .map(|c| (c.engine, c.disposition)),
            Some((
                Kind::Rtorrent,
                ClientDisposition::UnsupportedDisabledReadOnly
            ))
        );
        assert_eq!(
            deployment(
                "p3terx/aria2-pro:latest",
                b"svc-3",
                ClientEvidence::UnraidTemplate
            )
            .map(|c| (c.engine, c.disposition)),
            Some((Kind::Aria2, ClientDisposition::UnsupportedDisabledReadOnly))
        );
        assert!(deployment(
            "linuxserver/qbittorrent:latest",
            b"svc-4",
            ClientEvidence::DockerImage
        )
        .is_none());

        let app = test_app("sonarr-main", App::Sonarr);
        let preserved = servarr_client(&app, 7, "CustomClient", Some(true)).unwrap_err();
        assert_eq!(preserved.engine, Kind::Unknown);
        assert_eq!(
            preserved.disposition,
            ClientDisposition::UnsupportedDisabledReadOnly
        );
        assert!(preserved.unresolved_for(&app));

        let disabled = servarr_client(&app, 8, "Deluge", Some(false)).unwrap_err();
        assert_eq!(disabled.engine, Kind::Deluge);
        assert!(!disabled.unresolved_for(&app));
    }
}
