//! Optional display-only index of previously audited files. Only the operator
//! can install and pin the record set. It is never a source of DB revisions,
//! playback permissions, client edits or trust for a later inventory pass.
use super::*;
use crate::catalog::RestrictedInodeScope;
use std::path::Path;
use tokio::sync::OnceCell;

const INDEX: &str = "/run/monarr-verified.bin";
const MAX: u64 = 32 * 1024 * 1024;
const WIDTH: usize = 80;

pub(super) struct Inventory(HashMap<[u8; 32], (i64, i64, [u8; 32])>);

fn parse(data: &[u8], pin: &str) -> Option<Inventory> {
    let digest = ring::digest::digest(&SHA256, data);
    let actual = digest
        .as_ref()
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    let (rows, rest) = data.as_chunks::<WIDTH>();
    if pin != actual || rows.is_empty() || !rest.is_empty() {
        return None;
    }
    let mut index = HashMap::new();
    for row in rows {
        let key = row[..32].try_into().ok()?;
        let c = i64::from_be_bytes(row[32..40].try_into().ok()?);
        let m = i64::from_be_bytes(row[40..48].try_into().ok()?);
        let sha = row[48..].try_into().ok()?;
        if c <= 0
            || c % 1_000_000_000 == 0
            || sha == [0; 32]
            || index.insert(key, (c, m, sha)).is_some()
        {
            return None;
        }
    }
    Some(Inventory(index))
}

pub(super) async fn configured() -> Option<Arc<Inventory>> {
    static CACHE: OnceCell<Option<Arc<Inventory>>> = OnceCell::const_new();
    CACHE
        .get_or_init(|| async {
            let pin = std::env::var("MONARR_VERIFIED_INVENTORY_SHA256").ok()?;
            let output = tokio::task::spawn_blocking(move || {
                let meta = std::fs::symlink_metadata(INDEX).ok()?;
                if !meta.is_file() || meta.len() > MAX {
                    return None;
                }
                let mut data = Vec::new();
                File::open(INDEX)
                    .ok()?
                    .take(MAX + 1)
                    .read_to_end(&mut data)
                    .ok()?;
                if data.len() as u64 != meta.len() {
                    return None;
                }
                parse(&data, &pin).map(Arc::new)
            })
            .await
            .ok()
            .flatten();
            if output.is_none() {
                tracing::warn!("Ignoring missing or invalid verification badge inventory");
            }
            output
        })
        .await
        .clone()
}

// Same encoding as scripts/export_verified_inventory.py. The path, root and
// catalog IDs never leave the private ledger as clear text.
fn key(file: &MediaFileEntry, root: &str) -> Option<[u8; 32]> {
    let mut digest = Context::new(&SHA256);
    let identity = format!("{}:{}:{}", file.dev, file.ino, file.size_bytes);
    for value in [
        file.id.as_str(),
        file.catalog_item_id.as_str(),
        root,
        file.path.to_str()?,
        identity.as_str(),
    ] {
        if value.is_empty() || value.contains('\0') {
            return None;
        }
        digest.update(value.as_bytes());
        digest.update(&[0]);
    }
    digest.finish().as_ref().try_into().ok()
}

type Match = (MediaFileEntry, [u8; 32]);

async fn candidates(db: &Database, ids: Vec<String>, index: Arc<Inventory>) -> Result<Vec<Match>> {
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare_cached(
                "SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,f.dev,f.ino,f.quality_label,
                    f.score,f.source_info_hash,f.imported_at,c.root_path
             FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
             WHERE f.id=?1 AND f.superseded=0 AND c.kind IN ('tv','movie')
               AND NOT monarr_restricted_kind(c.kind)
               AND NOT EXISTS(SELECT 1 FROM media_file_revisions r WHERE r.media_file_id=f.id)",
            )
            .map_err(db_error)?;
        // A verified TV consolidation archives the exact set of file IDs
        // from each previous location. The old tuple may still be in the
        // pinned display inventory. Never accept a generic path alias.
        let mut previous = conn
            .prepare_cached(
                "SELECT l.alias_id,l.root_path FROM tv_series_locations l
             JOIN catalog_items c ON c.id=l.catalog_item_id AND c.kind='tv'
             WHERE l.catalog_item_id=?1
             AND (l.root_path=?2 OR instr(?2,l.root_path||'/')=1)
             AND EXISTS(SELECT 1 FROM json_each(l.source_json,'$.files') j
                        WHERE j.type='text' AND j.value=?3)",
            )
            .map_err(db_error)?;
        let mut output = Vec::new();
        let mut scope = None;
        for id in ids {
            let Some((raw, root)) = stmt
                .query_row([id], |r| {
                    Ok((map_raw_media_file(r)?, r.get::<_, String>(10)?))
                })
                .optional()
                .map_err(db_error)?
            else {
                continue;
            };
            let file = build_media_file(raw);
            let mut proof = key(&file, &root).filter(|k| {
                index.0.contains_key(k)
                    && Path::new(&root).is_absolute()
                    && file.path.starts_with(&root)
            });
            if proof.is_none() {
                let mut aliases = previous
                    .query(params![
                        file.catalog_item_id,
                        file.path.to_string_lossy(),
                        file.id
                    ])
                    .map_err(db_error)?;
                while let Some(row) = aliases.next().map_err(db_error)? {
                    let root: String = row.get(1).map_err(db_error)?;
                    if !Path::new(&root).is_absolute() || !file.path.starts_with(&root) {
                        continue;
                    }
                    let mut archived = file.clone();
                    archived.catalog_item_id = row.get(0).map_err(db_error)?;
                    proof = key(&archived, &root).filter(|k| index.0.contains_key(k));
                    if proof.is_some() {
                        break;
                    }
                }
            }
            let Some(k) = proof else { continue };
            if scope.is_none() {
                scope = Some(RestrictedInodeScope::load(conn)?);
            }
            if scope.as_ref().is_some_and(|s| {
                !s.is_restricted(
                    &file.path.to_string_lossy(),
                    file.dev as i64,
                    file.ino as i64,
                )
            }) {
                output.push((file, k));
            }
        }
        Ok(output)
    })
    .await
}

pub(super) async fn extend(
    db: &Database,
    ids: &[String],
    out: &mut HashMap<String, MediaFileEntry>,
    index: Arc<Inventory>,
) -> Result<()> {
    for page in ids.chunks(100) {
        let missing: Vec<_> = page
            .iter()
            .filter(|id| !out.contains_key(*id))
            .cloned()
            .collect();
        if missing.is_empty() {
            continue;
        }
        let rows = candidates(db, missing, index.clone()).await?;
        if rows.is_empty() {
            continue;
        }
        let records = index.clone();
        let checked = run_byte_verify_blocking(badge_admission(), false, move |cancelled| {
            let mut checked = HashMap::new();
            for (file, k) in rows {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                let (c, m, sha) = records.0[&k];
                let token = format!(
                    "{}:{}:{}:{}:{}:{}:{}",
                    file.dev,
                    file.ino,
                    file.size_bytes,
                    c.div_euclid(1_000_000_000),
                    c.rem_euclid(1_000_000_000),
                    m.div_euclid(1_000_000_000),
                    m.rem_euclid(1_000_000_000)
                );
                let evidence = Revision {
                    digest: sha.to_vec(),
                    token,
                };
                if file.path.canonicalize().is_ok_and(|p| p == file.path)
                    && matches!(
                        observe_cancellable(&file, cancelled, Check::Badge(&evidence), None),
                        Some(Observation::Present(..))
                    )
                {
                    checked.insert(file.id, k);
                }
            }
            checked
        })
        .await?;
        if checked.is_empty() {
            continue;
        }
        // Recheck ownership, visibility and absence of a competing native
        // revision after leaving the blocking file worker.
        for (file, k) in candidates(db, checked.keys().cloned().collect(), index.clone()).await? {
            if checked.get(&file.id) == Some(&k) {
                out.insert(file.id.clone(), file);
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn archived_match_is_display_only_and_loses_to_drift_or_a_native_revision() -> Result<()> {
    use monarr_core::{CatalogItem, MediaKind};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let db = Database::open(&root.join("catalog.db"))?;
    let now = chrono::Utc::now();
    let owner = CatalogItem {
        id: "old".into(),
        kind: MediaKind::Movie,
        title: "Archive".into(),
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
    let path = root.join("old.mkv");
    fs::write(&path, b"sample")?;
    let meta = fs::metadata(&path)?;
    let f = MediaFileEntry::discovered(&owner.id, path.clone(), &meta);
    let ids = vec![f.id.clone()];
    let k = key(&f, owner.root_path.to_str().unwrap()).unwrap();
    db.register_discovered_media(&[owner], vec![f.clone()])
        .await?;
    let mut data = k.to_vec();
    data.extend((meta.ctime() * 1_000_000_000 + meta.ctime_nsec()).to_be_bytes());
    data.extend((meta.mtime() * 1_000_000_000 + meta.mtime_nsec()).to_be_bytes());
    data.extend(ring::digest::digest(&SHA256, b"sample").as_ref());
    let pin = Revision {
        digest: ring::digest::digest(&SHA256, &data).as_ref().to_vec(),
        token: String::new(),
    }
    .sha256();
    assert!(parse(&data, "bad").is_none());
    let index = Arc::new(parse(&data, &pin).unwrap());
    let mut output = HashMap::new();
    extend(&db, &ids, &mut output, index.clone()).await?;
    assert!(output.is_empty(), "native baseline wins");
    db.with_conn(|conn| {
        conn.execute("DELETE FROM media_file_revisions", [])
            .map_err(db_error)?;
        Ok(())
    })
    .await?;
    test_hooks::measure(&path);
    assert_eq!(candidates(&db, ids.clone(), index.clone()).await?.len(), 1);
    extend(&db, &ids, &mut output, index.clone()).await?;
    assert!(f.is_monarr_verified(&output));
    assert!(db.monarr_revision_badges(&ids).await?.is_empty());
    assert!(db.open_verified_media_file(&f.id).await?.is_none());
    // Even with a matching path, only the exact archived membership
    // preserves a label, and the display row names the current owner.
    let prior_root = root.clone();
    db.with_conn(move |c|{
        c.execute("INSERT INTO catalog_items(id,kind,title,root_path,metadata_json,created_at,updated_at)
            VALUES('canonical','tv','Archive','/tv/canonical','{}',datetime('now'),datetime('now'))",[]).map_err(db_error)?;
        c.execute_batch("UPDATE media_files SET catalog_item_id='canonical' WHERE catalog_item_id='old';
            DELETE FROM catalog_items WHERE id='old'").map_err(db_error)?;
        c.execute("INSERT INTO tv_series_locations(alias_id,catalog_item_id,root_path,source_json,consolidated_at)
             VALUES('old','canonical',?1,'{}',datetime('now'))",[prior_root.to_string_lossy()]).map_err(db_error)?;
        Ok(())
    }).await?;
    output.clear();
    extend(&db, &ids, &mut output, index.clone()).await?;
    assert!(output.is_empty());
    db.with_conn(|c|{
        c.execute("UPDATE tv_series_locations SET source_json=json_object('files',(SELECT json_group_array(id) FROM media_files))",[]).map_err(db_error)?;
        Ok(())
    }).await?;
    extend(&db, &ids, &mut output, index.clone()).await?;
    assert_eq!(output[&f.id].catalog_item_id, "canonical");
    assert!(db.monarr_revision_badges(&ids).await?.is_empty());
    assert!(db.open_verified_media_file(&f.id).await?.is_none());
    fs::write(&path, b"change")?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(meta.modified()?)?;
    output.clear();
    extend(&db, &ids, &mut output, index).await?;
    assert!(output.is_empty());
    assert_eq!(test_hooks::measure(&path), 0);
    Ok(())
}
