use crate::{collect_rows, parse_rfc3339_utc, Database};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const ALLOWED_BUCKET_COLORS: &[&str] = &["sky", "emerald", "amber", "violet", "rose", "slate"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryBucketRow {
    pub id: String,
    pub name: String,
    pub color: String,
    pub icon: String,
    pub default_root_path: Option<String>,
    pub default_quality_profile: Option<String>,
    pub sort_order: i64,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub item_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewLibraryBucketInput {
    pub id: String,
    pub name: String,
    pub color: String,
    pub icon: String,
    pub default_root_path: Option<String>,
    pub default_quality_profile: Option<String>,
    pub sort_order: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryBucketPatch {
    pub name: Option<String>,
    pub color: Option<String>,
    pub icon: Option<String>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub default_root_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub default_quality_profile: Option<Option<String>>,
    pub sort_order: Option<i64>,
}

/// Slugify a bucket name into a URL-safe lowercase identifier.
pub fn slugify_bucket_id(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "bucket".to_string()
    } else {
        slug
    }
}

/// Validate bucket name, color, and optional default_root_path.
pub fn validate_bucket_fields(
    name: Option<&str>,
    color: Option<&str>,
    default_root_path: Option<&str>,
) -> Result<()> {
    if let Some(n) = name {
        let trimmed = n.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("bucket name cannot be empty".into()));
        }
        if trimmed.chars().count() > 64 {
            return Err(MonarrError::Parse(
                "bucket name must be <= 64 characters".into(),
            ));
        }
    }
    if let Some(c) = color {
        if !ALLOWED_BUCKET_COLORS.contains(&c) {
            return Err(MonarrError::Parse(format!(
                "invalid bucket color '{c}'; allowed: {}",
                ALLOWED_BUCKET_COLORS.join(", ")
            )));
        }
    }
    if let Some(p) = default_root_path {
        validate_safe_root_path(p)?;
    }
    Ok(())
}

/// Validate an absolute root path: must start with `/`, contain no NUL bytes, and no `..` segments.
pub fn validate_safe_root_path(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse("root_path cannot be empty".into()));
    }
    if trimmed.contains('\0') {
        return Err(MonarrError::Parse(
            "root_path cannot contain NUL bytes".into(),
        ));
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() {
        return Err(MonarrError::Parse(format!(
            "root_path '{trimmed}' must be an absolute path"
        )));
    }
    for comp in path.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(MonarrError::Parse(format!(
                "root_path '{trimmed}' cannot contain '..' segments"
            )));
        }
    }
    Ok(())
}

type RawBucketTuple = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
    i64,
);

fn map_raw_bucket(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawBucketTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
    ))
}

fn build_bucket(r: RawBucketTuple) -> LibraryBucketRow {
    LibraryBucketRow {
        id: r.0,
        name: r.1,
        color: r.2,
        icon: r.3,
        default_root_path: r.4,
        default_quality_profile: r.5,
        sort_order: r.6,
        created_at: parse_rfc3339_utc(&r.7),
        item_count: r.8.max(0) as u64,
    }
}

const SELECT_BUCKETS_WITH_COUNT: &str = "
    SELECT b.id, b.name, b.color, b.icon, b.default_root_path, b.default_quality_profile,
           b.sort_order, b.created_at,
           (SELECT COUNT(*) FROM catalog_items c WHERE c.bucket_id = b.id AND NOT monarr_restricted_kind(c.kind))
           + (SELECT COUNT(*) FROM youtube_channels y WHERE y.bucket_id = b.id)
           + (SELECT COUNT(*) FROM rss_feeds r WHERE r.bucket_id = b.id) AS item_count
    FROM library_buckets b";

impl Database {
    pub async fn list_library_buckets(&self) -> Result<Vec<LibraryBucketRow>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(&format!(
                        "{SELECT_BUCKETS_WITH_COUNT} ORDER BY b.sort_order ASC, b.name ASC"
                    ))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], map_raw_bucket)
            },
            |rows| Ok(rows.into_iter().map(build_bucket).collect()),
        )
        .await
    }

    pub async fn get_library_bucket(&self, id: &str) -> Result<Option<LibraryBucketRow>> {
        let id = id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(&format!("{SELECT_BUCKETS_WITH_COUNT} WHERE b.id = ?1"))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![id], map_raw_bucket)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |row| Ok(row.map(build_bucket)),
        )
        .await
    }

    pub async fn create_library_bucket(
        &self,
        input: &NewLibraryBucketInput,
    ) -> Result<LibraryBucketRow> {
        validate_bucket_fields(
            Some(&input.name),
            Some(&input.color),
            input.default_root_path.as_deref(),
        )?;
        let input = input.clone();
        let now = Utc::now().to_rfc3339();
        let raw = self
            .with_conn(move |conn| {
                let mut candidate_id = input.id.clone();
                let mut suffix = 2u32;
                loop {
                    let exists: bool = conn
                        .query_row(
                            "SELECT 1 FROM library_buckets WHERE id = ?1 LIMIT 1",
                            params![&candidate_id],
                            |_| Ok(true),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                        .unwrap_or(false);
                    if !exists {
                        break;
                    }
                    candidate_id = format!("{}-{suffix}", input.id);
                    suffix += 1;
                }
                let sort_order = if input.sort_order == 0 {
                    let max_order: i64 = conn
                        .query_row(
                            "SELECT COALESCE(MAX(sort_order), 0) FROM library_buckets",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    max_order.checked_add(10).ok_or_else(|| {
                        MonarrError::Database("library bucket sort_order overflow".into())
                    })?
                } else {
                    input.sort_order
                };
                conn.execute(
                    "INSERT INTO library_buckets (id, name, color, icon, default_root_path, default_quality_profile, sort_order, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        candidate_id,
                        input.name.trim(),
                        input.color,
                        input.icon,
                        input.default_root_path,
                        input.default_quality_profile,
                        sort_order,
                        now,
                    ],
                )
                .map_err(|e| {
                    let msg = e.to_string();
                    if msg.contains("UNIQUE") {
                        MonarrError::Parse(format!("bucket '{}' already exists", input.name.trim()))
                    } else {
                        MonarrError::Database(msg)
                    }
                })?;
                let mut stmt = conn
                    .prepare_cached(&format!("{SELECT_BUCKETS_WITH_COUNT} WHERE b.id = ?1"))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![candidate_id], map_raw_bucket)
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        Ok(build_bucket(raw))
    }

    pub async fn update_library_bucket(
        &self,
        id: &str,
        patch: &LibraryBucketPatch,
    ) -> Result<Option<LibraryBucketRow>> {
        validate_bucket_fields(
            patch.name.as_deref(),
            patch.color.as_deref(),
            patch.default_root_path.as_ref().and_then(|o| o.as_deref()),
        )?;
        let id = id.to_string();
        let patch = patch.clone();
        self.with_conn_map(
            move |conn| {
                type ExistingBucketCols = (
                    String,
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    i64,
                );
                let existing: Option<ExistingBucketCols> = conn.query_row(
                        "SELECT name, color, icon, default_root_path, default_quality_profile, sort_order
                         FROM library_buckets WHERE id = ?1",
                        params![&id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some((name, color, icon, root, profile, sort_order)) = existing else {
                    return Ok(None);
                };
                let new_name = patch
                    .name
                    .as_deref()
                    .map(str::trim)
                    .map(ToOwned::to_owned)
                    .unwrap_or(name);
                let new_color = patch.color.unwrap_or(color);
                let new_icon = patch.icon.unwrap_or(icon);
                let new_root = patch.default_root_path.unwrap_or(root);
                let new_profile = patch.default_quality_profile.unwrap_or(profile);
                let new_sort = patch.sort_order.unwrap_or(sort_order);
                conn.execute(
                    "UPDATE library_buckets
                     SET name = ?2, color = ?3, icon = ?4, default_root_path = ?5,
                         default_quality_profile = ?6, sort_order = ?7
                     WHERE id = ?1",
                    params![
                        &id,
                        new_name,
                        new_color,
                        new_icon,
                        new_root,
                        new_profile,
                        new_sort,
                    ],
                )
                .map_err(|e| {
                    let msg = e.to_string();
                    if msg.contains("UNIQUE") {
                        MonarrError::Parse("a bucket with that name already exists".into())
                    } else {
                        MonarrError::Database(msg)
                    }
                })?;
                let mut stmt = conn
                    .prepare_cached(&format!("{SELECT_BUCKETS_WITH_COUNT} WHERE b.id = ?1"))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![&id], map_raw_bucket)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |row| Ok(row.map(build_bucket)),
        )
        .await
    }

    /// Delete a bucket and unset `bucket_id = NULL` on all referencing items (never deletes media).
    pub async fn delete_library_bucket(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let locked = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM catalog_items WHERE bucket_id = ?1 AND monarr_restricted_kind(kind))",
                params![&id], |r| r.get::<_, bool>(0),
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
            if locked {
                return Ok(false);
            }
            tx.execute(
                "UPDATE catalog_items SET bucket_id = NULL WHERE bucket_id = ?1",
                params![&id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "UPDATE youtube_channels SET bucket_id = NULL WHERE bucket_id = ?1",
                params![&id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "UPDATE rss_feeds SET bucket_id = NULL WHERE bucket_id = ?1",
                params![&id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let deleted = tx
                .execute("DELETE FROM library_buckets WHERE id = ?1", params![&id])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted > 0)
        })
        .await
    }

    pub async fn set_catalog_item_bucket(
        &self,
        item_id: &str,
        bucket_id: Option<&str>,
    ) -> Result<bool> {
        let item_id = item_id.to_string();
        let bucket_id = bucket_id.map(ToOwned::to_owned);
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "UPDATE catalog_items SET bucket_id = ?2, updated_at = ?3 WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                    params![item_id, bucket_id, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn get_catalog_item_bucket(&self, item_id: &str) -> Result<Option<String>> {
        let item_id = item_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT bucket_id FROM catalog_items WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                params![item_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map(|opt| opt.flatten())
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_catalog_item_buckets(&self) -> Result<HashMap<String, String>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, bucket_id FROM catalog_items WHERE bucket_id IS NOT NULL AND NOT monarr_restricted_kind(kind)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = collect_rows(&mut stmt, [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            Ok(rows.into_iter().collect())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::youtube::NewRssFeedInput;
    use monarr_core::{CatalogItem, MediaKind};
    use std::path::PathBuf;

    #[tokio::test]
    async fn buckets_crud_seeding_backfill_and_safe_delete() {
        let db = Database::open_in_memory().unwrap();

        // 1. Default buckets seeded on fresh DB.
        let initial = db.list_library_buckets().await.unwrap();
        assert_eq!(initial.len(), 2);
        assert!(initial.iter().any(|b| b.id == "kids-shows"));
        assert!(initial.iter().any(|b| b.id == "my-channels"));

        // 2. Validation checks.
        assert!(validate_bucket_fields(Some(""), Some("sky"), None).is_err());
        assert!(validate_bucket_fields(Some("Docs"), Some("neon"), None).is_err());
        assert!(validate_bucket_fields(Some("Docs"), Some("sky"), Some("relative/path")).is_err());
        assert!(validate_bucket_fields(Some("Docs"), Some("sky"), Some("/data/../etc")).is_err());
        assert!(validate_bucket_fields(Some("Docs"), Some("sky"), Some("/data/docs")).is_ok());
        assert_eq!(slugify_bucket_id("Kids' Shows!"), "kids-shows");

        // 3. Create custom bucket + assign catalog item, YouTube channel, and RSS feed.
        let created = db
            .create_library_bucket(&NewLibraryBucketInput {
                id: slugify_bucket_id("Tech & Science"),
                name: "Tech & Science".into(),
                color: "violet".into(),
                icon: "cpu".into(),
                default_root_path: Some("/data/Library/tech".into()),
                default_quality_profile: Some("hd-1080p".into()),
                sort_order: 30,
            })
            .await
            .unwrap();
        assert_eq!(created.id, "tech-science");
        assert_eq!(created.item_count, 0);

        let now = Utc::now();
        let item = CatalogItem {
            id: "tv-blippi".into(),
            kind: MediaKind::Tv,
            title: "Blippi".into(),
            year: Some(2014),
            external_id: Some("tvdb:359123".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/data/Library/kids/tv/Blippi"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        db.set_catalog_item_bucket(&item.id, Some(&created.id))
            .await
            .unwrap();

        let ch = db
            .upsert_manual_youtube_channel(
                "UC_tech_001",
                "Tech Channel",
                Some("@tech"),
                "https://www.youtube.com/channel/UC_tech_001",
                None,
                true,
                None,
            )
            .await
            .unwrap();
        db.update_youtube_channel(
            &ch.channel_id,
            crate::youtube::YouTubeChannelPatch {
                bucket_id: Some(Some(created.id.clone())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let feed = db
            .upsert_rss_feed(&NewRssFeedInput {
                id: "rss-tech-1".into(),
                title: "Tech Pod".into(),
                feed_url: "https://example.org/tech.xml".into(),
                feed_kind: "podcast".into(),
                enabled: true,
                poll_interval_secs: 3600,
                bucket_id: Some(created.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(feed.bucket_id.as_deref(), Some("tech-science"));

        // item_count should sum catalog_items + youtube_channels + rss_feeds = 3.
        let fetched = db.get_library_bucket(&created.id).await.unwrap().unwrap();
        assert_eq!(fetched.item_count, 3);

        // Update bucket name & color.
        let updated = db
            .update_library_bucket(
                &created.id,
                &LibraryBucketPatch {
                    name: Some("Science & Tech".into()),
                    color: Some("emerald".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "Science & Tech");
        assert_eq!(updated.color, "emerald");

        // A shared legacy bucket cannot expose or detach a restricted item.
        let change_kind = |kind: &'static str| {
            db.with_conn(move |conn| {
                conn.execute(
                    "UPDATE catalog_items SET kind = ?1 WHERE id = 'tv-blippi'",
                    params![kind],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
        };
        change_kind("adult").await.unwrap();
        let mixed = db.get_library_bucket(&created.id).await.unwrap().unwrap();
        assert_eq!(mixed.item_count, 2);
        assert_eq!(db.get_catalog_item_bucket(&item.id).await.unwrap(), None);
        assert!(db.list_catalog_item_buckets().await.unwrap().is_empty());
        assert!(!db.set_catalog_item_bucket(&item.id, None).await.unwrap());
        assert!(!db.delete_library_bucket(&created.id).await.unwrap());
        change_kind("tv").await.unwrap();
        assert_eq!(
            db.get_catalog_item_bucket(&item.id).await.unwrap(),
            Some(created.id.clone())
        );

        // Delete bucket: MUST clear bucket_id = NULL and NEVER delete media items!
        assert!(db.delete_library_bucket(&created.id).await.unwrap());
        assert!(db.get_library_bucket(&created.id).await.unwrap().is_none());
        assert!(db.get_catalog_item(&item.id).await.unwrap().is_some());
        assert_eq!(db.get_catalog_item_bucket(&item.id).await.unwrap(), None);
        let ch_after = db
            .get_youtube_channel(&ch.channel_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ch_after.bucket_id, None);
        let feed_after = db.get_rss_feed(&feed.id).await.unwrap().unwrap();
        assert_eq!(feed_after.bucket_id, None);
    }

    #[tokio::test]
    async fn create_and_update_bucket_validate_fields() {
        let db = Database::open_in_memory().unwrap();
        let bad = NewLibraryBucketInput {
            id: "bad".into(),
            name: "   ".into(),
            color: "sky".into(),
            icon: "folder".into(),
            default_root_path: None,
            default_quality_profile: None,
            sort_order: 0,
        };
        assert!(matches!(
            db.create_library_bucket(&bad).await,
            Err(MonarrError::Parse(_))
        ));
        let ok = db
            .create_library_bucket(&NewLibraryBucketInput {
                id: "valid".into(),
                name: "Valid".into(),
                color: "sky".into(),
                icon: "folder".into(),
                default_root_path: Some("/movies".into()),
                default_quality_profile: None,
                sort_order: 0,
            })
            .await
            .unwrap();
        assert!(matches!(
            db.update_library_bucket(
                &ok.id,
                &LibraryBucketPatch {
                    color: Some("neon".into()),
                    ..Default::default()
                },
            )
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            db.update_library_bucket(
                &ok.id,
                &LibraryBucketPatch {
                    default_root_path: Some(Some("../escape".into())),
                    ..Default::default()
                },
            )
            .await,
            Err(MonarrError::Parse(_))
        ));
    }

    #[test]
    fn bucket_patch_distinguishes_omitted_null_and_value() {
        let omitted: LibraryBucketPatch = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.default_root_path, None);
        assert_eq!(omitted.default_quality_profile, None);

        let cleared: LibraryBucketPatch =
            serde_json::from_str(r#"{"default_root_path":null,"default_quality_profile":null}"#)
                .unwrap();
        assert_eq!(cleared.default_root_path, Some(None));
        assert_eq!(cleared.default_quality_profile, Some(None));

        let set: LibraryBucketPatch = serde_json::from_str(
            r#"{"default_root_path":"/data/tv","default_quality_profile":"hd"}"#,
        )
        .unwrap();
        assert_eq!(set.default_root_path, Some(Some("/data/tv".to_string())));
        assert_eq!(set.default_quality_profile, Some(Some("hd".to_string())));
    }
}
