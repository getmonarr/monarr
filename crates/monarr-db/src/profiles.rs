use crate::{
    collect_rows, parse_rfc3339_utc, BlocklistEntryRow, CustomFormatRow, Database, DelayProfileRow,
    ImportExclusionRow, MovieCollectionRow, PolicySyncStateRow, QualityDefinitionRow,
    QualityProfileRow, ReleaseProfileRow, ReleaseTimingMetric, RetentionQueueRow, RetentionRuleRow,
    SceneMappingRow, TagRow,
};
use chrono::{DateTime, Utc};
use monarr_core::{MediaKind, MonarrError, PolicyBundleSpec, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use uuid::Uuid;

/// The number an app compatible with Sonarr or Radarr knows a tag by.
pub fn tag_compat_id(tag_id: &str, prefix: &str) -> u64 {
    tag_id
        .strip_prefix(prefix)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| monarr_core::deterministic_compat_id(tag_id, 100))
}

impl Database {
    pub fn upsert_policy_bundle_tx(
        conn: &Connection,
        bundle: &PolicyBundleSpec,
        bundle_json: &serde_json::Value,
    ) -> Result<()> {
        let bj =
            serde_json::to_string(bundle_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO policy_bundles (
                id, name, source, target_kind, profile_name,
                custom_format_count, revision, bundle_json, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               source = excluded.source,
               target_kind = excluded.target_kind,
               profile_name = excluded.profile_name,
               custom_format_count = excluded.custom_format_count,
               revision = excluded.revision,
               bundle_json = excluded.bundle_json,
               updated_at = excluded.updated_at",
            params![
                bundle.id,
                bundle.name,
                bundle.source,
                bundle.target_kind.as_str(),
                bundle.profile_name,
                i64::try_from(bundle.custom_format_count).unwrap_or(0),
                bundle.revision,
                bj,
                Utc::now().to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_policy_bundle(
        &self,
        bundle: &PolicyBundleSpec,
        bundle_json: &serde_json::Value,
    ) -> Result<()> {
        let b = bundle.clone();
        let bj = bundle_json.clone();
        self.with_conn(move |conn| Self::upsert_policy_bundle_tx(conn, &b, &bj))
            .await
    }

    pub async fn list_policy_bundles(&self) -> Result<Vec<PolicyBundleSpec>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, source, target_kind, profile_name, custom_format_count, revision
                     FROM policy_bundles ORDER BY name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let kind_s: String = row.get(3)?;
                    Ok(PolicyBundleSpec {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        source: row.get(2)?,
                        target_kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
                        profile_name: row.get(4)?,
                        custom_format_count: usize::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                        revision: row.get(6)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    // ---- Sonarr v4 & Radarr v5 Fidelity Tables (v3) ----

    fn prepare_quality_profile_write(
        r: &QualityProfileRow,
    ) -> Result<(String, String, String, Option<String>, String, String)> {
        let pj = serde_json::to_string(&r.profile_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            r.source_app.clone(),
            pj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_quality_profile(
        conn: &Connection,
        r: &(String, String, String, Option<String>, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO quality_profiles (id, name, kind, source_app, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   source_app = excluded.source_app,
                   profile_json = excluded.profile_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_quality_profile(&self, row: &QualityProfileRow) -> Result<()> {
        let prepared = Self::prepare_quality_profile_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_quality_profile(conn, &prepared))
            .await
    }

    pub async fn upsert_quality_profiles_batch(&self, rows: &[QualityProfileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_quality_profile_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_quality_profile(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// The number that Sonarr and Radarr clients, and saved request rules, know each quality
    /// profile of `kind` by, keyed by stored id.
    ///
    /// The number in `radarr:7` is kept. Any other profile gets one that is stored the first time
    /// it is asked for, so adding or renaming a profile never makes a saved number mean another.
    pub fn quality_profile_numbers(
        conn: &Connection,
        kind: MediaKind,
    ) -> Result<HashMap<String, u64>> {
        let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
        let own_prefix = if kind == MediaKind::Movie {
            "radarr:"
        } else {
            "sonarr:"
        };
        let mut stmt = conn
            .prepare_cached("SELECT id FROM quality_profiles WHERE kind = ?1 ORDER BY name ASC")
            .map_err(db_err)?;
        let ids: Vec<String> = collect_rows(&mut stmt, params![kind.as_str()], |r| r.get(0))?;
        let key = format!("quality_profile_numbers:{}", kind.as_str());
        let mut stored: HashMap<String, u64> = conn
            .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
            .and_then(|mut stmt| stmt.query_row([&key], |r| r.get::<_, String>(0)).optional())
            .map_err(db_err)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|e| MonarrError::Database(format!("{key}: {e}")))?
            .unwrap_or_default();

        let mut numbers = HashMap::with_capacity(ids.len());
        let mut unnumbered = Vec::new();
        for (place, id) in ids.into_iter().enumerate() {
            let own = id
                .strip_prefix(own_prefix)
                .and_then(|n| n.parse::<u64>().ok())
                .filter(|n| *n > 0);
            match own.or_else(|| stored.get(&id).copied()) {
                Some(number) => {
                    numbers.insert(id, number);
                }
                None => unnumbered.push((place, id)),
            }
        }
        if unnumbered.is_empty() {
            return Ok(numbers);
        }
        // Until now the number was 100 plus the place in the list. Clients have saved those.
        let next = stored.values().max().map(|highest| highest + 1);
        for (place, id) in unnumbered {
            let mut number = next.unwrap_or(100 + place as u64);
            while numbers
                .values()
                .chain(stored.values())
                .any(|n| *n == number)
            {
                number += 1;
            }
            stored.insert(id.clone(), number);
            numbers.insert(id, number);
        }
        let raw =
            serde_json::to_string(&stored).map_err(|e| MonarrError::Database(e.to_string()))?;
        Self::set_kv_serialized_conn(conn, &key, &raw)?;
        Ok(numbers)
    }

    pub async fn list_quality_profiles(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<QualityProfileRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, source_app, profile_json, updated_at
                     FROM quality_profiles WHERE kind = ?1 ORDER BY name ASC"
                } else {
                    "SELECT id, name, kind, source_app, profile_json, updated_at
                     FROM quality_profiles ORDER BY kind ASC, name ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                let rows = if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)?
                } else {
                    collect_rows(&mut stmt, [], map_raw)?
                };
                let mut numbers = HashMap::new();
                for row in &rows {
                    if let Some(k) = MediaKind::parse(&row.2) {
                        if !numbers.contains_key(&row.0) {
                            numbers.extend(Self::quality_profile_numbers(conn, k)?);
                        }
                    }
                }
                Ok((rows, numbers))
            },
            |(raw, numbers)| {
                Ok(raw
                    .into_iter()
                    .map(|r| QualityProfileRow {
                        compat_id: numbers.get(&r.0).copied().unwrap_or_default(),
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Movie),
                        source_app: r.3,
                        profile_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    fn exec_upsert_quality_definition(conn: &Connection, r: &QualityDefinitionRow) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO quality_definitions (kind, quality_id, title, min_size, max_size, preferred_size, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(kind, quality_id) DO UPDATE SET
                   title = excluded.title,
                   min_size = excluded.min_size,
                   max_size = excluded.max_size,
                   preferred_size = excluded.preferred_size,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.kind.as_str(),
            i64::from(r.quality_id),
            r.title,
            r.min_size,
            r.max_size,
            r.preferred_size,
            r.updated_at.to_rfc3339(),
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_quality_definition(&self, row: &QualityDefinitionRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_quality_definition(conn, &r))
            .await
    }

    pub async fn upsert_quality_definitions_batch(
        &self,
        rows: &[QualityDefinitionRow],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_quality_definition(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_quality_definitions(
        &self,
        kind: MediaKind,
    ) -> Result<Vec<QualityDefinitionRow>> {
        let kind_s = kind.as_str().to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT kind, quality_id, title, min_size, max_size, preferred_size, updated_at
                     FROM quality_definitions WHERE kind = ?1 ORDER BY quality_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![kind_s], |row| {
                    let ks: String = row.get(0)?;
                    let up: String = row.get(6)?;
                    Ok(QualityDefinitionRow {
                        kind: MediaKind::parse(&ks).unwrap_or(MediaKind::Movie),
                        quality_id: row.get::<_, i64>(1)?.max(0) as u32,
                        title: row.get(2)?,
                        min_size: row.get(3)?,
                        max_size: row.get(4)?,
                        preferred_size: row.get(5)?,
                        updated_at: DateTime::parse_from_rfc3339(&up)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_quality_profile_by_name(
        &self,
        kind: MediaKind,
        name: &str,
    ) -> Result<Option<QualityProfileRow>> {
        let target = name.trim().to_ascii_lowercase();
        let all = self.list_quality_profiles(Some(kind)).await?;
        Ok(all
            .into_iter()
            .find(|p| p.name.to_ascii_lowercase() == target || p.id.to_ascii_lowercase() == target))
    }

    fn prepare_custom_format_write(
        r: &CustomFormatRow,
    ) -> Result<(String, String, String, i64, String, String)> {
        let sj = serde_json::to_string(&r.specs_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            i64::from(r.include_when_renaming),
            sj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_custom_format(
        conn: &Connection,
        r: &(String, String, String, i64, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO custom_formats (id, name, kind, include_when_renaming, specs_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   include_when_renaming = excluded.include_when_renaming,
                   specs_json = excluded.specs_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_custom_format(&self, row: &CustomFormatRow) -> Result<()> {
        let prepared = Self::prepare_custom_format_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_custom_format(conn, &prepared))
            .await
    }

    pub async fn upsert_custom_formats_batch(&self, rows: &[CustomFormatRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_custom_format_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_custom_format(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_custom_formats(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<CustomFormatRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, include_when_renaming, specs_json, updated_at
                     FROM custom_formats WHERE kind = ?1 ORDER BY name ASC"
                } else {
                    "SELECT id, name, kind, include_when_renaming, specs_json, updated_at
                     FROM custom_formats ORDER BY kind ASC, name ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| CustomFormatRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Movie),
                        include_when_renaming: r.3 != 0,
                        specs_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    fn prepare_delay_profile_write(
        r: &DelayProfileRow,
    ) -> Result<(String, String, String, i64, String, String)> {
        let pj = serde_json::to_string(&r.profile_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            i64::from(r.order_index),
            pj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_delay_profile(
        conn: &Connection,
        r: &(String, String, String, i64, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO delay_profiles (id, name, kind, order_index, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   order_index = excluded.order_index,
                   profile_json = excluded.profile_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub fn upsert_delay_profile_tx(conn: &Connection, row: &DelayProfileRow) -> Result<()> {
        let prepared = Self::prepare_delay_profile_write(row)?;
        Self::exec_upsert_delay_profile(conn, &prepared)
    }

    pub async fn upsert_delay_profile(&self, row: &DelayProfileRow) -> Result<()> {
        let prepared = Self::prepare_delay_profile_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_delay_profile(conn, &prepared))
            .await
    }

    pub async fn upsert_delay_profiles_batch(&self, rows: &[DelayProfileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_delay_profile_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_delay_profile(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_delay_profiles(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<DelayProfileRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, order_index, profile_json, updated_at
                     FROM delay_profiles WHERE kind = ?1 ORDER BY order_index ASC"
                } else {
                    "SELECT id, name, kind, order_index, profile_json, updated_at
                     FROM delay_profiles ORDER BY kind ASC, order_index ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| DelayProfileRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Movie),
                        order_index: r.3 as i32,
                        profile_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    fn prepare_release_profile_write(
        r: &ReleaseProfileRow,
    ) -> Result<(String, String, String, i64, String, String)> {
        let pj = serde_json::to_string(&r.profile_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok((
            r.id.clone(),
            r.name.clone(),
            r.kind.as_str().to_string(),
            i64::from(r.enabled),
            pj,
            r.updated_at.to_rfc3339(),
        ))
    }

    fn exec_upsert_release_profile(
        conn: &Connection,
        r: &(String, String, String, i64, String, String),
    ) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO release_profiles (id, name, kind, enabled, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   kind = excluded.kind,
                   enabled = excluded.enabled,
                   profile_json = excluded.profile_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![r.0, r.1, r.2, r.3, r.4, r.5])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub fn upsert_release_profile_tx(conn: &Connection, row: &ReleaseProfileRow) -> Result<()> {
        let prepared = Self::prepare_release_profile_write(row)?;
        Self::exec_upsert_release_profile(conn, &prepared)
    }

    pub async fn upsert_release_profile(&self, row: &ReleaseProfileRow) -> Result<()> {
        let prepared = Self::prepare_release_profile_write(row)?;
        self.with_conn(move |conn| Self::exec_upsert_release_profile(conn, &prepared))
            .await
    }

    pub async fn upsert_release_profiles_batch(&self, rows: &[ReleaseProfileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(rows.len());
        for r in rows {
            batch.push(Self::prepare_release_profile_write(r)?);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_release_profile(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_release_profiles(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<ReleaseProfileRow>> {
        self.with_conn_map(
            move |conn| {
                let sql = if kind.is_some() {
                    "SELECT id, name, kind, enabled, profile_json, updated_at
                     FROM release_profiles WHERE kind = ?1 ORDER BY name ASC"
                } else {
                    "SELECT id, name, kind, enabled, profile_json, updated_at
                     FROM release_profiles ORDER BY kind ASC, name ASC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                };
                if let Some(k) = kind {
                    collect_rows(&mut stmt, params![k.as_str()], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| ReleaseProfileRow {
                        id: r.0,
                        name: r.1,
                        kind: MediaKind::parse(&r.2).unwrap_or(MediaKind::Tv),
                        enabled: r.3 != 0,
                        profile_json: serde_json::from_str(&r.4).unwrap_or_default(),
                        updated_at: parse_rfc3339_utc(&r.5),
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn upsert_naming_config(
        &self,
        kind: MediaKind,
        config_json: &serde_json::Value,
    ) -> Result<()> {
        let kind_s = kind.as_str().to_string();
        let cj =
            serde_json::to_string(config_json).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO naming_configs (kind, config_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(kind) DO UPDATE SET
                   config_json = excluded.config_json,
                   updated_at = excluded.updated_at",
                params![kind_s, cj, Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_naming_config(&self, kind: MediaKind) -> Result<Option<serde_json::Value>> {
        let kind_s = kind.as_str().to_string();
        self.with_conn(move |conn| {
            let s: Option<String> = conn
                .query_row(
                    "SELECT config_json FROM naming_configs WHERE kind = ?1",
                    params![kind_s],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(s.and_then(|v| serde_json::from_str(&v).ok()))
        })
        .await
    }

    pub async fn record_release_timing_metric(&self, m: &ReleaseTimingMetric) -> Result<()> {
        let m = m.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO release_timing_metrics (
                    id, source, tracker, catalog_item_id, series_title, network, origin_tz,
                    season, episode, release_title, release_group,
                    scheduled_air_utc, scheduled_local_iso, first_seen_utc, lag_minutes, is_dst
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    m.id,
                    m.source,
                    m.tracker,
                    m.catalog_item_id,
                    m.series_title,
                    m.network,
                    m.origin_tz,
                    m.season,
                    m.episode,
                    m.release_title,
                    m.release_group,
                    m.scheduled_air_utc.to_rfc3339(),
                    m.scheduled_local_iso,
                    m.first_seen_utc.to_rfc3339(),
                    m.lag_minutes,
                    if m.is_dst { 1i64 } else { 0i64 },
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_release_timing_metrics(
        &self,
        limit: usize,
    ) -> Result<Vec<ReleaseTimingMetric>> {
        let cap = i64::try_from(limit.clamp(1, 10_000)).unwrap_or(10_000);
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, source, tracker, catalog_item_id, series_title, network, origin_tz,
                            season, episode, release_title, release_group,
                            scheduled_air_utc, scheduled_local_iso, first_seen_utc, lag_minutes, is_dst
                     FROM release_timing_metrics
                     ORDER BY first_seen_utc DESC
                     LIMIT ?1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![cap], |r| {
                    let air_s: String = r.get(11)?;
                    let seen_s: String = r.get(13)?;
                    let dst_i: i64 = r.get(15)?;
                    Ok(ReleaseTimingMetric {
                        id: r.get(0)?,
                        source: r.get(1)?,
                        tracker: r.get(2)?,
                        catalog_item_id: r.get(3)?,
                        series_title: r.get(4)?,
                        network: r.get(5)?,
                        origin_tz: r.get(6)?,
                        season: r.get(7)?,
                        episode: r.get(8)?,
                        release_title: r.get(9)?,
                        release_group: r.get(10)?,
                        scheduled_air_utc: DateTime::parse_from_rfc3339(&air_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        scheduled_local_iso: r.get(12)?,
                        first_seen_utc: DateTime::parse_from_rfc3339(&seen_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                        lag_minutes: r.get(14)?,
                        is_dst: dst_i != 0,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_scene_mapping(&self, row: &SceneMappingRow) -> Result<()> {
        let r = row.clone();
        let tvdb_i64 = i64::try_from(r.tvdb_id)
            .map_err(|_| MonarrError::Parse("scene mapping tvdb_id exceeds i64::MAX".into()))?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO scene_mappings (
                    id, tvdb_id, title, parse_term, search_term,
                    season_number, scene_season_number, scene_origin, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title,
                   parse_term = excluded.parse_term,
                   search_term = excluded.search_term,
                   season_number = excluded.season_number,
                   scene_season_number = excluded.scene_season_number,
                   scene_origin = excluded.scene_origin,
                   updated_at = excluded.updated_at",
                params![
                    r.id,
                    tvdb_i64,
                    r.title,
                    r.parse_term,
                    r.search_term,
                    r.season_number.map(i64::from),
                    r.scene_season_number.map(i64::from),
                    r.scene_origin,
                    r.updated_at.to_rfc3339()
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_scene_mappings(&self, tvdb_id: Option<u64>) -> Result<Vec<SceneMappingRow>> {
        let filter_tvdb = tvdb_id
            .map(|tid| {
                i64::try_from(tid).map_err(|_| {
                    MonarrError::Parse("scene mapping tvdb_id exceeds i64::MAX".into())
                })
            })
            .transpose()?;
        self.with_conn(move |conn| {
            let sql = if filter_tvdb.is_some() {
                "SELECT id, tvdb_id, title, parse_term, search_term, season_number, scene_season_number, scene_origin, updated_at
                 FROM scene_mappings WHERE tvdb_id = ?1 ORDER BY title ASC"
            } else {
                "SELECT id, tvdb_id, title, parse_term, search_term, season_number, scene_season_number, scene_origin, updated_at
                 FROM scene_mappings ORDER BY tvdb_id ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<SceneMappingRow> {
                let up: String = row.get(8)?;
                Ok(SceneMappingRow {
                    id: row.get(0)?,
                    tvdb_id: row.get::<_, i64>(1)?.max(0) as u64,
                    title: row.get(2)?,
                    parse_term: row.get(3)?,
                    search_term: row.get(4)?,
                    season_number: row.get::<_, Option<i64>>(5)?.map(|n| n as i32),
                    scene_season_number: row.get::<_, Option<i64>>(6)?.map(|n| n as i32),
                    scene_origin: row.get(7)?,
                    updated_at: DateTime::parse_from_rfc3339(&up)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            };
            let mut out = Vec::new();
            if let Some(tid) = filter_tvdb {
                let rows = stmt
                    .query_map(params![tid], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let rows = stmt
                    .query_map([], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    fn exec_upsert_movie_collection(conn: &Connection, r: &MovieCollectionRow) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO movie_collections (
                    id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(tmdb_id) DO UPDATE SET
                   title = excluded.title,
                   monitored = excluded.monitored,
                   quality_profile = excluded.quality_profile,
                   root_path = excluded.root_path,
                   overview = excluded.overview,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let tmdb_i64 = i64::try_from(r.tmdb_id)
            .map_err(|_| MonarrError::Parse("movie collection tmdb_id exceeds i64::MAX".into()))?;
        stmt.execute(params![
            r.id,
            tmdb_i64,
            r.title,
            i64::from(r.monitored),
            r.quality_profile,
            r.root_path,
            r.overview,
            r.updated_at.to_rfc3339()
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_movie_collection(&self, row: &MovieCollectionRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_movie_collection(conn, &r))
            .await
    }

    pub async fn upsert_movie_collections_batch(&self, rows: &[MovieCollectionRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_movie_collection(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_movie_collections(&self) -> Result<Vec<MovieCollectionRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
                     FROM movie_collections ORDER BY title ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let up: String = row.get(7)?;
                    Ok(MovieCollectionRow {
                        id: row.get(0)?,
                        tmdb_id: row.get::<_, i64>(1)?.max(0) as u64,
                        title: row.get(2)?,
                        monitored: row.get::<_, i64>(3)? != 0,
                        quality_profile: row.get(4)?,
                        root_path: row.get(5)?,
                        overview: row.get(6)?,
                        updated_at: DateTime::parse_from_rfc3339(&up)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn set_movie_collection_monitored(&self, id: &str, monitored: bool) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE movie_collections SET monitored = ?2, updated_at = ?3 WHERE id = ?1",
                params![id_s, i64::from(monitored), Utc::now().to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn delete_movie_collection(&self, id: &str) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM movie_collections WHERE id = ?1", params![id_s])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_import_exclusion(conn: &Connection, r: &ImportExclusionRow) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO import_exclusions (id, kind, external_id, title, year, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(kind, external_id) DO UPDATE SET
                   title = excluded.title,
                   year = excluded.year",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            r.kind.as_str(),
            r.external_id,
            r.title,
            r.year.map(i64::from),
            r.created_at.to_rfc3339()
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_import_exclusion(&self, row: &ImportExclusionRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_import_exclusion(conn, &r))
            .await
    }

    pub async fn upsert_import_exclusions_batch(&self, rows: &[ImportExclusionRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_import_exclusion(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_import_exclusions(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<ImportExclusionRow>> {
        self.with_conn(move |conn| {
            let sql = if kind.is_some() {
                "SELECT id, kind, external_id, title, year, created_at
                 FROM import_exclusions WHERE kind = ?1 ORDER BY title ASC"
            } else {
                "SELECT id, kind, external_id, title, year, created_at
                 FROM import_exclusions ORDER BY title ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ImportExclusionRow> {
                let kind_s: String = row.get(1)?;
                let up: String = row.get(5)?;
                Ok(ImportExclusionRow {
                    id: row.get(0)?,
                    kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
                    external_id: row.get(2)?,
                    title: row.get(3)?,
                    year: row
                        .get::<_, Option<i64>>(4)?
                        .and_then(|y| u16::try_from(y).ok()),
                    created_at: DateTime::parse_from_rfc3339(&up)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                })
            };
            let mut out = Vec::new();
            if let Some(k) = kind {
                let rows = stmt
                    .query_map(params![k.as_str()], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let rows = stmt
                    .query_map([], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn is_excluded(&self, kind: MediaKind, external_id: &str) -> Result<bool> {
        let ks = kind.as_str().to_string();
        let ext = external_id.trim().to_string();
        self.with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM import_exclusions WHERE kind = ?1 AND external_id = ?2",
                    params![ks, ext],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(count > 0)
        })
        .await
    }

    pub async fn delete_import_exclusion(&self, id: &str) -> Result<usize> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM import_exclusions WHERE id = ?1", params![id_s])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_insert_blocklist_entry(conn: &Connection, r: &BlocklistEntryRow) -> Result<()> {
        let nj =
            serde_json::to_string(&r.node_ids).map_err(|e| MonarrError::Database(e.to_string()))?;
        let qj = serde_json::to_string(&r.quality_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let lj = serde_json::to_string(&r.languages_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO blocklist_entries (
                    id, catalog_item_id, node_ids_json, source_title, info_hash,
                    protocol, indexer, quality_json, languages_json, message, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(id) DO NOTHING",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            r.catalog_item_id,
            nj,
            r.source_title,
            r.info_hash.as_ref().map(|h| h.to_ascii_lowercase()),
            r.protocol,
            r.indexer,
            qj,
            lj,
            r.message,
            r.created_at.to_rfc3339()
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn insert_blocklist_entry(&self, row: &BlocklistEntryRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_insert_blocklist_entry(conn, &r))
            .await
    }

    fn normalize_failed_blocklist_row(
        row: &BlocklistEntryRow,
    ) -> Result<(String, String, BlocklistEntryRow)> {
        let Some(catalog_item_id) = row
            .catalog_item_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .map(ToOwned::to_owned)
        else {
            return Err(MonarrError::Policy(
                "automatic failed blocklist entry requires nonblank catalog_item_id".into(),
            ));
        };
        let Some(normalized_hash) = row
            .info_hash
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_ascii_lowercase)
        else {
            return Err(MonarrError::Policy(
                "automatic failed blocklist entry requires nonblank info_hash".into(),
            ));
        };

        let mut normalized = row.clone();
        normalized.info_hash = Some(normalized_hash.clone());
        Ok((catalog_item_id, normalized_hash, normalized))
    }

    pub(crate) fn insert_failed_blocklist_once_tx(
        tx: &rusqlite::Transaction<'_>,
        row: &BlocklistEntryRow,
    ) -> Result<bool> {
        let (catalog_item_id, normalized_hash, normalized) =
            Self::normalize_failed_blocklist_row(row)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1
                 FROM blocklist_entries
                 WHERE catalog_item_id = ?1
                   AND protocol = ?2
                   AND lower(trim(info_hash)) = ?3
                 LIMIT 1",
                params![catalog_item_id, normalized.protocol, normalized_hash],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if exists.is_some() {
            return Ok(false);
        }

        Self::exec_insert_blocklist_entry(tx, &normalized)?;
        Ok(tx.changes() > 0)
    }

    pub async fn insert_failed_blocklist_once(&self, row: &BlocklistEntryRow) -> Result<bool> {
        let (_, _, normalized) = Self::normalize_failed_blocklist_row(row)?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let inserted = Self::insert_failed_blocklist_once_tx(&tx, &normalized)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(inserted)
        })
        .await
    }

    pub async fn insert_blocklist_entries_batch(&self, rows: &[BlocklistEntryRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_insert_blocklist_entry(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_blocklist_entry(&self, id: &str) -> Result<Option<BlocklistEntryRow>> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT b.id, b.catalog_item_id, b.node_ids_json, b.source_title, b.info_hash,
                        b.protocol, b.indexer, b.quality_json, b.languages_json, b.message, b.created_at
                 FROM blocklist_entries b
                 WHERE b.id = ?1
                   AND NOT EXISTS (
                       SELECT 1 FROM catalog_items c
                       WHERE c.id = b.catalog_item_id
                         AND monarr_restricted_kind(c.kind)
                   )",
                params![id_s],
                |row| {
                    let nj: String = row.get(2)?;
                    let qj: String = row.get(7)?;
                    let lj: String = row.get(8)?;
                    let cr: String = row.get(10)?;
                    Ok(BlocklistEntryRow {
                        id: row.get(0)?,
                        catalog_item_id: row.get(1)?,
                        node_ids: serde_json::from_str(&nj).unwrap_or_default(),
                        source_title: row.get(3)?,
                        info_hash: row.get(4)?,
                        protocol: row.get(5)?,
                        indexer: row.get(6)?,
                        quality_json: serde_json::from_str(&qj).unwrap_or_default(),
                        languages_json: serde_json::from_str(&lj).unwrap_or_default(),
                        message: row.get(9)?,
                        created_at: DateTime::parse_from_rfc3339(&cr)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now()),
                    })
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_blocklist_entries(
        &self,
        item_id: Option<&str>,
    ) -> Result<Vec<BlocklistEntryRow>> {
        self.list_blocklist_entries_inner(item_id, Some(200)).await
    }

    pub async fn list_all_blocklist_entries(&self) -> Result<Vec<BlocklistEntryRow>> {
        self.list_blocklist_entries_inner(None, None).await
    }

    async fn list_blocklist_entries_inner(
        &self,
        item_id: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<BlocklistEntryRow>> {
        let filter = item_id.map(ToOwned::to_owned);
        self.with_conn_map(
            move |conn| {
                let lim = limit.map(|l| i64::try_from(l.clamp(1, 10_000)).unwrap_or(10_000));
                let sql = if filter.is_some() {
                    "SELECT b.id, b.catalog_item_id, b.node_ids_json, b.source_title, b.info_hash,
                            b.protocol, b.indexer, b.quality_json, b.languages_json, b.message, b.created_at
                     FROM blocklist_entries b
                     WHERE b.catalog_item_id = ?1
                       AND NOT EXISTS (
                           SELECT 1 FROM catalog_items c
                           WHERE c.id = b.catalog_item_id
                             AND monarr_restricted_kind(c.kind)
                       )
                     ORDER BY b.created_at DESC"
                } else if lim.is_some() {
                    "SELECT b.id, b.catalog_item_id, b.node_ids_json, b.source_title, b.info_hash,
                            b.protocol, b.indexer, b.quality_json, b.languages_json, b.message, b.created_at
                     FROM blocklist_entries b
                     WHERE NOT EXISTS (
                         SELECT 1 FROM catalog_items c
                         WHERE c.id = b.catalog_item_id
                           AND monarr_restricted_kind(c.kind)
                     )
                     ORDER BY b.created_at DESC LIMIT ?1"
                } else {
                    "SELECT b.id, b.catalog_item_id, b.node_ids_json, b.source_title, b.info_hash,
                            b.protocol, b.indexer, b.quality_json, b.languages_json, b.message, b.created_at
                     FROM blocklist_entries b
                     WHERE NOT EXISTS (
                         SELECT 1 FROM catalog_items c
                         WHERE c.id = b.catalog_item_id
                           AND monarr_restricted_kind(c.kind)
                     )
                     ORDER BY b.created_at DESC"
                };
                let mut stmt = conn
                    .prepare_cached(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let map_raw = |row: &rusqlite::Row<'_>| -> rusqlite::Result<_> {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                };
                if let Some(ref iid) = filter {
                    collect_rows(&mut stmt, params![iid], map_raw)
                } else if let Some(l) = lim {
                    collect_rows(&mut stmt, params![l], map_raw)
                } else {
                    collect_rows(&mut stmt, [], map_raw)
                }
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| BlocklistEntryRow {
                        id: r.0,
                        catalog_item_id: r.1,
                        node_ids: serde_json::from_str(&r.2).unwrap_or_default(),
                        source_title: r.3,
                        info_hash: r.4,
                        protocol: r.5,
                        indexer: r.6,
                        quality_json: serde_json::from_str(&r.7).unwrap_or_default(),
                        languages_json: serde_json::from_str(&r.8).unwrap_or_default(),
                        message: r.9,
                        created_at: parse_rfc3339_utc(&r.10),
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn delete_blocklist_entry(&self, id: &str) -> Result<usize> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM blocklist_entries
                 WHERE id = ?1
                   AND NOT EXISTS (
                       SELECT 1 FROM catalog_items c
                       WHERE c.id = blocklist_entries.catalog_item_id
                         AND monarr_restricted_kind(c.kind)
                   )",
                params![id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn exec_upsert_tag(conn: &Connection, tid: &str, lbl: &str) -> Result<()> {
        let mut sel_id = conn
            .prepare_cached("SELECT label FROM tags WHERE id = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let existing_by_id: Option<String> = sel_id
            .query_row(params![tid], |r| r.get(0))
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut sel_lbl = conn
            .prepare_cached("SELECT id FROM tags WHERE label = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let existing_by_label: Option<String> = sel_lbl
            .query_row(params![lbl], |r| r.get(0))
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        match (existing_by_id, existing_by_label) {
            (Some(cur_lbl), Some(other_id)) if other_id != tid => {
                // Merge catalog_tags from conflicting label row into `tid`, then rename `tid`.
                conn.execute(
                    "INSERT OR IGNORE INTO catalog_tags (catalog_item_id, tag_id)
                     SELECT catalog_item_id, ?1 FROM catalog_tags WHERE tag_id = ?2",
                    params![tid, other_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute("DELETE FROM tags WHERE id = ?1", params![other_id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if cur_lbl != lbl {
                    conn.execute(
                        "UPDATE tags SET label = ?2 WHERE id = ?1",
                        params![tid, lbl],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            (Some(cur_lbl), _) => {
                if cur_lbl != lbl {
                    conn.execute(
                        "UPDATE tags SET label = ?2 WHERE id = ?1",
                        params![tid, lbl],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            (None, Some(_)) => {
                // Label already exists under another id; keep existing row cleanly.
            }
            (None, None) => {
                conn.execute(
                    "INSERT INTO tags (id, label) VALUES (?1, ?2)",
                    params![tid, lbl],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
        }
        Ok(())
    }

    pub async fn upsert_tag(&self, id: &str, label: &str) -> Result<()> {
        let tid = id.to_string();
        let lbl = label.trim().to_string();
        if lbl.is_empty() {
            return Ok(());
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_upsert_tag(&tx, &tid, &lbl)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_tags_batch(&self, tags: &[(String, String)]) -> Result<()> {
        let cleaned: Vec<(String, String)> = tags
            .iter()
            .filter_map(|(id, label)| {
                let lbl = label.trim();
                if lbl.is_empty() {
                    None
                } else {
                    Some((id.clone(), lbl.to_string()))
                }
            })
            .collect();
        if cleaned.is_empty() {
            return Ok(());
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (tid, lbl) in &cleaned {
                Self::exec_upsert_tag(&tx, tid, lbl)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn rename_tag(&self, id: &str, new_label: &str) -> Result<Option<TagRow>> {
        let tid = id.to_string();
        let lbl = new_label.trim().to_string();
        if lbl.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let existing_by_id: Option<String> = tx
                .query_row("SELECT label FROM tags WHERE id = ?1", params![tid], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let Some(cur_lbl) = existing_by_id else {
                return Ok(None);
            };
            let conflicting: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id FROM tags WHERE LOWER(label) = LOWER(?1) AND id != ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let out = stmt
                    .query_map(params![lbl, tid], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                out
            };
            for other_id in conflicting {
                tx.execute(
                    "INSERT OR IGNORE INTO catalog_tags (catalog_item_id, tag_id)
                     SELECT catalog_item_id, ?1 FROM catalog_tags WHERE tag_id = ?2",
                    params![tid, other_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute("DELETE FROM tags WHERE id = ?1", params![other_id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            if cur_lbl != lbl {
                tx.execute(
                    "UPDATE tags SET label = ?2 WHERE id = ?1",
                    params![tid, lbl],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(Some(TagRow {
                id: tid,
                label: lbl,
            }))
        })
        .await
    }

    pub async fn delete_tag(&self, id: &str) -> Result<usize> {
        let tid = id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute("DELETE FROM catalog_tags WHERE tag_id = ?1", params![tid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let deleted = tx
                .execute("DELETE FROM tags WHERE id = ?1", params![tid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    pub async fn list_tags(&self) -> Result<Vec<TagRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, label FROM tags ORDER BY label ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(TagRow {
                        id: row.get(0)?,
                        label: row.get(1)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    fn exec_set_item_tags(conn: &Connection, iid: &str, lbls: &[String]) -> Result<()> {
        let mut del_stmt = conn
            .prepare_cached("DELETE FROM catalog_tags WHERE catalog_item_id = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        del_stmt
            .execute(params![iid])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut sel_stmt = conn
            .prepare_cached("SELECT id FROM tags WHERE label = ?1")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut ins_tag_stmt = conn
            .prepare_cached("INSERT INTO tags (id, label) VALUES (?1, ?2)")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut ins_ct_stmt = conn
            .prepare_cached(
                "INSERT INTO catalog_tags (catalog_item_id, tag_id) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        for lbl in lbls {
            let trimmed = lbl.trim();
            if trimmed.is_empty() {
                continue;
            }
            let tag_id: String = match sel_stmt
                .query_row(params![trimmed], |r| r.get(0))
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
            {
                Some(existing) => existing,
                None => {
                    let new_id = Uuid::new_v4().to_string();
                    ins_tag_stmt
                        .execute(params![new_id, trimmed])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    new_id
                }
            };
            ins_ct_stmt
                .execute(params![iid, tag_id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub async fn set_item_tags(&self, item_id: &str, labels: &[String]) -> Result<()> {
        let iid = item_id.to_string();
        let lbls: Vec<String> = labels
            .iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Self::exec_set_item_tags(&tx, &iid, &lbls)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn set_items_tags_batch(&self, items_tags: &[(String, Vec<String>)]) -> Result<()> {
        if items_tags.is_empty() {
            return Ok(());
        }
        let batch = items_tags.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (iid, lbls) in &batch {
                Self::exec_set_item_tags(&tx, iid, lbls)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub fn list_item_tags_conn(conn: &Connection, item_id: &str) -> Result<Vec<String>> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT t.label FROM tags t
                 INNER JOIN catalog_tags ct ON ct.tag_id = t.id
                 WHERE ct.catalog_item_id = ?1 ORDER BY t.label ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![item_id], |r| r.get::<_, String>(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    pub async fn list_item_tags(&self, item_id: &str) -> Result<Vec<String>> {
        let iid = item_id.to_string();
        self.with_conn(move |conn| Self::list_item_tags_conn(conn, &iid))
            .await
    }

    pub async fn list_all_item_tags(&self) -> Result<HashMap<String, Vec<String>>> {
        self.list_item_tags_by_kind(None).await
    }

    pub async fn list_item_tags_by_kind(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<HashMap<String, Vec<String>>> {
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT ct.catalog_item_id, t.label FROM tags t
                         INNER JOIN catalog_tags ct ON ct.tag_id = t.id
                         WHERE (?1 IS NULL OR EXISTS (
                             SELECT 1 FROM catalog_items c WHERE c.id=ct.catalog_item_id AND c.kind=?1))
                         ORDER BY ct.catalog_item_id ASC, t.label ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![kind.map(|k| k.as_str())], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
            },
            |raw| {
                let mut out: HashMap<String, Vec<String>> = HashMap::new();
                for (cid, lbl) in raw {
                    out.entry(cid).or_default().push(lbl);
                }
                Ok(out)
            },
        )
        .await
    }

    /// Keep the read and delta under the same write lock. A failed read must
    /// never be interpreted as permission to replace the current labels.
    pub async fn edit_video_tags(
        &self,
        kind: MediaKind,
        item_id: &str,
        add: &[String],
        remove: &[String],
        expected: Option<&Vec<String>>,
    ) -> Result<Vec<String>> {
        if !matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            return Err(MonarrError::Policy(
                "Only TV and movie tags can be edited here.".into(),
            ));
        }
        let (id, add, remove, expected) = (
            item_id.to_owned(),
            add.to_vec(),
            remove.to_vec(),
            expected.cloned(),
        );
        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id=?1 AND kind=?2)",
                params![id, kind.as_str()], |r| r.get(0),
            ).map_err(db_err)?;
            if !present {
                return Err(MonarrError::NotFound("Title is no longer in this library".into()));
            }
            let mut labels = Self::list_item_tags_conn(&tx, &id)?;
            if expected.as_ref().is_some_and(|seen| *seen != labels) {
                return Err(MonarrError::Policy("Tags changed. Refresh before editing this title.".into()));
            }
            for name in add.iter().chain(&remove) {
                if name.trim().is_empty() || name.chars().any(char::is_control) || name.len() > 256 {
                    return Err(MonarrError::Parse("Enter a tag of 1 to 256 bytes without control characters.".into()));
                }
            }
            for name in &add {
                if !labels.iter().any(|label| label.eq_ignore_ascii_case(name.trim())) {
                    let canonical = tx.query_row(
                        "SELECT label FROM tags WHERE label = ?1 COLLATE NOCASE ORDER BY label LIMIT 1",
                        [name.trim()], |r| r.get::<_, String>(0),
                    ).optional().map_err(db_err)?.unwrap_or_else(|| name.trim().to_owned());
                    labels.push(canonical);
                }
            }
            labels.retain(|label| !remove.iter().any(|name| name.trim().eq_ignore_ascii_case(label)));
            Self::exec_set_item_tags(&tx, &id, &labels)?;
            let saved = Self::list_item_tags_conn(&tx, &id)?;
            if kind == MediaKind::Movie {
                // Movie settings also expose a copy in RadarrMovieMeta. Update
                // only that field and never leave a removed label in the copy.
                let tags = serde_json::to_string(&saved)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "UPDATE catalog_items SET metadata_json=json_set(metadata_json, '$.tags', json(?2)),
                        updated_at=?3 WHERE id=?1 AND kind='movie' AND json_type(metadata_json)='object'",
                    params![id, tags, Utc::now().to_rfc3339()],
                ).map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(saved)
        }).await
    }

    pub fn upsert_policy_sync_state_tx(conn: &Connection, row: &PolicySyncStateRow) -> Result<()> {
        let diff_s = serde_json::to_string(&row.last_diff_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO policy_sync_state (
                bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(bundle_id) DO UPDATE SET
               etag = excluded.etag,
               upstream_sha = excluded.upstream_sha,
               last_checked_at = excluded.last_checked_at,
               last_applied_at = COALESCE(excluded.last_applied_at, policy_sync_state.last_applied_at),
               last_diff_json = excluded.last_diff_json",
            params![
                row.bundle_id,
                row.etag,
                row.upstream_sha,
                row.last_checked_at.to_rfc3339(),
                row.last_applied_at.map(|d| d.to_rfc3339()),
                diff_s,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_policy_sync_state(&self, row: &PolicySyncStateRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::upsert_policy_sync_state_tx(conn, &r))
            .await
    }

    pub fn get_policy_sync_state_conn(
        conn: &Connection,
        bundle_id: &str,
    ) -> Result<Option<PolicySyncStateRow>> {
        conn.query_row(
            "SELECT bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json
             FROM policy_sync_state WHERE bundle_id = ?1",
            params![bundle_id],
            map_policy_sync_state_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    pub async fn get_policy_sync_state(
        &self,
        bundle_id: &str,
    ) -> Result<Option<PolicySyncStateRow>> {
        let id = bundle_id.to_string();
        self.with_conn(move |conn| Self::get_policy_sync_state_conn(conn, &id))
            .await
    }

    /// Persist or update a pinned upstream policy snapshot separate from active policy tables.
    pub fn upsert_policy_sync_pin_tx(conn: &Connection, pin: &serde_json::Value) -> Result<()> {
        let req_str = |k: &str| -> Result<String> {
            pin.get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| MonarrError::Policy(format!("policy pin missing '{k}'")))
        };
        let opt_str = |k: &str| -> Option<String> {
            pin.get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        let scope_key = req_str("scope_key")?;
        let source = req_str("source")?;
        let kind = req_str("kind")?;
        let upstream_revision = req_str("upstream_revision")?;
        let content_digest = req_str("content_digest")?;
        let local_preview_revision = req_str("local_preview_revision")?;
        let snapshot_val = pin
            .get("snapshot_json")
            .ok_or_else(|| MonarrError::Policy("policy pin missing 'snapshot_json'".into()))?;
        let snapshot_json = serde_json::to_string(snapshot_val)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let pinned_at = opt_str("pinned_at").unwrap_or_else(|| Utc::now().to_rfc3339());
        let etag = opt_str("etag");
        let tree_sha = opt_str("tree_sha");
        let applied_revision = opt_str("applied_revision");
        let applied_digest = opt_str("applied_digest");
        let applied_at = opt_str("applied_at");

        conn.execute(
            "INSERT INTO policy_sync_pins (
                scope_key, source, kind, etag, tree_sha, upstream_revision,
                content_digest, local_preview_revision, snapshot_json,
                applied_revision, applied_digest, pinned_at, applied_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(scope_key) DO UPDATE SET
                source = excluded.source,
                kind = excluded.kind,
                etag = excluded.etag,
                tree_sha = excluded.tree_sha,
                upstream_revision = excluded.upstream_revision,
                content_digest = excluded.content_digest,
                local_preview_revision = excluded.local_preview_revision,
                snapshot_json = excluded.snapshot_json,
                applied_revision = excluded.applied_revision,
                applied_digest = excluded.applied_digest,
                pinned_at = excluded.pinned_at,
                applied_at = excluded.applied_at",
            params![
                scope_key,
                source,
                kind,
                etag,
                tree_sha,
                upstream_revision,
                content_digest,
                local_preview_revision,
                snapshot_json,
                applied_revision,
                applied_digest,
                pinned_at,
                applied_at,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_policy_sync_pin(&self, pin: &serde_json::Value) -> Result<()> {
        let cloned = pin.clone();
        self.with_conn(move |conn| Self::upsert_policy_sync_pin_tx(conn, &cloned))
            .await
    }

    pub fn get_policy_sync_pin_conn(
        conn: &Connection,
        scope_key: &str,
    ) -> Result<Option<serde_json::Value>> {
        conn.query_row(
            "SELECT scope_key, source, kind, etag, tree_sha, upstream_revision,
                    content_digest, local_preview_revision, snapshot_json,
                    applied_revision, applied_digest, pinned_at, applied_at
             FROM policy_sync_pins WHERE scope_key = ?1",
            params![scope_key],
            map_policy_sync_pin_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    pub async fn get_policy_sync_pin(&self, scope_key: &str) -> Result<Option<serde_json::Value>> {
        let key = scope_key.to_string();
        self.with_conn(move |conn| Self::get_policy_sync_pin_conn(conn, &key))
            .await
    }

    pub fn mark_policy_sync_pin_applied_tx(
        conn: &Connection,
        scope_key: &str,
        applied_revision: &str,
        applied_digest: &str,
        applied_at: DateTime<Utc>,
    ) -> Result<()> {
        conn.execute(
            "UPDATE policy_sync_pins
             SET applied_revision = ?2, applied_digest = ?3, applied_at = ?4
             WHERE scope_key = ?1",
            params![
                scope_key,
                applied_revision,
                applied_digest,
                applied_at.to_rfc3339()
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    /// Record prior active policy state before commit and keep bounded history per `scope_key`.
    pub fn record_policy_revision_history_tx(
        conn: &Connection,
        entry: &serde_json::Value,
        max_keep: usize,
    ) -> Result<()> {
        let req_str = |k: &str| -> Result<String> {
            entry
                .get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| MonarrError::Policy(format!("policy history entry missing '{k}'")))
        };
        let id = entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let scope_key = req_str("scope_key")?;
        let kind = req_str("kind")?;
        let policy_revision = req_str("policy_revision")?;
        let content_digest = req_str("content_digest")?;
        let source = req_str("source")?;
        let superseded_by_revision = req_str("superseded_by_revision")?;
        let snap = entry.get("prior_snapshot_json").ok_or_else(|| {
            MonarrError::Policy("policy history missing 'prior_snapshot_json'".into())
        })?;
        let prior_snapshot_json =
            serde_json::to_string(snap).map_err(|e| MonarrError::Database(e.to_string()))?;
        let created_at = entry
            .get("created_at")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| Utc::now().to_rfc3339());

        conn.execute(
            "INSERT INTO policy_revision_history (
                id, scope_key, kind, policy_revision, content_digest,
                source, prior_snapshot_json, superseded_by_revision, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                scope_key,
                kind,
                policy_revision,
                content_digest,
                source,
                prior_snapshot_json,
                superseded_by_revision,
                created_at,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        if max_keep > 0 {
            let keep = i64::try_from(max_keep).unwrap_or(10).max(1);
            conn.execute(
                "DELETE FROM policy_revision_history
                 WHERE scope_key = ?1
                   AND id NOT IN (
                       SELECT id FROM policy_revision_history
                       WHERE scope_key = ?1
                       ORDER BY rowid DESC
                       LIMIT ?2
                   )",
                params![scope_key, keep],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub fn list_policy_revision_history_conn(
        conn: &Connection,
        scope_key: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let lim = i64::try_from(limit.max(1)).unwrap_or(20);
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, scope_key, kind, policy_revision, content_digest,
                        source, prior_snapshot_json, superseded_by_revision, created_at
                 FROM policy_revision_history
                 WHERE scope_key = ?1
                 ORDER BY rowid DESC
                 LIMIT ?2",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![scope_key, lim], map_policy_revision_history_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    pub async fn list_policy_revision_history(
        &self,
        scope_key: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let key = scope_key.to_string();
        self.with_conn(move |conn| Self::list_policy_revision_history_conn(conn, &key, limit))
            .await
    }

    pub fn get_policy_revision_history_by_revision_conn(
        conn: &Connection,
        scope_key: &str,
        policy_revision: &str,
    ) -> Result<Option<serde_json::Value>> {
        conn.query_row(
            "SELECT id, scope_key, kind, policy_revision, content_digest,
                    source, prior_snapshot_json, superseded_by_revision, created_at
             FROM policy_revision_history
             WHERE scope_key = ?1 AND policy_revision = ?2
             ORDER BY rowid DESC
             LIMIT 1",
            params![scope_key, policy_revision],
            map_policy_revision_history_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    }

    pub async fn list_policy_sync_states(&self) -> Result<Vec<PolicySyncStateRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json
                     FROM policy_sync_state ORDER BY bundle_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_policy_sync_state_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub fn upsert_retention_rule_tx(
        conn: &rusqlite::Connection,
        row: &RetentionRuleRow,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO retention_rules (
                id, name, media_kind, min_unwatched_days, grace_days,
                respect_hnr_lock, respect_hardlinks, dry_run, enabled, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               media_kind = excluded.media_kind,
               min_unwatched_days = excluded.min_unwatched_days,
               grace_days = excluded.grace_days,
               respect_hnr_lock = excluded.respect_hnr_lock,
               respect_hardlinks = excluded.respect_hardlinks,
               dry_run = excluded.dry_run,
               enabled = excluded.enabled,
               updated_at = excluded.updated_at",
            params![
                row.id,
                row.name,
                row.media_kind.as_str(),
                i64::from(row.min_unwatched_days),
                i64::from(row.grace_days),
                i64::from(row.respect_hnr_lock),
                i64::from(row.respect_hardlinks),
                i64::from(row.dry_run),
                i64::from(row.enabled),
                row.updated_at.to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_retention_rule(&self, row: &RetentionRuleRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::upsert_retention_rule_tx(conn, &r))
            .await
    }

    pub async fn list_retention_rules(&self) -> Result<Vec<RetentionRuleRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, media_kind, min_unwatched_days, grace_days,
                            respect_hnr_lock, respect_hardlinks, dry_run, enabled, updated_at
                     FROM retention_rules ORDER BY name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_retention_rule_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_retention_rule(&self, id: &str) -> Result<bool> {
        let rid = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM retention_rules WHERE id = ?1", params![rid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    fn exec_upsert_retention_queue_entry(conn: &Connection, r: &RetentionQueueRow) -> Result<()> {
        let vj = serde_json::to_string(&r.verdict_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let sched_s = r.eligible_at.to_rfc3339();
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO retention_queue (
                    id, rule_id, catalog_item_id, eligible, scheduled_at,
                    title, status, queued_at, eligible_at, verdict_json, updated_at
                 ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?4, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   rule_id = excluded.rule_id,
                   catalog_item_id = excluded.catalog_item_id,
                   scheduled_at = excluded.scheduled_at,
                   title = excluded.title,
                   status = excluded.status,
                   eligible_at = excluded.eligible_at,
                   verdict_json = excluded.verdict_json,
                   updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![
            r.id,
            r.rule_id,
            r.catalog_item_id,
            sched_s,
            r.title,
            r.status,
            r.queued_at.to_rfc3339(),
            vj,
            r.updated_at.to_rfc3339(),
        ])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_retention_queue_entry(&self, row: &RetentionQueueRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| Self::exec_upsert_retention_queue_entry(conn, &r))
            .await
    }

    pub async fn upsert_retention_queue_batch(&self, rows: &[RetentionQueueRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batch = rows.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in &batch {
                Self::exec_upsert_retention_queue_entry(&tx, r)?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_retention_queue(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<RetentionQueueRow>> {
        let st = status.map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            let sql = if st.is_some() {
                "SELECT id, rule_id, catalog_item_id, title, status, queued_at, eligible_at, verdict_json, updated_at
                 FROM retention_queue WHERE status = ?1 ORDER BY eligible_at ASC"
            } else {
                "SELECT id, rule_id, catalog_item_id, title, status, queued_at, eligible_at, verdict_json, updated_at
                 FROM retention_queue ORDER BY eligible_at ASC"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = if let Some(ref s) = st {
                stmt.query_map(params![s], map_retention_queue_row)
            } else {
                stmt.query_map([], map_retention_queue_row)
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn delete_retention_queue_entry(&self, id: &str) -> Result<bool> {
        let qid = id.to_string();
        self.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM retention_queue WHERE id = ?1", params![qid])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }
}

fn map_policy_sync_pin_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    let snap_raw: String = row.get(8)?;
    let snapshot_json: serde_json::Value = serde_json::from_str(&snap_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(serde_json::json!({
        "scope_key": row.get::<_, String>(0)?,
        "source": row.get::<_, String>(1)?,
        "kind": row.get::<_, String>(2)?,
        "etag": row.get::<_, Option<String>>(3)?,
        "tree_sha": row.get::<_, Option<String>>(4)?,
        "upstream_revision": row.get::<_, String>(5)?,
        "content_digest": row.get::<_, String>(6)?,
        "local_preview_revision": row.get::<_, String>(7)?,
        "snapshot_json": snapshot_json,
        "applied_revision": row.get::<_, Option<String>>(9)?,
        "applied_digest": row.get::<_, Option<String>>(10)?,
        "pinned_at": row.get::<_, String>(11)?,
        "applied_at": row.get::<_, Option<String>>(12)?,
    }))
}

fn map_policy_revision_history_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
    let snap_raw: String = row.get(6)?;
    let prior_snapshot_json: serde_json::Value = serde_json::from_str(&snap_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(serde_json::json!({
        "id": row.get::<_, String>(0)?,
        "scope_key": row.get::<_, String>(1)?,
        "kind": row.get::<_, String>(2)?,
        "policy_revision": row.get::<_, String>(3)?,
        "content_digest": row.get::<_, String>(4)?,
        "source": row.get::<_, String>(5)?,
        "prior_snapshot_json": prior_snapshot_json,
        "superseded_by_revision": row.get::<_, String>(7)?,
        "created_at": row.get::<_, String>(8)?,
    }))
}

fn map_policy_sync_state_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PolicySyncStateRow> {
    let checked_s: String = row.get(3)?;
    let applied_s: Option<String> = row.get(4)?;
    let diff_s: String = row.get(5)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    };
    Ok(PolicySyncStateRow {
        bundle_id: row.get(0)?,
        etag: row.get(1)?,
        upstream_sha: row.get(2)?,
        last_checked_at: parse_dt(&checked_s),
        last_applied_at: applied_s.as_deref().map(parse_dt),
        last_diff_json: serde_json::from_str(&diff_s).unwrap_or_else(|_| serde_json::json!({})),
    })
}

fn map_retention_rule_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionRuleRow> {
    let kind_s: String = row.get(2)?;
    let upd_s: String = row.get(9)?;
    Ok(RetentionRuleRow {
        id: row.get(0)?,
        name: row.get(1)?,
        media_kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        min_unwatched_days: u32::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        grace_days: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(7),
        respect_hnr_lock: row.get::<_, i64>(5)? != 0,
        respect_hardlinks: row.get::<_, i64>(6)? != 0,
        dry_run: row.get::<_, i64>(7)? != 0,
        enabled: row.get::<_, i64>(8)? != 0,
        updated_at: DateTime::parse_from_rfc3339(&upd_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn map_retention_queue_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionQueueRow> {
    let q_s: String = row.get(5)?;
    let e_s: String = row.get(6)?;
    let v_s: String = row.get(7)?;
    let u_s: String = row.get(8)?;
    let parse_dt = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    };
    Ok(RetentionQueueRow {
        id: row.get(0)?,
        rule_id: row.get(1)?,
        catalog_item_id: row.get(2)?,
        title: row.get(3)?,
        status: row.get(4)?,
        queued_at: parse_dt(&q_s),
        eligible_at: parse_dt(&e_s),
        verdict_json: serde_json::from_str(&v_s).unwrap_or_else(|_| serde_json::json!({})),
        updated_at: parse_dt(&u_s),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_blocklist_row(
        id: String,
        catalog_item_id: Option<&str>,
        info_hash: Option<&str>,
    ) -> BlocklistEntryRow {
        BlocklistEntryRow {
            id,
            catalog_item_id: catalog_item_id.map(str::to_string),
            node_ids: vec![],
            source_title: "Sample.Release.1080p".to_string(),
            info_hash: info_hash.map(str::to_string),
            protocol: "torrent".to_string(),
            indexer: Some("test-indexer".to_string()),
            quality_json: serde_json::json!({}),
            languages_json: serde_json::json!([]),
            message: Some("transfer failed".to_string()),
            created_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn failed_blocklist_once_dedupes_concurrent_inserts_and_preserves_independent_item() {
        let db = Database::open_in_memory().unwrap();
        let hash_variants = [
            "  DeAdBeEf0123  ",
            "deadbeef0123",
            "DEADBEEF0123",
            "\tdeadBEEF0123\n",
            "DeadBeef0123 ",
            " DEADBEEF0123",
        ];

        let mut handles = Vec::with_capacity(hash_variants.len());
        for variant in hash_variants {
            let db = db.clone();
            let row =
                sample_blocklist_row(Uuid::new_v4().to_string(), Some("item-1"), Some(variant));
            handles.push(tokio::spawn(async move {
                db.insert_failed_blocklist_once(&row).await.unwrap()
            }));
        }

        let mut true_count = 0usize;
        for handle in handles {
            if handle.await.unwrap() {
                true_count += 1;
            }
        }
        assert_eq!(true_count, 1);

        let item1_rows = db.list_blocklist_entries(Some("item-1")).await.unwrap();
        assert_eq!(item1_rows.len(), 1);
        assert_eq!(item1_rows[0].info_hash.as_deref(), Some("deadbeef0123"));

        let independent_id = Uuid::new_v4().to_string();
        let independent =
            sample_blocklist_row(independent_id.clone(), Some("item-2"), Some("DEADBEEF0123"));
        assert!(db.insert_failed_blocklist_once(&independent).await.unwrap());
        assert_eq!(
            db.list_blocklist_entries(Some("item-2"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.list_blocklist_entries(Some("item-1"))
                .await
                .unwrap()
                .len(),
            1
        );

        let id_collision =
            sample_blocklist_row(independent_id, Some("item-3"), Some("cafebabe0000"));
        assert!(!db
            .insert_failed_blocklist_once(&id_collision)
            .await
            .unwrap());
        assert!(db
            .list_blocklist_entries(Some("item-3"))
            .await
            .unwrap()
            .is_empty());

        let blank_hash =
            sample_blocklist_row(Uuid::new_v4().to_string(), Some("item-1"), Some("  "));
        assert!(db.insert_failed_blocklist_once(&blank_hash).await.is_err());

        let blank_item =
            sample_blocklist_row(Uuid::new_v4().to_string(), Some(" "), Some("cafebabe0000"));
        assert!(db.insert_failed_blocklist_once(&blank_item).await.is_err());
    }

    #[tokio::test]
    async fn upsert_retention_rule_tx_commits_and_rolls_back_in_immediate_tx() {
        let db = Database::open_in_memory().unwrap();
        let rule = RetentionRuleRow {
            id: "tx-rule-1".into(),
            name: "TX Retention".into(),
            media_kind: MediaKind::Movie,
            min_unwatched_days: 30,
            grace_days: 7,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: false,
            enabled: true,
            updated_at: Utc::now(),
        };

        let abort_rule = rule.clone();
        let err = db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::upsert_retention_rule_tx(&tx, &abort_rule)?;
                Err::<(), _>(MonarrError::Database("injected retention abort".into()))
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected retention abort"));
        assert!(db.list_retention_rules().await.unwrap().is_empty());

        let commit_rule = rule.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Database::upsert_retention_rule_tx(&tx, &commit_rule)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let rules = db.list_retention_rules().await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, "tx-rule-1");
        assert_eq!(rules[0].name, "TX Retention");
    }

    #[tokio::test]
    async fn w08_policy_pin_and_bounded_history_abort_and_commit_cleanly() {
        let db = Database::open_in_memory().unwrap();
        let abort_pin = serde_json::json!({
            "scope_key": "bundle:trash-uhd-remux",
            "source": "trash",
            "kind": "movie",
            "etag": "\"v2\"",
            "upstream_revision": "2026.12.99",
            "content_digest": "digest-v2",
            "local_preview_revision": "prev-2",
            "snapshot_json": {"name": "DV Boost"}
        });
        let err = db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::upsert_policy_sync_pin_tx(&tx, &abort_pin)?;
                Err::<(), _>(MonarrError::Database("injected pin abort".into()))
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("injected pin abort"));
        assert!(db
            .get_policy_sync_pin("bundle:trash-uhd-remux")
            .await
            .unwrap()
            .is_none());

        db.upsert_policy_sync_pin(&serde_json::json!({
            "scope_key": "bundle:trash-uhd-remux",
            "source": "trash",
            "kind": "movie",
            "etag": "\"v2\"",
            "upstream_revision": "2026.12.99",
            "content_digest": "digest-v2",
            "local_preview_revision": "prev-2",
            "snapshot_json": {"name": "DV Boost"}
        }))
        .await
        .unwrap();
        let loaded = db
            .get_policy_sync_pin("bundle:trash-uhd-remux")
            .await
            .unwrap()
            .expect("pinned snapshot");
        assert_eq!(loaded["upstream_revision"], "2026.12.99");
        assert_eq!(loaded["applied_revision"], serde_json::Value::Null);

        // Marking pin applied then storing a new preview must reset applied_revision to NULL.
        db.with_conn(|conn| {
            Database::mark_policy_sync_pin_applied_tx(
                conn,
                "bundle:trash-uhd-remux",
                "2026.12.99",
                "digest-v2",
                chrono::Utc::now(),
            )
        })
        .await
        .unwrap();
        let after_apply = db
            .get_policy_sync_pin("bundle:trash-uhd-remux")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_apply["applied_revision"], "2026.12.99");
        db.upsert_policy_sync_pin(&serde_json::json!({
            "scope_key": "bundle:trash-uhd-remux",
            "source": "trash",
            "kind": "movie",
            "etag": "\"v3\"",
            "upstream_revision": "2026.13.00",
            "content_digest": "digest-v3",
            "local_preview_revision": "prev-3",
            "snapshot_json": {"name": "DV Boost v3"}
        }))
        .await
        .unwrap();
        let after_repreview = db
            .get_policy_sync_pin("bundle:trash-uhd-remux")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_repreview["upstream_revision"], "2026.13.00");
        assert_eq!(after_repreview["applied_revision"], serde_json::Value::Null);
        assert_eq!(after_repreview["applied_digest"], serde_json::Value::Null);
        assert_eq!(after_repreview["applied_at"], serde_json::Value::Null);

        for i in 1..=5 {
            let entry = serde_json::json!({
                "id": format!("hist-{i}"),
                "scope_key": "bundle:trash-uhd-remux",
                "kind": "movie",
                "policy_revision": format!("rev-{i}"),
                "content_digest": format!("dig-{i}"),
                "source": "trash",
                "prior_snapshot_json": {"step": i},
                "superseded_by_revision": format!("rev-{}", i + 1),
            });
            db.with_conn(move |conn| Database::record_policy_revision_history_tx(conn, &entry, 3))
                .await
                .unwrap();
        }
        let hist = db
            .list_policy_revision_history("bundle:trash-uhd-remux", 10)
            .await
            .unwrap();
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0]["policy_revision"], "rev-5");
        assert_eq!(hist[2]["policy_revision"], "rev-3");
    }

    #[tokio::test]
    async fn rename_tag_merges_all_case_duplicates_and_rejects_u64_overflow() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO tags (id, label) VALUES ('t-a', '4K'), ('t-b', '4k'), ('t-c', 'hdr');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let renamed = db.rename_tag("t-c", "4k").await.unwrap().unwrap();
        assert_eq!(renamed.label, "4k");
        let tags = db.list_tags().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].id, "t-c");

        let bad_scene = SceneMappingRow {
            id: "sm-ovf".into(),
            tvdb_id: u64::MAX,
            title: "Overflow".into(),
            parse_term: "overflow".into(),
            search_term: "overflow".into(),
            season_number: None,
            scene_season_number: None,
            scene_origin: Some("test".into()),
            updated_at: Utc::now(),
        };
        assert!(matches!(
            db.upsert_scene_mapping(&bad_scene).await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            db.list_scene_mappings(Some(u64::MAX)).await,
            Err(MonarrError::Parse(_))
        ));
    }
}
