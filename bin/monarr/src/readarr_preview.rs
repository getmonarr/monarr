use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use monarr_core::{CatalogItem, CatalogNode};
use monarr_db::Database;
use monarr_transition::harvesters::readarr_snapshot_preview;
use monarr_transition::readarr::project_readarr_preview;
use ring::rand::{SecureRandom, SystemRandom};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

const MAX_SOURCE_INSTANCE_BYTES: usize = 128;
const STAGED_DB_FILE: &str = "monarr.db";
const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Execute an offline Readarr snapshot preview, or stage a private native `monarr.db`
/// into a newly created `--stage-dir` without modifying the source or existing destinations.
pub(crate) async fn run(
    snapshot: &Path,
    source_instance: &str,
    stage_dir: Option<&Path>,
) -> Result<serde_json::Value> {
    validate_clean_path(snapshot, "snapshot")?;
    validate_regular_file_nofollow(snapshot, "snapshot")?;
    ensure_no_sqlite_sidecars(snapshot, "snapshot")?;
    validate_source_instance(source_instance)?;

    if let Some(dest_dir) = stage_dir {
        validate_clean_path(dest_dir, "stage directory")?;
        validate_stage_destination(dest_dir)?;
    }

    let preview = readarr_snapshot_preview(snapshot, source_instance)
        .map_err(|_| anyhow!("failed reading readarr snapshot preview"))?;

    let proposed_root = stage_dir
        .map(|dir| dir.join("library"))
        .unwrap_or_else(|| PathBuf::from("/library"));
    let projection = project_readarr_preview(&preview, &proposed_root, Utc::now())
        .map_err(|_| anyhow!("failed projecting readarr catalog preview"))?;

    if let Some(dest_dir) = stage_dir {
        stage_catalog_to_dir(&projection.items, &projection.nodes, dest_dir).await?;
    }

    Ok(serde_json::json!({
        "schema": "monarr.readarr.catalog-preview.v1",
        "dry_run": stage_dir.is_none(),
        "applied": stage_dir.is_some(),
        "items": projection.items.len(),
        "nodes": projection.nodes.len(),
        "holds": projection.holds,
        "grants_issued": 0,
    }))
}

async fn stage_catalog_to_dir(
    items: &[CatalogItem],
    nodes: &[CatalogNode],
    dest_dir: &Path,
) -> Result<()> {
    validate_clean_path(dest_dir, "stage directory")?;
    let (mut guard, parent_fd, scratch_name, dest_name) = ScratchDirGuard::create_beside(dest_dir)?;
    let scratch_dir = guard.path()?.to_path_buf();
    let staged_db_path = scratch_dir.join(STAGED_DB_FILE);

    let db = Database::open(&staged_db_path)
        .map_err(|_| anyhow!("failed initializing staged catalog database"))?;
    db.upsert_catalog_items_batch(items)
        .await
        .map_err(|_| anyhow!("failed staging catalog items"))?;
    db.upsert_catalog_nodes_batch(nodes)
        .await
        .map_err(|_| anyhow!("failed staging catalog nodes"))?;
    db.checkpoint_truncate()
        .await
        .map_err(|_| anyhow!("failed checkpointing staged catalog database"))?;
    drop(db);

    ensure_no_sqlite_sidecars(&staged_db_path, "staged database")?;
    finalize_staged_db_file(&staged_db_path)?;
    verify_only_staged_db_present(&scratch_dir)?;
    sync_dir_path(&scratch_dir)?;

    publish_directory_noreplace(&parent_fd, &scratch_name, &dest_name)?;
    guard.disarm();
    sync_parent_fd(&parent_fd)?;
    Ok(())
}

fn validate_source_instance(source_instance: &str) -> Result<()> {
    if source_instance.is_empty()
        || source_instance.len() > MAX_SOURCE_INSTANCE_BYTES
        || source_instance.trim() != source_instance
        || !source_instance.is_ascii()
        || source_instance.bytes().any(|b| b.is_ascii_control())
    {
        bail!("source instance identifier is missing or invalid");
    }
    Ok(())
}

fn validate_clean_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        bail!("{label} path cannot be empty");
    }
    if raw.contains('\0') {
        bail!("{label} path contains forbidden NUL byte");
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            bail!("{label} path contains forbidden parent traversal segment");
        }
    }
    Ok(())
}

fn validate_regular_file_nofollow(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| anyhow!("{label} file does not exist or is inaccessible"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("{label} path must be a regular non-symlink file");
    }
    Ok(())
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn ensure_no_sqlite_sidecars(db_path: &Path, label: &str) -> Result<()> {
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let sidecar = sqlite_sidecar_path(db_path, suffix);
        match fs::symlink_metadata(&sidecar) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(_) => bail!("{label} has unexpected SQLite sidecar file"),
            Err(_) => bail!("failed inspecting {label} sidecar file"),
        }
    }
    Ok(())
}

fn normalized_parent(path: &Path) -> Result<&Path> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("stage directory path has no parent directory"))?;
    if parent.as_os_str().is_empty() {
        Ok(Path::new("."))
    } else {
        Ok(parent)
    }
}

fn extract_dest_name(dest_dir: &Path) -> Result<&str> {
    let dest_name = dest_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid stage directory name"))?;
    if dest_name.is_empty() || dest_name == "." || dest_name == ".." {
        bail!("invalid stage directory name");
    }
    Ok(dest_name)
}

fn ensure_missing_no_alias(parent: &Path, destination: &Path, dest_name: &str) -> Result<()> {
    match fs::symlink_metadata(destination) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Ok(_) => bail!("stage directory already exists"),
        Err(_) => bail!("failed inspecting stage directory path"),
    }
    let folded = dest_name.to_ascii_lowercase();
    let entries =
        fs::read_dir(parent).map_err(|_| anyhow!("failed reading stage parent directory"))?;
    for entry in entries {
        let entry = entry.map_err(|_| anyhow!("failed reading stage parent entry"))?;
        let existing = entry.file_name();
        if existing.to_string_lossy().to_ascii_lowercase() == folded {
            bail!("stage directory name conflicts with existing entry");
        }
    }
    Ok(())
}

fn validate_stage_destination(dest_dir: &Path) -> Result<()> {
    let parent = normalized_parent(dest_dir)?;
    let dest_name = extract_dest_name(dest_dir)?;
    let _parent_fd = open_dir_nofollow(parent)?;
    ensure_missing_no_alias(parent, dest_dir, dest_name)?;
    Ok(())
}

#[cfg(unix)]
fn open_dir_nofollow(dir: &Path) -> Result<File> {
    use rustix::fs::OFlags;
    use std::os::unix::fs::OpenOptionsExt as _;

    let meta = fs::symlink_metadata(dir)
        .map_err(|_| anyhow!("stage parent directory does not exist or is inaccessible"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("stage parent directory must be a real directory, not a symlink");
    }
    let flags = (OFlags::NOFOLLOW | OFlags::DIRECTORY).bits() as i32;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(dir)
        .map_err(|_| anyhow!("failed opening stage parent directory"))?;
    let opened = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting stage parent directory"))?;
    if !opened.is_dir() {
        bail!("stage parent path is not a directory");
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_dir_nofollow(dir: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|_| anyhow!("stage parent directory does not exist or is inaccessible"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("stage parent directory must be a real directory, not a symlink");
    }
    OpenOptions::new()
        .read(true)
        .open(dir)
        .map_err(|_| anyhow!("failed opening stage parent directory"))
}

fn sync_dir_path(dir: &Path) -> Result<()> {
    let dir_fd = open_dir_nofollow(dir)?;
    if let Err(err) = dir_fd.sync_all() {
        if err.kind() != ErrorKind::InvalidInput {
            bail!("failed syncing staging directory");
        }
    }
    Ok(())
}

fn sync_parent_fd(parent_fd: &File) -> Result<()> {
    if let Err(err) = parent_fd.sync_all() {
        if err.kind() != ErrorKind::InvalidInput {
            bail!("failed syncing stage parent directory");
        }
    }
    Ok(())
}

fn finalize_staged_db_file(db_path: &Path) -> Result<()> {
    validate_regular_file_nofollow(db_path, "staged database")?;
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(db_path)
            .map_err(|_| anyhow!("failed opening staged database"))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| anyhow!("failed setting staged database permissions"))?;
        file.sync_all()
            .map_err(|_| anyhow!("failed syncing staged database"))?;
    }
    #[cfg(not(unix))]
    {
        let file = OpenOptions::new()
            .read(true)
            .open(db_path)
            .map_err(|_| anyhow!("failed opening staged database"))?;
        file.sync_all()
            .map_err(|_| anyhow!("failed syncing staged database"))?;
    }
    Ok(())
}

fn verify_only_staged_db_present(scratch_dir: &Path) -> Result<()> {
    let mut saw_db = false;
    let entries =
        fs::read_dir(scratch_dir).map_err(|_| anyhow!("failed inspecting staging directory"))?;
    for entry in entries {
        let entry = entry.map_err(|_| anyhow!("failed inspecting staging entry"))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            bail!("unexpected entry in staging directory");
        };
        if name_str == STAGED_DB_FILE && !saw_db {
            validate_regular_file_nofollow(&scratch_dir.join(name_str), "staged database")?;
            saw_db = true;
        } else {
            bail!("unexpected sibling file in staging directory");
        }
    }
    if !saw_db {
        bail!("staged database missing from staging directory");
    }
    Ok(())
}

#[cfg(unix)]
fn publish_directory_noreplace(
    parent_fd: &File,
    scratch_name: &str,
    dest_name: &str,
) -> Result<()> {
    use rustix::fs::{renameat_with, RenameFlags};

    renameat_with(
        parent_fd,
        scratch_name,
        parent_fd,
        dest_name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| anyhow!("failed atomically publishing stage directory without overwrite"))
}

#[cfg(not(unix))]
fn publish_directory_noreplace(
    _parent_fd: &File,
    _scratch_name: &str,
    _dest_name: &str,
) -> Result<()> {
    bail!("readarr-preview --stage-dir is only supported on Unix platforms")
}

struct ScratchDirGuard {
    path: Option<PathBuf>,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

impl ScratchDirGuard {
    fn create_beside(destination: &Path) -> Result<(Self, File, String, String)> {
        let parent = normalized_parent(destination)?;
        let dest_name = extract_dest_name(destination)?;
        let parent_fd = open_dir_nofollow(parent)?;
        ensure_missing_no_alias(parent, destination, dest_name)?;

        let mut rand_bytes = [0u8; 8];
        SystemRandom::new()
            .fill(&mut rand_bytes)
            .map_err(|_| anyhow!("failed generating staging directory name"))?;
        let scratch_name = format!(
            ".monarr-readarr-stage-{}-{}",
            std::process::id(),
            hex::encode(rand_bytes)
        );
        let scratch_path = parent.join(&scratch_name);

        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(&scratch_path)
            .map_err(|_| anyhow!("failed creating private staging directory"))?;

        #[cfg(unix)]
        let dev_ino = {
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

            fs::set_permissions(&scratch_path, fs::Permissions::from_mode(0o700))
                .map_err(|_| anyhow!("failed setting staging directory permissions"))?;
            let meta = fs::symlink_metadata(&scratch_path)
                .map_err(|_| anyhow!("failed inspecting staging directory"))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                bail!("staging directory has unexpected file type");
            }
            (meta.dev(), meta.ino())
        };

        let guard = Self {
            path: Some(scratch_path),
            #[cfg(unix)]
            dev_ino,
        };
        Ok((guard, parent_fd, scratch_name, dest_name.to_string()))
    }

    fn path(&self) -> Result<&Path> {
        self.path
            .as_deref()
            .ok_or_else(|| anyhow!("staging directory already finalized"))
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for ScratchDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            if let Ok(meta) = fs::symlink_metadata(&path) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    if !meta.file_type().is_symlink()
                        && meta.is_dir()
                        && (meta.dev(), meta.ino()) == self.dev_ino
                    {
                        let _ = fs::remove_dir_all(&path);
                    }
                }
                #[cfg(not(unix))]
                {
                    if !meta.file_type().is_symlink() && meta.is_dir() {
                        let _ = fs::remove_dir_all(&path);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogNodeKind, MediaKind, NodeStatus};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "monarr-readarr-preview-unit-{}-{}",
                std::process::id(),
                seq
            ));
            fs::create_dir_all(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_item_and_node(root: &Path) -> (CatalogItem, CatalogNode) {
        let now = Utc::now();
        let item_id = "readarr-item-1".to_string();
        let item = CatalogItem {
            id: item_id.clone(),
            kind: MediaKind::Book,
            title: "Example Book".to_string(),
            year: Some(2024),
            external_id: Some("work-1".to_string()),
            monitored: false,
            quality_profile: "default".to_string(),
            root_path: root.join("library"),
            status: "missing".to_string(),
            metadata_json: serde_json::json!({
                "source_instance": "readarr-main",
                "source_work_id": 1,
                "original_monitored": true,
            }),
            created_at: now,
            updated_at: now,
        };
        let node = CatalogNode {
            id: "readarr-node-1".to_string(),
            catalog_item_id: item_id,
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "First Edition".to_string(),
            monitored: false,
            air_or_release_at: None,
            status: NodeStatus::Unmonitored,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "eng",
                "edition_id": 10,
                "isbn13": "9780000000001",
            }),
            created_at: now,
            updated_at: now,
        };
        (item, node)
    }

    #[tokio::test]
    async fn readarr_preview_stage_no_clobber_preserves_existing_dir_and_cleans_scratch() {
        let root = TestDir::new();
        let existing_stage = root.0.join("stage");
        fs::create_dir(&existing_stage).unwrap();
        let sentinel = existing_stage.join("sentinel.txt");
        fs::write(&sentinel, b"preserve-user-content").unwrap();

        let (item, node) = sample_item_and_node(&existing_stage);
        let err = stage_catalog_to_dir(&[item], &[node], &existing_stage)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read(&sentinel).unwrap(), b"preserve-user-content");
        assert!(!fs::read_dir(&root.0).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".monarr-readarr-stage-")
        }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readarr_preview_stage_no_clobber_refuses_symlink_destination() {
        let root = TestDir::new();
        let target_dir = root.0.join("target");
        fs::create_dir(&target_dir).unwrap();
        let sentinel = target_dir.join("keep.txt");
        fs::write(&sentinel, b"untouched").unwrap();

        let stage_link = root.0.join("stage-link");
        std::os::unix::fs::symlink(&target_dir, &stage_link).unwrap();

        let (item, node) = sample_item_and_node(&stage_link);
        let err = stage_catalog_to_dir(&[item], &[node], &stage_link)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(fs::symlink_metadata(&stage_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readarr_preview_stage_creates_private_native_db_with_no_residual_wal() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = TestDir::new();
        let stage_dir = root.0.join("staged-readarr");
        let (item, node) = sample_item_and_node(&stage_dir);

        stage_catalog_to_dir(
            std::slice::from_ref(&item),
            std::slice::from_ref(&node),
            &stage_dir,
        )
        .await
        .expect("fresh stage directory should succeed");

        let db_path = stage_dir.join(STAGED_DB_FILE);
        assert!(db_path.is_file());
        assert!(ensure_no_sqlite_sidecars(&db_path, "staged database").is_ok());

        let dir_mode = fs::symlink_metadata(&stage_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let db_mode = fs::symlink_metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(db_mode, 0o600);

        let reopened = Database::open(&db_path).expect("staged DB should open cleanly");
        let items = reopened
            .list_catalog_items(Some(MediaKind::Book))
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, item.id);
        assert!(!items[0].monitored);
        let nodes = reopened.list_catalog_nodes(&item.id).await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, node.id);
        assert!(!nodes[0].monitored);
    }
}
