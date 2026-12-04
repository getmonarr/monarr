use chrono::{DateTime, Utc};
use monarr_core::{
    EventBus, MediaIssueComment, MediaIssueRecord, MediaKind, MonarrError, MonarrEvent, Result,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Issue category reported by users on library or Plex media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueType {
    Video,
    Audio,
    Subtitle,
    Other,
}

impl IssueType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Subtitle => "subtitles",
            Self::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "video" => Ok(Self::Video),
            "audio" => Ok(Self::Audio),
            "subtitle" | "subtitles" => Ok(Self::Subtitle),
            "other" => Ok(Self::Other),
            other => Err(MonarrError::Parse(format!(
                "unsupported issue_type '{other}' (expected video|audio|subtitles|other)"
            ))),
        }
    }
}

/// Issue lifecycle state (`open` or `resolved`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueStatus {
    #[default]
    Open,
    Resolved,
}

impl IssueStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "resolved" => Ok(Self::Resolved),
            other => Err(MonarrError::Parse(format!(
                "unsupported issue status '{other}' (expected open|resolved)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReportIssueInput {
    pub catalog_item_id: Option<String>,
    pub kind: MediaKind,
    pub title: String,
    pub tmdb_id: Option<u64>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub issue_type: IssueType,
    pub message: String,
    pub reported_by_user_id: Option<String>,
    pub reported_by_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddIssueCommentInput {
    pub issue_id: String,
    pub user_id: Option<String>,
    pub author_name: String,
    pub body: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IssueListFilter {
    pub status: Option<IssueStatus>,
    pub issue_type: Option<IssueType>,
    pub reported_by_user_id: Option<String>,
    pub catalog_item_id: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaIssueDetail {
    pub issue: MediaIssueRecord,
    pub comments: Vec<MediaIssueComment>,
}

/// Seerr-compatible media issue tracker backed by `media_issues` and `media_issue_comments`.
#[derive(Clone)]
pub struct IssuesService {
    db: Database,
    events: EventBus,
}

impl IssuesService {
    pub fn new(db: Database, events: EventBus) -> Self {
        Self { db, events }
    }

    pub async fn report_issue(&self, input: ReportIssueInput) -> Result<MediaIssueRecord> {
        let title = input.title.trim();
        if title.is_empty() {
            return Err(MonarrError::Parse("issue title cannot be empty".into()));
        }
        let message = input.message.trim();
        if message.is_empty() {
            return Err(MonarrError::Parse("issue message cannot be empty".into()));
        }
        let reporter = if input.reported_by_name.trim().is_empty() {
            "user".to_string()
        } else {
            input.reported_by_name.trim().to_string()
        };

        let now = Utc::now();
        let rec = MediaIssueRecord {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: input
                .catalog_item_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            kind: input.kind,
            title: title.to_string(),
            tmdb_id: input.tmdb_id,
            season_number: input.season_number,
            episode_number: input.episode_number,
            issue_type: input.issue_type.as_str().to_string(),
            status: IssueStatus::Open.as_str().to_string(),
            message: message.to_string(),
            reported_by_user_id: input.reported_by_user_id,
            reported_by_name: reporter.clone(),
            resolved_by_user_id: None,
            resolution_note: None,
            created_at: now,
            updated_at: now,
            resolved_at: None,
        };

        let r = rec.clone();
        self.db
            .with_conn(move |conn| {
                // Verify catalog_item_id exists if provided; if stale, null out rather than failing FK.
                let cat_id = match r.catalog_item_id.as_deref() {
                    Some(cid) => {
                        let exists: bool = conn
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id = ?1)",
                                params![cid],
                                |row| row.get::<_, i64>(0),
                            )
                            .map(|v| v != 0)
                            .unwrap_or(false);
                        if exists {
                            Some(cid.to_string())
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                conn.execute(
                    "INSERT INTO media_issues (
                        id, catalog_item_id, kind, title, tmdb_id, season_number, episode_number,
                        issue_type, status, message, reported_by_user_id, reported_by_name,
                        resolved_by_user_id, resolution_note, created_at, updated_at, resolved_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, NULL, ?13, ?14, NULL)",
                    params![
                        r.id,
                        cat_id,
                        r.kind.as_str(),
                        r.title,
                        r.tmdb_id.and_then(|v| i64::try_from(v).ok()),
                        r.season_number,
                        r.episode_number,
                        r.issue_type,
                        r.status,
                        r.message,
                        r.reported_by_user_id,
                        r.reported_by_name,
                        r.created_at.to_rfc3339(),
                        r.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        self.events.publish(MonarrEvent::MediaIssueReported {
            issue_id: rec.id.clone(),
            kind: rec.kind,
            title: rec.title.clone(),
            issue_type: rec.issue_type.clone(),
            reported_by: reporter,
            message: rec.message.clone(),
            at: now,
        });

        Ok(rec)
    }

    pub async fn get_issue(&self, issue_id: &str) -> Result<Option<MediaIssueDetail>> {
        let id = issue_id.to_string();
        self.db
            .with_conn(move |conn| {
                let issue = conn
                    .query_row(
                        &format!("{ISSUE_SELECT_SQL} WHERE id = ?1"),
                        params![id],
                        map_issue_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(issue) = issue else {
                    return Ok(None);
                };
                let mut stmt = conn
                    .prepare(
                        "SELECT id, issue_id, user_id, author_name, body, created_at
                         FROM media_issue_comments
                         WHERE issue_id = ?1
                         ORDER BY created_at ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![issue.id], map_comment_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut comments = Vec::new();
                for r in rows {
                    comments.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(Some(MediaIssueDetail { issue, comments }))
            })
            .await
    }

    pub async fn list_issues(&self, filter: IssueListFilter) -> Result<Vec<MediaIssueRecord>> {
        let limit = filter.limit.unwrap_or(200).clamp(1, 500);
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(&format!(
                        "{ISSUE_SELECT_SQL} ORDER BY created_at DESC LIMIT ?1"
                    ))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![i64::try_from(limit).unwrap_or(200)], map_issue_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    let rec = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(st) = filter.status {
                        if !rec.status.eq_ignore_ascii_case(st.as_str()) {
                            continue;
                        }
                    }
                    if let Some(it) = filter.issue_type {
                        if !rec.issue_type.eq_ignore_ascii_case(it.as_str()) {
                            continue;
                        }
                    }
                    if let Some(ref uid) = filter.reported_by_user_id {
                        if rec.reported_by_user_id.as_deref() != Some(uid.as_str()) {
                            continue;
                        }
                    }
                    if let Some(ref cid) = filter.catalog_item_id {
                        if rec.catalog_item_id.as_deref() != Some(cid.as_str()) {
                            continue;
                        }
                    }
                    out.push(rec);
                }
                Ok(out)
            })
            .await
    }

    pub async fn add_comment(&self, input: AddIssueCommentInput) -> Result<MediaIssueComment> {
        let body = input.body.trim();
        if body.is_empty() {
            return Err(MonarrError::Parse("comment body cannot be empty".into()));
        }
        let author = if input.author_name.trim().is_empty() {
            "user".to_string()
        } else {
            input.author_name.trim().to_string()
        };
        let now = Utc::now();
        let comment = MediaIssueComment {
            id: Uuid::new_v4().to_string(),
            issue_id: input.issue_id.clone(),
            user_id: input.user_id,
            author_name: author,
            body: body.to_string(),
            created_at: now,
        };
        let c = comment.clone();
        self.db
            .with_conn(move |conn| {
                let exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_issues WHERE id = ?1)",
                        params![c.issue_id],
                        |r| r.get::<_, i64>(0),
                    )
                    .map(|v| v != 0)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if !exists {
                    return Err(MonarrError::NotFound(format!(
                        "issue '{}' not found",
                        c.issue_id
                    )));
                }
                let now_s = c.created_at.to_rfc3339();
                conn.execute(
                    "INSERT INTO media_issue_comments (id, issue_id, user_id, author_name, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![c.id, c.issue_id, c.user_id, c.author_name, c.body, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "UPDATE media_issues SET updated_at = ?2 WHERE id = ?1",
                    params![c.issue_id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        Ok(comment)
    }

    pub async fn resolve_issue(
        &self,
        issue_id: &str,
        resolved_by_user_id: Option<&str>,
        resolved_by_name: &str,
        resolution_note: Option<&str>,
    ) -> Result<MediaIssueRecord> {
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let id = issue_id.to_string();
        let resolver_id = resolved_by_user_id.map(ToOwned::to_owned);
        let note = resolution_note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let resolver_name = if resolved_by_name.trim().is_empty() {
            "admin".to_string()
        } else {
            resolved_by_name.trim().to_string()
        };

        let updated = self
            .db
            .with_conn(move |conn| {
                let changed = conn
                    .execute(
                        "UPDATE media_issues
                         SET status = 'resolved',
                             resolved_by_user_id = ?2,
                             resolution_note = ?3,
                             updated_at = ?4,
                             resolved_at = ?4
                         WHERE id = ?1",
                        params![id, resolver_id, note, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if changed == 0 {
                    return Err(MonarrError::NotFound(format!("issue '{id}' not found")));
                }
                conn.query_row(
                    &format!("{ISSUE_SELECT_SQL} WHERE id = ?1"),
                    params![id],
                    map_issue_row,
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;

        self.events.publish(MonarrEvent::MediaIssueResolved {
            issue_id: updated.id.clone(),
            kind: updated.kind,
            title: updated.title.clone(),
            resolved_by: resolver_name,
            resolution_note: updated.resolution_note.clone(),
            at: now,
        });

        Ok(updated)
    }

    pub async fn reopen_issue(&self, issue_id: &str) -> Result<MediaIssueRecord> {
        let id = issue_id.to_string();
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let changed = conn
                    .execute(
                        "UPDATE media_issues
                         SET status = 'open',
                             resolved_by_user_id = NULL,
                             resolution_note = NULL,
                             resolved_at = NULL,
                             updated_at = ?2
                         WHERE id = ?1",
                        params![id, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if changed == 0 {
                    return Err(MonarrError::NotFound(format!("issue '{id}' not found")));
                }
                conn.query_row(
                    &format!("{ISSUE_SELECT_SQL} WHERE id = ?1"),
                    params![id],
                    map_issue_row,
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn delete_issue(&self, issue_id: &str) -> Result<bool> {
        let id = issue_id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute("DELETE FROM media_issues WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }
}

const ISSUE_SELECT_SQL: &str = "SELECT
    id, catalog_item_id, kind, title, tmdb_id, season_number, episode_number,
    issue_type, status, message, reported_by_user_id, reported_by_name,
    resolved_by_user_id, resolution_note, created_at, updated_at, resolved_at
 FROM media_issues";

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_issue_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<MediaIssueRecord> {
    let kind_s: String = row.get(2)?;
    Ok(MediaIssueRecord {
        id: row.get(0)?,
        catalog_item_id: row.get(1)?,
        kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        title: row.get(3)?,
        tmdb_id: row
            .get::<_, Option<i64>>(4)?
            .and_then(|v| u64::try_from(v).ok()),
        season_number: row.get(5)?,
        episode_number: row.get(6)?,
        issue_type: row.get(7)?,
        status: row.get(8)?,
        message: row.get(9)?,
        reported_by_user_id: row.get(10)?,
        reported_by_name: row.get(11)?,
        resolved_by_user_id: row.get(12)?,
        resolution_note: row.get(13)?,
        created_at: parse_dt(&row.get::<_, String>(14)?),
        updated_at: parse_dt(&row.get::<_, String>(15)?),
        resolved_at: row.get::<_, Option<String>>(16)?.map(|s| parse_dt(&s)),
    })
}

fn map_comment_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<MediaIssueComment> {
    Ok(MediaIssueComment {
        id: row.get(0)?,
        issue_id: row.get(1)?,
        user_id: row.get(2)?,
        author_name: row.get(3)?,
        body: row.get(4)?,
        created_at: parse_dt(&row.get::<_, String>(5)?),
    })
}
