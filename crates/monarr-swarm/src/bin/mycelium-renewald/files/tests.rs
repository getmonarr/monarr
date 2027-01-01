use super::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use tempfile::TempDir;

fn private(parent: &Path) {
    fs::create_dir(parent).unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn shared_day_is_pinned_and_member_state_stays_local() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("publisher");
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    for path in [&source, &first, &second] {
        private(path);
    }
    let publisher = Directory::open(&source).unwrap();
    publisher.save_round(b"private").unwrap();
    Directory::open(&first)
        .unwrap()
        .publish_day(8, b"stale")
        .unwrap();
    let a = Directory::open_with_daily(&first, Some(&source)).unwrap();
    let b = Directory::open_with_daily(&second, Some(&source)).unwrap();
    assert!(a.shared_day() && b.shared_day() && !publisher.shared_day());
    assert!(Directory::open(&first).is_err());
    assert!(a.epoch(8).is_err());
    assert!(a.read(ROUND, ROUND_LIMIT).is_err());
    assert!(a.publish_day(8, b"wrong").is_err());
    assert!(a.save_round(b"wrong").is_err());
    a.init_journal().unwrap();
    assert!(first.join(JOURNAL).is_file());
    assert!(!source.join(JOURNAL).exists());
    publisher.publish_day(8, b"first").unwrap();
    assert_eq!(a.epoch(8).unwrap().as_slice(), b"first");
    assert_eq!(b.epoch(8).unwrap().as_slice(), b"first");
    let old = temp.path().join("moved");
    fs::rename(&source, &old).unwrap();
    private(&source);
    Directory::open(&source)
        .unwrap()
        .publish_day(8, b"unrelated")
        .unwrap();
    publisher.publish_day(8, b"replacement").unwrap();
    assert_eq!(a.epoch(8).unwrap().as_slice(), b"replacement");
    assert_eq!(b.epoch(8).unwrap().as_slice(), b"replacement");
    fs::set_permissions(&old, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(a.epoch(8).is_err());
    assert!(publisher.publish_day(8, b"unsafe").is_err());
}

#[tokio::test]
async fn last_check_sees_staged_bytes_and_can_hold_initial_and_replacement_publication() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().join("authority");
    private(&base);
    let files = Directory::open(&base).unwrap();
    for existing in [false, true] {
        let mut checked = false;
        let staged = || {
            let mut candidates = fs::read_dir(&base)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".renewal-")
                });
            let candidate = candidates.next();
            assert!(candidates.next().is_none());
            candidate
        };
        assert!(files
            .publish_checked(5, b"candidate", || {
                checked = true;
                assert_eq!(fs::read(staged().unwrap()).unwrap(), b"candidate");
                assert_eq!(files.epoch(5).is_ok(), existing);
                None
            })
            .is_err());
        assert!(checked);
        assert!(staged().is_none());
        if existing {
            assert_eq!(files.epoch(5).unwrap().as_slice(), b"original");
        } else {
            assert!(!base.join("epoch-5.json").exists());
            files.publish_day(5, b"original").unwrap();
        }
    }
}

#[tokio::test]
async fn external_source_must_be_private_and_distinct() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().join("member");
    let source = temp.path().join("shared");
    private(&base);
    let rejected = |path: &Path| assert!(Directory::open_with_daily(&base, Some(path)).is_err());
    rejected(&base);
    rejected(&base.join("."));
    rejected(&source);
    private(&source);
    let alias = temp.path().join("alias");
    symlink(&source, &alias).unwrap();
    rejected(&alias);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
    rejected(&source);
}

#[tokio::test]
async fn both_documents_have_durable_complete_versions_and_bounds() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().join("authority");
    private(&base);
    let files = Directory::open(&base).unwrap();
    for (name, cap) in [(ROUND, ROUND_LIMIT), ("epoch-9.json", DAY_LIMIT)] {
        let save = |bytes: &[u8]| match name {
            ROUND => files.save_round(bytes),
            _ => files.publish_day(9, bytes),
        };
        let path = base.join(name);
        assert!(save(b"").is_err());
        assert!(!path.exists());
        save(b"original").unwrap();
        let mut original = File::open(&path).unwrap();
        let bytes = vec![b'x'; cap];
        save(&bytes).unwrap();
        let mut old = String::new();
        original.read_to_string(&mut old).unwrap();
        assert_eq!(old, "original");
        let m = path.metadata().unwrap();
        assert_eq!(m.mode() & 0o7777, 0o600);
        assert_eq!(m.nlink(), 1);
        assert!(save(&vec![0; cap + 1]).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        save(b"published").unwrap();
    }
    assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
    drop(files);
    let reopened = Directory::open(&base).unwrap();
    let round = reopened.read(ROUND, ROUND_LIMIT).unwrap();
    assert_eq!(round.as_slice(), b"published");
    assert_eq!(reopened.epoch(9).unwrap().as_slice(), b"published");
}

#[tokio::test]
async fn unsafe_existing_documents_survive_failed_updates() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().join("authority");
    private(&base);
    let files = Directory::open(&base).unwrap();
    for (name, cap) in [(ROUND, ROUND_LIMIT), ("epoch-9.json", DAY_LIMIT)] {
        let save = |bytes: &[u8]| match name {
            ROUND => files.save_round(bytes),
            _ => files.publish_day(9, bytes),
        };
        let path = base.join(name);
        let backup = temp.path().join(name);
        save(b"intact").unwrap();
        fs::hard_link(&path, &backup).unwrap();
        assert!(save(b"unexpected").is_err());
        assert_eq!(path.metadata().unwrap().nlink(), 2);
        fs::remove_file(&path).unwrap();
        symlink(&backup, &path).unwrap();
        assert!(save(b"unexpected").is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read(&backup).unwrap(), b"intact");
        fs::remove_file(&path).unwrap();
        fs::rename(&backup, &path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(save(b"unexpected").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"intact");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for invalid in [Vec::new(), vec![b'x'; cap + 1]] {
            fs::write(&path, &invalid).unwrap();
            assert!(save(b"unexpected").is_err());
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
    }
}
