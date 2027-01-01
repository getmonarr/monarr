use super::*;
use crate::{registry::Registry, service::Request, verified};
use monarr_bt::{
    bencode::BencodeValue::{Bytes, Dict, Int, List},
    mycelium::sha1_bytes,
};
use monarr_storage::payload::{serve_with_startup, Client};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Arc,
};

// One v1 piece spans two real files of identical length.
fn torrent(tracker: &str) -> Vec<u8> {
    let files = ["four.mkv", "nine.mkv"]
        .into_iter()
        .map(|name| {
            Dict(BTreeMap::from([
                (b"length".to_vec(), Int(4)),
                (
                    b"path".to_vec(),
                    List(vec![Bytes(name.as_bytes().to_vec())]),
                ),
            ]))
        })
        .collect();
    let info = Dict(BTreeMap::from([
        (b"files".to_vec(), List(files)),
        (b"name".to_vec(), Bytes(b"season".to_vec())),
        (b"piece length".to_vec(), Int(16384)),
        (b"pieces".to_vec(), Bytes(sha1_bytes(b"fournine").to_vec())),
        (b"private".to_vec(), Int(1)),
    ]));
    Dict(BTreeMap::from([
        (
            b"announce".to_vec(),
            Bytes(format!("https://{tracker}.invalid/announce").into_bytes()),
        ),
        (b"info".to_vec(), info),
    ]))
    .encode()
}

const PROOF: &str = "7dd28cb982490f7848992ac1a8be98783531d04c975de71e17e000d0db6f2233";

fn check(pool: &str, path: PathBuf) -> Check {
    Check {
        job: "season".into(),
        expected_pool: pool.into(),
        metainfo: path,
        torrent_sha256: None,
        source_proof: Some(PROOF.into()),
        sha256s: [b"four", b"nine"]
            .map(|s| hex::encode(Sha256::digest(s)))
            .to_vec(),
    }
}

#[test]
fn proof_binds_layout_and_file_order_without_tracker_or_path() {
    let hashes = [b"four", b"nine"].map(|s| <[u8; 32]>::from(Sha256::digest(s)));
    let meta = verified::parse_layout(&torrent("a")).unwrap();
    let original = digest(&meta, &hashes).unwrap();
    assert_eq!(hex::encode(original), PROOF);
    let mut renamed = verified::parse_layout(&torrent("b")).unwrap();
    renamed.files[0].relative_path = "renamed".into();
    renamed.info_hash_v1 = [1; 20];
    renamed.protocol_version = TorrentVersion::Hybrid;
    assert_eq!(digest(&renamed, &hashes).unwrap(), original);
    assert_ne!(digest(&meta, &[hashes[1], hashes[0]]).unwrap(), original);
    let mut changed = meta.clone();
    changed.pieces_v1[0][0] ^= 1;
    assert_ne!(digest(&changed, &hashes).unwrap(), original);
    let mut changed = meta.clone();
    changed.piece_length *= 2;
    assert_ne!(digest(&changed, &hashes).unwrap(), original);
    let mut changed = meta.clone();
    changed.files[0].length -= 1;
    changed.files[1].length += 1;
    assert_ne!(digest(&changed, &hashes).unwrap(), original);
    let mut pad = meta.files[0].clone();
    pad.is_padding = true;
    changed.files.insert(1, pad);
    let padded = digest(&changed, &hashes).unwrap();
    changed.files.swap(1, 2);
    assert_ne!(digest(&changed, &hashes).unwrap(), padded);
}

#[test]
fn preview_only_compares_and_keeps_mismatched_counts_visible() {
    let mut meta = verified::parse_layout(&torrent("a")).unwrap();
    let mut request = check("pool", "unused".into());
    let preview = request.preview(&meta, "hash").unwrap();
    assert_eq!(
        preview,
        json!({"ok":true,"pool_id":"pool","torrent_sha256":"hash","format":"v1",
        "files":[{"size":4,"pieces_root":null},{"size":4,"pieces_root":null}],"proof_match":true})
    );
    request.sha256s.swap(0, 1);
    assert_eq!(
        request.preview(&meta, "hash").unwrap()["proof_match"],
        false
    );
    request.sha256s.pop();
    let short = request.preview(&meta, "hash").unwrap();
    assert_eq!(short["proof_match"], false);
    assert_eq!(short["files"], preview["files"]);
    request.source_proof = None;
    assert!(request.preview(&meta, "hash").unwrap()["proof_match"].is_null());
    request.source_proof = Some(PROOF.to_uppercase());
    assert_eq!(request.preview(&meta, "hash"), Err("invalid_source_proof"));
    request.source_proof = Some(PROOF.into());
    meta.protocol_version = TorrentVersion::V2;
    meta.files[0].pieces_root = Some([0xab; 32]);
    let v2 = request.preview(&meta, "hash").unwrap();
    assert_eq!(v2["format"], "v2");
    assert_eq!(v2["files"][0]["pieces_root"], "ab".repeat(32));
    assert!(v2["proof_match"].is_null());
    request.sha256s = vec!["AB".repeat(32)];
    assert_eq!(request.preview(&meta, "hash"), Err("invalid_file_digest"));
    request.sha256s = vec![PROOF.to_owned(); MAX_FILES + 1];
    assert_eq!(request.preview(&meta, "hash"), Err("pack_file_limit"));
}

#[test]
fn wire_accepts_optional_preview_fields_but_requires_pinned_admission() {
    let mut preview = json!({"action":"check_pack","job":"a","metainfo":"/tmp/pack",
        "expected_pool":"pool","sha256s":[]});
    assert!(serde_json::from_value::<Request>(preview.clone()).is_ok());
    preview["source_proof"] = Value::Null;
    preview["torrent_sha256"] = Value::Null;
    assert!(serde_json::from_value::<Request>(preview.clone()).is_ok());
    preview["tracker"] = json!("unexpected");
    assert!(serde_json::from_value::<Request>(preview).is_err());
    let mut add = json!({"action":"add_pack","job":"a","metainfo":"/tmp/pack",
        "expected_pool":"pool","objects":[]});
    assert!(serde_json::from_value::<Request>(add.clone()).is_err());
    add["torrent_sha256"] = json!(PROOF);
    assert!(serde_json::from_value::<Request>(add).is_ok());
}

#[tokio::test]
async fn admission_and_proof_recheck_the_same_objects_without_creating_a_session() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let first = pool.join("four");
    let second = pool.join("nine");
    fs::write(&first, b"four").unwrap();
    fs::write(&second, b"nine").unwrap();
    let inode = first.metadata().unwrap().ino();
    let socket = root.join("s");
    let (ready, wait) = tokio::sync::oneshot::channel();
    let endpoint = socket.clone();
    let state = root.join("broker");
    let broker = tokio::spawn(async move {
        serve_with_startup(&endpoint, &state, &pool, false, |_| ready.send(()).unwrap())
            .await
            .unwrap()
    });
    wait.await.unwrap();
    let storage = Client::new(&socket);
    let pool_id = storage.health().await.unwrap().pool_id;
    let a = storage.adopt("test:first", &first).await.unwrap();
    let b = storage.adopt("test:second", &second).await.unwrap();
    let objects = vec![a.object_id, b.object_id];
    let registry = Registry::open(&root, socket.clone()).await.unwrap();
    let path = root.join("pack.torrent");
    let raw = torrent("a");
    fs::write(&path, &raw).unwrap();
    let preview = || check(&pool_id, path.clone());
    let response = registry.check_pack(preview()).await.unwrap();
    let pinned = response["torrent_sha256"].as_str().unwrap();
    assert_eq!(pinned, hex::encode(Sha256::digest(&raw)));
    assert_eq!(response["proof_match"], true);
    assert_eq!(registry.status().await["jobs"], json!([]));
    let mut wrong = preview();
    wrong.expected_pool = "wrong".into();
    assert_eq!(registry.check_pack(wrong).await, Err("wrong_storage_pool"));
    let add = || registry.add_pack("season", &path, &pool_id, pinned, objects.clone());
    fs::write(&path, torrent("b")).unwrap();
    assert_eq!(add().await, Err("torrent_digest_mismatch"));
    fs::write(&path, raw).unwrap();
    assert_eq!(storage.health().await.unwrap().bindings, 2);
    let mut reversed = objects.clone();
    reversed.reverse();
    assert_eq!(
        registry
            .add_pack("season", &path, &pool_id, pinned, reversed)
            .await,
        Err("v1_piece_mismatch")
    );
    assert_eq!(storage.health().await.unwrap().bindings, 2);
    assert_eq!(add().await.unwrap()["replayed"], false);
    let active = registry.get("season").await.unwrap();
    assert_eq!(add().await.unwrap()["replayed"], true);
    assert_eq!(
        registry.pack_proof("season").await.unwrap(),
        json!({"ok":true,"source_proof":PROOF,"file_count":2})
    );
    assert!(Arc::ptr_eq(&active, &registry.get("season").await.unwrap()));
    assert!(registry.restarts().await.unwrap().is_empty());
    assert_eq!(storage.health().await.unwrap().bindings, 4);
    let mut conflict = preview();
    conflict.sha256s.reverse();
    assert_eq!(registry.check_pack(conflict).await, Err("job_conflict"));

    // A broker outage denies fresh proofs, but does not retire healthy pins.
    let offline = root.join("offline");
    fs::rename(&socket, &offline).unwrap();
    assert_eq!(
        registry.pack_proof("season").await,
        Err("storage_unavailable")
    );
    assert_eq!(add().await, Err("storage_unavailable"));
    // The connection can also drop after the initial health probe.
    active.check_failure("missing_binding").await.unwrap();
    active.check_failure("pin_unavailable").await.unwrap();
    assert!(!active.retired.is_cancelled());
    assert_eq!(active.piece(0).await.unwrap(), b"fournine");
    fs::rename(offline, &socket).unwrap();

    // Exercise each entry point as the first observer of damaged content.
    fs::write(&first, b"fake").unwrap();
    assert_eq!(add().await, Err("v1_piece_mismatch"));
    assert!(active.corrupt() && active.retired.is_cancelled());
    assert_eq!(registry.status().await["jobs"][0]["state"], "held");
    assert_eq!(registry.pack_proof("season").await, Err("job_held"));
    fs::write(&first, b"four").unwrap();
    registry.recheck("season").await.unwrap();
    let repaired = registry.get("season").await.unwrap();
    assert!(!Arc::ptr_eq(&active, &repaired));
    fs::write(&second, b"fake").unwrap();
    assert_eq!(
        registry.pack_proof("season").await,
        Err("v1_piece_mismatch")
    );
    assert!(repaired.corrupt() && repaired.retired.is_cancelled());
    assert_eq!(registry.status().await["jobs"][0]["state"], "held");
    assert_eq!(add().await, Err("job_held"));
    assert_eq!(first.metadata().unwrap().ino(), inode);
    broker.abort();
}
