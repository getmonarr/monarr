//! Unidentified release folders are not provider aliases. Only collect matching
//! service-tagged packs with corroborating individual episode files in one
//! library directory. No provider metadata, episode ordering or links inferred.
use super::tv_consolidation::{combine, eligible, safe_path};
use rusqlite::{params, Connection};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

pub type ReleaseParser = fn(&str) -> Option<(String, String, u32, Option<u32>)>;

struct Pack {
    id: String,
    established: bool,
    has_mirrors: bool,
    season: u32,
    single: Option<u32>,
    files: usize,
}

fn check_files(
    c: &Connection,
    parse: ReleaseParser,
    pack: &mut Pack,
    root: &Path,
    title: &str,
    service: &str,
) -> rusqlite::Result<bool> {
    let mut q = c.prepare_cached(
        "SELECT f.path,f.dev,f.ino,f.size_bytes,f.superseded,f.source_info_hash IS NOT NULL
      FROM media_files f WHERE f.catalog_item_id=?1",
    )?;
    let mut rows = q.query([&pack.id])?;
    let mut numbered = HashSet::new();
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        let path = Path::new(&name);
        if !safe_path(path) || r.get::<_, i32>(4)? != 0 || r.get::<_, bool>(5)? {
            return Ok(false);
        }
        let Some(leaf) = path.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        if !path.starts_with(root)
            && (!pack.established
                || !c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tv_series_locations
             WHERE catalog_item_id=?1 AND (root_path=?2 OR instr(?2,root_path||'/')=1))",
                    params![pack.id, name],
                    |r| r.get::<_, bool>(0),
                )?)
        {
            return Ok(false);
        }
        if let Some((_, s, season, Some(episode))) = parse(leaf).filter(|(t, ..)| t == title) {
            if s != service
                || (path.starts_with(root)
                    && (season != pack.season || pack.single.is_some_and(|ep| ep != episode)))
            {
                return Ok(false);
            }
            numbered.insert((season, episode));
            pack.files += 1;
            continue;
        }
        // An existing, independently cataloged hardlink may be alongside
        // the release. Never transfer an unrelated path or treat it as an
        // episode. Only the untouched owner may have such mirrors.
        let (dev, ino, size) = (
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        );
        if dev <= 0
            || ino <= 0
            || size <= 0
            || !c.query_row(
                "SELECT count(DISTINCT f.catalog_item_id)=1
            FROM media_files f JOIN catalog_items o ON f.catalog_item_id=o.id
            WHERE o.id<>?1 AND o.kind='tv' AND o.id LIKE 'sonarr:%' AND f.superseded=0
            AND instr(f.path,o.root_path||'/')=1 AND f.dev=?2 AND f.ino=?3 AND f.size_bytes=?4
            AND substr(f.path,-length(?5)-1)='/'||?5",
                params![pack.id, dev, ino, size, leaf],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(false);
        }
        pack.has_mirrors = true;
    }
    Ok(if pack.single.is_some() {
        pack.files == 1 && !pack.has_mirrors
    } else {
        numbered.len() >= 2
    })
}

pub(super) fn collect(
    c: &Connection,
    protected: &HashSet<String>,
    parse: ReleaseParser,
) -> rusqlite::Result<usize> {
    let mut groups = BTreeMap::<(PathBuf, String, String, bool), Vec<Pack>>::new();
    {
        let mut q=c.prepare_cached("SELECT id,title,root_path,monitored,metadata_json->>'local_release_title'
          FROM catalog_items s WHERE kind='tv' AND id GLOB 'fs:tv:*' AND external_id IS NULL AND bucket_id IS NULL
          AND quality_profile='default' AND year IS NULL AND status='available'
          AND metadata_json->>'source_app'='filesystem'
          AND NOT EXISTS(SELECT 1 FROM json_each(s.metadata_json)
             WHERE key NOT IN ('file_count','size_bytes','source_app','discovered_root','local_release_title'))
          AND NOT EXISTS(SELECT 1 FROM external_ids WHERE catalog_item_id=s.id)
          AND NOT EXISTS(SELECT 1 FROM catalog_nodes WHERE catalog_item_id=s.id)
          AND NOT EXISTS(SELECT 1 FROM tv_series_locations WHERE catalog_item_id=s.id AND s.metadata_json->>'local_release_title' IS NULL)
          ORDER BY s.id")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let root = PathBuf::from(r.get::<_, String>(2)?);
            let Some(leaf) = root.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((title, source, season, single)) = parse(leaf) else {
                continue;
            };
            let Some(dir) = root.parent().filter(|d| safe_path(d)) else {
                continue;
            };
            let label = r.get::<_, String>(1)?;
            let established = r.get::<_, Option<String>>(4)?.is_some_and(|v| v == label);
            if protected.contains(&id)
                || !safe_path(&root)
                || (if established {
                    label != format!("{title} ({source})")
                } else {
                    label != leaf
                        && Some(label.as_str()) != root.file_stem().and_then(|s| s.to_str())
                })
            {
                continue;
            }
            let mut pack = Pack {
                id,
                established,
                has_mirrors: false,
                season,
                single,
                files: 0,
            };
            if check_files(c, parse, &mut pack, &root, &title, &source)? {
                groups
                    .entry((dir.to_owned(), title, source, r.get(3)?))
                    .or_default()
                    .push(pack);
            }
        }
    }
    let mut count = 0;
    for ((_, title, source, _), mut packs) in groups {
        if packs.len() < 2
            || packs
                .iter()
                .filter(|p| p.has_mirrors || p.established)
                .count()
                > 1
        {
            continue;
        }
        packs.sort_by_key(|p| {
            (
                !(p.established || p.has_mirrors),
                p.single.is_some(),
                p.season,
            )
        });
        let (owner, others) = packs.split_first().unwrap();
        if owner.single.is_some() {
            continue;
        }
        let mut changed = false;
        for p in others {
            if p.has_mirrors || p.established || !eligible(c, &p.id, &owner.id, p.single.is_some())?
            {
                continue;
            }
            combine(c, &p.id, &owner.id)?;
            count += 1;
            changed = true;
        }
        if changed {
            c.execute("UPDATE catalog_items SET title=?1, metadata_json=json_set(metadata_json,
                '$.local_release_title',?1,'$.file_count',(SELECT count(*) FROM media_files WHERE catalog_item_id=?2),
                '$.size_bytes',(SELECT sum(size_bytes) FROM media_files WHERE catalog_item_id=?2))
                WHERE id=?2", params![format!("{title} ({source})"),owner.id])?;
        }
    }
    Ok(count)
}
