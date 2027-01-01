//! Private synthetic jobs, Unix sockets and opt-in loopback tracker fixtures.
#![cfg(unix)]
use monarr_bt::{
    bencode::BencodeValue::{self, Bytes, Dict, Int, List},
    merkle::{compute_file_merkle_root, compute_piece_merkle_root},
    metainfo::TorrentMetainfo,
    mycelium::sha1_bytes,
    storage_io::{ensure_no_symlink_escape, probe_storage_writable, DiskIoEngine, PieceMap},
    wire::{Handshake, PeerMessage},
};
use monarr_storage::payload::{serve, Client};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::{Child, Command},
    time::{sleep, timeout},
};

const BIN: &str = env!("CARGO_BIN_EXE_monarrbt");
const PIECE: usize = 16384;

#[path = "support/seed_sessions.rs"]
mod seed_sessions;

fn torrent(tracker: &str, data: &[u8], split: Option<usize>) -> Vec<u8> {
    let mut info = BTreeMap::from([
        (b"name".to_vec(), Bytes(b"sample".to_vec())),
        (b"piece length".to_vec(), Int(PIECE as i64)),
        (
            b"pieces".to_vec(),
            Bytes(data.chunks(PIECE).flat_map(sha1_bytes).collect()),
        ),
        (b"private".to_vec(), Int(1)),
    ]);
    if let Some(split) = split {
        let files = [split, data.len() - split]
            .into_iter()
            .enumerate()
            .map(|(i, len)| {
                Dict(BTreeMap::from([
                    (b"length".to_vec(), Int(len as i64)),
                    (
                        b"path".to_vec(),
                        List(vec![Bytes(format!("{i}").into_bytes())]),
                    ),
                ]))
            })
            .collect();
        info.insert(b"files".to_vec(), List(files));
    } else {
        info.insert(b"length".to_vec(), Int(data.len() as i64));
    }
    envelope(tracker, Dict(info))
}

fn envelope(tracker: &str, info: BencodeValue) -> Vec<u8> {
    Dict(BTreeMap::from([
        (
            b"announce".to_vec(),
            Bytes(format!("https://{tracker}.invalid/announce").into_bytes()),
        ),
        (b"info".to_vec(), info),
    ]))
    .encode()
}

fn v2_pack(short: &[u8], data: &[u8], hybrid: bool) -> Vec<u8> {
    let pieces: Vec<_> = data
        .chunks(PIECE)
        .map(|p| compute_piece_merkle_root(p, PIECE))
        .collect();
    let layer = compute_file_merkle_root(&pieces, PIECE);
    let leaf = |size: usize, hash: [u8; 32]| {
        Dict(BTreeMap::from([(
            vec![],
            Dict(BTreeMap::from([
                (b"length".to_vec(), Int(size as i64)),
                (b"pieces root".to_vec(), Bytes(hash.to_vec())),
            ])),
        )]))
    };
    let mut info = BTreeMap::from([
        (b"name".to_vec(), Bytes(b"season".to_vec())),
        (b"meta version".to_vec(), Int(2)),
        (b"piece length".to_vec(), Int(PIECE as i64)),
        (b"private".to_vec(), Int(1)),
        (
            b"file tree".to_vec(),
            Dict(BTreeMap::from([
                (
                    b"a".to_vec(),
                    leaf(short.len(), Sha256::digest(short).into()),
                ),
                (b"b".to_vec(), leaf(data.len(), layer)),
            ])),
        ),
    ]);
    if hybrid {
        let file = |name: &str, length: usize| {
            let mut item = BTreeMap::from([
                (b"length".to_vec(), Int(length as i64)),
                (
                    b"path".to_vec(),
                    List(vec![Bytes(name.as_bytes().to_vec())]),
                ),
            ]);
            if name == "pad" {
                item.insert(b"attr".to_vec(), Bytes(vec![b'p']));
            }
            Dict(item)
        };
        let mut joined = short.to_vec();
        joined.resize(PIECE, 0);
        joined.extend(data);
        info.insert(
            b"files".to_vec(),
            List(vec![
                file("a", short.len()),
                file("pad", PIECE - short.len()),
                file("b", data.len()),
            ]),
        );
        info.insert(
            b"pieces".to_vec(),
            Bytes(joined.chunks(PIECE).flat_map(sha1_bytes).collect()),
        );
    }
    Dict(BTreeMap::from([
        (
            b"announce".to_vec(),
            Bytes(b"https://v2.invalid/announce".to_vec()),
        ),
        (b"info".to_vec(), Dict(info)),
        (
            b"piece layers".to_vec(),
            Dict(BTreeMap::from([(layer.to_vec(), Bytes(pieces.concat()))])),
        ),
    ]))
    .encode()
}

async fn ready(path: &Path) {
    timeout(Duration::from_secs(20), async {
        while UnixStream::connect(path).await.is_err() {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("test owner did not start");
}

async fn bt(path: &Path) -> Child {
    bt_with_trackers(path, &[]).await
}

async fn bt_with_trackers(path: &Path, origins: &[&str]) -> Child {
    bt_with_policy(path, origins, false).await
}

async fn bt_with_policy(path: &Path, origins: &[&str], resume: bool) -> Child {
    let socket = path.join("bt.sock");
    let mut command = Command::new(BIN);
    if !origins.is_empty() {
        command.arg("serve").arg("--allow-loopback-fixtures");
        for origin in origins {
            command.arg("--allow-tracker").arg(origin);
        }
    } else {
        command.arg("serve");
    }
    if resume {
        command.arg("--resume-seeding");
    }
    let child = command
        .arg("--state")
        .arg(path.join("bt"))
        .arg("--socket")
        .arg(&socket)
        .arg("--storage")
        .arg(path.join("store.sock"))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    ready(&socket).await;
    child
}

async fn connect(path: &Path, request: Value) -> (Value, BufReader<UnixStream>) {
    let mut stream = BufReader::new(UnixStream::connect(path.join("bt.sock")).await.unwrap());
    let mut line = request.to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).await.unwrap();
    let mut reply = String::new();
    timeout(Duration::from_secs(10), stream.read_line(&mut reply))
        .await
        .unwrap()
        .unwrap();
    (serde_json::from_str(&reply).unwrap(), stream)
}

async fn call(path: &Path, request: Value) -> Value {
    connect(path, request).await.0
}

async fn open_peer(
    path: &Path,
    job: &str,
    info_hash: [u8; 20],
) -> ([u8; 20], BufReader<UnixStream>) {
    let (reply, mut stream) = connect(path, json!({"action":"peer","job":job})).await;
    assert_eq!(reply["protocol"], "bittorrent", "{reply}");
    let handshake = Handshake::new(info_hash, [7; 20], false);
    stream.write_all(&handshake.encode()).await.unwrap();
    let actual = Handshake::read_from(&mut stream).await.unwrap();
    assert_eq!(actual.info_hash, info_hash);
    assert_eq!(actual.reserved, [0; 8]);
    assert_eq!(
        PeerMessage::read_from(&mut stream).await.unwrap(),
        PeerMessage::Bitfield(vec![0b11100000])
    );
    PeerMessage::Interested.write_to(&mut stream).await.unwrap();
    assert_eq!(
        PeerMessage::read_from(&mut stream).await.unwrap(),
        PeerMessage::Unchoke
    );
    (actual.peer_id, stream)
}

async fn peer(path: &Path, job: &str, info_hash: [u8; 20], expected: &[u8]) -> [u8; 20] {
    let (id, mut stream) = open_peer(path, job, info_hash).await;
    PeerMessage::Request {
        index: 0,
        begin: 0,
        length: expected.len() as u32,
    }
    .write_to(&mut stream)
    .await
    .unwrap();
    assert_eq!(
        PeerMessage::read_from(&mut stream).await.unwrap(),
        PeerMessage::Piece {
            index: 0,
            begin: 0,
            block: bytes::Bytes::copy_from_slice(expected)
        }
    );
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_seed_pieces_before_and_after_restart() {
    timeout(Duration::from_secs(90), exercise()).await.unwrap();
}

async fn exercise() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let payload: Vec<u8> = (0..2 * PIECE + 5).map(|i| (i % 251) as u8).collect();
    let episode = pool.join("episode");
    fs::write(&episode, &payload).unwrap();
    let before = episode.metadata().unwrap();
    let a = torrent("a", &payload, None);
    let b = torrent("b", &payload, None);
    let hash = TorrentMetainfo::from_bytes(&a).unwrap().info_hash_v1;
    assert_eq!(hash, TorrentMetainfo::from_bytes(&b).unwrap().info_hash_v1);
    fs::write(root.join("a.torrent"), &a).unwrap();
    fs::write(root.join("b.torrent"), &b).unwrap();
    let storage = root.join("store.sock");
    let store = Client::new(&storage);
    let state = root.join("storage");
    let broker = tokio::spawn(async move {
        serve(&storage, &state, &pool, false).await.unwrap();
    });
    ready(&root.join("store.sock")).await;
    // Native BT cannot enter an enrolled pool, even with a save root above it.
    assert!(probe_storage_writable(&root.join("pool"), 0).is_err());
    assert!(ensure_no_symlink_escape(root, &episode).is_err());
    let map = PieceMap::from_metainfo(
        &TorrentMetainfo::from_bytes(&a).unwrap(),
        &root.join("pool"),
    );
    assert!(DiskIoEngine::new(0)
        .preallocate_files(map.into())
        .await
        .is_err());
    assert!(!root.join("pool/sample").exists());
    let mut child = bt(root).await;
    let command = |job: &str, meta: &str| json!({"action":"add","job":job,"metainfo":root.join(meta),"files":[episode]});
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["storage_ready"], true, "{status}");
    assert_eq!(status["network_announces"], false);
    assert_eq!(
        call(root, json!({"action":"bindings"})).await["error"],
        "mycelium_not_paired"
    );
    let first = call(root, command("a", "a.torrent")).await;
    assert_eq!(first["verified"], true, "{first}");
    assert_eq!(
        first["receipts"][0]["sha256"],
        hex::encode(Sha256::digest(&payload))
    );
    assert_eq!(
        call(root, command("a", "a.torrent")).await["replayed"],
        true
    );
    assert_eq!(
        call(root, command("a", "b.torrent")).await["error"],
        "job_conflict"
    );
    let second = call(root, command("b", "b.torrent")).await;
    assert_eq!(second["verified"], true, "{second}");
    assert_eq!(first["objects"], second["objects"]);
    let health = store.health().await.unwrap();
    assert_eq!((health.objects, health.bindings, health.writers), (1, 2, 0));
    let (ida, idb) = tokio::join!(
        peer(root, "a", hash, &payload[..PIECE]),
        peer(root, "b", hash, &payload[..PIECE])
    );
    assert_ne!(ida, idb);
    let (reply, mut stream) = connect(root, json!({"action":"read","job":"a","index":2})).await;
    assert_eq!(reply["bytes"], 5);
    let mut tail = vec![];
    stream.read_to_end(&mut tail).await.unwrap();
    assert_eq!(tail, &payload[2 * PIECE..]);
    let cli = Command::new(BIN)
        .arg("--socket")
        .arg(root.join("bt.sock"))
        .arg("status")
        .output()
        .await
        .unwrap();
    assert!(cli.status.success(), "{:?}", cli.stderr);
    let visible: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(visible["jobs"].as_array().unwrap().len(), 2);
    for marker in ["invalid/announce", "episode", &hex::encode(hash)] {
        assert!(!visible.to_string().contains(marker));
    }
    let inverse = Command::new(BIN)
        .arg("--socket")
        .arg(root.join("bt.sock"))
        .args(["add-objects", "inverse"])
        .arg(root.join("a.torrent"))
        .arg(first["objects"][0].as_str().unwrap())
        .output()
        .await
        .unwrap();
    assert!(inverse.status.success(), "{:?}", inverse.stderr);
    let matching: Value = serde_json::from_slice(&inverse.stdout).unwrap();
    assert_eq!(matching["receipts"], first["receipts"]);
    assert!(!matching.to_string().contains("episode"));
    let by_id = |job: &str, meta: &str| json!({"action":"add_objects","job":job,"metainfo":root.join(meta),"objects":first["objects"]});
    assert_eq!(
        call(root, by_id("inverse", "a.torrent")).await["replayed"],
        true
    );
    child.kill().await.unwrap();
    let mut child = bt(root).await;
    peer(root, "b", hash, &payload[..PIECE]).await;
    peer(root, "inverse", hash, &payload[..PIECE]).await;
    let (_, mut idle_reader) = open_peer(root, "inverse", hash).await;
    assert_eq!(store.health().await.unwrap().bindings, 3);
    assert_eq!(
        call(root, json!({"action":"detach","job":"inverse"})).await["detached"],
        true
    );
    // An idle peer cannot retain a retired job's descriptor indefinitely.
    assert_eq!(
        timeout(Duration::from_secs(3), idle_reader.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(store.health().await.unwrap().bindings, 2);
    assert_eq!(
        call(root, json!({"action":"detach","job":"a"})).await["detached"],
        true
    );
    assert_eq!(store.health().await.unwrap().bindings, 1);
    assert_eq!(
        call(root, json!({"action":"piece","job":"a","index":0})).await["error"],
        "unknown_job"
    );
    let mut corrupt = payload.clone();
    corrupt[21] ^= 3;
    fs::write(root.join("wrong.torrent"), torrent("bad", &corrupt, None)).unwrap();
    assert_eq!(
        call(root, command("bad", "wrong.torrent")).await["error"],
        "v1_piece_mismatch"
    );
    assert_eq!(
        call(root, by_id("bad-inverse", "wrong.torrent")).await["error"],
        "v1_piece_mismatch"
    );
    assert_eq!(store.health().await.unwrap().bindings, 1);
    let short = b"short episode";
    let next = root.join("pool/short");
    fs::write(&next, short).unwrap();
    let season = [&short[..], &payload].concat();
    let pack = torrent("pack", &season, Some(short.len()));
    let info = TorrentMetainfo::from_bytes(&pack).unwrap().info_hash_v1;
    fs::write(root.join("pack.torrent"), &pack).unwrap();
    let bound=call(root,json!({"action":"add","job":"pack","metainfo":root.join("pack.torrent"),"files":["short","episode"]})).await;
    assert_eq!(bound["verified"], true, "{bound}");
    assert_eq!(bound["objects"][1], first["objects"][0]);
    peer(root, "pack", info, &season[..PIECE]).await;
    for (name, hybrid) in [("v2", false), ("hybrid", true)] {
        let torrent = root.join(format!("{name}.torrent"));
        fs::write(&torrent, v2_pack(short, &payload, hybrid)).unwrap();
        let added = call(
            root,
            json!({"action":"add","job":name,"metainfo":torrent,"files":[next,episode]}),
        )
        .await;
        assert_eq!(added["objects"], bound["objects"], "{added}");
        let first = call(root, json!({"action":"piece","job":name,"index":0})).await;
        assert_eq!(first["bytes"], if hybrid { PIECE } else { short.len() });
        let last = call(root, json!({"action":"piece","job":name,"index":3})).await;
        assert_eq!(
            last["sha256"],
            hex::encode(Sha256::digest(&payload[2 * PIECE..]))
        );
        assert_eq!(
            call(root, json!({"action":"detach","job":name})).await["detached"],
            true
        );
    }
    let health = store.health().await.unwrap();
    assert_eq!((health.objects, health.bindings, health.writers), (2, 3, 0));
    broker.abort();
    let _ = broker.await;
    assert_eq!(
        call(root, json!({"action":"status"})).await["storage_ready"],
        false
    );
    assert_eq!(
        call(root, json!({"action":"detach","job":"b"})).await["error"],
        "storage_unavailable"
    );
    peer(root, "b", hash, &payload[..PIECE]).await;
    // Broker-relative paths remain readable across a multi-file boundary.
    peer(root, "pack", info, &season[..PIECE]).await;
    // Connecting a new pool on the old socket must never release the old
    // owner's persistent references or replace a still-running pinned job.
    let other = root.join("other");
    let state = root.join("other-state");
    let storage = root.join("store.sock");
    fs::create_dir(&other).unwrap();
    let replacement = tokio::spawn(async move {
        serve(&storage, &state, &other, false).await.unwrap();
    });
    ready(&root.join("store.sock")).await;
    assert_eq!(
        call(root, json!({"action":"detach","job":"b"})).await["error"],
        "wrong_storage_pool"
    );
    assert_eq!(
        store.health().await.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let other_health = Client::new(root.join("store.sock")).health().await.unwrap();
    assert_eq!(
        (
            other_health.objects,
            other_health.bindings,
            other_health.writers
        ),
        (0, 0, 0)
    );
    peer(root, "b", hash, &payload[..PIECE]).await;
    replacement.abort();
    let _ = replacement.await;
    assert_eq!(fs::read(&episode).unwrap(), payload);
    let after = episode.metadata().unwrap();
    assert_eq!(
        (before.dev(), before.ino(), before.nlink()),
        (after.dev(), after.ino(), after.nlink())
    );
    // A changed pinned file must fail re-verification even if the storage owner is down.
    fs::write(&episode, corrupt).unwrap();
    assert_eq!(
        call(root, json!({"action":"piece","job":"b","index":0})).await["error"],
        "v1_piece_mismatch"
    );
    assert_eq!(
        call(root, json!({"action":"piece","job":"b","index":2})).await["error"],
        "job_held"
    );
    child.kill().await.unwrap();
}
