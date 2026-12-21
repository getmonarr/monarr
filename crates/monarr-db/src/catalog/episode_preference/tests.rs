use super::*;
use std::{fs, os::unix::fs::MetadataExt};

async fn pair(sibling: bool) -> (Database, tempfile::TempDir) {
    let db = Database::open_in_memory().unwrap();
    db.set_kv(
        STORAGE_POLICY_KEY,
        &json!({"enabled":true,"target_resolution":720}),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().canonicalize().unwrap();
    let root = library.join("Legacy");
    let parent = root.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES ('tv','tv','Full Name',?1,datetime('now'),datetime('now')),
                    ('generic','tv','Unrelated',?2,datetime('now'),datetime('now'))",
            params![parent.to_str(), parent.parent().unwrap().to_str()],
        )
        .unwrap();
        conn.execute_batch(
            r#"INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,title,index_number,
            secondary_index,status,domain_meta_json,created_at,updated_at)
            VALUES ('episode','tv','episode','The Pilot',1,1,'available',
                    '{"episode_file_id":"old","other":27}',datetime('now'),datetime('now'));"#,
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    let replacement_root = if sibling {
        library.join("Full Name")
    } else {
        root.clone()
    };
    for (id, folder, quality) in [("old", &root, "1080p"), ("new", &replacement_root, "720p")] {
        fs::create_dir_all(folder).unwrap();
        let path = folder.join(format!("Show S01E01 {quality}.mkv"));
        fs::write(&path, quality).unwrap();
        let m = path.metadata().unwrap();
        let file = MediaFileEntry {
            id: id.into(),
            catalog_item_id: "tv".into(),
            path,
            size_bytes: m.len(),
            dev: m.dev(),
            ino: m.ino(),
            quality_label: quality.into(),
            score: 1,
            source_info_hash: (id == "new").then(|| "a".repeat(40)),
            imported_at: chrono::Utc::now(),
        };
        db.insert_media_file(&file).await.unwrap();
    }
    db.with_conn(|conn| {
        conn.execute_batch(
            r#"INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
            SELECT id,'["episode"]',datetime('now') FROM media_files;"#,
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    (db, dir)
}

async fn review(db: &Database) -> Option<EpisodePreference> {
    db.episode_preference_candidate("episode", "old", "new", StorageResolution::default())
        .await
        .unwrap()
}

async fn proofs(db: &Database, p: &EpisodePreference) -> (MediaRevision, MediaRevision) {
    let old = db
        .check_episode_preference_revision(&p.original, p.original_digest.as_deref())
        .await
        .unwrap()
        .unwrap();
    let new = db
        .check_episode_preference_revision(&p.replacement, Some(&p.replacement_digest))
        .await
        .unwrap()
        .unwrap();
    (old, new)
}

#[tokio::test]
async fn episode_preference_persists_through_refresh_without_changing_ownership() {
    let (db, _dir) = pair(false).await;
    db.with_conn(|conn| {
        conn.execute(
            "DELETE FROM media_file_revisions WHERE media_file_id='old'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    let mut stale = db.list_catalog_nodes("tv").await.unwrap().remove(0);
    let p = review(&db).await.unwrap();
    assert_eq!(p.episode_title, "The Pilot");
    assert!(p.original_digest.is_none());
    let (old, new) = proofs(&db, &p).await;
    assert!(db.prefer_episode_file(&p, &old, &new).await.unwrap());
    assert!(!db.prefer_episode_file(&p, &old, &new).await.unwrap());
    stale.domain_meta["refreshed"] = json!(true);
    db.upsert_catalog_node(&stale).await.unwrap();
    let meta = db
        .list_catalog_nodes("tv")
        .await
        .unwrap()
        .remove(0)
        .domain_meta;
    assert_eq!(
        meta,
        json!({"other":27,"refreshed":true,"episode_file_id":"new"})
    );
    assert_eq!(
        db.verified_episode_preferences(None).await.unwrap()["episode"],
        "new"
    );
    db.with_conn(|conn| {
        let resolver=super::super::TvActiveFileResolver::load_for_items(conn,&["tv".into()])?;
        assert_eq!(resolver.resolve("tv","episode",Some("old")).unwrap().id,"new");
        let counts:(i64,i64,i64)=conn.query_row("SELECT count(*),sum(superseded), (SELECT count(*) FROM media_file_revisions) FROM media_files",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(counts,(2,0,1));
        conn.execute("UPDATE media_file_revisions SET sha256=zeroblob(32)",[]).unwrap();
        Ok(())
    }).await.unwrap();
    assert!(db
        .verified_episode_preferences(None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(fs::read_to_string(p.original.path).unwrap(), "1080p");
    assert_eq!(fs::read_to_string(p.replacement.path).unwrap(), "720p");
}

#[tokio::test]
async fn episode_preference_rejects_stale_review_and_ambiguous_owners() {
    let (db, _dir) = pair(false).await;
    let p = review(&db).await.unwrap();
    let (old, new) = proofs(&db, &p).await;
    db.with_conn(|conn| {
        conn.execute("UPDATE catalog_nodes SET title='Different story'", [])
            .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(!db.prefer_episode_file(&p, &old, &new).await.unwrap());
    db.with_conn(|conn| {
        conn.execute_batch(
            r#"UPDATE catalog_nodes SET title='The Pilot';
            INSERT INTO media_files(id,catalog_item_id,path,size_bytes,imported_at)
            VALUES ('extra','tv','/other.mkv',10,datetime('now'));
            INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
            VALUES ('extra','["episode"]',datetime('now'));"#,
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(review(&db).await.is_none());
    assert!(!db.prefer_episode_file(&p, &old, &new).await.unwrap());
    assert_eq!(
        db.list_catalog_nodes("tv").await.unwrap()[0].domain_meta["episode_file_id"],
        "old"
    );
}

#[tokio::test]
async fn episode_preference_requires_native_proof_for_unregistered_sibling() {
    let (db, _dir) = pair(true).await;
    assert!(review(&db).await.is_none());
    db.with_conn(|conn| {
        conn.execute_batch("INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,
            size_bytes,catalog_item_id,catalog_node_id,media_file_id,dev,ino,match_source,confidence,updated_at)
            SELECT source_info_hash,0,'episode.mkv',size_bytes,'tv','episode',id,dev,ino,'native',1,datetime('now')
            FROM media_files WHERE id='new';
            INSERT INTO inode_index(path,dev,ino,size_bytes,nlink,source_transfer_hash,modified_at)
            SELECT path,dev,ino,size_bytes,1,source_info_hash,datetime('now') FROM media_files WHERE id='new';").unwrap();
        Ok(())
    }).await.unwrap();
    let p = review(&db).await.unwrap();
    assert_eq!(p.root.file_name().unwrap(), "Legacy");
    assert_eq!(p.replacement_root.file_name().unwrap(), "Full Name");
    let (old, new) = proofs(&db, &p).await;
    let claimed = p.replacement_root.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE catalog_items SET root_path=?1 WHERE id='generic'",
            [claimed.to_str()],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(review(&db).await.is_none());
    assert!(!db.prefer_episode_file(&p, &old, &new).await.unwrap());
}
