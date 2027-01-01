use super::*;
use crate::local;
use std::os::unix::fs::symlink;

fn state() -> (tempfile::TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let dir = parent.path().canonicalize().unwrap().join("collection");
    local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
    (parent, dir)
}

fn fixture() -> Evidence {
    Evidence {
        name: "evidence-interval".into(),
        items: [
            ("opening-interval.json".into(), b"opening".to_vec()),
            ("closing-interval.json".into(), b"closing".to_vec()),
            ("assignments-interval.json".into(), b"assignments".to_vec()),
        ],
    }
}

#[tokio::test]
async fn only_the_original_owner_can_publish_without_replacing_prior_evidence() {
    let (_parent, dir) = state();
    let inbox = Inbox::open(&dir).unwrap();
    assert!(Inbox::open(&dir).is_err());
    let group = fixture();
    let out = dir.join(&group.name);
    assert!(!group.publish(&inbox, false).unwrap());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    assert!(!group.publish(&inbox, true).unwrap());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    let stamp = out.metadata().unwrap().ino();
    assert!(group.publish(&inbox, true).unwrap());
    assert_eq!(out.metadata().unwrap().ino(), stamp);
    let target = out.join(&group.items[1].0);
    let alias = out.join("CLOSING-interval.json");
    fs::rename(&target, &alias).unwrap();
    assert!(group.publish(&inbox, true).is_err());
    fs::rename(&alias, &target).unwrap();
    fs::write(&target, b"truncated").unwrap();
    assert!(group.publish(&inbox, true).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"truncated");
    drop(inbox);
    assert!(Inbox::open(&dir).is_ok());
}

#[tokio::test]
async fn rejects_renamed_root_unsafe_links_and_new_pool_markers() {
    let (_parent, dir) = state();
    let mut inbox = Inbox::open(&dir).unwrap();
    write_document(&dir, "source", b"fixture", false).unwrap();
    assert!(inbox.pin("source", 4).is_err());
    inbox.pin("source", 32).unwrap();
    symlink("source", dir.join("alias")).unwrap();
    assert!(inbox.sample("alias", 32).is_err());
    fs::hard_link(dir.join("source"), dir.join("second")).unwrap();
    assert!(inbox.unchanged().is_err());
    fs::remove_file(dir.join("second")).unwrap();
    inbox.unchanged().unwrap();
    fs::rename(&dir, dir.with_file_name("old")).unwrap();
    local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
    write_document(&dir, "source", b"fixture", false).unwrap();
    assert!(inbox.unchanged().is_err());
    fs::write(dir.join(".monarr-storage-pool"), b"marker").unwrap();
    assert!(Inbox::open(&dir).is_err());
}

#[tokio::test]
async fn waiting_refuses_substitution_and_removal_of_already_arrived_inputs() {
    let (_parent, dir) = state();
    let mut inbox = Inbox::open(&dir).unwrap();
    write_document(&dir, "trust", b"initial", false).unwrap();
    inbox.pin("trust", 32).unwrap();
    let ids = ["first", "last"];
    write_document(&dir, "check-first.json", b"original", false).unwrap();
    assert!(inbox.gather(ids, None).await.is_err());
    // An arrived input is now pinned. A different valid-looking pair cannot replace it.
    fs::write(dir.join("check-first.json"), b"replaced").unwrap();
    assert!(inbox.gather(ids, None).await.is_err());
    assert_eq!(inbox.inputs["check-first.json"].as_slice(), b"original");
    fs::write(dir.join("check-first.json"), b"original").unwrap();
    fs::remove_file(dir.join("check-first.json")).unwrap();
    assert!(inbox.sample("check-first.json", 32).is_err());
    fs::write(dir.join("trust"), b"new").unwrap();
    assert!(inbox.unchanged().is_err());
}

#[tokio::test]
async fn wait_expires_without_output_and_late_files_can_be_collected() {
    let (_parent, dir) = state();
    let mut inbox = Inbox::open(&dir).unwrap();
    let ids = ["first", "last"];
    assert!(inbox
        .gather(ids, Some(Instant::now() + Duration::from_millis(10)))
        .await
        .is_err());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    let arrive = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        for id in ids {
            for kind in ["receipt", "check"] {
                write_document(&dir, &format!("{kind}-{id}.json"), b"fixture", false).unwrap();
            }
        }
    };
    let (result, ()) = tokio::join!(
        inbox.gather(ids, Some(Instant::now() + Duration::from_secs(5))),
        arrive
    );
    result.unwrap();
    assert_eq!(inbox.inputs.len(), 4);
    inbox.unchanged().unwrap();
}

#[tokio::test]
async fn a_crash_residue_or_mixed_role_cannot_be_published() {
    for name in [".collect-interrupted", "issuer.pk8", "wallet.sqlite3"] {
        let (_parent, dir) = state();
        let inbox = Inbox::open(&dir).unwrap();
        write_document(&dir, name, b"pending", false).unwrap();
        let group = fixture();
        assert!(group.publish(&inbox, true).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn directory_commit_never_clobbers_a_competing_destination() {
    let (_parent, dir) = state();
    let inbox = Inbox::open(&dir).unwrap();
    let first = dir.join("first");
    let other = dir.join("other");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&other).unwrap();
    let original = other.metadata().unwrap().ino();
    assert!(publish_directory(&inbox.lock, &first, "other").is_err());
    assert_eq!(other.metadata().unwrap().ino(), original);
    assert!(first.exists());
}
