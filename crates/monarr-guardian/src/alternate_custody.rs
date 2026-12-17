//! Read-only evidence for a retained single-episode seed. The file in the
//! library belongs to the primary transfer. Never manufacture a slot, import
//! receipt or equivalence of the two payloads from this observation.
use monarr_core::{
    is_restricted_catalog_path, MonarrError, Result, TransferBackendKind, TransferFile,
    TransferFilePriority, TransferInfo, TransferState,
};
use monarr_db::{rusqlite, Database};
use monarr_storage::StorageEngine;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

const MAX_REVIEW: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(super) struct AlternateSeed {
    pub(super) binding_id: String,
    pub(super) info_hash: String,
    pub(super) catalog_item_id: String,
    pub(super) node_id: String,
    pub(super) media_file_id: String,
    pub(super) primary_hash: String,
    pub(super) instance_id: String,
    pub(super) file_index: usize,
    pub(super) relative_path: String,
    pub(super) size_bytes: u64,
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) primary_file_index: usize,
    pub(super) primary_dev: u64,
    pub(super) primary_ino: u64,
    #[serde(skip)]
    proof: Catalog,
    #[serde(skip)]
    seed_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Catalog {
    manifest: String,
    item: String,
    root: PathBuf,
    node: String,
    season: u32,
    episode: u32,
    title: String,
    hash: String,
    primary_binding: String,
    primary_hash: String,
    primary_index: usize,
    primary_relative: PathBuf,
    media: String,
    library: PathBuf,
    size: u64,
    dev: u64,
    ino: u64,
    revision: String,
}

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

// Start at the binding PK. The only other episodes considered are those on
// this one item. A second active version, including an unpublished one,
// vetoes the match even if that version lacks a primary transfer slot.
fn catalog(conn: &rusqlite::Connection, id: &str, manifest: &str) -> Result<Option<Catalog>> {
    let mut stmt = conn.prepare_cached(
        "SELECT i.id,i.root_path,n.id,n.index_number,n.secondary_index,b.release_title,
                b.info_hash,p.id,p.info_hash,s.file_index,s.relative_path,m.id,m.path,
                m.size_bytes,m.dev,m.ino,
                json_array(b.updated_at,p.updated_at,i.updated_at,n.updated_at,
                           s.updated_at,m.imported_at,d.updated_at)
         FROM transfer_bindings b
         JOIN transfer_resolution_holds bh ON bh.source='binding' AND bh.row_key=b.id
         JOIN catalog_items i ON i.id=b.catalog_item_id AND i.kind='tv'
         JOIN catalog_nodes n ON n.catalog_item_id=i.id AND n.node_kind='episode'
            AND n.id=json_extract(CASE WHEN json_valid(b.node_ids_json) THEN b.node_ids_json END,'$[0]')
         JOIN catalog_nodes season ON season.id=n.parent_node_id AND season.catalog_item_id=i.id
            AND season.node_kind='season' AND season.index_number=n.index_number
         JOIN transfer_file_bindings s ON s.catalog_item_id=i.id AND s.catalog_node_id=n.id
         JOIN transfer_resolution_holds sh ON sh.source='slot' AND sh.row_key=s.info_hash||':'||s.file_index
         JOIN transfer_bindings p ON p.id=s.binding_id AND p.catalog_item_id=i.id AND p.info_hash=s.info_hash
         JOIN transfer_resolution_holds ph ON ph.source='binding' AND ph.row_key=p.id
         JOIN media_files m ON m.id=s.media_file_id AND m.catalog_item_id=i.id
            AND m.superseded=0 AND m.source_info_hash=p.info_hash
            AND m.dev=s.dev AND m.ino=s.ino AND m.size_bytes=s.size_bytes
         JOIN media_file_details d ON d.media_file_id=m.id
         WHERE b.id=?1 AND b.attempt_id='' AND p.attempt_id='' AND b.info_hash<>p.info_hash
           AND NOT monarr_restricted_kind(i.kind)
           AND EXISTS(SELECT 1 FROM kv_settings WHERE key='bt.retained.v1'
                      AND CASE WHEN json_valid(value_json) THEN json_extract(value_json,'$.manifest_sha256')=?2 END)
           AND b.hnr_protected=1 AND b.blocklisted=0 AND b.state='seeding'
           AND p.hnr_protected=1 AND p.blocklisted=0 AND p.state='seeding'
           AND m.dev>0 AND m.ino>0 AND m.size_bytes>0 AND s.file_index>=0
           AND n.index_number>=0 AND n.secondary_index>0
           AND json(CASE WHEN json_valid(b.node_ids_json) THEN b.node_ids_json END)=json_array(n.id)
           AND json(CASE WHEN json_valid(d.node_ids_json) THEN d.node_ids_json END)=json_array(n.id)
           AND 1=(SELECT count(*) FROM json_each(CASE WHEN json_valid(p.node_ids_json)
                       THEN p.node_ids_json END) WHERE value=n.id)
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE info_hash=b.info_hash OR binding_id=b.id)
           AND NOT EXISTS(SELECT 1 FROM media_files WHERE source_info_hash=b.info_hash)
           AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash IN (b.info_hash,p.info_hash))
           AND NOT EXISTS(SELECT 1 FROM release_reservations WHERE info_hash IN (b.info_hash,p.info_hash)
                           AND ended_at IS NULL)
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=i.id AND status IN ('staging','restoring'))
           AND NOT EXISTS(SELECT 1 FROM import_effects WHERE media_file_id=m.id AND state IN ('pending','reserved'))
           AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash IN (b.info_hash,p.info_hash))
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings x WHERE x.info_hash IN (b.info_hash,p.info_hash)
                          AND x.id NOT IN (b.id,p.id))
           AND NOT EXISTS(SELECT 1 FROM catalog_nodes x WHERE x.catalog_item_id=i.id
                          AND x.node_kind='episode' AND x.index_number=n.index_number
                          AND x.secondary_index=n.secondary_index AND x.id<>n.id)
           AND NOT EXISTS(SELECT 1 FROM media_files x WHERE x.dev=m.dev AND x.ino=m.ino AND x.id<>m.id)
           AND NOT EXISTS(SELECT 1 FROM media_files x LEFT JOIN media_file_details xd ON xd.media_file_id=x.id
                          WHERE x.catalog_item_id=i.id AND x.id<>m.id AND x.superseded<>1
                          AND CASE WHEN json_valid(xd.node_ids_json) THEN
                              EXISTS(SELECT 1 FROM json_each(xd.node_ids_json) WHERE value=n.id)
                              ELSE 1 END)
         LIMIT 2"
    ).map_err(db_error)?;
    let mut rows = stmt
        .query_map([id, manifest], |r| {
            Ok(Catalog {
                manifest: manifest.to_owned(),
                item: r.get(0)?,
                root: r.get::<_, String>(1)?.into(),
                node: r.get(2)?,
                season: r.get(3)?,
                episode: r.get(4)?,
                title: r.get(5)?,
                hash: r.get(6)?,
                primary_binding: r.get(7)?,
                primary_hash: r.get(8)?,
                primary_index: r.get(9)?,
                primary_relative: r.get::<_, String>(10)?.into(),
                media: r.get(11)?,
                library: r.get::<_, String>(12)?.into(),
                size: r.get(13)?,
                dev: r.get(14)?,
                ino: r.get(15)?,
                revision: r.get(16)?,
            })
        })
        .map_err(db_error)?;
    let candidate = rows.next().transpose().map_err(db_error)?;
    Ok(if rows.next().transpose().map_err(db_error)?.is_none() {
        candidate
    } else {
        None
    })
}

impl AlternateSeed {
    /// Repeat inside the receipt transaction. No filesystem I/O under SQLite.
    pub(super) fn recheck(&self, conn: &rusqlite::Connection) -> Result<bool> {
        if catalog(conn, &self.binding_id, &self.proof.manifest)?.as_ref() != Some(&self.proof) {
            return Ok(false);
        }
        conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM media_files WHERE dev=?1 AND ino=?2)
             AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE dev=?1 AND ino=?2)
             AND EXISTS(SELECT 1 FROM inode_index WHERE path=?3 AND dev=?1 AND ino=?2
                        AND size_bytes=?4 AND nlink=1 AND source_transfer_hash=?5)",
            rusqlite::params![
                self.dev,
                self.ino,
                self.seed_path.to_str(),
                self.size_bytes,
                self.info_hash
            ],
            |r| r.get(0),
        )
        .map_err(db_error)
    }
}

fn hash_ok(h: &str) -> bool {
    h.len() == 40 && h.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'))
}

// Accept a single unambiguous SxxEyy token. No ranges or multi-episode seeds.
fn single_episode(name: &str, season: u32, episode: u32) -> bool {
    let lower = name.to_ascii_lowercase();
    let mut found = false;
    for (start, _) in lower.match_indices('s') {
        if start > 0 && lower.as_bytes()[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let Some((s, rest)) = lower[start + 1..].split_once('e') else {
            continue;
        };
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let (e, tail) = rest.split_at(rest.bytes().take_while(u8::is_ascii_digit).count());
        let digit = |c: char| c.is_ascii_digit();
        if found
            || s.len() > 3
            || e.len() > 4
            || s.parse::<u32>() != Ok(season)
            || e.parse::<u32>() != Ok(episode)
            || tail.starts_with(|c: char| c.is_ascii_alphanumeric())
            || tail
                .trim_start_matches([' ', '.', '_', '+', '-'])
                .strip_prefix('e')
                .is_some_and(|s| s.starts_with(digit))
            || tail
                .trim_start()
                .strip_prefix(['-', '+'])
                .is_some_and(|s| s.trim_start().starts_with(digit))
        {
            return false;
        }
        found = true;
    }
    found
}

fn download_path(t: &TransferInfo, f: &TransferFile, size: u64) -> Option<PathBuf> {
    if !hash_ok(&t.info_hash)
        || t.id != t.info_hash
        || t.state != TransferState::Seeding
        || t.progress != 1.0
        || t.amount_left != Some(0)
        || t.total_bytes < size
        || f.size_bytes != size
        || f.progress != 1.0
        || f.priority == TransferFilePriority::DoNotDownload
        || !t.save_path.is_absolute()
        || t.save_path.parent().is_none()
    {
        return None;
    }
    let path = t.save_path.join(&f.path);
    let rel = path.strip_prefix(&t.save_path).ok()?;
    if rel.components().any(|c| !matches!(c, Component::Normal(_)))
        || is_restricted_catalog_path(&path)
    {
        return None;
    }
    Some(path)
}

struct Observation {
    binding_id: String,
    instance: String,
    seed_root: PathBuf,
    seed: PathBuf,
    primary_root: PathBuf,
    primary: PathBuf,
    proof: Catalog,
}

impl Observation {
    fn inspect(self) -> Option<AlternateSeed> {
        let c = self.proof;
        let name = self.seed.file_name()?;
        let rel = self.seed.strip_prefix(&self.seed_root).ok()?.to_str()?;
        if !c.root.is_absolute()
            || c.root.parent().is_none()
            || !c.library.starts_with(&c.root)
            || is_restricted_catalog_path(&c.library)
            || c.library == self.primary
            || self.primary.file_name()? != name
            || c.library.file_name()? != name
            || !self.primary.ends_with(&c.primary_relative)
            || c.primary_relative.is_absolute()
            || !single_episode(name.to_str()?, c.season, c.episode)
            || !single_episode(&c.title, c.season, c.episode)
        {
            return None;
        }
        let read = |file: &Path, root: &PathBuf| {
            if file.canonicalize().ok()? != file {
                return None;
            }
            StorageEngine::catalog_source_identity(file, std::slice::from_ref(root)).ok()
        };
        let seed = read(&self.seed, &self.seed_root)?;
        let primary = read(&self.primary, &self.primary_root)?;
        let library = read(&c.library, &c.root)?;
        if seed.dev == 0
            || seed.ino == 0
            || seed.nlink != 1
            || seed.size_bytes != c.size
            || (seed.dev, seed.ino) == (c.dev, c.ino)
            || primary != library
            || primary.nlink != 2
            || (primary.dev, primary.ino, primary.size_bytes) != (c.dev, c.ino, c.size)
        {
            return None;
        }
        Some(AlternateSeed {
            binding_id: self.binding_id,
            info_hash: c.hash.clone(),
            catalog_item_id: c.item.clone(),
            node_id: c.node.clone(),
            media_file_id: c.media.clone(),
            primary_hash: c.primary_hash.clone(),
            instance_id: self.instance,
            file_index: 0,
            relative_path: rel.to_owned(),
            seed_path: self.seed,
            size_bytes: c.size,
            dev: seed.dev,
            ino: seed.ino,
            primary_file_index: c.primary_index,
            primary_dev: c.dev,
            primary_ino: c.ino,
            proof: c,
        })
    }
}

async fn candidates(db: &Database) -> Result<Vec<(String, Catalog)>> {
    let Some(plan) = monarr_clients::retained::current()? else {
        return Ok(vec![]);
    };
    db.with_conn_background(move |conn| {
        let tx = conn.transaction().map_err(db_error)?;
        let mut out = Vec::new();
        for row in plan
            .records
            .iter()
            .filter(|r| r.slot_count == 0)
            .take(MAX_REVIEW)
        {
            let Some(c) = catalog(&tx, &row.binding_id, &plan.digest)? else {
                continue;
            };
            if row.info_hash == c.hash
                && row.catalog_item_id == c.item
                && plan.records.iter().any(|p| {
                    p.binding_id == c.primary_binding
                        && p.info_hash == c.primary_hash
                        && p.catalog_item_id == c.item
                        && p.slot_count > 0
                })
            {
                out.push((row.binding_id.clone(), c));
            }
        }
        Ok(out)
    })
    .await
}

/// Limit client hydration to potential pairs from the pinned ledger.
pub(super) async fn alternate_hashes(db: &Database) -> Result<Vec<String>> {
    let mut hashes: Vec<_> = candidates(db)
        .await?
        .into_iter()
        .flat_map(|(_, c)| [c.hash, c.primary_hash])
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    Ok(hashes)
}

/// The caller checks freshness and the pinned client generation and supplies
/// hydrated files. Reject ambiguous fleets, duplicate hashes and partial rows.
pub(super) async fn review_alternates(
    db: &Database,
    transfers: &[TransferInfo],
) -> Result<Vec<AlternateSeed>> {
    review(db, transfers, candidates(db).await?).await
}

async fn review(
    db: &Database,
    transfers: &[TransferInfo],
    candidates: Vec<(String, Catalog)>,
) -> Result<Vec<AlternateSeed>> {
    let Some(first) = transfers.first() else {
        return Ok(vec![]);
    };
    let mut live = HashMap::new();
    for t in transfers {
        if t.backend != TransferBackendKind::Qbittorrent
            || t.instance_id.trim().is_empty()
            || t.instance_id != first.instance_id
            || live.insert(t.info_hash.to_ascii_lowercase(), t).is_some()
        {
            return Ok(vec![]);
        }
    }
    let mut observations = Vec::new();
    for (binding_id, c) in candidates {
        if [&binding_id, &c.item, &c.node, &c.media, &c.primary_binding]
            .iter()
            .any(|id| id.trim().is_empty())
        {
            continue;
        }
        let (Some(a), Some(p)) = (live.get(&c.hash), live.get(&c.primary_hash)) else {
            continue;
        };
        let [f] = a.files.as_slice() else { continue };
        let mut matches = p.files.iter().filter(|g| g.index == c.primary_index);
        let Some(g) = matches.next() else { continue };
        if f.index != 0 || a.total_bytes != c.size || matches.next().is_some() {
            continue;
        }
        let (Some(seed), Some(primary)) =
            (download_path(a, f, c.size), download_path(p, g, c.size))
        else {
            continue;
        };
        observations.push(Observation {
            binding_id,
            instance: a.instance_id.clone(),
            seed_root: a.save_path.clone(),
            seed,
            primary_root: p.save_path.clone(),
            primary,
            proof: c,
        });
    }
    if observations.is_empty() {
        return Ok(vec![]);
    }
    let checked: Vec<_> = tokio::task::spawn_blocking(move || {
        observations
            .into_iter()
            .filter_map(Observation::inspect)
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| MonarrError::Internal("alternate seed review interrupted".into()))?;
    db.with_conn_background(move |conn| {
        let tx = conn.transaction().map_err(db_error)?;
        let mut decisions = Vec::new();
        for seed in checked {
            if seed.recheck(&tx)? {
                decisions.push(seed);
            }
        }
        Ok(decisions)
    })
    .await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn only_single_episode_tokens_are_eligible() {
        assert!(single_episode("Show.s03e05.1080p.mkv", 3, 5));
        for name in [
            "S03E05E06",
            "S03E05-06",
            "S03E05.E06",
            "S03E05.S03E06",
            "S05E03",
            "Season.3",
        ] {
            assert!(!single_episode(name, 3, 5), "{name}");
        }
    }

    #[tokio::test]
    async fn distinct_seeds_require_a_stable_unique_published_source() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let downloads = root.join("downloads");
        let library = root.join("library");
        let name = "Show.S03E05.mkv";
        let loose = downloads.join(name);
        let primary = downloads.join("pack").join(name);
        let published = library.join(name);
        fs::create_dir_all(downloads.join("pack"))?;
        fs::create_dir(&library)?;
        fs::write(&loose, b"episode")?;
        fs::write(&primary, b"episode")?;
        fs::hard_link(&primary, &published)?;
        let row = |ch: &str, path: PathBuf, index: usize| TransferInfo {
            info_hash: ch.repeat(40),
            id: ch.repeat(40),
            instance_id: "qbit".into(),
            state: TransferState::Seeding,
            amount_left: Some(0),
            progress: 1.0,
            total_bytes: 7,
            save_path: downloads.clone(),
            files: vec![TransferFile {
                path,
                index,
                progress: 1.0,
                size_bytes: 7,
                verified_bytes: 7,
                ..Default::default()
            }],
            ..Default::default()
        };
        let transfers = [row("a", name.into(), 0), row("b", primary, 4)];
        let db = Database::open_in_memory()?;
        let proof=db.with_conn(move|conn|{
            conn.execute_batch(r#"
                INSERT INTO kv_settings VALUES ('bt.retained.v1','{"manifest_sha256":"test"}','1');
                INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                    VALUES ('item','tv','Show','placeholder','1','1');
                INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,title,index_number,secondary_index,
                    parent_node_id,created_at,updated_at) VALUES
                    ('season','item','season','Season',3,NULL,NULL,'1','1'),
                    ('episode','item','episode','Episode',3,5,'season','1','1');
                INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,
                    release_title,state,hnr_protected,created_at,updated_at) VALUES
                    ('single','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','item','["episode"]','Show.S03E05','seeding',1,'1','1'),
                    ('season','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','item','["episode"]','Show.S03','seeding',1,'1','1');
                INSERT INTO transfer_resolution_holds VALUES ('binding','single','held'),
                    ('binding','season','held'),('slot','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:4','held');
            "#).map_err(db_error)?;
            conn.execute("UPDATE catalog_items SET root_path=?1",[library.to_str()]).map_err(db_error)?;
            let a=loose.metadata()?;
            let p=published.metadata()?;
            conn.execute("INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,source_transfer_hash,modified_at)
                       SELECT ?1,?2,?3,1,7,info_hash,'1' FROM transfer_bindings WHERE id='single'",
                       rusqlite::params![loose.to_str(),a.dev(),a.ino()]).map_err(db_error)?;
            conn.execute("INSERT INTO media_files(id,catalog_item_id,path,dev,ino,size_bytes,source_info_hash,imported_at)
                       SELECT 'media','item',?1,?2,?3,7,info_hash,'1' FROM transfer_bindings WHERE id='season'",
                       rusqlite::params![published.to_str(),p.dev(),p.ino()]).map_err(db_error)?;
            conn.execute_batch(r#"
                INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
                    VALUES ('media','["episode"]','1');
                INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,catalog_item_id,
                    catalog_node_id,media_file_id,dev,ino,match_source,confidence,updated_at,binding_id)
                    SELECT source_info_hash,4,'Show.S03E05.mkv',7,'item','episode','media',dev,ino,'metainfo_slot',1,'1','season'
                    FROM media_files;"#).map_err(db_error)?;
            assert!(catalog(conn,"single","changed")?.is_none());
            Ok(catalog(conn,"single","test")?.unwrap())
        }).await?;
        let candidates = || vec![("single".into(), proof.clone())];
        let mut decisions = review(&db, &transfers, candidates()).await?;
        assert_eq!(decisions.len(), 1);
        let receipt = decisions.pop().unwrap();
        assert_eq!(receipt.media_file_id, "media");
        assert_eq!(receipt.primary_hash, transfers[1].info_hash);
        assert_ne!(receipt.ino, receipt.primary_ino);
        let mut changed = transfers.clone();
        changed[0].instance_id = "another".into();
        assert!(review(&db, &changed, candidates()).await?.is_empty());
        changed = transfers.clone();
        changed[0].files[0].priority = TransferFilePriority::DoNotDownload;
        assert!(review(&db, &changed, candidates()).await?.is_empty());
        let mut outside = candidates();
        outside[0].1.root = root.join("another");
        assert!(review(&db, &transfers, outside).await?.is_empty());
        let seed = downloads.join(name);
        fs::rename(&seed, downloads.join("original"))?;
        fs::write(&seed, b"episode")?;
        assert!(review(&db, &transfers, candidates()).await?.is_empty());
        db.with_conn(move |conn| {
            assert!(conn
                .query_row(
                    "SELECT (SELECT count(*) FROM transfer_resolution_holds)=3
                 AND (SELECT count(*) FROM transfer_file_bindings)=1
                 AND NOT EXISTS(SELECT 1 FROM torrent_attempts)",
                    [],
                    |r| r.get::<_, bool>(0)
                )
                .map_err(db_error)?);
            conn.execute("UPDATE media_files SET superseded=1", [])
                .map_err(db_error)?;
            assert!(!receipt.recheck(conn)?);
            Ok(())
        })
        .await
    }
}
