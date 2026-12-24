//! Import list and notification settings: Sonarr/Radarr v3 bodies to and from the stored rows.
//!
//! The control plane replaces a whole row on write, so every request here starts from the stored
//! row and changes only what the client sent. Clients see secrets as a redaction marker; a value
//! that still holds one is what they were shown, not a new value.

use super::{row_text, tag_ids_for_labels, ArrCompatDomain};
use crate::{json_err, monarr_err_response, WebAppState};
use axum::http::StatusCode;
use axum::response::Response;
use monarr_core::redact_url_secrets;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Every masked form contains this word: `[REDACTED]`, `***REDACTED***`, `REDACTED_KEY`, ...
fn is_redacted(value: &str) -> bool {
    value.contains("REDACTED")
}

/// Text of the first of `names` found in the body or in its `fields` list.
fn sent_text(body: &Value, names: &[&str]) -> Option<String> {
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    names
        .iter()
        .find_map(|name| body.get(*name).and_then(text))
        .or_else(|| {
            let fields = body.get("fields").and_then(Value::as_array)?;
            fields.iter().find_map(|f| {
                let name = f.get("name").and_then(Value::as_str)?;
                let wanted = names.iter().any(|n| name.eq_ignore_ascii_case(n));
                f.get("value").filter(|_| wanted).and_then(text)
            })
        })
}

fn sent_bool(body: &Value, names: &[&str]) -> std::result::Result<Option<bool>, String> {
    for name in names {
        match body.get(*name) {
            None | Some(Value::Null) => {}
            Some(Value::Bool(on)) => return Ok(Some(*on)),
            Some(_) => return Err(format!("'{name}' must be true or false")),
        }
    }
    Ok(None)
}

/// Tag labels for the ids (or labels) a client sent.
fn sent_tag_labels(
    sent: &Value,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<Vec<String>, String> {
    let sent = sent
        .as_array()
        .ok_or_else(|| "'tags' must be a list".to_string())?;
    let mut labels: Vec<String> = Vec::with_capacity(sent.len());
    for tag in sent {
        let label = match (tag.as_str(), tag.as_u64()) {
            (Some(label), _) => label.to_string(),
            (_, Some(id)) => labels_by_id
                .get(&id)
                .cloned()
                .ok_or_else(|| format!("tag {id} does not exist"))?,
            _ => return Err("'tags' must hold tag ids".to_string()),
        };
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    Ok(labels)
}

fn stored_labels(row: Option<&Value>, key: &str) -> Vec<String> {
    row.and_then(|r| r.get(key))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

// ---------------------------------------------------------------------------
// Import lists
// ---------------------------------------------------------------------------

pub(crate) async fn import_list_rows(
    st: &WebAppState,
    domain: ArrCompatDomain,
) -> std::result::Result<Vec<Value>, Response> {
    match st
        .control
        .list_import_lists(Some(domain.media_kind()))
        .await
    {
        Ok(v) => Ok(listed_items(&v)),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

/// Rows of a `{"items": [...]}` or plain array answer.
pub(crate) fn listed_items(answer: &Value) -> Vec<Value> {
    answer
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| answer.as_array())
        .cloned()
        .unwrap_or_default()
}

/// Provider behind an `implementation` name from either schema, or a provider's own name.
fn import_list_provider(implementation: &str) -> Option<&'static str> {
    let key: String = implementation
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    Some(match key.as_str() {
        "rss" | "rssfeed" | "rssimport" => "rss",
        "trakt" | "traktlist" | "traktlistimport" => "trakt",
        "imdb" | "imdblist" | "imdblistimport" => "imdb",
        "tmdb" | "tmdblist" | "tmdblistimport" => "tmdb",
        "mdblist" => "mdblist",
        "plexwatchlist" | "pleximport" => "plex_watchlist",
        "stevenlu" | "stevenluimport" => "stevenlu",
        _ => return None,
    })
}

/// User and list of a stored Trakt endpoint such as `users/me/lists/best/items`.
fn trakt_list_of(config: &Value) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = row_text(Some(config), "endpoint")
        .trim_matches('/')
        .split('/')
        .collect();
    match parts.as_slice() {
        ["users", user, "lists", list, ..] => (Some((*user).into()), Some((*list).into())),
        ["lists", list, ..] => (None, Some((*list).into())),
        _ => (None, None),
    }
}

/// The settings of a stored list as schema fields, without secrets.
pub(crate) fn import_list_fields(row: &Value, domain: ArrCompatDomain) -> Value {
    let config = row.get("config_json").unwrap_or(&Value::Null);
    let mut fields = Vec::new();
    let mut push = |name: &str, value: &str| {
        if !value.is_empty() {
            fields.push(json!({ "name": name, "value": value }));
        }
    };
    match row_text(Some(row), "provider") {
        "imdb" | "mdblist" => push("listId", row_text(Some(config), "list_id")),
        "tmdb" => push(
            "listId",
            row_text(Some(config), "endpoint")
                .strip_prefix("list/")
                .unwrap_or_default(),
        ),
        "trakt" => {
            let (user, list) = trakt_list_of(config);
            push("username", &user.unwrap_or_default());
            push("listname", &list.unwrap_or_default());
            if !row_text(Some(config), "client_id").is_empty() {
                push("clientId", "[REDACTED]");
            }
        }
        _ => {}
    }
    let url_field = if domain == ArrCompatDomain::Radarr {
        "link"
    } else {
        "url"
    };
    push(
        url_field,
        &redact_url_secrets(row_text(Some(config), "url")),
    );
    Value::Array(fields)
}

/// Ids of a stored list's tags.
pub(crate) fn import_list_tags(row: &Value, labels_by_id: &HashMap<u64, String>) -> Vec<u64> {
    tag_ids_for_labels(&stored_labels(Some(row), "tags"), labels_by_id)
}

/// A Trakt slug: lower case, with anything but letters, digits and `_` as single dashes.
fn trakt_slug(name: &str) -> String {
    name.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Applies the settings a client sent to the stored `config_json` of a list.
fn import_list_config(
    provider: &str,
    body: &Value,
    mut config: Value,
) -> std::result::Result<Value, String> {
    if !config.is_object() {
        config = json!({});
    }
    let sent = |names: &[&str]| sent_text(body, names).filter(|v| !is_redacted(v));
    let sent_url = sent_text(body, &["url", "link"]).is_some();
    if let Some(url) = sent(&["url", "link"]) {
        if !url::Url::parse(&url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
            return Err("the list URL must be a valid http(s) URL".into());
        }
        config["url"] = json!(url);
    }
    let list_id = sent(&["listId", "list_id"]);
    if let Some(id) = &list_id {
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if !id.chars().all(valid) {
            return Err("'listId' is not a valid list id".into());
        }
    }
    let mut named = false;
    match provider {
        "imdb" | "mdblist" => {
            if let Some(id) = list_id {
                config["list_id"] = json!(id);
                named = true;
            }
        }
        "tmdb" => {
            if let Some(id) = list_id {
                config["endpoint"] = json!(format!("list/{id}"));
                named = true;
            }
        }
        "trakt" => {
            if let Some(id) = sent(&["clientId", "client_id"]) {
                config["client_id"] = json!(id);
            }
            let user = sent(&["username"]);
            let list = sent(&["listname"]);
            if user.is_some() || list.is_some() {
                let (stored_user, stored_list) = trakt_list_of(&config);
                // `user/list` in one field serves clients whose schema has no user name.
                let (user, list) = match list.as_deref().and_then(|l| l.split_once('/')) {
                    Some((user, list)) => (Some(user.to_string()), Some(list.to_string())),
                    None => (user.or(stored_user), list.or(stored_list)),
                };
                let user = trakt_slug(&user.unwrap_or_default());
                let list = trakt_slug(&list.unwrap_or_default());
                let by_id = !list.is_empty() && list.bytes().all(|b| b.is_ascii_digit());
                config["endpoint"] = if !user.is_empty() && !list.is_empty() {
                    json!(format!("users/{user}/lists/{list}/items"))
                } else if by_id {
                    json!(format!("lists/{list}/items"))
                } else {
                    return Err(
                        "a Trakt list needs 'username' and 'listname', or 'listname' as user/list"
                            .into(),
                    );
                };
                named = true;
            }
        }
        _ => {}
    }
    // A stored URL wins over a list id, so it must not outlive the list it was for.
    if named && !sent_url {
        if let Some(obj) = config.as_object_mut() {
            obj.remove("url");
        }
    }
    Ok(config)
}

/// Control-plane request for an import list write. Everything the client left out keeps the value
/// of `existing`.
pub(crate) fn import_list_request(
    body: &Value,
    existing: Option<&Value>,
    domain: ArrCompatDomain,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<Value, String> {
    if !body.is_object() {
        return Err("importlist expects a JSON object".into());
    }
    let mut req = json!({
        "name": "Import List",
        "kind": domain.media_kind().as_str(),
        "enabled": true,
        "enable_auto_add": true,
        "search_on_add": false,
    });
    if let Some(row) = existing {
        for key in [
            "id",
            "name",
            "kind",
            "provider",
            "enabled",
            "enable_auto_add",
            "search_on_add",
            "monitor_mode",
            "quality_profile",
            "root_path",
            "vault_secret_key",
            "sync_interval_secs",
        ] {
            if let Some(v) = row.get(key).filter(|v| !v.is_null()) {
                req[key] = v.clone();
            }
        }
    }
    for (key, names) in [
        ("enabled", &["enabled", "enable"][..]),
        (
            "enable_auto_add",
            &["enableAuto", "enableAutomaticAdd", "enable_auto_add"][..],
        ),
        (
            "search_on_add",
            &["searchForMissingEpisodes", "searchOnAdd", "search_on_add"][..],
        ),
    ] {
        if let Some(on) = sent_bool(body, names)? {
            req[key] = json!(on);
        }
    }
    if let Some(name) = Some(row_text(Some(body), "name").trim()).filter(|n| !n.is_empty()) {
        req["name"] = json!(name);
    }
    if let Some(root) = body
        .get("rootFolderPath")
        .or_else(|| body.get("root_path"))
        .filter(|v| !v.is_null())
    {
        let root = root
            .as_str()
            .ok_or_else(|| "'rootFolderPath' must be text".to_string())?;
        req["root_path"] = json!(root);
    } else if existing.is_none() {
        return Err("'rootFolderPath' is required".into());
    }

    let stored_provider = row_text(existing, "provider").to_string();
    let implementation = [
        row_text(Some(body), "provider"),
        row_text(Some(body), "implementation"),
    ]
    .into_iter()
    .map(str::trim)
    .find(|s| !s.is_empty());
    let provider = match implementation {
        Some(name) => import_list_provider(name)
            .ok_or_else(|| format!("import list implementation '{name}' is not supported"))?,
        None if existing.is_some() => stored_provider.as_str(),
        None => return Err("'implementation' is required".into()),
    };
    let same_provider = existing.is_some() && provider == stored_provider;
    let stored_config = existing
        .filter(|_| same_provider)
        .and_then(|row| row.get("config_json"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let config = import_list_config(provider, body, stored_config)?;
    if !same_provider {
        let has = |key: &str| !row_text(Some(&config), key).is_empty();
        let missing = match provider {
            "rss" if !has("url") => "the feed URL",
            "imdb" | "mdblist" if !has("url") && !has("list_id") => "'listId'",
            // The provider's own name alone means its popular titles; a "list" needs a list.
            "tmdb" if implementation != Some("tmdb") && !has("url") && !has("endpoint") => {
                "'listId'"
            }
            "trakt" if implementation != Some("trakt") && !has("url") && !has("endpoint") => {
                "'listname'"
            }
            _ => "",
        };
        if !missing.is_empty() {
            return Err(format!("this import list needs {missing}"));
        }
    }
    if !provider.is_empty() {
        req["provider"] = json!(provider);
    }
    req["config_json"] = config;

    let stored_tags = stored_labels(existing, "tags");
    req["tags"] = match body.get("tags").filter(|v| !v.is_null()) {
        Some(sent) => {
            let mut tags = sent_tag_labels(sent, labels_by_id)?;
            // Labels without a tag were never shown to the client.
            for label in stored_tags {
                let hidden =
                    tag_ids_for_labels(std::slice::from_ref(&label), labels_by_id).is_empty();
                if hidden && !tags.contains(&label) {
                    tags.push(label);
                }
            }
            json!(tags)
        }
        None => json!(stored_tags),
    };
    Ok(req)
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

/// An `on...` switch, the engine event it stands for, and other names stored channels have for it.
pub(crate) struct NotificationFlag {
    pub(crate) name: &'static str,
    event: &'static str,
    aliases: &'static [&'static str],
}

const ON_GRAB: NotificationFlag = NotificationFlag {
    name: "onGrab",
    event: "media_grabbed",
    aliases: &["grab", "ongrab", "release_grabbed"],
};
const ON_DOWNLOAD: NotificationFlag = NotificationFlag {
    name: "onDownload",
    event: "file_imported",
    aliases: &[
        "import",
        "imported",
        "download",
        "ondownload",
        "media_imported",
    ],
};
const ON_UPGRADE: NotificationFlag = NotificationFlag {
    name: "onUpgrade",
    event: "media_upgraded",
    aliases: &["upgrade", "onupgrade"],
};
const ON_HEALTH_ISSUE: NotificationFlag = NotificationFlag {
    name: "onHealthIssue",
    event: "health_warning",
    aliases: &["health", "onhealthissue", "health_issue"],
};

// Nothing emits an event for a rename or for deleting a single file. Those switches are stored so
// that clients read back what they set.
const SONARR_FLAGS: &[NotificationFlag] = &[
    ON_GRAB,
    ON_DOWNLOAD,
    ON_UPGRADE,
    ON_HEALTH_ISSUE,
    NotificationFlag {
        name: "onSeriesDelete",
        event: "media_deleted",
        aliases: &["delete"],
    },
    NotificationFlag {
        name: "onEpisodeFileDelete",
        event: "episode_file_delete",
        aliases: &["delete"],
    },
];
const RADARR_FLAGS: &[NotificationFlag] = &[
    ON_GRAB,
    ON_DOWNLOAD,
    ON_UPGRADE,
    NotificationFlag {
        name: "onRename",
        event: "rename",
        aliases: &["onrename"],
    },
    NotificationFlag {
        name: "onMovieDelete",
        event: "media_deleted",
        aliases: &["delete", "moviedelete", "onmoviedelete"],
    },
    NotificationFlag {
        name: "onMovieFileDelete",
        event: "movie_file_delete",
        aliases: &["moviefiledelete", "onmoviefiledelete", "file_delete"],
    },
    ON_HEALTH_ISSUE,
];

fn notification_flags(domain: ArrCompatDomain) -> &'static [NotificationFlag] {
    if domain == ArrCompatDomain::Radarr {
        RADARR_FLAGS
    } else {
        SONARR_FLAGS
    }
}

fn is_every_event(event: &str) -> bool {
    event == "*" || event.eq_ignore_ascii_case("all")
}

impl NotificationFlag {
    fn covers(&self, event: &str) -> bool {
        event.eq_ignore_ascii_case(self.event)
            || self.aliases.iter().any(|a| event.eq_ignore_ascii_case(a))
    }

    /// Whether clients see this switch as on. A channel without events gets all of them.
    fn is_on(&self, channel: &Value) -> bool {
        let events = stored_labels(Some(channel), "events");
        channel
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            && (events.is_empty() || events.iter().any(|e| is_every_event(e) || self.covers(e)))
    }
}

/// Writes the `on...` switches of a stored channel into its DTO.
pub(crate) fn set_notification_flags(dto: &mut Value, channel: &Value, domain: ArrCompatDomain) {
    for flag in notification_flags(domain) {
        dto[flag.name] = json!(flag.is_on(channel));
    }
}

/// Control-plane request for a notification write. Everything the client left out, or sent back
/// redacted, keeps the value of `existing`, and so do events no switch of this app stands for.
pub(crate) fn notification_request(
    body: &Value,
    existing: Option<&Value>,
    domain: ArrCompatDomain,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<Value, String> {
    let name = [row_text(Some(body), "name"), row_text(existing, "name")]
        .into_iter()
        .map(str::trim)
        .find(|n| !n.is_empty())
        .ok_or_else(|| "notification requires non-empty 'name'".to_string())?;
    let kind = sent_text(body, &["channelType", "kind"])
        .or_else(|| sent_text(body, &["implementation"]))
        .or_else(|| Some(row_text(existing, "kind").to_string()).filter(|k| !k.is_empty()))
        .unwrap_or_else(|| "webhook".into())
        .to_ascii_lowercase();
    let stored_target = row_text(existing, "target");
    let target = match sent_text(body, &["url", "target", "webhookUrl", "webhook_url"]) {
        Some(target) if !is_redacted(&target) => target,
        Some(_) if stored_target.is_empty() => {
            return Err("the notification 'url' is redacted: send the full URL".into());
        }
        None if stored_target.is_empty() => {
            return Err("notification requires a non-empty 'url' or 'target' field".into());
        }
        _ => stored_target.to_string(),
    };
    if target.chars().any(char::is_control) {
        return Err("notification target contains invalid control characters".into());
    }

    let stored_events = stored_labels(existing, "events");
    let flags = notification_flags(domain);
    let mut changed = existing.is_none();
    let mut selected = Vec::new();
    for flag in flags {
        let shown = existing.is_some_and(|channel| flag.is_on(channel));
        let on = sent_bool(body, &[flag.name])?.unwrap_or(shown);
        changed |= on != shown;
        if on {
            selected.push(flag.event.to_string());
        }
    }
    let was_enabled = existing
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool);
    let sent_enabled = sent_bool(body, &["enabled"])?;
    let (events, enabled) = if changed {
        let mut events = stored_events;
        events.retain(|e| !is_every_event(e) && !flags.iter().any(|f| f.covers(e)));
        events.extend(selected);
        // No events means every event, so a channel with all switches off has to be off itself.
        let enabled = !events.is_empty() && sent_enabled.unwrap_or(true);
        (events, enabled)
    } else {
        let enabled = sent_enabled.or(was_enabled).unwrap_or(true);
        (stored_events, enabled)
    };

    let mut req = json!({
        "name": name,
        "kind": kind,
        "target": target,
        "enabled": enabled,
        "events": events,
        "include_tags": stored_labels(existing, "include_tags"),
    });
    // Only the Radarr DTO shows tags, so only there can a client mean to change them.
    if let Some(sent) = body
        .get("tags")
        .filter(|v| domain == ArrCompatDomain::Radarr && !v.is_null())
    {
        req["include_tags"] = json!(sent_tag_labels(sent, labels_by_id)?);
    }
    if let Some(channel) = existing {
        for key in ["id", "config_json", "rate_limit_rpm", "min_severity"] {
            if let Some(v) = channel.get(key).filter(|v| !v.is_null()) {
                req[key] = v.clone();
            }
        }
    }
    let secret_fields: &[&str] = if domain == ArrCompatDomain::Radarr {
        &["webhookSecret", "secret"]
    } else {
        &["webhookSecret", "secret", "password"]
    };
    if let Some(secret) = sent_text(body, secret_fields).filter(|s| !is_redacted(s)) {
        req["secret"] = json!(secret);
    }
    Ok(req)
}

/// The one item with this numeric id: 404 when none has it, 409 when several do.
pub(crate) fn take_by_compat_id<T>(
    items: impl IntoIterator<Item = T>,
    id: u64,
    resource: &str,
    id_of: impl Fn(&T) -> Option<u64>,
) -> std::result::Result<T, Response> {
    let mut hits = items.into_iter().filter(|item| id_of(item) == Some(id));
    match (hits.next(), hits.next()) {
        (Some(item), None) => Ok(item),
        (None, _) => Err(json_err(
            StatusCode::NOT_FOUND,
            format!("{resource} {id} not found"),
        )),
        (Some(_), Some(_)) => Err(json_err(
            StatusCode::CONFLICT,
            format!("{resource} {id} is ambiguous: more than one entry has this id"),
        )),
    }
}
