//! Persistent `2-slot × 64-shard` SQLite replay guard (`locking_mode=EXCLUSIVE`, `WAL`,
//! `synchronous=FULL`, zero `-shm` sidecar) surviving process restarts.

use crate::{ensure_dir_0700_nofollow, SwarmCryptoError};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// Number of rotating epoch slots (`0` and `1`).
pub const REPLAY_SLOT_COUNT: u8 = 2;
/// Number of hash-partitioned shards per slot (`0..=63`).
pub const REPLAY_SHARD_COUNT: u8 = 64;

/// Persistent SQLite-backed replay guard preventing reuse of leases, invites, vouchers, or nonces
/// across restarts while avoiding `-shm` creation via `locking_mode = EXCLUSIVE`.
pub struct SqliteReplayGuard {
    conn: Mutex<Connection>,
}

impl SqliteReplayGuard {
    /// Open or initialize the replay guard database with `0o700` parent directory and `0o600` file.
    pub fn open(path: &Path) -> Result<Self, SwarmCryptoError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_dir_0700_nofollow(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(SwarmCryptoError::StorageError(format!(
                    "refusing symlinked replay db '{}'",
                    path.display()
                )));
            }
        }
        let conn = Connection::open(path).map_err(|e| {
            SwarmCryptoError::StorageError(format!("open replay db '{}': {e}", path.display()))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| SwarmCryptoError::StorageError(format!("busy_timeout: {e}")))?;
        // MUST precede `journal_mode = WAL` so SQLite never creates a `-shm` sidecar file.
        let lock_mode: String = conn
            .query_row("PRAGMA locking_mode = EXCLUSIVE;", [], |row| row.get(0))
            .map_err(|e| SwarmCryptoError::StorageError(format!("locking_mode: {e}")))?;
        if !lock_mode.eq_ignore_ascii_case("exclusive") {
            return Err(SwarmCryptoError::StorageError(format!(
                "failed to enable EXCLUSIVE locking mode (got '{lock_mode}')"
            )));
        }
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| SwarmCryptoError::StorageError(format!("journal_mode=WAL: {e}")))?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|e| SwarmCryptoError::StorageError(format!("synchronous=FULL: {e}")))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS replay_guard_slots (
                slot INTEGER NOT NULL CHECK(slot IN (0, 1)),
                shard INTEGER NOT NULL CHECK(shard BETWEEN 0 AND 63),
                epoch_id INTEGER NOT NULL,
                nonce_hash BLOB NOT NULL CHECK(length(nonce_hash) = 32),
                expires_at_unix INTEGER NOT NULL,
                PRIMARY KEY (slot, shard, nonce_hash)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS replay_guard_meta (
                id INTEGER PRIMARY KEY CHECK(id = 1),
                active_slot INTEGER NOT NULL CHECK(active_slot IN (0, 1)),
                active_epoch INTEGER NOT NULL
            );
            "#,
        )
        .map_err(|e| SwarmCryptoError::StorageError(format!("init replay schema: {e}")))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Compute `(slot, shard, nonce_hash)` deterministically for `(domain_tag, key_bytes, epoch_id)`.
    pub fn classify(domain_tag: &str, key_bytes: &[u8], epoch_id: u64) -> (u8, u8, [u8; 32]) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"monarr.swarm.replay.v1");
        hasher.update(domain_tag.as_bytes());
        hasher.update(b"\0");
        hasher.update(key_bytes);
        let hash = *hasher.finalize().as_bytes();
        let slot = (epoch_id % REPLAY_SLOT_COUNT as u64) as u8;
        let shard = hash[0] & (REPLAY_SHARD_COUNT - 1);
        (slot, shard, hash)
    }

    /// Atomically verify `key_bytes` has not been seen in the active 2-slot window and insert it.
    pub fn check_and_insert(
        &self,
        domain_tag: &str,
        key_bytes: &[u8],
        epoch_id: u64,
        now_unix: i64,
        ttl_secs: i64,
    ) -> Result<(), SwarmCryptoError> {
        let (slot, shard, hash) = Self::classify(domain_tag, key_bytes, epoch_id);
        let expires_at = now_unix.saturating_add(ttl_secs.max(1));
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| SwarmCryptoError::StorageError("replay guard lock poisoned".into()))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| SwarmCryptoError::StorageError(format!("begin tx: {e}")))?;

        let meta: Option<(u8, i64)> = tx
            .query_row(
                "SELECT active_slot, active_epoch FROM replay_guard_meta WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| SwarmCryptoError::StorageError(format!("read replay meta: {e}")))?;

        match meta {
            None => {
                tx.execute(
                    "INSERT INTO replay_guard_meta (id, active_slot, active_epoch) VALUES (1, ?1, ?2)",
                    params![slot, epoch_id as i64],
                )
                .map_err(|e| SwarmCryptoError::StorageError(format!("init meta: {e}")))?;
            }
            Some((_, active_epoch_i64)) => {
                let active_epoch = active_epoch_i64.max(0) as u64;
                let min_window = active_epoch.saturating_sub(1);
                if epoch_id < min_window {
                    let _ = tx.rollback();
                    return Err(SwarmCryptoError::ReplayDetected {
                        slot,
                        shard,
                        key_hex: hex::encode(&hash[..8]),
                    });
                }
                if epoch_id > active_epoch {
                    let new_min_window = epoch_id.saturating_sub(1);
                    tx.execute(
                        "DELETE FROM replay_guard_slots WHERE epoch_id < ?1",
                        params![new_min_window as i64],
                    )
                    .map_err(|e| {
                        SwarmCryptoError::StorageError(format!("purge stale epochs: {e}"))
                    })?;
                    tx.execute(
                        "UPDATE replay_guard_meta SET active_slot = ?1, active_epoch = ?2 WHERE id = 1",
                        params![slot, epoch_id as i64],
                    )
                    .map_err(|e| SwarmCryptoError::StorageError(format!("update meta: {e}")))?;
                }
            }
        }

        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO replay_guard_slots (slot, shard, epoch_id, nonce_hash, expires_at_unix) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![slot, shard, epoch_id as i64, &hash[..], expires_at],
            )
            .map_err(|e| SwarmCryptoError::StorageError(format!("insert replay guard: {e}")))?;

        if inserted == 0 {
            let _ = tx.rollback();
            return Err(SwarmCryptoError::ReplayDetected {
                slot,
                shard,
                key_hex: hex::encode(&hash[..8]),
            });
        }

        tx.commit()
            .map_err(|e| SwarmCryptoError::StorageError(format!("commit replay guard: {e}")))?;
        Ok(())
    }

    /// Return total persisted entries across both slots (useful for tests/diagnostics).
    pub fn count_entries(&self) -> Result<usize, SwarmCryptoError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| SwarmCryptoError::StorageError("replay guard lock poisoned".into()))?;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM replay_guard_slots", [], |row| {
                row.get(0)
            })
            .map_err(|e| SwarmCryptoError::StorageError(format!("count replay entries: {e}")))?;
        Ok(count.max(0) as usize)
    }

    /// Truncate WAL checkpoint cleanly before shutdown.
    pub fn flush_and_close(self) -> Result<(), SwarmCryptoError> {
        let conn = self
            .conn
            .into_inner()
            .map_err(|_| SwarmCryptoError::StorageError("replay guard lock poisoned".into()))?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let _ = conn.close();
        Ok(())
    }
}
