//! Explicit loopback-only pilots. The real client exchanges HTTP tracker
//! requests and standard TCP BitTorrent messages against synthetic fixtures.
use super::*;
use monarr_bt::{bencode::decode, policy::compiled_wire_user_agent};
use percent_encoding::percent_decode_str;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    sync::Notify,
    task::JoinHandle,
};

#[path = "recovery.rs"]
mod recovery;

#[path = "pack_replay.rs"]
mod pack_replay;

#[path = "unseed_periodic.rs"]
mod unseed_periodic;

#[derive(Clone)]
enum Reply {
    Peers(Vec<u16>),
    TimedPeers(Vec<u16>, Arc<Mutex<Option<i64>>>),
    Body(Vec<u8>),
    Denied,
    Redirect(String),
    Busy,
    Deferred,
    RetryLater,
    Delayed(Arc<Notify>),
}

impl Reply {
    fn bytes(self, tracker_id: &[u8]) -> Vec<u8> {
        let body=match self {
            Self::Body(raw)=>raw,
            Self::TimedPeers(ports,first_get)=>{
                first_get.lock().unwrap().get_or_insert_with(|| chrono::Utc::now().timestamp());
                return Self::Peers(ports).bytes(tracker_id);
            }
            Self::Peers(ports)=>{
                let mut raw=vec![];
                for port in ports {
                    raw.extend([127,0,0,1]);
                    raw.extend(port.to_be_bytes());
                }
                Dict(BTreeMap::from([
                    (b"interval".to_vec(),Int(1)),
                    (b"min interval".to_vec(),Int(1)),
                    (b"peers".to_vec(),Bytes(raw)),
                    (b"tracker id".to_vec(),Bytes(tracker_id.to_vec())),
                ])).encode()
            }
            Self::Denied=> Dict(BTreeMap::from([(b"failure reason".to_vec(),Bytes(b"denied secret".to_vec()))])).encode(),
            Self::Busy=>return b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_vec(),
            Self::Deferred=>return b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: 24\r\n\r\ndeferred for maintenance".to_vec(),
            Self::RetryLater=>return b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_vec(),
            Self::Delayed(_)=>return Self::Peers(Vec::new()).bytes(tracker_id),
            Self::Redirect(url)=>return format!("HTTP/1.1 302 Found\r\nLocation: {url}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").into_bytes(),
        };
        let mut bytes = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend(body);
        bytes
    }
}

type Query = BTreeMap<String, Vec<u8>>;

#[derive(Default)]
struct UpdateGate {
    received: Notify,
    release: Notify,
}

struct Tracker {
    origin: String,
    reply: Arc<Mutex<Reply>>,
    events: Arc<Mutex<Vec<Query>>>,
    worker: JoinHandle<()>,
}
impl Drop for Tracker {
    fn drop(&mut self) {
        self.worker.abort();
    }
}
impl Tracker {
    async fn new(reply: Reply) -> Self {
        Self::with_update(reply, None).await
    }

    async fn with_update(reply: Reply, mut update: Option<(Arc<UpdateGate>, Reply)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let reply = Arc::new(Mutex::new(reply));
        let events = Arc::new(Mutex::new(vec![]));
        let seen = events.clone();
        let responses = reply.clone();
        let worker = tokio::spawn(async move {
            let mut inflight = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let url = line.split_ascii_whitespace().nth(1).unwrap();
                let query = url.strip_prefix("/announce?").unwrap();
                let mut params = Query::new();
                for pair in query.split('&') {
                    let (key, value) = pair.split_once('=').unwrap();
                    assert!(params
                        .insert(key.to_owned(), percent_decode_str(value).collect())
                        .is_none());
                }
                let mut ua = false;
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("user-agent") {
                            assert_eq!(value.trim(), compiled_wire_user_agent());
                            ua = true;
                        }
                    }
                }
                assert!(ua);
                let reply = responses.lock().unwrap().clone();
                let periodic = !params.contains_key("event");
                seen.lock().unwrap().push(params);
                if periodic {
                    if let Some((gate, late)) = update.take() {
                        // Keep accepting other GETs while the update hangs. A
                        // premature stopped request must be visible to the test.
                        inflight.spawn(async move {
                            gate.received.notify_one();
                            gate.release.notified().await;
                            let _ = stream.write_all(&late.bytes(b"renewed/1=")).await;
                        });
                        continue;
                    }
                }
                if let Reply::Delayed(notify) = &reply {
                    notify.notified().await;
                }
                let _ = stream.write_all(&reply.bytes(b"session")).await;
            }
        });
        Self {
            origin,
            events,
            reply,
            worker,
        }
    }

    fn announce(&self) -> String {
        format!("{}/announce?passkey=fixture-secret", self.origin)
    }

    fn events(&self) -> Vec<Query> {
        self.events.lock().unwrap().clone()
    }

    fn set(&self, reply: Reply) {
        *self.reply.lock().unwrap() = reply;
    }

    fn write_torrent(
        &self,
        root: &Path,
        job: &str,
        payload: &[u8],
        suffix: &str,
    ) -> (PathBuf, [u8; 20]) {
        let Dict(mut meta) = decode(&torrent("test", payload, None)).unwrap() else {
            panic!()
        };
        meta.insert(
            b"announce".to_vec(),
            Bytes(format!("{}{suffix}", self.announce()).into_bytes()),
        );
        let raw = Dict(meta).encode();
        let hash = TorrentMetainfo::from_bytes(&raw).unwrap().info_hash_v1;
        let path = root.join(format!("{job}.torrent"));
        fs::write(&path, raw).unwrap();
        (path, hash)
    }

    async fn add(&self, root: &Path, job: &str, payload: &[u8], suffix: &str) -> [u8; 20] {
        let (path, hash) = self.write_torrent(root, job, payload, suffix);
        let reply = call(
            root,
            json!({"action":"add","job":job,"metainfo":path,"files":[root.join("pool/sample")]}),
        )
        .await;
        assert_eq!(reply["verified"], true, "{reply}");
        hash
    }

    async fn activate(&self, root: &Path, job: &str) -> Value {
        call(
            root,
            json!({"action":"seed","job":job,"tracker":self.origin,"listen":"127.0.0.1:0"}),
        )
        .await
    }
}

async fn block(stream: &mut TcpStream, payload: &[u8], len: u32) {
    PeerMessage::Request {
        index: 0,
        begin: 17,
        length: len,
    }
    .write_to(stream)
    .await
    .unwrap();
    assert_eq!(
        PeerMessage::read_from(stream).await.unwrap(),
        PeerMessage::Piece {
            index: 0,
            begin: 17,
            block: bytes::Bytes::copy_from_slice(&payload[17..17 + len as usize])
        }
    );
}

async fn finish_handshake(stream: &mut TcpStream) {
    assert_eq!(
        PeerMessage::read_from(stream).await.unwrap(),
        PeerMessage::Bitfield(vec![0b11000000])
    );
    PeerMessage::Interested.write_to(stream).await.unwrap();
    assert_eq!(
        PeerMessage::read_from(stream).await.unwrap(),
        PeerMessage::Unchoke
    );
}

async fn accepted(listener: &TcpListener, hash: [u8; 20], tracker: &Tracker) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let hello = Handshake::read_from(&mut stream).await.unwrap();
    assert_eq!(hello.info_hash, hash);
    assert_eq!(hello.reserved, [0; 8]);
    let first = &tracker.events()[0];
    assert_eq!(first["peer_id"], hello.peer_id);
    assert_eq!(first["info_hash"], hash);
    assert_eq!(first["event"], b"started");
    for key in ["uploaded", "downloaded", "left"] {
        assert_eq!(first[key], b"0");
    }
    assert_eq!(first["passkey"], b"fixture-secret");
    stream
        .write_all(&Handshake::new(hash, [7; 20], false).encode())
        .await
        .unwrap();
    finish_handshake(&mut stream).await;
    stream
}

async fn closed(stream: &mut TcpStream) {
    let mut data = [0; 1];
    let read = timeout(Duration::from_secs(5), stream.read(&mut data))
        .await
        .unwrap();
    assert!(matches!(read, Ok(0) | Err(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn authenticated_tracker_sessions_are_explicit_and_isolated() {
    timeout(Duration::from_secs(80), exercise_trackers())
        .await
        .unwrap();
}

async fn exercise_trackers() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let data: Vec<_> = (0..PIECE + 173).map(|i| (i % 251) as u8).collect();
    let media = pool.join("sample");
    fs::write(&media, &data).unwrap();
    let original = media.metadata().unwrap().ino();
    let owner = || {
        let storage = root.join("store.sock");
        let state = root.join("storage");
        let pool = pool.clone();
        tokio::spawn(async move { serve(&storage, &state, &pool, false).await.unwrap() })
    };
    let broker = owner();
    ready(&root.join("store.sock")).await;
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let allowed_inbound = TcpSocket::new_v4().unwrap();
    allowed_inbound
        .bind("127.0.0.1:0".parse().unwrap())
        .unwrap();
    let a = Tracker::new(Reply::Peers(vec![
        first.local_addr().unwrap().port(),
        allowed_inbound.local_addr().unwrap().port(),
    ]))
    .await;
    let b = Tracker::new(Reply::Peers(vec![second.local_addr().unwrap().port()])).await;
    let denied = Tracker::new(Reply::Denied).await;
    let mut child = bt(root).await;
    let (a_path, hash) = a.write_torrent(root, "a", &data, "");
    let original_job = call(
        root,
        json!({"action":"add","job":"a","metainfo":a_path,"files":[media]}),
    )
    .await;
    assert_eq!(original_job["verified"], true, "{original_job}");
    assert_eq!(a.activate(root, "a").await["ok"], false);
    assert!(a.events().is_empty());
    child.kill().await.unwrap();
    let origins = [a.origin.as_str(), b.origin.as_str(), denied.origin.as_str()];
    let mut child = bt_with_trackers(root, &origins).await;
    let (b_path, other_hash) = b.write_torrent(root, "b", &data, "");
    assert_eq!(hash, other_hash);
    // B has only an object ID. No absolute path can be reopened on its behalf.
    let reused = call(root,
        json!({"action":"add_objects","job":"b","metainfo":b_path,"objects":original_job["objects"]})).await;
    assert_eq!(reused["verified"], true, "{reused}");
    assert_eq!(reused["receipts"], original_job["receipts"]);
    a.add(root, "duplicate", &data, "").await;
    a.add(root, "query", &data, "&uploaded=50").await;
    denied.add(root, "denied", &data, "").await;
    assert_eq!(
        a.activate(root, "b").await["error"],
        "tracker_not_authorized"
    );
    assert_eq!(
        a.activate(root, "query").await["error"],
        "tracker_not_authorized"
    );
    let occupied = call(
        root,
        json!({"action":"seed","job":"a","tracker":a.origin,
        "listen":first.local_addr().unwrap()}),
    )
    .await;
    assert_eq!(occupied["error"], "listener_busy");
    assert!(a.events().is_empty() && b.events().is_empty());
    let refused = denied.activate(root, "denied").await;
    assert_eq!(refused["error"], "tracker_declined", "{refused}");
    assert!(!refused.to_string().contains("secret"));
    denied.set(Reply::Redirect(a.announce()));
    assert_eq!(denied.activate(root, "denied").await["ok"], false);
    assert!(a.events().is_empty(), "followed a private tracker redirect");
    let wrong = TcpListener::bind("127.0.0.1:0").await.unwrap();
    denied.set(Reply::Peers(vec![wrong.local_addr().unwrap().port()]));
    assert_eq!(denied.activate(root, "denied").await["ok"], true);
    let (mut foreign, _) = wrong.accept().await.unwrap();
    assert_eq!(
        Handshake::read_from(&mut foreign).await.unwrap().info_hash,
        hash
    );
    foreign
        .write_all(&Handshake::new([2; 20], [3; 20], false).encode())
        .await
        .unwrap();
    closed(&mut foreign).await;
    denied.set(Reply::Denied);
    let started = a.activate(root, "a").await;
    assert_eq!(started["ok"], true, "{started}");
    let port = started["session"]["port"].as_u64().unwrap() as u16;
    let mut peer_a = accepted(&first, hash, &a).await;
    assert_eq!(a.activate(root, "a").await["replayed"], true);
    assert_eq!(
        a.activate(root, "duplicate").await["error"],
        "session_conflict"
    );
    assert_eq!(
        call(root, json!({"action":"detach","job":"a"})).await["error"],
        "unseed_required"
    );
    let started_b = b.activate(root, "b").await;
    assert_eq!(started_b["ok"], true, "{started_b}");
    assert_ne!(started_b["session"]["port"], port);
    let mut peer_b = accepted(&second, hash, &b).await;
    assert_ne!(a.events()[0]["peer_id"], b.events()[0]["peer_id"]);
    assert_ne!(a.events()[0]["key"], b.events()[0]["key"]);
    let mut stranger = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let _ = stranger
        .write_all(&Handshake::new(hash, [8; 20], false).encode())
        .await;
    closed(&mut stranger).await;
    // The tracker listed this exact source endpoint. Exercise simultaneous
    // open while the seed may also be dialing that same authorized address.
    timeout(Duration::from_secs(4), async {
        while a.events().len() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut inbound = allowed_inbound
        .connect(([127, 0, 0, 1], port).into())
        .await
        .unwrap();
    inbound
        .write_all(&Handshake::new(hash, [10; 20], false).encode())
        .await
        .unwrap();
    let hello = Handshake::read_from(&mut inbound).await.unwrap();
    assert_eq!(hello.peer_id, a.events()[0]["peer_id"].as_slice());
    finish_handshake(&mut inbound).await;
    block(&mut inbound, &data, 34).await;
    block(&mut peer_a, &data, 307).await;
    assert_eq!(a.events()[1]["trackerid"], b"session");
    assert!(!a.events()[1].contains_key("event"));
    broker.abort();
    let _ = broker.await;
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["storage_ready"], false);
    assert!(status["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|job| job["pinned"] == true && job["state"] == "verified"));
    // A different piece proves a cold pinned read during the outage.
    PeerMessage::Request {
        index: 1,
        begin: 0,
        length: 173,
    }
    .write_to(&mut peer_a)
    .await
    .unwrap();
    assert_eq!(
        PeerMessage::read_from(&mut peer_a).await.unwrap(),
        PeerMessage::Piece {
            index: 1,
            begin: 0,
            block: bytes::Bytes::copy_from_slice(&data[PIECE..])
        }
    );
    block(&mut peer_a, &data, 231).await;
    // The first actual piece requested of the object-only job is uncached.
    block(&mut peer_b, &data, 53).await;
    // Keep storage offline over a lease renewal. Both sessions should still
    // announce their real counters without a second started event.
    timeout(Duration::from_secs(5), async {
        while !b
            .events()
            .iter()
            .any(|q| !q.contains_key("event") && q["uploaded"] == b"53")
            || !a
                .events()
                .iter()
                .any(|q| !q.contains_key("event") && q["uploaded"] == b"745")
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let broker = owner();
    ready(&root.join("store.sock")).await;
    block(&mut peer_b, &data, 81).await;
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["network_announces"], true);
    assert!(!status.to_string().contains("secret"));
    let removed = call(root, json!({"action":"unseed","job":"denied"})).await;
    assert_eq!(removed["tracker_acknowledged"], false, "{removed}");
    assert_eq!(removed["uploaded"], 0);
    // A revoked endpoint must lose its active connection. The other
    // tracker's same-hash session continues through the policy change.
    b.set(Reply::Peers(vec![]));
    closed(&mut peer_b).await;
    block(&mut peer_a, &data, 117).await;
    let stopped = call(root, json!({"action":"unseed","job":"a"})).await;
    assert_eq!(stopped["tracker_acknowledged"], true, "{stopped}");
    assert_eq!(stopped["uploaded"], 862);
    closed(&mut peer_a).await;
    closed(&mut inbound).await;
    let requests = a.events();
    let last = requests.last().unwrap();
    assert_eq!(last["event"], b"stopped");
    assert_eq!(last["uploaded"], b"862");
    assert_eq!(last["downloaded"], b"0");
    assert_eq!(last["left"], b"0");
    assert_eq!(last["key"], requests[0]["key"]);
    assert!(requests
        .iter()
        .all(|q| q["peer_id"] == requests[0]["peer_id"]));
    assert!(!b
        .events()
        .iter()
        .any(|q| q.get("event").is_some_and(|ev| ev == b"stopped")));
    child.kill().await.unwrap();
    let mut child = bt_with_trackers(root, &origins).await;
    assert_eq!(
        call(root, json!({"action":"status"})).await["sessions"],
        json!([])
    );
    assert_eq!(media.metadata().unwrap().ino(), original);
    assert_eq!(fs::read(media).unwrap(), data);
    child.kill().await.unwrap();
    broker.abort();
}

async fn until_status(root: &Path, check: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(8), async {
        loop {
            let status = call(root, json!({"action":"status"})).await;
            if check(&status) {
                return status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restart did not reach expected state")
}

async fn durable_seed(root: &Path, tracker: &Tracker) -> Value {
    let output = Command::new(BIN)
        .arg("--socket")
        .arg(root.join("bt.sock"))
        .args([
            "seed",
            "a",
            "--tracker",
            &tracker.origin,
            "--listen",
            "127.0.0.1:0",
            "--resume-on-restart",
        ])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn durable_restart_requires_opt_in_and_current_authority() {
    timeout(Duration::from_secs(90), exercise_restart())
        .await
        .unwrap();
}

async fn exercise_restart() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let data: Vec<_> = (0..PIECE + 173).map(|i| (i % 251) as u8).collect();
    let media = pool.join("sample");
    fs::write(&media, &data).unwrap();
    let before = media.metadata().unwrap();
    let owner = || {
        let storage = root.join("store.sock");
        let state = root.join("storage");
        let pool = pool.clone();
        tokio::spawn(async move { serve(&storage, &state, &pool, false).await.unwrap() })
    };
    let broker = owner();
    ready(&root.join("store.sock")).await;
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let b = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let mut child = bt_with_trackers(root, &origins).await;
    let hash = a.add(root, "a", &data, "").await;
    b.add(root, "b", &data, "").await;
    assert_eq!(b.activate(root, "b").await["ok"], true);
    child.kill().await.unwrap();

    // Simulate a pre-upgrade profile. Neither migration nor daemon-wide
    // permission confers a per-job network grant.
    let journal = root.join("bt/jobs.sqlite3");
    rusqlite::Connection::open(&journal)
        .unwrap()
        .execute_batch("DROP TABLE seed_restart; PRAGMA user_version=1;")
        .unwrap();
    let mut child = bt_with_policy(root, &origins, true).await;
    let idle = call(root, json!({"action":"status"})).await;
    assert_eq!(idle["resume_jobs"], json!([]));
    assert_eq!(idle["sessions"], json!([]));
    let active = durable_seed(root, &a).await;
    assert_eq!(active["session"]["resume_on_restart"], true);
    assert_eq!(durable_seed(root, &a).await["replayed"], true);
    assert_eq!(a.activate(root, "a").await["error"], "unseed_required");
    let old_id = a.events()[0]["peer_id"].clone();
    child.kill().await.unwrap();

    // The operator must explicitly opt in on this boot. A matching origin
    // alone does not grant permission, and fixture mode cannot be inherited.
    let mut child = bt_with_trackers(root, &origins).await;
    let idle = call(root, json!({"action":"status"})).await;
    assert_eq!(idle["resume_seeding"], false);
    assert_eq!(idle["resume_jobs"], json!(["a"]));
    assert_eq!(idle["sessions"], json!([]));
    assert!(!idle.to_string().contains("fixture-secret"));
    assert!(!idle.to_string().contains(&a.origin));
    assert_eq!(
        call(root, json!({"action":"detach","job":"a"})).await["error"],
        "unseed_required"
    );
    child.kill().await.unwrap();
    for allow in [&[][..], &[b.origin.as_str()][..]] {
        let mut child = bt_with_policy(root, allow, true).await;
        let denied = until_status(root, |s| {
            s["resume_failures"]["a"] == "tracker_not_authorized"
        })
        .await;
        assert_eq!(denied["sessions"], json!([]));
        child.kill().await.unwrap();
    }
    // A changed announce credential with unchanged info hash must never
    // inherit the old profile's permission.
    let original = fs::read(root.join("a.torrent")).unwrap();
    let (other, other_hash) = a.write_torrent(root, "other", &data, "&changed=1");
    assert_eq!(hash, other_hash);
    let set_metadata = |bytes: &[u8]| {
        rusqlite::Connection::open(&journal)
            .unwrap()
            .execute("UPDATE jobs SET metainfo=?1 WHERE name='a'", [bytes])
            .unwrap();
    };
    set_metadata(&fs::read(other).unwrap());
    let mut child = bt_with_policy(root, &origins, true).await;
    until_status(root, |s| s["resume_failures"]["a"] == "unseed_required").await;
    child.kill().await.unwrap();
    set_metadata(&original);

    broker.abort();
    let _ = broker.await;
    let mut child = bt_with_policy(root, &origins, true).await;
    let held = until_status(root, |s| s["resume_failures"]["a"] == "storage_unavailable").await;
    assert_eq!(held["storage_ready"], false);
    assert_eq!(held["sessions"], json!([]));
    child.kill().await.unwrap();
    let broker = owner();
    ready(&root.join("store.sock")).await;
    for tracker in [&a, &b] {
        assert_eq!(
            tracker
                .events()
                .iter()
                .filter(|e| e.get("event").is_some_and(|s| s == b"started"))
                .count(),
            1
        );
    }

    // With both opt-ins re-admit only A and prove a new tracker session
    // serves a cold peer request, with no inherited wire identity or counters.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    a.set(Reply::Peers(vec![listener.local_addr().unwrap().port()]));
    a.events.lock().unwrap().clear();
    let mut child = bt_with_policy(root, &origins, true).await;
    let mut peer = accepted(&listener, hash, &a).await;
    assert_ne!(a.events()[0]["peer_id"], old_id);
    block(&mut peer, &data, 517).await;
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(status["sessions"][0]["job"], "a");
    assert_eq!(status["resume_failures"], json!({}));
    let stop = call(root, json!({"action":"unseed","job":"a"})).await;
    assert_eq!(stop["resume_revoked"], true);
    assert_eq!(stop["tracker_acknowledged"], true);
    closed(&mut peer).await;
    child.kill().await.unwrap();

    let mut child = bt_with_policy(root, &origins, true).await;
    let stopped = call(root, json!({"action":"status"})).await;
    assert_eq!(stopped["sessions"], json!([]));
    assert_eq!(stopped["resume_jobs"], json!([]));
    a.set(Reply::Peers(vec![]));
    durable_seed(root, &a).await;
    child.kill().await.unwrap();
    // Unseed while dormant, with tracker access disabled.
    let mut child = bt(root).await;
    assert_eq!(
        call(root, json!({"action":"unseed","job":"a"})).await["resume_revoked"],
        true
    );
    child.kill().await.unwrap();
    let mut child = bt_with_policy(root, &origins, true).await;
    assert_eq!(
        call(root, json!({"action":"status"})).await["resume_jobs"],
        json!([])
    );
    durable_seed(root, &a).await;
    child.kill().await.unwrap();
    a.set(Reply::Denied);
    let mut child = bt_with_policy(root, &origins, true).await;
    let rejected = until_status(root, |s| s["resume_failures"]["a"] == "tracker_declined").await;
    assert_eq!(rejected["resume_jobs"], json!([]));
    assert_eq!(rejected["sessions"], json!([]));
    child.kill().await.unwrap();
    a.set(Reply::Peers(vec![]));
    let mut child = bt_with_policy(root, &origins, true).await;
    assert_eq!(
        call(root, json!({"action":"status"})).await["resume_jobs"],
        json!([])
    );
    durable_seed(root, &a).await;
    a.set(Reply::Denied);
    let revoked = until_status(root, |s| {
        s["resume_jobs"] == json!([]) && s["sessions"][0]["serving"] == false
    })
    .await;
    assert_eq!(revoked["sessions"][0]["resume_on_restart"], false);
    child.kill().await.unwrap();
    let after = media.metadata().unwrap();
    assert_eq!(
        (after.dev(), after.ino(), after.nlink()),
        (before.dev(), before.ino(), before.nlink())
    );
    assert_eq!(fs::read(&media).unwrap(), data);
    broker.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn opt_out_does_not_wait_for_an_unrelated_storage_detach() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let data = vec![63; PIECE + 173];
    let media = pool.join("sample");
    fs::write(&media, &data).unwrap();
    let inode = media.metadata().unwrap().ino();
    let socket = root.join("store.sock");
    let state = root.join("storage");
    let broker = tokio::spawn(async move { serve(&socket, &state, &pool, false).await.unwrap() });
    let socket = root.join("store.sock");
    ready(&socket).await;
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let b = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &data, "").await;
    assert_eq!(b.add(root, "b", &data, "").await, hash);
    durable_seed(root, &a).await;

    // The test listener accepts B's storage check but keeps the response
    // pending. No timing assumption about when detach first acquires its gate.
    let saved = root.join("saved.sock");
    fs::rename(&socket, &saved).unwrap();
    let stalled = tokio::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let detach = call(root, json!({"action":"detach","job":"b"}));
    let opt_out = async {
        let (blocked, _) = stalled.accept().await.unwrap();
        let revoked = call(root, json!({"action":"unseed","job":"a"})).await;
        assert_eq!(revoked["resume_revoked"], true);
        assert_eq!(revoked["tracker_acknowledged"], true);
        assert_eq!(a.events().last().unwrap()["event"], b"stopped");
        assert_eq!(b.activate(root, "b").await["error"], "detach_pending");
        assert_eq!(
            call(root, json!({"action":"detach","job":"b"})).await["error"],
            "detach_pending"
        );
        assert!(b.events().is_empty());
        drop(blocked);
    };
    let (result, ()) = timeout(Duration::from_secs(4), async {
        tokio::join!(detach, opt_out)
    })
    .await
    .expect("unseed blocked on another job's broker check");
    assert_eq!(result["error"], "storage_unavailable");
    drop(stalled);
    fs::rename(saved, &socket).unwrap();
    assert_eq!(
        call(root, json!({"action":"detach","job":"b"})).await["detached"],
        true
    );
    assert_eq!(
        call(root, json!({"action":"status"})).await["resume_jobs"],
        json!([])
    );
    assert_eq!(
        call(root, json!({"action":"piece","job":"a","index":0})).await["ok"],
        true
    );
    assert_eq!(media.metadata().unwrap().ino(), inode);
    child.kill().await.unwrap();
    broker.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn opt_out_does_not_wait_for_an_unrelated_announce() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let data = vec![63; PIECE + 173];
    fs::write(pool.join("sample"), &data).unwrap();
    let socket = root.join("store.sock");
    let state = root.join("storage");
    let broker = tokio::spawn(async move { serve(&socket, &state, &pool, false).await.unwrap() });
    ready(&root.join("store.sock")).await;
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let release = Arc::new(tokio::sync::Notify::new());
    let b = Tracker::new(Reply::Delayed(release.clone())).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &data, "").await;
    assert_eq!(b.add(root, "b", &data, "").await, hash);
    b.add(root, "other", &data, "").await;
    durable_seed(root, &a).await;
    let activate = call(
        root,
        json!({"action":"seed","job":"b","tracker":b.origin,
        "listen":"127.0.0.1:0","resume_on_restart":true}),
    );
    let opt_out = async {
        while b.events().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        // The slow tracker must reserve its route until it has drained.
        assert_eq!(b.activate(root, "other").await["error"], "session_conflict");
        let revoked = call(root, json!({"action":"unseed","job":"a"})).await;
        assert_eq!(revoked["resume_revoked"], true);
        assert_eq!(revoked["tracker_acknowledged"], true);
        let pending = call(root, json!({"action":"unseed","job":"b"})).await;
        assert_eq!(pending["cancelled_pending"], true);
        let status = call(root, json!({"action":"status"})).await;
        assert_eq!(status["resume_jobs"], json!([]));
        assert_eq!(status["pending_jobs"], json!(["b"]));
        b.set(Reply::Peers(vec![]));
        release.notify_one();
    };
    let (result, ()) = timeout(Duration::from_secs(4), async {
        tokio::join!(activate, opt_out)
    })
    .await
    .expect("unseed blocked on another tracker's initial reply");
    assert_eq!(result["error"], "activation_cancelled");
    assert_eq!(b.events().len(), 2);
    assert_eq!(b.events()[1]["event"], b"stopped");
    assert_eq!(b.events()[1]["uploaded"], b"0");
    let status = call(root, json!({"action":"status"})).await;
    for key in ["sessions", "pending_jobs", "resume_jobs"] {
        assert_eq!(status[key], json!([]));
    }
    child.kill().await.unwrap();
    broker.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn temporary_tracker_failures_pause_and_resume_without_losing_consent() {
    timeout(Duration::from_secs(40), exercise_backoff())
        .await
        .unwrap();
}

async fn exercise_backoff() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let media = pool.join("sample");
    let data = vec![41; PIECE + 173];
    fs::write(&media, &data).unwrap();
    let before = media.metadata().unwrap();
    let socket = root.join("store.sock");
    let state = root.join("storage");
    let broker = tokio::spawn(async move { serve(&socket, &state, &pool, false).await.unwrap() });
    ready(&root.join("store.sock")).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peers = Reply::Peers(vec![listener.local_addr().unwrap().port()]);
    let a = Tracker::new(peers.clone()).await;
    let origins = [a.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &data, "").await;
    durable_seed(root, &a).await;
    let mut peer = accepted(&listener, hash, &a).await;
    block(&mut peer, &data, 201).await;
    a.set(Reply::Busy);
    closed(&mut peer).await;
    let paused = until_status(root, |s| s["sessions"][0]["serving"] == false).await;
    assert_eq!(paused["sessions"][0]["authorized_endpoints"], 0);
    assert_eq!(paused["resume_jobs"], json!(["a"]));
    a.set(peers);
    let mut next = accepted(&listener, hash, &a).await;
    block(&mut next, &data, 232).await;
    let events = a.events();
    assert!(events.len() >= 3);
    for update in &events[1..] {
        assert!(!update.contains_key("event"));
        assert_eq!(update["peer_id"], events[0]["peer_id"]);
        assert_eq!(update["key"], events[0]["key"]);
        assert_eq!(update["uploaded"], b"201");
    }
    a.set(Reply::RetryLater);
    closed(&mut next).await;
    let paused = until_status(root, |s| {
        s["tracker_retry_at"]["a"]
            .as_i64()
            .is_some_and(|t| t >= chrono::Utc::now().timestamp() + 90)
    })
    .await;
    assert_eq!(paused["sessions"][0]["uploaded"], 433);
    assert_eq!(paused["resume_jobs"], json!(["a"]));
    let count = a.events().len();
    child.kill().await.unwrap();
    let mut child = bt_with_policy(root, &origins, true).await;
    let held = until_status(root, |s| s["resume_failures"]["a"] == "tracker_backoff").await;
    assert_eq!(held["resume_jobs"], json!(["a"]));
    assert_eq!(held["tracker_retry_at"], paused["tracker_retry_at"]);
    assert_eq!(held["sessions"], json!([]));
    let stop = call(root, json!({"action":"unseed","job":"a"})).await;
    assert_eq!(stop["resume_revoked"], true);
    assert_eq!(a.activate(root, "a").await["error"], "tracker_backoff");
    let detached = call(root, json!({"action":"detach","job":"a"})).await;
    assert_eq!(detached["detached"], true);
    assert_eq!(a.add(root, "other", &data, "").await, hash);
    assert_eq!(a.activate(root, "other").await["error"], "tracker_backoff");
    assert_eq!(a.events().len(), count);
    child.kill().await.unwrap();
    let after = media.metadata().unwrap();
    assert_eq!(
        (after.dev(), after.ino(), after.nlink()),
        (before.dev(), before.ino(), before.nlink())
    );
    broker.abort();
}
