//! The admin surface uses explicit, reviewed native methods, never an arbitrary
//! URL, command line or dynamic Rust method. The build derives argument names
//! and types from the same trait implemented by the runtime.
use super::{McpServer, MonarrError, Result};
use monarr_core::{MediaKind, ModuleDescriptor, ModuleId, SearchQuery};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::sync::LazyLock;

include!(concat!(env!("OUT_DIR"), "/native_operations.rs"));

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum IncidentInput {
    List { include_dismissed: bool },
    Submit(Value),
    Retry(String),
    Dismiss(String),
    Resolve { fingerprint: String, reason: String },
}

impl From<IncidentInput> for monarr_kernel::control::IncidentCommand {
    fn from(value: IncidentInput) -> Self {
        match value {
            IncidentInput::List { include_dismissed } => Self::List { include_dismissed },
            IncidentInput::Submit(body) => Self::Submit(body),
            IncidentInput::Retry(id) => Self::Retry(id),
            IncidentInput::Dismiss(id) => Self::Dismiss(Some(id)),
            IncidentInput::Resolve {
                fingerprint,
                reason,
            } => Self::Resolve {
                fingerprint,
                reason,
            },
        }
    }
}

pub(crate) static OPERATIONS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/native_operations.json"
    )))
    .expect("generated operation schemas")
});
static WORKFLOWS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/workflows.json")))
        .expect("validated workflow directory")
});

pub(super) fn definitions() -> [Value; 3] {
    let input = json!({"type":"object","additionalProperties":false,"required":["operation"],
        "properties":{"operation":{"type":"string","minLength":1},"input":{"type":"object"}}});
    let mut action = input.clone();
    action["properties"]["confirm_token"] = json!({"type":"string","minLength":1});
    [
        json!({"name":"monarr_operations","description":"Search native operator commands by name or module. Use directory=workflows to resolve compatibility aliases, reviewed tools, user consent, credential entry and protocols. Workflow names never authorize dispatch.",
            "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "directory":{"type":"string","enum":["commands","workflows"]},
            "search":{"type":"string"},"mode":{"type":"string","enum":["read","write"]},
            "offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":100}}}}),
        json!({"name":"monarr_query","description":"Read one native operator query listed by monarr_operations. Pass its named arguments in input. Omit optional arguments. A Value is the matching native JSON payload.",
            "inputSchema":input}),
        json!({"name":"monarr_action","description":"Review an operator action listed by monarr_operations with named arguments in input. First call validates without dispatch. Confirm the identical input with the returned single-use token to execute. The operation's own dry_run applies independently. Use the vault for secrets.",
            "inputSchema":action}),
    ]
}

fn invalid() -> MonarrError {
    MonarrError::Parse("invalid operation or input, check monarr_operations".into())
}

fn argument<T: DeserializeOwned>(input: &Value, key: &str, optional: bool) -> Result<T> {
    let value = &input[key];
    if !optional && value.is_null() {
        return Err(invalid());
    }
    serde_json::from_value(value.clone())
        .map_err(|_| MonarrError::Parse(format!("invalid argument '{key}'")))
}

fn available(module: &str, modules: &[ModuleDescriptor]) -> bool {
    module == "Core"
        || modules.iter().any(|m| {
            if !m.compiled || !m.enabled {
                return false;
            }
            match module {
                "Library" => matches!(
                    m.id,
                    ModuleId::MediaTv
                        | ModuleId::MediaMovies
                        | ModuleId::MediaMusic
                        | ModuleId::MediaBooks
                        | ModuleId::MediaIllustrated
                ),
                _ => format!("{:?}", m.id) == module,
            }
        })
}

// Reject authority and credentials embedded in arbitrary JSON body arguments.
// The native command still validates its own typed request and object access.
pub(crate) fn validate_input(v: &Value) -> Result<()> {
    match v {
        Value::Object(fields) => {
            if super::is_restricted_catalog_entry(v) {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
            for (key, value) in fields {
                let k = key.replace(['-', '_'], "").to_ascii_lowercase();
                if matches!(
                    k.as_str(),
                    "authorization"
                        | "credential"
                        | "cookie"
                        | "cookies"
                        | "session"
                        | "sessionid"
                        | "apikey"
                        | "password"
                        | "token"
                        | "secret"
                        | "passkey"
                        | "principal"
                        | "principalkey"
                        | "principalid"
                        | "isadmin"
                        | "isprivileged"
                        | "authenticateduserid"
                        | "vaultsecretkey"
                        | "invitecommand"
                        | "rsskey"
                        | "apiuser"
                        | "passphrase"
                        | "authorname"
                        | "actoruserid"
                        | "actorid"
                        | "confirmtoken"
                        | "includerestricted"
                        | "includeadult"
                        | "trusted"
                        | "allowunsafe"
                        | "forcedeleteprotected"
                        | "bypass"
                        | "skipvalidation"
                ) || key.starts_with("__")
                    || k.ends_with("password")
                    || k.ends_with("secret")
                    || k.ends_with("apikey")
                    || (k.ends_with("token") && key != "peer_token")
                {
                    return Err(MonarrError::Policy("identity, credentials and overrides cannot be supplied to an operator action".into()));
                }
                validate_input(value)?;
            }
        }
        Value::Array(rows) => {
            for row in rows {
                validate_input(row)?;
            }
        }
        Value::String(s)
            if s.contains('\0')
                || s.starts_with("cap1.")
                || s.starts_with("scap1.")
                || s.starts_with("svch1.")
                || contains_swarm_token_prefix(s)
                || (s.contains("://")
                    && monarr_core::secret::redact_url_secrets(s).trim_end_matches('/')
                        != s.trim_end_matches('/')) =>
        {
            return Err(invalid());
        }
        _ => {}
    }
    Ok(())
}

fn contains_swarm_token_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    for prefix in [b"scap1.".as_slice(), b"svch1.".as_slice()] {
        let mut i = 0;
        while i + prefix.len() < bytes.len() {
            let at_boundary =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if at_boundary && &bytes[i..i + prefix.len()] == prefix {
                let next = bytes[i + prefix.len()];
                if next.is_ascii_alphanumeric() || matches!(next, b'_' | b'-') {
                    return true;
                }
            }
            i += 1;
        }
    }
    false
}

// Some control-plane methods multiplex private web actions inside a JSON
// argument. A confirmation must never turn these into alternate entry points.
pub(crate) fn validate_operation(name: &str, input: &Value) -> Result<()> {
    validate_input(input)?;
    let req = &input["req"];
    let blocked = match name {
        "guardian_purge_orphans" => input["dry_run"] != true,
        "delete_media_file" => input["opts"] != json!({"delete_from_disk":false}),
        "detach_catalog_item_files_reviewed" => {
            let ids = input["expected_file_ids"].as_array().ok_or_else(invalid)?;
            let mut seen = std::collections::HashSet::new();
            !(1..=500).contains(&ids.len())
                || ids.iter().any(|id| {
                    !id.as_str()
                        .is_some_and(|s| !s.trim().is_empty() && s.len() <= 256 && seen.insert(s))
                })
        }
        "secrets_delete" => {
            let key = input["key"].as_str().ok_or_else(invalid)?;
            monarr_core::validate_secret_key(key)? != key
                || monarr_core::lookup_known_secret(key).is_none()
        }
        "secrets_visibility_set" => match req["action"].as_str() {
            Some("hide" | "show") => {
                let id = req["id"].as_str().ok_or_else(invalid)?;
                monarr_core::validate_secret_key(id)? != id
                    || req.as_object().is_none_or(|o| o.len() != 2)
            }
            Some("reset") => req != &json!({"action":"reset"}),
            _ => true,
        },
        // This route checks the saved mail connection. Never rebind a saved
        // password, weaken sender validation or redirect messages from MCP.
        "onboarding_configure_irc_bridge" => input["body"].as_object().is_none_or(|o| {
            o.is_empty()
                || o.iter().any(|(k, v)| !match k.as_str() {
                    "enabled" | "summarize_with_assistant" => v.is_boolean(),
                    "require_dkim_or_spf_pass" => v == true,
                    "poll_interval_secs" => v.as_u64().is_some_and(|n| (10..=86400).contains(&n)),
                    "context_lines" => v.as_u64().is_some_and(|n| (5..=50).contains(&n)),
                    "max_reply_lines" => v.as_u64().is_some_and(|n| (1..=5).contains(&n)),
                    _ => false,
                })
        }),
        "livetv_endpoints_preview" => input.get("base_url").is_some_and(|v| !v.is_null()),
        "upsert_native_indexer" | "patch_runtime_indexer" => {
            let preset = name == "upsert_native_indexer";
            let body = if preset { req } else { &input["patch"] };
            if body.get("verify").is_some() {
                return Err(MonarrError::Policy(
                    "use monarr_indexer_test for a live probe".into(),
                ));
            }
            // Presets supply their own endpoint and ID. Editing an existing
            // tracker must not redirect its vault slots to another endpoint.
            (preset
                && body["preset_id"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty()))
                || body.as_object().is_none_or(|obj| {
                    obj.keys().any(|k| {
                        !(preset && k == "preset_id"
                            || matches!(
                                k.as_str(),
                                "name"
                                    | "enabled"
                                    | "priority"
                                    | "categories"
                                    | "requests_per_minute"
                                    | "burst"
                                    | "max_queries_per_hour"
                                    | "interactive_reserve"
                                    | "hunt_enabled"
                                    | "seed_ratio"
                                    | "seed_time_mins"
                            ))
                    })
                })
        }
        "guardian_stage_orphans_reviewed" => {
            !input["ids"].as_array().is_some_and(|ids| {
                !ids.is_empty()
                    && ids
                        .iter()
                        .all(|v| v.as_str().is_some_and(|id| !id.trim().is_empty()))
            }) || (input["dry_run"] != true
                && ["policy_digest", "review_digest"]
                    .iter()
                    .any(|k| input[*k].as_str().is_none_or(|s| s.trim().is_empty())))
        }
        "seerr_add_issue_comment" => req.get("user_id").is_some(),
        "notification_upsert_channel" | "racer_upsert_network" => req.get("id").is_some(),
        "subtitles_download" => req["action"].as_str().is_some_and(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "delete_track" | "upsert_provider" | "test_provider"
            )
        }),
        "livetv_dvr_delete_recording" | "livetv_vod_delete_download" => {
            input["delete_file"] != false
        }
        "rss_prune_retention" => input["apply"] != false,
        _ => false,
    };
    if blocked {
        return Err(MonarrError::Policy("this operation requires a reviewed selection or separate configuration. Inspect monarr_operations for the supported arguments".into()));
    }
    Ok(())
}

// Project records before they can enter either JSON-RPC result representation.
// The web UI receives signed relative URLs which are bearer capabilities.
pub(crate) fn project_output(name: &str, value: &mut Value) {
    match name {
        "onboarding_configure_irc_bridge" => {
            *value = json!({"saved":value["ok"]==true,"connection_ok":value["test"]["ok"]==true});
            return;
        }
        "livetv_endpoints_preview" => {
            // Client rows contain credential hashes and URLs contain parts of
            // bearer credentials. Return route templates only.
            *value = json!({"client_found":value["client"].is_object(),
                "lan_access":value["hdhr_allow_lan_unauthenticated"] == true,
                "hdhr":"/hdhr/<client_token>", "m3u":"/livetv/m3u/<client_token>",
                "xmltv":"/livetv/epg/<client_token>.xml", "xc":"/xc"});
            return;
        }
        _ => {}
    }
    fn scrub(v: &mut Value, notifications: bool) {
        match v {
            Value::Object(obj) => {
                obj.retain(|k, _| {
                    !(matches!(
                        k.as_str(),
                        "signed_url"
                            | "signed_poster_url"
                            | "signed_fanart_url"
                            | "signed_artwork_url"
                            | "last_viewed_at"
                            | "vault_secret_key"
                            | "view_count"
                            | "invite_command"
                            | "password_hash"
                            | "authorization"
                            | "cookie"
                            | "session_id"
                    ) || notifications
                        && matches!(
                            k.as_str(),
                            "target" | "config_json" | "last_error" | "error"
                        ))
                });
                for val in obj.values_mut() {
                    scrub(val, notifications);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| scrub(v, notifications)),
            Value::String(s) if s.contains("sig=") && s.contains("/artwork/") => *v = Value::Null,
            _ => {}
        }
    }
    if name == "secrets_test" {
        *value = json!({"ok":value["ok"] == true});
    } else {
        scrub(
            value,
            name.starts_with("notification_") || name == "send_test_notification",
        );
    }
}

fn restrictions(name: &str) -> Option<&'static str> {
    Some(match name {
        "guardian_purge_orphans" => "Only dry_run=true. Expired staged files remain recoverable.",
        "delete_media_file" => "Use item_id and file_id from monarr_item_provenance with opts={\"delete_from_disk\":false}. Removes the catalog link only.",
        "detach_catalog_item_files_reviewed" => "Use the exact TV/movie catalog media_id and all selected expected_file_ids from monarr_item_provenance. Optional is_4k filters membership. Keeps files and seeds.",
        "secrets_visibility_set" => "req uses action=hide or show with id, or action=reset alone. Changes vault display only.",
        "secrets_delete" => "Remove a configured built-in vault slot by key. The review is bound to its current revision. Never supply a credential.",
        "onboarding_configure_irc_bridge" => "Updates saved mail settings and tests the connection. Body allows enabled, summarize_with_assistant, require_dkim_or_spf_pass=true, poll_interval_secs, context_lines and max_reply_lines.",
        "livetv_endpoints_preview" => "Omit base_url. Resolves optional client_id, initializes a device ID if missing and returns credential-free endpoint templates.",
        "upsert_native_indexer" => "Supply preset_id and optional non-secret tuning fields only. The preset sets the endpoint and ID. Probe separately with monarr_indexer_test.",
        "patch_runtime_indexer" => "Allowed fields are name, enabled, priority, categories, requests_per_minute, burst, max_queries_per_hour, interactive_reserve, hunt_enabled, seed_ratio and seed_time_mins.",
        "guardian_stage_orphans_reviewed" => "Select IDs and use dry_run=true first. For live staging supply both review_digest and policy_digest from that result.",
        "notification_upsert_channel" | "racer_upsert_network" => "Create only. Omit id and credentials. Rebinding existing connections requires separate setup.",
        "subtitles_download" => "Provider administration, testing and track deletion require the corresponding admin workflow.",
        "rss_prune_retention" => "Preview only. Pass apply=false.",
        "livetv_dvr_delete_recording" | "livetv_vod_delete_download" => "Metadata only. Pass delete_file=false.",
        "seerr_create_user" => "Supply username with no password. Use monarr_invite_create for enrollment.",
        "seerr_add_issue_comment" => "Supply the comment body only. The service assigns authorship.",
        "assistant_incident" => r#"Use one command such as {"list":{"include_dismissed":false}}, {"submit":{...}}, {"retry":"id"}, {"dismiss":"id"} or {"resolve":{"fingerprint":"...","reason":"..."}}."#,
        _ => return None,
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    directory: Option<String>,
    search: Option<String>,
    mode: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

impl McpServer {
    // Bind consent to the current, non-secret resource identity. A later
    // confirmation re-reads the owner, even on a different HTTP connection.
    async fn operator_review(&self, name: &str, input: &Value) -> Result<Value> {
        match name {
            "secrets_delete" => {
                let status = self.control.secrets_list().await?;
                let slot = status["secrets"]
                    .as_array()
                    .ok_or_else(invalid)?
                    .iter()
                    .find(|s| {
                        s["key"] == input["key"]
                            && s["configured"] == true
                            && s["updated_at"].is_string()
                    })
                    .ok_or_else(|| {
                        MonarrError::Policy("no stored revision for this vault slot".into())
                    })?;
                Ok(json!({"key":slot["key"],"updated_at":slot["updated_at"]}))
            }
            "secrets_visibility_set" => {
                let status = self.control.secrets_list().await?;
                Ok(
                    json!({"hidden_slots":status["hidden_slots"],"shown_slots":status["shown_slots"]}),
                )
            }
            "delete_media_file" | "detach_catalog_item_files_reviewed" => {
                let single = name == "delete_media_file";
                let id = input[if single { "item_id" } else { "media_id" }]
                    .as_str()
                    .ok_or_else(invalid)?;
                let current = self.control.library_item_provenance(id).await?;
                let item = &current["item"];
                if item["id"] != id
                    || !item["updated_at"].is_string()
                    || super::is_restricted_catalog_entry(item)
                {
                    return Err(MonarrError::Policy("catalog item unavailable".into()));
                }
                let mut files = Vec::new();
                for f in current["files"].as_array().ok_or_else(invalid)? {
                    if single && f["media_file_id"] != input["file_id"] {
                        continue;
                    }
                    if !single {
                        if let Some(uhd) = input["is_4k"].as_bool() {
                            let label = f["quality_label"]
                                .as_str()
                                .ok_or_else(invalid)?
                                .to_ascii_lowercase();
                            if uhd != ["2160p", "4k", "uhd"].iter().any(|k| label.contains(k)) {
                                continue;
                            }
                        }
                    }
                    let fid = f["media_file_id"].as_str().ok_or_else(invalid)?;
                    if !single
                        && !input["expected_file_ids"]
                            .as_array()
                            .ok_or_else(invalid)?
                            .iter()
                            .any(|x| x == fid)
                    {
                        return Err(MonarrError::Policy("file selection changed".into()));
                    }
                    files.push(json!({"id":fid,"size":f["size_bytes"],"dev":f["dev"],"ino":f["ino"],
                        "hardlinks":f["nlink"],"path_digest":monarr_core::compute_policy_digest(f["path"].as_str().ok_or_else(invalid)?,None)}));
                }
                if files.is_empty()
                    || files.len()
                        != if single {
                            1
                        } else {
                            input["expected_file_ids"]
                                .as_array()
                                .ok_or_else(invalid)?
                                .len()
                        }
                {
                    return Err(MonarrError::Policy("file selection changed".into()));
                }
                files.sort_unstable_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(
                    json!({"item_id":id,"updated_at":item["updated_at"],"disk_preserved":true,"files":files}),
                )
            }
            _ => Ok(Value::Null),
        }
    }

    pub(super) async fn list_operations(&self, args: Value) -> Result<Value> {
        self.require_operator()?;
        let filter: Filter = serde_json::from_value(args).map_err(|_| invalid())?;
        let offset = filter.offset.unwrap_or(0);
        let limit = filter.limit.unwrap_or(30);
        if !(1..=100).contains(&limit)
            || !matches!(filter.mode.as_deref(), None | Some("read" | "write"))
        {
            return Err(invalid());
        }
        let search = filter.search.unwrap_or_default().to_ascii_lowercase();
        match filter.directory.as_deref() {
            Some("workflows") if filter.mode.is_none() => {
                let mut rows = WORKFLOWS.as_object().unwrap().values().filter(|r| {
                    ["method", "target", "kind"]
                        .iter()
                        .any(|key| r[*key].as_str().is_some_and(|s| s.contains(&search)))
                });
                let total = rows.clone().count();
                let items: Vec<_> = rows.by_ref().skip(offset).take(limit).collect();
                return Ok(json!({"total":total,"offset":offset,"items":items,
                    "guidance":"Use tools/list or the commands directory to check target availability. Workflow names cannot be dispatched."}));
            }
            None | Some("commands") => {}
            _ => return Err(invalid()),
        }
        let modules = self.control.list_modules().await;
        let cfg = self.effective_cfg().await;
        let actions_enabled = !cfg.read_only
            && cfg.require_explicit_confirm_for_destructive
            && self.control.status_json().await?["runtime_mutations_locked"] == false;
        let mut items = Vec::new();
        let mut total = 0;
        for (name, entry) in OPERATIONS.as_object().unwrap() {
            let module = entry["module"].as_str().unwrap();
            if (!name.contains(&search) && !module.to_ascii_lowercase().contains(&search))
                || filter
                    .mode
                    .as_ref()
                    .is_some_and(|mode| entry["mode"] != *mode)
            {
                continue;
            }
            total += 1;
            if total <= offset || items.len() >= limit {
                continue;
            }
            let mut row = entry.clone();
            if let Some(usage) = restrictions(name) {
                row["usage"] = json!(usage);
            }
            row["available"] =
                json!(available(module, &modules) && (entry["mode"] == "read" || actions_enabled));
            row["tool"] = json!(if entry["mode"] == "write" {
                "monarr_action"
            } else {
                "monarr_query"
            });
            items.push(row);
        }
        Ok(json!({"total":total,"offset":offset,"items":items}))
    }

    pub(super) async fn run_operation(
        &self,
        tool: &str,
        args: Value,
        write: bool,
    ) -> Result<Value> {
        self.require_operator()?;
        let name = args["operation"].as_str().ok_or_else(invalid)?;
        let spec = OPERATIONS.get(name).ok_or_else(invalid)?;
        if spec["mode"] != if write { "write" } else { "read" }
            || args
                .as_object()
                .ok_or_else(invalid)?
                .keys()
                .any(|k| k != "input" && k != "operation" && !(write && k == "confirm_token"))
        {
            return Err(invalid());
        }
        let mut input = args.get("input").cloned().unwrap_or_else(|| json!({}));
        let params = spec["arguments"].as_array().ok_or_else(invalid)?;
        if input
            .as_object()
            .ok_or_else(invalid)?
            .keys()
            .any(|k| !params.iter().any(|p| p["name"] == *k))
        {
            return Err(invalid());
        }
        validate_operation(name, &input)?;
        if name == "seerr_add_issue_comment" {
            input["req"]
                .as_object_mut()
                .ok_or_else(invalid)?
                .insert("author_name".into(), json!("Monarr MCP"));
        }
        let modules = self.control.list_modules().await;
        if !available(spec["module"].as_str().ok_or_else(invalid)?, &modules) {
            return Err(MonarrError::Policy(
                "required module is disabled or absent".into(),
            ));
        }
        if write {
            self.native_operation(name, &input, true).await?;
            self.check_read_only(tool, name).await?;
            if !self
                .effective_cfg()
                .await
                .require_explicit_confirm_for_destructive
            {
                return Err(MonarrError::Policy(
                    "operator writes require explicit MCP confirmations enabled".into(),
                ));
            }
            let status = self.control.status_json().await?;
            if status["runtime_mutations_locked"] != false {
                return Err(MonarrError::Policy(
                    "runtime mutation authority is locked or unknown".into(),
                ));
            }
            let review = self.operator_review(name, &input).await?;
            let intent = json!([name, input, self.mcp_principal(), review]);
            let digest = monarr_core::compute_policy_digest(&intent.to_string(), None);
            let action = format!("operator/{name}/{digest}");
            let message =
                "Review the operation and exact input before confirming. No operation has run.";
            match self
                .guard_live_mutation_outcome(tool, &action, &args, message)
                .await?
            {
                super::ConfirmOutcome::Preview(mut preview) => {
                    preview["operation"] = json!(name);
                    if !review.is_null() {
                        preview["review"] = self.fence_payload_live(review).await;
                    }
                    preview["input_digest"] = json!(digest);
                    preview["arguments_validated"] = json!(true);
                    return Ok(preview);
                }
                super::ConfirmOutcome::ConfirmedByToken
                | super::ConfirmOutcome::ApprovedByPolicyOrRemote => {}
                super::ConfirmOutcome::ConfirmationDisabled => {
                    return Err(MonarrError::Policy("explicit confirmation required".into()));
                }
            }
            self.check_read_only(tool, name).await?;
        }
        let result = self
            .native_operation(name, &input, false)
            .await
            .map(|mut value| {
                project_output(name, &mut value);
                value
            });
        self.audit_and_fence(tool, name, false, write, "native operator command", result)
            .await
    }
}

#[cfg(test)]
mod swarm_token_tests {
    use super::*;

    #[test]
    fn validate_input_rejects_cap1_scap1_and_svch1_tokens() {
        for bad in [
            json!({ "note": "cap1.abcDEF_123" }),
            json!({ "note": "scap1.abcDEF_123" }),
            json!({ "note": "svch1.xyz789-000" }),
            json!({ "nested": [{ "msg": "Bearer scap1.abcDEF_123" }] }),
            json!({ "nested": [{ "msg": "code=svch1.xyz789-000" }] }),
        ] {
            assert!(
                validate_input(&bad).is_err(),
                "expected validate_input to reject {bad}"
            );
        }
        assert!(validate_input(&json!({ "note": "normal operator text" })).is_ok());
        assert!(
            validate_input(&json!({ "note": "prefix rule mentions scap1. literally" })).is_ok()
        );
    }
}
