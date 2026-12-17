//! Invite codes are bearer credentials. The administrator can retrieve them
//! in the authenticated portal, but never in tool output, reviews or audits.
use crate::{dispatch::strip_confirm_token, McpServer};
use monarr_core::{MonarrError, Result};
use serde_json::{json, Value};

pub(super) fn schema() -> Value {
    let role = json!({"type":"string","enum":["requester","viewer","manager","admin"]});
    let quota = json!({"type":"integer","minimum":0,"maximum":u32::MAX});
    json!({"type":"object","additionalProperties":false,"properties":{
        "assigned_role":role,"role":role,
        "movie_quota_limit":quota,"tv_quota_limit":quota,"allow_4k_requests":{"type":"boolean"},
        "max_uses":{"type":"integer","minimum":1,"maximum":u32::MAX},
        "expiry_hours":{"type":"integer","minimum":1},
        "note":{"type":"string","description":"Optional non-secret administrator note."},
        "scope":{"type":"object","additionalProperties":false,"minProperties":1,"properties":{
            "provider":{"type":"string","enum":["plex","jellyfin"]},
            "server_instance":{"type":"string","minLength":1,"maxLength":128},
            "library_scopes":{"type":"array","maxItems":64,"items":{"type":"string","minLength":1,"maxLength":64}},
            "allow_playback":{"type":"boolean","default":false}
        }},
        "confirm_token":{"type":"string"}
    }})
}

fn invalid() -> MonarrError {
    MonarrError::Parse("invalid invite role, scope, quota or expiry".into())
}

pub(super) fn request(args: &Value) -> Result<Value> {
    let mut payload = strip_confirm_token(args);
    crate::operations::validate_input(&payload)?;
    let obj = payload.as_object_mut().ok_or_else(invalid)?;
    let properties = &schema()["properties"];
    if obj
        .iter()
        .any(|(k, v)| v.is_null() || properties.get(k).is_none())
    {
        return Err(invalid());
    }
    if let Some(role) = obj.remove("role") {
        if obj.get("assigned_role").is_some_and(|other| other != &role) {
            return Err(invalid());
        }
        obj.insert("assigned_role".into(), role);
    }
    obj.entry("assigned_role").or_insert(json!("requester"));
    obj.insert("created_by_label".into(), json!("Monarr MCP operator"));
    let role = payload["assigned_role"].as_str().ok_or_else(invalid)?;
    if !matches!(role, "requester" | "viewer" | "admin" | "manager")
        || payload.get("note").is_some_and(|v| !v.is_string())
        || payload
            .get("allow_4k_requests")
            .is_some_and(|v| !v.is_boolean())
        || payload
            .get("expiry_hours")
            .is_some_and(|v| v.as_u64().is_none_or(|n| n == 0))
    {
        return Err(invalid());
    }
    for field in ["max_uses", "movie_quota_limit", "tv_quota_limit"] {
        if let Some(v) = payload.get(field) {
            let n = v.as_u64().ok_or_else(invalid)?;
            if n > u32::MAX as u64 || (field == "max_uses" && n == 0) {
                return Err(invalid());
            }
        }
    }
    if let Some(scope) = payload.get("scope") {
        let fields = scope.as_object().ok_or_else(invalid)?;
        let valid = |v: &Value, max: usize| {
            v.as_str().is_some_and(|s| {
                !s.trim().is_empty() && s.trim().len() <= max && !s.chars().any(char::is_control)
            })
        };
        if fields.is_empty()
            || fields.iter().any(|(k, v)| !match k.as_str() {
                "provider" => matches!(v.as_str(), Some("plex" | "jellyfin")),
                "server_instance" => valid(v, 128),
                "allow_playback" => v.is_boolean(),
                "library_scopes" => v
                    .as_array()
                    .is_some_and(|a| a.len() <= 64 && a.iter().all(|v| valid(v, 64))),
                _ => false,
            })
        {
            return Err(invalid());
        }
        let playback = scope["allow_playback"] == true;
        if (matches!(role, "admin" | "manager") && !playback)
            || (playback
                && scope["library_scopes"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty()))
        {
            return Err(MonarrError::Policy(
                "invite role or library restrictions conflict with playback".into(),
            ));
        }
    }
    Ok(payload)
}

pub(super) fn public_invite(row: &Value) -> Value {
    let mut out = json!({});
    for key in [
        "id",
        "assigned_role",
        "movie_quota_limit",
        "tv_quota_limit",
        "allow_4k_requests",
        "max_uses",
        "uses",
        "expires_at",
        "created_at",
    ] {
        if let Some(v) = row.get(key) {
            out[key] = v.clone();
        }
    }
    if let Some(scope) = row["scope"].as_object() {
        out["scope"] = json!({});
        for key in [
            "provider",
            "server_instance",
            "library_scopes",
            "allow_playback",
        ] {
            if let Some(v) = scope.get(key) {
                out["scope"][key] = v.clone();
            }
        }
    }
    out
}

impl McpServer {
    pub(super) async fn invite_list(&self, args: Value) -> Result<Value> {
        self.require_operator()?;
        if args != json!({}) {
            return Err(invalid());
        }
        let raw = self.control.list_invites().await?;
        let rows: Vec<_> = raw
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .map(public_invite)
            .collect();
        Ok(self
            .fence_payload_live(json!({"count":rows.len(),"invites":rows}))
            .await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_invites_bind_actor_validate_roles_and_hide_codes() {
        let valid = json!({"provider":"plex","server_instance":"test","library_scopes":["film"],"allow_playback":false});
        let mut record =
            request(&json!({"role":"viewer","scope":valid,"confirm_token":"not-a-code"})).unwrap();
        assert_eq!(record["assigned_role"], "viewer");
        assert_eq!(record["scope"], valid);
        assert!(record.get("confirm_token").is_none());
        for args in [
            json!({"created_by_user_id":"other"}),
            json!({"created_by":"admin"}),
            json!({"role":"admin","scope":valid}),
            json!({"scope":{"provider":"emby"}}),
            json!({"scope":{"library_scopes":["film"],"allow_playback":true}}),
            json!({"role":"viewer","assigned_role":"manager"}),
            json!({"scope":null}),
        ] {
            assert!(request(&args).is_err());
        }
        for role in ["viewer", "requester", "manager", "admin"] {
            assert_eq!(
                request(&json!({"role":role})).unwrap()["assigned_role"],
                role
            );
        }
        record["code"] = json!("never-return");
        record["note"] = json!("never-return");
        record["scope"]["token"] = json!("never-return");
        assert!(!public_invite(&record).to_string().contains("never-return"));
    }
}
