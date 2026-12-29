use super::{ExternalClientsConfig, MonarrConfig, TransmissionConfig};
use crate::error::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamedTransmissionConfig {
    pub id: String,
    #[serde(flatten)]
    pub config: TransmissionConfig,
}

fn normalized_transmission_endpoint(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return None;
    }
    Some(url.as_str().trim_end_matches('/').to_owned())
}

impl TransmissionConfig {
    /// Canonical endpoint binding tying a sealed or cleared vault password
    /// strictly to this Transmission RPC endpoint and username.
    pub fn vault_password_binding(&self, state: &str) -> Value {
        serde_json::json!({
            "state": state,
            "url": self.url,
            "username": self.username,
        })
    }

    /// Verify that a vault secret slot (or cleared slot) is explicitly bound to
    /// this exact Transmission RPC endpoint and username.
    ///
    /// Legacy vault records that lack an endpoint binding are rejected
    /// fail-closed so an older credential can never hydrate a changed or
    /// unverified endpoint.
    pub fn validate_vault_password_binding(
        &self,
        binding: Option<&Value>,
        has_blob: bool,
    ) -> Result<()> {
        let Some(binding) = binding else {
            if has_blob {
                return Err(MonarrError::Policy(
                    "legacy unbound Transmission vault password rejected; re-bind endpoint explicitly"
                        .into(),
                ));
            }
            return Ok(());
        };
        let Some(obj) = binding.as_object() else {
            return Err(MonarrError::Policy(
                "Transmission password binding mismatch".into(),
            ));
        };
        let expected_state = if has_blob { "sealed" } else { "cleared" };
        if obj.get("state").and_then(Value::as_str) != Some(expected_state) {
            return Err(MonarrError::Policy(
                "Transmission password binding mismatch".into(),
            ));
        }
        let bound_url = obj
            .get("url")
            .and_then(Value::as_str)
            .and_then(normalized_transmission_endpoint);
        let current_url = normalized_transmission_endpoint(&self.url);
        if bound_url.is_none() || bound_url != current_url {
            return Err(MonarrError::Policy(
                "Transmission password binding mismatch".into(),
            ));
        }
        let username_matches = match obj.get("username") {
            None | Some(Value::Null) => self.username.is_none(),
            Some(Value::String(u)) => self.username.as_deref() == Some(u.as_str()),
            Some(_) => false,
        };
        if !username_matches {
            return Err(MonarrError::Policy(
                "Transmission password binding mismatch".into(),
            ));
        }
        Ok(())
    }
}

impl NamedTransmissionConfig {
    /// `kv_settings` key holding per-instance endpoint bindings for named
    /// Transmission vault passwords (`clients.transmission.<id>.password`).
    pub const VAULT_BINDINGS_KV_KEY: &'static str = "transmission:named_password_bindings";

    pub fn is_valid_instance_id(raw: &str) -> bool {
        if raw.is_empty()
            || raw.len() > 64
            || !raw.as_bytes()[0].is_ascii_alphanumeric()
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return false;
        }
        !matches!(
            raw.to_ascii_lowercase().as_str(),
            "transmission" | "qbittorrent" | "usenet" | "all"
        )
    }

    /// Canonical vault slot key for this named Transmission instance's password:
    /// `clients.transmission.<lowercase_id>.password`.
    /// Never aliases the primary slot (`clients.transmission.password`) or any
    /// reserved backend name.
    pub fn vault_password_key(&self) -> Option<String> {
        let id = self.id.trim();
        if !Self::is_valid_instance_id(id) {
            return None;
        }
        Some(format!(
            "clients.transmission.{}.password",
            id.to_ascii_lowercase()
        ))
    }

    /// Parse a canonical named Transmission vault slot key
    /// (`clients.transmission.<lowercase_id>.password`) into its lowercase instance ID.
    /// Returns `None` for the primary slot, reserved IDs, non-canonical casing, or malformed IDs.
    pub fn parse_vault_password_key(key: &str) -> Option<String> {
        let middle = key
            .strip_prefix("clients.transmission.")?
            .strip_suffix(".password")?;
        if !Self::is_valid_instance_id(middle) || middle != middle.to_ascii_lowercase() {
            return None;
        }
        Some(middle.to_owned())
    }

    pub fn vault_password_binding(&self, state: &str) -> Value {
        self.config.vault_password_binding(state)
    }
}

impl ExternalClientsConfig {
    pub fn transmission_configs(&self) -> impl Iterator<Item = (&str, &TransmissionConfig)> {
        self.transmission.iter().map(|c| ("transmission", c)).chain(
            self.transmission_instances
                .iter()
                .map(|t| (t.id.as_str(), &t.config)),
        )
    }
}

impl MonarrConfig {
    /// A routing name selects a single client across both protocols.
    pub fn validate_transmission_instances(&self) -> Result<()> {
        self.validate_mycelium_client_id()?;
        if self.clients.transmission_instances.is_empty() {
            return Ok(());
        }
        let mut ids: HashSet<_> = ["transmission", "qbittorrent", "usenet", "all"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        ids.extend(
            self.clients
                .all_qbittorrent_configs()
                .iter()
                .map(|q| q.effective_instance_id().to_ascii_lowercase()),
        );
        for row in &self.clients.transmission_instances {
            let id = &row.id;
            if id.is_empty()
                || id.len() > 64
                || !id.as_bytes()[0].is_ascii_alphanumeric()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                || !ids.insert(id.to_ascii_lowercase())
            {
                return Err(MonarrError::Config(
                    "invalid or ambiguous Transmission instance id".into(),
                ));
            }
        }
        let mut endpoints = HashSet::new();
        for (_, client) in self.clients.transmission_configs() {
            let invalid =
                || MonarrError::Config("invalid or duplicate Transmission RPC endpoint".into());
            let endpoint = normalized_transmission_endpoint(&client.url).ok_or_else(invalid)?;
            if !endpoints.insert(endpoint) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// True when merging `next` over `prev` would send a stored password to a
/// different endpoint or user. A fresh password or an explicit null clears it.
fn rebinds_stored_password(prev: &Value, next: &Value) -> bool {
    const REDACTED: &str = "[REDACTED]";
    prev["password"].as_str().is_some_and(|p| !p.is_empty())
        && ["url", "username"].iter().any(|k| {
            next.get(*k)
                .is_some_and(|v| v.as_str() != Some(REDACTED) && v != &prev[*k])
        })
        && next
            .get("password")
            .is_none_or(|v| v.as_str() == Some(REDACTED))
}

// The general patcher merges the primary object in place and can match arrays
// by URL or position. Keep only matching names and require a fresh or cleared
// password on rebinding so a changed client cannot inherit the previous login.
pub(super) fn bind_instance_patches(current: &mut Value, patch: &Value) -> Result<()> {
    let rebound = || {
        MonarrError::Config(
            "changing a Transmission endpoint or user requires setting or clearing its password"
                .into(),
        )
    };
    if let (Some(prev), Some(next)) = (
        current.pointer("/clients/transmission"),
        patch
            .pointer("/clients/transmission")
            .filter(|v| v.is_object()),
    ) {
        if rebinds_stored_password(prev, next) {
            return Err(rebound());
        }
    }
    let path = "/clients/transmission_instances";
    let Some(rows) = patch.pointer(path).and_then(Value::as_array) else {
        return Ok(());
    };
    let mut ids = HashSet::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .ok_or_else(|| MonarrError::Config("Transmission instance id required".into()))?;
        ids.insert(id);
    }
    if let Some(old) = current.pointer_mut(path).and_then(Value::as_array_mut) {
        old.retain(|prev| prev["id"].as_str().is_some_and(|id| ids.contains(id)));
        // The merge pairs trimmed ids, so check every row it could pair.
        for prev in old.iter() {
            let id = prev["id"].as_str().map(str::trim);
            if rows.iter().any(|next| {
                next["id"].as_str().map(str::trim) == id && rebinds_stored_password(prev, next)
            }) {
                return Err(rebound());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transmission_instances_reorder_and_replace_without_moving_credentials() {
        let mut config: MonarrConfig = toml::from_str(
            r#"
            [clients.transmission]
            url = "http://localhost:9091/transmission/rpc"
            [[clients.transmission_instances]]
            id = "north"
            url = "http://localhost:9092/transmission/rpc"
            username = "one"
            password = "private-north"
            [[clients.transmission_instances]]
            id = "south"
            url = "http://localhost:9093/transmission/rpc"
            password = "private-south"
            read_only = true
        "#,
        )
        .unwrap();
        let mut patch = config.to_redacted_json().unwrap();
        assert!(!patch.to_string().contains("private-"));
        patch["clients"]["transmission_instances"]
            .as_array_mut()
            .unwrap()
            .reverse();
        config.apply_json_patch(&patch).unwrap();
        let rows: Vec<_> = config
            .clients
            .transmission_configs()
            .map(|(id, c)| {
                (
                    id,
                    c.password.as_ref().map(|p| p.expose_secret()),
                    c.read_only,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("transmission", None, false),
                ("south", Some("private-south"), true),
                ("north", Some("private-north"), false)
            ]
        );
        for update in [
            json!({"id":"north","url":"http://other/rpc","password":"[REDACTED]"}),
            json!({"id":"north","username":"changed"}),
            json!({"url":"http://other/rpc"}),
        ] {
            assert!(config
                .apply_json_patch(&json!({"clients":{"transmission_instances":[update]}}))
                .is_err());
        }
        assert_eq!(config.clients.transmission_configs().count(), 3);
        config.apply_json_patch(&json!({"clients":{"transmission_instances":[{"id":"new","url":"http://localhost:9092/transmission/rpc"}]}})).unwrap();
        assert!(config.clients.transmission_instances[0]
            .config
            .password
            .is_none());
    }

    #[test]
    fn primary_transmission_rebinding_requires_fresh_or_cleared_password() {
        let mut config: MonarrConfig = toml::from_str(
            r#"
            [clients.transmission]
            url = "http://localhost:9091/transmission/rpc"
            username = "admin"
            password = "private-primary"
        "#,
        )
        .unwrap();
        let primary = |c: &MonarrConfig| {
            c.clients.transmission.as_ref().map(|t| {
                (
                    t.url.clone(),
                    t.username.clone(),
                    t.password.as_ref().map(|p| p.expose_secret().to_owned()),
                )
            })
        };
        let original = primary(&config);
        let redacted = config.to_redacted_json().unwrap();
        assert!(!redacted.to_string().contains("private-"));
        for update in [
            json!({"url":"http://localhost:9092/transmission/rpc"}),
            json!({"url":"http://localhost:9092/transmission/rpc","password":"[REDACTED]"}),
            json!({"username":"other"}),
            json!({"username":null,"password":"[REDACTED]"}),
        ] {
            let err = config
                .apply_json_patch(&json!({"clients":{"transmission":update}}))
                .unwrap_err();
            assert!(!err.to_string().contains("private-"));
            assert_eq!(primary(&config), original);
        }
        config.apply_json_patch(&redacted).unwrap();
        assert_eq!(primary(&config), original);

        let set = |c: &mut MonarrConfig, update: Value| {
            c.apply_json_patch(&json!({"clients":{"transmission":update}}))
                .unwrap();
            primary(c).unwrap()
        };
        let rpc = |port: u16| format!("http://localhost:{port}/transmission/rpc");
        let cleared = set(&mut config, json!({"username":"other","password":null}));
        assert_eq!(cleared, (rpc(9091), Some("other".into()), None));
        let moved = set(&mut config, json!({"url":rpc(9092)}));
        assert_eq!(moved, (rpc(9092), Some("other".into()), None));
        let fresh = set(
            &mut config,
            json!({"url":rpc(9093),"username":"admin","password":"private-fresh"}),
        );
        assert_eq!(
            fresh,
            (
                rpc(9093),
                Some("admin".into()),
                Some("private-fresh".into())
            )
        );

        // Removing the primary and replaying an older redacted view must not
        // restore either earlier password.
        config
            .apply_json_patch(&json!({"clients":{"transmission":null}}))
            .unwrap();
        assert!(config.clients.transmission.is_none());
        config.apply_json_patch(&redacted).unwrap();
        let (reassigned_url, _, password) = primary(&config).unwrap();
        assert_eq!(reassigned_url, rpc(9091));
        assert!(password.is_none_or(|p| p.is_empty()));
    }

    #[test]
    fn mycelium_instance_id_cannot_shadow_an_external_client() {
        for section in [
            "[clients.qbittorrent]",
            "[[clients.qbittorrent_instances]]",
            "[[clients.transmission_instances]]",
        ] {
            let raw = format!("{section}\nid='MoNaRr_SwArM'\nurl='http://localhost:9091/rpc'");
            let mut cfg = MonarrConfig::from_toml_str(&raw).unwrap();
            let before = cfg.to_redacted_json().unwrap();
            assert!(cfg
                .apply_json_patch(&json!({"modules":{"swarm":true}}))
                .is_err());
            assert_eq!(cfg.to_redacted_json().unwrap(), before);
            let combined = format!("[modules]\nswarm=true\n{raw}");
            let error = MonarrConfig::from_toml_str(&combined).unwrap_err();
            assert!(error.to_string().contains("monarr_swarm"));
            // These are backend type aliases, not the internal instance ID.
            for other in ["swarm", "monarr-swarm", "archive"] {
                MonarrConfig::from_toml_str(&combined.replace("MoNaRr_SwArM", other)).unwrap();
            }
        }
        let mut cfg = MonarrConfig::from_toml_str("[modules]\nswarm=true").unwrap();
        let patch =
            json!({"clients":{"qbittorrent":{"id":" monarr_swarm ","url":"http://localhost"}}});
        assert!(cfg.apply_json_patch(&patch).is_err());
        assert!(cfg.clients.qbittorrent.is_none());
    }

    #[test]
    fn transmission_instances_reject_ambiguous_or_invalid_routes_atomically() {
        let mut config = MonarrConfig::default();
        config.clients.qbittorrent = Some(super::super::QbittorrentConfig {
            id: Some("seed".into()),
            ..Default::default()
        });
        for (id, url) in [
            ("SeEd", "http://other"),
            ("Usenet", "http://other"),
            ("transmission", "http://other"),
            ("west/2", "http://other"),
            ("EAST", "http://other"),
            ("west", "http://LOCALHOST:80/rpc/"),
            ("west", "http://u:private-test@other/rpc"),
        ] {
            let result=config.apply_json_patch(&json!({"clients":{"transmission_instances":[{"id":"east","url":"http://localhost/rpc"},{"id":id,"url":url}]}}));
            assert!(!result.unwrap_err().to_string().contains("private-test"));
            assert!(config.clients.transmission_instances.is_empty());
        }
    }

    #[test]
    fn transmission_instances_ignore_decommissioned_usenet_queues_but_reserve_usenet() {
        let mut config: MonarrConfig = toml::from_str(
            r#"
            [[usenet.queues]]
            id = "sab-legacy"
            enabled = false
            driver = "sabnzbd"
            url = "http://localhost:8080"
        "#,
        )
        .unwrap();

        config
            .apply_json_patch(&json!({
                "clients": {
                    "transmission_instances": [
                        { "id": "sab-legacy", "url": "http://localhost:9092/transmission/rpc" }
                    ]
                }
            }))
            .expect("decommissioned usenet queue id must not collide with transmission instance");
        assert_eq!(config.clients.transmission_instances.len(), 1);

        let err = config
            .apply_json_patch(&json!({
                "clients": {
                    "transmission_instances": [
                        { "id": "Usenet", "url": "http://localhost:9093/transmission/rpc" }
                    ]
                }
            }))
            .unwrap_err();
        assert!(err.to_string().contains("Transmission instance id"));
    }

    #[test]
    fn named_transmission_vault_keys_reject_reserved_and_malformed_ids() {
        let named = |id: &str| NamedTransmissionConfig {
            id: id.into(),
            config: TransmissionConfig {
                url: "http://127.0.0.1:9092/transmission/rpc".into(),
                username: Some("tr".into()),
                password: None,
                read_only: false,
                path_mappings: Vec::new(),
            },
        };
        assert_eq!(
            named("North-1").vault_password_key().as_deref(),
            Some("clients.transmission.north-1.password")
        );
        assert_eq!(
            NamedTransmissionConfig::parse_vault_password_key(
                "clients.transmission.north-1.password"
            )
            .as_deref(),
            Some("north-1")
        );
        for invalid in [
            "",
            "transmission",
            "Transmission",
            "qbittorrent",
            "usenet",
            "all",
            "-bad",
            "a/b",
        ] {
            assert!(
                named(invalid).vault_password_key().is_none(),
                "expected invalid named id {invalid:?} to produce no vault slot"
            );
        }
        for rejected_key in [
            "clients.transmission.password",
            "clients.transmission.transmission.password",
            "clients.transmission.qbittorrent.password",
            "clients.transmission.North.password",
            "clients.transmission..password",
            "clients.transmission.west/2.password",
        ] {
            assert!(
                NamedTransmissionConfig::parse_vault_password_key(rejected_key).is_none(),
                "expected rejected key {rejected_key:?}"
            );
        }
    }

    #[test]
    fn transmission_vault_binding_rejects_legacy_unbound_and_rebound_endpoints() {
        let cfg = TransmissionConfig {
            url: "http://127.0.0.1:9092/transmission/rpc".into(),
            username: Some("admin".into()),
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        };
        // No blob and no binding is clean.
        cfg.validate_vault_password_binding(None, false).unwrap();
        // Legacy unbound vault blob must fail closed.
        let err = cfg.validate_vault_password_binding(None, true).unwrap_err();
        assert!(err.to_string().contains("legacy unbound"));

        let sealed = cfg.vault_password_binding("sealed");
        cfg.validate_vault_password_binding(Some(&sealed), true)
            .unwrap();
        // Missing blob with a sealed marker fails closed.
        assert!(cfg
            .validate_vault_password_binding(Some(&sealed), false)
            .is_err());

        let cleared = cfg.vault_password_binding("cleared");
        cfg.validate_vault_password_binding(Some(&cleared), false)
            .unwrap();
        // Stored blob with a cleared marker fails closed.
        assert!(cfg
            .validate_vault_password_binding(Some(&cleared), true)
            .is_err());

        // Endpoint or username change rejects the prior sealed binding.
        let mut other_url = cfg.clone();
        other_url.url = "http://127.0.0.1:9093/transmission/rpc".into();
        assert!(other_url
            .validate_vault_password_binding(Some(&sealed), true)
            .is_err());

        let mut other_user = cfg.clone();
        other_user.username = Some("other".into());
        assert!(other_user
            .validate_vault_password_binding(Some(&sealed), true)
            .is_err());

        let mut no_user = cfg.clone();
        no_user.username = None;
        assert!(no_user
            .validate_vault_password_binding(Some(&sealed), true)
            .is_err());
    }
}
