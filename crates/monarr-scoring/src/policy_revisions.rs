//! Revision guards for declarative inputs and the exact policy rows read
//! before a remote fetch. All comparisons and writes run on the SQLite actor.
use super::*;
use sha2::{Digest, Sha256};

#[path = "profile_bundle.rs"]
mod profile_bundle;
pub use profile_bundle::{
    apply_profile_bundle, apply_profile_bundle_extended, BundleExtendedApply, BundleFormat,
    BundleProfile,
};

pub fn is_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn next_policy_review_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::LazyLock;
    static REVIEW_SEQ: AtomicU64 = AtomicU64::new(1);
    static REVIEW_SEED: LazyLock<String> = LazyLock::new(|| {
        let now_ns = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let pid = std::process::id();
        let ptr = &REVIEW_SEQ as *const AtomicU64 as usize;
        hex::encode(Sha256::digest(format!("{now_ns}:{pid}:{ptr}")))
    });
    let seq = REVIEW_SEQ.fetch_add(1, Ordering::SeqCst);
    hex::encode(Sha256::digest(format!("{}:{seq}", REVIEW_SEED.as_str())))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnrepresentableField {
    pub path: String,
    pub source: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalPolicySnapshot {
    pub source: String,
    pub source_key: String,
    pub kind: MediaKind,
    pub content_digest: String,
    pub revision: String,
    pub local_preview_revision: String,
    pub quality_profile: ArrQualityProfile,
    #[serde(default)]
    pub custom_formats: Vec<CanonicalCustomFormat>,
    #[serde(default)]
    pub delay_profiles: Vec<DelayProfile>,
    #[serde(default)]
    pub release_profiles: Vec<ReleaseProfile>,
    #[serde(default)]
    pub target_tags: Vec<String>,
    #[serde(default)]
    pub score_set: Option<String>,
    #[serde(default)]
    pub unrepresentable_fields: Vec<UnrepresentableField>,
    #[serde(default)]
    pub legacy_bundle: Option<(monarr_core::PolicyBundleSpec, Value)>,
}

impl CanonicalPolicySnapshot {
    pub fn compute_digests(&mut self, active_baseline_revision: &str) -> Result<()> {
        let mut norm_tags: Vec<String> = self
            .target_tags
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        norm_tags.sort_by(|a, b| {
            a.to_ascii_lowercase()
                .cmp(&b.to_ascii_lowercase())
                .then(a.cmp(b))
        });
        norm_tags.dedup();
        self.target_tags = norm_tags;

        let canonical_bytes = serde_json::to_vec(&(
            &self.source,
            &self.source_key,
            self.kind.as_str(),
            &self.revision,
            &self.quality_profile,
            &self.custom_formats,
            &self.delay_profiles,
            &self.release_profiles,
            &self.target_tags,
            &self.score_set,
        ))
        .map_err(db_error)?;
        self.content_digest = hex::encode(Sha256::digest(canonical_bytes));
        let preview_bytes = serde_json::to_vec(&(
            "local-preview-v1",
            &self.source_key,
            active_baseline_revision,
            &self.content_digest,
        ))
        .map_err(db_error)?;
        self.local_preview_revision = hex::encode(Sha256::digest(preview_bytes));
        Ok(())
    }
}

fn db_error(e: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn load(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT value_json FROM kv_settings WHERE key=?1",
        [key],
        |row| row.get(0),
    )
    .optional()
    .map_err(db_error)
}

fn store(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute("INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
        ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
        params![key, value, Utc::now().to_rfc3339()]).map_err(db_error)?;
    Ok(())
}

fn config_hash(row: &PolicySyncConfigRow) -> Result<String> {
    let mut canonical = serde_json::to_value(row).map_err(db_error)?;
    canonical.as_object_mut().unwrap().remove("updated_at");
    Ok(format!(
        r#""{}""#,
        hex::encode(Sha256::digest(canonical.to_string()))
    ))
}

/// Preserve explicit edits made outside the importer. A preview never seeds
/// ownership. An identical legacy row can be adopted on the first live import.
pub async fn import_policy_configs(
    db: &Database,
    rows: &[PolicySyncConfigRow],
    preview: bool,
) -> Result<Vec<String>> {
    let rows = rows.to_vec();
    db.with_conn(move |conn| import_policy_configs_conn(conn, &rows, preview))
        .await
}

fn import_policy_configs_conn(
    conn: &mut Connection,
    rows: &[PolicySyncConfigRow],
    preview: bool,
) -> Result<Vec<String>> {
    let tx = conn.transaction().map_err(db_error)?;
    let mut changed = Vec::new();
    let mut ids = HashSet::new();
    for row in rows {
        if !ids.insert(&row.id) {
            return Err(MonarrError::Policy(
                "duplicate normalized policy instance".into(),
            ));
        }
        let key = format!("policy.yaml.v1.{}", row.id);
        let existing = tx
            .query_row(
                "SELECT id,name,kind,enabled,source_repo,source_branch,delete_old_custom_formats,
                 replace_existing_custom_formats,quality_definition_type,naming_preset_json,
                 quality_profiles_json,custom_formats_json,raw_yaml,updated_at
                 FROM policy_sync_configs WHERE id=?1",
                [&row.id],
                map_policy_sync_config_row,
            )
            .optional()
            .map_err(db_error)?;
        let next = config_hash(row)?;
        let previous = load(&tx, &key)?;
        if let Some(old) = existing {
            let current = config_hash(&old)?;
            if current == next && old.raw_yaml.is_none() {
                if !preview && previous.is_none() {
                    store(&tx, &key, &next)?;
                }
                continue;
            }
            if current != next && previous.as_ref() != Some(&current) {
                return Err(MonarrError::Policy(format!(
                    "local changes in {}, reconcile before importing",
                    row.id
                )));
            }
        }
        changed.push(row.id.clone());
        if !preview {
            write_config(&tx, row)?;
            store(&tx, &key, &next)?;
        }
    }
    tx.commit().map_err(db_error)?;
    Ok(changed)
}

fn query_kind_policy_kvs(
    conn: &Connection,
    kind: MediaKind,
) -> Result<Vec<(String, String, String)>> {
    if !table_exists(conn, "kv_settings")? {
        return Ok(Vec::new());
    }
    let mut own_names = HashSet::new();
    let mut own_ids = HashSet::new();
    let mut other_names = HashSet::new();
    let mut other_ids = HashSet::new();
    if table_exists(conn, "quality_profiles")? {
        let mut stmt = conn
            .prepare("SELECT id, name, kind FROM quality_profiles")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db_error)?;
        for row in rows {
            let (id, name, row_kind_s) = row.map_err(db_error)?;
            if MediaKind::parse(&row_kind_s) == Some(kind) {
                own_ids.insert(id);
                own_names.insert(name.to_ascii_lowercase());
            } else {
                other_ids.insert(id);
                other_names.insert(name.to_ascii_lowercase());
            }
        }
    }

    let mut stmt = conn
        .prepare(
            "SELECT key, value_json, updated_at FROM kv_settings
             WHERE key LIKE 'policy_profile:%' OR key LIKE 'policy.bundle.v1.%'
             ORDER BY key ASC",
        )
        .map_err(db_error)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(db_error)?;
    let mut out = Vec::new();
    for row in rows {
        let (key, val_s, upd_s) = row.map_err(db_error)?;
        let explicit_kind = serde_json::from_str::<Value>(&val_s).ok().and_then(|v| {
            v.get("kind")
                .and_then(Value::as_str)
                .and_then(MediaKind::parse)
        });
        let matched = if let Some(prof_id) = key.strip_prefix("policy.bundle.v1.") {
            explicit_kind == Some(kind)
                || own_ids.contains(prof_id)
                || (explicit_kind.is_none() && !other_ids.contains(prof_id))
        } else if let Some(rest) = key.strip_prefix("policy_profile:") {
            let prefix_kind = rest.split(':').next().and_then(MediaKind::parse);
            if let Some(pk) = prefix_kind.filter(|_| rest.contains(':')) {
                pk == kind
            } else if let Some(ek) = explicit_kind {
                ek == kind
            } else {
                let lower = rest.to_ascii_lowercase();
                own_names.contains(&lower) || !other_names.contains(&lower)
            }
        } else {
            false
        };
        if matched {
            out.push((key, val_s, upd_s));
        }
    }
    Ok(out)
}

pub(super) fn snapshot(conn: &Connection, kind: MediaKind) -> Result<String> {
    let mut h = Sha256::new();
    for (table, sql) in [
        (
            None,
            "SELECT json_array(id,name,profile_json,source_app,trash_id,score_set,managed_by,updated_at) FROM quality_profiles WHERE kind=?1 ORDER BY id",
        ),
        (
            None,
            "SELECT json_array(id,name,specs_json,include_when_renaming,trash_id,default_score,managed_by,trash_scores_json,updated_at) FROM custom_formats WHERE kind=?1 ORDER BY id",
        ),
        (
            None,
            "SELECT json_array(quality_id,title,min_size,max_size,preferred_size,updated_at) FROM quality_definitions WHERE kind=?1 ORDER BY quality_id",
        ),
        (
            None,
            "SELECT json_array(config_json,updated_at) FROM naming_configs WHERE kind=?1",
        ),
        (
            None,
            "SELECT json_array(id,name,enabled,source_repo,source_branch,delete_old_custom_formats,replace_existing_custom_formats,quality_definition_type,naming_preset_json,quality_profiles_json,custom_formats_json,updated_at) FROM policy_sync_configs WHERE kind=?1 ORDER BY id",
        ),
        (
            Some("delay_profiles"),
            "SELECT json_array(id,name,order_index,profile_json,updated_at) FROM delay_profiles WHERE kind=?1 ORDER BY id",
        ),
        (
            Some("release_profiles"),
            "SELECT json_array(id,name,enabled,profile_json,updated_at) FROM release_profiles WHERE kind=?1 ORDER BY id",
        ),
        (
            Some("policy_bundles"),
            "SELECT json_array(id,name,source,profile_name,custom_format_count,revision,bundle_json,updated_at) FROM policy_bundles WHERE target_kind=?1 ORDER BY id",
        ),
    ] {
        if let Some(tbl) = table {
            if !table_exists(conn, tbl)? {
                continue;
            }
        }
        h.update(sql);
        let mut stmt = conn.prepare_cached(sql).map_err(db_error)?;
        let rows = stmt.query_map([kind.as_str()], |r| r.get::<_, String>(0)).map_err(db_error)?;
        for row in rows {
            let row = row.map_err(db_error)?;
            h.update((row.len() as u64).to_le_bytes());
            h.update(row);
        }
    }
    let kv_rows = query_kind_policy_kvs(conn, kind)?;
    if !kv_rows.is_empty() {
        h.update("kv_settings:policy_kind_v1");
        for (k, v, u) in kv_rows {
            let enc = serde_json::json!([k, v, u]).to_string();
            h.update((enc.len() as u64).to_le_bytes());
            h.update(enc);
        }
    }
    Ok(format!(r#""{}""#, hex::encode(h.finalize())))
}

pub fn policy_revision_for_kind_conn(
    conn: &Connection,
    kind: MediaKind,
    scope_key: &str,
) -> Result<PolicyRevision> {
    let key = format!("policy.applied.v1.{scope_key}");
    let before = snapshot(conn, kind)?;
    let matches_applied = load(conn, &key)?.as_ref() == Some(&before);
    Ok(PolicyRevision {
        kind,
        key,
        before,
        matches_applied,
    })
}

pub async fn policy_revision_for_kind(
    db: &Database,
    kind: MediaKind,
    scope_key: &str,
) -> Result<PolicyRevision> {
    let key_owned = scope_key.to_string();
    db.with_conn(move |conn| policy_revision_for_kind_conn(conn, kind, &key_owned))
        .await
}

pub async fn kind_policy_revision_snapshot(db: &Database, kind: MediaKind) -> Result<String> {
    db.with_conn(move |conn| snapshot(conn, kind)).await
}

pub(super) fn capture_active_policy_snapshot_conn(
    conn: &Connection,
    kind: MediaKind,
) -> Result<Value> {
    let qps = query_quality_profiles_conn(conn, Some(kind))?;
    let cfs = query_custom_formats_conn(conn, Some(kind))?;
    let mut dps: Vec<monarr_db::DelayProfileRow> = Vec::new();
    if table_exists(conn, "delay_profiles")? {
        let mut stmt = conn
            .prepare("SELECT id, name, kind, order_index, profile_json, updated_at FROM delay_profiles WHERE kind = ?1 ORDER BY order_index ASC, id ASC")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([kind.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(db_error)?;
        for r in rows {
            let (id, name, kind_s, order_index, profile_s, upd_s) = r.map_err(db_error)?;
            dps.push(monarr_db::DelayProfileRow {
                id,
                name,
                kind: MediaKind::parse(&kind_s).unwrap_or(kind),
                order_index: i32::try_from(order_index).unwrap_or(0),
                profile_json: serde_json::from_str(&profile_s).unwrap_or_else(|_| json!({})),
                updated_at: DateTime::parse_from_rfc3339(&upd_s)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            });
        }
    }
    let mut rps: Vec<monarr_db::ReleaseProfileRow> = Vec::new();
    if table_exists(conn, "release_profiles")? {
        let mut stmt = conn
            .prepare("SELECT id, name, kind, enabled, profile_json, updated_at FROM release_profiles WHERE kind = ?1 ORDER BY id ASC")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([kind.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(db_error)?;
        for r in rows {
            let (id, name, kind_s, enabled, profile_s, upd_s) = r.map_err(db_error)?;
            rps.push(monarr_db::ReleaseProfileRow {
                id,
                name,
                kind: MediaKind::parse(&kind_s).unwrap_or(kind),
                enabled: enabled != 0,
                profile_json: serde_json::from_str(&profile_s).unwrap_or_else(|_| json!({})),
                updated_at: DateTime::parse_from_rfc3339(&upd_s)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            });
        }
    }
    let mut bundles: Vec<(monarr_core::PolicyBundleSpec, Value)> = Vec::new();
    if table_exists(conn, "policy_bundles")? {
        let mut stmt = conn
            .prepare("SELECT id, name, source, target_kind, profile_name, custom_format_count, revision, bundle_json FROM policy_bundles WHERE target_kind = ?1 ORDER BY id ASC")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([kind.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(db_error)?;
        for r in rows {
            let (id, name, source, target_kind_s, profile_name, cf_count, revision, bj_s) =
                r.map_err(db_error)?;
            let spec = monarr_core::PolicyBundleSpec {
                id,
                name,
                source,
                target_kind: MediaKind::parse(&target_kind_s).unwrap_or(kind),
                profile_name,
                custom_format_count: usize::try_from(cf_count).unwrap_or(0),
                revision,
            };
            let bj: Value = serde_json::from_str(&bj_s).unwrap_or_else(|_| json!({}));
            bundles.push((spec, bj));
        }
    }
    let mut qdefs: Vec<Value> = Vec::new();
    if table_exists(conn, "quality_definitions")? {
        let mut stmt = conn
            .prepare("SELECT quality_id, title, min_size, max_size, preferred_size, updated_at FROM quality_definitions WHERE kind = ?1 ORDER BY quality_id ASC")
            .map_err(db_error)?;
        let rows = stmt
            .query_map([kind.as_str()], |r| {
                Ok(json!({
                    "quality_id": r.get::<_, i64>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "min_size": r.get::<_, f64>(2)?,
                    "max_size": r.get::<_, f64>(3)?,
                    "preferred_size": r.get::<_, f64>(4)?,
                    "updated_at": r.get::<_, String>(5)?,
                }))
            })
            .map_err(db_error)?;
        for r in rows {
            qdefs.push(r.map_err(db_error)?);
        }
    }
    let mut naming_cfg: Option<Value> = None;
    if table_exists(conn, "naming_configs")? {
        naming_cfg = conn
            .query_row(
                "SELECT config_json, updated_at FROM naming_configs WHERE kind = ?1",
                [kind.as_str()],
                |r| {
                    Ok(json!({
                        "config_json": r.get::<_, String>(0)?,
                        "updated_at": r.get::<_, String>(1)?,
                    }))
                },
            )
            .optional()
            .map_err(db_error)?;
    }
    let mut kvs: Vec<(String, Value)> = Vec::new();
    for (k, v_s, _) in query_kind_policy_kvs(conn, kind)? {
        let v = serde_json::from_str(&v_s).unwrap_or(Value::String(v_s));
        kvs.push((k, v));
    }
    Ok(json!({
        "kind": kind.as_str(),
        "snapshot_revision": snapshot(conn, kind)?,
        "quality_profiles": qps,
        "custom_formats": cfs,
        "quality_definitions": qdefs,
        "naming_config": naming_cfg,
        "delay_profiles": dps,
        "release_profiles": rps,
        "policy_bundles": bundles,
        "kv_settings": kvs,
    }))
}

pub(super) fn record_prior_revision_snapshot_conn(
    conn: &Connection,
    scope_key: &str,
    kind: MediaKind,
    source: &str,
    prior_digest: &str,
    superseded_by_revision: &str,
) -> Result<()> {
    if !table_exists(conn, "policy_revision_history")? {
        return Ok(());
    }
    let active_snap = capture_active_policy_snapshot_conn(conn, kind)?;
    let policy_revision = active_snap
        .get("snapshot_revision")
        .and_then(Value::as_str)
        .unwrap_or("baseline")
        .to_string();
    let content_digest = if prior_digest.trim().is_empty() {
        policy_revision.clone()
    } else {
        prior_digest.to_string()
    };
    let entry = json!({
        "scope_key": scope_key,
        "kind": kind.as_str(),
        "policy_revision": policy_revision,
        "content_digest": content_digest,
        "source": source,
        "prior_snapshot_json": active_snap,
        "superseded_by_revision": superseded_by_revision,
    });
    Database::record_policy_revision_history_tx(conn, &entry, 10)
}

pub async fn rollback_policy_revision(
    db: &Database,
    scope_key: &str,
    target_revision: Option<&str>,
) -> Result<Value> {
    let scope_owned = scope_key.to_string();
    let target_owned = target_revision.map(ToOwned::to_owned);
    db.with_conn(move |conn| {
        if !table_exists(conn, "policy_revision_history")? {
            return Err(MonarrError::Policy(
                "policy revision history table unavailable".into(),
            ));
        }
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let row = match target_owned.as_deref() {
            Some(rev) => {
                Database::get_policy_revision_history_by_revision_conn(&tx, &scope_owned, rev)?
            }
            None => Database::list_policy_revision_history_conn(&tx, &scope_owned, 1)?
                .into_iter()
                .next(),
        }
        .ok_or_else(|| {
            MonarrError::NotFound(format!(
                "no retained prior policy revision found for '{scope_owned}'"
            ))
        })?;

        let kind_str = row.get("kind").and_then(Value::as_str).unwrap_or("movie");
        let kind = MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Policy(format!("invalid history kind '{kind_str}'")))?;
        let restored_rev = row
            .get("policy_revision")
            .and_then(Value::as_str)
            .unwrap_or("restored")
            .to_string();
        let snap = row
            .get("prior_snapshot_json")
            .ok_or_else(|| MonarrError::Policy("missing prior_snapshot_json".into()))?;

        let qps: Vec<CanonicalQualityProfileRow> = serde_json::from_value(
            snap.get("quality_profiles")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
        .map_err(db_error)?;
        let cfs: Vec<CanonicalCustomFormatRow> = serde_json::from_value(
            snap.get("custom_formats")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
        .map_err(db_error)?;

        let qp_ids: HashSet<String> = qps.iter().map(|p| p.id.clone()).collect();
        let cf_ids: HashSet<String> = cfs.iter().map(|c| c.id.clone()).collect();

        for existing in query_quality_profiles_conn(&tx, Some(kind))? {
            if existing.managed_by != "user" && !qp_ids.contains(&existing.id) {
                if table_exists(&tx, "catalog_items")? {
                    let ref_count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM catalog_items WHERE kind = ?1 AND (quality_profile = ?2 OR quality_profile = ?3)",
                            params![kind.as_str(), existing.id, existing.name],
                            |r| r.get(0),
                        )
                        .map_err(db_error)?;
                    if ref_count > 0 {
                        return Err(MonarrError::Policy(format!(
                            "cannot roll back quality profile '{}' ({}): still referenced by {ref_count} catalog item(s)",
                            existing.name, existing.id
                        )));
                    }
                }
                if table_exists(&tx, "movie_collections")? {
                    let col_refs: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM movie_collections WHERE quality_profile = ?1 OR quality_profile = ?2",
                            params![existing.id, existing.name],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    if col_refs > 0 {
                        return Err(MonarrError::Policy(format!(
                            "cannot roll back quality profile '{}' ({}): still referenced by {col_refs} movie collection(s)",
                            existing.name, existing.id
                        )));
                    }
                }
                tx.execute(
                    "DELETE FROM quality_profiles WHERE id = ?1 AND managed_by != 'user'",
                    params![existing.id],
                )
                .map_err(db_error)?;
            }
        }
        for existing in query_custom_formats_conn(&tx, Some(kind))? {
            if existing.managed_by != "user" && !cf_ids.contains(&existing.id) {
                tx.execute(
                    "DELETE FROM custom_formats WHERE id = ?1 AND managed_by != 'user'",
                    params![existing.id],
                )
                .map_err(db_error)?;
            }
        }
        for cf in &cfs {
            if cf.managed_by != "user" {
                exec_upsert_custom_format(&tx, cf)?;
            }
        }
        for qp in &qps {
            if qp.managed_by != "user" {
                exec_upsert_quality_profile(&tx, qp)?;
            }
        }
        if table_exists(&tx, "quality_definitions")? {
            if let Some(raw_qdefs) = snap.get("quality_definitions").and_then(Value::as_array) {
                tx.execute(
                    "DELETE FROM quality_definitions WHERE kind = ?1",
                    [kind.as_str()],
                )
                .map_err(db_error)?;
                for qd in raw_qdefs {
                    let qid = qd.get("quality_id").and_then(Value::as_i64).unwrap_or(0);
                    let title = qd
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let min_s = qd.get("min_size").and_then(Value::as_f64).unwrap_or(0.0);
                    let max_s = qd.get("max_size").and_then(Value::as_f64).unwrap_or(0.0);
                    let pref_s = qd
                        .get("preferred_size")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let upd = qd
                        .get("updated_at")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| Utc::now().to_rfc3339());
                    tx.execute(
                        "INSERT INTO quality_definitions (kind, quality_id, title, min_size, max_size, preferred_size, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![kind.as_str(), qid, title, min_s, max_s, pref_s, upd],
                    )
                    .map_err(db_error)?;
                }
            }
        }
        if table_exists(&tx, "naming_configs")? {
            if let Some(raw_nc) = snap.get("naming_config") {
                if raw_nc.is_null() {
                    tx.execute(
                        "DELETE FROM naming_configs WHERE kind = ?1",
                        [kind.as_str()],
                    )
                    .map_err(db_error)?;
                } else if let Some(cfg_json) = raw_nc.get("config_json").and_then(Value::as_str) {
                    let upd = raw_nc
                        .get("updated_at")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| Utc::now().to_rfc3339());
                    tx.execute(
                        "INSERT INTO naming_configs (kind, config_json, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(kind) DO UPDATE SET config_json = excluded.config_json, updated_at = excluded.updated_at",
                        params![kind.as_str(), cfg_json, upd],
                    )
                    .map_err(db_error)?;
                }
            }
        }
        if table_exists(&tx, "delay_profiles")? {
            if let Some(raw_dps) = snap.get("delay_profiles") {
                let dps: Vec<monarr_db::DelayProfileRow> =
                    serde_json::from_value(raw_dps.clone()).map_err(db_error)?;
                let dp_ids: HashSet<&str> = dps.iter().map(|d| d.id.as_str()).collect();
                let cur_dp_ids: Vec<String> = {
                    let mut stmt = tx
                        .prepare("SELECT id FROM delay_profiles WHERE kind = ?1")
                        .map_err(db_error)?;
                    let ids = stmt
                        .query_map([kind.as_str()], |r| r.get::<_, String>(0))
                        .map_err(db_error)?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(db_error)?;
                    ids
                };
                for cid in cur_dp_ids {
                    if !dp_ids.contains(cid.as_str()) {
                        tx.execute(
                            "DELETE FROM delay_profiles WHERE id = ?1 AND kind = ?2",
                            params![cid, kind.as_str()],
                        )
                        .map_err(db_error)?;
                    }
                }
                for dp in &dps {
                    Database::upsert_delay_profile_tx(&tx, dp)?;
                }
            }
        }
        if table_exists(&tx, "release_profiles")? {
            if let Some(raw_rps) = snap.get("release_profiles") {
                let rps: Vec<monarr_db::ReleaseProfileRow> =
                    serde_json::from_value(raw_rps.clone()).map_err(db_error)?;
                let rp_ids: HashSet<&str> = rps.iter().map(|r| r.id.as_str()).collect();
                let cur_rp_ids: Vec<String> = {
                    let mut stmt = tx
                        .prepare("SELECT id FROM release_profiles WHERE kind = ?1")
                        .map_err(db_error)?;
                    let ids = stmt
                        .query_map([kind.as_str()], |r| r.get::<_, String>(0))
                        .map_err(db_error)?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(db_error)?;
                    ids
                };
                for cid in cur_rp_ids {
                    if !rp_ids.contains(cid.as_str()) {
                        tx.execute(
                            "DELETE FROM release_profiles WHERE id = ?1 AND kind = ?2",
                            params![cid, kind.as_str()],
                        )
                        .map_err(db_error)?;
                    }
                }
                for rp in &rps {
                    Database::upsert_release_profile_tx(&tx, rp)?;
                }
            }
        }
        if table_exists(&tx, "policy_bundles")? {
            if let Some(raw_bundles) = snap.get("policy_bundles") {
                let bundles: Vec<(monarr_core::PolicyBundleSpec, Value)> =
                    serde_json::from_value(raw_bundles.clone()).map_err(db_error)?;
                let b_ids: HashSet<&str> = bundles.iter().map(|(s, _)| s.id.as_str()).collect();
                let cur_b_ids: Vec<String> = {
                    let mut stmt = tx
                        .prepare("SELECT id FROM policy_bundles WHERE target_kind = ?1")
                        .map_err(db_error)?;
                    let ids = stmt
                        .query_map([kind.as_str()], |r| r.get::<_, String>(0))
                        .map_err(db_error)?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(db_error)?;
                    ids
                };
                for cid in cur_b_ids {
                    if !b_ids.contains(cid.as_str()) {
                        tx.execute(
                            "DELETE FROM policy_bundles WHERE id = ?1 AND target_kind = ?2",
                            params![cid, kind.as_str()],
                        )
                        .map_err(db_error)?;
                    }
                }
                for (spec, bj) in &bundles {
                    Database::upsert_policy_bundle_tx(&tx, spec, bj)?;
                }
            }
        }
        if table_exists(&tx, "kv_settings")? {
            if let Some(raw_kvs) = snap.get("kv_settings") {
                let kvs: Vec<(String, Value)> =
                    serde_json::from_value(raw_kvs.clone()).map_err(db_error)?;
                let keep_keys: HashSet<&str> = kvs.iter().map(|(k, _)| k.as_str()).collect();
                for (cur_k, _, _) in query_kind_policy_kvs(&tx, kind)? {
                    if !keep_keys.contains(cur_k.as_str()) {
                        tx.execute("DELETE FROM kv_settings WHERE key = ?1", [cur_k])
                            .map_err(db_error)?;
                    }
                }
                for (k, v) in &kvs {
                    Database::set_kv_tx(&tx, k, v)?;
                }
            }
        }
        tx.commit().map_err(db_error)?;
        Ok(json!({
            "rolled_back": true,
            "scope_key": scope_owned,
            "kind": kind.as_str(),
            "restored_policy_revision": restored_rev,
        }))
    })
    .await
}

fn profile_hash(conn: &Connection, id: &str) -> Result<Option<String>> {
    conn.query_row("SELECT json_array(profile_json,managed_by,kind,name,score_set,trash_id) FROM quality_profiles WHERE id=?1",
        [id],|r| r.get::<_,String>(0)).optional().map_err(db_error)
        .map(|row| row.map(|v| format!(r#""{}""#, hex::encode(Sha256::digest(v)))))
}

#[derive(Debug, Clone)]
pub struct PolicyRevision {
    kind: MediaKind,
    key: String,
    before: String,
    pub matches_applied: bool,
}

pub(super) fn policy_revision_conn(
    conn: &Connection,
    config: &PolicySyncConfigRow,
) -> Result<PolicyRevision> {
    let key = format!("policy.applied.v1.{}", config.id);
    let expected = config_hash(config)?;
    let current = conn
        .query_row(
            "SELECT id,name,kind,enabled,source_repo,source_branch,delete_old_custom_formats,
             replace_existing_custom_formats,quality_definition_type,naming_preset_json,
             quality_profiles_json,custom_formats_json,raw_yaml,updated_at FROM policy_sync_configs WHERE id=?1",
            [&config.id],
            map_policy_sync_config_row,
        )
        .map_err(db_error)?;
    if config_hash(&current)? != expected {
        return Err(MonarrError::Policy(
            "configuration changed before policy sync".into(),
        ));
    }
    let before = snapshot(conn, config.kind)?;
    let matches_applied = load(conn, &key)?.as_ref() == Some(&before);
    Ok(PolicyRevision {
        kind: config.kind,
        key,
        before,
        matches_applied,
    })
}

pub async fn policy_revision(
    db: &Database,
    config: &PolicySyncConfigRow,
) -> Result<PolicyRevision> {
    let cfg = config.clone();
    db.with_conn(move |conn| policy_revision_conn(conn, &cfg))
        .await
}

impl PolicyRevision {
    /// A preview and a 304 have no write transaction to reject a stale read.
    /// Recheck the same policy rows before reporting either outcome as valid.
    pub async fn ensure_current(&self, db: &Database) -> Result<()> {
        let revision = self.clone();
        db.with_conn(move |conn| revision.check(conn, &[])).await
    }

    pub(super) fn check(
        &self,
        conn: &Connection,
        profiles: &[CanonicalQualityProfileRow],
    ) -> Result<()> {
        if snapshot(conn, self.kind)? != self.before {
            return Err(MonarrError::Policy(
                "policy changed during sync, preview again".into(),
            ));
        }
        for p in profiles {
            if let Some(previous) = load(conn, &format!("policy.profile.v1.{}", p.id))? {
                if profile_hash(conn, &p.id)? != Some(previous) {
                    return Err(MonarrError::Policy(format!(
                        "local profile edits in {}, reconcile before sync",
                        p.id
                    )));
                }
            }
        }
        Ok(())
    }

    pub(super) fn commit(
        &self,
        conn: &Connection,
        profiles: &[CanonicalQualityProfileRow],
    ) -> Result<()> {
        store(conn, &self.key, &snapshot(conn, self.kind)?)?;
        for p in profiles {
            let proof =
                profile_hash(conn, &p.id)?.ok_or_else(|| db_error("missing applied profile"))?;
            store(conn, &format!("policy.profile.v1.{}", p.id), &proof)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_policy_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kv_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_sync_configs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                source_repo TEXT NOT NULL,
                source_branch TEXT NOT NULL,
                delete_old_custom_formats INTEGER NOT NULL,
                replace_existing_custom_formats INTEGER NOT NULL,
                quality_definition_type TEXT,
                naming_preset_json TEXT NOT NULL,
                quality_profiles_json TEXT NOT NULL,
                custom_formats_json TEXT NOT NULL,
                raw_yaml TEXT,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kind, quality_id)
            );
            CREATE TABLE naming_configs (
                kind TEXT PRIMARY KEY,
                config_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_sync_state (
                bundle_id TEXT PRIMARY KEY,
                etag TEXT,
                upstream_sha TEXT,
                last_checked_at TEXT NOT NULL,
                last_applied_at TEXT,
                last_diff_json TEXT NOT NULL,
                tree_sha TEXT,
                file_shas_json TEXT
            );",
        )
        .unwrap();
        conn
    }

    fn load_config(conn: &Connection, id: &str) -> Option<PolicySyncConfigRow> {
        conn.query_row(
            "SELECT id,name,kind,enabled,source_repo,source_branch,delete_old_custom_formats,
             replace_existing_custom_formats,quality_definition_type,naming_preset_json,
             quality_profiles_json,custom_formats_json,raw_yaml,updated_at
             FROM policy_sync_configs WHERE id=?1",
            [id],
            map_policy_sync_config_row,
        )
        .optional()
        .unwrap()
    }

    fn sample_config(id: &str, name: &str, min_score: i32) -> PolicySyncConfigRow {
        PolicySyncConfigRow {
            id: id.to_string(),
            name: name.to_string(),
            kind: MediaKind::Movie,
            enabled: true,
            source_repo: "builtin".to_string(),
            source_branch: "master".to_string(),
            delete_old_custom_formats: false,
            replace_existing_custom_formats: false,
            quality_definition_type: None,
            naming_preset_json: json!({}),
            quality_profiles_json: json!([{ "name": "HD", "min_format_score": min_score }]),
            custom_formats_json: json!([]),
            raw_yaml: None,
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn import_policy_configs_preview_rollback_adoption_and_local_edit_guard() {
        let mut conn = setup_policy_conn();
        let cfg_a = sample_config("recyclarr:movie:a", "a", 10);
        let cfg_b = sample_config("recyclarr:movie:b", "b", 20);

        // 1. Preview reports changes without writing rows or seeding ownership keys.
        let preview =
            import_policy_configs_conn(&mut conn, &[cfg_a.clone(), cfg_b.clone()], true).unwrap();
        assert_eq!(preview, vec!["recyclarr:movie:a", "recyclarr:movie:b"]);
        assert!(load_config(&conn, &cfg_a.id).is_none());
        assert!(load(&conn, "policy.yaml.v1.recyclarr:movie:a")
            .unwrap()
            .is_none());

        // 2. Seed an unadopted legacy row for cfg_a (raw_yaml = None).
        write_config(&conn, &cfg_a).unwrap();

        // Identical import in preview adopts nothing yet; live import adopts cfg_a cleanly.
        let identical_preview =
            import_policy_configs_conn(&mut conn, std::slice::from_ref(&cfg_a), true).unwrap();
        assert!(identical_preview.is_empty());
        assert!(load(&conn, "policy.yaml.v1.recyclarr:movie:a")
            .unwrap()
            .is_none());

        let identical_live =
            import_policy_configs_conn(&mut conn, std::slice::from_ref(&cfg_a), false).unwrap();
        assert!(identical_live.is_empty());
        assert!(load(&conn, "policy.yaml.v1.recyclarr:movie:a")
            .unwrap()
            .is_some());

        // 3. Interrupted multi-config import (trigger failure on second row) rolls back first row too.
        let mut cfg_a_v2 = cfg_a.clone();
        cfg_a_v2.quality_profiles_json = json!([{ "name": "HD", "min_format_score": 50 }]);
        conn.execute_batch(
            "CREATE TRIGGER fail_cfg_b BEFORE INSERT ON policy_sync_configs
             WHEN NEW.id = 'recyclarr:movie:b'
             BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
        )
        .unwrap();

        assert!(
            import_policy_configs_conn(&mut conn, &[cfg_a_v2.clone(), cfg_b.clone()], false)
                .is_err()
        );
        let after_abort = load_config(&conn, &cfg_a.id).unwrap();
        assert_eq!(after_abort.quality_profiles_json[0]["min_format_score"], 10);
        assert!(load_config(&conn, &cfg_b.id).is_none());

        conn.execute_batch("DROP TRIGGER fail_cfg_b").unwrap();

        // 4. Successful multi-config import then identical re-import yields empty diff.
        let applied =
            import_policy_configs_conn(&mut conn, &[cfg_a_v2.clone(), cfg_b.clone()], false)
                .unwrap();
        assert_eq!(applied, vec!["recyclarr:movie:a", "recyclarr:movie:b"]);
        assert!(
            import_policy_configs_conn(&mut conn, &[cfg_a_v2.clone(), cfg_b.clone()], false)
                .unwrap()
                .is_empty()
        );

        // 5. Local edit to cfg_b blocks overwriting cfg_a/cfg_b in both preview and live import,
        //    and rolls back cfg_a changes when cfg_b fails mid-batch.
        let mut local_b = cfg_b.clone();
        local_b.quality_profiles_json = json!([{ "name": "HD", "min_format_score": 777 }]);
        write_config(&conn, &local_b).unwrap();

        let mut cfg_a_v3 = cfg_a_v2.clone();
        cfg_a_v3.quality_profiles_json = json!([{ "name": "HD", "min_format_score": 99 }]);
        let mut cfg_b_v2 = cfg_b.clone();
        cfg_b_v2.quality_profiles_json = json!([{ "name": "HD", "min_format_score": 88 }]);

        let preview_err =
            import_policy_configs_conn(&mut conn, &[cfg_a_v3.clone(), cfg_b_v2.clone()], true)
                .unwrap_err();
        assert!(preview_err.to_string().contains("local changes in"));

        let live_err =
            import_policy_configs_conn(&mut conn, &[cfg_a_v3, cfg_b_v2], false).unwrap_err();
        assert!(live_err.to_string().contains("local changes in"));

        // Neither cfg_a nor cfg_b was overwritten.
        assert_eq!(
            load_config(&conn, &cfg_a.id).unwrap().quality_profiles_json[0]["min_format_score"],
            50
        );
        assert_eq!(
            load_config(&conn, &cfg_b.id).unwrap().quality_profiles_json[0]["min_format_score"],
            777
        );
    }

    #[test]
    fn policy_revision_rejects_concurrent_rule_and_profile_edits_before_apply() {
        let mut conn = setup_policy_conn();
        let cfg = sample_config("recyclarr:movie:main", "main", 0);
        write_config(&conn, &cfg).unwrap();

        let rev = policy_revision_conn(&conn, &cfg).unwrap();
        assert!(!rev.matches_applied);
        rev.check(&conn, &[]).unwrap();

        // Concurrent custom format rule change invalidates check and apply_policy_sync_conn.
        let cf = CanonicalCustomFormatRow {
            id: "trash:movie:cf-1".into(),
            name: "CF One".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: CustomFormat::parse_specifications_canonical_or_arr(
                &json!([{
                    "name": "Rule",
                    "implementation": "ReleaseTitleSpecification",
                    "fields": { "value": "Remux" }
                }]),
                MediaKind::Movie,
            )
            .unwrap(),
            trash_id: Some("cf-1".into()),
            default_score: Some(250),
            managed_by: "trash".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        exec_upsert_custom_format(&conn, &cf).unwrap();

        let err_ensure = rev.check(&conn, &[]).unwrap_err();
        assert!(
            err_ensure
                .to_string()
                .contains("policy changed during sync"),
            "{err_ensure}"
        );

        let mut qp = CanonicalQualityProfileRow {
            id: "policy:movie:hd".into(),
            name: "HD".into(),
            kind: MediaKind::Movie,
            source_app: Some("TRaSH-Guides".into()),
            profile: ArrQualityProfile::preset("HD", MediaKind::Movie),
            trash_id: None,
            score_set: None,
            managed_by: "trash".into(),
            updated_at: Utc::now(),
        };
        qp.profile.format_scores.insert(cf.id.clone(), 250);

        let stale_batch = PolicySyncApplyBatch {
            guard: Some(rev),
            upsert_quality_profiles: vec![qp.clone()],
            ..Default::default()
        };
        let err_apply = apply_policy_sync_conn(&mut conn, &stale_batch).unwrap_err();
        assert!(
            err_apply.to_string().contains("policy changed during sync"),
            "{err_apply}"
        );
        assert!(query_quality_profiles_conn(&conn, Some(MediaKind::Movie))
            .unwrap()
            .is_empty());

        // Fresh revision applies cleanly and records profile ownership proof.
        let rev2 = policy_revision_conn(&conn, &cfg).unwrap();
        let fresh_batch = PolicySyncApplyBatch {
            guard: Some(rev2),
            upsert_quality_profiles: vec![qp.clone()],
            ..Default::default()
        };
        let stats = apply_policy_sync_conn(&mut conn, &fresh_batch).unwrap();
        assert_eq!(stats.upserted_quality_profiles, 1);

        let rev3 = policy_revision_conn(&conn, &cfg).unwrap();
        assert!(rev3.matches_applied);

        // Local profile score edit is preserved and blocks subsequent overwrite even with a new revision.
        let mut edited_qp = qp;
        edited_qp.profile.format_scores.insert(cf.id.clone(), 900);
        exec_upsert_quality_profile(&conn, &edited_qp).unwrap();

        let rev4 = policy_revision_conn(&conn, &cfg).unwrap();
        assert!(!rev4.matches_applied);
        let mut overwrite_qp = edited_qp;
        overwrite_qp.profile.format_scores.insert(cf.id, 100);
        let overwrite_batch = PolicySyncApplyBatch {
            guard: Some(rev4),
            upsert_quality_profiles: vec![overwrite_qp],
            ..Default::default()
        };
        let err_local = apply_policy_sync_conn(&mut conn, &overwrite_batch).unwrap_err();
        assert!(
            err_local.to_string().contains("local profile edits in"),
            "{err_local}"
        );
        let profiles = query_quality_profiles_conn(&conn, Some(MediaKind::Movie)).unwrap();
        let retained =
            resolve_profile_in_slice(&conn, &profiles, MediaKind::Movie, "policy:movie:hd")
                .unwrap()
                .unwrap();
        assert_eq!(
            retained.profile.format_scores.get("trash:movie:cf-1"),
            Some(&900)
        );

        // Kind-associated kv_settings edits (policy_profile:* / policy.bundle.v1.*) invalidate snapshot.
        let before_kv = snapshot(&conn, MediaKind::Movie).unwrap();
        store(&conn, "policy_profile:movie:custom", r#"{"score":42}"#).unwrap();
        let after_kv = snapshot(&conn, MediaKind::Movie).unwrap();
        assert_ne!(before_kv, after_kv);
        // Unrelated kind snapshot stays isolated when key belongs explicitly to movie.
        assert_eq!(snapshot(&conn, MediaKind::Tv).unwrap(), {
            store(&conn, "policy_profile:movie:custom", r#"{"score":99}"#).unwrap();
            snapshot(&conn, MediaKind::Tv).unwrap()
        });
    }
}
