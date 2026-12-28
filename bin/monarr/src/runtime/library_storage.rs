//! Inventory is a catalog read. It never inspects a download client when the
//! poster wall opens. Only the separate review and background job need seeds.
use super::*;
use monarr_core::StorageResolution;
use monarr_db::rusqlite::{self, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

#[cfg(feature = "guardian")]
mod automation;
#[cfg(feature = "guardian")]
pub(super) mod cleanup;
#[cfg(feature = "guardian")]
mod duplicates;

#[derive(Debug)]
#[cfg_attr(not(feature = "guardian"), allow(dead_code))]
struct Video {
    id: String,
    item: String,
    title: String,
    path: String,
    edition: Option<String>,
    node: Option<String>,
    episode: Option<String>,
    kind: MediaKind,
    bytes: u64,
    inode: (u64, u64),
    hash: Option<String>,
    age_days: Option<i64>,
    px: u32,
    monitored: bool,
    exact: bool,
    superseded: bool,
    // Exact active successor, independent of the optional resolution search feature.
    successor: Option<String>,
    standalone: bool,
    episode_reference: bool,
    duplicate: bool,
    replacement: Option<String>,
    counted: bool,
    recovery_at: Option<String>,
    recovery_state: Option<String>,
    has_keeper_proof: bool,
    checksum: Option<Vec<u8>>,
    has_languages: bool,
}

fn resolution(px: u32) -> String {
    if px == 0 {
        "unknown".into()
    } else {
        format!("{px}p")
    }
}

fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

impl Video {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let path: String = row.get(3)?;
        let kind = if row.get::<_, String>(4)? == "movie" {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        let info = |col| {
            row.get::<_, Option<String>>(col)
                .map(|s| s.and_then(|s| serde_json::from_str::<Value>(&s).ok()))
        };
        let px = monarr_scoring::library_resolution(
            info(5)?.as_ref(),
            &info(6)?.unwrap_or_default(),
            &row.get::<_, String>(7)?,
            Path::new(&path),
        );
        let mut edition = monarr_core::edition::normalize_movie_edition(
            row.get::<_, Option<String>>(8)?.as_deref(),
        );
        if kind == MediaKind::Movie && edition.is_none() {
            edition = Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(monarr_core::edition::movie_release_edition);
        }
        let node: Option<String> = row.get(9)?;
        let episode = row
            .get::<_, Option<i64>>(10)?
            .zip(row.get::<_, Option<i64>>(11)?)
            .filter(|(s, e)| *s >= 0 && *e > 0)
            .map(|(s, e)| format!("S{s:02}E{e:02}"));
        let exact = if kind == MediaKind::Movie {
            row.get::<_, bool>(12)?
        } else {
            node.is_some() && episode.is_some()
        };
        Ok(Self {
            id: row.get(0)?,
            item: row.get(1)?,
            title: row.get(2)?,
            path,
            kind,
            px,
            edition,
            node,
            episode,
            exact,
            bytes: row.get::<_, i64>(13)?.max(0) as u64,
            inode: (row.get::<_, i64>(14)? as u64, row.get::<_, i64>(15)? as u64),
            hash: row.get(16)?,
            age_days: row.get(17)?,
            monitored: row.get(18)?,
            superseded: row.get(19)?,
            successor: None,
            standalone: false,
            episode_reference: row.get(20)?,
            duplicate: false,
            replacement: None,
            counted: true,
            recovery_at: row.get(21)?,
            checksum: row.get(22)?,
            has_languages: row.get(23)?,
            recovery_state: row.get(24)?,
            has_keeper_proof: row.get(25)?,
        })
    }

    fn candidate(&self, target: StorageResolution) -> bool {
        target.is_mismatch(self.px) && self.exact && self.counted && self.bytes > 0
    }
}

// A collection is not a duplicate. Match the same edition or the same exact
// episode ID within a single item. Missing mappings and packs stay visible.
fn group(files: &mut [Video], target: StorageResolution) {
    let mut identities = HashSet::new();
    let mut groups = HashMap::new();
    for (i, file) in files.iter_mut().enumerate() {
        if file.recovery_at.is_some() {
            continue;
        }
        if file.inode.0 != 0 && file.inode.1 != 0 {
            file.counted = identities.insert(file.inode);
        }
        if file.exact {
            groups
                .entry((file.item.clone(), file.edition.clone(), file.node.clone()))
                .or_insert_with(Vec::new)
                .push(i);
        }
    }
    for indices in groups.values().filter(|g| g.len() > 1) {
        if indices.iter().filter(|i| files[**i].counted).count() < 2 {
            continue;
        }
        let active: Vec<_> = indices
            .iter()
            .map(|&i| &files[i])
            .filter(|f| !f.superseded && f.bytes > 0 && f.counted)
            .map(|f| f.id.clone())
            .collect();
        let preferred: Vec<_> = indices
            .iter()
            .map(|i| &files[*i])
            .filter(|f| f.px == target.px() && !f.superseded && f.bytes > 0 && f.counted)
            .map(|f| f.id.clone())
            .collect();
        for &i in indices {
            files[i].duplicate = true;
            if let [id] = active.as_slice() {
                if files[i].superseded && files[i].counted {
                    files[i].successor = Some(id.clone());
                }
            }
            if let [id] = preferred.as_slice() {
                if files[i].candidate(target) {
                    files[i].replacement = Some(id.clone());
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Inventory {
    Summary,
    #[cfg(feature = "guardian")]
    Full,
    #[cfg(feature = "guardian")]
    Replaced,
}

enum InventorySelection {
    All,
    #[cfg(feature = "guardian")]
    Title(String),
    Window(Vec<String>),
}

async fn inventory(
    db: &Database,
    tv: bool,
    movies: bool,
    scope: Inventory,
    target: StorageResolution,
    selection: InventorySelection,
) -> Result<Vec<Video>> {
    let include_retired = scope != Inventory::Summary;
    // Select whole titles so that competing local versions remain visible.
    // This is only an inexpensive filter for the frequent local pass. Guardian
    // proves the exact import, new publication and ownership before deletion.
    #[cfg(feature = "guardian")]
    let local_only = scope == Inventory::Replaced;
    #[cfg(not(feature = "guardian"))]
    let local_only = false;
    let mut files = db.with_conn_background(move |conn| {
        // Keep the window predicate indexable. A nullable OR here makes SQLite
        // walk the whole media_files table for each page.
        let (predicate, bind, read_digest) = match selection {
            InventorySelection::All => ("", None, false),
            #[cfg(feature = "guardian")]
            InventorySelection::Title(id) => ("AND c.id=?5", Some(id), true),
            InventorySelection::Window(ids) => (
                "AND c.id IN (SELECT value FROM json_each(?5))",
                Some(json!(ids).to_string()),
                false,
            ),
        };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT f.id,c.id,c.title,f.path,c.kind,
             CASE WHEN json_valid(d.mediainfo_json) THEN json_object(
                'video_width',json_extract(d.mediainfo_json,'$.video_width'),
                'video_height',json_extract(d.mediainfo_json,'$.video_height')) END,
             d.quality_json,f.quality_label,d.edition,n.id,n.index_number,n.secondary_index,
             (d.media_file_id IS NULL OR d.node_ids_json='[]'),f.size_bytes,f.dev,f.ino,f.source_info_hash,
             CAST(max(0,julianday('now')-julianday(f.imported_at)) AS INTEGER),
             (c.monitored=1 AND c.status NOT IN ('unmonitored','retired') AND coalesce(n.monitored,1)=1),
             f.superseded,
             CASE WHEN json_valid(n.domain_meta_json) THEN
               coalesce(json_extract(n.domain_meta_json,'$.episode_file_id')=f.id,0)
               OR coalesce(json_extract(n.domain_meta_json,'$.dated_tv_file_id')=f.id,0)
             ELSE 0 END,
             CASE WHEN recovery.key IS NOT NULL THEN coalesce(json_extract(recovery.value_json,'$.at'),'') END,
             CASE WHEN ?6 THEN (SELECT sha256 FROM media_file_revisions WHERE media_file_id=f.id) END,
             coalesce(d.languages_json,'[]') <> '[]',json_extract(recovery.value_json,'$.state'),
             json_type(recovery.value_json,'$.keeper') IS 'object'
             FROM catalog_items c JOIN media_files f ON c.id=f.catalog_item_id
             LEFT JOIN media_file_details d ON d.media_file_id=f.id
             LEFT JOIN kv_settings recovery ON recovery.key='library.duplicates.v1.'||f.id
               AND json_extract(recovery.value_json,'$.item_id')=c.id
               AND json_extract(recovery.value_json,'$.state') IN ('recycled','pending','restoring','delete_pending')
             LEFT JOIN catalog_nodes n ON n.catalog_item_id=c.id AND c.kind='tv'
                AND n.node_kind IN ('episode','special') AND n.id=CASE WHEN json_valid(d.node_ids_json)
                  THEN CASE WHEN json_type(d.node_ids_json)='array' AND json_array_length(d.node_ids_json)=1
                    AND json_type(d.node_ids_json,'$[0]')='text' THEN json_extract(d.node_ids_json,'$[0]') END END
             WHERE ((?1 AND c.kind='tv') OR (?2 AND c.kind='movie')) AND NOT monarr_restricted_kind(c.kind)
               {predicate}
               AND (NOT ?3 OR recovery.key IS NULL)
               AND (NOT ?4 OR c.id IN (
                    SELECT o.catalog_item_id FROM media_files o
                    JOIN import_effects v ON v.media_file_id=o.id
                    WHERE o.superseded=1 AND o.source_info_hash IS NULL AND v.hardlinked=0))
               AND (?3 OR recovery.key IS NOT NULL OR f.superseded=0 OR (f.superseded=1 AND f.source_info_hash IS NOT NULL
                    AND EXISTS (SELECT 1 FROM transfer_bindings b WHERE b.info_hash=f.source_info_hash
                                 AND b.catalog_item_id=c.id AND b.state='seeding')))
             ORDER BY c.id,f.superseded,f.id")).map_err(db_err)?;
        let rows = stmt.query_map(params![tv,movies,include_retired,local_only,bind,read_digest], Video::from_row).map_err(db_err)?;
        rows.filter_map(|row| match row {
            Ok(f) if monarr_core::is_restricted_catalog_path(Path::new(&f.path)) => None,
            other => Some(other.map_err(db_err))
        }).collect::<Result<Vec<_>>>()
    }).await?;
    // Retired mappings can outlive their paths. The storage review includes
    // surviving originals even when their old torrent has disappeared.
    if include_retired {
        files = tokio::task::spawn_blocking(move || {
            files.retain_mut(|f| {
                if !f.superseded {
                    return true;
                }
                let path = Path::new(&f.path);
                match std::fs::symlink_metadata(path) {
                    Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                    Ok(meta) => {
                        f.standalone = meta.is_file()
                            && monarr_storage::StorageEngine::inspect_file(path).is_ok_and(|id| {
                                id.ino != 0
                                    && id.nlink == 1
                                    && (id.dev, id.ino) == f.inode
                                    && id.size_bytes == f.bytes
                            });
                        true
                    }
                }
            });
            files
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    }
    group(&mut files, target);
    Ok(files)
}

#[derive(Default)]
struct Summary {
    resolutions: BTreeSet<u32>,
    off_target: usize,
    duplicates: usize,
    groups: HashSet<(Option<String>, Option<String>)>,
    recycled: usize,
    potential: u64,
    total_bytes: u64,
    file_count: usize,
}

fn summary(files: &[Video], target: StorageResolution) -> Value {
    let mut items = BTreeMap::new();
    let mut off_target = 0;
    for f in files {
        let s = items.entry(&f.item).or_insert_with(Summary::default);
        if f.recovery_at.is_some() {
            s.recycled += 1;
            continue;
        }
        s.resolutions.insert(f.px);
        if f.counted {
            s.total_bytes = s.total_bytes.saturating_add(f.bytes);
            s.file_count += 1;
        }
        if target.is_mismatch(f.px) && f.counted {
            s.off_target += 1;
            off_target += 1;
        }
        if f.duplicate && f.counted {
            s.duplicates += 1;
            s.groups.insert((f.node.clone(), f.edition.clone()));
        }
        if f.replacement.is_some() {
            s.potential = s.potential.saturating_add(f.bytes);
        }
    }
    let items: Vec<_> = items
        .into_iter()
        .map(|(id, s)| {
            let resolutions: Vec<_> = s.resolutions.into_iter().map(resolution).collect();
            let label = match resolutions.as_slice() {
                [] => "unknown",
                [one] => one.as_str(),
                _ => "mixed",
            };
            json!({"item_id":id,"resolution":label,"resolutions":resolutions,
            "duplicate_groups":s.groups.len(),"recycled_count":s.recycled,
            "duplicate_count":s.duplicates,"potential_bytes":s.potential,"off_target_count":s.off_target,
            "total_bytes":s.total_bytes,"file_count":s.file_count})
        })
        .collect();
    json!({"items":items,"target_resolution":target,"off_target_count":off_target})
}

impl MonarrRuntime {
    async fn video_inventory(
        &self,
        scope: Inventory,
        target: StorageResolution,
    ) -> Result<Vec<Video>> {
        self.gate_media_kind(None)?;
        inventory(
            &self.db,
            self.registry.is_enabled_sync(ModuleId::MediaTv),
            self.registry.is_enabled_sync(ModuleId::MediaMovies),
            scope,
            target,
            InventorySelection::All,
        )
        .await
    }

    #[cfg(feature = "guardian")]
    async fn catalog_videos(
        &self,
        target: StorageResolution,
        item: Option<String>,
    ) -> Result<Vec<Video>> {
        self.gate_media_kind(None)?;
        inventory(
            &self.db,
            self.registry.is_enabled_sync(ModuleId::MediaTv),
            self.registry.is_enabled_sync(ModuleId::MediaMovies),
            Inventory::Summary,
            target,
            item.map_or(InventorySelection::All, InventorySelection::Title),
        )
        .await
    }

    pub(super) async fn video_quality_summary(&self, window: Option<Vec<String>>) -> Result<Value> {
        #[cfg(feature = "guardian")]
        let target = monarr_guardian::StoragePolicy::load(&self.db)
            .await?
            .target_resolution;
        #[cfg(not(feature = "guardian"))]
        let target = StorageResolution::default();
        let files = match window {
            None => self.video_inventory(Inventory::Summary, target).await?,
            Some(ids) => {
                self.gate_media_kind(None)?;
                inventory(
                    &self.db,
                    self.registry.is_enabled_sync(ModuleId::MediaTv),
                    self.registry.is_enabled_sync(ModuleId::MediaMovies),
                    Inventory::Summary,
                    target,
                    InventorySelection::Window(ids),
                )
                .await?
            }
        };
        let mut report = summary(&files, target);
        report["duplicate_review"] = json!(cfg!(feature = "guardian"));
        Ok(report)
    }
}

#[cfg(all(
    test,
    unix,
    feature = "guardian",
    feature = "media-tv",
    feature = "media-movies"
))]
mod tests {
    use super::*;
    use monarr_guardian::STORAGE_POLICY_KEY;

    #[tokio::test]
    async fn library_storage_groups_exact_episodes_and_editions_and_binds_the_preview() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.path().to_owned();
        cfg.general.db_path = Some(tmp.path().join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = true;
        cfg.modules.bt_external = false;
        let rt = MonarrRuntime::build_for_inspection(cfg).await?;
        rt.db.with_conn(|c| c.execute_batch(r#"
            INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES
              ('tv1','tv','Test series','/tv','1','1'), ('m1','movie','Movie','/movies','1','1');
            INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,created_at,updated_at) VALUES
              ('ep1','tv1','episode',1,1,'One','1','1'), ('ep2','tv1','episode',1,2,'Two','1','1');
            INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,quality_label) VALUES
              ('a','tv1','/tv/a.720p.mkv',10,1,1,'2020-01-01',''),
              ('b','tv1','/tv/b.mkv',20,1,2,'2020-01-01','WEB-1080p'),
              ('c','tv1','/tv/c.mkv',30,1,3,'2020-01-01','WEB-1080p'),
              ('d','m1','/movies/movie.mkv',10,1,4,'2020-01-01','720p'),
              ('e','m1','/movies/movie.extended.mkv',30,1,5,'2020-01-01','1080p'),
              ('f','tv1','/tv/alias.mkv',20,1,2,'2020-01-01','WEB-1080p');
            INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at) VALUES
              ('a','["ep1"]','1'), ('b','["ep2"]','1'), ('c','["ep1","ep2"]','1'), ('f','["ep2"]','1');
        "#).map_err(db_err)).await?;
        let first = rt.library_quality().await?;
        assert_eq!(first["target_resolution"], 720);
        assert_eq!(first["off_target_count"], 3);
        assert_eq!(first["items"][0]["duplicate_count"], 0);
        assert_eq!(first["items"][0]["total_bytes"], 40);
        assert_eq!(first["items"][0]["file_count"], 2);
        assert_eq!(first["items"][1]["resolution"], "mixed");
        assert_eq!(first["items"][1]["duplicate_count"], 0);
        assert_eq!(first["items"][1]["total_bytes"], 60);
        assert_eq!(first["items"][1]["file_count"], 3);
        let tv_only = rt.library_window_quality(vec!["tv1".into()]).await?;
        assert_eq!(tv_only["items"], json!([first["items"][1]]));
        let absent = rt.library_window_quality(vec!["missing".into()]).await?;
        assert_eq!(absent["items"], json!([]));
        assert!(rt.db.catalog_window_artwork(&["tv1"]).await?.is_empty());
        assert!(rt.db.plex_window_items(&["tv1"]).await?.is_empty());
        rt.db.with_conn(|c| c.execute("UPDATE media_file_details SET node_ids_json='[\"ep1\"]' WHERE media_file_id='c'",[]).map_err(db_err)).await?;
        rt.db.with_conn(|c| c.execute(r#"UPDATE catalog_nodes SET domain_meta_json='{"episode_file_id":"c"}' WHERE id='ep1'"#,[]).map_err(db_err)).await?;
        // The new receipt arrives after the catalog snapshot. Only the
        // next inventory can report the choice, consistently on both rows.
        let mut rows = rt
            .video_inventory(Inventory::Full, StorageResolution::default())
            .await?;
        let incoming = HashMap::from([("ep1".to_owned(), "a".to_owned())]);
        assert!(automation::snapshot_preferences(&rows, &incoming).is_empty());
        for file in &mut rows {
            file.episode_reference = file.id == "a";
        }
        assert_eq!(
            automation::snapshot_preferences(&rows, &incoming).get("ep1"),
            Some(&"a")
        );
        let q = rt.library_quality().await?;
        assert_eq!(q["items"][1]["duplicate_count"], 2);
        assert_eq!(q["items"][1]["potential_bytes"], 30);
        let policy = json!({"enabled":true,"rules":[{"tracker_domain":"tracker.example",
            "mode":"either","min_seed_hours":72,"min_ratio":1.0,"protect_below":3,"bonus_multiplier":5}]});
        let preview = rt
            .library_storage("A", Some(json!({"policy":policy})))
            .await?;
        assert_eq!(preview["library_bytes"], 100);
        assert_eq!(preview["policy"]["target_resolution"], 720);
        assert_eq!(preview["policy"]["permanent_delete"], false);
        assert_eq!(preview["ready_bytes"], 0);
        assert_eq!(preview["potential_bytes"], 30);
        let original = preview["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "c")
            .unwrap();
        assert_eq!(original["status"], "review");
        assert_eq!(original["episode_reference"], true);
        assert_eq!(original["replacement_id"], "a");
        assert_eq!(
            original.get("preferred_episode_file_id"),
            Some(&Value::Null)
        );
        assert!(rt.db.get_kv(STORAGE_POLICY_KEY).await?.is_none());
        let apply = json!({"policy":policy,"review_digest":preview["review_digest"]});
        assert!(rt.library_storage("B", Some(apply.clone())).await.is_err());
        assert!(rt.db.get_kv(STORAGE_POLICY_KEY).await?.is_none());
        assert_eq!(
            rt.library_storage("A", Some(apply.clone())).await?["confirmed"],
            true
        );
        assert_eq!(
            rt.db.get_kv(STORAGE_POLICY_KEY).await?.unwrap()["enabled"],
            true
        );
        assert!(rt.library_storage("A", Some(apply)).await.is_err());

        // A preview uses the proposed target, while the poster wall continues
        // to use the saved one. Switching the target reverses the pair.
        let mut hd = policy.clone();
        hd["target_resolution"] = json!(1080);
        let preview = rt.library_storage("A", Some(json!({"policy":hd}))).await?;
        assert_eq!(preview["potential_bytes"], 10);
        assert_eq!(preview["off_target_count"], 2);
        assert_eq!(
            rt.library_quality().await?["items"][1]["potential_bytes"],
            30
        );
        let mut uhd = hd.clone();
        uhd["target_resolution"] = json!(2160);
        let switched = json!({"policy":uhd,"review_digest":preview["review_digest"]});
        assert!(rt.library_storage("A", Some(switched)).await.is_err());
        assert_eq!(rt.library_quality().await?["target_resolution"], 720);
        let fresh = rt.library_storage("A", Some(json!({"policy":hd}))).await?;
        let apply = json!({"policy":hd,"review_digest":fresh["review_digest"]});
        assert_eq!(
            rt.library_storage("A", Some(apply)).await?["confirmed"],
            true
        );
        let q = rt.library_quality().await?;
        assert_eq!(q["target_resolution"], 1080);
        assert_eq!(q["items"][1]["off_target_count"], 1);
        assert_eq!(q["items"][1]["potential_bytes"], 10);
        let legacy = rt
            .library_storage("A", Some(json!({"policy":policy})))
            .await?;
        assert_eq!(legacy["policy"]["target_resolution"], 1080);
        // Recovery consent cannot authorize an irreversible policy, even
        // for the same target, owner and inventory.
        let mut delete = hd.clone();
        delete["permanent_delete"] = json!(true);
        let switched = json!({"policy":delete,"review_digest":legacy["review_digest"]});
        assert!(rt.library_storage("A", Some(switched)).await.is_err());
        let preview = rt
            .library_storage("A", Some(json!({"policy":delete})))
            .await?;
        assert_eq!(preview["policy"]["permanent_delete"], true);
        assert_eq!(
            rt.db.get_kv(STORAGE_POLICY_KEY).await?.unwrap()["permanent_delete"],
            false
        );
        // File c is the retained 1080p copy. Replacing it invalidates review.
        rt.db
            .with_conn(|c| {
                c.execute("UPDATE media_files SET ino=42 WHERE id='c'", [])
                    .map_err(db_err)
            })
            .await?;
        let stale = json!({"policy":delete,"review_digest":preview["review_digest"]});
        assert!(rt.library_storage("A", Some(stale)).await.is_err());
        let fresh = rt
            .library_storage("A", Some(json!({"policy":delete})))
            .await?;
        let apply = json!({"policy":delete,"review_digest":fresh["review_digest"]});
        assert_eq!(
            rt.library_storage("A", Some(apply)).await?["confirmed"],
            true
        );
        assert!(
            monarr_guardian::StoragePolicy::load(&rt.db)
                .await?
                .permanent_delete
        );
        // A review of permanent removal does not also waive bonus retention.
        let baseline = rt
            .library_storage("A", Some(json!({"policy":delete})))
            .await?;
        assert_eq!(baseline["policy"]["ignore_bonus_points"], false);
        assert_eq!(baseline["policy"]["minimum_other_seeders"], 5);
        let mut bonus = delete.clone();
        bonus["ignore_bonus_points"] = json!(true);
        assert!(rt
            .library_storage(
                "A",
                Some(json!({
                    "policy":bonus,"review_digest":baseline["review_digest"]
                }))
            )
            .await
            .is_err());
        bonus["minimum_other_seeders"] = json!(4);
        assert!(rt
            .library_storage("A", Some(json!({"policy":bonus})))
            .await
            .is_err());
        bonus["minimum_other_seeders"] = json!(8);
        let reviewed = rt
            .library_storage("A", Some(json!({"policy":bonus})))
            .await?;
        let mut lower = bonus.clone();
        lower["minimum_other_seeders"] = json!(5);
        assert!(rt
            .library_storage(
                "A",
                Some(json!({
                    "policy":lower,"review_digest":reviewed["review_digest"]
                }))
            )
            .await
            .is_err());
        let fresh = rt
            .library_storage("A", Some(json!({"policy":bonus})))
            .await?;
        let applied = rt
            .library_storage(
                "A",
                Some(json!({
                    "policy":bonus,"review_digest":fresh["review_digest"]
                })),
            )
            .await?;
        assert_eq!(applied["confirmed"], true);
        let saved = monarr_guardian::StoragePolicy::load(&rt.db).await?;
        assert!(saved.ignore_bonus_points);
        assert_eq!(saved.minimum_other_seeders, 8);
        let legacy = rt
            .library_storage("A", Some(json!({"policy":delete})))
            .await?;
        assert_eq!(legacy["policy"]["minimum_other_seeders"], 8);
        assert_eq!(legacy["policy"]["ignore_bonus_points"], false);
        delete["enabled"] = json!(false);
        assert!(rt
            .library_storage("A", Some(json!({"policy":delete})))
            .await
            .is_err());
        for invalid in [
            json!(0),
            json!(480),
            json!(1440),
            json!("720p"),
            Value::Null,
        ] {
            hd["target_resolution"] = invalid;
            assert!(rt
                .library_storage("A", Some(json!({"policy":hd})))
                .await
                .is_err());
        }
        rt.db
            .with_conn(|c| {
                c.execute_batch(
                    r#"
            UPDATE media_files SET quality_label='480p' WHERE id='d';
            UPDATE media_files SET quality_label='' WHERE id='e';
        "#,
                )
                .map_err(db_err)
            })
            .await?;
        let report = rt.library_storage("A", Some(json!({"policy":uhd}))).await?;
        assert_eq!(report["policy"]["target_resolution"], 2160);
        assert_eq!(report["potential_bytes"], 0);
        assert_eq!(report["off_target_count"], 4);
        let files = report["files"].as_array().unwrap();
        let file = |id: &str| files.iter().find(|f| f["id"] == id).unwrap();
        assert_eq!(file("d")["off_target"], true);
        assert_eq!(file("e")["off_target"], false);
        assert_eq!(file("e")["status"], "review");
        // A retired file with no remaining source binding must stay visible
        // for review. A policy receipt cannot switch cleanup into search.
        let dir = tmp.path().join("retired.mkv");
        std::fs::write(&dir, b"prior")?;
        let identity = monarr_storage::StorageEngine::inspect_file(&dir)?;
        rt.db.with_conn(move |c| {
            c.execute("UPDATE media_files SET path=?1,size_bytes=5,dev=?2,ino=?3,superseded=1 WHERE id='c'",
                params![dir.to_string_lossy(),identity.dev as i64,identity.ino as i64]).map_err(db_err)?;
            Ok(())
        }).await?;
        // The fast pass excludes unknown imports, then loads the entire
        // title once it has a potential local original. It cannot lose a
        // competing version or select the former episode pointer.
        let scope = Inventory::Replaced;
        assert!(rt
            .video_inventory(scope, StorageResolution::default())
            .await?
            .is_empty());
        rt.db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state)
                 VALUES('c','tv1','tv',zeroblob(32),'1','done');
                 UPDATE catalog_nodes SET domain_meta_json=json_object('episode_file_id','c') WHERE id='ep1';"
            ).map_err(db_err)
        }).await?;
        let originals = rt
            .video_inventory(scope, StorageResolution::default())
            .await?;
        assert!(originals.iter().all(|f| f.item == "tv1"));
        let prior = originals.iter().find(|f| f.id == "c").unwrap();
        assert!(prior.episode_reference && prior.standalone);
        assert_eq!(prior.successor.as_deref(), Some("a"));
        let mut g = rt.guardian.config();
        g.dry_run = false;
        g.lock_dry_run = false;
        g.auto_prune = false;
        g.auto_replace_unregistered = true;
        g.exhaustive_client_audit = true;
        g.enforce_hnr = true;
        g.automation_enabled = true;
        assert!(g.general_cleanup_locked() && g.effective_withdrawal_repair());
        rt.guardian.update_config(g);
        let cleanup = json!({"enabled":false,"cleanup_replaced":true,"rules":[]});
        let report = rt
            .library_storage("A", Some(json!({"policy":cleanup})))
            .await?;
        let retired = report["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "c")
            .unwrap();
        assert_eq!(retired["superseded"], true);
        assert_eq!(retired["successor_id"], "a");
        assert_eq!(retired["status"], "review");
        assert_eq!(report["cleanup_ready_bytes"], 0);
        // Client access is disabled in this fixture. Withdrawal repair must
        // not be shown as an additional blanket local cleanup block.
        assert_eq!(report["local_cleanup_allowed"], false);
        assert!(!report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s.as_str().unwrap().starts_with("Guardian paused")));

        assert!(rt.library_storage("A",Some(json!({"policy":{"enabled":true,"cleanup_replaced":true,"rules":[]},"review_digest":report["review_digest"]}))).await.is_err());
        Ok(())
    }
}
