//! Verify every piece in torrent order, including pieces that cross between
//! a retired file and a live one. A snapshot can supply bytes, never custody.
use super::*;
use monarr_db::{rusqlite::params, Database};
use monarr_metainfo::metainfo::MetainfoFile;

fn matching_slot(file: &MediaFileEntry, slot: &MetainfoFile) -> bool {
    file.source_info_hash.is_none()
        && file.size_bytes > 0
        && file.size_bytes == slot.length
        && file.ino != 0
        && file.dev != 0
        && !slot.is_padding
        && file.path.file_name().is_some()
        && file.path.file_name() == slot.relative_path.file_name()
}

// Use only the fixed local slot number. A request cannot name a snapshot
// path or redirect the read into the public library.
#[cfg(unix)]
fn snapshot(dir: &Path, index: usize, original: &MediaFileEntry) -> Result<MediaFileEntry> {
    use std::os::unix::fs::MetadataExt;
    let parent = dir.parent().ok_or_else(held)?.symlink_metadata()?;
    let root = dir.symlink_metadata()?;
    let path = dir.join(format!("snapshot-{index}"));
    let st = path.symlink_metadata()?;
    require(
        dir.is_absolute()
            && root.is_dir()
            && parent.is_dir()
            && root.uid() == parent.uid()
            && root.mode() & 0o077 == 0
            && path.canonicalize()? == path
            && st.is_file()
            && st.uid() == root.uid()
            && st.mode() & 0o7777 == 0o600
            && st.nlink() == 1
            && st.dev() != 0
            && st.ino() != 0
            && st.len() == original.size_bytes,
        "private snapshot",
    )?;
    Ok(MediaFileEntry {
        path,
        dev: st.dev(),
        ino: st.ino(),
        ..original.clone()
    })
}

#[cfg(not(unix))]
fn snapshot(_: &Path, _: usize, _: &MediaFileEntry) -> Result<MediaFileEntry> {
    Err(held())
}

// The same token as apply::retire_archived. Both the independent persisted
// revision and the deleted receipt must match the fresh snapshot digest.
async fn check_retirement(
    db: &Database,
    original: &MediaFileEntry,
    slot: &Slot,
    archive: &Archive,
    digest: String,
) -> Result<()> {
    let hash = archive.meta.info_hash_v1_hex.clone();
    let pieces = archive.meta.pieces_v1.len();
    let seed_secs = archive.seed_secs;
    let replacement = slot.replacement.clone();
    let story = slot.content_replacement.clone();
    let token = compute_policy_digest(
        &json!([hash, original.id, replacement, digest]).to_string(),
        None,
    );
    let dest = original
        .path
        .parent()
        .ok_or_else(held)?
        .join(".monarr-recycle")
        .join(&token);
    for path in [&original.path, &dest] {
        require(
            matches!(path.symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound),
            "retired path in use",
        )?;
    }
    let old = original.clone();
    db.with_conn_background(move |conn| {
        let proven: bool = conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM media_files f
                JOIN catalog_items c ON c.id=f.catalog_item_id
                JOIN media_file_revisions r ON r.media_file_id=f.id
                JOIN media_files k ON k.catalog_item_id=f.catalog_item_id AND k.id=?3
                JOIN kv_settings a ON a.key=?1
                WHERE f.id=?2 AND f.superseded=1 AND f.source_info_hash IS NULL
                  AND k.id<>f.id AND k.superseded=0 AND c.kind='tv' AND c.id=?4
                  AND f.path=?5 AND f.dev=?6 AND f.ino=?7 AND f.size_bytes=?8
                  AND length(r.sha256)=32 AND lower(hex(r.sha256))=?9
                  AND a.value_json->>'state'='deleted'
                  AND a.value_json->>'old'=f.id AND a.value_json->>'replacement'=k.id
                  AND a.value_json->>'original'=f.path AND a.value_json->>'destination'=?10
                  AND a.value_json->>'$.identity.dev'=f.dev AND a.value_json->>'$.identity.ino'=f.ino
                  AND a.value_json->>'$.identity.nlink'=1 AND a.value_json->>'$.identity.size_bytes'=f.size_bytes
                  AND a.value_json->>'hash'=?11 AND a.value_json->>'verified_pieces'=?12
                  AND a.value_json->>'seed_secs'=?13 AND a.value_json->>'freed_bytes'=f.size_bytes
                  AND json_type(a.value_json,'$.other_seeders')='integer'
                  AND a.value_json->>'other_seeders'>=?14
                  AND (?15 IS NULL OR (a.value_json->>'content_replacement'=?15 AND EXISTS (
                    SELECT 1 FROM media_files z JOIN media_file_revisions zr ON zr.media_file_id=z.id
                    WHERE z.id=?15 AND z.id<>k.id AND z.catalog_item_id=f.catalog_item_id AND z.superseded=0
                    AND length(zr.sha256)=32 AND lower(hex(zr.sha256))=a.value_json->>'content_sha256'
                  )))
            )",
            params![
                format!("library.storage.archive.v1.{token}"), old.id, replacement, old.catalog_item_id,
                old.path.to_str(), old.dev as i64, old.ino as i64, old.size_bytes, digest, dest.to_str(),
                hash, pieces, seed_secs, monarr_core::MIN_OTHER_SEEDERS, story,
            ],
            |r| r.get(0),
        ).map_err(|e| MonarrError::Database(e.to_string()))?;
        require(proven, "unverified retirement")
    }).await
}

impl GuardianEngine {
    pub(super) async fn verify_pack(
        &self,
        dir: &Path,
        r: &Request,
        archive: &Archive,
        reader: &Reader,
    ) -> Result<Vec<Option<(MediaFileEntry, MediaRevision)>>> {
        let meta = &archive.meta;
        require(
            meta.info_hash_v1_hex == r.hash
                && meta.files.len() == r.files.len()
                && r.files.iter().any(|s| !s.snapshot),
            "manifest",
        )?;
        let mut entries = Vec::with_capacity(r.files.len());
        let mut snapshots = Vec::new();
        let mut paths = Vec::with_capacity(r.files.len());
        let mut seen = HashSet::new();
        let mut owner = None;
        for (index, (s, slot)) in r.files.iter().zip(&meta.files).enumerate() {
            require(!reader(), "reader")?;
            let file = self
                .db
                .get_media_file(&s.original)
                .await?
                .ok_or_else(held)?;
            require(matching_slot(&file, slot), "pack slot")?;
            require(
                owner
                    .get_or_insert_with(|| file.catalog_item_id.clone())
                    .as_str()
                    == file.catalog_item_id,
                "multiple owners",
            )?;
            if s.snapshot {
                let copy = snapshot(dir, index, &file)?;
                require(seen.insert((copy.dev, copy.ino)), "shared snapshot")?;
                let proof = self.db.capture_file_revision(&copy).await?;
                check_retirement(&self.db, &file, s, archive, proof.sha256()).await?;
                proof.check_current(&copy)?;
                paths.push(copy.path.clone());
                // A prior approved member may close a partially retired
                // permutation. Only its previously recorded edge is usable.
                entries.push(
                    s.content_replacement
                        .as_ref()
                        .map(|_| (copy, proof.clone())),
                );
                snapshots.push((index, file, proof));
                continue;
            }
            require(
                seen.insert((file.dev, file.ino))
                    && StorageEngine::inspect_file(&file.path)?.nlink == 1
                    && file.path.canonicalize()? == file.path,
                "pack slot",
            )?;
            StorageEngine::new(self.db.clone())
                .ensure_public_paths(&[&file.path])
                .await?;
            let rev = self
                .db
                .verified_media_file_revision(&file.id)
                .await?
                .ok_or_else(held)?;
            require(
                rev.0.path == file.path && rev.0.catalog_item_id == file.catalog_item_id,
                "pack owner",
            )?;
            rev.1.check_current(&file)?;
            paths.push(file.path.clone());
            entries.push(Some((file, rev.1)));
        }
        require(!reader(), "reader")?;
        let meta = meta.clone();
        let (verified, total) =
            tokio::task::spawn_blocking(move || meta.verify_pieces_against_paths(&paths))
                .await
                .map_err(|_| held())??;
        require(
            verified > 0 && verified == total && total == archive.meta.pieces_v1.len(),
            "incomplete pack",
        )?;
        for (index, file, proof) in snapshots {
            check_retirement(&self.db, &file, &r.files[index], archive, proof.sha256()).await?;
            proof.check_current(&snapshot(dir, index, &file)?)?;
        }
        for (file, proof) in entries.iter().flatten() {
            proof.check_current(file)?;
            require(
                StorageEngine::inspect_file(&file.path)?.nlink == 1,
                "pack links",
            )?;
        }
        require(!reader(), "reader")?;
        Ok(entries)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::{config::ExternalClientsConfig, EventBus};
    use monarr_metainfo::metainfo::TorrentMetainfo;
    use std::os::unix::fs::{symlink, PermissionsExt};

    // One piece, "pastlive", deliberately spans a snapshot and a live slot.
    fn example() -> Archive {
        let mut raw = b"d4:infod5:filesld6:lengthi4e4:pathl8:past.mkveed6:lengthi4e4:pathl8:live.mkveee4:name4:Show12:piece lengthi16384e6:pieces20:".to_vec();
        raw.extend([
            237, 73, 2, 129, 183, 81, 103, 47, 201, 48, 99, 221, 135, 101, 171, 245, 75, 42, 24, 20,
        ]);
        raw.extend_from_slice(b"7:privatei1eee");
        Archive {
            meta: TorrentMetainfo::from_bytes(&raw).unwrap(),
            seed_secs: 500000,
            uploaded: 1,
            downloaded: 8,
            category: "tv-sonarr".into(),
        }
    }

    #[tokio::test]
    async fn archive_pack_private_snapshot_proves_boundary_but_is_never_a_candidate() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let dir = root.join("review");
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let db = Database::open_in_memory()?;
        let base = root.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                VALUES ('show','tv','Show',?1,'1','1')",
                [base.to_str()],
            )
            .unwrap();
            Ok(())
        })
        .await?;
        let g = GuardianEngine::new(
            Default::default(),
            vec![],
            db.clone(),
            TransferRouter::new(ExternalClientsConfig::default()),
            EventBus::default(),
        );
        for id in ["past", "live", "kept", "next"] {
            let path = root.join(format!("{id}.mkv"));
            fs::write(&path, id)?;
            let st = StorageEngine::inspect_file(&path)?;
            db.insert_media_file(&MediaFileEntry {
                id: id.into(),
                catalog_item_id: "show".into(),
                path,
                size_bytes: st.size_bytes,
                dev: st.dev,
                ino: st.ino,
                quality_label: "".into(),
                score: 0,
                source_info_hash: None,
                imported_at: Utc::now(),
            })
            .await?;
        }
        let arch = example();
        let mut request = Request {
            review_id: "1".repeat(32),
            hash: arch.meta.info_hash_v1_hex.clone(),
            files: vec![
                Slot {
                    original: "past".into(),
                    replacement: "kept".into(),
                    snapshot: true,
                    content_replacement: None,
                },
                Slot {
                    original: "live".into(),
                    replacement: "next".into(),
                    snapshot: false,
                    content_replacement: None,
                },
            ],
        };
        let reader: Reader = Arc::new(|| false);
        let (old, proof) = db.verified_media_file_revision("past").await?.unwrap();
        let token = compute_policy_digest(
            &json!([request.hash, "past", "kept", proof.sha256()]).to_string(),
            None,
        );
        let key = format!("library.storage.archive.v1.{token}");
        let mut receipt = json!({
            "state":"deleted","old":"past","replacement":"kept","original":old.path,
            "destination":root.join(".monarr-recycle").join(&token),
            "identity":StorageEngine::inspect_file(&old.path)?,"hash":request.hash,
            "verified_pieces":1,"seed_secs":arch.seed_secs,"freed_bytes":4,"other_seeders":5
        });
        let copy = dir.join("snapshot-0");
        fs::copy(&old.path, &copy)?;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o600))?;
        db.with_conn(|conn| {
            conn.execute("UPDATE media_files SET superseded=1 WHERE id='past'", [])
                .unwrap();
            Ok(())
        })
        .await?;
        fs::remove_file(&old.path)?;
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        db.set_kv(&key, &receipt).await?;
        let result = g.verify_pack(&dir, &request, &arch, &reader).await?;
        assert!(result[0].is_none());
        assert_eq!(result[1].as_ref().unwrap().0.id, "live");

        // A fresh review can close a previous cycle only when the prior
        // receipt names this exact keeper and its current content digest.
        request.files[0].content_replacement = Some("next".into());
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        let mut earlier = receipt.clone();
        earlier["content_replacement"] = json!("next");
        earlier["content_sha256"] = json!("b".repeat(64));
        db.set_kv(&key, &earlier).await?;
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        earlier["content_sha256"] = json!(db
            .verified_media_file_revision("next")
            .await?
            .unwrap()
            .1
            .sha256());
        db.set_kv(&key, &earlier).await?;
        let replay = g.verify_pack(&dir, &request, &arch, &reader).await?;
        assert_eq!(replay[0].as_ref().unwrap().0.path, copy);
        request.files[0].content_replacement = None;

        for (field, bad) in [
            ("state", json!("pending")),
            ("hash", json!("b".repeat(40))),
            ("replacement", json!("other")),
            ("verified_pieces", json!(2)),
            ("seed_secs", json!(0)),
        ] {
            let before = receipt[field].take();
            receipt[field] = bad;
            db.set_kv(&key, &receipt).await?;
            assert!(
                g.verify_pack(&dir, &request, &arch, &reader).await.is_err(),
                "{field}"
            );
            receipt[field] = before;
        }
        db.set_kv(&key, &receipt).await?;
        let mut bad_piece = example();
        bad_piece.meta.pieces_v1[0][0] ^= 1;
        assert!(g
            .verify_pack(&dir, &request, &bad_piece, &reader)
            .await
            .is_err());
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o644))?;
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o600))?;
        let extra = root.join("alias");
        fs::hard_link(&copy, &extra)?;
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        fs::remove_file(&extra)?;
        fs::write(&copy, b"fake")?;
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        fs::rename(&copy, &extra)?;
        fs::write(&extra, b"past")?;
        symlink(&extra, &copy)?;
        assert!(g.verify_pack(&dir, &request, &arch, &reader).await.is_err());
        assert_eq!(fs::read(root.join("live.mkv"))?, b"live");
        Ok(())
    }
}
