//! A mapped sibling can supply a release calendar, never library identity,
//! media ownership, monitoring changes or authority to download.
use super::*;
use monarr_core::{ExternalIdRef, ExternalIdScheme};
use monarr_db::rusqlite::{params, Connection, Error, OptionalExtension, TransactionBehavior};

fn db_error(e: Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn ambiguous() -> MonarrError {
    MonarrError::Policy(
        "A unique, monitored TVMaze sibling and a separately linked Russian edition are required."
            .into(),
    )
}

impl MonarrRuntime {
    pub(super) async fn sync_edition_schedule(
        &self,
        item: &CatalogItem,
        source_id: &str,
        write: bool,
        index: &[super::ReviewedUpload],
    ) -> Result<Value> {
        if !enabled(&self.media.media_cfg(), item)
            || !MediaManager::youtube_series(item)
            || !MediaManager::russian_youtube_edition(&item.title)
            || item.metadata_json["source_app"] != "filesystem"
            || item.external_id.is_some()
            || !item.root_path.is_absolute()
        {
            return Err(ambiguous());
        }
        // youtube_edition_source rejects conflicting provider keys and ambiguous
        // siblings. Bind that decision and the exact channel to the write below.
        let source = self
            .db
            .get_catalog_item(source_id)
            .await?
            .ok_or_else(ambiguous)?;
        let source_ids = self.db.list_external_ids(source_id).await?;
        let target_ids = self.db.list_external_ids(&item.id).await?;
        let channels = official_channels(item, &target_ids)?;
        let [channel] = channels.as_slice() else {
            return Err(ambiguous());
        };
        if target_ids.len() != 1
            || !valid_pair(item, &source, &source_ids)
            || self.youtube.youtube_edition_source(item).await?.as_deref() != Some(source_id)
        {
            return Err(ambiguous());
        }
        let mut pins = BTreeMap::new();
        for row in index {
            if row.channel_id != *channel
                || row.number == Some(0)
                || row.title.trim().is_empty()
                || pins
                    .insert((row.season, row.episode), row.clone())
                    .is_some()
            {
                return Err(MonarrError::Policy(
                    "Invalid or duplicate edition upload.".into(),
                ));
            }
        }
        if write {
            self.ensure_tv_mutations_allowed("youtube_tv_edition_schedule")
                .await?;
        }
        let target = item.clone();
        self.db
            .with_conn(move |conn| {
                let mode = if write {
                    TransactionBehavior::Immediate
                } else {
                    TransactionBehavior::Deferred
                };
                let tx = conn.transaction_with_behavior(mode).map_err(db_error)?;
                check_current(&tx, &target, &target_ids)?;
                check_current(&tx, &source, &source_ids)?;
                let report = append_schedule(&tx, &target.id, &source.id, write, &pins)?;
                tx.commit().map_err(db_error)?;
                Ok(report)
            })
            .await
    }
}

fn valid_pair(target: &CatalogItem, source: &CatalogItem, ids: &[ExternalIdRef]) -> bool {
    if source.kind != MediaKind::Tv
        || source.id == target.id
        || !source.monitored
        || matches!(source.status.as_str(), "retired" | "unmonitored")
        || target.title.strip_suffix(" (RU)") != Some(source.title.as_str())
        || target.root_path.with_file_name(&source.title) != source.root_path
        || target.root_path.parent() != source.root_path.parent()
        || target.year.zip(source.year).is_some_and(|(a, b)| a != b)
        || target.metadata_json.as_object().is_none_or(|fields| {
            fields.iter().any(|(key, val)| {
                !val.is_null()
                    && matches!(
                        key.to_ascii_lowercase().replace('_', "").as_str(),
                        "tvdb"
                            | "tmdb"
                            | "imdb"
                            | "tvmaze"
                            | "tvdbid"
                            | "tmdbid"
                            | "imdbid"
                            | "tvmazeid"
                    )
            })
        })
    {
        return false;
    }
    let inline = &source.metadata_json["tvmaze_id"];
    let meta = (!inline.is_null()).then(|| {
        inline
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| inline.to_string())
    });
    let mut keys = ids
        .iter()
        .filter(|r| r.scheme == ExternalIdScheme::TvMaze)
        .map(|r| r.value.trim())
        .chain(
            source
                .external_id
                .as_deref()
                .and_then(|id| id.strip_prefix("tvmaze:")),
        )
        .chain(meta.as_deref());
    let Some(key) = keys.next() else { return false };
    key.parse::<u64>().is_ok_and(|v| v > 0) && keys.all(|other| other == key)
}

// The lock covers both the coordinate inventory and the inserts. Recheck the
// series snapshots and the unique path in case metadata changed during lookup.
fn check_current(conn: &Connection, item: &CatalogItem, ids: &[ExternalIdRef]) -> Result<()> {
    let meta: Option<String> = conn
        .query_row(
            "SELECT metadata_json FROM catalog_items WHERE id=?1 AND kind='tv'
         AND title=?2 AND root_path=?3 AND year IS ?4 AND external_id IS ?5
         AND monitored=1 AND status=?6 AND
         (SELECT count(*) FROM catalog_items WHERE kind='tv' AND title=?2 AND root_path=?3)=1",
            params![
                item.id,
                item.title,
                item.root_path.to_string_lossy(),
                item.year,
                item.external_id,
                item.status
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT scheme, value FROM external_ids
        WHERE catalog_item_id=?1 ORDER BY scheme, value",
        )
        .map_err(db_error)?;
    let refs = stmt
        .query_map([&item.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(db_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db_error)?;
    if meta
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .as_ref()
        != Some(&item.metadata_json)
        || !refs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .eq(ids.iter().map(|r| (r.scheme.as_str(), r.value.as_str())))
    {
        return Err(ambiguous());
    }
    Ok(())
}

fn append_schedule(
    conn: &Connection,
    target: &str,
    source: &str,
    write: bool,
    pins: &BTreeMap<(i32, i32), ReviewedUpload>,
) -> Result<Value> {
    let mut parents = BTreeMap::new();
    let mut occupied = HashSet::new();
    let mut target_nodes = conn.prepare(
        "SELECT id, node_kind, index_number, secondary_index, monitored AND status!='unmonitored'
         FROM catalog_nodes WHERE catalog_item_id=?1 AND index_number>0
         AND node_kind IN ('season','episode')").map_err(db_error)?;
    let mut rows = target_nodes.query([target]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let season = row.get::<_, i32>(2).map_err(db_error)?;
        if row.get::<_, String>(1).map_err(db_error)? == "season" {
            let parent = (
                row.get::<_, String>(0).map_err(db_error)?,
                row.get::<_, bool>(4).map_err(db_error)?,
            );
            if parents.insert(season, parent).is_some() {
                return Err(ambiguous());
            }
        } else if let Some(ep) = row.get::<_, Option<i32>>(3).map_err(db_error)? {
            occupied.insert((season, ep));
        }
    }
    // Only the calendar fields below cross editions. Even an available source
    // episode starts as Wanted until a local RU file is independently matched.
    let mut episodes = conn.prepare(
        "SELECT e.index_number,e.secondary_index,e.title,e.air_or_release_at,
                e.domain_meta_json->>'runtime',e.domain_meta_json->>'tvmaze_episode_id'
         FROM catalog_nodes e JOIN catalog_nodes s ON s.id=e.parent_node_id
          AND s.catalog_item_id=e.catalog_item_id AND s.node_kind='season' AND s.index_number=e.index_number
         WHERE e.catalog_item_id=?1 AND e.node_kind='episode' AND e.index_number>0 AND e.secondary_index>0
           AND s.monitored=1 AND e.monitored=1 AND s.status!='unmonitored' AND e.status!='unmonitored'
           AND e.domain_meta_json->>'special_type'='regular'
           AND e.domain_meta_json->>'tvmaze_episode_id'>0
           AND e.air_or_release_at IS NOT NULL ORDER BY e.index_number,e.secondary_index").map_err(db_error)?;
    let mut insert = conn.prepare(
        "INSERT INTO catalog_nodes(id,catalog_item_id,parent_node_id,node_kind,index_number,
            secondary_index,title,monitored,air_or_release_at,status,cutoff_met,domain_meta_json,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,1,?8,'wanted',0,?9,?10,?10)").map_err(db_error)?;
    let mut collision = conn
        .prepare("SELECT EXISTS(SELECT 1 FROM catalog_nodes WHERE id=?1)")
        .map_err(db_error)?;
    let now = Utc::now().to_rfc3339();
    let mut seen = HashSet::new();
    let mut provider_ids = HashSet::new();
    let (mut existing, mut held, mut seasons, mut planned, mut localized) = (0, 0, 0, 0, 0);
    let mut rows = episodes.query([source]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let season = row.get::<_, i32>(0).map_err(db_error)?;
        let number = row.get::<_, i32>(1).map_err(db_error)?;
        let key = (season, number);
        if !seen.insert(key) || !provider_ids.insert(row.get::<_, i64>(5).map_err(db_error)?) {
            return Err(ambiguous());
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = parents.entry(season) {
            let parent = format!("{target}:s{season:02}");
            if collision
                .query_row([&parent], |r| r.get::<_, bool>(0))
                .map_err(db_error)?
            {
                return Err(ambiguous());
            }
            if write {
                insert
                    .execute(params![
                        parent,
                        target,
                        None::<String>,
                        "season",
                        season,
                        None::<i32>,
                        format!("Season {season:02}"),
                        None::<String>,
                        "{}",
                        now
                    ])
                    .map_err(db_error)?;
            }
            slot.insert((parent, true));
            seasons += 1;
        }
        let (parent, monitored) = &parents[&season];
        if occupied.contains(&key) {
            existing += 1;
            continue;
        }
        if !*monitored {
            held += 1;
            continue;
        }
        let id = format!("{target}:s{season:02}e{number:02}");
        if collision
            .query_row([&id], |r| r.get::<_, bool>(0))
            .map_err(db_error)?
        {
            return Err(ambiguous());
        }
        let mut title = row.get::<_, String>(2).map_err(db_error)?;
        let air = row.get::<_, String>(3).map_err(db_error)?;
        if DateTime::parse_from_rfc3339(&air).is_err() || title.trim().is_empty() {
            return Err(ambiguous());
        }
        let runtime = row.get::<_, Option<u64>>(4).map_err(db_error)?;
        let mut meta = json!({"runtime": runtime});
        if let Some(pin) = pins.get(&key) {
            title.clone_from(&pin.title);
            meta["edition_upload"] = json!(pin);
            if let Some(n) = pin.number.filter(|n| *n > 0) {
                meta["absolute_episode_number"] = json!(n);
            }
            localized += 1;
        }
        if write {
            insert
                .execute(params![
                    id,
                    target,
                    parent,
                    "episode",
                    season,
                    number,
                    title,
                    air,
                    meta.to_string(),
                    now
                ])
                .map_err(db_error)?;
        }
        planned += 1;
    }
    Ok(json!({
        "catalog_item_id":target, "source_item_id":source, "dry_run":!write,
        "episodes_total":seen.len(), "episodes_existing":existing, "episodes_unmonitored":held,
        "episodes_planned":planned,"seasons_planned":seasons,"uploads_planned":localized,
        "episodes_inserted":if write {planned} else {0}, "seasons_inserted":if write {seasons} else {0}
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_requires_a_consistent_identity_and_an_unmapped_target() {
        let now = Utc::now();
        let mut source = CatalogItem {
            id: "base".into(),
            kind: MediaKind::Tv,
            title: "Example".into(),
            root_path: "/tv/Example".into(),
            year: Some(2019),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            status: "partial".into(),
            metadata_json: json!({"tvmaze_id": 10}),
            created_at: now,
            updated_at: now,
        };
        let mut target = CatalogItem {
            id: "edition".into(),
            title: "Example (RU)".into(),
            root_path: "/tv/Example (RU)".into(),
            year: None,
            metadata_json: json!({}),
            ..source.clone()
        };
        assert!(valid_pair(&target, &source, &[]));
        let conflicting = ExternalIdRef {
            catalog_item_id: source.id.clone(),
            scheme: ExternalIdScheme::TvMaze,
            value: "11".into(),
        };
        assert!(!valid_pair(&target, &source, &[conflicting]));
        target.year = Some(1999);
        assert!(!valid_pair(&target, &source, &[]));
        target.year = None;
        target.metadata_json["tv_maze_id"] = json!(10);
        assert!(!valid_pair(&target, &source, &[]));
        target.metadata_json = json!({});
        source.metadata_json = json!({"tvdb_id":10});
        assert!(!valid_pair(&target, &source, &[]));
    }

    #[tokio::test]
    async fn independent_calendar_preserves_existing_nodes_and_rolls_back_collisions() -> Result<()>
    {
        let db = monarr_db::Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute_batch(r#"
                INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                  VALUES ('source','tv','Story','/tv/Story','1','1'),
                         ('ru','tv','Story (RU)','/tv/Story (RU)','1','1');
                INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,title,monitored,created_at,updated_at)
                  VALUES ('one','source','season',1,'First',1,'1','1'),
                         ('two','source','season',2,'Second',1,'1','1'),
                         ('stop','ru','season',2,'Second',0,'1','1');
                INSERT INTO catalog_nodes(id,catalog_item_id,parent_node_id,node_kind,index_number,secondary_index,
                        title,air_or_release_at,status,domain_meta_json,created_at,updated_at)
                  VALUES ('manual','ru',NULL,'episode',1,1,'Reviewed','2020-01-01T00:00:00Z','available',
                          '{"manual_override":true,"absolute_episode_number":17}','1','1'),
                         ('a','source','one','episode',1,1,'First','2020-01-01T00:00:00Z','available',
                          '{"special_type":"regular","tvmaze_episode_id":100}','1','1'),
                         ('b','source','one','episode',1,2,'Second','2020-01-02T00:00:00Z','available',
                          '{"special_type":"regular","tvmaze_episode_id":101,"runtime":7,"episode_file_id":"foreign"}','1','1'),
                         ('c','source','two','episode',2,1,'Third','2020-01-03T00:00:00Z','wanted',
                          '{"special_type":"regular","tvmaze_episode_id":102}','1','1'),
                         ('d','source','one','episode',1,3,'Holiday','2020-01-04T00:00:00Z','wanted',
                          '{"special_type":"significant_special","tvmaze_episode_id":103}','1','1');
            "#).map_err(db_error)?;
            let pin = ReviewedUpload {
                season: 1,
                episode: 2,
                channel_id: "channel".into(),
                video_id: "video".into(),
                number: Some(18),
                title: "Сказка".into(),
                upload_title: "Сказка серия 18".into(),
                duration: 420,
            };
            let pins = BTreeMap::from([((1, 2), pin)]);
            let dry = append_schedule(conn, "ru", "source", false, &pins)?;
            assert_eq!(dry["episodes_planned"], 1);
            assert_eq!(dry["episodes_existing"], 1);
            assert_eq!(dry["episodes_unmonitored"], 1);
            assert_eq!(dry["episodes_inserted"], 0);
            conn.execute("UPDATE catalog_nodes SET id='ru:s01e02' WHERE id='d'", []).map_err(db_error)?;
            {
                let tx = conn.transaction().map_err(db_error)?;
                assert!(append_schedule(&tx, "ru", "source", true, &pins).is_err());
            }
            conn.execute("UPDATE catalog_nodes SET id='d' WHERE id='ru:s01e02'", []).map_err(db_error)?;
            let tx = conn.transaction().map_err(db_error)?;
            let report = append_schedule(&tx, "ru", "source", true, &pins)?;
            assert_eq!(report["seasons_inserted"], 1);
            assert_eq!(report["episodes_inserted"], 1);
            assert_eq!(append_schedule(&tx, "ru", "source", true, &pins)?["episodes_inserted"], 0);
            tx.execute("UPDATE catalog_nodes SET domain_meta_json=json_set(domain_meta_json,'$.special_type','regular') WHERE id='d'", []).map_err(db_error)?;
            assert_eq!(append_schedule(&tx, "ru", "source", true, &BTreeMap::new())?["episodes_inserted"], 1);
            tx.commit().map_err(db_error)
        }).await?;
        let nodes = db.list_catalog_nodes("ru").await?;
        let manual = nodes.iter().find(|n| n.id == "manual").unwrap();
        assert_eq!(manual.title, "Reviewed");
        assert_eq!(manual.status, NodeStatus::Available);
        assert_eq!(manual.domain_meta["absolute_episode_number"], 17);
        let pinned = nodes.iter().find(|n| n.id == "ru:s01e02").unwrap();
        assert_eq!(pinned.status, NodeStatus::Wanted);
        assert_eq!(pinned.parent_node_id.as_deref(), Some("ru:s01"));
        assert_eq!(pinned.title, "Сказка");
        assert_eq!(
            pinned.air_or_release_at.unwrap().date_naive().to_string(),
            "2020-01-02"
        );
        assert_eq!(pinned.domain_meta["absolute_episode_number"], 18);
        assert_eq!(pinned.domain_meta["edition_upload"]["video_id"], "video");
        assert_eq!(pinned.domain_meta["runtime"], 7);
        assert!(pinned.domain_meta.get("episode_file_id").is_none());
        assert!(pinned.domain_meta.get("tvmaze_episode_id").is_none());
        let future = nodes.iter().find(|n| n.id == "ru:s01e03").unwrap();
        assert_eq!(future.title, "Holiday");
        assert!(future.domain_meta.get("edition_upload").is_none());
        Ok(())
    }
}
