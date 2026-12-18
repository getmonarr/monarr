//! Read-only transfer badges for hardlinks to verified library files.
use super::{
    badge_admission, build_media_file, db_error, map_raw_media_file, matches_entry,
    run_byte_verify_blocking, Database, MonarrError, Result,
};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;

impl Database {
    /// Match (device, inode, byte length) for display only. A match never
    /// creates a transfer binding, records a revision or authorizes an edit.
    pub async fn verified_transfer_identities(
        &self,
        identities: &[(u64, u64, u64)],
    ) -> Result<HashSet<(u64, u64, u64)>> {
        let mut keys = identities
            .iter()
            .copied()
            .filter(|&(dev, ino, size)| dev != 0 && ino != 0 && size > 0 && size <= i64::MAX as u64)
            .map(|(dev, ino, size)| (dev as i64, ino as i64, size as i64))
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys.dedup();
        let mut verified = HashSet::new();
        // Bound each actor turn. Keep json_each on the outside of the join
        // so SQLite can probe idx_media_files_dev_ino for each distinct key.
        for page in keys.chunks(512) {
            let json =
                serde_json::to_string(page).map_err(|e| MonarrError::Database(e.to_string()))?;
            let candidates = self
                .with_conn(move |conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,f.dev,f.ino,
                                    f.quality_label,f.score,f.source_info_hash,f.imported_at,c.root_path
                             FROM json_each(?1) k CROSS JOIN media_files f
                             JOIN catalog_items c ON c.id=f.catalog_item_id
                             WHERE f.dev=json_extract(k.value,'$[0]')
                               AND f.ino=json_extract(k.value,'$[1]')
                               AND f.size_bytes=json_extract(k.value,'$[2]')
                               AND f.superseded=0 AND c.kind IN ('tv','movie')",
                        )
                        .map_err(db_error)?;
                    crate::collect_rows(&mut stmt, [json], |r| {
                        Ok((map_raw_media_file(r)?, r.get::<_, String>(10)?))
                    })
                })
                .await?;
            let files = candidates
                .into_iter()
                .filter_map(|(raw, root)| {
                    let file = build_media_file(raw);
                    (Path::new(&root).is_absolute() && file.path.starts_with(&root)).then_some(file)
                })
                .collect::<Vec<_>>();
            if files.is_empty() {
                continue;
            }
            // Reuse native-first, pinned-audit-second badge checks, including
            // their restricted-alias and stale-revision checks. No byte reads.
            let ids = files.iter().map(|f| f.id.clone()).collect::<Vec<_>>();
            let proofs = self.monarr_verified_files(&ids).await?;
            let current = run_byte_verify_blocking(badge_admission(), false, move |cancelled| {
                files
                    .into_iter()
                    .take_while(|_| !cancelled.load(Ordering::Acquire))
                    .filter(|f| {
                        f.is_monarr_verified(&proofs)
                            && f.path.canonicalize().is_ok_and(|p| p == f.path)
                            && f.path
                                .symlink_metadata()
                                .is_ok_and(|m| matches_entry(&m, f))
                    })
                    .map(|f| (f.dev, f.ino, f.size_bytes))
                    .collect::<Vec<_>>()
            })
            .await?;
            verified.extend(current);
        }
        Ok(verified)
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn verified_transfer_identities_reuse_only_current_public_hardlinks() -> Result<()> {
    use super::{test_hooks, MediaFileEntry};
    use monarr_core::{CatalogItem, MediaKind};
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let db = Database::open_in_memory()?;
    let now = chrono::Utc::now();
    let owner = CatalogItem {
        id: "legacy".into(),
        kind: MediaKind::Tv,
        title: "Legacy".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.clone(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    let library = root.join("library.mkv");
    let download = root.join("transfer.mkv");
    let copy = root.join("copy.mkv");
    fs::write(&library, b"original")?;
    fs::hard_link(&library, &download)?;
    fs::copy(&library, &copy)?;
    let file = MediaFileEntry::discovered(&owner.id, library.clone(), &fs::metadata(&library)?);
    db.register_discovered_media(&[owner], vec![file]).await?;
    test_hooks::measure(&library);
    let m = fs::metadata(&download)?;
    let hardlink = (m.dev(), m.ino(), m.len());
    let twin = fs::metadata(&copy)?;
    let keys = [
        hardlink,
        hardlink,
        (twin.dev(), twin.ino(), twin.len()),
        (m.dev(), m.ino(), m.len() + 1),
        (0, 0, 0),
    ];
    assert_eq!(
        db.verified_transfer_identities(&keys).await?,
        HashSet::from([hardlink])
    );
    // A newly restricted alias must invalidate the display even though the
    // physical video and its stored checksum are unchanged.
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
             VALUES ('hidden', 'adult', 'hidden', '', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        ).map_err(db_error)?;
        conn.execute(
            "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, imported_at)
             VALUES ('alias', 'hidden', '/private/alias.mkv', ?1, ?2, ?3, '2026-01-01T00:00:00Z')",
            rusqlite::params![m.len() as i64, m.dev() as i64, m.ino() as i64],
        ).map_err(db_error)?;
        Ok(())
    }).await?;
    assert!(db.verified_transfer_identities(&keys).await?.is_empty());
    db.with_conn(|conn| {
        conn.execute("DELETE FROM media_files WHERE id='alias'", [])
            .map_err(db_error)?;
        Ok(())
    })
    .await?;
    assert!(db
        .verified_transfer_identities(&keys)
        .await?
        .contains(&hardlink));
    fs::write(&download, b"modified")?;
    assert!(db.verified_transfer_identities(&keys).await?.is_empty());
    assert_eq!(test_hooks::measure(&library), 0);
    assert!(!db.catalog_item_has_identity_hold("legacy").await?);
    Ok(())
}
