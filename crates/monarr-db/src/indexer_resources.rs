//! Authoritative, encrypted Prowlarr configuration. The SQLite transaction
//! serializes ID allocation and reference checks across independent routers.
use crate::Database;
use monarr_core::{
    IndexerResource as Kind, IndexerResourceAction as Action, MonarrError, Result, SecretVault,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const KEY: &str = "indexer.resources.v1";
const STAMP: &str = "indexer.resources.current.v1";
const LEGACY: &str = "prowlarr_v1_compat_store";
const ARCHIVE: &str = "indexer.resources.legacy.v1";
const MASK: &str = "********";

#[derive(Serialize, Deserialize, Default)]
struct Resources {
    #[serde(default)]
    revision: u64,
    next_id: i64,
    tags: Vec<Value>,
    applications: Vec<Value>,
    proxies: Vec<Value>,
    #[serde(default)]
    notifications: Vec<Value>,
}

fn invalid(msg: &str) -> MonarrError {
    MonarrError::Policy(msg.into())
}

fn db_err(err: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(err.to_string())
}

fn field<'a>(row: &'a Value, name: &str) -> Option<&'a Value> {
    row["fields"]
        .as_array()?
        .iter()
        .find(|f| {
            f["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })?
        .get("value")
}

// The remote API key, Monarr callback key and proxy credentials must never
// follow a redacted edit to a different origin. Provision a separate target.
fn validate_destination(kind: Kind, previous: &Value, next: &Value) -> Result<()> {
    let (endpoints, credentials): (&[&str], &[&str]) = match kind {
        Kind::Application => (&["baseUrl", "prowlarrUrl"], &["apiKey", "allowWrites"]),
        Kind::Proxy => (&["host", "port"], &["username", "password"]),
        Kind::Tag | Kind::Notification => return Ok(()),
    };
    if credentials
        .iter()
        .any(|name| field(previous, name).is_some())
        && endpoints
            .iter()
            .any(|name| field(previous, name) != field(next, name))
    {
        return Err(invalid(
            "credentialed destination changes require a new resource",
        ));
    }
    Ok(())
}

fn public_row(kind: Kind, row: &Value) -> Value {
    if kind == Kind::Tag {
        return json!({"id":row["id"],"label":row["label"],"indexerIds":row["indexerIds"].as_array().cloned().unwrap_or_default(), "revision":row["revision"].as_u64().unwrap_or(0)});
    }
    // Do not echo unrecognized provider fields or credentials. An update may
    // round-trip this mask only for an existing field of the same name.
    let mut public = json!({});
    for key in [
        "id",
        "revision",
        "name",
        "implementation",
        "configContract",
        "syncLevel",
        "tags",
        "enable",
        "onGrab",
        "onHealthIssue",
    ] {
        if let Some(v) = row
            .get(key)
            .filter(|v| v.is_string() || v.is_boolean() || v.is_number() || key == "tags")
        {
            public[key] = v.clone();
        }
    }
    if let Some(fields) = row["fields"].as_array() {
        public["fields"] = Value::Array(
            fields
                .iter()
                .map(|f| json!({"name": f["name"],"value": MASK}))
                .collect(),
        );
    }
    if row.get("_legacyCredentials").is_some() {
        public["needsCredentials"] = json!(true);
    }
    public
}

fn field_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut prev_lower_or_digit = false;
    for ch in name.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            prev_lower_or_digit = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower_or_digit && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
        prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_allow_writes_field(name: &str) -> bool {
    let words = field_words(name);
    (words.len() == 2 && words[0] == "allow" && words[1] == "writes")
        || (words.len() == 1 && words[0] == "allowwrites")
}

fn is_credential_field(name: &str) -> bool {
    let words = field_words(name);
    words.iter().any(|w| {
        matches!(
            w.as_str(),
            "apikey"
                | "password"
                | "passkey"
                | "passphrase"
                | "cookie"
                | "cookies"
                | "token"
                | "secret"
                | "username"
                | "bearer"
                | "auth"
                | "session"
                | "sessions"
                | "credential"
                | "credentials"
        )
    }) || words.windows(2).any(|pair| {
        matches!(
            (pair[0].as_str(), pair[1].as_str()),
            ("api", "key") | ("pass", "key") | ("user", "name") | ("private", "key")
        )
    })
}

fn has_credential_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(enabled) => *enabled,
        Value::Number(_) => true,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

impl Resources {
    fn rows(&self, kind: Kind) -> &Vec<Value> {
        match kind {
            Kind::Tag => &self.tags,
            Kind::Proxy => &self.proxies,
            Kind::Application => &self.applications,
            Kind::Notification => &self.notifications,
        }
    }

    fn apply(&mut self, kind: Kind, action: Action) -> Result<(Value, bool)> {
        let missing = || MonarrError::NotFound("indexer resource not found".into());
        let rows = self.rows(kind);
        let find = |id: i64| rows.iter().find(|r| r["id"] == id).ok_or_else(missing);
        let (id, mut body, existing) = match action {
            Action::List => {
                return Ok((
                    Value::Array(rows.iter().map(|r| public_row(kind, r)).collect()),
                    false,
                ))
            }
            Action::Read(id) => return Ok((public_row(kind, find(id)?), false)),
            Action::Delete(id, revision) => {
                if find(id)?["revision"].as_u64().unwrap_or(0) != revision {
                    return Err(invalid("indexer resource revision conflict"));
                }
                if kind == Kind::Tag
                    && self
                        .applications
                        .iter()
                        .chain(&self.proxies)
                        .chain(&self.notifications)
                        .any(|r| {
                            r["tags"]
                                .as_array()
                                .is_some_and(|tags| tags.contains(&json!(id)))
                        })
                {
                    return Err(invalid("tag is still in use"));
                }
                self.rows_mut(kind).retain(|r| r["id"] != id);
                return Ok((json!({"id":id,"deleted":true}), true));
            }
            Action::Create(body) => {
                if body["id"].as_i64().is_some_and(|id| id != 0) {
                    return Err(invalid("use PUT to change an existing resource"));
                }
                (
                    self.next_id
                        .checked_add(1)
                        .ok_or_else(|| invalid("ID space exhausted"))?,
                    body,
                    None,
                )
            }
            Action::Replace(id, body) => {
                if body.get("id").is_some_and(|v| v != &json!(id)) {
                    return Err(invalid("resource ID does not match path"));
                }
                (id, body, Some(find(id)?))
            }
        };
        let object = body
            .as_object_mut()
            .ok_or_else(|| invalid("expected a resource object"))?;
        object.remove("_legacyCredentials");
        object.remove("needsCredentials");
        if existing.is_some() && !object.contains_key("revision") {
            return Err(invalid("indexer resource revision required"));
        }
        if let Some(revision) = object.remove("revision") {
            let current = existing.and_then(|r| r["revision"].as_u64()).unwrap_or(0);
            if revision.as_u64() != Some(current) {
                return Err(invalid("indexer resource revision conflict"));
            }
        }
        let key = if kind == Kind::Tag { "label" } else { "name" };
        let name = body[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid("resource name is required"))?
            .to_owned();
        if let Some(other) = rows.iter().find(|r| {
            r["id"] != id
                && r[key]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&name))
        }) {
            if kind == Kind::Tag && existing.is_none() {
                return Ok((public_row(kind, other), false));
            }
            return Err(invalid("resource already exists"));
        }
        if kind == Kind::Tag {
            let mut indexers = body
                .get("indexerIds")
                .or_else(|| existing.and_then(|r| r.get("indexerIds")))
                .map(|v| serde_json::from_value::<Vec<String>>(v.clone()))
                .transpose()
                .map_err(|_| invalid("expected provider IDs"))?
                .unwrap_or_default();
            if indexers
                .iter()
                .any(|v| v.trim().is_empty() || v.len() > 256 || v.contains(['/', '?', '#', '@']))
            {
                return Err(invalid("invalid provider ID"));
            }
            indexers.sort();
            indexers.dedup();
            body = json!({"label":name,"indexerIds":indexers});
        } else {
            body[key] = json!(name);
            if let Some(previous) = existing {
                // Preserve private provider settings omitted by a redacted GET.
                // An implementation switch requires a separate resource so a
                // new provider can never inherit the previous credentials.
                for key in ["implementation", "configContract"] {
                    if body.get(key).is_some_and(|new| *new != previous[key]) {
                        return Err(invalid("provider changes require a new resource"));
                    }
                }
                if let (Some(old), Some(updated)) = (previous.as_object(), body.as_object_mut()) {
                    for (key, value) in old {
                        updated.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
            if let Some(tags) = body.get("tags") {
                let tags = tags
                    .as_array()
                    .ok_or_else(|| invalid("expected a tag list"))?;
                if tags
                    .iter()
                    .any(|id| !self.tags.iter().any(|t| t["id"] == *id))
                {
                    return Err(invalid("unknown indexer tag"));
                }
            }
            if let Some(fields) = body.get_mut("fields") {
                let mut names = std::collections::HashSet::new();
                for field in fields
                    .as_array_mut()
                    .ok_or_else(|| invalid("expected a field list"))?
                {
                    let name = field["name"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| invalid("invalid field name"))?
                        .to_owned();
                    if !names.insert(name.to_ascii_lowercase()) {
                        return Err(invalid("ambiguous field name"));
                    }
                    if field["value"] == MASK {
                        let previous = existing
                            .and_then(|r| r["fields"].as_array())
                            .and_then(|fs| fs.iter().find(|f| f["name"] == name))
                            .ok_or_else(|| invalid("masked field has no existing value"))?;
                        *field = previous.clone();
                    }
                }
            }
        }
        if let Some(previous) = existing {
            validate_destination(kind, previous, &body)?;
            if let Some(required) = previous["_legacyCredentials"].as_array() {
                let missing = required.iter().filter_map(Value::as_str).any(|name| {
                    field(&body, name)
                        .and_then(Value::as_str)
                        .is_none_or(|v| v.trim().is_empty() || v == MASK)
                });
                if !missing {
                    body.as_object_mut().unwrap().remove("_legacyCredentials");
                } else if body["enable"] != false {
                    return Err(invalid(
                        "legacy credentials must be re-entered before activation",
                    ));
                }
            }
        }
        body["id"] = json!(id);
        if let Some(revision) = existing.and_then(|r| r.get("revision")) {
            body["revision"] = revision.clone();
        }
        if existing == Some(&body) {
            return Ok((public_row(kind, &body), false));
        }
        body["revision"] = json!(self
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("revision exhausted"))?);
        let public = public_row(kind, &body);
        self.next_id = self.next_id.max(id);
        let target = self.rows_mut(kind);
        if let Some(row) = target.iter_mut().find(|row| row["id"] == id) {
            *row = body;
        } else {
            target.push(body);
        }
        Ok((public, true))
    }

    // Preserve all source bytes in an authenticated archive. Rebuild references
    // using newly allocated IDs, even when an active resource has the same label.
    fn import_legacy(&mut self, source: &Value) -> Result<()> {
        let bad = || invalid("invalid legacy indexer store");
        if !source.is_object() {
            return Err(bad());
        }
        let assignments = source
            .get("indexer_tags")
            .map(|v| {
                serde_json::from_value::<std::collections::BTreeMap<String, Vec<i64>>>(v.clone())
            })
            .transpose()
            .map_err(|_| bad())?
            .unwrap_or_default();
        let mut tags = std::collections::BTreeMap::new();
        for (key, kind) in [
            ("tags", Kind::Tag),
            ("applications", Kind::Application),
            ("proxies", Kind::Proxy),
            ("notifications", Kind::Notification),
        ] {
            let Some(values) = source.get(key) else {
                continue;
            };
            for item in values.as_array().ok_or_else(bad)? {
                let old_id = item["id"].as_i64().filter(|n| *n > 0).ok_or_else(bad)?;
                let mut row = item.clone();
                let obj = row.as_object_mut().ok_or_else(bad)?;
                obj.remove("id");
                obj.remove("revision");
                let label = if kind == Kind::Tag { "label" } else { "name" };
                let original = item[label]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(bad)?;
                let mut name = original.to_string();
                for n in 1.. {
                    if !self.rows(kind).iter().any(|r| {
                        r[label]
                            .as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case(&name))
                    }) {
                        break;
                    }
                    name = format!("{original} (legacy {n})");
                }
                row[label] = json!(name);
                let mut credentials = Vec::new();
                if kind == Kind::Tag {
                    row["indexerIds"] = json!(assignments
                        .iter()
                        .filter(|(_, ids)| ids.contains(&old_id))
                        .map(|(id, _)| id)
                        .collect::<Vec<_>>());
                } else {
                    row["enable"] = json!(false);
                    if let Some(ids) = row.get_mut("tags") {
                        for id in ids.as_array_mut().ok_or_else(bad)? {
                            *id = tags
                                .get(&id.as_i64().ok_or_else(bad)?)
                                .cloned()
                                .ok_or_else(bad)?;
                        }
                    }
                    if let Some(fields) = row.get_mut("fields") {
                        for field in fields.as_array_mut().ok_or_else(bad)? {
                            let name = field["name"].as_str().ok_or_else(bad)?.to_owned();
                            if is_allow_writes_field(&name) {
                                field["value"] = json!(false);
                            } else if is_credential_field(&name) {
                                if has_credential_value(&field["value"]) {
                                    credentials.push(name);
                                }
                                field["value"] = Value::Null;
                            }
                        }
                    }
                }
                let (created, changed) = self.apply(kind, Action::Create(row))?;
                if !changed {
                    return Err(bad());
                }
                self.revision = created["revision"].as_u64().ok_or_else(bad)?;
                if kind == Kind::Tag && tags.insert(old_id, created["id"].clone()).is_some() {
                    return Err(bad());
                }
                if !credentials.is_empty() {
                    self.rows_mut(kind).last_mut().ok_or_else(bad)?["_legacyCredentials"] =
                        json!(credentials);
                }
            }
        }
        if assignments
            .values()
            .flatten()
            .any(|id| !tags.contains_key(id))
        {
            return Err(bad());
        }
        Ok(())
    }

    fn rows_mut(&mut self, kind: Kind) -> &mut Vec<Value> {
        match kind {
            Kind::Tag => &mut self.tags,
            Kind::Proxy => &mut self.proxies,
            Kind::Application => &mut self.applications,
            Kind::Notification => &mut self.notifications,
        }
    }
}

impl Database {
    /// Independent hubs must reload their private routing snapshot after
    /// another process changes the authoritative resource revision.
    pub async fn ensure_indexer_revision(&self, revision: u64) -> Result<()> {
        let current = self.get_kv(STAMP).await?.unwrap_or(json!(0));
        if current.as_u64() != Some(revision) {
            return Err(invalid("indexer routing changed, reload required"));
        }
        Ok(())
    }

    /// Compare the encrypted per-application outbox and the active configuration
    /// in one transaction before authorizing a remote side effect.
    pub async fn indexer_delivery(
        &self,
        vault: &SecretVault,
        application_id: i64,
        revision: u64,
        update: Option<(Value, Value)>,
    ) -> Result<Value> {
        let vault = vault.clone();
        self.with_conn(move |conn|{
            let tx=conn.transaction().map_err(db_err)?;
            let read=|key:&str|->Result<Option<Value>>{
                let raw:Option<String>=tx.query_row("SELECT value_json FROM kv_settings WHERE key=?1",[key],|r|r.get(0)).optional().map_err(db_err)?;
                raw.map(|text|{
                    let (ciphertext,nonce):(Vec<u8>,Vec<u8>)=serde_json::from_str(&text).map_err(db_err)?;
                    let plain=vault.open(key,&ciphertext,&nonce)?;
                    serde_json::from_str(plain.expose_secret()).map_err(db_err)
                }).transpose()
            };
            let config=read(KEY)?.ok_or_else(||invalid("missing indexer configuration"))?;
            if config["revision"].as_u64()!=Some(revision) {return Err(invalid("configuration changed during reconciliation"));}
            let key=format!("indexer.delivery.v1.{application_id}");
            let mut state=read(&key)?.unwrap_or_else(||json!({}));
            if let Some((expected,next))=update {
                if expected!=state {return Err(invalid("application delivery changed"));}
                let encrypted=vault.seal(&key,&serde_json::to_string(&next).map_err(db_err)?)?;
                tx.execute("INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
                    ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
                    params![key,serde_json::to_string(&encrypted).map_err(db_err)?,chrono::Utc::now().to_rfc3339()]).map_err(db_err)?;
                state=next;
            }
            tx.commit().map_err(db_err)?;
            Ok(state)
        }).await
    }

    pub async fn indexer_resource(
        &self,
        vault: &SecretVault,
        kind: Kind,
        action: Action,
    ) -> Result<Value> {
        self.indexer_resource_checked(vault, kind, action, |_| Ok(()))
            .await
            .map(|(value, _)| value)
    }

    /// Route compilation runs on the candidate snapshot before commit. The
    /// returned value is private to the dispatcher, never an HTTP response.
    pub async fn indexer_resource_checked<R: Send + 'static>(
        &self,
        vault: &SecretVault,
        kind: Kind,
        action: Action,
        compile: impl FnOnce(&Value) -> Result<R> + Send + 'static,
    ) -> Result<(Value, R)> {
        let vault = vault.clone();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let stored: Option<String> = tx.query_row("SELECT value_json FROM kv_settings WHERE key=?1",
                [KEY], |r| r.get(0)).optional().map_err(db_err)?;
            let mut config = if let Some(data) = stored {
                let (ciphertext,nonce): (Vec<u8>,Vec<u8>) = serde_json::from_str(&data).map_err(db_err)?;
                let plain = vault.open(KEY,&ciphertext,&nonce)?;
                serde_json::from_str::<Resources>(plain.expose_secret()).map_err(db_err)?
            } else { Resources::default() };
            let legacy: Option<String> = tx.query_row("SELECT value_json FROM kv_settings WHERE key=?1",
                [LEGACY], |r| r.get(0)).optional().map_err(db_err)?;
            if let Some(raw) = &legacy {
                config.import_legacy(&serde_json::from_str(raw).map_err(|_|invalid("invalid legacy indexer store"))?)?;
                let archive = vault.seal(ARCHIVE,raw)?;
                tx.execute("INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)",
                    params![ARCHIVE,serde_json::to_string(&archive).map_err(db_err)?,chrono::Utc::now().to_rfc3339()]).map_err(db_err)?;
                tx.execute("DELETE FROM kv_settings WHERE key=?1",[LEGACY]).map_err(db_err)?;
            }
            let mut delete_delivery_key = None;
            if let (Kind::Application, Action::Delete(id,_)) = (kind,&action) {
                let key = format!("indexer.delivery.v1.{id}");
                let stored: Option<String> = tx.query_row("SELECT value_json FROM kv_settings WHERE key=?1",
                    [&key], |r|r.get(0)).optional().map_err(db_err)?;
                if let Some(data) = stored {
                    let (ciphertext,nonce): (Vec<u8>,Vec<u8>) = serde_json::from_str(&data).map_err(db_err)?;
                    let plain = vault.open(&key,&ciphertext,&nonce)?;
                    let ledger:Value = serde_json::from_str(plain.expose_secret()).map_err(db_err)?;
                    if ledger["owned"].as_object().is_none_or(|entries|entries.values().any(|v| !v.is_null())) {
                        return Err(invalid("reconcile managed indexers before deleting the application"));
                    }
                    delete_delivery_key = Some(key);
                }
            }
            let (result, changed) = config.apply(kind,action)?;
            if let Some(delivery_key) = delete_delivery_key {
                tx.execute("DELETE FROM kv_settings WHERE key=?1", [&delivery_key])
                    .map_err(db_err)?;
            }
            if changed {
                config.revision = config.revision.checked_add(1).ok_or_else(|| invalid("revision exhausted"))?;
            }
            let projection = compile(&serde_json::to_value(&config).map_err(db_err)?)?;
            if changed || legacy.is_some() {
                let data = serde_json::to_string(&config).map_err(db_err)?;
                let encrypted = vault.seal(KEY,&data)?;
                tx.execute("INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
                    ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
                    params![KEY,serde_json::to_string(&encrypted).map_err(db_err)?,chrono::Utc::now().to_rfc3339()]).map_err(db_err)?;
            }
            let stamp: Option<String> = tx.query_row("SELECT value_json FROM kv_settings WHERE key=?1",
                [STAMP], |r|r.get(0)).optional().map_err(db_err)?;
            let current = config.revision.to_string();
            if stamp.as_ref() != Some(&current) && (config.revision != 0 || stamp.is_some()) {
                tx.execute("INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
                    ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
                    params![STAMP,current,chrono::Utc::now().to_rfc3339()]).map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            Ok((result, projection))
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn prowlarr_only_one_hub_reserves_an_application_effect() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("competing.db");
        let key = SecretVault::from_raw_key([42; 32]);
        let a = Database::open(&path)?;
        // Each hub uses its own handle to Monarr's exclusive SQLite actor.
        let b = a.clone();
        a.indexer_resource(
            &key,
            Kind::Application,
            Action::Create(json!({"name":"target"})),
        )
        .await?;
        let claim = |marker: &str| {
            Some((
                json!({}),
                json!({"owned":{"tv":{"pending":"create","managed":{"name":marker}}}}),
            ))
        };
        let (left, right) = tokio::join!(
            a.indexer_delivery(&key, 1, 1, claim("left")),
            b.indexer_delivery(&key, 1, 1, claim("right"))
        );
        assert_ne!(left.is_ok(), right.is_ok());
        let stored = b.indexer_delivery(&key, 1, 1, None).await?;
        assert_eq!(stored, left.or(right)?);
        drop(a);
        drop(b);
        let a = Database::open(&path)?;
        let b = a.clone();
        assert_eq!(b.indexer_delivery(&key, 1, 1, None).await?, stored);
        assert!(a
            .indexer_delivery(&key, 1, 1, claim("again"))
            .await
            .is_err());
        assert!(b
            .indexer_resource(&key, Kind::Application, Action::Delete(1, 1))
            .await
            .is_err());
        a.indexer_resource(&key, Kind::Tag, Action::Create(json!({"label":"change"})))
            .await?;
        assert!(b
            .indexer_delivery(&key, 1, 1, Some((stored.clone(), json!({}))))
            .await
            .is_err());
        assert_eq!(a.indexer_delivery(&key, 1, 2, None).await?, stored);
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_legacy_migration_rollback_reentry_and_conflicts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("legacy.db");
        let vault = SecretVault::from_raw_key([1; 32]);
        let db = Database::open(&path)?;
        db.indexer_resource(&vault, Kind::Tag, Action::Create(json!({"label":"series"})))
            .await?;
        let legacy = json!({"next_id":91,"tags":[{"id":41,"label":"series"}],
            "indexer_tags":{"demo":[41]},
            "applications":[{"id":50,"name":"series app","enable":true,"tags":[41],
               "implementation":"Sonarr","syncLevel":"fullSync",
               "fields":[{"name":"apiKey","value":"old-key"},{"name":"allowWrites","value":true}]},
              {"id":51,"name":"alt cred app","enable":true,"tags":[41],
               "implementation":"Radarr","syncLevel":"fullSync",
               "fields":[
                   {"name":"api_key","value":"synthetic-api-key"},
                   {"name":"api-key","value":98765},
                   {"name":"Password","value":"synthetic-password"},
                   {"name":"userName","value":"synthetic-username"},
                   {"name":"access_token","value":"synthetic-token"},
                   {"name":"bearer","value":{"jwt":"synthetic-bearer"}},
                   {"name":"auth","value":true},
                   {"name":"sessions","value":["synthetic-session"]},
                   {"name":"baseUrl","value":"https://radarr.invalid"},
                   {"name":"author","value":"monarr"}
               ]}],
            "proxies":[{"id":55,"name":"legacy proxy","enable":true,"tags":[41],
                "fields":[{"name":"password","value":"old-password"}]},
               {"id":56,"name":"nonsecret proxy","enable":true,"tags":[41],
                "fields":[{"name":"host","value":"proxy.invalid"},{"name":"port","value":8080}]}],
            "notifications":[{"id":90,"name":"notice","tags":[41],"fields":[]}],
            "unknown":{"private":"original"}});
        db.set_kv(LEGACY, &legacy).await?;
        let before = db.get_kv(KEY).await?;
        assert!(db
            .indexer_resource_checked(&vault, Kind::Tag, Action::List, |_| Err::<(), _>(invalid(
                "route conflict"
            )))
            .await
            .is_err());
        assert_eq!(db.get_kv(KEY).await?, before);
        assert_eq!(db.get_kv(LEGACY).await?, Some(legacy.clone()));
        assert!(db.get_kv(ARCHIVE).await?.is_none());
        let tags = db.indexer_resource(&vault, Kind::Tag, Action::List).await?;
        assert_eq!(tags[0]["indexerIds"], json!([]));
        assert_eq!(tags[1]["indexerIds"], json!(["demo"]));
        assert_ne!(tags[1]["label"], tags[0]["label"]);
        assert!(db.get_kv(LEGACY).await?.is_none());
        let archive = db.get_kv(ARCHIVE).await?.unwrap();
        let archive_text = archive.to_string();
        for secret in [
            "old-key",
            "synthetic-api-key",
            "98765",
            "synthetic-password",
            "synthetic-username",
            "synthetic-token",
            "synthetic-bearer",
            "synthetic-session",
        ] {
            assert!(!archive_text.contains(secret));
        }
        let (sealed, nonce): (Vec<u8>, Vec<u8>) = serde_json::from_value(archive).unwrap();
        let original = vault.open(ARCHIVE, &sealed, &nonce)?;
        assert_eq!(
            serde_json::from_str::<Value>(original.expose_secret()).unwrap(),
            legacy
        );
        drop(db);
        let db = Database::open(&path)?;
        assert_eq!(
            db.indexer_resource(&vault, Kind::Tag, Action::List).await?,
            tags
        );
        db.ensure_indexer_revision(7).await?;
        let alt = db
            .indexer_resource(&vault, Kind::Application, Action::Read(4))
            .await?;
        assert_eq!(alt["enable"], false);
        assert_eq!(alt["needsCredentials"], true);
        let alt_text = alt.to_string();
        for secret in [
            "synthetic-api-key",
            "98765",
            "synthetic-password",
            "synthetic-username",
            "synthetic-token",
            "synthetic-bearer",
            "synthetic-session",
        ] {
            assert!(!alt_text.contains(secret));
        }
        let mut alt_enable = alt.clone();
        alt_enable["enable"] = json!(true);
        assert!(db
            .indexer_resource(&vault, Kind::Application, Action::Replace(4, alt_enable))
            .await
            .is_err());
        let mut nonsecret = db
            .indexer_resource(&vault, Kind::Proxy, Action::Read(6))
            .await?;
        assert_eq!(nonsecret["enable"], false);
        assert!(nonsecret.get("needsCredentials").is_none());
        nonsecret["enable"] = json!(true);
        let nonsecret_saved = db
            .indexer_resource(&vault, Kind::Proxy, Action::Replace(6, nonsecret))
            .await?;
        assert_eq!(nonsecret_saved["enable"], true);
        for (kind, id) in [
            (Kind::Application, 3),
            (Kind::Proxy, 5),
            (Kind::Notification, 7),
        ] {
            let mut row = db.indexer_resource(&vault, kind, Action::Read(id)).await?;
            assert_eq!(row["enable"], false);
            assert_eq!(row["tags"], json!([2]));
            if kind == Kind::Notification {
                continue;
            }
            assert_eq!(row["needsCredentials"], true);
            row["enable"] = json!(true);
            row["needsCredentials"] = json!(false);
            assert!(db
                .indexer_resource(&vault, kind, Action::Replace(id, row.clone()))
                .await
                .is_err());
            row["fields"][0]["value"] = json!("replacement");
            let saved = db
                .indexer_resource(&vault, kind, Action::Replace(id, row.clone()))
                .await?;
            assert!(saved.get("needsCredentials").is_none());
            assert!(!saved.to_string().contains("replacement"));
            assert!(db
                .indexer_resource(
                    &vault,
                    kind,
                    Action::Delete(id, row["revision"].as_u64().unwrap())
                )
                .await
                .is_err());
            assert!(db
                .indexer_resource(
                    &vault,
                    kind,
                    Action::Replace(id, json!({"name":"unchecked"}))
                )
                .await
                .is_err());
        }
        assert!(db.ensure_indexer_revision(7).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_masked_update_cannot_redirect_private_credentials() -> Result<()> {
        let db = Database::open_in_memory()?;
        let vault = SecretVault::from_raw_key([17; 32]);
        for (kind, endpoint, credential) in [
            (Kind::Application, "baseUrl", "apiKey"),
            (Kind::Application, "prowlarrUrl", "apiKey"),
            (Kind::Proxy, "host", "password"),
            (Kind::Proxy, "port", "username"),
        ] {
            let mut public = db.indexer_resource(&vault,kind,Action::Create(json!({
                "name":endpoint,"fields":[{"name":endpoint,"value":"original"},{"name":credential,"value":"protected"}]
            }))).await?;
            let id = public["id"].as_i64().unwrap();
            assert_eq!(public["fields"][1]["value"], MASK);
            public["fields"][0]["value"] = json!("changed");
            let before = db.get_kv(KEY).await?;
            assert!(db
                .indexer_resource(&vault, kind, Action::Replace(id, public))
                .await
                .is_err());
            assert_eq!(db.get_kv(KEY).await?, before);
        }
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_encrypted_resources_survive_restart_and_reject_stale_references() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("commands.db");
        let vault = SecretVault::from_raw_key([7; 32]);
        let db = Database::open(&path)?;
        let create = || Action::Create(json!({"label":"hd"}));
        let (a, b) = tokio::join!(
            db.indexer_resource(&vault, Kind::Tag, create()),
            db.indexer_resource(&vault, Kind::Tag, create())
        );
        assert_eq!(a?, b?);
        let body = json!({"name":"test","tags":[1],"implementation":"test","token":"private-value","fields":[{"name":"apiKey","value":"fixture-password"}]});
        let public = db
            .indexer_resource(&vault, Kind::Application, Action::Create(body.clone()))
            .await?;
        assert!(!public.to_string().contains("fixture-password"));
        assert!(!public.to_string().contains("private-value"));
        let mut swapped = public.clone();
        swapped["implementation"] = json!("different");
        assert!(db
            .indexer_resource(&vault, Kind::Application, Action::Replace(2, swapped))
            .await
            .is_err());
        assert!(db
            .indexer_resource(
                &vault,
                Kind::Proxy,
                Action::Create(json!({"name":"proxy","tags":[999]}))
            )
            .await
            .is_err());
        assert!(db
            .indexer_resource(&vault, Kind::Tag, Action::Delete(1, 1))
            .await
            .is_err());
        let snapshot = db.get_kv(KEY).await?;
        drop(db);
        let db = Database::open(&path)?;
        let wrong = SecretVault::from_raw_key([9; 32]);
        assert!(db
            .indexer_resource(&wrong, Kind::Tag, create())
            .await
            .is_err());
        assert_eq!(
            db.indexer_resource(&vault, Kind::Application, Action::Read(2))
                .await?,
            public
        );
        db.indexer_resource(
            &vault,
            Kind::Application,
            Action::Replace(2, public.clone()),
        )
        .await?;
        assert_eq!(snapshot, db.get_kv(KEY).await?);
        let mut edit = public.clone();
        edit["name"] = json!("edited");
        assert!(db
            .indexer_resource_checked(
                &vault,
                Kind::Application,
                Action::Replace(2, edit.clone()),
                |_| Err::<(), _>(invalid("rejected routes"))
            )
            .await
            .is_err());
        assert_eq!(snapshot, db.get_kv(KEY).await?);
        db.indexer_resource(&vault, Kind::Application, Action::Replace(2, edit))
            .await?;
        assert!(db
            .indexer_resource(&vault, Kind::Application, Action::Replace(2, public))
            .await
            .is_err());
        db.indexer_resource(&vault, Kind::Application, Action::Delete(2, 3))
            .await?;
        db.indexer_resource(&vault, Kind::Tag, Action::Delete(1, 1))
            .await?;
        assert!(db
            .indexer_resource(&vault, Kind::Tag, Action::Delete(1, 1))
            .await
            .is_err());
        Ok(())
    }
}
