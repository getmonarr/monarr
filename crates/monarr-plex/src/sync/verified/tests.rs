use super::*;
use axum::{
    extract::State,
    http::{Method, Uri},
    Json, Router,
};
use chrono::Utc;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, EventBus, MonarrConfig, NodeStatus, SecretString,
};
use monarr_db::Database;
use std::sync::{Arc, Mutex};

fn movie() -> Value {
    json!({"ratingKey":"42","librarySectionID":1,"type":"movie","title":"Example",
      "guid":"plex://movie/example","updatedAt":99,"Label":[{"id":7,"tag":"Family"}],
      "Media":[{"Part":[{"file":"/films/a.mkv"}]},{"Part":[{"file":"/films/b.mkv"}]}]})
}

fn doc(item: &Value) -> Value {
    json!({"MediaContainer":{"size":1,"Metadata":[item]}})
}

#[test]
fn rejects_partial_multi_version_items_locked_fields_and_show_keys() {
    let mut item = movie();
    item["Media"][1]["Part"][0] = json!({"exists":0});
    assert!(Item::parse(&doc(&item), "42").is_err());
    item = movie();
    item["type"] = json!("show");
    assert!(Item::parse(&doc(&item), "42").is_err());
    item["type"] = json!("episode");
    item["grandparentRatingKey"] = json!("14");
    item["parentIndex"] = json!(1);
    item["index"] = json!(2);
    assert_eq!(
        Item::parse(&doc(&item), "42").unwrap().episode,
        Some(("14".into(), 1, 2))
    );
    item["Field"] = json!([{"name":"label","locked":true}]);
    assert!(Item::parse(&doc(&item), "42").unwrap().locked);
    assert!(Item::parse(&doc(&item), "42&x=1").is_err());
    item["Label"] = json!([{"id":2,"tag":"✓ monarr verified"}]);
    assert!(Item::parse(&doc(&item), "42").is_err());
}

struct Stub {
    machine: &'static str,
    item: Value,
    writes: usize,
    ignore: bool,
}

async fn stub(State(state): State<Arc<Mutex<Stub>>>, uri: Uri, method: Method) -> Json<Value> {
    let mut s = state.lock().unwrap();
    let episode = s.item["type"] == "episode";
    match (method, uri.path()) {
        (Method::GET, "/identity") => {
            Json(json!({"MediaContainer":{"machineIdentifier":s.machine}}))
        }
        (Method::GET, "/library/sections") => Json(json!({"MediaContainer":{"Directory":[
            {"type":if episode {"show"}else{"movie"},"title":"Media","key":"1","uuid":"section","Location":[{"path":"/films"}]}
        ]}})),
        (Method::GET, "/library/sections/1/all" | "/library/metadata/14") if episode => Json(doc(
            &json!({"ratingKey":"14","type":"show","title":"Example","guid":"plex://show/14","Location":[{"path":"/films"}]}),
        )),
        (Method::GET, "/library/metadata/14/allLeaves") if episode => {
            let mut d = doc(&s.item);
            d["MediaContainer"]["totalSize"] = json!(1);
            Json(d)
        }
        (Method::GET, "/library/sections/1/all" | "/library/metadata/42") => Json(doc(&s.item)),
        (Method::PUT, "/library/sections/1/all") => {
            let q = url::form_urlencoded::parse(uri.query().unwrap().as_bytes())
                .into_owned()
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(q["id"], "42");
            assert_eq!(q["type"], if episode { "4" } else { "1" });
            assert_eq!(q.len(), 3);
            let add = q.contains_key("label[0].tag.tag");
            assert_eq!(
                q[if add {
                    "label[0].tag.tag"
                } else {
                    "label[].tag.tag-"
                }],
                "✓ Monarr Verified"
            );
            s.writes += 1;
            if !s.ignore {
                let labels = s.item["Label"].as_array_mut().unwrap();
                if add {
                    labels.push(json!({"tag":LABEL,"id":11}));
                } else {
                    labels.retain(|v| v["tag"] != LABEL);
                }
                s.item["updatedAt"] = json!(100 + s.writes);
            }
            Json(json!({}))
        }
        _ => panic!("unexpected Plex operation"),
    }
}

struct Fixture {
    engine: PlexEngine,
    files: Vec<MediaFileEntry>,
    root: PathBuf,
    state: Arc<Mutex<Stub>>,
    server: tokio::task::JoinHandle<()>,
    _tmp: tempfile::TempDir,
}

async fn fixture(kind: MediaKind) -> Result<Fixture> {
    let mut item = movie();
    if kind == MediaKind::Tv {
        item["type"] = json!("episode");
        item["guid"] = json!("plex://episode/42");
        item["grandparentRatingKey"] = json!("14");
        item["parentIndex"] = json!(1);
        item["index"] = json!(2);
        item["Media"].as_array_mut().unwrap().truncate(1);
    }
    let state = Arc::new(Mutex::new(Stub {
        machine: "A",
        item,
        writes: 0,
        ignore: false,
    }));
    let app = Router::new().fallback(stub).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = root.clone();
    cfg.plex.enabled = true;
    cfg.plex.url = Some(format!("http://{addr}"));
    cfg.plex.machine_id = Some("A".into());
    cfg.plex.token = Some(SecretString::new("stub-token"));
    cfg.plex.path_mappings = vec![monarr_core::PlexPathMapping {
        monarr_prefix: root.to_str().unwrap().into(),
        plex_prefix: "/films".into(),
    }];
    let db = Database::open_in_memory()?;
    let engine = PlexEngine::new(&cfg, db.clone(), EventBus::new(8), vec![1; 32]).await?;
    let now = Utc::now();
    let catalog = CatalogItem {
        id: "m".into(),
        kind,
        title: "Example".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.clone(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let mut files = vec![];
    for name in ["a.mkv", "b.mkv"] {
        let path = root.join(name);
        std::fs::write(&path, name.as_bytes())?;
        files.push(MediaFileEntry::discovered(
            "m",
            path.clone(),
            &path.metadata()?,
        ));
    }
    db.register_discovered_media(&[catalog], files.clone())
        .await?;
    crate::sync_library(
        &engine.build_client()?,
        &db,
        &PathMapper::new(cfg.plex.path_mappings),
        &[],
    )
    .await?;
    Ok(Fixture {
        engine,
        files,
        root,
        state,
        server,
        _tmp: tmp,
    })
}

#[cfg(unix)]
#[tokio::test]
async fn show_lookup_only_edits_a_uniquely_bound_episode() -> Result<()> {
    let fixture = fixture(MediaKind::Tv).await?;
    let f = &fixture.files[0];
    let engine = &fixture.engine;
    assert_eq!(engine.verified_label_targets(f).await?, ["42"]);
    assert!(engine.sync_verified_label(f, "14", false).await.is_err());
    assert!(engine.sync_verified_label(f, "42", false).await.is_err());
    let now = Utc::now();
    engine
        .db
        .upsert_catalog_node(&CatalogNode {
            id: "episode".into(),
            catalog_item_id: "m".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Two".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({"episode_file_id":f.id}),
            created_at: now,
            updated_at: now,
        })
        .await?;
    assert_eq!(
        engine.sync_verified_label(f, "42", false).await?["changed"],
        true
    );
    assert_eq!(fixture.state.lock().unwrap().writes, 1);
    fixture.server.abort();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reconciles_only_exact_acknowledged_owned_labels_and_preserves_other_tags() -> Result<()> {
    let Fixture {
        engine,
        files,
        root,
        state,
        server,
        _tmp,
    } = fixture(MediaKind::Movie).await?;
    let f = &files[0];
    assert_eq!(engine.verified_label_targets(f).await?, ["42"]);
    let preview = engine.sync_verified_label(f, "42", true).await?;
    assert_eq!(preview["monarr_verified"], true);
    assert_eq!(preview["would_change"], true);
    assert_eq!(state.lock().unwrap().writes, 0);
    let mut different = f.clone();
    different.ino += 1;
    assert!(engine
        .sync_verified_label(&different, "42", false)
        .await
        .is_err());
    state.lock().unwrap().machine = "B";
    assert!(engine.sync_verified_label(f, "42", false).await.is_err());
    state.lock().unwrap().machine = "A";
    state.lock().unwrap().item["guid"] = json!("plex://movie/other");
    assert!(engine.sync_verified_label(f, "42", false).await.is_err());
    state.lock().unwrap().item = movie();
    assert_eq!(state.lock().unwrap().writes, 0);
    state.lock().unwrap().ignore = true;
    assert!(engine.sync_verified_label(f, "42", false).await.is_err());
    state.lock().unwrap().ignore = false;
    assert_eq!(
        engine.sync_verified_label(f, "42", false).await?["changed"],
        true
    );
    assert_eq!(
        engine.sync_verified_label(f, "42", false).await?["changed"],
        false
    );
    assert_eq!(state.lock().unwrap().writes, 2);
    std::fs::rename(root.join("b.mkv"), root.join("offline"))?;
    assert!(engine.sync_verified_label(f, "42", false).await.is_err());
    assert_eq!(state.lock().unwrap().writes, 2);
    std::fs::rename(root.join("offline"), root.join("b.mkv"))?;
    std::fs::write(root.join("b.mkv"), b"other")?;
    assert_eq!(
        engine.sync_verified_label(f, "42", false).await?["action"],
        "remove"
    );
    assert_eq!(state.lock().unwrap().item["Label"], movie()["Label"]);
    state.lock().unwrap().item["Label"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":11,"tag":LABEL}));
    assert_eq!(
        engine.sync_verified_label(f, "42", false).await?["action"],
        "unmanaged"
    );
    assert_eq!(state.lock().unwrap().writes, 3);
    server.abort();
    Ok(())
}
