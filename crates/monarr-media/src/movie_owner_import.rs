//! A pilot download must stay bound to the same accepted qBittorrent job through
//! completion, restart and both publication transactions. A category alone
//! never grants permission to adopt a transfer.
use super::*;
use monarr_core::movie_owner::{current, MovieClaim, MovieOwner, CLAIM_KEY, OWNER_KEY};
use monarr_db::rusqlite::{params, Connection, OptionalExtension};
use monarr_storage::FileIdentity;

fn held() -> MonarrError {
    MonarrError::Policy(
        "movie import requires the reserved movie, job, client, category and verified file".into(),
    )
}

fn require(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(held())
    }
}

fn reserved(owner: &MovieOwner, path: &Path) -> bool {
    path.starts_with(&owner.root) || path.starts_with(&owner.save_path)
}

fn touches(owner: &MovieOwner, info: &TransferInfo) -> bool {
    info.category.as_deref().is_some_and(|s| owner.reserved(s))
        || reserved(owner, &info.save_path)
        || info
            .content_path
            .as_deref()
            .is_some_and(|path| reserved(owner, path))
        || info.files.iter().any(|file| reserved(owner, &file.path))
}

fn claim(conn: &Connection) -> Result<Option<MovieClaim>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key=?1",
            [CLAIM_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| held())?;
    raw.map(|s| serde_json::from_str(&s).map_err(|_| held()))
        .transpose()
}

fn accepted(conn: &Connection, owner: &MovieOwner, job: &str, hash: &str) -> Result<()> {
    let raw: String = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key=?1",
            [OWNER_KEY],
            |r| r.get(0),
        )
        .map_err(|_| held())?;
    require(serde_json::from_str::<MovieOwner>(&raw).map_err(|_| held())? == *owner)?;
    let saved = claim(conn)?.ok_or_else(held)?;
    require(
        saved.owner == *owner && saved.job_id == job && saved.info_hash.eq_ignore_ascii_case(hash),
    )?;
    let matched:bool=conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM torrent_attempts t
         JOIN transfer_bindings b ON b.id=t.job_id AND b.attempt_id=t.job_id AND b.info_hash=t.info_hash
         JOIN catalog_items c ON c.id=b.catalog_item_id
         WHERE t.job_id=?1 AND t.info_hash=?2 AND t.driver='qbittorrent' AND t.instance_id=?3
           AND t.category=?4 AND t.submission_state='accepted' AND t.remote_id IS NOT NULL AND t.ended_at IS NULL
           AND json_extract(t.target_json,'$.catalog_item_id')=?5 AND json_extract(t.target_json,'$.id')=?1
           AND c.kind='movie' AND c.id=?5 AND c.root_path=?6 AND b.blocklisted=0
           AND b.state IN ('snatched','downloading','ready_to_import')
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE id<>?1 AND info_hash=?2 COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE job_id<>?1 AND ended_at IS NULL
                          AND (info_hash=?2 OR category=?4 COLLATE NOCASE)))",
        params![job,hash,owner.instance_id,owner.category,owner.item_id,owner.root.to_str().ok_or_else(held)?],
        |row|row.get(0)
    ).map_err(|_|held())?;
    require(matched)
}

pub(super) async fn check_manual_binding(
    db: &Database,
    item: &CatalogItem,
    info: &TransferInfo,
) -> Result<()> {
    let Some(owner) = current()? else {
        return Ok(());
    };
    require(
        item.id != owner.item_id && !reserved(owner, &item.root_path) && !touches(owner, info),
    )?;
    reject_claimed_hash(db, &info.info_hash).await
}

pub(super) async fn reject_claimed_hash(db: &Database, hash: &str) -> Result<()> {
    if current()?.is_none() {
        return Ok(());
    }
    let hash = hash.to_owned();
    db.with_conn(move |conn| {
        require(claim(conn)?.is_none_or(|c| !c.info_hash.eq_ignore_ascii_case(&hash)))
    })
    .await
}

fn check_manifest(owner: &MovieOwner, info: &TransferInfo) -> Result<()> {
    owner.check_dirs()?;
    let (videos, missing) = completion_candidates(MediaKind::Movie, Some(info));
    require(
        info.backend == TransferBackendKind::Qbittorrent
            && info.instance_id.eq_ignore_ascii_case(&owner.instance_id)
            && info.category.as_deref() == Some(owner.category.as_str())
            && info.save_path == owner.save_path
            && info
                .content_path
                .as_ref()
                .is_none_or(|p| p.starts_with(&owner.save_path) && !has_parent_dir_component(p))
            && !missing
            && videos.len() == 1
            && videos[0].canonicalize().is_ok_and(|p| p == videos[0])
            && videos[0]
                .extension()
                .and_then(|v| v.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "mkv"
                            | "mp4"
                            | "avi"
                            | "m4v"
                            | "mov"
                            | "wmv"
                            | "ts"
                            | "m2ts"
                            | "webm"
                            | "flv"
                            | "mpg"
                            | "mpeg"
                    )
                })
            && !videos[0]
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("trailer")
            && info.files.iter().all(|f| !is_archive_part(&f.path)),
    )?;
    Ok(())
}

// The configured path must match both sides of path translation. Restrict
// participation before syncing slots, processing archives, or adopting files.
pub(super) async fn check_completion(
    db: &Database,
    bindings: &[TransferBinding],
    torrent: Option<&monarr_db::TorrentAttempt>,
    detail: Option<&TransferDetailView>,
    raw_save: Option<&Path>,
    local_save: &Path,
) -> Result<()> {
    let Some(owner) = current()? else {
        return Ok(());
    };
    let info = detail.map(|d| &d.info);
    let Some(first) = bindings.first() else {
        return Ok(());
    };
    // A second callback for a terminal binding is a no-op in process_target.
    if !bindings.iter().any(|b| {
        !b.blocklisted
            && matches!(
                b.state,
                TransferBindingState::Snatched
                    | TransferBindingState::Downloading
                    | TransferBindingState::ReadyToImport
            )
    }) {
        return Ok(());
    }
    let hash = first.info_hash.clone();
    let claimed = db
        .with_conn(move |conn| {
            Ok(claim(conn)?.is_some_and(|c| c.info_hash.eq_ignore_ascii_case(&hash)))
        })
        .await?;
    if !claimed
        && !bindings.iter().any(|b| b.catalog_item_id == owner.item_id)
        && !info.is_some_and(|i| touches(owner, i))
        && !reserved(owner, local_save)
        && !raw_save.is_some_and(|p| reserved(owner, p))
    {
        return Ok(());
    }
    let attempt = torrent.ok_or_else(held)?;
    let info = info.ok_or_else(held)?;
    require(
        bindings.len() == 1
            && first.catalog_item_id == owner.item_id
            && first.id == attempt.job_id
            && attempt.owns_live_row(info)
            && first.info_hash.eq_ignore_ascii_case(&info.info_hash)
            && raw_save == Some(owner.save_path.as_path())
            && local_save.starts_with(&owner.save_path),
    )?;
    check_manifest(owner, info)?;
    let job = first.id.clone();
    let hash = first.info_hash.clone();
    db.with_conn(move |conn| accepted(conn, owner, &job, &hash))
        .await
}

pub(super) fn publication_scope(
    item: &CatalogItem,
    source: &Path,
    destination: &Path,
    binding: Option<&str>,
    hash: Option<&str>,
    rename: bool,
) -> Result<Option<&'static MovieOwner>> {
    let Some(owner) = current()? else {
        return Ok(None);
    };
    if item.id != owner.item_id {
        require(
            !reserved(owner, &item.root_path)
                && !owner.overlaps(source)
                && !owner.overlaps(destination),
        )?;
        return Ok(None);
    }
    require(
        !rename
            && item.kind == MediaKind::Movie
            && item.root_path == owner.root
            && destination.parent() == Some(&owner.root)
            && source.starts_with(&owner.save_path)
            && !has_parent_dir_component(source)
            && !has_parent_dir_component(destination)
            && binding.is_some()
            && hash.is_some(),
    )?;
    Ok(Some(owner))
}

// A slot derived from a fresh verified client manifest is required. A manual
// override, another inode of the same size or a changed claim cannot publish.
pub(super) fn verify_slot(
    conn: &Connection,
    owner: &MovieOwner,
    job: &str,
    hash: &str,
    source: &Path,
    id: &FileIdentity,
) -> Result<()> {
    accepted(conn, owner, job, hash)?;
    let name = source
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(held)?;
    let matches:bool=conn.query_row(
        "SELECT count(*)=1 FROM transfer_file_bindings WHERE binding_id=?1 AND info_hash=?2 COLLATE NOCASE
         AND catalog_item_id=?3 AND relative_path=?4 AND size_bytes=?5 AND dev=?6 AND ino=?7
         AND match_source='metainfo_slot'",
        params![job,hash,owner.item_id,name,id.size_bytes as i64,id.dev as i64,id.ino as i64],
        |row| row.get(0)).map_err(|_|held())?;
    require(matches)
}

#[cfg(feature = "movies")]
pub(super) fn pilot(item: &CatalogItem) -> Result<bool> {
    Ok(current()?.is_some_and(|owner| owner.item_id == item.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<(tempfile::TempDir, MovieOwner, TransferInfo)> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let owner = MovieOwner {
            selection: monarr_core::movie_owner::MovieSelection::Cutoff,
            item_id: "movie-1".into(),
            generation: "1".repeat(32),
            category: "controlled".into(),
            instance_id: "qbit-test".into(),
            save_path: base.join("downloads"),
            root: base.join("library"),
        };
        std::fs::create_dir(&owner.save_path)?;
        std::fs::create_dir(&owner.root)?;
        let path = owner.save_path.join("Feature.mkv");
        std::fs::write(&path, b"test")?;
        let info = TransferInfo {
            instance_id: owner.instance_id.clone(),
            backend: TransferBackendKind::Qbittorrent,
            save_path: owner.save_path.clone(),
            category: Some(owner.category.clone()),
            progress: 1.,
            state: TransferState::Seeding,
            files: vec![TransferFile {
                index: 0,
                path,
                size_bytes: 4,
                verified_bytes: 4,
                progress: 1.,
                priority: TransferFilePriority::Normal,
            }],
            ..Default::default()
        };
        Ok((tmp, owner, info))
    }

    #[test]
    fn completion_holds_wrong_route_partial_and_ambiguous_video() -> Result<()> {
        let (_tmp, owner, info) = fixture()?;
        check_manifest(&owner, &info)?;
        let mut other = info.clone();
        other.category = Some("ordinary".into());
        assert!(check_manifest(&owner, &other).is_err());
        other = info.clone();
        other.instance_id = "other".into();
        assert!(check_manifest(&owner, &other).is_err());
        other = info.clone();
        other.files[0].verified_bytes -= 1;
        assert!(check_manifest(&owner, &other).is_err());
        other = info.clone();
        other.files[0].path = owner.root.join("Other.mkv");
        std::fs::write(&other.files[0].path, b"test")?;
        assert!(check_manifest(&owner, &other).is_err());
        other = info.clone();
        let mut second = info.files[0].clone();
        second.index = 1;
        second.path = owner.save_path.join("Other.mkv");
        std::fs::write(&second.path, b"test")?;
        other.files.push(second);
        assert!(check_manifest(&owner, &other).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn publication_requires_the_same_claim_accepted_binding_and_file() -> Result<()> {
        let (_tmp, owner, info) = fixture()?;
        let db = Database::open_in_memory()?;
        let saved = MovieClaim {
            owner: owner.clone(),
            job_id: "job".into(),
            info_hash: "a".repeat(40),
        };
        let path = info.files[0].path.clone();
        let id = StorageEngine::inspect_file(&path)?;
        db.with_conn(move |conn|{
            let hash=&saved.info_hash;
            conn.execute("INSERT INTO kv_settings VALUES (?1,?2,'now'),(?3,?4,'now')",
                params![OWNER_KEY,serde_json::json!(owner).to_string(),CLAIM_KEY,serde_json::json!(saved).to_string()]).unwrap();
            conn.execute("INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('movie-1','movie','Feature',?1,'now','now')",[owner.root.to_str().unwrap()]).unwrap();
            conn.execute("INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,category,target_json,
                         remote_id,created_at,accepted_at,generation,submission_state)
                         VALUES('job','qbittorrent','qbit-test',?1,'controlled',?2,?1,'now','now',1,'accepted')",
                params![hash,serde_json::json!({"id":"job","catalog_item_id":"movie-1","info_hash":hash}).to_string()]).unwrap();
            conn.execute("INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at,attempt_id)
                         VALUES('job',?1,'movie-1','Feature','now','now','job')",[hash]).unwrap();
            let validate=||verify_slot(conn,&owner,"job",hash,&path,&id);
            assert!(validate().is_err());
            conn.execute("INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,catalog_item_id,
                         dev,ino,match_source,confidence,updated_at,binding_id)
                         VALUES(?1,0,'Feature.mkv',4,'movie-1',?2,?3,'metainfo_slot',1,'now','job')",
                        params![hash,id.dev as i64,id.ino as i64]).unwrap();
            validate()?;
            for mutation in [
                "UPDATE torrent_attempts SET category='ordinary'",
                "UPDATE torrent_attempts SET submission_state='unknown'",
                "UPDATE transfer_bindings SET blocklisted=1",
                "UPDATE transfer_file_bindings SET match_source='manual_override'",
                "UPDATE transfer_file_bindings SET ino=ino+1",
                "UPDATE kv_settings SET value_json=json_set(value_json,'$.generation','changed') WHERE key='movie_owner:claim:v1'",
            ] {
                conn.execute_batch("SAVEPOINT attempt").unwrap();
                conn.execute_batch(mutation).unwrap();
                assert!(validate().is_err(),"{mutation}");
                conn.execute_batch("ROLLBACK TO attempt; RELEASE attempt").unwrap();
            }
            validate()
        }).await
    }
}
