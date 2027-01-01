use super::*;
use crate::allocation::write_document;
use std::{
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
};

const ID: &str = "0123456789abcdef0123456789abcdef";
const DIGEST: &str = "111122223333444455556666777788889999aaaabbbbccccddddeeeeffff0000";

fn state() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap().join("witness");
    local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
    // Test the file gates independently of the signed assignment verifier.
    for name in [
        "observer.pk8",
        "witness.pk8",
        "public.json",
        "trust.json",
        "standing.scap",
        "epoch.key",
        "metainfo.torrent",
        &format!("job-{ID}.json"),
    ] {
        write_document(&dir, name, b"fixture", false).unwrap();
    }
    (temp, dir)
}

fn window() -> Window {
    let now = Utc::now().timestamp();
    Window::new(Instant::now() + Duration::from_secs(5), now - 1, now + 60).unwrap()
}

fn marker() -> String {
    format!("ready-{ID}.sha256")
}

fn unclaimed(dir: &Path) {
    for name in [
        format!("claim-{ID}.sha256"),
        format!("check-{ID}.json"),
        format!("receipt-{ID}.json"),
        format!("snapshot-{ID}.json"),
    ] {
        assert!(!dir.join(name).exists());
    }
}

#[tokio::test]
async fn ready_marker_is_per_job_exact_private_and_pinned_until_publication() {
    let (_temp, dir) = state();
    let pins = Inputs::pin(&dir, ID).unwrap();
    let publish = async {
        tokio::task::yield_now().await;
        write_document(&dir, "incoming", DIGEST.as_bytes(), false).unwrap();
        fs::rename(dir.join("incoming"), dir.join(marker())).unwrap();
    };
    let (result, ()) = tokio::join!(pins.wait(&dir, ID, DIGEST, window()), publish);
    let ready = result.unwrap();
    ready.check(&dir, DIGEST, true).unwrap();
    ready.check(&dir, DIGEST, false).unwrap();
    write_document(&dir, "incoming", DIGEST.as_bytes(), false).unwrap();
    fs::rename(dir.join("incoming"), dir.join(marker())).unwrap();
    assert!(ready.check(&dir, DIGEST, false).is_err());
    unclaimed(&dir);
}

#[tokio::test]
async fn wrong_ready_digest_aliases_and_partial_writes_hold_without_claim() {
    let (_temp, dir) = state();
    let path = dir.join(marker());
    for bad in [
        "0".repeat(64),
        DIGEST.to_ascii_uppercase(),
        format!("{DIGEST}\n"),
        String::new(),
    ] {
        write_document(&dir, &marker(), bad.as_bytes(), false).unwrap();
        let pins = Inputs::pin(&dir, ID).unwrap();
        assert!(pins.wait(&dir, ID, DIGEST, window()).await.is_err());
        fs::remove_file(&path).unwrap();
    }
    write_document(&dir, "other", DIGEST.as_bytes(), false).unwrap();
    for kind in ["symlink", "hardlink", "public"] {
        match kind {
            "symlink" => symlink(dir.join("other"), &path).unwrap(),
            "hardlink" => fs::hard_link(dir.join("other"), &path).unwrap(),
            _ => {
                write_document(&dir, &marker(), DIGEST.as_bytes(), false).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        let pins = Inputs::pin(&dir, ID).unwrap();
        assert!(pins.wait(&dir, ID, DIGEST, window()).await.is_err());
        fs::remove_file(&path).unwrap();
    }
    unclaimed(&dir);
}

#[tokio::test]
async fn timeout_expiry_and_cancelled_wait_leave_no_retry_task() {
    let (_temp, dir) = state();
    write_document(&dir, "ready-other.sha256", DIGEST.as_bytes(), false).unwrap();
    let pins = Inputs::pin(&dir, ID).unwrap();
    let mut deadline = window();
    deadline.wait = Instant::now() + Duration::from_millis(5);
    assert!(pins.wait(&dir, ID, DIGEST, deadline).await.is_err());
    let pins = Inputs::pin(&dir, ID).unwrap();
    assert!(tokio::time::timeout(
        Duration::from_millis(5),
        pins.wait(&dir, ID, DIGEST, window())
    )
    .await
    .is_err());
    write_document(&dir, &marker(), DIGEST.as_bytes(), false).unwrap();
    let mut expired = window();
    expired.end = Instant::now();
    assert!(Inputs::pin(&dir, ID)
        .unwrap()
        .wait(&dir, ID, DIGEST, expired)
        .await
        .is_err());
    assert!(Window::new(Instant::now(), 0, Utc::now().timestamp() - 1).is_err());
    for wait in [0, 301] {
        assert!(scheduled(&dir, ID, wait).await.is_err());
    }
    assert!(scheduled(&dir, "../", 1).await.is_err());
    // Even a well-formed marker grants no authority to invalid fixtures.
    assert!(armed(&dir, ID, Instant::now() + Duration::from_secs(1))
        .await
        .is_err());
    unclaimed(&dir);
}

#[tokio::test]
async fn waiting_pins_every_input_and_the_operator_directory() {
    let (_temp, dir) = state();
    for entry in fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        let pins = Inputs::pin(&dir, ID).unwrap();
        write_document(&dir, "incoming", b"fixture", false).unwrap();
        fs::rename(dir.join("incoming"), entry.path()).unwrap();
        assert!(pins.check(&dir).is_err());
    }
    let pins = Inputs::pin(&dir, ID).unwrap();
    let old = dir.with_file_name("previous");
    fs::rename(&dir, &old).unwrap();
    local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
    for entry in fs::read_dir(&old).unwrap() {
        let entry = entry.unwrap();
        fs::rename(entry.path(), dir.join(entry.file_name())).unwrap();
    }
    assert!(pins.check(&dir).is_err());
    unclaimed(&dir);
}

#[tokio::test]
async fn interrupted_claim_cannot_become_a_fresh_scheduled_attempt() {
    let (_temp, dir) = state();
    assert!(files::claim(&dir, ID, DIGEST).unwrap());
    assert!(Inputs::pin(&dir, ID).is_err());
    for name in [format!("check-{ID}.json"), format!("receipt-{ID}.json")] {
        write_document(&dir, &name, b"fixture", false).unwrap();
    }
    assert!(Inputs::pin(&dir, ID).is_err());
    let name = format!("snapshot-{ID}.json");
    write_document(&dir, &name, b"fixture", false).unwrap();
    let pins = Inputs::pin(&dir, ID).unwrap();
    write_document(&dir, "incoming", b"fixture", false).unwrap();
    fs::rename(dir.join("incoming"), dir.join(name)).unwrap();
    assert!(pins.check(&dir).is_err());
    let pins = Inputs::pin(&dir, ID).unwrap();
    fs::remove_file(dir.join(format!("claim-{ID}.sha256"))).unwrap();
    assert!(pins.check(&dir).is_err());
    assert!(Inputs::pin(&dir, ID).is_err());
}
