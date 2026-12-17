//! Ordered provider playlist occurrences scoped by account and provider.
//! Only a complete snapshot may reorder entries or mark absent ones inactive.
//! Partial batches append unseen or inactive occurrences after the current
//! order and never delete rows.
use crate::Database;
use chrono::Utc;
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MAX_PLAYLIST_PAGE_ENTRIES: usize = 10_000;
pub const MAX_PLAYLIST_PAGE_TOKENS: usize = 512;
const PAGE_KV_PREFIX: &str = "playlist.page.v1:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistPageOutcome {
    /// Page was recorded as part of an in-progress crawl; no entries were retired.
    Partial,
    /// Page token was already observed in the current crawl; ignored without retiring entries.
    RepeatedToken,
    /// Final page completed the crawl and reconciled active entries.
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistPageState {
    pub next_page_token: Option<String>,
    pub seen_tokens: Vec<String>,
    pub staged_entries: Vec<(String, String)>,
}

fn db_error(error: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(error.to_string())
}

fn key_part<'a>(label: &str, value: &'a str) -> Result<&'a str> {
    if value.trim().is_empty() {
        return Err(MonarrError::Policy(format!(
            "playlist {label} must not be empty"
        )));
    }
    Ok(value)
}

/// `None` is stored as the empty account, so an explicit empty account would
/// alias it and is rejected.
fn scope(account: Option<&str>, provider: &str, source: &str) -> Result<(String, String, String)> {
    let account = match account {
        Some(account) => key_part("account", account)?,
        None => "",
    };
    Ok((
        account.to_owned(),
        key_part("provider", provider)?.to_owned(),
        key_part("source", source)?.to_owned(),
    ))
}

fn page_kv_key(account: &str, provider: &str, source: &str) -> Result<String> {
    let encoded = serde_json::to_string(&(account, provider, source)).map_err(db_error)?;
    Ok(format!("{PAGE_KV_PREFIX}{encoded}"))
}

fn validate_entries(entries: &[(String, String)]) -> Result<()> {
    let mut seen = HashSet::with_capacity(entries.len());
    for (occurrence, video) in entries {
        key_part("occurrence ID", occurrence)?;
        key_part("video ID", video)?;
        if !seen.insert(occurrence.as_str()) {
            return Err(MonarrError::Policy(
                "duplicate playlist occurrence ID in one batch".into(),
            ));
        }
    }
    Ok(())
}

fn load_page_state_tx(tx: &Transaction<'_>, kv_key: &str) -> Result<Option<PlaylistPageState>> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key=?1",
            params![kv_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    match raw {
        Some(json) => serde_json::from_str(&json).map(Some).map_err(db_error),
        None => Ok(None),
    }
}

fn save_page_state_tx(
    tx: &Transaction<'_>,
    kv_key: &str,
    state: &PlaylistPageState,
) -> Result<()> {
    let json = serde_json::to_string(state).map_err(db_error)?;
    let now = Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
             value_json=excluded.value_json,
             updated_at=excluded.updated_at",
        params![kv_key, json, now],
    )
    .map_err(db_error)?;
    Ok(())
}

fn delete_page_state_tx(tx: &Transaction<'_>, kv_key: &str) -> Result<()> {
    tx.execute("DELETE FROM kv_settings WHERE key=?1", params![kv_key])
        .map_err(db_error)?;
    Ok(())
}

fn apply_entries_tx(
    tx: &Transaction<'_>,
    account: &str,
    provider: &str,
    source: &str,
    entries: &[(String, String)],
    complete: bool,
) -> Result<()> {
    let mut lookup = tx
        .prepare_cached(
            "SELECT video_id, position IS NOT NULL FROM playlist_occurrences
             WHERE account=?1 AND provider=?2 AND source=?3 AND occurrence_id=?4",
        )
        .map_err(db_error)?;
    let mut active = Vec::with_capacity(entries.len());
    for (occurrence, video) in entries {
        let known: Option<(String, bool)> = lookup
            .query_row(params![account, provider, source, occurrence], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
            .map_err(db_error)?;
        if known.as_ref().is_some_and(|(bound, _)| bound != video) {
            return Err(MonarrError::Policy(
                "playlist occurrence ID already belongs to another video".into(),
            ));
        }
        active.push(known.is_some_and(|(_, is_active)| is_active));
    }
    let mut upsert = tx
        .prepare_cached(
            "INSERT INTO playlist_occurrences
                 (account, provider, source, occurrence_id, video_id, position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account, provider, source, occurrence_id)
             DO UPDATE SET position=excluded.position",
        )
        .map_err(db_error)?;
    if complete {
        // Clearing first keeps the unique position index valid
        // while the snapshot assigns its own order.
        tx.execute(
            "UPDATE playlist_occurrences SET position=NULL
             WHERE account=?1 AND provider=?2 AND source=?3",
            params![account, provider, source],
        )
        .map_err(db_error)?;
        for (position, (occurrence, video)) in entries.iter().enumerate() {
            let position = i64::try_from(position).map_err(db_error)?;
            upsert
                .execute(params![
                    account, provider, source, occurrence, video, position
                ])
                .map_err(db_error)?;
        }
    } else {
        let mut next: i64 = tx
            .query_row(
                "SELECT coalesce(max(position) + 1, 0) FROM playlist_occurrences
                 WHERE account=?1 AND provider=?2 AND source=?3",
                params![account, provider, source],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        for ((occurrence, video), active) in entries.iter().zip(active) {
            if !active {
                upsert
                    .execute(params![
                        account, provider, source, occurrence, video, next
                    ])
                    .map_err(db_error)?;
                next += 1;
            }
        }
    }
    Ok(())
}

impl Database {
    /// Record one observed batch of `(occurrence ID, video ID)` pairs for a
    /// stable playlist in a single transaction. A complete snapshot sets the
    /// order and marks absent occurrences inactive. A partial batch keeps
    /// every active position and only appends unseen or inactive occurrences.
    /// A repeated occurrence ID in the batch or a known occurrence bound to a
    /// different video fails without changing anything.
    pub async fn observe_playlist_entries(
        &self,
        account: Option<&str>,
        provider: &str,
        source: &str,
        entries: &[(String, String)],
        complete: bool,
    ) -> Result<()> {
        let (account, provider, source) = scope(account, provider, source)?;
        validate_entries(entries)?;
        let kv_key = page_kv_key(&account, &provider, &source)?;
        let entries = entries.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            apply_entries_tx(&tx, &account, &provider, &source, &entries, complete)?;
            if complete {
                delete_page_state_tx(&tx, &kv_key)?;
            }
            tx.commit().map_err(db_error)
        })
        .await
    }

    /// Record one paged batch of `(occurrence ID, video ID)` pairs for a
    /// stable playlist in a single transaction, persisting bounded crawl state
    /// in `kv_settings`. Incomplete pages (`next_page_token.is_some()`) and
    /// repeated page tokens never retire entries. The final page
    /// (`next_page_token.is_none()`) reconciles the full accumulated snapshot
    /// and clears the persisted crawl state.
    pub async fn observe_playlist_page(
        &self,
        account: Option<&str>,
        provider: &str,
        source: &str,
        page_token: Option<&str>,
        next_page_token: Option<&str>,
        entries: &[(String, String)],
    ) -> Result<PlaylistPageOutcome> {
        let (account, provider, source) = scope(account, provider, source)?;
        if let Some(tok) = page_token {
            key_part("page token", tok)?;
        }
        if let Some(next) = next_page_token {
            key_part("next page token", next)?;
        }
        if page_token.is_some() && page_token == next_page_token {
            return Err(MonarrError::Policy(
                "playlist page token cannot equal next page token".into(),
            ));
        }
        validate_entries(entries)?;
        let kv_key = page_kv_key(&account, &provider, &source)?;
        let page_token = page_token.map(str::to_owned);
        let next_page_token = next_page_token.map(str::to_owned);
        let entries = entries.to_vec();

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let outcome = match page_token.as_deref() {
                None => match next_page_token {
                    Some(next) => {
                        if entries.len() > MAX_PLAYLIST_PAGE_ENTRIES {
                            return Err(MonarrError::Policy(
                                "playlist staged entry limit exceeded".into(),
                            ));
                        }
                        apply_entries_tx(&tx, &account, &provider, &source, &entries, false)?;
                        let state = PlaylistPageState {
                            next_page_token: Some(next),
                            seen_tokens: Vec::new(),
                            staged_entries: entries,
                        };
                        save_page_state_tx(&tx, &kv_key, &state)?;
                        PlaylistPageOutcome::Partial
                    }
                    None => {
                        apply_entries_tx(&tx, &account, &provider, &source, &entries, true)?;
                        delete_page_state_tx(&tx, &kv_key)?;
                        PlaylistPageOutcome::Completed
                    }
                },
                Some(tok) => {
                    let Some(mut state) = load_page_state_tx(&tx, &kv_key)? else {
                        return Err(MonarrError::Policy(
                            "unexpected playlist page token without active crawl".into(),
                        ));
                    };
                    if state.seen_tokens.iter().any(|seen| seen == tok) {
                        return Ok(PlaylistPageOutcome::RepeatedToken);
                    }
                    if state.next_page_token.as_deref() != Some(tok) {
                        return Err(MonarrError::Policy(
                            "playlist page token does not match expected cursor".into(),
                        ));
                    }
                    if state.seen_tokens.len() >= MAX_PLAYLIST_PAGE_TOKENS {
                        return Err(MonarrError::Policy(
                            "playlist page token limit exceeded".into(),
                        ));
                    }
                    let mut staged_by_occ: HashMap<String, String> =
                        state.staged_entries.iter().cloned().collect();
                    for (occ, vid) in &entries {
                        if let Some(existing_vid) = staged_by_occ.get(occ) {
                            if existing_vid != vid {
                                return Err(MonarrError::Policy(
                                    "playlist occurrence ID already belongs to another video".into(),
                                ));
                            }
                        } else {
                            if state.staged_entries.len() >= MAX_PLAYLIST_PAGE_ENTRIES {
                                return Err(MonarrError::Policy(
                                    "playlist staged entry limit exceeded".into(),
                                ));
                            }
                            staged_by_occ.insert(occ.clone(), vid.clone());
                            state.staged_entries.push((occ.clone(), vid.clone()));
                        }
                    }
                    match next_page_token {
                        Some(next) => {
                            if state.seen_tokens.iter().any(|seen| seen == &next) {
                                return Err(MonarrError::Policy(
                                    "cyclic playlist next page token".into(),
                                ));
                            }
                            apply_entries_tx(&tx, &account, &provider, &source, &entries, false)?;
                            state.seen_tokens.push(tok.to_owned());
                            state.next_page_token = Some(next);
                            save_page_state_tx(&tx, &kv_key, &state)?;
                            PlaylistPageOutcome::Partial
                        }
                        None => {
                            apply_entries_tx(
                                &tx,
                                &account,
                                &provider,
                                &source,
                                &state.staged_entries,
                                true,
                            )?;
                            delete_page_state_tx(&tx, &kv_key)?;
                            PlaylistPageOutcome::Completed
                        }
                    }
                }
            };
            tx.commit().map_err(db_error)?;
            Ok(outcome)
        })
        .await
    }

    /// Read the persisted in-progress paging state for one playlist, if any.
    pub async fn playlist_page_state(
        &self,
        account: Option<&str>,
        provider: &str,
        source: &str,
    ) -> Result<Option<PlaylistPageState>> {
        let (account, provider, source) = scope(account, provider, source)?;
        let kv_key = page_kv_key(&account, &provider, &source)?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(db_error)?;
            load_page_state_tx(&tx, &kv_key)
        })
        .await
    }

    /// Clear any persisted in-progress paging state for one playlist without retiring entries.
    pub async fn clear_playlist_page_state(
        &self,
        account: Option<&str>,
        provider: &str,
        source: &str,
    ) -> Result<()> {
        let (account, provider, source) = scope(account, provider, source)?;
        let kv_key = page_kv_key(&account, &provider, &source)?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            delete_page_state_tx(&tx, &kv_key)?;
            tx.commit().map_err(db_error)
        })
        .await
    }

    /// Active occurrences of one playlist in order as `(occurrence ID, video ID)`.
    pub async fn active_playlist_entries(
        &self,
        account: Option<&str>,
        provider: &str,
        source: &str,
    ) -> Result<Vec<(String, String)>> {
        let (account, provider, source) = scope(account, provider, source)?;
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT occurrence_id, video_id FROM playlist_occurrences
                     WHERE account=?1 AND provider=?2 AND source=?3 AND position IS NOT NULL
                     ORDER BY position",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map(params![account, provider, source], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(db_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YT: &str = "youtube";
    const PL: &str = "PL-stable";

    fn batch(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(occurrence, video)| (occurrence.to_string(), video.to_string()))
            .collect()
    }

    async fn row_count(db: &Database) -> Result<i64> {
        db.with_conn(|conn| {
            conn.query_row("SELECT count(*) FROM playlist_occurrences", [], |row| {
                row.get(0)
            })
            .map_err(db_error)
        })
        .await
    }

    #[test]
    fn playlist_and_request_upgrade_reopens_with_prior_rows_and_no_invented_owners() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("upgrade.db");
        let mut conn = rusqlite::Connection::open(&path).map_err(db_error)?;
        Database::run_migrations_up_to(&mut conn, 51)?;
        conn.execute_batch(
            "INSERT INTO youtube_videos(video_id,title,webpage_url,status,created_at,updated_at)
              VALUES('legacy-video','Video','fixture','downloaded','now','now');
             INSERT INTO media_requests(id,kind,title,requested_by,status,created_at,updated_at)
              VALUES('legacy-request','movie','Film','reader','approved','now','now');",
        )
        .map_err(db_error)?;
        for (version, table) in [
            (52, "playlist_occurrences"),
            (53, "request_reservations"),
            (54, "request_approvals"),
            (55, "request_provision_receipts"),
            (56, "request_provision_jobs"),
        ] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER fail_upgrade BEFORE INSERT ON schema_migrations
                 WHEN NEW.version={version} BEGIN SELECT RAISE(ABORT,'simulated rollback'); END;"
            ))
            .map_err(db_error)?;
            let err = Database::run_migrations_up_to(&mut conn, version).unwrap_err();
            assert!(err.to_string().contains("simulated rollback"));
            assert!(!crate::schema::migration_applied(&conn, version)?);
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            assert!(!exists);
            conn.execute_batch("DROP TRIGGER fail_upgrade")
                .map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, version)?;
            assert!(crate::schema::migration_applied(&conn, version)?);
        }
        drop(conn);
        let mut conn = rusqlite::Connection::open(path).map_err(db_error)?;
        Database::run_migrations_up_to(&mut conn, i64::MAX)?;
        let counts: (i64, i64, i64, i64, i64, i64, i64) = conn.query_row(
            "SELECT (SELECT count(*) FROM youtube_videos WHERE video_id='legacy-video' AND status='downloaded'),
                    (SELECT count(*) FROM media_requests WHERE id='legacy-request' AND status='approved'),
                    (SELECT count(*) FROM playlist_occurrences),
                    (SELECT count(*) FROM request_reservations),
                    (SELECT count(*) FROM request_approvals),
                    (SELECT count(*) FROM request_provision_receipts),
                    (SELECT count(*) FROM request_provision_jobs)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?))
        ).map_err(db_error)?;
        assert_eq!(counts, (1, 1, 0, 0, 0, 0, 0));
        Ok(())
    }

    #[test]
    fn migration_0055_legacy_approval_retains_zero_receipts_and_enforces_constraints() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("receipts_upgrade.db");
        let hash = "0".repeat(64);
        {
            let mut conn = rusqlite::Connection::open(&path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 54)?;
            conn.execute(
                "INSERT INTO request_reservations
                     (request_id, principal_kind, principal, idempotency_key, fingerprint, provision, created_at, updated_at)
                 VALUES ('legacy-req', 'user', 'user-1', NULL, 'fp-1', 'none', 'now', 'now')",
                [],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO request_approvals
                     (request_id, revision, previous_revision, actor_kind, actor_id, account_revision,
                      target_hash, override_exclusion, state, prior_provision, prior_profile, prior_root, updated_at)
                 VALUES ('legacy-req', 'rev-1', NULL, 'moderator', 'mod-1', 'acct-1',
                         ?1, 0, 'dispatched', 'none', NULL, NULL, 'now')",
                [&hash],
            )
            .map_err(db_error)?;
        }
        let mut conn = rusqlite::Connection::open(&path).map_err(db_error)?;
        Database::run_migrations_up_to(&mut conn, i64::MAX)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(db_error)?;
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM request_approvals WHERE request_id='legacy-req' AND revision='rev-1'),
                        (SELECT count(*) FROM request_provision_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_error)?;
        assert_eq!(counts, (1, 0));

        // Succeeds without a matching catalog_items row (no FK to transient catalog).
        conn.execute(
            "INSERT INTO request_provision_receipts
                 (request_id, revision, target_hash, catalog_item_id, catalog_created_at, recorded_at)
             VALUES ('legacy-req', 'rev-1', ?1, 'transient-cat-1', 'now', 'now')",
            [&hash],
        )
        .map_err(db_error)?;

        // Duplicate (request_id, revision) violates PK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_receipts
                     (request_id, revision, target_hash, catalog_item_id, catalog_created_at, recorded_at)
                 VALUES ('legacy-req', 'rev-1', ?1, 'transient-cat-2', 'now', 'now')",
                [&hash],
            )
            .is_err());

        // Missing approval revision violates composite FK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_receipts
                     (request_id, revision, target_hash, catalog_item_id, catalog_created_at, recorded_at)
                 VALUES ('legacy-req', 'rev-missing', ?1, 'transient-cat-2', 'now', 'now')",
                [&hash],
            )
            .is_err());

        // Short hash violates length = 64 CHECK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_receipts
                     (request_id, revision, target_hash, catalog_item_id, catalog_created_at, recorded_at)
                 VALUES ('legacy-req', 'rev-2', 'short', 'transient-cat-2', 'now', 'now')",
                [],
            )
            .is_err());

        // Empty catalog_item_id violates nonempty CHECK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_receipts
                     (request_id, revision, target_hash, catalog_item_id, catalog_created_at, recorded_at)
                 VALUES ('legacy-req', 'rev-2', ?1, '   ', 'now', 'now')",
                [&hash],
            )
            .is_err());

        Ok(())
    }

    #[test]
    fn migration_0056_legacy_approval_retains_zero_jobs_and_enforces_constraints() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("jobs_upgrade.db");
        let hash = "0".repeat(64);
        {
            let mut conn = rusqlite::Connection::open(&path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 55)?;
            conn.execute(
                "INSERT INTO request_reservations
                     (request_id, principal_kind, principal, idempotency_key, fingerprint, provision, created_at, updated_at)
                 VALUES ('legacy-req', 'user', 'user-1', NULL, 'fp-1', 'none', 'now', 'now')",
                [],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO request_approvals
                     (request_id, revision, previous_revision, actor_kind, actor_id, account_revision,
                      target_hash, override_exclusion, state, prior_provision, prior_profile, prior_root, updated_at)
                 VALUES ('legacy-req', 'rev-1', NULL, 'moderator', 'mod-1', 'acct-1',
                         ?1, 0, 'dispatched', 'none', NULL, NULL, 'now')",
                [&hash],
            )
            .map_err(db_error)?;
        }
        let mut conn = rusqlite::Connection::open(&path).map_err(db_error)?;
        Database::run_migrations_up_to(&mut conn, i64::MAX)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(db_error)?;
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM request_approvals WHERE request_id='legacy-req' AND revision='rev-1'),
                        (SELECT count(*) FROM request_provision_jobs)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_error)?;
        assert_eq!(counts, (1, 0));

        // Succeeds without catalog_items or transfer_bindings rows (no FK to temporary catalog/binding).
        conn.execute(
            "INSERT INTO request_provision_jobs
                 (binding_id, request_id, revision, protocol, instance_id, info_hash,
                  catalog_item_id, catalog_created_at, session_id, generation)
             VALUES ('bind-torrent-1', 'legacy-req', 'rev-1', 'torrent', 'qb-1', 'hash-1',
                     'transient-cat-1', 'now', 'sess-1', NULL)",
            [],
        )
        .map_err(db_error)?;

        // Usenet job accepts NULL generation initially and non-null generation after assignment.
        conn.execute(
            "INSERT INTO request_provision_jobs
                 (binding_id, request_id, revision, protocol, instance_id, info_hash,
                  catalog_item_id, catalog_created_at, session_id, generation)
             VALUES ('bind-usenet-1', 'legacy-req', 'rev-1', 'usenet', 'sab-1', 'hash-2',
                     'transient-cat-1', 'now', 'sess-1', NULL)",
            [],
        )
        .map_err(db_error)?;
        conn.execute(
            "INSERT INTO request_provision_jobs
                 (binding_id, request_id, revision, protocol, instance_id, info_hash,
                  catalog_item_id, catalog_created_at, session_id, generation)
             VALUES ('bind-usenet-2', 'legacy-req', 'rev-1', 'usenet', 'sab-1', 'hash-3',
                     'transient-cat-1', 'now', 'sess-1', 'gen-1')",
            [],
        )
        .map_err(db_error)?;

        // Duplicate binding_id violates PK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_jobs
                     (binding_id, request_id, revision, protocol, instance_id, info_hash,
                      catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES ('bind-torrent-1', 'legacy-req', 'rev-1', 'torrent', 'qb-1', 'hash-4',
                         'transient-cat-1', 'now', 'sess-1', NULL)",
                [],
            )
            .is_err());

        // Empty/whitespace binding_id violates nonempty CHECK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_jobs
                     (binding_id, request_id, revision, protocol, instance_id, info_hash,
                      catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES ('   ', 'legacy-req', 'rev-1', 'torrent', 'qb-1', 'hash-4',
                         'transient-cat-1', 'now', 'sess-1', NULL)",
                [],
            )
            .is_err());

        // Invalid protocol violates CHECK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_jobs
                     (binding_id, request_id, revision, protocol, instance_id, info_hash,
                      catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES ('bind-bad-proto', 'legacy-req', 'rev-1', 'http', 'qb-1', 'hash-4',
                         'transient-cat-1', 'now', 'sess-1', NULL)",
                [],
            )
            .is_err());

        // Missing approval revision violates composite FK.
        assert!(conn
            .execute(
                "INSERT INTO request_provision_jobs
                     (binding_id, request_id, revision, protocol, instance_id, info_hash,
                      catalog_item_id, catalog_created_at, session_id, generation)
                 VALUES ('bind-missing-fk', 'legacy-req', 'rev-missing', 'torrent', 'qb-1', 'hash-4',
                         'transient-cat-1', 'now', 'sess-1', NULL)",
                [],
            )
            .is_err());

        // Index on (request_id, revision) exists.
        let has_idx: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type='index' AND tbl_name='request_provision_jobs'
                       AND name='idx_request_provision_jobs_approval'
                 )",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        assert!(has_idx);

        Ok(())
    }

    #[tokio::test]
    async fn playlist_reorder_keeps_repeated_videos_across_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("occurrences.db");
        let first = batch(&[("o1", "v1"), ("o2", "v2"), ("o3", "v1")]);
        let swapped = batch(&[("o3", "v1"), ("o2", "v2"), ("o1", "v1")]);
        let db = Database::open(&path)?;
        db.observe_playlist_entries(Some("acct"), YT, PL, &first, true)
            .await?;
        assert_eq!(
            db.active_playlist_entries(Some("acct"), YT, PL).await?,
            first
        );
        db.observe_playlist_entries(Some("acct"), YT, PL, &swapped, true)
            .await?;
        drop(db);

        let db = Database::open(&path)?;
        assert_eq!(
            db.active_playlist_entries(Some("acct"), YT, PL).await?,
            swapped
        );
        // A repeated prefix page after restart keeps the authoritative order.
        db.observe_playlist_entries(Some("acct"), YT, PL, &first[..2], false)
            .await?;
        assert_eq!(
            db.active_playlist_entries(Some("acct"), YT, PL).await?,
            swapped
        );
        assert_eq!(row_count(&db).await?, 3);
        Ok(())
    }

    #[tokio::test]
    async fn partial_batches_append_atomically_and_never_deactivate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("partial_batches.db");
        let db = Database::open(&path)?;
        let base = batch(&[("o1", "v1"), ("o2", "v2"), ("o3", "v1")]);
        db.observe_playlist_entries(None, YT, PL, &base, true)
            .await?;

        // A 64-ID page that ends in a conflict leaves no trace on disk across reopen.
        let mut page = vec![("o3".to_string(), "v1".to_string())];
        page.extend((0..62).map(|i| (format!("n{i}"), format!("v{}", i % 3))));
        page.push(("o2".into(), "conflict".into()));
        assert_eq!(page.len(), 64);
        assert!(db
            .observe_playlist_entries(None, YT, PL, &page, false)
            .await
            .is_err());
        drop(db);

        let db = Database::open(&path)?;
        assert_eq!(db.active_playlist_entries(None, YT, PL).await?, base);
        assert_eq!(row_count(&db).await?, 3);

        // Resume the corrected page twice as with a repeated page token. Known
        // entries listed out of order keep their positions.
        page[63].1 = "v2".into();
        for _ in 0..2 {
            db.observe_playlist_entries(None, YT, PL, &page, false)
                .await?;
        }
        let mut expected = base.clone();
        expected.extend(page[1..63].iter().cloned());
        assert_eq!(db.active_playlist_entries(None, YT, PL).await?, expected);
        assert_eq!(row_count(&db).await?, 65);

        // An empty partial page changes nothing. A complete snapshot reorders
        // duplicate occurrences of the same video and deactivates absent entries
        // without deleting them.
        db.observe_playlist_entries(None, YT, PL, &[], false)
            .await?;
        assert_eq!(db.active_playlist_entries(None, YT, PL).await?, expected);
        let snapshot = batch(&[("o3", "v1"), ("n5", "v2"), ("o1", "v1")]);
        db.observe_playlist_entries(None, YT, PL, &snapshot, true)
            .await?;
        drop(db);

        let db = Database::open(&path)?;
        assert_eq!(db.active_playlist_entries(None, YT, PL).await?, snapshot);
        assert_eq!(row_count(&db).await?, 65);

        // Replaying a partial page keeps the snapshot order with zero retirements.
        db.observe_playlist_entries(None, YT, PL, &batch(&[("o1", "v1"), ("o3", "v1")]), false)
            .await?;
        assert_eq!(db.active_playlist_entries(None, YT, PL).await?, snapshot);

        // Inactive occurrences keep their stable video binding. A later partial
        // page restores one after the current order without retiring anything.
        assert!(db
            .observe_playlist_entries(None, YT, PL, &batch(&[("o2", "v9")]), false)
            .await
            .is_err());
        db.observe_playlist_entries(None, YT, PL, &batch(&[("o1", "v1"), ("o2", "v2")]), false)
            .await?;
        assert_eq!(
            db.active_playlist_entries(None, YT, PL).await?,
            batch(&[("o3", "v1"), ("n5", "v2"), ("o1", "v1"), ("o2", "v2")])
        );
        assert_eq!(row_count(&db).await?, 65);
        Ok(())
    }

    const SCOPES: [(Option<&str>, &str, &str); 5] = [
        (None, YT, PL),
        (Some("a"), YT, PL),
        (Some("b"), YT, PL),
        (Some("a"), "other", PL),
        (Some("a"), YT, "PL-other"),
    ];

    fn scoped_entry(i: usize) -> Vec<(String, String)> {
        vec![("o1".to_string(), format!("v{i}"))]
    }

    /// Scope `b` was emptied by a complete snapshot. Every other scope keeps
    /// its own binding for the shared occurrence ID.
    async fn assert_scopes(db: &Database) -> Result<()> {
        for (i, &(account, provider, source)) in SCOPES.iter().enumerate() {
            let expected = if account == Some("b") {
                Vec::new()
            } else {
                scoped_entry(i)
            };
            assert_eq!(
                db.active_playlist_entries(account, provider, source)
                    .await?,
                expected
            );
        }
        assert_eq!(row_count(db).await?, 5);
        Ok(())
    }

    #[tokio::test]
    async fn occurrence_keys_are_scoped_and_invalid_batches_fail_closed() -> Result<()> {
        let db = Database::open_in_memory()?;
        for (i, &(account, provider, source)) in SCOPES.iter().enumerate() {
            db.observe_playlist_entries(account, provider, source, &scoped_entry(i), true)
                .await?;
        }
        db.observe_playlist_entries(Some("b"), YT, PL, &[], true)
            .await?;
        assert_scopes(&db).await?;

        for (account, provider, source, entries) in [
            (Some("a"), YT, PL, batch(&[("o2", "v1"), ("o2", "v1")])),
            (Some("a"), YT, PL, batch(&[("o2", "v1"), ("o1", "v0")])),
            (Some(""), YT, PL, batch(&[("o2", "v1")])),
            (Some("a"), " ", PL, batch(&[("o2", "v1")])),
            (Some("a"), YT, "", batch(&[("o2", "v1")])),
            (Some("a"), YT, PL, batch(&[("", "v1")])),
            (Some("a"), YT, PL, batch(&[("o2", "")])),
        ] {
            for complete in [false, true] {
                assert!(db
                    .observe_playlist_entries(account, provider, source, &entries, complete)
                    .await
                    .is_err());
            }
        }
        assert_scopes(&db).await
    }

    async fn page_kv_count(db: &Database) -> Result<i64> {
        let pattern = format!("{PAGE_KV_PREFIX}%");
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM kv_settings WHERE key LIKE ?1",
                params![pattern],
                |row| row.get(0),
            )
            .map_err(db_error)
        })
        .await
    }

    #[tokio::test]
    async fn paged_observations_persist_resume_ignore_repeated_tokens_and_reconcile_across_accounts(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paged_occurrences.db");
        let db = Database::open(&path)?;

        let init_a = batch(&[("init-a1", "v_shared"), ("init-a2", "v_old")]);
        let init_b = batch(&[("init-b1", "v_shared"), ("init-b2", "v_b_only")]);
        db.observe_playlist_entries(Some("acct-a"), YT, PL, &init_a, true)
            .await?;
        db.observe_playlist_entries(Some("acct-b"), YT, PL, &init_b, true)
            .await?;

        // Page 1: 64 IDs with duplicate video IDs across distinct occurrences.
        let page1: Vec<(String, String)> = (0..64)
            .map(|i| (format!("p1-{i:02}"), format!("v{}", i % 4)))
            .collect();
        assert_eq!(
            db.observe_playlist_page(Some("acct-a"), YT, PL, None, Some("tok-1"), &page1)
                .await?,
            PlaylistPageOutcome::Partial
        );

        // Failed Page 2 (conflict on p1-00 and wrong token) leaves Page 1 and KV intact.
        assert!(db
            .observe_playlist_page(
                Some("acct-a"),
                YT,
                PL,
                Some("tok-1"),
                Some("tok-2"),
                &batch(&[("p1-00", "conflict")]),
            )
            .await
            .is_err());
        assert!(db
            .observe_playlist_page(
                Some("acct-a"),
                YT,
                PL,
                Some("tok-wrong"),
                Some("tok-2"),
                &batch(&[("p2-00", "v_shared")]),
            )
            .await
            .is_err());
        drop(db);

        // Reopen after interrupt: Page 1 and cursor survive, acct-b is untouched.
        let db = Database::open(&path)?;
        let state = db
            .playlist_page_state(Some("acct-a"), YT, PL)
            .await?
            .expect("persisted page state");
        assert_eq!(state.next_page_token.as_deref(), Some("tok-1"));
        assert_eq!(state.staged_entries, page1);
        assert_eq!(db.playlist_page_state(Some("acct-b"), YT, PL).await?, None);

        let mut expected_before_final = init_a.clone();
        expected_before_final.extend(page1.iter().cloned());
        assert_eq!(
            db.active_playlist_entries(Some("acct-a"), YT, PL).await?,
            expected_before_final
        );
        assert_eq!(
            db.active_playlist_entries(Some("acct-b"), YT, PL).await?,
            init_b
        );

        // Advance to Page 2 with duplicate video IDs.
        let page2 = batch(&[
            ("p2-00", "v_shared"),
            ("p2-01", "v_dup"),
            ("p2-02", "v_dup"),
        ]);
        assert_eq!(
            db.observe_playlist_page(
                Some("acct-a"),
                YT,
                PL,
                Some("tok-1"),
                Some("tok-2"),
                &page2,
            )
            .await?,
            PlaylistPageOutcome::Partial
        );

        // Repeated page token (even with next_page_token = None) must never retire entries.
        assert_eq!(
            db.observe_playlist_page(Some("acct-a"), YT, PL, Some("tok-1"), None, &page2)
                .await?,
            PlaylistPageOutcome::RepeatedToken
        );
        expected_before_final.extend(page2.iter().cloned());
        assert_eq!(
            db.active_playlist_entries(Some("acct-a"), YT, PL).await?,
            expected_before_final
        );

        // Final Page 3 completes crawl: init-a1/init-a2 are retired, 64+3+1 entries active, KV cleared.
        let page3 = batch(&[("p3-00", "v_shared")]);
        assert_eq!(
            db.observe_playlist_page(Some("acct-a"), YT, PL, Some("tok-2"), None, &page3)
                .await?,
            PlaylistPageOutcome::Completed
        );
        assert_eq!(db.playlist_page_state(Some("acct-a"), YT, PL).await?, None);

        let mut crawl1_expected = page1.clone();
        crawl1_expected.extend(page2.iter().cloned());
        crawl1_expected.extend(page3.iter().cloned());
        assert_eq!(
            db.active_playlist_entries(Some("acct-a"), YT, PL).await?,
            crawl1_expected
        );

        // Second crawl on acct-a reorders duplicate video IDs and deletes absent entries,
        // while acct-b runs its own independent crawl with deletions and reordered duplicates.
        let a_reordered_p1 = batch(&[("p2-02", "v_dup"), ("p1-00", "v0")]);
        let a_reordered_p2 = batch(&[("p2-01", "v_dup"), ("p3-00", "v_shared")]);
        assert_eq!(
            db.observe_playlist_page(
                Some("acct-a"),
                YT,
                PL,
                None,
                Some("a2-tok"),
                &a_reordered_p1,
            )
            .await?,
            PlaylistPageOutcome::Partial
        );
        assert_eq!(
            db.observe_playlist_page(
                Some("acct-b"),
                YT,
                PL,
                None,
                Some("b-tok"),
                &batch(&[("b-dup2", "v_dup"), ("init-b1", "v_shared")]),
            )
            .await?,
            PlaylistPageOutcome::Partial
        );
        assert_eq!(
            db.observe_playlist_page(
                Some("acct-a"),
                YT,
                PL,
                Some("a2-tok"),
                None,
                &a_reordered_p2,
            )
            .await?,
            PlaylistPageOutcome::Completed
        );
        assert_eq!(
            db.observe_playlist_page(
                Some("acct-b"),
                YT,
                PL,
                Some("b-tok"),
                None,
                &batch(&[("b-dup1", "v_dup")]),
            )
            .await?,
            PlaylistPageOutcome::Completed
        );
        drop(db);

        // Exact final readback after reopen with zero leaked KV paging keys and retained inactive rows.
        let db = Database::open(&path)?;
        assert_eq!(
            db.active_playlist_entries(Some("acct-a"), YT, PL).await?,
            batch(&[
                ("p2-02", "v_dup"),
                ("p1-00", "v0"),
                ("p2-01", "v_dup"),
                ("p3-00", "v_shared"),
            ])
        );
        assert_eq!(
            db.active_playlist_entries(Some("acct-b"), YT, PL).await?,
            batch(&[
                ("b-dup2", "v_dup"),
                ("init-b1", "v_shared"),
                ("b-dup1", "v_dup"),
            ])
        );
        assert_eq!(db.playlist_page_state(Some("acct-a"), YT, PL).await?, None);
        assert_eq!(db.playlist_page_state(Some("acct-b"), YT, PL).await?, None);
        assert_eq!(page_kv_count(&db).await?, 0);
        // 2 init-a + 64 p1 + 3 p2 + 1 p3 + 2 init-b + 2 b-dup = 74 total rows retained.
        assert_eq!(row_count(&db).await?, 74);
        Ok(())
    }

    #[tokio::test]
    async fn paged_observations_enforce_bounds_and_fail_closed() -> Result<()> {
        let db = Database::open_in_memory()?;
        let oversized: Vec<(String, String)> = (0..=MAX_PLAYLIST_PAGE_ENTRIES)
            .map(|i| (format!("o-{i}"), "v1".to_string()))
            .collect();
        assert!(db
            .observe_playlist_page(None, YT, PL, None, Some("tok-1"), &oversized)
            .await
            .is_err());
        assert_eq!(db.playlist_page_state(None, YT, PL).await?, None);
        assert_eq!(page_kv_count(&db).await?, 0);
        assert_eq!(row_count(&db).await?, 0);
        Ok(())
    }
}
