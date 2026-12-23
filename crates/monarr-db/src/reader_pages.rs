//! Durable per-page validation proofs bound to `media_file_revisions` for
//! active public `Comic` and `Manga` publications.

use crate::Database;
use chrono::Utc;
use monarr_core::{MediaKind, MonarrError, ReaderValidationProof, Result, VerifiedReaderPage};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

const MAX_READER_PAGES: usize = 2048;
const MAX_PROFILE_LEN: usize = 128;

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn invalid_owner() -> MonarrError {
    MonarrError::Policy("reader pages owner, state, kind, or revision invalid".into())
}

fn validate_profile(profile: &str) -> Result<()> {
    if profile.is_empty()
        || profile.len() > MAX_PROFILE_LEN
        || profile.trim() != profile
        || profile.chars().any(|c| c.is_control())
    {
        return Err(MonarrError::Policy("reader profile invalid".into()));
    }
    Ok(())
}

fn decode_lower_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(MonarrError::Policy(
            "sha256 digest must be lowercase hex".into(),
        )),
    }
}

fn decode_lowercase_sha256(hex: &str) -> Result<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(MonarrError::Policy(
            "sha256 digest must be 64 lowercase hex characters".into(),
        ));
    }
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = decode_lower_nibble(chunk[0])?;
        let lo = decode_lower_nibble(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn encode_hex(bytes: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn load_active_comic_manga_revision(
    conn: &Connection,
    media_file_id: &str,
) -> Result<Option<[u8; 32]>> {
    let row: Option<(String, Vec<u8>)> = conn
        .query_row(
            "SELECT c.kind, r.sha256
             FROM media_files f
             JOIN catalog_items c
               ON c.id = f.catalog_item_id
             JOIN media_file_revisions r
               ON r.media_file_id = f.id
             WHERE f.id = ?1
               AND f.superseded = 0
               AND NOT monarr_restricted_kind(c.kind)
               AND lower(c.status) != 'retired'",
            params![media_file_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((kind_raw, sha_vec)) = row else {
        return Ok(None);
    };
    let Some(kind) = MediaKind::parse(&kind_raw) else {
        return Ok(None);
    };
    if kind.is_restricted() || !matches!(kind, MediaKind::Comic | MediaKind::Manga) {
        return Ok(None);
    }
    let Ok(sha) = <[u8; 32]>::try_from(sha_vec.as_slice()) else {
        return Ok(None);
    };
    Ok(Some(sha))
}

fn load_verified_reader_proof_in_tx(
    conn: &Connection,
    media_file_id: &str,
    catalog_item_id: &str,
) -> Result<Option<([u8; 32], ReaderValidationProof)>> {
    let Some(current_sha) = load_active_comic_manga_revision(conn, media_file_id)? else {
        return Ok(None);
    };
    let owner_matches: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM media_files
                WHERE id = ?1 AND catalog_item_id = ?2 AND superseded = 0
            )",
            params![media_file_id, catalog_item_id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !owner_matches {
        return Ok(None);
    }

    let mut stmt = conn
        .prepare_cached(
            "SELECT revision, page_index, page_count, width, height, encoded_sha256, rgba_sha256
             FROM reader_pages
             WHERE media_file_id = ?1
             ORDER BY page_index ASC",
        )
        .map_err(db_error)?;
    let rows = stmt
        .query_map(params![media_file_id], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Vec<u8>>(5)?,
                r.get::<_, Vec<u8>>(6)?,
            ))
        })
        .map_err(db_error)?;

    let mut expected_count: Option<usize> = None;
    let mut pages = Vec::new();
    for (idx, row) in rows.enumerate() {
        let (rev_vec, page_index, page_count, width, height, enc_vec, rgba_vec) =
            row.map_err(db_error)?;
        if rev_vec.as_slice() != current_sha.as_slice() {
            return Ok(None);
        }
        let Ok(count_usize) = usize::try_from(page_count) else {
            return Ok(None);
        };
        if count_usize == 0 || count_usize > MAX_READER_PAGES {
            return Ok(None);
        }
        match expected_count {
            Some(prev) if prev != count_usize => return Ok(None),
            None => expected_count = Some(count_usize),
            _ => {}
        }
        if page_index != (idx + 1) as i64 {
            return Ok(None);
        }
        let (Ok(page_index), Ok(width), Ok(height)) = (
            u32::try_from(page_index),
            u32::try_from(width),
            u32::try_from(height),
        ) else {
            return Ok(None);
        };
        if width == 0 || height == 0 {
            return Ok(None);
        }
        let (Ok(enc_arr), Ok(rgba_arr)) = (
            <[u8; 32]>::try_from(enc_vec.as_slice()),
            <[u8; 32]>::try_from(rgba_vec.as_slice()),
        ) else {
            return Ok(None);
        };
        pages.push(VerifiedReaderPage {
            page_index,
            width,
            height,
            encoded_sha256: encode_hex(&enc_arr),
            rgba_sha256: encode_hex(&rgba_arr),
        });
    }

    let Some(expected_count) = expected_count else {
        return Ok(None);
    };
    if pages.len() != expected_count {
        return Ok(None);
    }

    let proof = ReaderValidationProof {
        source_sha256: encode_hex(&current_sha),
        pages: Some(pages),
        comic_info: None,
    };
    if proof.validate().is_err() {
        return Ok(None);
    }
    Ok(Some((current_sha, proof)))
}

impl Database {
    /// Persist a validated, complete page-proof sequence for an active public
    /// `Comic` or `Manga` file linked to its exact current `media_file_revisions`
    /// SHA-256 digest. Whole sequence only; existing rows are never replaced.
    pub fn record_reader_pages(
        tx: &Transaction<'_>,
        media_file_id: &str,
        proof: &ReaderValidationProof,
    ) -> Result<()> {
        proof.validate()?;
        let Some(pages) = proof.pages.as_ref() else {
            return Err(MonarrError::Policy(
                "reader validation proof must include pages".into(),
            ));
        };
        if pages.is_empty() || pages.len() > MAX_READER_PAGES {
            return Err(MonarrError::Policy(
                "reader validation proof page count out of bounds".into(),
            ));
        }
        let source_sha = decode_lowercase_sha256(&proof.source_sha256)?;
        let Some(current_sha) = load_active_comic_manga_revision(tx, media_file_id)? else {
            return Err(invalid_owner());
        };
        if current_sha != source_sha {
            return Err(invalid_owner());
        }

        let already_recorded: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM reader_pages WHERE media_file_id = ?1)",
                params![media_file_id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if already_recorded {
            return Err(MonarrError::Policy(
                "reader pages already recorded for media file".into(),
            ));
        }

        let page_count = pages.len() as u32;
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO reader_pages
                    (media_file_id, revision, page_index, page_count, width, height, encoded_sha256, rgba_sha256)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(db_error)?;

        for (idx, page) in pages.iter().enumerate() {
            let expected_index = (idx + 1) as u32;
            if page.page_index != expected_index || page.width == 0 || page.height == 0 {
                return Err(MonarrError::Policy(
                    "reader validation proof page index or dimensions invalid".into(),
                ));
            }
            let encoded_sha = decode_lowercase_sha256(&page.encoded_sha256)?;
            let rgba_sha = decode_lowercase_sha256(&page.rgba_sha256)?;
            stmt.execute(params![
                media_file_id,
                source_sha.as_slice(),
                i64::from(page.page_index),
                i64::from(page_count),
                i64::from(page.width),
                i64::from(page.height),
                encoded_sha.as_slice(),
                rgba_sha.as_slice(),
            ])
            .map_err(db_error)?;
        }
        Ok(())
    }

    /// Return a complete, validated `ReaderValidationProof` for an active public
    /// `Comic` or `Manga` file after verifying on-disk stat/bytes via
    /// `verified_media_file`. Fails closed (`Ok(None)`) on any mismatch or
    /// incomplete sequence.
    pub async fn verified_reader_pages(
        &self,
        media_file_id: &str,
    ) -> Result<Option<ReaderValidationProof>> {
        let Some(verified) = self.verified_media_file(media_file_id).await? else {
            return Ok(None);
        };
        let media_file_id = verified.id;
        let catalog_item_id = verified.catalog_item_id;
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Ok(
                load_verified_reader_proof_in_tx(&tx, &media_file_id, &catalog_item_id)?
                    .map(|(_, proof)| proof),
            )
        })
        .await
    }

    /// Return the saved 1-based current page for an authenticated viewer
    /// `profile` on `media_file_id` at `revision`, validated in a transaction
    /// against the active `reader_pages` proof. Fails closed (`Ok(None)`) when
    /// missing, stale, inactive, or tampered.
    pub async fn reader_progress(
        &self,
        media_file_id: &str,
        profile: &str,
        revision: &str,
    ) -> Result<Option<u32>> {
        validate_profile(profile)?;
        let requested_rev = decode_lowercase_sha256(revision)?;
        if media_file_id.trim().is_empty() || media_file_id.contains('\0') {
            return Ok(None);
        }
        let Some(verified) = self.verified_media_file(media_file_id).await? else {
            return Ok(None);
        };
        let media_file_id = verified.id;
        let catalog_item_id = verified.catalog_item_id;
        let profile = profile.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            let Some((current_sha, proof)) =
                load_verified_reader_proof_in_tx(&tx, &media_file_id, &catalog_item_id)?
            else {
                return Ok(None);
            };
            if current_sha != requested_rev {
                return Ok(None);
            }
            let page_count = proof.pages.as_ref().map_or(0, Vec::len);
            let raw_page: Option<i64> = tx
                .query_row(
                    "SELECT page_index
                     FROM reader_progress
                     WHERE media_file_id = ?1 AND profile = ?2 AND revision = ?3",
                    params![media_file_id, profile, requested_rev.as_slice()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            let Some(raw_page) = raw_page else {
                return Ok(None);
            };
            let Ok(page_index) = u32::try_from(raw_page) else {
                return Ok(None);
            };
            if page_index == 0 || page_index as usize > page_count {
                return Ok(None);
            }
            Ok(Some(page_index))
        })
        .await
    }

    /// Persist the current 1-based `page_index` for an authenticated viewer
    /// `profile` on `media_file_id` at `revision`, validated in an immediate
    /// transaction against the active `reader_pages` proof.
    pub async fn save_reader_progress(
        &self,
        media_file_id: &str,
        profile: &str,
        revision: &str,
        page_index: u32,
    ) -> Result<()> {
        validate_profile(profile)?;
        let requested_rev = decode_lowercase_sha256(revision)?;
        if page_index == 0 || page_index > MAX_READER_PAGES as u32 {
            return Err(MonarrError::Policy(
                "reader page index out of bounds".into(),
            ));
        }
        if media_file_id.trim().is_empty() || media_file_id.contains('\0') {
            return Err(invalid_owner());
        }
        let Some(verified) = self.verified_media_file(media_file_id).await? else {
            return Err(invalid_owner());
        };
        let media_file_id = verified.id;
        let catalog_item_id = verified.catalog_item_id;
        let profile = profile.to_owned();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let Some((current_sha, proof)) =
                load_verified_reader_proof_in_tx(&tx, &media_file_id, &catalog_item_id)?
            else {
                return Err(invalid_owner());
            };
            if current_sha != requested_rev {
                return Err(MonarrError::Policy(
                    "reader revision stale or inactive".into(),
                ));
            }
            let page_count = proof.pages.as_ref().map_or(0, Vec::len) as u32;
            if page_index > page_count {
                return Err(MonarrError::Policy(
                    "reader page index out of bounds".into(),
                ));
            }
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT INTO reader_progress (media_file_id, profile, revision, page_index, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(media_file_id, profile, revision) DO UPDATE SET
                     page_index = excluded.page_index,
                     updated_at = excluded.updated_at",
                params![
                    media_file_id,
                    profile,
                    requested_rev.as_slice(),
                    i64::from(page_index),
                    now,
                ],
            )
            .map_err(db_error)?;
            tx.commit().map_err(db_error)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaFileEntry;
    use chrono::Utc;
    use monarr_core::CatalogItem;
    use std::path::Path;
    use tempfile::tempdir;

    fn sample_page(page_index: u32, fill: u8) -> VerifiedReaderPage {
        VerifiedReaderPage {
            page_index,
            width: 800,
            height: 1200,
            encoded_sha256: encode_hex(&[fill; 32]),
            rgba_sha256: encode_hex(&[fill.wrapping_add(1); 32]),
        }
    }

    async fn setup_media_file(
        db: &Database,
        root: &Path,
        kind: MediaKind,
        item_id: &str,
        file_id: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<(MediaFileEntry, [u8; 32])> {
        let item_root = root.join(item_id);
        std::fs::create_dir_all(&item_root)?;
        let path = item_root.join(name);
        std::fs::write(&path, bytes)?;
        let meta = std::fs::metadata(&path)?;
        let mut entry = MediaFileEntry::discovered(item_id, path, &meta);
        entry.id = file_id.to_owned();
        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.to_owned(),
            kind,
            title: format!("Item {item_id}"),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_root,
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let rev = db.capture_file_revision(&entry).await?;
        let sha_hex = rev.sha256();
        let sha = decode_lowercase_sha256(&sha_hex)?;

        db.upsert_catalog_item(&item).await?;
        db.insert_media_file(&entry).await?;

        Ok((entry, sha))
    }

    #[tokio::test]
    async fn reader_pages_migration_0062_upgrade_and_roundtrip() -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");

        {
            let mut conn = Connection::open(&db_path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 61)?;
            assert!(crate::schema::migration_applied(&conn, 61)?);
            assert!(!crate::schema::migration_applied(&conn, 62)?);
        }

        let db = Database::open(&db_path)?;
        db.with_conn(|conn| {
            assert!(crate::schema::migration_applied(conn, 62)?);
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='reader_pages')",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            assert!(exists);
            Ok(())
        })
        .await?;

        let (entry, sha) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-1",
            "mf-comic-1",
            "issue1.cbz",
            b"cbz-payload-1",
        )
        .await?;

        let proof = ReaderValidationProof {
            source_sha256: encode_hex(&sha),
            pages: Some(vec![sample_page(1, 0x10), sample_page(2, 0x20)]),
            comic_info: None,
        };
        let fid = entry.id.clone();
        let proof_clone = proof.clone();
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Database::record_reader_pages(&tx, &fid, &proof_clone)?;
            tx.commit().map_err(db_error)
        })
        .await?;

        assert_eq!(db.verified_reader_pages(&entry.id).await?, Some(proof));
        Ok(())
    }

    #[tokio::test]
    async fn reader_pages_rejects_missing_pages_invalid_owner_mismatch_and_replacements(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;

        let (manga, manga_sha) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Manga,
            "manga-1",
            "mf-manga-1",
            "ch1.cbz",
            b"manga-bytes",
        )
        .await?;

        // Missing pages (None) must fail.
        let fid = manga.id.clone();
        let no_pages = ReaderValidationProof {
            source_sha256: encode_hex(&manga_sha),
            pages: None,
            comic_info: None,
        };
        let err = db
            .with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &fid, &no_pages)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // Wrong source_sha256 must fail.
        let fid = manga.id.clone();
        let wrong_sha = ReaderValidationProof {
            source_sha256: encode_hex(&[0xffu8; 32]),
            pages: Some(vec![sample_page(1, 0x30)]),
            comic_info: None,
        };
        let err = db
            .with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &fid, &wrong_sha)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // Non-comic/manga kind (Book) must fail.
        let (book, book_sha) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Book,
            "book-1",
            "mf-book-1",
            "book.epub",
            b"book-bytes",
        )
        .await?;
        let book_id = book.id.clone();
        let book_proof = ReaderValidationProof {
            source_sha256: encode_hex(&book_sha),
            pages: Some(vec![sample_page(1, 0x40)]),
            comic_info: None,
        };
        let err = db
            .with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &book_id, &book_proof)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // Valid insert succeeds, then second insert (replacement) must fail.
        let proof = ReaderValidationProof {
            source_sha256: encode_hex(&manga_sha),
            pages: Some(vec![sample_page(1, 0x50)]),
            comic_info: None,
        };
        let fid = manga.id.clone();
        let proof_clone = proof.clone();
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Database::record_reader_pages(&tx, &fid, &proof_clone)?;
            tx.commit().map_err(db_error)
        })
        .await?;

        let fid = manga.id.clone();
        let replacement = ReaderValidationProof {
            source_sha256: encode_hex(&manga_sha),
            pages: Some(vec![sample_page(1, 0x60)]),
            comic_info: None,
        };
        let err = db
            .with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &fid, &replacement)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(db.verified_reader_pages(&manga.id).await?, Some(proof));
        Ok(())
    }

    #[tokio::test]
    async fn reader_pages_fails_closed_on_missing_incomplete_cross_revision_and_disk_mismatch(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;

        let (comic, sha) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-2",
            "mf-comic-2",
            "issue2.cbz",
            b"original-cbz",
        )
        .await?;

        // Missing row -> Ok(None).
        assert_eq!(db.verified_reader_pages(&comic.id).await?, None);

        // Record 2 pages.
        let proof = ReaderValidationProof {
            source_sha256: encode_hex(&sha),
            pages: Some(vec![sample_page(1, 0x11), sample_page(2, 0x22)]),
            comic_info: None,
        };
        let fid = comic.id.clone();
        let proof_clone = proof.clone();
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Database::record_reader_pages(&tx, &fid, &proof_clone)?;
            tx.commit().map_err(db_error)
        })
        .await?;
        assert_eq!(
            db.verified_reader_pages(&comic.id).await?,
            Some(proof.clone())
        );

        // Updating stat_token without changing sha256 must NOT invalidate reader_pages.
        let fid = comic.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_revisions SET stat_token = 'refreshed' WHERE media_file_id = ?1",
                params![fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert_eq!(db.verified_reader_pages(&comic.id).await?, Some(proof));

        // Cross-revision mismatch in reader_pages row -> Ok(None).
        let fid = comic.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE reader_pages SET revision = ?2 WHERE media_file_id = ?1 AND page_index = 2",
                params![fid, [0x99u8; 32].as_slice()],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert_eq!(db.verified_reader_pages(&comic.id).await?, None);

        // Restore revision, then delete page 2 to simulate incomplete sequence -> Ok(None).
        let fid = comic.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE reader_pages SET revision = ?2 WHERE media_file_id = ?1",
                params![fid, sha.as_slice()],
            )
            .map_err(db_error)?;
            conn.execute(
                "DELETE FROM reader_pages WHERE media_file_id = ?1 AND page_index = 2",
                params![fid],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert_eq!(db.verified_reader_pages(&comic.id).await?, None);

        // Trigger invalidates reader_pages when media_file_revisions.sha256 actually changes.
        let fid = comic.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_revisions SET sha256 = ?2 WHERE media_file_id = ?1",
                params![fid, [0xaau8; 32].as_slice()],
            )
            .map_err(db_error)?;
            let remaining: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM reader_pages WHERE media_file_id = ?1",
                    params![fid],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            assert_eq!(remaining, 0);
            Ok(())
        })
        .await?;

        // Disk mismatch -> verified_media_file fails closed -> Ok(None).
        let (comic2, sha2) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-3",
            "mf-comic-3",
            "issue3.cbz",
            b"good-cbz",
        )
        .await?;
        let fid2 = comic2.id.clone();
        let proof2 = ReaderValidationProof {
            source_sha256: encode_hex(&sha2),
            pages: Some(vec![sample_page(1, 0x77)]),
            comic_info: None,
        };
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Database::record_reader_pages(&tx, &fid2, &proof2)?;
            tx.commit().map_err(db_error)
        })
        .await?;
        std::fs::write(&comic2.path, b"tampered")?;
        assert_eq!(db.verified_reader_pages(&comic2.id).await?, None);

        Ok(())
    }

    #[tokio::test]
    async fn reader_pages_rejects_retired_catalog_item() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;

        let (comic, sha) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-retired",
            "mf-comic-retired",
            "retired.cbz",
            b"retired-cbz",
        )
        .await?;

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET status = 'retired' WHERE id = ?1",
                params!["comic-retired"],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;

        let fid = comic.id.clone();
        let proof = ReaderValidationProof {
            source_sha256: encode_hex(&sha),
            pages: Some(vec![sample_page(1, 0x88)]),
            comic_info: None,
        };
        let err = db
            .with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &fid, &proof)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(db.verified_reader_pages(&comic.id).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn reader_pages_persists_digests_only_and_rejects_malformed_comic_info() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;

        let (comic, sha) = setup_media_file(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-ci",
            "mf-comic-ci",
            "issue-ci.cbz",
            b"cbz-ci-bytes",
        )
        .await?;

        let bad_proof = ReaderValidationProof {
            source_sha256: encode_hex(&sha),
            pages: Some(vec![sample_page(1, 0x91)]),
            comic_info: Some(monarr_core::reader_proof::ComicInfoIdentity {
                series: Some("Bad\nSeries".to_string()),
                number: None,
                volume: None,
                language_iso: None,
            }),
        };
        let fid = comic.id.clone();
        let err = db
            .with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &fid, &bad_proof)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Parse(_)));
        assert_eq!(db.verified_reader_pages(&comic.id).await?, None);

        let valid_proof = ReaderValidationProof {
            source_sha256: encode_hex(&sha),
            pages: Some(vec![sample_page(1, 0x92)]),
            comic_info: Some(monarr_core::reader_proof::ComicInfoIdentity {
                series: Some("Untrusted Comic Title".to_string()),
                number: Some("4".to_string()),
                volume: Some("1".to_string()),
                language_iso: Some("en".to_string()),
            }),
        };
        let fid = comic.id.clone();
        let proof_clone = valid_proof.clone();
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            Database::record_reader_pages(&tx, &fid, &proof_clone)?;
            tx.commit().map_err(db_error)
        })
        .await?;

        // DB persists page digests only; verified_reader_pages returns comic_info: None.
        let expected = ReaderValidationProof {
            source_sha256: valid_proof.source_sha256,
            pages: valid_proof.pages,
            comic_info: None,
        };
        assert_eq!(db.verified_reader_pages(&comic.id).await?, Some(expected));
        Ok(())
    }

    #[tokio::test]
    async fn reader_progress_migration_0066_separate_readers_pages_stale_and_reopen() -> Result<()>
    {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr-progress.db");

        {
            let mut conn = Connection::open(&db_path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 65)?;
            assert!(crate::schema::migration_applied(&conn, 65)?);
            assert!(!crate::schema::migration_applied(&conn, 66)?);
        }

        let (entry_id, rev1_hex, rev2_hex, entry_path) = {
            let db = Database::open(&db_path)?;
            db.with_conn(|conn| {
                assert!(crate::schema::migration_applied(conn, 66)?);
                let exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='reader_progress')",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                assert!(exists);
                Ok(())
            })
            .await?;

            let (entry, sha1) = setup_media_file(
                &db,
                dir.path(),
                MediaKind::Manga,
                "manga-prog-1",
                "mf-manga-prog-1",
                "vol1.cbz",
                b"cbz-progress-v1",
            )
            .await?;
            let rev1_hex = encode_hex(&sha1);
            let proof1 = ReaderValidationProof {
                source_sha256: rev1_hex.clone(),
                pages: Some(vec![
                    sample_page(1, 0x10),
                    sample_page(2, 0x20),
                    sample_page(3, 0x30),
                ]),
                comic_info: None,
            };
            let fid = entry.id.clone();
            db.with_conn(move |conn| {
                let tx = conn.transaction().map_err(db_error)?;
                Database::record_reader_pages(&tx, &fid, &proof1)?;
                tx.commit().map_err(db_error)
            })
            .await?;

            // Separate readers are isolated and initially have None.
            assert_eq!(
                db.reader_progress(&entry.id, "alice", &rev1_hex).await?,
                None
            );
            assert_eq!(db.reader_progress(&entry.id, "bob", &rev1_hex).await?, None);

            // Invalid profiles, bad revision hex, and out-of-bounds pages are rejected.
            for bad_profile in ["", "   ", " alice", "alice\n", &"a".repeat(129)] {
                let err = db
                    .save_reader_progress(&entry.id, bad_profile, &rev1_hex, 1)
                    .await
                    .unwrap_err();
                assert!(matches!(err, MonarrError::Policy(_)));
            }
            assert!(matches!(
                db.save_reader_progress(&entry.id, "alice", &rev1_hex.to_uppercase(), 1)
                    .await
                    .unwrap_err(),
                MonarrError::Policy(_)
            ));
            for bad_page in [0, 4, 2049] {
                let err = db
                    .save_reader_progress(&entry.id, "alice", &rev1_hex, bad_page)
                    .await
                    .unwrap_err();
                assert!(matches!(err, MonarrError::Policy(_)));
            }

            // Save distinct pages for alice and bob, and update alice's page.
            db.save_reader_progress(&entry.id, "alice", &rev1_hex, 1)
                .await?;
            db.save_reader_progress(&entry.id, "bob", &rev1_hex, 3)
                .await?;
            db.save_reader_progress(&entry.id, "alice", &rev1_hex, 2)
                .await?;
            assert_eq!(
                db.reader_progress(&entry.id, "alice", &rev1_hex).await?,
                Some(2)
            );
            assert_eq!(
                db.reader_progress(&entry.id, "bob", &rev1_hex).await?,
                Some(3)
            );

            // Stale revision write is rejected without overwriting existing progress.
            let rev2_hex = encode_hex(&[0xbbu8; 32]);
            let err = db
                .save_reader_progress(&entry.id, "alice", &rev2_hex, 1)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert_eq!(
                db.reader_progress(&entry.id, "alice", &rev1_hex).await?,
                Some(2)
            );
            assert_eq!(
                db.reader_progress(&entry.id, "alice", &rev2_hex).await?,
                None
            );

            (entry.id, rev1_hex, rev2_hex, entry.path)
        };

        // Reopen database and verify persisted progress survives.
        let reopened = Database::open(&db_path)?;
        assert_eq!(
            reopened
                .reader_progress(&entry_id, "alice", &rev1_hex)
                .await?,
            Some(2)
        );
        assert_eq!(
            reopened
                .reader_progress(&entry_id, "bob", &rev1_hex)
                .await?,
            Some(3)
        );

        // Advance media_file_revisions.sha256 -> old revision becomes stale (Ok(None) on read, Err on save).
        let fid = entry_id.clone();
        reopened
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE media_file_revisions SET sha256 = ?2 WHERE media_file_id = ?1",
                    params![fid, [0xbbu8; 32].as_slice()],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await?;
        assert_eq!(
            reopened
                .reader_progress(&entry_id, "alice", &rev1_hex)
                .await?,
            None
        );
        assert!(matches!(
            reopened
                .save_reader_progress(&entry_id, "alice", &rev1_hex, 2)
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert!(matches!(
            reopened
                .save_reader_progress(&entry_id, "alice", &rev2_hex, 1)
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));

        // Tampered file on disk fails closed.
        std::fs::write(&entry_path, b"tampered-cbz")?;
        assert_eq!(
            reopened
                .reader_progress(&entry_id, "alice", &rev1_hex)
                .await?,
            None
        );
        Ok(())
    }
}
