//! Read the existing exclusive catalog connection. A cursor's change counter
//! is meaningful only within the running owner generation. Even a withdrawal
//! that leaves the sync checkpoint unchanged invalidates the previous page.
use super::{sanitize_fts5_query, ReleaseManifest, SwarmCatalogEngine, MAX_MANIFEST_BYTES};
use monarr_core::{MonarrError, Result};
use monarr_swarm_crypto::decode_ed25519_pubkey_b64;
use rusqlite::{params, Connection, OptionalExtension};

const ACTIVE: &str = "FROM catalog_releases r WHERE r.quarantined_state='active'
                         AND r.tombstoned_by_hash IS NULL";

fn select_active() -> String {
    format!(
        "SELECT CASE WHEN length(CAST(r.manifest_json AS BLOB)) <= {MAX_MANIFEST_BYTES}
                     THEN r.manifest_json END,
                r.log_seq,r.raw_info_sha256,r.info_hash_v1,r.info_hash_v2,r.publisher_sig_b64,
                r.title,r.clean_title,r.media_kind,r.season,r.episode,r.total_bytes,
                r.release_group,r.edition,r.tags_text {ACTIVE}"
    )
}

/// Internal owner snapshot. Only the allowlisted projection crosses the socket.
pub struct Snapshot {
    pub epoch: u64,
    pub sequence: u64,
    pub last_synced: Option<String>,
    pub count: u64,
    pub releases: Vec<ReleaseManifest>,
    pub more: bool,
}

impl SwarmCatalogEngine {
    /// Apply a short local decision in the same actor turn that verifies
    /// the listed revision. A withdrawal cannot interleave with the decision.
    /// A sequence comes only from a prior owner-side listing, never the wire.
    pub async fn with_reader_release<T: Send + 'static>(
        &self,
        sequence: u64,
        decide: impl FnOnce(Option<ReleaseManifest>, u64) -> T + Send + 'static,
    ) -> Result<T> {
        self.call(move |db| {
            let manifest = db
                .query_row(
                    &format!("{} AND r.log_seq=?1", select_active()),
                    [sequence],
                    verify_row,
                )
                .optional()
                .map_err(|_| MonarrError::Database("reader catalog unavailable".into()))?;
            Ok(decide(manifest, db.total_changes()))
        })
        .await
    }

    /// Return None on a stale cursor. All SELECTs run in one actor turn,
    /// without reopening, creating or updating any database or cache.
    pub async fn reader_page(
        &self,
        query: &str,
        limit: u8,
        cursor: Option<(u64, i64)>,
    ) -> Result<Option<Snapshot>> {
        if !(1..=mycelium_api::MAX_LIMIT).contains(&limit)
            || query.len() > 256
            || query.chars().any(char::is_control)
        {
            return Err(MonarrError::Policy("invalid reader query".into()));
        }
        let fts = sanitize_fts5_query(query);
        let filter = if query.trim().is_empty() {
            "?1 IS NULL"
        } else if fts.is_none() {
            "?1 IS NOT NULL" // Punctuation alone must not enumerate the catalog.
        } else {
            "r.rowid IN (SELECT rowid FROM catalog_releases_fts WHERE catalog_releases_fts MATCH ?1)"
        };
        self.call(move |db| {
            let epoch = db.total_changes();
            if cursor.is_some_and(|(expected, _)| expected != epoch) {
                return Ok(None);
            }
            let before = cursor.map(|(_, before)| before);
            page(db, epoch, filter, fts, before, limit)
                .map(Some)
                .map_err(|_| MonarrError::Database("reader catalog unavailable".into()))
        })
        .await
    }
}

fn page(
    db: &Connection,
    epoch: u64,
    filter: &str,
    fts: Option<String>,
    before: Option<i64>,
    limit: u8,
) -> rusqlite::Result<Snapshot> {
    let (sequence, last_synced) = db.query_row(
        "SELECT COALESCE((SELECT log_seq FROM catalog_sync_state WHERE singleton=1),
                         (SELECT MAX(log_seq) FROM catalog_releases), 0),
                (SELECT last_synced_at FROM catalog_sync_state WHERE singleton=1)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // 'filter' is a fixed SQL fragment. Text, keyset and limit are bound.
    let count = db.query_row(
        &format!("SELECT COUNT(*) {ACTIVE} AND {filter}"),
        [&fts],
        |r| r.get(0),
    )?;
    let mut stmt = db.prepare(&format!(
        "{} AND {filter} AND (?2 IS NULL OR r.log_seq < ?2) ORDER BY r.log_seq DESC LIMIT ?3",
        select_active()
    ))?;
    let mut rows = stmt.query(params![fts, before, u16::from(limit) + 1])?;
    let mut releases = Vec::with_capacity(limit.into());
    let mut more = false;
    while let Some(row) = rows.next()? {
        if releases.len() == usize::from(limit) {
            more = true;
            break;
        }
        releases.push(verify_row(row)?);
    }
    Ok(Snapshot {
        epoch,
        sequence,
        last_synced,
        count,
        releases,
        more,
    })
}

fn verify_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReleaseManifest> {
    let bytes = row
        .get_ref(0)?
        .as_str()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let manifest = ReleaseManifest::from_bounded_json(bytes.as_bytes())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let p = manifest.payload();
    // Admission remains the owner's responsibility. Recheck the existing
    // signature, search columns and projected fields before displaying them.
    let key = decode_ed25519_pubkey_b64(manifest.publisher_pubkey_b64())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    if manifest
        .verify(&key, &manifest.envelope.swarm_id_hex)
        .is_err()
        || p.log_seq != row.get::<_, u64>(1)?
        || p.raw_info_sha256 != row.get::<_, String>(2)?
        || p.info_hash_v1 != row.get::<_, String>(3)?
        || p.info_hash_v2 != row.get::<_, String>(4)?
        || manifest.publisher_sig_b64() != row.get::<_, String>(5)?
        || p.title != row.get::<_, String>(6)?
        || p.clean_title != row.get::<_, String>(7)?
        || p.media_kind != row.get::<_, String>(8)?
        || p.season != row.get::<_, Option<u32>>(9)?
        || p.episode != row.get::<_, Option<u32>>(10)?
        || p.total_bytes != row.get::<_, u64>(11)?
        || p.mediainfo.release_group != row.get::<_, Option<String>>(12)?
        || p.mediainfo.edition != row.get::<_, Option<String>>(13)?
        || p.tags_text() != row.get::<_, String>(14)?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{build_test_swarm_torrent, tests::make_manifest};
    use monarr_swarm_crypto::SwarmSigningKey;

    #[tokio::test]
    async fn active_pages_hold_on_withdrawal_even_without_a_new_sync_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SwarmCatalogEngine::open(&dir.path().join("catalog.db")).unwrap();
        let key = SwarmSigningKey::generate().unwrap();
        let source = "MONARR-SWARM:fixture";
        for seq in 1..=3 {
            let title = format!("East Ridge {seq}");
            let (_, meta, sha) =
                build_test_swarm_torrent("fixture.mkv", title.as_bytes(), source, 1);
            let payload = make_manifest(seq, &meta, &sha, &title, source);
            let manifest = ReleaseManifest::sign(&key, &"42".repeat(32), payload).unwrap();
            let input = manifest
                .payload()
                .to_catalog_release_input(
                    String::from_utf8(manifest.to_bounded_json().unwrap()).unwrap(),
                    manifest.publisher_sig_b64().to_owned(),
                )
                .unwrap();
            engine.db().upsert_release(input).await.unwrap();
        }
        let first = engine.reader_page("East", 1, None).await.unwrap().unwrap();
        assert_eq!((first.count, first.sequence, first.more), (3, 3, true));
        let cursor = Some((first.epoch, 3));
        let second = engine
            .reader_page("East", 1, cursor)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.releases[0].payload().log_seq, 2);
        let checked = engine
            .with_reader_release(2, |row, epoch| {
                (row.unwrap().publisher_sig_b64().to_owned(), epoch)
            })
            .await
            .unwrap();
        assert_eq!(checked.0, second.releases[0].publisher_sig_b64());
        assert_eq!(checked.1, first.epoch);
        engine.call(|db| {
            db.execute("UPDATE catalog_releases SET quarantined_state='soft_quarantined' WHERE log_seq=2",[]).unwrap();
            Ok(())
        }).await.unwrap();
        assert!(engine
            .reader_page("East", 1, cursor)
            .await
            .unwrap()
            .is_none());
        let fresh = engine.reader_page("", 2, None).await.unwrap().unwrap();
        let (withdrawn, current) = engine
            .with_reader_release(2, |row, epoch| (row, epoch))
            .await
            .unwrap();
        assert!(withdrawn.is_none());
        assert_ne!(current, first.epoch);
        assert_eq!((fresh.count, fresh.sequence, fresh.more), (2, 3, false));
        assert_eq!(fresh.releases[1].payload().log_seq, 1);
        engine
            .call(|db| {
                db.execute(
                    "UPDATE catalog_releases SET manifest_json='{}' WHERE log_seq=1",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        assert!(engine.reader_page("", 2, None).await.is_err());
        assert!(engine
            .with_reader_release(1, |_, _| panic!("invalid row reached decision"))
            .await
            .is_err());
    }
}
