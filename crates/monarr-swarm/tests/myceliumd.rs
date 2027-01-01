//! Exercise the real service over private sockets. These processes never open
//! a public listener, join a swarm, or use live media or network credentials.
#![cfg(unix)]

use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_storage::payload::{self, Client, BLOCK};
use monarr_swarm_crypto::{decode_ed25519_pubkey_b64, verify_ed25519_b64};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn workspace() -> tempfile::TempDir {
    // Stay within the short sockaddr_un limit on macOS.
    let dir = tempfile::Builder::new()
        .prefix("mc")
        .tempdir_in("/tmp")
        .unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn cli(socket: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_myceliumd"));
    cmd.arg("--socket").arg(socket);
    cmd
}

struct Service(Child, PathBuf);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Service {
    async fn start(dir: &Path, name: &str, storage: Option<&Path>, peer: Option<&Path>) -> Self {
        Self::configured(dir, name, storage, peer, &[]).await
    }

    async fn configured(
        dir: &Path,
        name: &str,
        storage: Option<&Path>,
        peer: Option<&Path>,
        options: &[&str],
    ) -> Self {
        let socket = dir.join(format!("{name}.sock"));
        let mut cmd = cli(&socket);
        cmd.arg("serve").arg("--profile").arg(dir.join(name));
        if let Some(path) = storage {
            cmd.arg("--storage-socket").arg(path);
        }
        if let Some(path) = peer {
            cmd.arg("--peer-socket").arg(path);
        }
        cmd.args(options);
        let mut service = Self(cmd.spawn().unwrap(), socket);
        for _ in 0..200 {
            if let Some(status) = service.0.try_wait().unwrap() {
                panic!("premature service exit: {status}");
            }
            if service.1.exists() {
                let output = cli(&service.1).arg("status").output().unwrap();
                if output.status.success() {
                    return service;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no status reply");
    }

    fn call(&self, args: &[&str]) -> Value {
        let result = cli(&self.1).args(args).output().unwrap();
        let reply: Value = serde_json::from_slice(&result.stdout)
            .unwrap_or_else(|_| panic!("missing reply for {}: {result:?}", args[0]));
        assert_eq!(reply["ok"], result.status.success());
        reply
    }

    fn ipc(&self, request: &Value) -> Value {
        let mut wire = UnixStream::connect(&self.1).unwrap();
        writeln!(wire, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(wire).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn shutdown(mut self) {
        assert!(Command::new("kill")
            .arg("-TERM")
            .arg(self.0.id().to_string())
            .status()
            .unwrap()
            .success());
        assert!(self.0.wait().unwrap().success());
        assert!(!self.1.exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_profile_is_private_exclusive_persistent_and_cli_driven() {
    let dir = workspace();
    let base = dir.path();
    let service = Service::start(base, "owner", None, None).await;
    let profile = base.join("owner");
    let status = service.call(&["status"]);
    assert_eq!(status["service"], "myceliumd");
    assert_eq!(status["catalog_ready"], true);
    assert_eq!(status["storage_ready"], false);
    assert_eq!(status["transport_ready"], false);
    assert_eq!(status["rescue_responder_configured"], false);
    assert_eq!(status["catalog_sync_cursor"], 0);
    assert_eq!(
        service.call(&[
            "import-rescue-manifest",
            "--id",
            &"ab".repeat(16),
            "--execute"
        ])["error"],
        "rescue_not_configured"
    );
    assert_eq!(
        service.call(&["answer-rescue", "--id", &"ab".repeat(16), "--execute"])["error"],
        "rescue_not_configured"
    );
    for request in [
        json!({"action":"answer_rescue","id":"ab".repeat(16),"execute":true,"listen":"127.0.0.1:0"}),
        json!({"action":"answer_rescue","id":"ab".repeat(16),"dir":"/tmp"}),
        json!({"action":"status","debug_secrets":true}),
        json!({"action":"receive","id":"aa","sha256":"ff","url":"forbidden"}),
        json!({"action":"exec"}),
    ] {
        let reply = service.ipc(&request);
        assert_eq!(reply, json!({"ok":false,"error":"invalid_request"}));
    }
    assert_eq!(
        service.call(&["catalog", "--query", "test"])["releases"],
        json!([])
    );
    assert_eq!(service.call(&["bindings"])["bindings"], json!([]));
    assert_eq!(service.call(&["transfers"])["transfers"], json!([]));
    assert_eq!(fs::metadata(&service.1).unwrap().mode() & 0o777, 0o600);
    let key = profile.join("local-signing-key.pk8");
    assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o600);
    assert!(!profile.join("monarr.db").exists());
    for (socket, profile) in [
        (base.join("other.sock"), profile.clone()),
        (service.1.clone(), base.join("other")),
    ] {
        let duplicate = cli(&socket)
            .args(["serve", "--profile"])
            .arg(&profile)
            .output()
            .unwrap();
        assert!(!duplicate.status.success());
    }
    let mut panel = cli(&service.1)
        .arg("ui")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    panel
        .stdin
        .take()
        .unwrap()
        .write_all(b"catalog\nbindings\ntransfers\nquit\n")
        .unwrap();
    let output = panel.wait_with_output().unwrap();
    assert!(output.status.success());
    let view = String::from_utf8(output.stdout).unwrap();
    assert!(view.contains("Catalog ready") && view.contains("No active catalog matches."));
    assert!(view.contains("Verified binding") && view.contains("Durable bytes"));
    service.shutdown();
    let second = Service::start(base, "owner", None, None).await;
    assert_eq!(second.call(&["status"])["profile_id"], status["profile_id"]);
    second.shutdown();
    // Replaying the same journal and signer in another directory is not an
    // authorized migration. Move only test fixtures, never payload bytes.
    let other = base.join("review");
    fs::create_dir(&other).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["local-signing-key.pk8", "bindings.db"] {
        fs::rename(profile.join(name), other.join(name)).unwrap();
    }
    let replay = cli(&base.join("review.sock"))
        .args(["serve", "--profile"])
        .arg(&other)
        .output()
        .unwrap();
    assert!(!replay.status.success());
    for name in ["local-signing-key.pk8", "bindings.db"] {
        fs::rename(other.join(name), profile.join(name)).unwrap();
    }
    // Never regenerate a lost key for an existing profile.
    fs::rename(&key, base.join("saved-key")).unwrap();
    let missing = cli(&base.join("owner.sock"))
        .args(["serve", "--profile"])
        .arg(&profile)
        .output()
        .unwrap();
    assert!(!missing.status.success() && !key.exists());
}

struct Broker {
    endpoint: PathBuf,
    client: Client,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Broker {
    async fn start(dir: &Path, name: &str, root: PathBuf, writable: bool) -> Self {
        let state = dir.join(name);
        let endpoint = state.join("broker.sock");
        let client = Client::new(&endpoint);
        let socket = endpoint.clone();
        let task = tokio::spawn(async move {
            payload::serve(&socket, &state, &root, writable)
                .await
                .unwrap();
        });
        for _ in 0..200 {
            assert!(!task.is_finished());
            if client.health().await.is_ok() {
                return Self {
                    endpoint,
                    client,
                    task,
                };
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("broker readiness timed out");
    }

    async fn stop(mut self, pool: &Path) {
        self.task.abort();
        assert!((&mut self.task).await.unwrap_err().is_cancelled());
        // The listener closes first. Wait until the blocking worker has
        // drained its channel and released both the journal and the pool.
        let lock = self.endpoint.parent().unwrap().join("owner.lock");
        tokio::time::timeout(Duration::from_secs(5), async {
            for path in [pool, lock.as_path()] {
                let file = fs::File::open(path).unwrap();
                loop {
                    match file.try_lock() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) => {
                            tokio::time::sleep(Duration::from_millis(10)).await
                        }
                        Err(error) => panic!("checking the stopped broker: {error}"),
                    }
                }
            }
        })
        .await
        .expect("stopped broker still holds its private pool");
    }
}

fn payload_inodes(dir: &Path) -> Vec<(u64, u64)> {
    fs::read_dir(dir)
        .unwrap()
        .map(|r| r.unwrap())
        .filter(|e| e.file_name() != ".monarr-storage-pool")
        .map(|e| {
            let meta = e.metadata().unwrap();
            (meta.dev(), meta.ino())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_rejects_enrolled_paths_before_creating_profile_or_socket() {
    let dir = workspace();
    let base = dir.path();
    let profile = base.join("profile");
    let pool = profile.join("seeds");
    fs::create_dir_all(&pool).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
    let _broker = Broker::start(base, "owner", pool.clone(), false).await;
    for (profile, socket) in [
        (pool.join("nested"), base.join("control.sock")),
        (base.join("fresh"), pool.join("nested/control.sock")),
        (profile.clone(), base.join("control.sock")),
    ] {
        let output = cli(&socket)
            .args(["serve", "--profile"])
            .arg(&profile)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!socket.exists());
        assert!(!profile.join("mycelium.lock").exists());
    }
    assert!(!base.join("fresh").exists());
    assert!(!base.join("control.sock.lock").exists());
    assert!(payload_inodes(&pool).is_empty());
}

// Replay genuine control replies with one changed field or payload block.
// The receiver must authenticate the manifest and verify the proof BEFORE
// handing any bytes to storage. The next valid attempt reuses the same inode.
async fn corrupted_peer(
    base: &Path,
    broker: &Broker,
    root: &Path,
    sender: &Service,
    id: &str,
    digest: &str,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let path = base.join("test-peer.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let status = sender.call(&["status"]);
    let receipt = sender.call(&["inspect", "--id", id]);
    let mut invalid = receipt.clone();
    invalid["binding"]["size"] = json!(7);
    let mut bad_block = sender.call(&["block", "--id", id, "--offset", "0"]);
    bad_block["data_base64"] = json!(STANDARD.encode([0; BLOCK]));
    let peer = tokio::spawn(async move {
        for reply in [status.clone(), invalid, status, receipt, bad_block] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            tokio::io::BufReader::new(&mut socket)
                .read_line(&mut line)
                .await
                .unwrap();
            socket
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let service = Service::start(base, "b", Some(&broker.endpoint), Some(&path)).await;
    let request = ["receive", "--id", id, "--sha256", digest];
    let marker = root.join(".monarr-storage-pool");
    let before = fs::read(&marker).unwrap();
    assert_eq!(service.call(&request)["error"], "invalid_signature");
    assert_eq!(fs::read(marker).unwrap(), before);
    assert!(payload_inodes(root).is_empty());
    assert_eq!(service.call(&request)["error"], "invalid_peer_proof");
    assert_eq!(service.call(&["bindings"])["bindings"], json!([]));
    let transfer = service.call(&["transfers"]);
    let pending = &transfer["transfers"][0];
    assert_eq!(pending["offset"], 0);
    let file = root.join(format!("mycelium-{}.bin", pending["id"].as_str().unwrap()));
    assert_eq!(fs::metadata(file).unwrap().len(), 0);
    service.shutdown();
    peer.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_release_binds_existing_file_and_resumes_verified_peer_transfer_in_place() {
    let dir = workspace();
    let base = dir.path();
    let root_a = base.join("one");
    let root_b = base.join("two");
    fs::create_dir(&root_a).unwrap();
    fs::create_dir(&root_b).unwrap();
    let bytes: Vec<_> = (0..4 * BLOCK + 37).map(|i| (i % 251) as u8).collect();
    fs::write(root_a.join("payload"), &bytes).unwrap();
    let pool_a = Broker::start(base, "storage-a", root_a.clone(), false).await;
    let pool_b = Broker::start(base, "storage-b", root_b.clone(), true).await;
    let obj = pool_a.client.adopt("tracker-a", "payload").await.unwrap();
    let tracker_b = pool_a
        .client
        .bind("tracker-b", &obj.object_id)
        .await
        .unwrap();
    assert_eq!(tracker_b.inode, obj.inode);

    let a = Service::start(base, "a", Some(&pool_a.endpoint), None).await;
    let bogus = "0".repeat(64);
    assert_eq!(
        a.call(&["bind", "--object-id", &obj.object_id, "--sha256", &bogus])["ok"],
        false
    );
    assert_eq!(pool_a.client.health().await.unwrap().bindings, 2);
    assert_eq!(
        a.call(&[
            "bind",
            "--object-id",
            &"0".repeat(32),
            "--sha256",
            &obj.sha256
        ])["ok"],
        false
    );
    assert_eq!(a.call(&["transfers"])["transfers"], json!([]));
    let bind = [
        "bind",
        "--object-id",
        &obj.object_id,
        "--sha256",
        &obj.sha256,
    ];
    let receipt = a.call(&bind);
    assert_eq!(receipt["ok"], true, "{receipt}");
    let binding = &receipt["binding"];
    assert_eq!(binding["bindings"], 3);
    assert_eq!(binding["local_only"], true);
    assert_eq!(binding["verified"], true);
    let key = a.call(&["status"])["profile_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(binding["public_key"], key);
    let id = binding["id"].as_str().unwrap();
    let signed = json!([
        "mycelium.local.binding.v1",
        id,
        obj.object_id,
        obj.sha256,
        obj.pieces_root,
        obj.size,
        key
    ]);
    verify_ed25519_b64(
        &decode_ed25519_pubkey_b64(&key).unwrap(),
        signed.to_string().as_bytes(),
        binding["signature"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(a.call(&bind)["reused"], true);
    assert_eq!(a.call(&["bindings"])["bindings"], json!([binding]));
    let matches = a.call(&["catalog", "--query", id]);
    assert_eq!(matches["local_matches"], json!([binding]));
    assert_eq!(matches["releases"], json!([]));
    let read = a.call(&["read", "--id", id, "--offset", "15", "--length", "17"]);
    assert_eq!(read["data_base64"], STANDARD.encode(&bytes[15..32]));
    assert_eq!(
        a.call(&["read", "--id", id, "--offset", "15", "--length", "262145"])["ok"],
        false
    );
    drop(a); // Simulate an abrupt exit, including a stale socket.
    let mismatch = Service::start(base, "a", Some(&pool_b.endpoint), None).await;
    assert_eq!(mismatch.call(&["status"])["storage_ready"], false);
    assert_eq!(mismatch.call(&bind)["error"], "storage_pool_changed");
    mismatch.shutdown();
    let a = Service::start(base, "a", Some(&pool_a.endpoint), None).await;
    let inspect = ["inspect", "--id", id];
    assert_eq!(a.call(&inspect)["binding"], *binding);

    let receive = ["receive", "--id", id, "--sha256", &obj.sha256];
    let reuse = Service::start(base, "same", Some(&pool_a.endpoint), Some(&a.1)).await;
    let reused = reuse.call(&receive);
    assert_eq!(reused["reused"], true, "{reused}");
    assert_eq!(reused["received_bytes"], 0);
    assert_eq!(reused["binding"]["object_id"], obj.object_id);
    assert_eq!(payload_inodes(&root_a), vec![(obj.device, obj.inode)]);
    reuse.shutdown();

    corrupted_peer(base, &pool_b, &root_b, &a, id, &obj.sha256).await;
    let reserved = payload_inodes(&root_b);
    let b = Service::start(base, "b", Some(&pool_b.endpoint), Some(&a.1)).await;
    assert_eq!(
        b.call(&["receive", "--id", id, "--sha256", &bogus])["ok"],
        false
    );
    assert_eq!(payload_inodes(&root_b), reserved);
    let paused = b.call(&[
        "receive",
        "--id",
        id,
        "--sha256",
        &obj.sha256,
        "--max-blocks",
        "1",
    ]);
    assert_eq!(paused["offset"], BLOCK, "{paused}");
    assert_eq!(paused["complete"], false);
    assert_eq!(b.call(&["bindings"])["bindings"], json!([]));
    let before = payload_inodes(&root_b);
    assert_eq!(before.len(), 1);
    assert_eq!(before, reserved);
    drop(b);
    let b = Service::start(base, "b", Some(&pool_b.endpoint), Some(&a.1)).await;
    assert_eq!(b.call(&["transfers"])["transfers"][0]["offset"], BLOCK);
    let finished = b.call(&receive);
    assert_eq!(finished["complete"], true, "{finished}");
    assert_eq!(finished["received_bytes"], bytes.len() - BLOCK);
    assert_eq!(finished["binding"]["sha256"], obj.sha256);
    assert_eq!(finished["binding"]["id"], paused["id"]);
    assert_eq!(payload_inodes(&root_b), before);
    assert_eq!(b.call(&receive)["received_bytes"], 0);
    let local_id = paused["id"].as_str().unwrap();
    assert_eq!(
        fs::read(root_b.join(format!("mycelium-{local_id}.bin"))).unwrap(),
        bytes
    );
    assert_eq!(pool_b.client.health().await.unwrap().writers, 0);
    // Fresh profile, same peer and content but a different local broker
    // object ID. Reuse by verified content before any block is requested.
    let c = Service::start(base, "c", Some(&pool_b.endpoint), Some(&a.1)).await;
    let third = c.call(&receive);
    assert_ne!(finished["binding"]["object_id"], obj.object_id);
    assert_eq!(
        third["binding"]["object_id"],
        finished["binding"]["object_id"]
    );
    assert_eq!(third["received_bytes"], 0);
    let other_id = third["binding"]["id"].as_str().unwrap();
    b.shutdown();
    let changed = Service::start(base, "b", Some(&pool_b.endpoint), Some(&c.1)).await;
    assert_eq!(
        changed.call(&["receive", "--id", other_id, "--sha256", &obj.sha256])["error"],
        "peer_changed"
    );
    changed.shutdown();
    // A forged progress record cannot be hidden behind the active-only
    // catalog filter and accepted on a later restart.
    let journal = rusqlite::Connection::open(base.join("b/bindings.db")).unwrap();
    journal
        .execute("UPDATE entries SET signature='forged'", [])
        .unwrap();
    drop(journal);
    let invalid = cli(&base.join("b.sock"))
        .args(["serve", "--profile"])
        .arg(base.join("b"))
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert_eq!(a.call(&["detach", "--id", id])["detached"], true);
    assert_eq!(a.call(&inspect)["ok"], false);
    assert_eq!(a.call(&bind)["ok"], false);
    for owner in ["tracker-a", "tracker-b"] {
        assert_eq!(pool_a.client.inspect(owner).await.unwrap().inode, obj.inode);
    }
    assert_eq!(payload_inodes(&root_a), vec![(obj.device, obj.inode)]);
    assert_eq!(payload_inodes(&root_b), before);
}

fn pinned_season(service: &Service, preview: &Value) -> Value {
    let status = service.call(&["status"]);
    let rows = preview["files"].as_array().unwrap();
    let files: Vec<_> = rows
        .iter()
        .map(|row| {
            json!({
                "id":row["id"], "sha256":row["sha256"]
            })
        })
        .collect();
    let layout: Vec<_> = rows.iter().map(|row| json!({
        "id":row["id"], "sha256":row["sha256"], "size":row["size"], "pieces_root":row["pieces_root"]
    })).collect();
    json!({"expected_profile":status["profile_id"], "expected_pool":status["storage_pool_id"],
    "expected_transport":{"mode":"local"}, "request":{
        "action":"season","files":files,"expected_layout":layout,"execute":false
    }})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_preflights_every_file_then_reuses_resumes_and_preserves_input_order() {
    let dir = workspace();
    let base = dir.path();
    let root_a = base.join("sender");
    let root_b = base.join("recipient");
    fs::create_dir(&root_a).unwrap();
    fs::create_dir(&root_b).unwrap();
    let sizes = [100usize, 2 * BLOCK + 3, 41];
    for (i, size) in sizes.iter().enumerate() {
        fs::write(root_a.join(format!("episode-{i}")), vec![i as u8; *size]).unwrap();
    }
    let pool_a = Broker::start(base, "storage-a", root_a.clone(), false).await;
    let pool_b = Broker::start(base, "storage-b", root_b.clone(), true).await;
    let a = Service::start(base, "a", Some(&pool_a.endpoint), None).await;
    let mut ids = vec![];
    let mut hashes = vec![];
    for i in 0..sizes.len() {
        let obj = pool_a
            .client
            .adopt(&format!("tracker-{i}"), format!("episode-{i}"))
            .await
            .unwrap();
        let reply = a.call(&[
            "bind",
            "--object-id",
            &obj.object_id,
            "--sha256",
            &obj.sha256,
        ]);
        ids.push(reply["binding"]["id"].as_str().unwrap().to_owned());
        hashes.push(obj.sha256);
    }
    let preloader = Service::start(base, "prior", Some(&pool_b.endpoint), Some(&a.1)).await;
    // Two control clients can request the same file concurrently. At most
    // one transfer should do work. Both get the same verified receipt.
    let first_file = format!("{}:{}", ids[0], hashes[0]);
    let (first, overlap) = std::thread::scope(|scope| {
        let single =
            scope.spawn(|| preloader.call(&["receive", "--id", &ids[0], "--sha256", &hashes[0]]));
        let group = scope.spawn(|| preloader.call(&["season", "--execute", "--file", &first_file]));
        (single.join().unwrap(), group.join().unwrap())
    });
    assert_eq!(first["complete"], true, "{first}");
    assert_eq!(overlap["complete"], true, "{overlap}");
    assert_eq!(first["binding"], overlap["bindings"][0]);
    assert_eq!(
        first["received_bytes"].as_u64().unwrap() + overlap["received_bytes"].as_u64().unwrap(),
        sizes[0] as u64
    );
    preloader.shutdown();
    let before = payload_inodes(&root_b);
    assert_eq!(before.len(), 1);
    let b = Service::start(base, "b", Some(&pool_b.endpoint), Some(&a.1)).await;
    let references: Vec<_> = (0..sizes.len())
        .map(|i| format!("{}:{}", ids[i], hashes[i]))
        .collect();
    let unexpected = format!("{}:{}", ids[2], hashes[1]);
    let invalid = b.call(&[
        "season",
        "--execute",
        "--file",
        &references[0],
        "--file",
        &references[1],
        "--file",
        &unexpected,
    ]);
    assert_eq!(invalid["ok"], false);
    assert_eq!(b.call(&["transfers"])["transfers"], json!([]));
    let args = [
        "season",
        "--file",
        &references[0],
        "--file",
        &references[1],
        "--file",
        &references[2],
        "--file",
        &references[1],
    ];
    let preview = b.call(&args);
    assert_eq!(preview["preview"], true, "{preview}");
    assert_eq!(preview["total_bytes"], sizes.iter().sum::<usize>());
    assert_eq!(preview["reusable_bytes"], sizes[0]);
    assert_eq!(preview["files"][0]["state"], "available");
    assert_eq!(preview["files"][1]["state"], "missing");
    let marker = root_b.join(".monarr-storage-pool");
    let generation = fs::read(&marker).unwrap();
    let mut guarded = pinned_season(&b, &preview);
    assert_eq!(b.ipc(&guarded), preview);
    let layout = guarded["request"]["expected_layout"].as_array().unwrap();
    assert_eq!(layout.len(), 4);
    assert_eq!(layout[1], layout[3]);
    for execute in [false, true] {
        // The last row repeats an earlier file and is beyond the first
        // block budget. It must still match before even a local alias.
        for variant in 0..9 {
            let mut bad = guarded.clone();
            let request = &mut bad["request"];
            request["execute"] = json!(execute);
            request["max_blocks"] = json!(1);
            let rows = &mut request["expected_layout"];
            match variant {
                0 => rows[3]["id"] = layout[0]["id"].clone(),
                1 => rows[3]["sha256"] = layout[0]["sha256"].clone(),
                2 => rows[3]["size"] = json!(sizes[1] + 1),
                3 => rows[3]["pieces_root"] = layout[0]["pieces_root"].clone(),
                4 => rows.as_array_mut().unwrap().swap(0, 1),
                5 => *rows = json!(&layout[..3]),
                6 => rows.as_array_mut().unwrap().push(layout[0].clone()),
                7 => *rows = Value::Null,
                _ => rows[3]["tracker"] = json!("unexpected"),
            }
            let error = if variant < 7 {
                "season_layout_changed"
            } else {
                "invalid_request"
            };
            assert_eq!(b.ipc(&bad), json!({"ok":false,"error":error}));
        }
    }
    // A full sized request must fit the same socket as its unguarded preview.
    let mut large = guarded.clone();
    large["request"]["files"] = json!(vec![guarded["request"]["files"][0].clone(); 100]);
    large["request"]["expected_layout"] = json!(vec![layout[0].clone(); 100]);
    large["request"]["expected_layout"][0]["size"] = json!(1);
    assert_eq!(b.ipc(&large)["error"], "season_layout_changed");
    assert_eq!(fs::read(&marker).unwrap(), generation);
    assert_eq!(b.call(&["transfers"])["transfers"], json!([]));
    assert_eq!(pool_b.client.health().await.unwrap().bindings, 1);
    assert_eq!(pool_b.client.health().await.unwrap().writers, 0);
    assert_eq!(payload_inodes(&root_b), before);
    let execute = |n: &str| {
        let mut v = args.to_vec();
        v.extend(["--execute", "--max-blocks", n]);
        b.call(&v)
    };
    guarded["request"]["execute"] = json!(true);
    guarded["request"]["max_blocks"] = json!(1);
    let paused = b.ipc(&guarded);
    assert_eq!(paused["complete"], false, "{paused}");
    assert_eq!(paused["files"], preview["files"]);
    assert_eq!(paused["progress"][0]["state"], "bound");
    assert_eq!(paused["progress"][1]["state"], "resumable");
    assert_eq!(paused["progress"][1]["remaining_bytes"], sizes[1] - BLOCK);
    assert_eq!(paused["progress"][2]["state"], "missing");
    assert_eq!(paused["progress"][1], paused["progress"][3]);
    assert_eq!(paused["reconciled_bytes"], 0);
    assert_eq!(paused["received_bytes"], BLOCK);
    assert_eq!(paused["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(paused["paused"]["index"], 1);
    assert_eq!(b.call(&args)["files"][1]["state"], "resumable");
    let partial = payload_inodes(&root_b);
    assert_eq!(partial.len(), 2);
    let complete = execute("3");
    assert_eq!(complete["complete"], true, "{complete}");
    assert_eq!(complete["received_bytes"], sizes[1] + sizes[2] - BLOCK);
    assert_eq!(complete["remaining_bytes"], 0);
    for (row, i) in [0, 1, 2, 1].into_iter().enumerate() {
        assert_eq!(complete["bindings"][row]["sha256"], hashes[i]);
        assert_eq!(complete["files"][row]["id"], ids[i]);
        assert_eq!(complete["files"][row]["size"], sizes[i]);
        assert_eq!(complete["files"][row]["sha256"], hashes[i]);
        assert_eq!(
            complete["files"][row]["pieces_root"],
            complete["bindings"][row]["pieces_root"]
        );
        assert_eq!(
            complete["files"][row]["pieces_root"],
            preview["files"][row]["pieces_root"]
        );
    }
    let all = payload_inodes(&root_b);
    assert_eq!(all.len(), 3);
    assert!(partial.iter().all(|obj| all.contains(obj)));
    let replay = execute("1");
    assert_eq!(replay["received_bytes"], 0);
    assert_eq!(replay["complete"], true);
    assert_eq!(replay["bindings"], complete["bindings"]);
    assert_eq!(payload_inodes(&root_b).len(), 3);
    assert_eq!(pool_b.client.health().await.unwrap().writers, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_reconciles_broker_progress_after_lost_write_and_finish_replies() {
    let dir = workspace();
    let base = dir.path();
    let source = base.join("source");
    let target = base.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let data: Vec<_> = (0..5 * BLOCK).map(|i| (i / BLOCK) as u8).collect();
    fs::write(source.join("episode"), &data).unwrap();
    let src = Broker::start(base, "src", source, false).await;
    let dst = Broker::start(base, "dst", target.clone(), true).await;
    let sender = Service::start(base, "a", Some(&src.endpoint), None).await;
    let obj = src.client.adopt("tracker", "episode").await.unwrap();
    let grant = sender.call(&[
        "bind",
        "--object-id",
        &obj.object_id,
        "--sha256",
        &obj.sha256,
    ]);
    let id = grant["binding"]["id"].as_str().unwrap();
    let receiver = Service::start(base, "b", Some(&dst.endpoint), Some(&sender.1)).await;
    let first = receiver.call(&[
        "receive",
        "--id",
        id,
        "--sha256",
        &obj.sha256,
        "--max-blocks",
        "1",
    ]);
    assert_eq!(first["offset"], BLOCK, "{first}");
    receiver.shutdown();
    let original = payload_inodes(&target);
    assert_eq!(original.len(), 1);
    let slot = first["id"].as_str().unwrap();
    let owner = format!("mycelium:{slot}");
    let path = format!("mycelium-{slot}.bin");
    let file = format!("{id}:{}", obj.sha256);
    let args = [
        "season",
        "--execute",
        "--file",
        &file,
        "--file",
        &file,
        "--max-blocks",
        "1",
    ];

    // Advance the real storage slot without checkpointing the reply in the
    // receiver. The first retry should still pause. The second recovers a
    // finished object without transferring data or counting it twice.
    for (start, end) in [(1, 2), (3, 5)] {
        let mut w = dst
            .client
            .reserve(&owner, &path, obj.size, &obj.pieces_root)
            .await
            .unwrap();
        assert_eq!(w.offset, (start * BLOCK) as u64);
        for index in start..end {
            let proof = src.client.proof("tracker", w.offset).await.unwrap();
            let block = &data[index * BLOCK..(index + 1) * BLOCK];
            w = dst
                .client
                .write(&owner, &w.epoch, w.offset, block, &proof)
                .await
                .unwrap();
        }
        let complete = w.offset == obj.size;
        if complete {
            dst.client.finish(&owner, &w.epoch).await.unwrap();
        } else {
            dst.client.pause(&owner, &w.epoch).await.unwrap();
        }
        let receiver = Service::start(base, "b", Some(&dst.endpoint), Some(&sender.1)).await;
        let reply = receiver.call(&args);
        assert_eq!(reply["complete"], complete, "{reply}");
        assert_eq!(reply["total_bytes"], data.len());
        assert_eq!(reply["reusable_bytes"], start * BLOCK);
        assert_eq!(reply["reconciled_bytes"], (end - start) * BLOCK);
        assert_eq!(reply["files"][0]["remaining_bytes"], (5 - start) * BLOCK);
        assert_eq!(reply["progress"][0], reply["progress"][1]);
        assert_eq!(
            reply["progress"][0]["remaining_bytes"],
            reply["remaining_bytes"]
        );
        if complete {
            assert_eq!(reply["received_bytes"], 0);
            assert_eq!(reply["remaining_bytes"], 0);
            assert_eq!(reply["progress"][0]["state"], "bound");
            assert_eq!(reply["bindings"][0]["id"], slot);
            assert_eq!(reply["bindings"][0], reply["bindings"][1]);
            let replay = receiver.call(&args);
            assert_eq!(replay["reconciled_bytes"], 0);
            assert_eq!(replay["received_bytes"], 0);
            assert_eq!(replay["reusable_bytes"], data.len());
        } else {
            assert_eq!(reply["received_bytes"], BLOCK);
            assert_eq!(reply["remaining_bytes"], 2 * BLOCK);
            assert_eq!(reply["paused"]["offset"], 3 * BLOCK);
            assert_eq!(reply["progress"][0]["state"], "resumable");
            assert_eq!(reply["bindings"], json!([]));
        }
        assert_eq!(original, payload_inodes(&target));
        assert_eq!(dst.client.health().await.unwrap().writers, 0);
        receiver.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_direct_episode_guards_another_release_across_restart() {
    refused_episode(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_season_episode_guards_another_release_across_restart() {
    refused_episode(true).await;
}

async fn refused_episode(season: bool) {
    let dir = workspace();
    let base = dir.path();
    let source = base.join("source");
    let target = base.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let mut episode = vec![63u8; 2 * BLOCK];
    episode[BLOCK..].fill(91);
    let first = [episode.as_slice(), b"first ending"].concat();
    let second = [episode.as_slice(), b"other ending"].concat();
    fs::write(source.join("a"), &first).unwrap();
    fs::write(source.join("e"), &episode).unwrap();
    fs::write(source.join("b"), &second).unwrap();
    let src = Broker::start(base, "storage-a", source, true).await;
    let dst = Broker::start(base, "storage-b", target.clone(), true).await;
    let sender = Service::start(base, "a", Some(&src.endpoint), None).await;
    let receiver = Service::start(base, "b", Some(&dst.endpoint), Some(&sender.1)).await;
    let mut files = vec![];
    for name in ["a", "e", "b"] {
        let obj = src.client.adopt(name, name).await.unwrap();
        let reply = sender.call(&[
            "bind",
            "--object-id",
            &obj.object_id,
            "--sha256",
            &obj.sha256,
        ]);
        files.push((
            reply["binding"]["id"].as_str().unwrap().to_owned(),
            obj.sha256,
        ));
    }
    let receive = |service: &Service, index: usize, blocks: &str| {
        let (id, digest) = &files[index];
        service.call(&[
            "receive",
            "--id",
            id,
            "--sha256",
            digest,
            "--max-blocks",
            blocks,
        ])
    };
    // A read-only pool cannot remember missing identities. Reject the
    // receive before recording a pending transfer or reserving any bytes.
    let readonly = base.join("readonly");
    fs::create_dir(&readonly).unwrap();
    let ro = Broker::start(base, "storage-ro", readonly.clone(), false).await;
    let reader = Service::start(base, "reader", Some(&ro.endpoint), Some(&sender.1)).await;
    let ro_marker = readonly.join(".monarr-storage-pool");
    let before = fs::read(&ro_marker).unwrap();
    assert_eq!(receive(&reader, 1, "1")["error"], "storage_read_only");
    assert_eq!(reader.call(&["transfers"])["transfers"], json!([]));
    assert_eq!(before, fs::read(ro_marker).unwrap());
    assert!(payload_inodes(&readonly).is_empty());
    reader.shutdown();

    // Reusing a complete local object must not upgrade even a writable pool.
    let src_marker = base.join("source/.monarr-storage-pool");
    let unchanged = fs::read(&src_marker).unwrap();
    let reuse = Service::start(base, "reuse", Some(&src.endpoint), Some(&sender.1)).await;
    assert_eq!(receive(&reuse, 1, "1")["reused"], true);
    assert_eq!(fs::read(src_marker).unwrap(), unchanged);
    reuse.shutdown();

    // Inject a failed protection commit into this disposable broker. A
    // request must not reach Mycelium's durable intent or a writer first.
    {
        let marker = target.join(".monarr-storage-pool");
        let before = fs::read(&marker).unwrap();
        let db = rusqlite::Connection::open_with_flags(
            base.join("storage-b/payload.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_identity BEFORE INSERT ON protected_files
             BEGIN SELECT RAISE(ABORT,'test'); END;",
        )
        .unwrap();
        assert_eq!(
            receive(&receiver, 0, "2")["error"],
            "storage_protection_failed"
        );
        assert_eq!(receiver.call(&["transfers"])["transfers"], json!([]));
        assert_eq!(before, fs::read(marker).unwrap());
        assert!(payload_inodes(&target).is_empty());
        assert_eq!(dst.client.health().await.unwrap().writers, 0);
        db.execute_batch("DROP TRIGGER reject_identity").unwrap();
    }

    let episode_ref = format!("{}:{}", files[1].0, files[1].1);
    let guarded = season.then(|| {
        let other_ref = format!("{}:{}", files[2].0, files[2].1);
        let preview = receiver.call(&["season", "--file", &episode_ref, "--file", &other_ref]);
        pinned_season(&receiver, &preview)
    });
    // A is the sole copy of E. No request has registered E yet.
    let paused = receive(&receiver, 0, "2");
    assert_eq!(paused["offset"], 2 * BLOCK, "{paused}");
    let path = |id: &Value| target.join(format!("mycelium-{}.bin", id.as_str().unwrap()));
    let a = path(&paused["id"]);
    assert_eq!(fs::read(&a).unwrap(), episode);
    let original = payload_inodes(&target);
    assert_eq!(original.len(), 1);
    let marker = target.join(".monarr-storage-pool");
    let before_refusal = fs::read(&marker).unwrap();
    let refused = || {
        if season {
            let held = receiver.call(&["season", "--file", &episode_ref, "--execute"]);
            assert_eq!(held["error"], "adoption_required", "{held}");
        } else {
            assert_eq!(receive(&receiver, 1, "2")["error"], "reservation_held");
        }
    };
    let prior = receiver.call(&["transfers"]);
    if season {
        let preview = receiver.call(&["season", "--file", &episode_ref]);
        assert_eq!(preview["error"], "adoption_required", "{preview}");
        assert_eq!(fs::read(&marker).unwrap(), before_refusal);
        // The held first manifest cannot trigger even the protective
        // journal write if a later verified row disagrees with the preview.
        let mut bad = guarded.unwrap();
        bad["request"]["execute"] = json!(true);
        bad["request"]["expected_layout"][1]["size"] = json!(1);
        assert_eq!(receiver.ipc(&bad)["error"], "season_layout_changed");
        assert_eq!(fs::read(&marker).unwrap(), before_refusal);
        assert_eq!(receiver.call(&["transfers"]), prior);
        // A genuine conflict in the first item cannot authorize recording
        // that identity when the rest of the submitted pack is invalid.
        let invalid = format!("{}:{}", files[2].0, files[0].1);
        let rejected = receiver.call(&[
            "season",
            "--file",
            &episode_ref,
            "--file",
            &invalid,
            "--execute",
        ]);
        assert_eq!(rejected["error"], "unapproved_manifest", "{rejected}");
        assert_eq!(fs::read(&marker).unwrap(), before_refusal);
        assert_eq!(receiver.call(&["transfers"]), prior);
    }
    refused();
    assert_eq!(payload_inodes(&target), original);
    let generation = fs::read(&marker).unwrap();
    assert_ne!(before_refusal, generation);
    refused();
    assert_eq!(fs::read(&marker).unwrap(), generation);
    if season {
        assert_eq!(receiver.call(&["transfers"]), prior);
    }
    drop(receiver);
    dst.stop(&target).await;
    let dst = Broker::start(base, "storage-b", target.clone(), true).await;
    let receiver = Service::start(base, "b", Some(&dst.endpoint), Some(&sender.1)).await;
    assert_eq!(fs::read(&marker).unwrap(), generation);
    // Verify that the refusal persisted E's identity without allocating a
    // file or a writer. Do not retry E between restart and B's blocked write.
    {
        let db = rusqlite::Connection::open_with_flags(
            base.join("storage-b/payload.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let counts: (u64, u64) = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM protected_files WHERE size=?1),
                        (SELECT COUNT(*) FROM claims WHERE size=?1)",
                [episode.len() as u64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 0));
    }

    let pending = receive(&receiver, 2, "1");
    assert_eq!(pending["offset"], BLOCK, "{pending}");
    let b = path(&pending["id"]);
    let before = b.metadata().unwrap();
    let held = receive(&receiver, 2, "1");
    assert_eq!(held["error"], "storage_content_conflict", "{held}");
    assert_eq!(fs::read(&a).unwrap(), episode);
    assert_eq!(fs::read(&b).unwrap(), &episode[..BLOCK]);
    let after = b.metadata().unwrap();
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_eq!(after.ctime(), before.ctime());
    assert_eq!(after.ctime_nsec(), before.ctime_nsec());
    assert!(payload_inodes(&target).contains(&original[0]));
    assert_eq!(payload_inodes(&target).len(), 2);
    assert_eq!(dst.client.health().await.unwrap().writers, 0);

    // When A grows beyond E, B may become the one physical E. A direct
    // request for E must still wait until B also advances past that boundary.
    let finish_a = receive(&receiver, 0, "1");
    assert_eq!(finish_a["binding"]["id"], paused["id"], "{finish_a}");
    assert_eq!(finish_a["received_bytes"], first.len() - episode.len());
    assert_eq!(fs::read(&a).unwrap(), first);
    let advance_b = receive(&receiver, 2, "1");
    assert_eq!(advance_b["id"], pending["id"], "{advance_b}");
    assert_eq!(advance_b["received_bytes"], BLOCK);
    assert_eq!(advance_b["offset"], episode.len());
    assert_eq!(fs::read(&b).unwrap(), episode);
    assert_eq!(receive(&receiver, 1, "2")["error"], "reservation_held");
    assert_eq!(payload_inodes(&target).len(), 2);
    let finish_b = receive(&receiver, 2, "1");
    assert_eq!(finish_b["binding"]["id"], pending["id"], "{finish_b}");
    assert_eq!(finish_b["received_bytes"], second.len() - episode.len());
    assert_eq!(fs::read(&b).unwrap(), second);
    assert_eq!(b.metadata().unwrap().ino(), before.ino());
    let finish_e = receive(&receiver, 1, "2");
    assert_eq!(finish_e["received_bytes"], episode.len(), "{finish_e}");
    let e = path(&finish_e["binding"]["id"]);
    assert_eq!(fs::read(&e).unwrap(), episode);
    let inventory = || {
        let mut files = payload_inodes(&target);
        files.sort_unstable();
        files
    };
    let complete = inventory();
    assert!(complete.contains(&original[0]));
    assert_eq!(complete.len(), 3);
    assert!(complete.windows(2).all(|pair| pair[0] != pair[1]));
    for (i, done) in [finish_a, finish_e, finish_b].iter().enumerate() {
        assert_eq!(done["complete"], true, "{done}");
        assert_eq!(done["binding"]["sha256"], files[i].1);
        let replay = receive(&receiver, i, "1");
        assert_eq!(replay["received_bytes"], 0, "{replay}");
        assert_eq!(replay["binding"], done["binding"]);
        assert_eq!(inventory(), complete);
    }
    let health = dst.client.health().await.unwrap();
    assert_eq!((health.objects, health.bindings, health.writers), (3, 3, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_resume_requires_protection_from_a_legacy_broker() {
    let dir = workspace();
    let base = dir.path();
    let source = base.join("source");
    let target = base.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let data = vec![37u8; 2 * BLOCK + 9];
    fs::write(source.join("episode"), &data).unwrap();
    let src = Broker::start(base, "storage-a", source, false).await;
    let dst = Broker::start(base, "storage-b", target.clone(), true).await;
    let sender = Service::start(base, "a", Some(&src.endpoint), None).await;
    let receiver = Service::start(base, "b", Some(&dst.endpoint), Some(&sender.1)).await;
    let obj = src.client.adopt("tracker", "episode").await.unwrap();
    let binding = sender.call(&[
        "bind",
        "--object-id",
        &obj.object_id,
        "--sha256",
        &obj.sha256,
    ]);
    let id = binding["binding"]["id"].as_str().unwrap();
    let receive = |service: &Service, blocks: &str| {
        service.call(&[
            "receive",
            "--id",
            id,
            "--sha256",
            &obj.sha256,
            "--max-blocks",
            blocks,
        ])
    };
    let paused = receive(&receiver, "1");
    assert_eq!(paused["offset"], BLOCK, "{paused}");
    let transfers = receiver.call(&["transfers"]);
    receiver.shutdown();
    dst.stop(&target).await;

    // Model a pre-upgrade claim in this stopped, disposable fixture. Its
    // inode, progress, generation, owner and signed Mycelium entry stay put.
    let db_path = base.join("storage-b/payload.db");
    let journal = || {
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
    };
    journal()
        .execute_batch(
            "DROP TABLE protected_files;
             ALTER TABLE pool DROP COLUMN protection_seal;
             PRAGMA user_version=2;",
        )
        .unwrap();
    let marker = target.join(".monarr-storage-pool");
    let before = fs::read(&marker).unwrap();
    let inventory = payload_inodes(&target);
    assert_eq!(inventory.len(), 1);
    let file = target.join(format!("mycelium-{}.bin", paused["id"].as_str().unwrap()));
    let original = file.metadata().unwrap();

    let dst = Broker::start(base, "storage-b", target.clone(), true).await;
    let receiver = Service::start(base, "b", Some(&dst.endpoint), Some(&sender.1)).await;
    // Health and ordinary writer calls remain available. Reject only the
    // protection operation, as with a protocol-1 broker lacking that feature.
    let db = journal();
    db.execute_batch(
        "CREATE TRIGGER reject_identity BEFORE INSERT ON protected_files
         BEGIN SELECT RAISE(ABORT,'legacy broker'); END;",
    )
    .unwrap();
    let version = || {
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap()
    };
    let health = dst.client.health().await.unwrap();
    assert!(health.allow_writes && health.protocol == 1);
    let held = receive(&receiver, "2");
    assert_eq!(held["error"], "storage_protection_failed", "{held}");
    assert_eq!(version(), 2);
    assert_eq!(receiver.call(&["transfers"]), transfers);
    assert_eq!(fs::read(&marker).unwrap(), before);
    assert_eq!(fs::read(&file).unwrap(), &data[..BLOCK]);
    assert_eq!(
        file.metadata().unwrap().modified().unwrap(),
        original.modified().unwrap()
    );
    assert_eq!(payload_inodes(&target), inventory);
    assert_eq!(dst.client.health().await.unwrap().writers, 0);

    db.execute_batch("DROP TRIGGER reject_identity").unwrap();
    let done = receive(&receiver, "2");
    assert_eq!(done["complete"], true, "{done}");
    assert_eq!(done["received_bytes"], data.len() - BLOCK);
    assert_eq!(done["binding"]["id"], paused["id"]);
    assert_eq!(version(), 4);
    let seal: Vec<u8> = db
        .query_row("SELECT protection_seal FROM pool", [], |row| row.get(0))
        .unwrap();
    assert_eq!(seal.len(), 32);
    let generation = fs::read(&marker).unwrap();
    assert_ne!(generation, before);
    assert_eq!(receive(&receiver, "2")["received_bytes"], 0);
    assert_eq!(fs::read(&marker).unwrap(), generation);
    assert_eq!(fs::read(&file).unwrap(), data);
    assert_eq!(payload_inodes(&target), inventory);
    assert_eq!(
        src.client.inspect("tracker").await.unwrap().inode,
        obj.inode
    );
    assert_eq!(dst.client.health().await.unwrap().writers, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_at_a_later_episodes_size_only_ordered_resume_can_advance() {
    let dir = workspace();
    let base = dir.path();
    let source = base.join("source");
    let target = base.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let episode = vec![63u8; BLOCK];
    fs::write(
        source.join("long"),
        [episode.as_slice(), b"ending"].concat(),
    )
    .unwrap();
    fs::write(source.join("short"), &episode).unwrap();
    let a = Broker::start(base, "storage-a", source.clone(), false).await;
    let b = Broker::start(base, "storage-b", target.clone(), true).await;
    let sender = Service::start(base, "a", Some(&a.endpoint), None).await;
    let receiver = Service::start(base, "b", Some(&b.endpoint), Some(&sender.1)).await;
    let mut files = vec![];
    for name in ["long", "short"] {
        let obj = a.client.adopt(name, name).await.unwrap();
        let reply = sender.call(&[
            "bind",
            "--object-id",
            &obj.object_id,
            "--sha256",
            &obj.sha256,
        ]);
        files.push(format!(
            "{}:{}",
            reply["binding"]["id"].as_str().unwrap(),
            obj.sha256
        ));
    }
    let marker = target.join(".monarr-storage-pool");
    let before = fs::read(&marker).unwrap();
    let args = ["season", "--file", &files[0], "--file", &files[1]];
    let preview = receiver.call(&args);
    assert_eq!(preview["preview"], true, "{preview}");
    assert_eq!(fs::read(&marker).unwrap(), before);
    assert!(payload_inodes(&target).is_empty());
    let mut execute = args.to_vec();
    execute.extend(["--execute", "--max-blocks", "1"]);
    let paused = receiver.call(&execute);
    assert_eq!(paused["received_bytes"], BLOCK, "{paused}");
    let first = payload_inodes(&target);
    assert_eq!(first.len(), 1);
    // Inspect the broker's metadata via a read-only connection. No later
    // file has been reserved, but both identities must already be known.
    let db = rusqlite::Connection::open_with_flags(
        base.join("storage-b/payload.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let counts: (u64, u64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM protected_files),(SELECT COUNT(*) FROM claims)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (2, 1));
    drop(db);
    receiver.shutdown();
    let receiver = Service::start(base, "b", Some(&b.endpoint), Some(&sender.1)).await;
    let generation = fs::read(&marker).unwrap();
    for q in [
        vec!["season", "--file", &files[1], "--execute"],
        vec![
            "season",
            "--file",
            &files[1],
            "--file",
            &files[0],
            "--execute",
        ],
    ] {
        let held = receiver.call(&q);
        assert_eq!(held["error"], "adoption_required", "{held}");
    }
    let preview = receiver.call(&args);
    assert_eq!(preview["files"][0]["state"], "resumable", "{preview}");
    assert_eq!(preview["files"][1]["state"], "missing", "{preview}");
    assert_eq!(fs::read(&marker).unwrap(), generation);
    assert_eq!(payload_inodes(&target), first);
    execute.pop();
    execute.push("2");
    let done = receiver.call(&execute);
    assert_eq!(done["complete"], true, "{done}");
    assert_eq!(done["received_bytes"], BLOCK + 6);
    assert_eq!(receiver.call(&execute)["received_bytes"], 0);
    let all = payload_inodes(&target);
    assert_eq!(all.len(), 2);
    assert!(all.contains(&first[0]));
    assert_eq!(b.client.health().await.unwrap().writers, 0);
}

fn new_transport(base: &Path, name: &str) -> PathBuf {
    let dir = base.join(name);
    let output = Command::new(env!("CARGO_BIN_EXE_myceliumd"))
        .arg("tls-init")
        .arg("--identity")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let info: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["certificate"], "cert.der");
    for file in ["cert.der", "tls.pk8", "exports.pk8"] {
        assert_eq!(fs::metadata(dir.join(file)).unwrap().mode() & 0o777, 0o600);
    }
    dir
}

async fn peer_query(
    endpoint: &str,
    identity: &Path,
    trust: &Path,
    alpn: &str,
    query: Value,
) -> std::io::Result<Value> {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut store = rustls::RootCertStore::empty();
    store
        .add(CertificateDer::from(fs::read(trust.join("cert.der"))?))
        .unwrap();
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(store)
        .with_client_auth_cert(
            vec![CertificateDer::from(fs::read(identity.join("cert.der"))?)],
            PrivatePkcs8KeyDer::from(fs::read(identity.join("tls.pk8"))?).into(),
        )
        .unwrap();
    config.alpn_protocols = vec![alpn.as_bytes().to_vec()];
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let tcp = tokio::net::TcpStream::connect(endpoint).await?;
    let mut stream = connector
        .connect(ServerName::try_from("pair.mycelium.invalid").unwrap(), tcp)
        .await?;
    let data = query.to_string();
    stream.write_u32(data.len() as u32).await?;
    stream.write_all(data.as_bytes()).await?;
    stream.flush().await?;
    let size = stream.read_u32().await?;
    assert!(size <= 32 * 1024);
    let mut reply = vec![0; size as usize];
    stream.read_exact(&mut reply).await?;
    Ok(serde_json::from_slice(&reply)?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_mutual_tls_exports_only_granted_verified_bytes_and_persists_revocation() {
    let dir = workspace();
    let base = dir.path();
    let sender = new_transport(base, "transport-s");
    let recipient = new_transport(base, "transport-r");
    let unexpected = new_transport(base, "transport-other");
    let source = base.join("files-s");
    let destination = base.join("files-r");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let bytes = vec![42u8; BLOCK * 2 + 31];
    fs::write(source.join("private-file"), &bytes).unwrap();
    let storage = Broker::start(base, "owner-s", source.clone(), false).await;
    let receiving = Broker::start(base, "owner-r", destination.clone(), true).await;
    let obj = storage
        .client
        .adopt("tracker-a", "private-file")
        .await
        .unwrap();
    storage
        .client
        .bind("tracker-b", &obj.object_id)
        .await
        .unwrap();
    let server_cert = sender.join("cert.der");
    let client_cert = recipient.join("cert.der");
    let listen = [
        "--tls-identity",
        sender.to_str().unwrap(),
        "--tls-peer-cert",
        client_cert.to_str().unwrap(),
        "--tls-listen",
        "127.0.0.1:0",
        "--isolated-pair",
    ];
    // Both unqualified activation and mutually exclusive modes fail closed.
    for extra in [vec![], vec!["--capmail", "--isolated-pair"]] {
        let failed = cli(&base.join("unapproved.sock"))
            .arg("serve")
            .arg("--profile")
            .arg(base.join("unapproved"))
            .arg("--storage-socket")
            .arg(&storage.endpoint)
            .args(&listen[..6])
            .args(extra)
            .output()
            .unwrap();
        assert!(!failed.status.success());
    }
    let a = Service::configured(base, "a", Some(&storage.endpoint), None, &listen).await;
    let status = a.call(&["status"]);
    assert_eq!(status["local_only"], false);
    assert_eq!(status["control_local_only"], true);
    assert_eq!(status["isolated_pair"], true);
    let endpoint = status["paired_listen"].as_str().unwrap();
    let connect = [
        "--tls-identity",
        recipient.to_str().unwrap(),
        "--tls-peer-cert",
        server_cert.to_str().unwrap(),
        "--tls-peer",
        endpoint,
        "--isolated-pair",
    ];
    let b = Service::configured(base, "b", Some(&receiving.endpoint), None, &connect).await;
    let binding = a.call(&[
        "bind",
        "--object-id",
        &obj.object_id,
        "--sha256",
        &obj.sha256,
    ]);
    let local_id = binding["binding"]["id"].as_str().unwrap();
    assert_eq!(a.call(&["exports"])["exports"], json!([]));
    let unauthorized = b.call(&["receive", "--id", local_id, "--sha256", &obj.sha256]);
    assert_eq!(unauthorized["error"], "peer_refused", "{unauthorized}");
    assert!(payload_inodes(&destination).is_empty());
    let short = a.call(&["grant", "--id", local_id, "--ttl-seconds", "1"]);
    assert_eq!(short["ok"], true);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        b.call(&[
            "receive",
            "--id",
            short["export_id"].as_str().unwrap(),
            "--sha256",
            &obj.sha256
        ])["error"],
        "peer_refused"
    );
    let grant = a.call(&["grant", "--id", local_id]);
    let id = grant["export_id"].as_str().unwrap();
    assert_ne!(id, local_id);
    assert_eq!(grant["sha256"], obj.sha256);
    let replay = a.call(&["grant", "--id", local_id]);
    assert_eq!(replay["export_id"], id);
    assert_eq!(replay["reused"], true);
    assert_eq!(replay["expires_at"], grant["expires_at"]);
    let get = json!({"get":"manifest","id":id});
    let alpn = "mycelium-isolated/1";
    for (client, pin, protocol) in [
        (&unexpected, &sender, alpn),
        (&recipient, &unexpected, alpn),
        (&recipient, &sender, "mycelium-transfer/1"),
        (&recipient, &sender, "mycelium-transfer/2"),
    ] {
        assert!(peer_query(endpoint, client, pin, protocol, get.clone())
            .await
            .is_err());
    }
    for denied in [
        json!({"action":"status"}),
        json!({"action":"grant","id":local_id}),
        json!({"get":"manifest","id":id,"path":"extra"}),
    ] {
        assert!(peer_query(endpoint, &recipient, &sender, alpn, denied)
            .await
            .is_err());
    }
    let public = peer_query(endpoint, &recipient, &sender, alpn, get.clone())
        .await
        .unwrap();
    assert_eq!(public["file"]["id"], id);
    assert_ne!(
        public["file"]["public_key"],
        binding["binding"]["public_key"]
    );
    for private in [
        local_id,
        obj.object_id.as_str(),
        status["profile_id"].as_str().unwrap(),
        "private-file",
        "tracker-a",
    ] {
        assert!(!public.to_string().contains(private));
    }
    let paused = b.call(&[
        "receive",
        "--id",
        id,
        "--sha256",
        &obj.sha256,
        "--max-blocks",
        "1",
    ]);
    assert_eq!(paused["received_bytes"], BLOCK, "{paused}");
    let initial = payload_inodes(&destination);
    assert_eq!(initial.len(), 1);
    assert_eq!(a.call(&["revoke", "--id", id])["revoked"], true);
    assert_eq!(
        b.call(&["receive", "--id", id, "--sha256", &obj.sha256])["error"],
        "peer_refused"
    );
    assert_eq!(b.call(&["transfers"])["transfers"][0]["offset"], BLOCK);
    // Keep an unrelated active grant and restart both peers.
    let replacement = a.call(&["grant", "--id", local_id]);
    let active = replacement["export_id"].as_str().unwrap();
    assert_ne!(id, active);
    b.shutdown();
    a.shutdown();
    let a = Service::configured(base, "a", Some(&storage.endpoint), None, &listen).await;
    let new_status = a.call(&["status"]);
    let mut updated = connect;
    updated[5] = new_status["paired_listen"].as_str().unwrap();
    let b = Service::configured(base, "b", Some(&receiving.endpoint), None, &updated).await;
    assert_eq!(
        b.call(&["receive", "--id", id, "--sha256", &obj.sha256])["error"],
        "peer_refused"
    );
    let file = format!("{}:{}", active, obj.sha256);
    let preview = b.call(&["season", "--file", &file]);
    assert_eq!(preview["files"][0]["state"], "resumable", "{preview}");
    let done = b.call(&["season", "--file", &file, "--execute"]);
    assert_eq!(done["complete"], true, "{done}");
    assert_eq!(done["received_bytes"], bytes.len() - BLOCK);
    assert_eq!(done["bindings"][0]["id"], paused["id"]);
    let dest_id = done["bindings"][0]["id"].as_str().unwrap();
    assert_eq!(
        fs::read(destination.join(format!("mycelium-{dest_id}.bin"))).unwrap(),
        bytes
    );
    assert_eq!(payload_inodes(&destination), initial);
    assert_eq!(
        b.call(&["receive", "--id", active, "--sha256", &obj.sha256])["received_bytes"],
        0
    );
    assert_eq!(a.call(&["detach", "--id", local_id])["detached"], true);
    assert_eq!(
        b.call(&["receive", "--id", active, "--sha256", &obj.sha256])["error"],
        "peer_refused"
    );
    assert_eq!(payload_inodes(&source), vec![(obj.device, obj.inode)]);
    for owner in ["tracker-a", "tracker-b"] {
        assert_eq!(
            storage.client.read(owner, 0, 17).await.unwrap(),
            bytes[..17]
        );
    }
}

#[tokio::test]
async fn rewards_are_shadow_by_default_and_refuse_unauthenticated_settlement() {
    let dir = workspace();
    let service = Service::start(dir.path(), "rewards", None, None).await;
    let status = service.call(&["rewards", "status"]);
    assert_eq!(status["default"], "shadow");
    assert_eq!(status["automatic"], false);
    let quote = service.call(&[
        "rewards",
        "quote",
        "--size-bytes",
        "10737418240",
        "--seeds",
        "4",
    ]);
    assert_eq!(quote["supplement_mbp_per_hour"], 1117);
    assert_eq!(quote["posted"], false);
    let id = "13".repeat(16);
    let progress = service.call(&["rewards", "progress"]);
    assert_eq!(progress["error"], "membership_not_configured");
    assert!(progress.get("progress").is_none());
    let refused = service.call(&["rewards", "settle", "--id", &id, "--post"]);
    assert_eq!(refused["error"], "membership_not_configured");
    service.shutdown();
}

#[test]
fn enabling_responder_requires_both_dependencies_before_opening_profile() {
    let dir = workspace();
    for extra in [&["--capmail"][..], &["--storage-socket", "/missing"][..]] {
        let profile = dir.path().join("absent");
        let output = cli(&dir.path().join("test.sock"))
            .arg("serve")
            .arg("--profile")
            .arg(&profile)
            .arg("--rescue-dir")
            .arg(dir.path())
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(!profile.exists());
    }
}
