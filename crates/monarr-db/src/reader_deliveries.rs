//! Durable per-destination reader refresh receipts attached to completed
//! `import_effects` publications for book, audiobook, comic, and manga media.

use crate::Database;
use monarr_core::{MediaKind, MonarrError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

/// Action returned by [`Database::claim_reader_delivery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderDeliveryAction {
    /// First claimant for `(media_file_id, target)`; caller may perform the
    /// reader refresh once and then confirm on verified success.
    SendOnce,
    /// A prior claim exists with an unknown outcome; caller must only read
    /// back state from the destination until a matching readback confirms it.
    ReadBack,
    /// Delivery for `(media_file_id, target, revision)` is already confirmed.
    Confirmed,
}

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn stale() -> MonarrError {
    MonarrError::Policy("reader delivery owner, state, kind, or revision invalid".into())
}

/// Verify that `media_file_id` is an active, non-restricted reader publication
/// at `revision`.
///
/// Accepts `import_effects.state = 'done'` as well as the narrow terminal
/// acknowledgment `(state = 'suppressed' AND reason = 'email_disabled')`:
/// `send_import_email` marks normal email-disabled publications that way after
/// `record_import_event` has already committed the file, ownership, and revision
/// records, so reader delivery must still proceed when email is off. All other
/// states (`pending`, `reserved`, `held`, `preview`) and any other `suppressed`
/// reason (including `NULL`) remain rejected.
fn verify_active_reader_publication(
    conn: &Connection,
    media_file_id: &str,
    revision: &[u8; 32],
) -> Result<()> {
    let kind_raw: Option<String> = conn
        .query_row(
            "SELECT c.kind
             FROM import_effects e
             JOIN media_files f
               ON f.id = e.media_file_id
              AND f.catalog_item_id = e.catalog_item_id
              AND f.imported_at = e.imported_at
             JOIN catalog_items c
               ON c.id = e.catalog_item_id
              AND c.kind = e.kind
             JOIN media_file_revisions r
               ON r.media_file_id = e.media_file_id
              AND r.sha256 = e.revision
             WHERE e.media_file_id = ?1
               AND (
                    e.state = 'done'
                    OR (e.state = 'suppressed' AND e.reason = 'email_disabled')
               )
               AND e.revision = ?2
               AND r.sha256 = ?2
               AND f.superseded = 0
               AND NOT monarr_restricted_kind(c.kind)
               AND lower(c.status) != 'retired'",
            params![media_file_id, revision.as_slice()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(kind_raw) = kind_raw else {
        return Err(stale());
    };
    let Some(kind) = MediaKind::parse(&kind_raw) else {
        return Err(stale());
    };
    if kind.is_restricted()
        || !matches!(
            kind,
            MediaKind::Book | MediaKind::Audiobook | MediaKind::Comic | MediaKind::Manga
        )
    {
        return Err(stale());
    }
    Ok(())
}

fn load_delivery_state(
    conn: &Connection,
    media_file_id: &str,
    target: &[u8; 32],
) -> Result<Option<(Vec<u8>, String)>> {
    conn.query_row(
        "SELECT revision, state
         FROM reader_deliveries
         WHERE media_file_id = ?1 AND target = ?2",
        params![media_file_id, target.as_slice()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(db_error)
}

fn decode_delivery_action(
    existing_rev: &[u8],
    state: &str,
    revision: &[u8; 32],
) -> Result<ReaderDeliveryAction> {
    if existing_rev != revision.as_slice() {
        return Err(stale());
    }
    match state {
        "claimed" => Ok(ReaderDeliveryAction::ReadBack),
        "confirmed" => Ok(ReaderDeliveryAction::Confirmed),
        _ => Err(MonarrError::Database(
            "invalid reader delivery receipt state".into(),
        )),
    }
}

impl Database {
    /// Read-only status check for an active reader delivery receipt without
    /// creating or mutating any receipt row.
    pub async fn reader_delivery_status(
        &self,
        media_file_id: &str,
        target: [u8; 32],
        revision: [u8; 32],
    ) -> Result<Option<ReaderDeliveryAction>> {
        let media_file_id = media_file_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(db_error)?;
            verify_active_reader_publication(&tx, &media_file_id, &revision)?;
            let Some((existing_rev, state)) = load_delivery_state(&tx, &media_file_id, &target)?
            else {
                return Ok(None);
            };
            decode_delivery_action(&existing_rev, &state, &revision).map(Some)
        })
        .await
    }

    /// Claim an idempotent reader refresh receipt for an active, completed
    /// `Book`, `Audiobook`, `Comic`, or `Manga` `import_effects` publication.
    pub async fn claim_reader_delivery(
        &self,
        media_file_id: &str,
        target: [u8; 32],
        revision: [u8; 32],
    ) -> Result<ReaderDeliveryAction> {
        let media_file_id = media_file_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            verify_active_reader_publication(&tx, &media_file_id, &revision)?;
            if let Some((existing_rev, state)) = load_delivery_state(&tx, &media_file_id, &target)?
            {
                return decode_delivery_action(&existing_rev, &state, &revision);
            }
            tx.execute(
                "INSERT INTO reader_deliveries (media_file_id, target, revision, state)
                 VALUES (?1, ?2, ?3, 'claimed')",
                params![media_file_id, target.as_slice(), revision.as_slice()],
            )
            .map_err(db_error)?;
            tx.commit().map_err(db_error)?;
            Ok(ReaderDeliveryAction::SendOnce)
        })
        .await
    }

    /// Confirm an existing reader refresh receipt after matching readback
    /// against the destination, re-checking active file/import ownership.
    pub async fn confirm_reader_delivery(
        &self,
        media_file_id: &str,
        target: [u8; 32],
        revision: [u8; 32],
    ) -> Result<()> {
        let media_file_id = media_file_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            verify_active_reader_publication(&tx, &media_file_id, &revision)?;
            let Some((existing_rev, state)) = load_delivery_state(&tx, &media_file_id, &target)?
            else {
                return Err(stale());
            };
            if existing_rev.as_slice() != revision.as_slice() {
                return Err(stale());
            }
            match state.as_str() {
                "claimed" => {
                    let changed = tx
                        .execute(
                            "UPDATE reader_deliveries
                             SET state = 'confirmed',
                                 confirmed_at = unixepoch(),
                                 updated_at = unixepoch()
                             WHERE media_file_id = ?1
                               AND target = ?2
                               AND revision = ?3
                               AND state = 'claimed'",
                            params![media_file_id, target.as_slice(), revision.as_slice()],
                        )
                        .map_err(db_error)?;
                    if changed != 1 {
                        return Err(stale());
                    }
                    tx.commit().map_err(db_error)?;
                    Ok(())
                }
                "confirmed" => Ok(()),
                _ => Err(MonarrError::Database(
                    "invalid reader delivery receipt state".into(),
                )),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaFileEntry;
    use monarr_core::{CatalogItem, MonarrEvent};
    use std::path::Path;
    use tempfile::tempdir;

    struct CommittedFixture {
        file: MediaFileEntry,
        revision: [u8; 32],
    }

    async fn publish_committed_fixture_with_effect(
        db: &Database,
        root: &Path,
        kind: MediaKind,
        item_id: &str,
        file_id: &str,
        dest_name: &str,
        bytes: &[u8],
        effect_state: &'static str,
        effect_reason: Option<&'static str>,
    ) -> Result<CommittedFixture> {
        let item_root = root.join(item_id);
        std::fs::create_dir_all(&item_root)?;
        let dest_path = item_root.join(dest_name);
        std::fs::write(&dest_path, bytes)?;
        let meta = std::fs::metadata(&dest_path)?;

        let mut file = MediaFileEntry::discovered(item_id, dest_path, &meta);
        file.id = file_id.to_owned();
        file.quality_label = "EPUB".into();
        file.score = 100;

        let item = CatalogItem {
            id: item_id.to_owned(),
            kind,
            title: format!("Fixture {item_id}"),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_root,
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: file.imported_at,
            updated_at: file.imported_at,
        };

        db.upsert_catalog_item(&item).await?;
        let persisted_id = db.insert_media_file(&file).await?;
        assert_eq!(persisted_id, file.id);

        let fid = file.id.clone();
        db.with_conn(move |conn| Database::reserve_import_effect(conn, &fid))
            .await?;

        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: root.join("downloads").join(dest_name),
            dest_path: file.path.clone(),
            hardlinked: false,
            media_file_id: Some(file.id.clone()),
            is_upgrade: false,
            quality_label: Some(file.quality_label.clone()),
            release_group: None,
            custom_format_score: Some(file.score),
            season: None,
            episode: None,
            at: file.imported_at,
        };
        db.record_import_event(&event).await?;
        assert!(
            db.finish_import_effect(&file.id, effect_state, effect_reason)
                .await?
        );

        let fid = file.id.clone();
        let rev_vec: Vec<u8> = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT sha256 FROM media_file_revisions WHERE media_file_id = ?1",
                    [fid],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await?;
        let revision: [u8; 32] = rev_vec
            .try_into()
            .map_err(|_| MonarrError::Database("expected 32-byte sha256".into()))?;

        Ok(CommittedFixture { file, revision })
    }

    async fn publish_committed_fixture(
        db: &Database,
        root: &Path,
        kind: MediaKind,
        item_id: &str,
        file_id: &str,
        dest_name: &str,
        bytes: &[u8],
    ) -> Result<CommittedFixture> {
        publish_committed_fixture_with_effect(
            db, root, kind, item_id, file_id, dest_name, bytes, "done", None,
        )
        .await
    }

    #[tokio::test]
    async fn reader_delivery_migration_0057_upgrade_and_reopen() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");

        {
            let mut conn = Connection::open(&db_path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 56)?;
            assert!(crate::schema::migration_applied(&conn, 56)?);
            assert!(!crate::schema::migration_applied(&conn, 57)?);
        }

        let db = Database::open(&db_path)?;
        db.with_conn(|conn| {
            assert!(crate::schema::migration_applied(conn, 57)?);
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='reader_deliveries')",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            assert!(exists);
            Ok(())
        })
        .await?;

        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Book,
            "book-upgrade",
            "mf-book-upgrade",
            "book.epub",
            b"upgraded-book-bytes",
        )
        .await?;
        let target = [0x11u8; 32];
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        drop(db);

        let db = Database::open(&db_path)?;
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::ReadBack
        );
        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_lost_reply_requires_readback_until_confirmed() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path)?;
        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Audiobook,
            "ab-1",
            "mf-ab-1",
            "book.m4b",
            b"audiobook-payload",
        )
        .await?;
        let target = [0x22u8; 32];

        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );

        // Simulate lost reply and multiple restarts without confirmation:
        // subsequent claimants must only ReadBack forever.
        for _ in 0..3 {
            assert_eq!(
                db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                    .await?,
                ReaderDeliveryAction::ReadBack
            );
        }
        drop(db);
        let db = Database::open(&db_path)?;
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::ReadBack
        );

        // Confirm only after matching readback.
        db.confirm_reader_delivery(&fix.file.id, target, fix.revision)
            .await?;
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::Confirmed
        );

        // Confirmed state persists across reopen and never reverts to SendOnce.
        drop(db);
        let db = Database::open(&db_path)?;
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::Confirmed
        );
        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_rejects_stale_revision_nonexistent_and_ineligible_publications(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let target = [0x33u8; 32];

        // Nonexistent media file cannot claim or confirm.
        assert!(matches!(
            db.claim_reader_delivery("missing-file", target, [0xAAu8; 32])
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.confirm_reader_delivery("missing-file", target, [0xAAu8; 32])
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Non-reader kind (Movie) is rejected.
        let movie = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Movie,
            "movie-1",
            "mf-movie-1",
            "movie.mkv",
            b"movie-bytes",
        )
        .await?;
        assert!(matches!(
            db.claim_reader_delivery(&movie.file.id, target, movie.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // All four reader kinds (Book, Audiobook, Comic, Manga) are accepted.
        for (idx, kind) in [
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
        ]
        .into_iter()
        .enumerate()
        {
            let f = publish_committed_fixture(
                &db,
                dir.path(),
                kind,
                &format!("item-{idx}"),
                &format!("mf-{idx}"),
                &format!("file-{idx}.bin"),
                format!("payload-{idx}").as_bytes(),
            )
            .await?;
            assert_eq!(
                db.claim_reader_delivery(&f.file.id, target, f.revision)
                    .await?,
                ReaderDeliveryAction::SendOnce
            );
        }

        // Nonexistent receipt cannot confirm even for a valid committed file.
        let book = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-1",
            "mf-comic-1",
            "issue1.cbz",
            b"comic-bytes",
        )
        .await?;
        assert!(matches!(
            db.confirm_reader_delivery(&book.file.id, target, book.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Stale revision is rejected on claim and confirm.
        let wrong_rev = [0x99u8; 32];
        assert!(matches!(
            db.claim_reader_delivery(&book.file.id, target, wrong_rev)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(
            db.claim_reader_delivery(&book.file.id, target, book.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        assert!(matches!(
            db.confirm_reader_delivery(&book.file.id, target, wrong_rev)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Superseded / held / retired publication cannot claim or confirm.
        let fid = book.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute("UPDATE media_files SET superseded = 1 WHERE id = ?1", [fid])
                .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.claim_reader_delivery(&book.file.id, target, book.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.confirm_reader_delivery(&book.file.id, target, book.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Reserved (incomplete) import_effects cannot claim.
        let reserved = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Manga,
            "manga-res",
            "mf-manga-res",
            "ch1.cbz",
            b"manga-reserved",
        )
        .await?;
        let fid = reserved.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET state = 'reserved' WHERE media_file_id = ?1",
                [fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.claim_reader_delivery(&reserved.file.id, target, reserved.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_concurrent_duplicate_claims_send_once_only_once() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Manga,
            "manga-conc",
            "mf-manga-conc",
            "vol1.cbz",
            b"concurrent-manga-bytes",
        )
        .await?;
        let target = [0x44u8; 32];

        let (r1, r2, r3) = tokio::join!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision),
            db.claim_reader_delivery(&fix.file.id, target, fix.revision),
            db.claim_reader_delivery(&fix.file.id, target, fix.revision),
        );
        let actions = [r1?, r2?, r3?];
        let send_once_count = actions
            .iter()
            .filter(|a| **a == ReaderDeliveryAction::SendOnce)
            .count();
        let read_back_count = actions
            .iter()
            .filter(|a| **a == ReaderDeliveryAction::ReadBack)
            .count();
        assert_eq!(send_once_count, 1);
        assert_eq!(read_back_count, 2);
        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_two_destinations_are_independent() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Book,
            "book-two-dest",
            "mf-book-two-dest",
            "novel.epub",
            b"two-destinations-bytes",
        )
        .await?;
        let target_a = [0x55u8; 32];
        let target_b = [0x66u8; 32];

        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target_a, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target_b, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );

        db.confirm_reader_delivery(&fix.file.id, target_a, fix.revision)
            .await?;
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target_a, fix.revision)
                .await?,
            ReaderDeliveryAction::Confirmed
        );
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target_b, fix.revision)
                .await?,
            ReaderDeliveryAction::ReadBack
        );

        db.confirm_reader_delivery(&fix.file.id, target_b, fix.revision)
            .await?;
        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target_b, fix.revision)
                .await?,
            ReaderDeliveryAction::Confirmed
        );
        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_status_missing_is_read_only_until_first_claim() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Book,
            "book-status-ro",
            "mf-book-status-ro",
            "novel.epub",
            b"status-readonly-bytes",
        )
        .await?;
        let target = [0x77u8; 32];

        for _ in 0..3 {
            assert_eq!(
                db.reader_delivery_status(&fix.file.id, target, fix.revision)
                    .await?,
                None
            );
        }

        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        assert_eq!(
            db.reader_delivery_status(&fix.file.id, target, fix.revision)
                .await?,
            Some(ReaderDeliveryAction::ReadBack)
        );

        db.confirm_reader_delivery(&fix.file.id, target, fix.revision)
            .await?;
        assert_eq!(
            db.reader_delivery_status(&fix.file.id, target, fix.revision)
                .await?,
            Some(ReaderDeliveryAction::Confirmed)
        );
        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_status_lost_reply_read_before_retry_across_reopen() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let db = Database::open(&db_path)?;
        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-reopen-status",
            "mf-comic-reopen-status",
            "issue1.cbz",
            b"comic-reopen-bytes",
        )
        .await?;
        let target = [0x88u8; 32];

        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        drop(db);

        let db = Database::open(&db_path)?;
        assert_eq!(
            db.reader_delivery_status(&fix.file.id, target, fix.revision)
                .await?,
            Some(ReaderDeliveryAction::ReadBack)
        );

        db.confirm_reader_delivery(&fix.file.id, target, fix.revision)
            .await?;
        drop(db);

        let db = Database::open(&db_path)?;
        assert_eq!(
            db.reader_delivery_status(&fix.file.id, target, fix.revision)
                .await?,
            Some(ReaderDeliveryAction::Confirmed)
        );
        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_status_rejects_changed_revision_and_stale_publications() -> Result<()>
    {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let target = [0x99u8; 32];

        assert!(matches!(
            db.reader_delivery_status("missing-file", target, [0xAAu8; 32])
                .await,
            Err(MonarrError::Policy(_))
        ));

        let movie = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Movie,
            "movie-status",
            "mf-movie-status",
            "movie.mkv",
            b"movie-status-bytes",
        )
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&movie.file.id, target, movie.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        let fix = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Manga,
            "manga-status",
            "mf-manga-status",
            "ch1.cbz",
            b"manga-status-bytes",
        )
        .await?;
        let wrong_rev = [0xABu8; 32];
        assert!(matches!(
            db.reader_delivery_status(&fix.file.id, target, wrong_rev)
                .await,
            Err(MonarrError::Policy(_))
        ));

        assert_eq!(
            db.claim_reader_delivery(&fix.file.id, target, fix.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        assert!(matches!(
            db.reader_delivery_status(&fix.file.id, target, wrong_rev)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Receipt with a different stored revision than the active publication is rejected.
        let fid = fix.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE reader_deliveries SET revision = ?1 WHERE media_file_id = ?2 AND target = ?3",
                params![wrong_rev.as_slice(), fid, target.as_slice()],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&fix.file.id, target, fix.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Superseded publication is rejected.
        let fid = fix.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute("UPDATE media_files SET superseded = 1 WHERE id = ?1", [fid])
                .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&fix.file.id, target, fix.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Incomplete import_effects publication is rejected.
        let reserved = publish_committed_fixture(
            &db,
            dir.path(),
            MediaKind::Book,
            "book-status-res",
            "mf-book-status-res",
            "res.epub",
            b"reserved-status-bytes",
        )
        .await?;
        let fid = reserved.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET state = 'reserved' WHERE media_file_id = ?1",
                [fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&reserved.file.id, target, reserved.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn reader_delivery_allows_email_disabled_suppressed_and_rejects_other_states_and_changes(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let target = [0xBCu8; 32];

        // Normal email-disabled comic publication works end-to-end through receipt confirmation.
        let disabled = publish_committed_fixture_with_effect(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-email-off",
            "mf-comic-email-off",
            "issue1.cbz",
            b"comic-email-disabled-bytes",
            "suppressed",
            Some("email_disabled"),
        )
        .await?;
        assert_eq!(
            db.reader_delivery_status(&disabled.file.id, target, disabled.revision)
                .await?,
            None
        );
        assert_eq!(
            db.claim_reader_delivery(&disabled.file.id, target, disabled.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        assert_eq!(
            db.reader_delivery_status(&disabled.file.id, target, disabled.revision)
                .await?,
            Some(ReaderDeliveryAction::ReadBack)
        );
        db.confirm_reader_delivery(&disabled.file.id, target, disabled.revision)
            .await?;
        assert_eq!(
            db.claim_reader_delivery(&disabled.file.id, target, disabled.revision)
                .await?,
            ReaderDeliveryAction::Confirmed
        );
        assert_eq!(
            db.reader_delivery_status(&disabled.file.id, target, disabled.revision)
                .await?,
            Some(ReaderDeliveryAction::Confirmed)
        );

        // Other suppressed reasons, NULL reason, held, preview, and pending are rejected.
        for (idx, (state, reason)) in [
            ("suppressed", Some("policy_blocked")),
            ("suppressed", None),
            ("held", Some("smtp_unconfirmed")),
            ("preview", None),
        ]
        .into_iter()
        .enumerate()
        {
            let f = publish_committed_fixture_with_effect(
                &db,
                dir.path(),
                MediaKind::Comic,
                &format!("comic-rej-{idx}"),
                &format!("mf-comic-rej-{idx}"),
                &format!("rej-{idx}.cbz"),
                format!("rejected-payload-{idx}").as_bytes(),
                state,
                reason,
            )
            .await?;
            assert!(matches!(
                db.reader_delivery_status(&f.file.id, target, f.revision)
                    .await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                db.claim_reader_delivery(&f.file.id, target, f.revision)
                    .await,
                Err(MonarrError::Policy(_))
            ));
        }

        let pending = publish_committed_fixture_with_effect(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-pending",
            "mf-comic-pending",
            "pending.cbz",
            b"pending-bytes",
            "suppressed",
            Some("email_disabled"),
        )
        .await?;
        let fid = pending.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE import_effects SET state = 'pending', reason = NULL WHERE media_file_id = ?1",
                [fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&pending.file.id, target, pending.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.claim_reader_delivery(&pending.file.id, target, pending.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Revision change invalidates an email-disabled publication.
        let rev_changed = publish_committed_fixture_with_effect(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-rev-chg",
            "mf-comic-rev-chg",
            "rev.cbz",
            b"rev-chg-bytes",
            "suppressed",
            Some("email_disabled"),
        )
        .await?;
        assert_eq!(
            db.claim_reader_delivery(&rev_changed.file.id, target, rev_changed.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        let new_rev = [0xCDu8; 32];
        let fid = rev_changed.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_revisions SET sha256 = ?1 WHERE media_file_id = ?2",
                params![new_rev.as_slice(), fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&rev_changed.file.id, target, rev_changed.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.confirm_reader_delivery(&rev_changed.file.id, target, rev_changed.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Ownership change (catalog_item_id mismatch) invalidates an email-disabled publication.
        let owner_changed = publish_committed_fixture_with_effect(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-owner-chg",
            "mf-comic-owner-chg",
            "owner.cbz",
            b"owner-chg-bytes",
            "suppressed",
            Some("email_disabled"),
        )
        .await?;
        let other_item = CatalogItem {
            id: "comic-owner-other".into(),
            kind: MediaKind::Comic,
            title: "Other Comic".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("comic-owner-other"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: owner_changed.file.imported_at,
            updated_at: owner_changed.file.imported_at,
        };
        db.upsert_catalog_item(&other_item).await?;
        assert_eq!(
            db.claim_reader_delivery(&owner_changed.file.id, target, owner_changed.revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        let fid = owner_changed.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET catalog_item_id = 'comic-owner-other' WHERE id = ?1",
                [fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reader_delivery_status(&owner_changed.file.id, target, owner_changed.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.confirm_reader_delivery(&owner_changed.file.id, target, owner_changed.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Hold (superseded file) invalidates an email-disabled publication.
        let held = publish_committed_fixture_with_effect(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-held-after",
            "mf-comic-held-after",
            "held.cbz",
            b"held-after-bytes",
            "suppressed",
            Some("email_disabled"),
        )
        .await?;
        let fid = held.file.id.clone();
        db.with_conn(move |conn| {
            conn.execute("UPDATE media_files SET superseded = 1 WHERE id = ?1", [fid])
                .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.claim_reader_delivery(&held.file.id, target, held.revision)
                .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }
}
