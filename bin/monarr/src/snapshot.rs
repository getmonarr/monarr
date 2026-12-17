//! Offline fail-closed database and configuration snapshot/restore for Linux and macOS.

use anyhow::Result;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod imp {
    use anyhow::{anyhow, bail, Result};
    use base64::Engine as _;
    use chrono::Utc;
    use monarr_core::{MonarrConfig, SecretVault, Zeroizing};
    use monarr_db::rusqlite::{params, Connection, OpenFlags};
    use ring::digest::{Context, SHA256};
    use ring::rand::{SecureRandom, SystemRandom};
    use rustix::fs::{renameat_with, OFlags, RenameFlags};
    use serde::{Deserialize, Serialize};
    use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    const ENVELOPE_VERSION: u32 = 1;
    const ENVELOPE_DOMAIN: &str = "monarr-db-config-snapshot-v1";
    const SNAPSHOT_DB_FILE: &str = "monarr.db";
    const SNAPSHOT_CONFIG_FILE: &str = "config.sealed.json";
    const RECOVERED_CONFIG_FILE: &str = "monarr.toml.recovered";

    const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;
    const MAX_ENVELOPE_BYTES: usize = 8 * 1024 * 1024;
    const MAX_CREATED_AT_BYTES: usize = 64;
    const NONCE_BYTES: usize = 12;
    const GCM_TAG_BYTES: usize = 16;
    const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

    #[derive(Debug, Serialize, Deserialize)]
    struct SealedConfigEnvelope {
        version: u32,
        domain: String,
        db_sha256: String,
        db_bytes: u64,
        config_bytes: u64,
        created_at: String,
        nonce_b64: String,
        ciphertext_b64: String,
    }

    struct ScratchDirGuard {
        path: Option<PathBuf>,
        dev_ino: (u64, u64),
    }

    impl ScratchDirGuard {
        fn create_beside(destination: &Path) -> Result<(Self, File, String, String)> {
            let parent = normalized_parent(destination)?;
            let dest_name = destination
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow!("invalid destination directory name"))?;
            if dest_name.is_empty() || dest_name == "." || dest_name == ".." {
                bail!("invalid destination directory name");
            }

            let parent_fd = open_dir_nofollow(parent)?;
            ensure_missing_no_alias(parent, destination, dest_name)?;

            let mut rand_bytes = [0u8; 8];
            SystemRandom::new()
                .fill(&mut rand_bytes)
                .map_err(|_| anyhow!("CSPRNG failure generating scratch directory name"))?;
            let scratch_name = format!(
                ".monarr-snapshot-tmp-{}-{}",
                std::process::id(),
                hex::encode(rand_bytes)
            );
            let scratch_path = parent.join(&scratch_name);

            DirBuilder::new()
                .mode(0o700)
                .create(&scratch_path)
                .map_err(|_| anyhow!("failed creating private scratch directory"))?;
            fs::set_permissions(&scratch_path, Permissions::from_mode(0o700))
                .map_err(|_| anyhow!("failed setting scratch directory permissions"))?;

            let meta = fs::symlink_metadata(&scratch_path)
                .map_err(|_| anyhow!("failed inspecting scratch directory"))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                bail!("scratch directory has unexpected file type");
            }

            let guard = Self {
                path: Some(scratch_path),
                dev_ino: (meta.dev(), meta.ino()),
            };
            Ok((guard, parent_fd, scratch_name, dest_name.to_string()))
        }

        fn path(&self) -> Result<&Path> {
            self.path
                .as_deref()
                .ok_or_else(|| anyhow!("scratch directory already finalized"))
        }

        fn disarm(&mut self) {
            self.path = None;
        }
    }

    impl Drop for ScratchDirGuard {
        fn drop(&mut self) {
            if let Some(path) = self.path.take() {
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if !meta.file_type().is_symlink()
                        && meta.is_dir()
                        && (meta.dev(), meta.ino()) == self.dev_ino
                    {
                        let _ = fs::remove_dir_all(&path);
                    }
                }
            }
        }
    }

    pub(super) fn create(config: &Path, output: &Path, key_file: &Path) -> Result<()> {
        create_inner(config, output, key_file, |_| Ok(()))
    }

    #[cfg(test)]
    pub(super) fn create_with_before_publish<F>(
        config: &Path,
        output: &Path,
        key_file: &Path,
        before_publish: F,
    ) -> Result<()>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        create_inner(config, output, key_file, before_publish)
    }

    fn create_inner<F>(
        config: &Path,
        output: &Path,
        key_file: &Path,
        before_publish: F,
    ) -> Result<()>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        let vault = SecretVault::load_from_key_file(key_file)
            .map_err(|_| anyhow!("failed to load vault key file"))?;

        let (raw_config, parsed_cfg, config_id_before) = read_and_validate_config(config)?;
        let db_path = parsed_cfg.resolved_db_path();
        let src_db_id_before = validate_regular_file_nofollow(&db_path, "database")?;
        ensure_no_sqlite_sidecars(&db_path)?;

        let (mut guard, parent_fd, scratch_name, dest_name) =
            ScratchDirGuard::create_beside(output)?;
        let scratch_dir = guard.path()?.to_path_buf();
        let scratch_db = scratch_dir.join(SNAPSHOT_DB_FILE);
        let scratch_envelope = scratch_dir.join(SNAPSHOT_CONFIG_FILE);

        let (db_sha256, db_bytes) = copy_regular_file_0600_hashed(&db_path, &scratch_db)?;
        if db_bytes == 0 {
            bail!("database snapshot is empty");
        }

        ensure_source_unchanged_after_capture(
            config,
            config_id_before,
            &raw_config,
            &db_path,
            src_db_id_before,
            &db_sha256,
            db_bytes,
        )?;

        verify_database_and_vault(&scratch_db, &vault)?;
        ensure_no_sqlite_sidecars(&scratch_db)?;

        let created_at = Utc::now().to_rfc3339();
        if created_at.len() > MAX_CREATED_AT_BYTES {
            bail!("timestamp exceeds metadata bound");
        }
        let config_bytes = raw_config.len() as u64;
        let aad = build_aad(
            ENVELOPE_VERSION,
            ENVELOPE_DOMAIN,
            &db_sha256,
            db_bytes,
            config_bytes,
            &created_at,
        );

        let (ciphertext, nonce) = vault
            .seal_with_aad(&aad, raw_config.as_str())
            .map_err(|_| anyhow!("failed sealing configuration"))?;

        let envelope = SealedConfigEnvelope {
            version: ENVELOPE_VERSION,
            domain: ENVELOPE_DOMAIN.to_string(),
            db_sha256,
            db_bytes,
            config_bytes,
            created_at,
            nonce_b64: base64::engine::general_purpose::STANDARD.encode(nonce),
            ciphertext_b64: base64::engine::general_purpose::STANDARD.encode(ciphertext),
        };
        let envelope_json = serde_json::to_vec_pretty(&envelope)
            .map_err(|_| anyhow!("failed serializing sealed envelope"))?;
        if envelope_json.len() > MAX_ENVELOPE_BYTES {
            bail!("sealed envelope exceeds size bound");
        }

        write_private_file_0600(&scratch_envelope, &envelope_json)?;
        sync_dir_path(&scratch_dir)?;

        before_publish(&scratch_dir)?;

        publish_directory_noreplace(&parent_fd, &scratch_name, &dest_name)?;
        guard.disarm();
        parent_fd
            .sync_all()
            .map_err(|_| anyhow!("failed syncing destination parent directory"))?;
        Ok(())
    }

    pub(super) fn restore(input: &Path, output: &Path, key_file: &Path) -> Result<()> {
        let vault = SecretVault::load_from_key_file(key_file)
            .map_err(|_| anyhow!("failed to load vault key file"))?;

        validate_snapshot_input_dir(input)?;
        let input_db = input.join(SNAPSHOT_DB_FILE);
        let input_envelope = input.join(SNAPSHOT_CONFIG_FILE);

        let envelope = read_and_validate_envelope(&input_envelope)?;

        let (mut guard, parent_fd, scratch_name, dest_name) =
            ScratchDirGuard::create_beside(output)?;
        let scratch_dir = guard.path()?.to_path_buf();
        let scratch_db = scratch_dir.join(SNAPSHOT_DB_FILE);
        let scratch_config = scratch_dir.join(RECOVERED_CONFIG_FILE);

        let (copied_sha256, copied_bytes) = copy_regular_file_0600_hashed(&input_db, &scratch_db)?;
        if copied_bytes != envelope.db_bytes || copied_sha256 != envelope.db_sha256 {
            bail!("database integrity mismatch against sealed envelope");
        }

        let recovered_config = decrypt_envelope_config(&vault, &envelope)?;

        verify_database_and_vault(&scratch_db, &vault)?;
        ensure_no_sqlite_sidecars(&scratch_db)?;

        write_private_file_0600(&scratch_config, recovered_config.as_bytes())?;
        sync_dir_path(&scratch_dir)?;

        publish_directory_noreplace(&parent_fd, &scratch_name, &dest_name)?;
        guard.disarm();
        parent_fd
            .sync_all()
            .map_err(|_| anyhow!("failed syncing destination parent directory"))?;
        Ok(())
    }

    fn normalized_parent(path: &Path) -> Result<&Path> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("destination path has no parent directory"))?;
        if parent.as_os_str().is_empty() {
            Ok(Path::new("."))
        } else {
            Ok(parent)
        }
    }

    fn open_dir_nofollow(dir: &Path) -> Result<File> {
        let meta = fs::symlink_metadata(dir)
            .map_err(|_| anyhow!("parent directory does not exist or is inaccessible"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!("parent directory must be a real directory, not a symlink");
        }
        let flags = (OFlags::NOFOLLOW | OFlags::DIRECTORY).bits() as i32;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(dir)
            .map_err(|_| anyhow!("failed opening parent directory"))?;
        let opened = file
            .metadata()
            .map_err(|_| anyhow!("failed inspecting parent directory"))?;
        if !opened.is_dir() {
            bail!("parent path is not a directory");
        }
        Ok(file)
    }

    fn sync_dir_path(dir: &Path) -> Result<()> {
        let dir_fd = open_dir_nofollow(dir)?;
        dir_fd
            .sync_all()
            .map_err(|_| anyhow!("failed syncing directory"))?;
        Ok(())
    }

    fn ensure_missing_no_alias(parent: &Path, destination: &Path, dest_name: &str) -> Result<()> {
        match fs::symlink_metadata(destination) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(_) => bail!("destination already exists"),
            Err(_) => bail!("failed inspecting destination path"),
        }
        let folded = dest_name.to_ascii_lowercase();
        let entries = fs::read_dir(parent)
            .map_err(|_| anyhow!("failed reading destination parent directory"))?;
        for entry in entries {
            let entry = entry.map_err(|_| anyhow!("failed reading destination parent entry"))?;
            let existing = entry.file_name();
            if existing.to_string_lossy().to_ascii_lowercase() == folded {
                bail!("destination name conflicts with existing entry or case alias");
            }
        }
        Ok(())
    }

    fn publish_directory_noreplace(
        parent_fd: &File,
        scratch_name: &str,
        dest_name: &str,
    ) -> Result<()> {
        renameat_with(
            parent_fd,
            scratch_name,
            parent_fd,
            dest_name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|_| anyhow!("failed atomically publishing output directory without overwrite"))
    }

    fn validate_regular_file_nofollow(path: &Path, label: &str) -> Result<(u64, u64)> {
        let meta = fs::symlink_metadata(path)
            .map_err(|_| anyhow!("{label} file does not exist or is inaccessible"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!("{label} path must be a regular non-symlink file");
        }
        Ok((meta.dev(), meta.ino()))
    }

    fn open_regular_file_nofollow(path: &Path, label: &str) -> Result<(File, (u64, u64), u64)> {
        validate_regular_file_nofollow(path, label)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(path)
            .map_err(|_| anyhow!("failed opening {label} file"))?;
        let meta = file
            .metadata()
            .map_err(|_| anyhow!("failed inspecting {label} file"))?;
        if !meta.is_file() {
            bail!("{label} path is not a regular file");
        }
        Ok((file, (meta.dev(), meta.ino()), meta.len()))
    }

    fn read_bounded_utf8_nofollow(
        path: &Path,
        max_bytes: usize,
        label: &str,
    ) -> Result<(Zeroizing<String>, (u64, u64))> {
        let (file, dev_ino, len) = open_regular_file_nofollow(path, label)?;
        if len > max_bytes as u64 {
            bail!("{label} file exceeds maximum allowed size");
        }
        let mut buf = Zeroizing::new(Vec::with_capacity(len as usize));
        file.take((max_bytes as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|_| anyhow!("failed reading {label} file"))?;
        if buf.len() > max_bytes {
            bail!("{label} file exceeds maximum allowed size");
        }
        let text = String::from_utf8(std::mem::take(&mut *buf))
            .map_err(|_| anyhow!("{label} file is not valid UTF-8"))?;
        Ok((Zeroizing::new(text), dev_ino))
    }

    fn read_and_validate_config(
        config: &Path,
    ) -> Result<(Zeroizing<String>, MonarrConfig, (u64, u64))> {
        let (raw_before, id_before) =
            read_bounded_utf8_nofollow(config, MAX_CONFIG_BYTES, "configuration")?;

        let parsed = MonarrConfig::load_from_path(config)
            .map_err(|_| anyhow!("failed to parse configuration file"))?;

        let (raw_after, id_after) =
            read_bounded_utf8_nofollow(config, MAX_CONFIG_BYTES, "configuration")?;
        if id_before != id_after || raw_before.as_str() != raw_after.as_str() {
            bail!("configuration file changed during snapshot");
        }

        Ok((raw_before, parsed, id_before))
    }

    fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        PathBuf::from(os)
    }

    fn ensure_no_sqlite_sidecars(db_path: &Path) -> Result<()> {
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            let sidecar = sqlite_sidecar_path(db_path, suffix);
            match fs::symlink_metadata(&sidecar) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Ok(_) => bail!("refusing offline snapshot: database has SQLite sidecar ({suffix})"),
                Err(_) => bail!("failed inspecting database sidecar ({suffix})"),
            }
        }
        Ok(())
    }

    fn ensure_source_unchanged_after_capture(
        config: &Path,
        config_id_before: (u64, u64),
        raw_config_before: &Zeroizing<String>,
        db_path: &Path,
        db_id_before: (u64, u64),
        captured_sha256: &str,
        captured_bytes: u64,
    ) -> Result<()> {
        ensure_no_sqlite_sidecars(db_path)?;
        let db_id_after = validate_regular_file_nofollow(db_path, "database")?;
        let (src_sha256_after, src_bytes_after) = hash_file_sha256_nofollow(db_path)?;
        if db_id_before != db_id_after
            || src_bytes_after != captured_bytes
            || src_sha256_after != captured_sha256
        {
            bail!("source database changed during offline snapshot");
        }

        let (raw_config_after, config_id_after) =
            read_bounded_utf8_nofollow(config, MAX_CONFIG_BYTES, "configuration")?;
        if config_id_before != config_id_after
            || raw_config_before.as_str() != raw_config_after.as_str()
        {
            bail!("configuration file changed during snapshot");
        }
        Ok(())
    }

    fn sqlite_immutable_ro_uri(path: &Path) -> Result<String> {
        use std::fmt::Write as _;

        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|_| anyhow!("failed resolving current working directory"))?
                .join(path)
        };
        let bytes = abs.as_os_str().as_bytes();
        let mut uri = String::with_capacity(bytes.len() + 32);
        uri.push_str("file://");
        for &b in bytes {
            if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
                uri.push(b as char);
            } else {
                let _ = write!(uri, "%{b:02X}");
            }
        }
        uri.push_str("?mode=ro&immutable=1");
        Ok(uri)
    }

    fn verify_database_and_vault(db_path: &Path, vault: &SecretVault) -> Result<()> {
        validate_regular_file_nofollow(db_path, "database")?;
        let uri = sqlite_immutable_ro_uri(db_path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&uri, flags)
            .map_err(|_| anyhow!("failed opening database for verification"))?;
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|_| anyhow!("failed enforcing read-only mode during verification"))?;

        verify_integrity_check(&conn)?;
        verify_foreign_key_check(&conn)?;
        verify_recognized_schema(&conn)?;
        verify_vault_records(&conn, vault)?;
        Ok(())
    }

    fn verify_integrity_check(conn: &Connection) -> Result<()> {
        let mut stmt = conn
            .prepare("PRAGMA integrity_check;")
            .map_err(|_| anyhow!("failed preparing SQLite integrity_check"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| anyhow!("failed executing SQLite integrity_check"))?;
        let mut count = 0usize;
        for row in rows {
            let msg = row.map_err(|_| anyhow!("failed reading SQLite integrity_check row"))?;
            count += 1;
            if !msg.eq_ignore_ascii_case("ok") {
                bail!("SQLite integrity_check failed");
            }
        }
        if count == 0 {
            bail!("SQLite integrity_check returned no result");
        }
        Ok(())
    }

    fn verify_foreign_key_check(conn: &Connection) -> Result<()> {
        let mut stmt = conn
            .prepare("PRAGMA foreign_key_check;")
            .map_err(|_| anyhow!("failed preparing SQLite foreign_key_check"))?;
        let mut rows = stmt
            .query([])
            .map_err(|_| anyhow!("failed executing SQLite foreign_key_check"))?;
        if rows
            .next()
            .map_err(|_| anyhow!("failed reading SQLite foreign_key_check"))?
            .is_some()
        {
            bail!("SQLite foreign_key_check detected constraint violations");
        }
        Ok(())
    }

    fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .ok();
        Ok(exists.is_some())
    }

    fn verify_recognized_schema(conn: &Connection) -> Result<()> {
        for required in ["schema_migrations", "catalog_items", "secrets_vault"] {
            if !table_exists(conn, required)? {
                bail!("database is missing recognized Monarr schema table ({required})");
            }
        }
        let has_migrations: i64 = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations)",
                params![],
                |row| row.get(0),
            )
            .map_err(|_| anyhow!("failed checking schema_migrations"))?;
        if has_migrations == 0 {
            bail!("database schema_migrations is empty");
        }
        Ok(())
    }

    fn verify_vault_records(conn: &Connection, vault: &SecretVault) -> Result<()> {
        let mut stmt = conn
            .prepare("SELECT key, ciphertext, nonce FROM secrets_vault")
            .map_err(|_| anyhow!("failed querying secrets_vault"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(|_| anyhow!("failed reading secrets_vault rows"))?;

        for row in rows {
            let (key, ciphertext, nonce) =
                row.map_err(|_| anyhow!("failed decoding secrets_vault row"))?;
            let _plaintext = vault
                .open(&key, &ciphertext, &nonce)
                .map_err(|_| anyhow!("vault key failed to decrypt secrets_vault record"))?;
        }
        Ok(())
    }

    fn hash_file_sha256_nofollow(path: &Path) -> Result<(String, u64)> {
        let (mut file, _, _) = open_regular_file_nofollow(path, "database")?;
        let mut ctx = Context::new(&SHA256);
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|_| anyhow!("failed reading database for SHA-256"))?;
            if n == 0 {
                break;
            }
            ctx.update(&buf[..n]);
            total += n as u64;
        }
        Ok((hex::encode(ctx.finish().as_ref()), total))
    }

    fn copy_regular_file_0600_hashed(src: &Path, dst: &Path) -> Result<(String, u64)> {
        let (mut src_file, _, _) = open_regular_file_nofollow(src, "snapshot database")?;
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dst)
            .map_err(|_| anyhow!("failed creating staged database file"))?;
        dst_file
            .set_permissions(Permissions::from_mode(0o600))
            .map_err(|_| anyhow!("failed setting staged database permissions"))?;

        let mut ctx = Context::new(&SHA256);
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = src_file
                .read(&mut buf)
                .map_err(|_| anyhow!("failed reading snapshot database"))?;
            if n == 0 {
                break;
            }
            dst_file
                .write_all(&buf[..n])
                .map_err(|_| anyhow!("failed writing staged database"))?;
            ctx.update(&buf[..n]);
            total += n as u64;
        }
        dst_file
            .sync_all()
            .map_err(|_| anyhow!("failed syncing staged database"))?;
        Ok((hex::encode(ctx.finish().as_ref()), total))
    }

    fn write_private_file_0600(path: &Path, bytes: &[u8]) -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| anyhow!("failed creating private output file"))?;
        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(|_| anyhow!("failed setting private output file permissions"))?;
        file.write_all(bytes)
            .map_err(|_| anyhow!("failed writing private output file"))?;
        file.sync_all()
            .map_err(|_| anyhow!("failed syncing private output file"))?;
        Ok(())
    }

    fn validate_snapshot_input_dir(input: &Path) -> Result<()> {
        let _dir_fd = open_dir_nofollow(input)?;
        let mut saw_db = false;
        let mut saw_config = false;

        let entries =
            fs::read_dir(input).map_err(|_| anyhow!("failed reading snapshot input directory"))?;
        for entry in entries {
            let entry = entry.map_err(|_| anyhow!("failed reading snapshot input entry"))?;
            let name = entry.file_name();
            let name_str = name
                .to_str()
                .ok_or_else(|| anyhow!("unexpected non-UTF-8 entry in snapshot directory"))?;
            let entry_path = input.join(name_str);
            validate_regular_file_nofollow(&entry_path, "snapshot entry")?;

            match name_str {
                SNAPSHOT_DB_FILE if !saw_db => saw_db = true,
                SNAPSHOT_CONFIG_FILE if !saw_config => saw_config = true,
                _ => bail!("unexpected or duplicate file in snapshot directory"),
            }
        }

        if !saw_db || !saw_config {
            bail!("snapshot directory is missing required files");
        }
        Ok(())
    }

    fn read_and_validate_envelope(path: &Path) -> Result<SealedConfigEnvelope> {
        let (raw, _) = read_bounded_utf8_nofollow(path, MAX_ENVELOPE_BYTES, "sealed envelope")?;
        let env: SealedConfigEnvelope = serde_json::from_str(raw.as_str())
            .map_err(|_| anyhow!("failed parsing sealed configuration envelope"))?;

        if env.version != ENVELOPE_VERSION || env.domain != ENVELOPE_DOMAIN {
            bail!("unsupported sealed envelope version or domain");
        }
        if env.db_sha256.len() != 64
            || !env
                .db_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            bail!("invalid sealed envelope database digest");
        }
        if env.db_bytes == 0 {
            bail!("invalid sealed envelope database size");
        }
        if env.config_bytes > MAX_CONFIG_BYTES as u64 {
            bail!("sealed configuration exceeds maximum size");
        }
        if env.created_at.len() > MAX_CREATED_AT_BYTES
            || chrono::DateTime::parse_from_rfc3339(&env.created_at).is_err()
        {
            bail!("invalid sealed envelope timestamp");
        }
        Ok(env)
    }

    fn decrypt_envelope_config(
        vault: &SecretVault,
        env: &SealedConfigEnvelope,
    ) -> Result<Zeroizing<String>> {
        let nonce = base64::engine::general_purpose::STANDARD
            .decode(&env.nonce_b64)
            .map_err(|_| anyhow!("invalid sealed envelope nonce"))?;
        if nonce.len() != NONCE_BYTES {
            bail!("invalid sealed envelope nonce length");
        }

        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(&env.ciphertext_b64)
            .map_err(|_| anyhow!("invalid sealed envelope ciphertext"))?;
        if ciphertext.len() > MAX_CONFIG_BYTES + GCM_TAG_BYTES {
            bail!("sealed envelope ciphertext exceeds size bound");
        }

        let aad = build_aad(
            env.version,
            &env.domain,
            &env.db_sha256,
            env.db_bytes,
            env.config_bytes,
            &env.created_at,
        );

        let secret = vault
            .open_with_aad(&aad, &ciphertext, &nonce)
            .map_err(|_| anyhow!("failed decrypting sealed configuration"))?;
        let plaintext = Zeroizing::new(secret.expose_secret().to_string());
        if plaintext.len() as u64 != env.config_bytes {
            bail!("decrypted configuration length mismatch");
        }
        Ok(plaintext)
    }

    fn build_aad(
        version: u32,
        domain: &str,
        db_sha256: &str,
        db_bytes: u64,
        config_bytes: u64,
        created_at: &str,
    ) -> Vec<u8> {
        let mut aad = Vec::with_capacity(128 + domain.len() + db_sha256.len() + created_at.len());
        aad.extend_from_slice(domain.as_bytes());
        aad.push(0);
        aad.extend_from_slice(&version.to_be_bytes());
        aad.push(0);
        aad.extend_from_slice(db_sha256.as_bytes());
        aad.push(0);
        aad.extend_from_slice(&db_bytes.to_be_bytes());
        aad.push(0);
        aad.extend_from_slice(&config_bytes.to_be_bytes());
        aad.push(0);
        aad.extend_from_slice(created_at.as_bytes());
        aad
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn create(config: &Path, output: &Path, key_file: &Path) -> Result<()> {
    imp::create(config, output, key_file)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn restore(input: &Path, output: &Path, key_file: &Path) -> Result<()> {
    imp::restore(input, output, key_file)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use monarr_core::SecretVault;
    use monarr_db::rusqlite::{params, Connection};
    use monarr_db::Database;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "monarr-snapshot-unit-{}-{}",
                std::process::id(),
                seq
            ));
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_key_file(path: &Path, hex_key: &str) {
        fs::write(path, hex_key).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    }

    fn sorted_dir_entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn snapshot_create_and_restore_roundtrip_verifies_vault_and_raw_config() {
        let root = TestDir::new();
        let data_dir = root.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("monarr.db");
        let config_path = root.0.join("monarr.toml");
        let key_path = root.0.join("vault.key");
        let wrong_key_path = root.0.join("wrong.key");

        write_key_file(
            &key_path,
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );
        write_key_file(
            &wrong_key_path,
            "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100",
        );

        let raw_toml = format!(
            "# operator comment preserved\n[general]\ndata_dir = \"{}\"\ndb_path = \"{}\"\n",
            data_dir.display(),
            db_path.display()
        );
        fs::write(&config_path, &raw_toml).unwrap();
        fs::set_permissions(&config_path, Permissions::from_mode(0o600)).unwrap();

        let vault = SecretVault::load_from_key_file(&key_path).unwrap();
        let db = Database::open(&db_path).unwrap();
        drop(db);
        let (ct, nonce) = vault.seal("btn.api_key", "super-secret-value").unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params!["btn.api_key", ct, nonce.as_slice(), "BTN", "••••alue", "2026-01-01T00:00:00Z"],
        )
        .unwrap();
        drop(conn);

        let snap_dir = root.0.join("snap");
        assert!(create(&config_path, &snap_dir, &wrong_key_path).is_err());
        assert!(!snap_dir.exists());

        create(&config_path, &snap_dir, &key_path).unwrap();
        assert_eq!(
            fs::metadata(&snap_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(snap_dir.join("monarr.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(snap_dir.join("config.sealed.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // No overwrite ever
        assert!(create(&config_path, &snap_dir, &key_path).is_err());
        assert_eq!(sorted_dir_entry_names(&data_dir), vec!["monarr.db"]);
        assert_eq!(
            sorted_dir_entry_names(&snap_dir),
            vec!["config.sealed.json", "monarr.db"]
        );

        let restored_dir = root.0.join("restored");
        assert!(restore(&snap_dir, &restored_dir, &wrong_key_path).is_err());
        assert!(!restored_dir.exists());

        restore(&snap_dir, &restored_dir, &key_path).unwrap();
        assert_eq!(
            fs::read_to_string(restored_dir.join("monarr.toml.recovered")).unwrap(),
            raw_toml
        );
        assert_eq!(
            sorted_dir_entry_names(&restored_dir),
            vec!["monarr.db", "monarr.toml.recovered"]
        );
        assert!(restored_dir.join("monarr.db").exists());
        assert!(!restored_dir.join("config.sealed.json").exists());
    }

    #[test]
    fn snapshot_and_restore_reject_tampering_wal_and_symlinks() {
        let root = TestDir::new();
        let data_dir = root.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("monarr.db");
        let config_path = root.0.join("monarr.toml");
        let key_path = root.0.join("vault.key");

        write_key_file(
            &key_path,
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );
        let raw_toml = format!(
            "[general]\ndata_dir = \"{}\"\ndb_path = \"{}\"\n",
            data_dir.display(),
            db_path.display()
        );
        fs::write(&config_path, &raw_toml).unwrap();
        let db = Database::open(&db_path).unwrap();
        drop(db);

        let link_cfg = root.0.join("link.toml");
        symlink(&config_path, &link_cfg).unwrap();
        assert!(create(&link_cfg, &root.0.join("snap-link"), &key_path).is_err());

        let snap_dir = root.0.join("snap");
        create(&config_path, &snap_dir, &key_path).unwrap();

        // Active WAL or unexpected file in snapshot dir must fail restore
        let wal_file = snap_dir.join("monarr.db-wal");
        fs::write(&wal_file, b"wal").unwrap();
        let out_wal = root.0.join("out-wal");
        assert!(restore(&snap_dir, &out_wal, &key_path).is_err());
        assert!(!out_wal.exists());
        fs::remove_file(&wal_file).unwrap();

        // Tampered DB must fail before emitting recovered config
        let mut db_bytes = fs::read(snap_dir.join("monarr.db")).unwrap();
        db_bytes[0] ^= 0xff;
        fs::write(snap_dir.join("monarr.db"), db_bytes).unwrap();
        let out_tampered = root.0.join("out-tampered");
        assert!(restore(&snap_dir, &out_tampered, &key_path).is_err());
        assert!(!out_tampered.exists());
    }

    #[test]
    fn snapshot_create_refuses_source_sidecars_and_symlinks() {
        let root = TestDir::new();
        let data_dir = root.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("monarr.db");
        let config_path = root.0.join("monarr.toml");
        let key_path = root.0.join("vault.key");

        write_key_file(
            &key_path,
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );
        let raw_toml = format!(
            "[general]\ndata_dir = \"{}\"\ndb_path = \"{}\"\n",
            data_dir.display(),
            db_path.display()
        );
        fs::write(&config_path, &raw_toml).unwrap();
        let db = Database::open(&db_path).unwrap();
        drop(db);

        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar_os = db_path.as_os_str().to_os_string();
            sidecar_os.push(suffix);
            let sidecar = PathBuf::from(sidecar_os);

            fs::write(&sidecar, b"active-sidecar").unwrap();
            let snap_reg = root.0.join(format!("snap-reg{suffix}"));
            assert!(create(&config_path, &snap_reg, &key_path).is_err());
            assert!(!snap_reg.exists());
            fs::remove_file(&sidecar).unwrap();

            symlink(root.0.join("dangling-target"), &sidecar).unwrap();
            let snap_link = root.0.join(format!("snap-link{suffix}"));
            assert!(create(&config_path, &snap_link, &key_path).is_err());
            assert!(!snap_link.exists());
            fs::remove_file(&sidecar).unwrap();
        }

        let snap_ok = root.0.join("snap-ok");
        create(&config_path, &snap_ok, &key_path).unwrap();
        assert_eq!(sorted_dir_entry_names(&data_dir), vec!["monarr.db"]);
        assert_eq!(
            sorted_dir_entry_names(&snap_ok),
            vec!["config.sealed.json", "monarr.db"]
        );
    }

    #[test]
    fn snapshot_create_and_restore_handle_literal_punctuation_paths_without_sidecars() {
        let root = TestDir::new();
        let punct_dir = root.0.join("dir?with#pct%20 name");
        let data_dir = punct_dir.join("data?1#2%3");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("monarr?1#2%3.db");
        let config_path = punct_dir.join("monarr?cfg#1%20.toml");
        let key_path = punct_dir.join("vault?key#1%20.key");

        write_key_file(
            &key_path,
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );
        let raw_toml = format!(
            "[general]\ndata_dir = \"{}\"\ndb_path = \"{}\"\n",
            data_dir.display(),
            db_path.display()
        );
        fs::write(&config_path, &raw_toml).unwrap();
        let db = Database::open(&db_path).unwrap();
        drop(db);

        let snap_dir = punct_dir.join("snap?out#1%20");
        create(&config_path, &snap_dir, &key_path).unwrap();
        assert_eq!(sorted_dir_entry_names(&data_dir), vec!["monarr?1#2%3.db"]);
        assert_eq!(
            sorted_dir_entry_names(&snap_dir),
            vec!["config.sealed.json", "monarr.db"]
        );

        let restored_dir = punct_dir.join("restored?out#1%20");
        restore(&snap_dir, &restored_dir, &key_path).unwrap();
        assert_eq!(
            sorted_dir_entry_names(&restored_dir),
            vec!["monarr.db", "monarr.toml.recovered"]
        );

        let src_bytes = fs::read(&db_path).unwrap();
        assert_eq!(src_bytes, fs::read(snap_dir.join("monarr.db")).unwrap());
        assert_eq!(src_bytes, fs::read(restored_dir.join("monarr.db")).unwrap());
    }

    #[test]
    fn snapshot_create_rejects_unrecognized_or_empty_schema() {
        let root = TestDir::new();
        let data_dir = root.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("monarr.db");
        let config_path = root.0.join("monarr.toml");
        let key_path = root.0.join("vault.key");

        write_key_file(
            &key_path,
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );
        let raw_toml = format!(
            "[general]\ndata_dir = \"{}\"\ndb_path = \"{}\"\n",
            data_dir.display(),
            db_path.display()
        );
        fs::write(&config_path, &raw_toml).unwrap();

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(conn);

        let snap_dir = root.0.join("snap-bad-schema");
        assert!(create(&config_path, &snap_dir, &key_path).is_err());
        assert!(!snap_dir.exists());
    }

    struct SnapshotFixture {
        data_dir: PathBuf,
        db_path: PathBuf,
        config_path: PathBuf,
        key_path: PathBuf,
        raw_toml: String,
        db_bytes: Vec<u8>,
        config_bytes: Vec<u8>,
        key_bytes: Vec<u8>,
    }

    fn setup_snapshot_fixture(root: &Path) -> SnapshotFixture {
        let data_dir = root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("monarr.db");
        let config_path = root.join("monarr.toml");
        let key_path = root.join("vault.key");

        write_key_file(
            &key_path,
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );

        let raw_toml = format!(
            "# operator comment preserved\n[general]\ndata_dir = \"{}\"\ndb_path = \"{}\"\n",
            data_dir.display(),
            db_path.display()
        );
        fs::write(&config_path, &raw_toml).unwrap();
        fs::set_permissions(&config_path, Permissions::from_mode(0o600)).unwrap();

        let vault = SecretVault::load_from_key_file(&key_path).unwrap();
        let db = Database::open(&db_path).unwrap();
        drop(db);
        let (ct, nonce) = vault.seal("btn.api_key", "super-secret-value").unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params!["btn.api_key", ct, nonce.as_slice(), "BTN", "••••alue", "2026-01-01T00:00:00Z"],
        )
        .unwrap();
        drop(conn);

        let db_bytes = fs::read(&db_path).unwrap();
        let config_bytes = fs::read(&config_path).unwrap();
        let key_bytes = fs::read(&key_path).unwrap();

        SnapshotFixture {
            data_dir,
            db_path,
            config_path,
            key_path,
            raw_toml,
            db_bytes,
            config_bytes,
            key_bytes,
        }
    }

    fn assert_staged_scratch_ready(scratch_dir: &Path, expected_parent: &Path) {
        assert_eq!(scratch_dir.parent().unwrap(), expected_parent);
        let name = scratch_dir.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".monarr-snapshot-tmp-"));
        assert_eq!(
            sorted_dir_entry_names(scratch_dir),
            vec!["config.sealed.json", "monarr.db"]
        );
        assert_eq!(
            fs::metadata(scratch_dir.join("monarr.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(scratch_dir.join("config.sealed.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    fn assert_fixture_sources_unchanged(fixture: &SnapshotFixture) {
        assert_eq!(sorted_dir_entry_names(&fixture.data_dir), vec!["monarr.db"]);
        assert_eq!(fs::read(&fixture.db_path).unwrap(), fixture.db_bytes);
        assert_eq!(
            fs::read(&fixture.config_path).unwrap(),
            fixture.config_bytes
        );
        assert_eq!(fs::read(&fixture.key_path).unwrap(), fixture.key_bytes);
    }

    fn assert_followup_create_and_restore(
        fixture: &SnapshotFixture,
        snap_dir: &Path,
        restored_dir: &Path,
    ) {
        create(&fixture.config_path, snap_dir, &fixture.key_path).unwrap();
        assert_eq!(
            sorted_dir_entry_names(snap_dir),
            vec!["config.sealed.json", "monarr.db"]
        );

        restore(snap_dir, restored_dir, &fixture.key_path).unwrap();
        assert_eq!(
            sorted_dir_entry_names(restored_dir),
            vec!["monarr.db", "monarr.toml.recovered"]
        );
        assert_eq!(
            fs::read(restored_dir.join("monarr.db")).unwrap(),
            fixture.db_bytes
        );
        assert_eq!(
            fs::read_to_string(restored_dir.join("monarr.toml.recovered")).unwrap(),
            fixture.raw_toml
        );
    }

    #[test]
    fn snapshot_interrupted_publication_cleans_scratch_and_preserves_sources() {
        let root = TestDir::new();
        let fixture = setup_snapshot_fixture(&root.0);
        let snap_parent = root.0.join("out");
        fs::create_dir_all(&snap_parent).unwrap();
        let snap_dir = snap_parent.join("snap");

        let err = imp::create_with_before_publish(
            &fixture.config_path,
            &snap_dir,
            &fixture.key_path,
            |scratch_dir| {
                assert_staged_scratch_ready(scratch_dir, &snap_parent);
                Err(anyhow::anyhow!("simulated interrupted publication"))
            },
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("simulated interrupted publication"));

        assert!(!snap_dir.exists());
        assert!(sorted_dir_entry_names(&snap_parent).is_empty());
        assert_fixture_sources_unchanged(&fixture);

        assert_followup_create_and_restore(&fixture, &snap_dir, &root.0.join("restored"));
    }

    #[test]
    fn snapshot_interrupted_publication_noreplace_rejects_raced_output() {
        let root = TestDir::new();
        let fixture = setup_snapshot_fixture(&root.0);
        let snap_parent = root.0.join("out");
        fs::create_dir_all(&snap_parent).unwrap();
        let raced_dir = snap_parent.join("snap-raced");

        let err = imp::create_with_before_publish(
            &fixture.config_path,
            &raced_dir,
            &fixture.key_path,
            |scratch_dir| {
                assert_staged_scratch_ready(scratch_dir, &snap_parent);
                fs::create_dir(&raced_dir)?;
                fs::write(raced_dir.join("sentinel.txt"), b"raced-output")?;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("without overwrite"));

        assert_eq!(sorted_dir_entry_names(&snap_parent), vec!["snap-raced"]);
        assert_eq!(sorted_dir_entry_names(&raced_dir), vec!["sentinel.txt"]);
        assert_eq!(
            fs::read(raced_dir.join("sentinel.txt")).unwrap(),
            b"raced-output"
        );
        assert_fixture_sources_unchanged(&fixture);

        assert_followup_create_and_restore(
            &fixture,
            &snap_parent.join("snap-followup"),
            &root.0.join("restored"),
        );
    }
}
