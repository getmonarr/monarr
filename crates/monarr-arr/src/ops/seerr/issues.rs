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
    pub cursor: Option<String>,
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
        input.kind.ensure_public_catalog()?;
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
        let mut rec = MediaIssueRecord {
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
        let persisted_cat_id = self
            .db
            .with_conn(move |conn| {
                // Verify catalog_item_id exists and is public; if stale or restricted, null out rather than failing FK.
                let cat_id = match r.catalog_item_id.as_deref() {
                    Some(cid) => {
                        let exists: bool = conn
                            .query_row(
                                "SELECT EXISTS(
                                    SELECT 1 FROM catalog_items c
                                    WHERE c.id = ?1
                                      AND NOT monarr_restricted_kind(c.kind)
                                      AND NOT EXISTS (
                                          SELECT 1 FROM media_requests mr
                                          WHERE mr.catalog_item_id = c.id
                                            AND monarr_restricted_kind(mr.kind)
                                      )
                                )",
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
                Ok(cat_id)
            })
            .await?;
        rec.catalog_item_id = persisted_cat_id;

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
                         ORDER BY created_at ASC, id ASC",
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
        self.list_issues_page(filter).await.map(|(rows, _)| rows)
    }

    /// Keyset pagination keeps the boundary stable even after the cursor row is deleted.
    pub async fn list_issues_page(
        &self,
        filter: IssueListFilter,
    ) -> Result<(Vec<MediaIssueRecord>, Option<String>)> {
        let limit = filter.limit.unwrap_or(200).clamp(1, 500);
        self.db
            .with_conn(move |conn| {
                let before = match filter.cursor.as_deref() {
                    Some(cursor) => Some(
                        cursor
                            .split_once('|')
                            .filter(|(at, id)| {
                                DateTime::parse_from_rfc3339(at).is_ok() && !id.is_empty()
                            })
                            .ok_or_else(|| MonarrError::Parse("invalid issue cursor".into()))?,
                    ),
                    None => None,
                };
                let mut stmt = conn
                    .prepare(&format!(
                        "{ISSUE_SELECT_SQL}
                         WHERE (?2 IS NULL OR status = ?2 COLLATE NOCASE)
                           AND (?3 IS NULL OR issue_type = ?3 COLLATE NOCASE)
                           AND (?4 IS NULL OR reported_by_user_id = ?4)
                           AND (?5 IS NULL OR catalog_item_id = ?5)
                           AND (?6 IS NULL OR (created_at, id) < (?6, ?7))
                         ORDER BY created_at DESC, id DESC LIMIT ?1"
                    ))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(
                        params![
                            i64::try_from(limit + 1).unwrap_or(201),
                            filter.status.map(|s| s.as_str()),
                            filter.issue_type.map(|it| it.as_str()),
                            filter.reported_by_user_id.as_deref(),
                            filter.catalog_item_id.as_deref(),
                            before.map(|c| c.0),
                            before.map(|c| c.1),
                        ],
                        |row| Ok((map_issue_row(row)?, row.get::<_, String>(14)?)),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                let mut cursor = None;
                for r in rows {
                    let (issue, created_at) =
                        r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if out.len() == limit {
                        return Ok((out, cursor));
                    }
                    if out.len() + 1 == limit {
                        cursor = Some(format!("{created_at}|{}", issue.id));
                    }
                    out.push(issue);
                }
                Ok((out, None))
            })
            .await
    }

    pub async fn add_comment(&self, input: AddIssueCommentInput) -> Result<MediaIssueComment> {
        self.add_comment_inner(input, None).await
    }

    pub async fn add_own_comment(
        &self,
        input: AddIssueCommentInput,
        authenticated_user_id: &str,
    ) -> Result<MediaIssueComment> {
        if authenticated_user_id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "authenticated user id cannot be empty".into(),
            ));
        }
        if let Some(ref claimed_user_id) = input.user_id {
            if claimed_user_id != authenticated_user_id {
                return Err(MonarrError::Policy(
                    "comment user_id does not match authenticated user".into(),
                ));
            }
        }
        let mut scoped_input = input;
        scoped_input.user_id = Some(authenticated_user_id.to_string());
        self.add_comment_inner(scoped_input, Some(authenticated_user_id))
            .await
    }

    async fn add_comment_inner(
        &self,
        input: AddIssueCommentInput,
        required_owner_user_id: Option<&str>,
    ) -> Result<MediaIssueComment> {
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
        let owner_id = required_owner_user_id.map(ToOwned::to_owned);
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let now_s = c.created_at.to_rfc3339();
                let changed = match owner_id.as_deref() {
                    Some(uid) => tx
                        .execute(
                            &format!(
                                "UPDATE media_issues
                                 SET updated_at = ?2
                                 WHERE id = ?1
                                   AND reported_by_user_id IS NOT NULL
                                   AND reported_by_user_id = ?3
                                   AND {PUBLIC_ISSUE_PREDICATE}"
                            ),
                            params![c.issue_id, now_s, uid],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                    None => tx
                        .execute(
                            &format!(
                                "UPDATE media_issues
                                 SET updated_at = ?2
                                 WHERE id = ?1
                                   AND {PUBLIC_ISSUE_PREDICATE}"
                            ),
                            params![c.issue_id, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                };
                if changed == 0 {
                    return Err(MonarrError::NotFound(format!(
                        "issue '{}' not found",
                        c.issue_id
                    )));
                }
                tx.execute(
                    "INSERT INTO media_issue_comments (id, issue_id, user_id, author_name, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![c.id, c.issue_id, c.user_id, c.author_name, c.body, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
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

        let (updated, changed) = self
            .db
            .with_conn(move |conn| {
                let changed = conn
                    .execute(
                        &format!(
                            "UPDATE media_issues
                             SET status = 'resolved',
                                 resolved_by_user_id = ?2,
                                 resolution_note = ?3,
                                 updated_at = ?4,
                                 resolved_at = ?4
                             WHERE id = ?1 AND status != 'resolved' AND {PUBLIC_ISSUE_PREDICATE}"
                        ),
                        params![id, resolver_id, note, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.query_row(
                    &format!("{ISSUE_SELECT_SQL} WHERE id = ?1"),
                    params![id],
                    map_issue_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .ok_or_else(|| MonarrError::NotFound(format!("issue '{id}' not found")))
                .map(|issue| (issue, changed))
            })
            .await?;
        if changed == 0 {
            return Ok(updated);
        }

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
                conn.execute(
                    &format!(
                        "UPDATE media_issues
                             SET status = 'open',
                                 resolved_by_user_id = NULL,
                                 resolution_note = NULL,
                                 resolved_at = NULL,
                                 updated_at = ?2
                             WHERE id = ?1 AND status != 'open' AND {PUBLIC_ISSUE_PREDICATE}"
                    ),
                    params![id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.query_row(
                    &format!("{ISSUE_SELECT_SQL} WHERE id = ?1"),
                    params![id],
                    map_issue_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .ok_or_else(|| MonarrError::NotFound(format!("issue '{id}' not found")))
            })
            .await
    }

    pub async fn delete_issue(&self, issue_id: &str) -> Result<bool> {
        let id = issue_id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        &format!(
                            "DELETE FROM media_issues WHERE id = ?1 AND {PUBLIC_ISSUE_PREDICATE}"
                        ),
                        params![id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    /// Retrieve a single issue comment enforcing public-issue scope and strict
    /// author-or-issue-owner-or-privileged visibility.
    pub async fn get_comment(
        &self,
        comment_id: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<Option<MediaIssueComment>> {
        let cid = comment_id.trim().to_string();
        if cid.is_empty() {
            return Ok(None);
        }
        let actor = actor_user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        self.db
            .with_conn(move |conn| {
                let row: Option<(MediaIssueComment, Option<String>)> = conn
                    .query_row(
                        &format!(
                            "SELECT c.id, c.issue_id, c.user_id, c.author_name, c.body, c.created_at,
                                    media_issues.reported_by_user_id
                             FROM media_issue_comments c
                             JOIN media_issues ON media_issues.id = c.issue_id
                             WHERE c.id = ?1 AND {PUBLIC_ISSUE_PREDICATE}"
                        ),
                        params![cid],
                        |r| {
                            let comment = map_comment_row(r)?;
                            let issue_owner: Option<String> = r.get(6)?;
                            Ok((comment, issue_owner))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some((comment, issue_owner)) = row else {
                    return Ok(None);
                };
                if !is_privileged {
                    let is_author = actor.is_some() && comment.user_id == actor;
                    let is_issue_owner = actor.is_some() && issue_owner == actor;
                    if !is_author && !is_issue_owner {
                        return Err(MonarrError::Policy(
                            "forbidden: comment belongs to another user".into(),
                        ));
                    }
                }
                Ok(Some(comment))
            })
            .await
    }

    /// Edit an existing issue comment with strict author-or-admin ownership check.
    pub async fn update_comment(
        &self,
        comment_id: &str,
        new_body: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<MediaIssueComment> {
        let cid = comment_id.trim().to_string();
        if cid.is_empty() {
            return Err(MonarrError::Parse("comment_id cannot be empty".into()));
        }
        let body = new_body.trim().to_string();
        if body.is_empty() {
            return Err(MonarrError::Parse("comment body cannot be empty".into()));
        }
        let actor = actor_user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing: Option<MediaIssueComment> = tx
                    .query_row(
                        &format!(
                            "SELECT c.id, c.issue_id, c.user_id, c.author_name, c.body, c.created_at
                             FROM media_issue_comments c
                             JOIN media_issues ON media_issues.id = c.issue_id
                             WHERE c.id = ?1 AND {PUBLIC_ISSUE_PREDICATE}"
                        ),
                        params![cid],
                        map_comment_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(mut comment) = existing else {
                    return Err(MonarrError::NotFound(format!("comment '{cid}' not found")));
                };
                if !is_privileged && (actor.is_none() || comment.user_id != actor) {
                    return Err(MonarrError::Policy(
                        "forbidden: only the comment author or an admin may edit this comment"
                            .into(),
                    ));
                }
                tx.execute(
                    "UPDATE media_issue_comments SET body = ?2 WHERE id = ?1",
                    params![comment.id, body],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "UPDATE media_issues SET updated_at = ?2 WHERE id = ?1",
                    params![comment.issue_id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                comment.body = body;
                Ok(comment)
            })
            .await
    }

    /// Delete an issue comment with strict author-or-admin ownership check.
    pub async fn delete_comment(
        &self,
        comment_id: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<bool> {
        let cid = comment_id.trim().to_string();
        if cid.is_empty() {
            return Ok(false);
        }
        let actor = actor_user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing: Option<(String, Option<String>)> = tx
                    .query_row(
                        &format!(
                            "SELECT c.id, c.user_id
                             FROM media_issue_comments c
                             JOIN media_issues ON media_issues.id = c.issue_id
                             WHERE c.id = ?1 AND {PUBLIC_ISSUE_PREDICATE}"
                        ),
                        params![cid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some((_, owner_uid)) = existing else {
                    return Ok(false);
                };
                if !is_privileged && (actor.is_none() || owner_uid != actor) {
                    return Err(MonarrError::Policy(
                        "forbidden: only the comment author or an admin may delete this comment"
                            .into(),
                    ));
                }
                let deleted = tx
                    .execute(
                        "DELETE FROM media_issue_comments WHERE id = ?1",
                        params![cid],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    > 0;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(deleted)
            })
            .await
    }
}

const PUBLIC_ISSUE_PREDICATE: &str = "NOT monarr_restricted_kind(media_issues.kind)
    AND NOT EXISTS (
        SELECT 1 FROM catalog_items c
        WHERE c.id = media_issues.catalog_item_id
          AND monarr_restricted_kind(c.kind)
    )
    AND NOT EXISTS (
        SELECT 1 FROM media_requests mr
        WHERE mr.catalog_item_id = media_issues.catalog_item_id
          AND monarr_restricted_kind(mr.kind)
    )";

const ISSUE_SELECT_SQL: &str = "SELECT
    id, catalog_item_id, kind, title, tmdb_id, season_number, episode_number,
    issue_type, status, message, reported_by_user_id, reported_by_name,
    resolved_by_user_id, resolution_note, created_at, updated_at, resolved_at
 FROM (
    SELECT * FROM media_issues
    WHERE NOT monarr_restricted_kind(media_issues.kind)
      AND NOT EXISTS (
          SELECT 1 FROM catalog_items c
          WHERE c.id = media_issues.catalog_item_id
            AND monarr_restricted_kind(c.kind)
      )
      AND NOT EXISTS (
          SELECT 1 FROM media_requests mr
          WHERE mr.catalog_item_id = media_issues.catalog_item_id
            AND monarr_restricted_kind(mr.kind)
      )
 )";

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

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::CatalogItem;
    use serde_json::json;
    use std::path::PathBuf;

    #[tokio::test]
    async fn portal_issues_cursor_survives_deleted_boundary_and_repeated_status() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x < 501)
                 INSERT INTO media_issues (
                    id, kind, title, issue_type, status, message, reported_by_name, created_at, updated_at
                 ) SELECT printf('issue-%03d', x), 'movie', 'Shared', 'video', 'open', 'Test',
                     'Alice', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM n;",
            ).map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
        let svc = IssuesService::new(db, EventBus::default());
        let (first, cursor) = svc
            .list_issues_page(IssueListFilter {
                limit: Some(500),
                ..Default::default()
            })
            .await?;
        assert_eq!(first.len(), 500);
        assert!(cursor.is_some());
        assert!(svc.delete_issue(&first[499].id).await?);
        let (remaining, cursor) = svc
            .list_issues_page(IssueListFilter {
                cursor,
                ..Default::default()
            })
            .await?;
        assert!(cursor.is_none());
        assert_eq!(remaining.len(), 1);
        let id = "issue-001";
        assert_eq!(remaining[0].id, id);
        let resolved = svc.resolve_issue(id, None, "manager", Some("done")).await?;
        let repeated = svc.resolve_issue(id, None, "admin", None).await?;
        assert_eq!(resolved.resolved_at, repeated.resolved_at);
        assert_eq!(repeated.resolution_note.as_deref(), Some("done"));
        assert_eq!(svc.reopen_issue(id).await?.status, "open");
        assert!(svc
            .get_issue(id)
            .await?
            .unwrap()
            .issue
            .resolved_at
            .is_none());
        Ok(())
    }

    #[tokio::test]
    async fn portal_issues_hide_restricted_aliases_and_filter_before_paging() -> Result<()> {
        let db = Database::open_in_memory()?;
        let svc = IssuesService::new(db.clone(), EventBus::default());
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "pub-cat".into(),
            kind: MediaKind::Movie,
            title: "Synthetic Public Item".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/tmp/synthetic-public"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        // Seed actors, restricted catalog item, restricted request-linked catalog item, and restricted issues.
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO users (
                    id, username, role, created_at, updated_at
                 ) VALUES
                    ('u1', 'user1', 'requester', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('u2', 'user2', 'requester', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('admin', 'admin', 'admin', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO catalog_items (
                    id, kind, title, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                 ) VALUES
                    ('restr-cat', '  XxX  ', 'Synthetic Restricted Catalog', 1, 'default', '/tmp/r1', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('req-restr-cat', 'movie', 'Synthetic Request Linked Catalog', 1, 'default', '/tmp/r2', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO media_requests (
                    id, kind, title, requested_by, status, catalog_item_id, created_at, updated_at
                 ) VALUES
                    ('req-restr', '  ADULT ', 'Synthetic Restricted Request', 'u1', 'pending', 'req-restr-cat', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO media_issues (
                    id, catalog_item_id, kind, title, issue_type, status, message, reported_by_user_id, reported_by_name, created_at, updated_at
                 ) VALUES
                    ('pub-older', 'pub-cat', 'movie', 'Synthetic Older Public', 'video', 'open', 'Older matching public', 'u1', 'user1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('pub-other', NULL, 'tv', 'Synthetic Newer Unbound', 'audio', 'resolved', 'Newer unbound other', 'u2', 'user2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
                    ('restr-direct', NULL, '  AdUlT ', 'Synthetic Direct Restricted', 'video', 'open', 'Hidden direct', 'u1', 'user1', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
                    ('restr-cat-link', 'restr-cat', 'movie', 'Synthetic Cat Linked Restricted', 'video', 'open', 'Hidden cat link', 'u1', 'user1', '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
                    ('restr-req-link', 'req-restr-cat', 'movie', 'Synthetic Req Linked Restricted', 'video', 'open', 'Hidden req link', 'u1', 'user1', '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        // Direct restricted report is rejected.
        let direct_err = svc
            .report_issue(ReportIssueInput {
                catalog_item_id: None,
                kind: MediaKind::Adult,
                title: "Synthetic Blocked".into(),
                tmdb_id: None,
                season_number: None,
                episode_number: None,
                issue_type: IssueType::Video,
                message: "Should fail".into(),
                reported_by_user_id: Some("u1".into()),
                reported_by_name: "user1".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(direct_err, MonarrError::Policy(_)));

        // Reporting with restricted vs absent catalog_item_id is indistinguishable (both become unbound).
        let from_absent = svc
            .report_issue(ReportIssueInput {
                catalog_item_id: Some("absent-cat".into()),
                kind: MediaKind::Movie,
                title: "Synthetic Unbound A".into(),
                tmdb_id: None,
                season_number: None,
                episode_number: None,
                issue_type: IssueType::Other,
                message: "Unbound note".into(),
                reported_by_user_id: Some("u1".into()),
                reported_by_name: "user1".into(),
            })
            .await?;
        let from_restricted = svc
            .report_issue(ReportIssueInput {
                catalog_item_id: Some("restr-cat".into()),
                kind: MediaKind::Movie,
                title: "Synthetic Unbound B".into(),
                tmdb_id: None,
                season_number: None,
                episode_number: None,
                issue_type: IssueType::Other,
                message: "Unbound note".into(),
                reported_by_user_id: Some("u1".into()),
                reported_by_name: "user1".into(),
            })
            .await?;
        assert!(from_absent.catalog_item_id.is_none());
        assert!(from_restricted.catalog_item_id.is_none());

        // Filtering precedes LIMIT=1: newer non-matching/restricted rows must not hide pub-older.
        let page = svc
            .list_issues(IssueListFilter {
                status: Some(IssueStatus::Open),
                issue_type: Some(IssueType::Video),
                reported_by_user_id: Some("u1".into()),
                catalog_item_id: Some("pub-cat".into()),
                limit: Some(1),
                cursor: None,
            })
            .await?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "pub-older");

        // Restricted catalog_item_id filter is indistinguishable from absent catalog_item_id.
        assert!(svc
            .list_issues(IssueListFilter {
                catalog_item_id: Some("restr-cat".into()),
                ..Default::default()
            })
            .await?
            .is_empty());
        assert!(svc
            .list_issues(IssueListFilter {
                catalog_item_id: Some("absent-cat".into()),
                ..Default::default()
            })
            .await?
            .is_empty());

        // Absent vs restricted indistinguishable on get, comment, resolve, reopen, delete.
        for hidden_id in [
            "absent-issue",
            "restr-direct",
            "restr-cat-link",
            "restr-req-link",
        ] {
            assert!(svc.get_issue(hidden_id).await?.is_none());
            assert!(matches!(
                svc.add_comment(AddIssueCommentInput {
                    issue_id: hidden_id.into(),
                    user_id: Some("u1".into()),
                    author_name: "user1".into(),
                    body: "Probe".into(),
                })
                .await,
                Err(MonarrError::NotFound(_))
            ));
            assert!(matches!(
                svc.resolve_issue(hidden_id, Some("admin"), "admin", None)
                    .await,
                Err(MonarrError::NotFound(_))
            ));
            assert!(matches!(
                svc.reopen_issue(hidden_id).await,
                Err(MonarrError::NotFound(_))
            ));
            assert!(!svc.delete_issue(hidden_id).await?);
        }

        // Unbound legitimate workflow remains functional.
        let comment = svc
            .add_comment(AddIssueCommentInput {
                issue_id: from_absent.id.clone(),
                user_id: Some("u1".into()),
                author_name: "user1".into(),
                body: "Legit follow-up".into(),
            })
            .await?;
        assert_eq!(comment.issue_id, from_absent.id);
        let resolved = svc
            .resolve_issue(&from_absent.id, Some("admin"), "admin", Some("Fixed"))
            .await?;
        assert_eq!(resolved.status, "resolved");
        let reopened = svc.reopen_issue(&from_absent.id).await?;
        assert_eq!(reopened.status, "open");
        assert!(svc.get_issue(&from_absent.id).await?.is_some());
        assert!(svc.delete_issue(&from_absent.id).await?);

        Ok(())
    }

    async fn seed_own_comment_fixture() -> Result<(Database, IssuesService)> {
        let db = Database::open_in_memory()?;
        let svc = IssuesService::new(db.clone(), EventBus::default());
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO users (
                    id, username, role, created_at, updated_at
                 ) VALUES
                    ('u1', 'user1', 'requester', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('u2', 'user2', 'requester', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO catalog_items (
                    id, kind, title, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at
                 ) VALUES
                    ('pub-cat', 'movie', 'Public Movie', 1, 'default', '/tmp/pub', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('restr-cat', '  XxX  ', 'Restricted Catalog', 1, 'default', '/tmp/r1', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('req-restr-cat', 'movie', 'Request Linked Catalog', 1, 'default', '/tmp/r2', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO media_requests (
                    id, kind, title, requested_by, status, catalog_item_id, created_at, updated_at
                 ) VALUES
                    ('req-restr', '  ADULT ', 'Restricted Request', 'u1', 'pending', 'req-restr-cat', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO media_issues (
                    id, catalog_item_id, kind, title, issue_type, status, message, reported_by_user_id, reported_by_name, created_at, updated_at
                 ) VALUES
                    ('u1-issue', 'pub-cat', 'movie', 'U1 Public Issue', 'video', 'open', 'Owned by u1', 'u1', 'user1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('u2-issue', 'pub-cat', 'movie', 'U2 Public Issue', 'audio', 'open', 'Owned by u2', 'u2', 'user2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('orphan-issue', 'pub-cat', 'movie', 'Orphan Public Issue', 'other', 'open', 'No owner', NULL, 'anon', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('restr-direct', NULL, '  AdUlT ', 'Direct Restricted', 'video', 'open', 'Hidden direct', 'u1', 'user1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('restr-cat-link', 'restr-cat', 'movie', 'Cat Linked Restricted', 'video', 'open', 'Hidden cat', 'u1', 'user1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('restr-req-link', 'req-restr-cat', 'movie', 'Req Linked Restricted', 'video', 'open', 'Hidden req', 'u1', 'user1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        Ok((db, svc))
    }

    #[tokio::test]
    async fn issue_own_comment_allows_owner_with_omitted_or_matching_user_id() -> Result<()> {
        let (_db, svc) = seed_own_comment_fixture().await?;

        let first = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "u1-issue".into(),
                    user_id: None,
                    author_name: "user1".into(),
                    body: "Owner comment with omitted user_id".into(),
                },
                "u1",
            )
            .await?;
        assert_eq!(first.issue_id, "u1-issue");
        assert_eq!(first.user_id.as_deref(), Some("u1"));

        let second = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "u1-issue".into(),
                    user_id: Some("u1".into()),
                    author_name: "user1".into(),
                    body: "Owner comment with matching user_id".into(),
                },
                "u1",
            )
            .await?;
        assert_eq!(second.issue_id, "u1-issue");
        assert_eq!(second.user_id.as_deref(), Some("u1"));

        let detail = svc.get_issue("u1-issue").await?.expect("issue exists");
        assert_eq!(detail.comments.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn issue_own_comment_denies_foreign_and_missing_indistinguishably() -> Result<()> {
        let (_db, svc) = seed_own_comment_fixture().await?;

        let foreign_err = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "u2-issue".into(),
                    user_id: None,
                    author_name: "user1".into(),
                    body: "Foreign probe".into(),
                },
                "u1",
            )
            .await
            .unwrap_err();
        assert!(matches!(foreign_err, MonarrError::NotFound(_)));

        let missing_err = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "missing-issue".into(),
                    user_id: None,
                    author_name: "user1".into(),
                    body: "Missing probe".into(),
                },
                "u1",
            )
            .await
            .unwrap_err();
        assert!(matches!(missing_err, MonarrError::NotFound(_)));

        let detail = svc.get_issue("u2-issue").await?.expect("u2 issue exists");
        assert!(detail.comments.is_empty());

        // Trusted add_comment remains compatible for manager/admin callers.
        let trusted = svc
            .add_comment(AddIssueCommentInput {
                issue_id: "u2-issue".into(),
                user_id: Some("u1".into()),
                author_name: "admin".into(),
                body: "Trusted admin comment".into(),
            })
            .await?;
        assert_eq!(trusted.issue_id, "u2-issue");
        Ok(())
    }

    #[tokio::test]
    async fn issue_own_comment_denies_spoofed_or_empty_authenticated_user() -> Result<()> {
        let (_db, svc) = seed_own_comment_fixture().await?;

        let spoof_other = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "u1-issue".into(),
                    user_id: Some("u2".into()),
                    author_name: "user1".into(),
                    body: "Spoofed user_id".into(),
                },
                "u1",
            )
            .await
            .unwrap_err();
        assert!(matches!(spoof_other, MonarrError::Policy(_)));

        let spoof_whitespace = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "u1-issue".into(),
                    user_id: Some(" u1 ".into()),
                    author_name: "user1".into(),
                    body: "Whitespace spoof".into(),
                },
                "u1",
            )
            .await
            .unwrap_err();
        assert!(matches!(spoof_whitespace, MonarrError::Policy(_)));

        for empty_auth in ["", "   "] {
            let empty_err = svc
                .add_own_comment(
                    AddIssueCommentInput {
                        issue_id: "u1-issue".into(),
                        user_id: None,
                        author_name: "user1".into(),
                        body: "Empty auth".into(),
                    },
                    empty_auth,
                )
                .await
                .unwrap_err();
            assert!(matches!(empty_err, MonarrError::Policy(_)));
        }

        let detail = svc.get_issue("u1-issue").await?.expect("u1 issue exists");
        assert!(detail.comments.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn issue_own_comment_denies_orphan_and_restricted_issues() -> Result<()> {
        let (db, svc) = seed_own_comment_fixture().await?;

        for denied_id in [
            "orphan-issue",
            "restr-direct",
            "restr-cat-link",
            "restr-req-link",
        ] {
            let err = svc
                .add_own_comment(
                    AddIssueCommentInput {
                        issue_id: denied_id.into(),
                        user_id: Some("u1".into()),
                        author_name: "user1".into(),
                        body: "Should be denied".into(),
                    },
                    "u1",
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::NotFound(_)),
                "expected NotFound for {denied_id}, got {err:?}"
            );
        }

        let count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM media_issue_comments", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn p08_issue_comment_get_update_delete_enforces_author_or_admin_ownership() -> Result<()>
    {
        let (_db, svc) = seed_own_comment_fixture().await?;
        let created = svc
            .add_own_comment(
                AddIssueCommentInput {
                    issue_id: "u1-issue".into(),
                    user_id: Some("u1".into()),
                    author_name: "alice".into(),
                    body: "Initial subtitle timing issue".into(),
                },
                "u1",
            )
            .await?;

        // Non-author non-admin cannot read, edit, or delete another user's comment.
        assert!(matches!(
            svc.get_comment(&created.id, Some("u2"), false).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            svc.update_comment(&created.id, "hijacked", Some("u2"), false)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            svc.delete_comment(&created.id, Some("u2"), false).await,
            Err(MonarrError::Policy(_))
        ));

        // Author can read and update their own comment.
        let fetched = svc
            .get_comment(&created.id, Some("u1"), false)
            .await?
            .expect("author reads own comment");
        assert_eq!(fetched.body, "Initial subtitle timing issue");

        let updated = svc
            .update_comment(&created.id, "Updated timing offset +2s", Some("u1"), false)
            .await?;
        assert_eq!(updated.body, "Updated timing offset +2s");

        // Admin/privileged moderator can read and delete any public comment.
        let admin_view = svc
            .get_comment(&created.id, Some("admin-1"), true)
            .await?
            .expect("admin reads comment");
        assert_eq!(admin_view.body, "Updated timing offset +2s");
        assert!(
            svc.delete_comment(&created.id, Some("admin-1"), true)
                .await?
        );
        assert!(svc
            .get_comment(&created.id, Some("admin-1"), true)
            .await?
            .is_none());
        Ok(())
    }
}
