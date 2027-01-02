//! Dedicated single-writer SQLite actors for `swarm.db` and `swarm_catalog.db`.
//!
//! Matches `monarr-db` pragma discipline:
//! - `PRAGMA busy_timeout = 5000`
//! - `PRAGMA locking_mode = EXCLUSIVE` set **strictly before** `PRAGMA journal_mode = WAL`
//!   (prevents `*-shm` shared-memory file creation)
//! - `PRAGMA synchronous = FULL`
//! - `PRAGMA foreign_keys = ON`
//! - `PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);` on clean close and drop
//! - Symlink refusal + `0o700` parent directories + `0o600` DB/backup files on Unix
//! - Automatic `rusqlite::backup` pre-migration snapshot (`<db>.pre-v<target>.bak`)
//!   before the `EXCLUSIVE` migration transaction when upgrading an existing schema.

use chrono::Utc;
use monarr_core::{MonarrError, Result};
use rusqlite::backup::Backup;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

/// Current `PRAGMA user_version` for `swarm.db`.
pub const SWARM_DB_SCHEMA_VERSION: i64 = 8;
/// Current `PRAGMA user_version` for `swarm_catalog.db`.
pub const SWARM_CATALOG_SCHEMA_VERSION: i64 = 1;

/// SQLite `PRAGMA application_id` for `swarm.db` (`"SWMD"`).
pub const SWARM_DB_APPLICATION_ID: i32 = 0x5357_4D44;
/// SQLite `PRAGMA application_id` for `swarm_catalog.db` (`"SWMC"`).
pub const SWARM_CATALOG_APPLICATION_ID: i32 = 0x5357_4D43;

/// Default bounded LRU capacity for `catalog_torrent_cache` (`128 MiB`).
pub const DEFAULT_TORRENT_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;

const ACTOR_QUEUE_CAPACITY: usize = 256;
const ACTOR_STACK_BYTES: usize = 1024 * 1024;

const SWARM_DB_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS swarm_schema_migrations (
  version INTEGER PRIMARY KEY,
  applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_identity (
  singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
  swarm_id TEXT NOT NULL,
  member_id TEXT NOT NULL,
  node_pubkey_b64 TEXT NOT NULL,
  role TEXT NOT NULL,
  sponsor_cert_id TEXT NOT NULL,
  tree_depth INTEGER NOT NULL CHECK(tree_depth BETWEEN 0 AND 4),
  cluster_supernode_id TEXT NOT NULL,
  min_protocol_version TEXT NOT NULL,
  upgrade_sunset_at TEXT,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_governance_epochs (
  epoch_num INTEGER PRIMARY KEY,
  checkpoint_sha256 TEXT NOT NULL UNIQUE,
  root_pubkey_b64 TEXT NOT NULL,
  min_protocol_version TEXT NOT NULL,
  upgrade_sunset_at TEXT,
  supernode_roster_json TEXT NOT NULL,
  signed_blob BLOB NOT NULL,
  verified_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_operational_epochs (
  epoch_day INTEGER PRIMARY KEY,
  epoch_beacon_hex TEXT NOT NULL,
  psk_vault_ref TEXT NOT NULL,
  active_witness_ids_json TEXT NOT NULL,
  quorum_sigs_json TEXT NOT NULL,
  starts_at TEXT NOT NULL,
  expires_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_standing_leases (
  lease_id TEXT PRIMARY KEY,
  member_id TEXT NOT NULL,
  standing TEXT NOT NULL,
  capabilities_json TEXT NOT NULL,
  witness_sigs_json TEXT NOT NULL,
  raw_token TEXT NOT NULL,
  issued_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_leases_member_exp
  ON swarm_standing_leases(member_id, expires_at DESC);

CREATE TABLE IF NOT EXISTS swarm_revocation_deltas (
  seq INTEGER PRIMARY KEY,
  target_kind TEXT NOT NULL,
  target_id TEXT NOT NULL,
  action TEXT NOT NULL,
  reason_code TEXT NOT NULL,
  evidence_hash TEXT NOT NULL,
  quorum_sigs_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_revdeltas_target
  ON swarm_revocation_deltas(target_kind, target_id);

CREATE TABLE IF NOT EXISTS swarm_tree_edges (
  member_id TEXT PRIMARY KEY,
  parent_id TEXT NOT NULL,
  cluster_supernode_id TEXT NOT NULL,
  tree_depth INTEGER NOT NULL CHECK(tree_depth BETWEEN 0 AND 4),
  cert_id TEXT NOT NULL,
  standing TEXT NOT NULL,
  adopted_at TEXT,
  bv_exclusion_until TEXT,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tree_parent ON swarm_tree_edges(parent_id);
CREATE INDEX IF NOT EXISTS idx_tree_cluster ON swarm_tree_edges(cluster_supernode_id);

CREATE TABLE IF NOT EXISTS swarm_obligations (
  info_hash_v1 TEXT PRIMARY KEY,
  info_hash_v2 TEXT,
  release_title TEXT NOT NULL,
  total_bytes INTEGER NOT NULL,
  snatch_activated_at TEXT NOT NULL,
  required_seed_secs INTEGER NOT NULL,
  verified_seed_secs INTEGER NOT NULL DEFAULT 0,
  verified_uploaded_bytes INTEGER NOT NULL DEFAULT 0,
  window_deadline_at TEXT NOT NULL,
  frozen_secs INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL,
  last_pos_ok_at TEXT,
  last_pos_wake_ms INTEGER,
  last_pos_burst_ms INTEGER,
  warn_24h_attempt_id TEXT,
  warn_12h_attempt_id TEXT,
  warn_2h_attempt_id TEXT,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_obligations_status_due
  ON swarm_obligations(status, window_deadline_at);

CREATE TABLE IF NOT EXISTS swarm_swap_receipts (
  receipt_id TEXT PRIMARY KEY,
  info_hash_v1 TEXT NOT NULL,
  epoch_day INTEGER NOT NULL,
  uploader_id TEXT NOT NULL,
  downloader_id TEXT NOT NULL,
  cumulative_bytes INTEGER NOT NULL,
  piece_acc_hex TEXT NOT NULL,
  session_nonce TEXT NOT NULL,
  downloader_sig_b64 TEXT NOT NULL,
  subnet_bucket TEXT NOT NULL,
  credited_bytes INTEGER NOT NULL DEFAULT 0,
  recorded_at TEXT NOT NULL,
  UNIQUE(info_hash_v1, uploader_id, downloader_id, session_nonce)
);
CREATE INDEX IF NOT EXISTS idx_swap_dl_cap
  ON swarm_swap_receipts(info_hash_v1, downloader_id);

CREATE TABLE IF NOT EXISTS swarm_pos_journal (
  challenge_id TEXT PRIMARY KEY,
  info_hash_v1 TEXT NOT NULL,
  seeder_id TEXT NOT NULL,
  witness_id TEXT NOT NULL,
  epoch_day INTEGER NOT NULL,
  phase1_wake_ms INTEGER,
  phase2_burst_ms INTEGER,
  rtt_p20_ms INTEGER NOT NULL,
  deadline_ms INTEGER NOT NULL,
  block_indices_json TEXT NOT NULL,
  outcome TEXT NOT NULL,
  witness_sig_b64 TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pos_seeder_day
  ON swarm_pos_journal(seeder_id, epoch_day);

CREATE TABLE IF NOT EXISTS swarm_choke_reports (
  report_id TEXT PRIMARY KEY,
  seeder_id TEXT NOT NULL,
  reporter_id TEXT NOT NULL,
  reporter_sponsor_id TEXT NOT NULL,
  reporter_subnet TEXT NOT NULL,
  info_hash_v1 TEXT NOT NULL,
  epoch_day INTEGER NOT NULL,
  elapsed_secs INTEGER NOT NULL,
  transcript_hash TEXT NOT NULL,
  reporter_sig_b64 TEXT NOT NULL,
  probe_status TEXT NOT NULL DEFAULT 'pending',
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_choke_seeder
  ON swarm_choke_reports(seeder_id, info_hash_v1, epoch_day);

CREATE TABLE IF NOT EXISTS swarm_ledger_tx (
  tx_id TEXT PRIMARY KEY,
  idem_key TEXT NOT NULL UNIQUE,
  epoch_day INTEGER NOT NULL,
  kind TEXT NOT NULL,
  ref_id TEXT,
  quorum_sigs_json TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_ledger_legs (
  tx_id TEXT NOT NULL REFERENCES swarm_ledger_tx(tx_id) ON DELETE RESTRICT,
  leg_idx INTEGER NOT NULL,
  account_id TEXT NOT NULL,
  delta_mbp INTEGER NOT NULL CHECK(delta_mbp != 0),
  PRIMARY KEY(tx_id, leg_idx)
);
CREATE INDEX IF NOT EXISTS idx_ledger_legs_acct
  ON swarm_ledger_legs(account_id, tx_id);

CREATE TABLE IF NOT EXISTS swarm_root_state (
  singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
  root_generation INTEGER NOT NULL,
  active_root_pk_b64 TEXT NOT NULL,
  recovery_root_pk_hash TEXT NOT NULL,
  last_checkpoint_utc TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('normal', 'dormant_countdown', 'succession_contest', 'rotated')),
  pending_succession_json TEXT,
  revoked_root_pks_json TEXT NOT NULL DEFAULT '[]',
  min_protocol_version TEXT NOT NULL,
  upgrade_sunset_at TEXT,
  urgent_cve_hard_cut INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_member_state (
  member_id TEXT PRIMARY KEY,
  unpaid_clawback_debt_mbp INTEGER NOT NULL DEFAULT 0 CHECK(unpaid_clawback_debt_mbp >= 0),
  activation_proof_claimed INTEGER NOT NULL DEFAULT 0 CHECK(activation_proof_claimed IN (0, 1)),
  free_year_last_claimed_at TEXT,
  self_retract_count_90d INTEGER NOT NULL DEFAULT 0 CHECK(self_retract_count_90d >= 0),
  auto_ingest_paused_reason TEXT,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_requests (
  request_id TEXT PRIMARY KEY,
  requester_id TEXT NOT NULL,
  media_kind TEXT NOT NULL,
  imdb_id TEXT,
  tmdb_id INTEGER,
  tvdb_id INTEGER,
  season INTEGER,
  episode INTEGER,
  title TEXT NOT NULL,
  quality_contract_json TEXT NOT NULL,
  escrow_mbp INTEGER NOT NULL,
  burn_mbp INTEGER NOT NULL,
  status TEXT NOT NULL,
  filled_info_hash TEXT,
  filler_id TEXT,
  filled_at TEXT,
  pos_hold_until TEXT,
  dispute_id TEXT,
  expires_at TEXT NOT NULL,
  signed_manifest_json TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_req_match
  ON swarm_requests(status, tmdb_id, tvdb_id, season, episode);
CREATE INDEX IF NOT EXISTS idx_req_exp ON swarm_requests(status, expires_at);

CREATE TABLE IF NOT EXISTS swarm_flags (
  flag_id TEXT PRIMARY KEY,
  info_hash_v1 TEXT NOT NULL,
  reporter_id TEXT NOT NULL,
  reporter_sponsor_id TEXT NOT NULL,
  reporter_subnet TEXT NOT NULL,
  reason_code TEXT NOT NULL,
  severity_class TEXT NOT NULL,
  mismatch_proof_json TEXT,
  bond_mbp INTEGER NOT NULL,
  status TEXT NOT NULL,
  arbitrators_json TEXT,
  ruling TEXT,
  ruled_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_flags_hash ON swarm_flags(info_hash_v1, status);

CREATE TABLE IF NOT EXISTS swarm_ingest_queue (
  id TEXT PRIMARY KEY,
  media_file_id TEXT NOT NULL UNIQUE,
  catalog_item_id TEXT NOT NULL,
  source_backend TEXT NOT NULL,
  source_tracker_domain TEXT,
  source_tags_json TEXT NOT NULL,
  library_path TEXT NOT NULL,
  pieces_root_hex TEXT,
  decision TEXT NOT NULL,
  decision_reason TEXT NOT NULL,
  published_info_hash TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS swarm_replay_guards (
  scope TEXT NOT NULL,
  nonce_id TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  PRIMARY KEY(scope, nonce_id)
);
"#;

const SWARM_CATALOG_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS catalog_sync_state (
  singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
  merkle_head_hex TEXT NOT NULL,
  log_seq INTEGER NOT NULL,
  last_synced_at TEXT NOT NULL,
  last_peer_id TEXT
);

CREATE TABLE IF NOT EXISTS catalog_releases (
  info_hash_v1 TEXT PRIMARY KEY,
  info_hash_v2 TEXT NOT NULL UNIQUE,
  raw_info_sha256 TEXT NOT NULL UNIQUE,
  log_seq INTEGER NOT NULL UNIQUE,
  title TEXT NOT NULL,
  clean_title TEXT NOT NULL,
  category INTEGER NOT NULL,
  media_kind TEXT NOT NULL,
  imdb_id TEXT,
  tmdb_id INTEGER,
  tvdb_id INTEGER,
  season INTEGER,
  episode INTEGER,
  year INTEGER,
  resolution TEXT,
  video_codec TEXT,
  hdr_format TEXT,
  audio_codec TEXT,
  audio_channels TEXT,
  edition TEXT,
  release_group TEXT,
  tags_text TEXT NOT NULL DEFAULT '',
  total_bytes INTEGER NOT NULL,
  piece_length INTEGER NOT NULL,
  file_count INTEGER NOT NULL,
  uploader_id TEXT NOT NULL,
  published_at TEXT NOT NULL,
  seeders_est INTEGER NOT NULL DEFAULT 1,
  leechers_est INTEGER NOT NULL DEFAULT 0,
  effective_seeders_subnets INTEGER NOT NULL DEFAULT 1,
  is_freeleech INTEGER NOT NULL DEFAULT 0,
  bounty_multiplier REAL NOT NULL DEFAULT 1.0,
  fulfills_request_id TEXT,
  quarantined_state TEXT NOT NULL DEFAULT 'active',
  tombstoned_by_hash TEXT,
  tombstone_reason TEXT,
  manifest_json TEXT NOT NULL,
  publisher_sig_b64 TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cat_imdb ON catalog_releases(imdb_id);
CREATE INDEX IF NOT EXISTS idx_cat_tmdb ON catalog_releases(tmdb_id);
CREATE INDEX IF NOT EXISTS idx_cat_tvdb_se
  ON catalog_releases(tvdb_id, season, episode);
CREATE INDEX IF NOT EXISTS idx_cat_rescue
  ON catalog_releases(quarantined_state, effective_seeders_subnets, bounty_multiplier DESC);

CREATE TABLE IF NOT EXISTS catalog_release_files (
  pieces_root_hex TEXT NOT NULL,
  info_hash_v1 TEXT NOT NULL REFERENCES catalog_releases(info_hash_v1) ON DELETE CASCADE,
  file_index INTEGER NOT NULL,
  rel_path TEXT NOT NULL,
  length_bytes INTEGER NOT NULL,
  PRIMARY KEY(info_hash_v1, file_index)
);
CREATE INDEX IF NOT EXISTS idx_cat_files_root
  ON catalog_release_files(pieces_root_hex, length_bytes);

CREATE VIRTUAL TABLE IF NOT EXISTS catalog_releases_fts USING fts5(
  title,
  clean_title,
  release_group,
  edition,
  tags_text,
  content='catalog_releases',
  content_rowid='rowid',
  tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS catalog_releases_ai AFTER INSERT ON catalog_releases BEGIN
  INSERT INTO catalog_releases_fts(rowid, title, clean_title, release_group, edition, tags_text)
  VALUES (new.rowid, new.title, new.clean_title, new.release_group, new.edition, new.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS catalog_releases_ad AFTER DELETE ON catalog_releases BEGIN
  INSERT INTO catalog_releases_fts(catalog_releases_fts, rowid, title, clean_title, release_group, edition, tags_text)
  VALUES ('delete', old.rowid, old.title, old.clean_title, old.release_group, old.edition, old.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS catalog_releases_au AFTER UPDATE ON catalog_releases BEGIN
  INSERT INTO catalog_releases_fts(catalog_releases_fts, rowid, title, clean_title, release_group, edition, tags_text)
  VALUES ('delete', old.rowid, old.title, old.clean_title, old.release_group, old.edition, old.tags_text);
  INSERT INTO catalog_releases_fts(rowid, title, clean_title, release_group, edition, tags_text)
  VALUES (new.rowid, new.title, new.clean_title, new.release_group, new.edition, new.tags_text);
END;

CREATE TABLE IF NOT EXISTS catalog_torrent_cache (
  raw_info_sha256 TEXT PRIMARY KEY,
  torrent_bytes BLOB NOT NULL,
  byte_len INTEGER NOT NULL,
  last_accessed_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cat_cache_lru
  ON catalog_torrent_cache(last_accessed_at ASC);
"#;

struct ManagedConn {
    conn: Connection,
    is_file_backed: bool,
}

impl Drop for ManagedConn {
    fn drop(&mut self) {
        if self.is_file_backed {
            let _ = self
                .conn
                .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

struct DbJob {
    op: Box<dyn FnOnce(&mut ManagedConn) + Send>,
}

struct SqliteActor {
    tx: Option<mpsc::Sender<DbJob>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SqliteActor {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
struct SqliteHandle {
    actor: Arc<SqliteActor>,
    path: Option<PathBuf>,
}

impl SqliteHandle {
    fn open_file<F>(
        thread_name: &'static str,
        path: &Path,
        expected_app_id: i32,
        target_version: i64,
        migrate_fn: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Connection, i64, i64) -> Result<()> + Send + 'static,
    {
        reject_symlink_path(path, "database path")?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            reject_symlink_path(Path::new(&sidecar), "SQLite sidecar")?;
        }
        if let Some(parent) = path.parent() {
            ensure_dir_0700(parent)?;
        }
        let path_buf = path.to_path_buf();
        let path_for_thread = path_buf.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let (tx, mut rx) = mpsc::channel::<DbJob>(ACTOR_QUEUE_CAPACITY);

        let join = std::thread::Builder::new()
            .name(thread_name.to_string())
            .stack_size(ACTOR_STACK_BYTES)
            .spawn(move || {
                let mut managed = match open_and_migrate_file(
                    &path_for_thread,
                    expected_app_id,
                    target_version,
                    migrate_fn,
                ) {
                    Ok(conn) => {
                        let _ = ready_tx.send(Ok(()));
                        ManagedConn {
                            conn,
                            is_file_backed: true,
                        }
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                while let Some(job) = rx.blocking_recv() {
                    (job.op)(&mut managed);
                }
            })
            .map_err(|e| MonarrError::Database(format!("failed spawning {thread_name}: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(err) => {
                let _ = join.join();
                return Err(MonarrError::Database(format!(
                    "{thread_name} failed before ready: {err}"
                )));
            }
        }

        Ok(Self {
            actor: Arc::new(SqliteActor {
                tx: Some(tx),
                join: Some(join),
            }),
            path: Some(path_buf),
        })
    }

    async fn call<T, F>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let sender = self
            .actor
            .tx
            .as_ref()
            .ok_or_else(|| MonarrError::Database("sqlite actor is closed".into()))?
            .clone();
        let (resp_tx, resp_rx) = oneshot::channel();
        sender
            .send(DbJob {
                op: Box::new(move |managed| {
                    let _ = resp_tx.send(op(&mut managed.conn));
                }),
            })
            .await
            .map_err(|_| MonarrError::Database("sqlite actor channel closed".into()))?;
        resp_rx
            .await
            .map_err(|_| MonarrError::Database("sqlite actor dropped reply".into()))?
    }

    async fn integrity_check(&self) -> Result<String> {
        self.call(|conn| {
            let result: String = conn
                .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("integrity_check failed: {e}")))?;
            Ok(result)
        })
        .await
    }

    async fn pragma_snapshot(&self) -> Result<DbPragmaSnapshot> {
        self.call(|conn| {
            let locking_mode: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("PRAGMA locking_mode failed: {e}")))?;
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("PRAGMA journal_mode failed: {e}")))?;
            let synchronous: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("PRAGMA synchronous failed: {e}")))?;
            let foreign_keys: i64 = conn
                .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("PRAGMA foreign_keys failed: {e}")))?;
            let user_version: i64 = conn
                .query_row("PRAGMA user_version;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(format!("PRAGMA user_version failed: {e}")))?;
            Ok(DbPragmaSnapshot {
                locking_mode,
                journal_mode,
                synchronous,
                foreign_keys: foreign_keys != 0,
                user_version,
            })
        })
        .await
    }

    async fn checkpoint_truncate(&self) -> Result<(i64, i64, i64)> {
        self.call(|conn| {
            let row = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| MonarrError::Database(format!("wal_checkpoint failed: {e}")))?;
            Ok(row)
        })
        .await
    }

    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

/// Snapshot of runtime SQLite durability and locking pragmas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbPragmaSnapshot {
    pub locking_mode: String,
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: bool,
    pub user_version: i64,
}

fn reject_symlink_path(path: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "refusing symlink {label} '{}'",
                    path.display()
                )));
            }
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                return Err(MonarrError::Policy(format!("refusing hard-linked {label}")));
            }
            if !meta.is_file() {
                return Err(MonarrError::Database(format!(
                    "{label} '{}' is not a regular file",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(MonarrError::Database(format!(
            "failed inspecting {label} '{}': {e}",
            path.display()
        ))),
    }
}

pub(crate) fn ensure_dir_0700(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink directory '{}'",
                dir.display()
            )));
        }
    }
    fs::create_dir_all(dir)
        .map_err(|e| MonarrError::Database(format!("failed creating '{}': {e}", dir.display())))?;
    set_permissions_mode(dir, 0o700)?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn set_permissions_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| {
        MonarrError::Database(format!(
            "failed setting mode {mode:#o} on '{}': {e}",
            path.display()
        ))
    })
}

#[cfg(not(unix))]
pub(crate) fn set_permissions_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

fn configure_connection_pragmas(conn: &Connection) -> Result<()> {
    // CRITICAL ORDER: `locking_mode = EXCLUSIVE` MUST precede `journal_mode = WAL`
    // so SQLite operates without creating `*-shm` shared-memory files.
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA locking_mode = EXCLUSIVE;",
    )
    .map_err(|e| MonarrError::Database(format!("failed configuring exclusive lock: {e}")))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| {
        MonarrError::Database(format!("failed configuring WAL durability pragmas: {e}"))
    })?;
    Ok(())
}

fn create_premigrate_backup_with_rusqlite(
    src_conn: &Connection,
    db_path: &Path,
    target_version: i64,
) -> Result<PathBuf> {
    let file_name = db_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Database("database path missing UTF-8 file name".into()))?;
    let bak_name = format!("{file_name}.pre-v{target_version}.bak");
    let bak_path = db_path.with_file_name(&bak_name);
    reject_symlink_path(&bak_path, "pre-migration backup path")?;

    let tmp_path =
        db_path.with_file_name(format!("{bak_name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    // The rollback snapshot can contain the very mailbox routes that the
    // migration removes. Keep it private from its first byte, even on failure.
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&tmp_path).map_err(|e| {
        MonarrError::Database(format!("failed creating private backup staging DB: {e}"))
    })?;

    let backup_result = (|| -> Result<()> {
        let mut dst_conn = Connection::open(&tmp_path)
            .map_err(|e| MonarrError::Database(format!("failed opening backup staging DB: {e}")))?;
        dst_conn
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; PRAGMA synchronous = FULL;")
            .map_err(|e| MonarrError::Database(format!("backup pragma setup failed: {e}")))?;
        {
            let backup = Backup::new(src_conn, &mut dst_conn)
                .map_err(|e| MonarrError::Database(format!("rusqlite::backup init failed: {e}")))?;
            // Single-pass atomic copy under EXCLUSIVE connection lock; never spins forever on BUSY.
            let result = backup
                .step(-1)
                .map_err(|e| MonarrError::Database(format!("rusqlite::backup copy failed: {e}")))?;
            if !matches!(result, rusqlite::backup::StepResult::Done) {
                return Err(MonarrError::Database(
                    "pre-migration SQLite snapshot incomplete".into(),
                ));
            }
        }
        // Normalize copied WAL header back to single-file DELETE mode so inspecting the
        // rollback backup never creates `*-wal` or `*-shm` sidecar files.
        dst_conn
            .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;")
            .map_err(|e| MonarrError::Database(format!("backup journal finalize failed: {e}")))?;
        drop(dst_conn);
        set_permissions_mode(&tmp_path, 0o600)?;
        if let Ok(f) = fs::File::open(&tmp_path) {
            let _ = f.sync_all();
        }
        fs::rename(&tmp_path, &bak_path).map_err(|e| {
            MonarrError::Database(format!(
                "failed finalizing backup '{}': {e}",
                bak_path.display()
            ))
        })?;
        sync_parent_dir(&bak_path);
        Ok(())
    })();

    if backup_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    backup_result?;
    info!(
        backup = %bak_path.display(),
        target_version,
        "created automatic 0600 pre-migration SQLite snapshot"
    );
    Ok(bak_path)
}

fn open_and_migrate_file<F>(
    path: &Path,
    expected_app_id: i32,
    target_version: i64,
    migrate_fn: F,
) -> Result<Connection>
where
    F: FnOnce(&Connection, i64, i64) -> Result<()>,
{
    let mut conn = Connection::open(path)
        .map_err(|e| MonarrError::Database(format!("failed opening '{}': {e}", path.display())))?;
    set_permissions_mode(path, 0o600)?;
    configure_connection_pragmas(&conn)?;

    let existing_app_id: i32 = conn
        .query_row("PRAGMA application_id;", [], |r| r.get(0))
        .map_err(|e| MonarrError::Database(format!("failed reading application_id: {e}")))?;
    let current_version: i64 = conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .map_err(|e| MonarrError::Database(format!("failed reading user_version: {e}")))?;

    if existing_app_id != 0 && existing_app_id != expected_app_id {
        return Err(MonarrError::Database(format!(
            "refusing '{}' with unexpected SQLite application_id {existing_app_id:#x} (expected {expected_app_id:#x})",
            path.display()
        )));
    }
    if current_version > target_version {
        return Err(MonarrError::Database(format!(
            "database '{}' schema version {current_version} is newer than supported {target_version}",
            path.display()
        )));
    }

    if current_version < target_version {
        // Under `PRAGMA locking_mode = EXCLUSIVE`, no other connection can acquire a lock
        // on this DB. Checkpoint and take a consistent `rusqlite::backup` snapshot strictly
        // before opening the EXCLUSIVE migration transaction (avoids SQLite backup self-lock).
        if current_version > 0 {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            create_premigrate_backup_with_rusqlite(&conn, path, target_version)?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .map_err(|e| {
                MonarrError::Database(format!("failed starting EXCLUSIVE migration txn: {e}"))
            })?;
        migrate_fn(&tx, current_version, target_version)?;
        tx.execute_batch(&format!(
            "PRAGMA application_id = {expected_app_id};
             PRAGMA user_version = {target_version};"
        ))
        .map_err(|e| MonarrError::Database(format!("failed stamping schema version: {e}")))?;
        tx.commit()
            .map_err(|e| MonarrError::Database(format!("failed committing migration txn: {e}")))?;
    } else if existing_app_id == 0 {
        conn.execute_batch(&format!("PRAGMA application_id = {expected_app_id};"))
            .map_err(|e| MonarrError::Database(format!("failed stamping application_id: {e}")))?;
    }

    set_permissions_mode(path, 0o600)?;
    Ok(conn)
}

pub(crate) fn migrate_swarm_db(
    conn: &Connection,
    from_version: i64,
    target_version: i64,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    if from_version < 1 && target_version >= 1 {
        conn.execute_batch(SWARM_DB_V1_SQL)
            .map_err(|e| MonarrError::Database(format!("swarm.db v1 migration failed: {e}")))?;
        conn.execute(
            "INSERT OR IGNORE INTO swarm_schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![1i64, now],
        )
        .map_err(|e| {
            MonarrError::Database(format!("failed recording swarm.db v1 migration: {e}"))
        })?;
    }
    if from_version < 2 && target_version >= 2 {
        conn.execute_batch(
            "
            CREATE TABLE swarm_controls (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                cryo INTEGER NOT NULL DEFAULT 0 CHECK(cryo IN (0,1)),
                policy_json TEXT,
                member_cert_json TEXT,
                subnet_json TEXT
            );
            INSERT INTO swarm_controls(singleton) VALUES(1);
            CREATE TABLE swarm_invite_freezes (
                order_id TEXT PRIMARY KEY, signer TEXT NOT NULL, target TEXT NOT NULL,
                issued_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, renewed INTEGER NOT NULL
            );
            CREATE TABLE swarm_invites (
                slot_id TEXT PRIMARY KEY, member_id TEXT NOT NULL, expires_at INTEGER NOT NULL
            );
            CREATE TABLE swarm_staged_torrents (
                info_hash_v1 TEXT PRIMARY KEY NOT NULL CHECK(length(info_hash_v1)=40),
                info_hash_v2 TEXT UNIQUE NOT NULL CHECK(length(info_hash_v2)=64),
                total_bytes INTEGER NOT NULL CHECK(total_bytes>=0),
                added_at INTEGER NOT NULL
            );
            CREATE TABLE swarm_self_retracts (
                info_hash_v1 TEXT UNIQUE, member_id TEXT NOT NULL, retracted_at INTEGER NOT NULL,
                retract_count INTEGER NOT NULL DEFAULT 1 CHECK(retract_count > 0)
            );
            CREATE INDEX idx_self_retracts_member_time ON swarm_self_retracts(member_id, retracted_at);
            -- V1 retained an aggregate only. Use its last update as a conservative
            -- upper bound on the time of those retractions, without inventing hashes.
            INSERT INTO swarm_self_retracts(member_id, retracted_at, retract_count)
                SELECT member_id, coalesce(unixepoch(updated_at), unixepoch()), self_retract_count_90d
                FROM swarm_member_state WHERE self_retract_count_90d > 0;
            CREATE INDEX idx_flags_exempt_window ON swarm_flags(reporter_id, created_at)
                WHERE bond_mbp = 0;",
        )
        .map_err(|e| MonarrError::Database(format!("swarm.db v2 migration failed: {e}")))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(2, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    if from_version < 3 && target_version >= 3 {
        conn.execute_batch(
            "
            ALTER TABLE swarm_member_state ADD COLUMN pending_voucher_nullifier TEXT;
            ALTER TABLE swarm_member_state ADD COLUMN pending_voucher_prev_claimed_at TEXT;
            ALTER TABLE swarm_member_state ADD COLUMN hosted_seat_id TEXT;
            ALTER TABLE swarm_staged_torrents ADD COLUMN state TEXT NOT NULL DEFAULT 'paused';
            ALTER TABLE swarm_staged_torrents ADD COLUMN downloaded_bytes INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE swarm_staged_torrents ADD COLUMN uploaded_bytes INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE swarm_staged_torrents ADD COLUMN verified_pieces INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE swarm_staged_torrents ADD COLUMN total_pieces INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE swarm_staged_torrents ADD COLUMN peer_count INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE swarm_staged_torrents ADD COLUMN last_error TEXT;",
        )
        .map_err(|e| MonarrError::Database(format!("swarm.db v3 migration failed: {e}")))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(3, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    if from_version < 4 && target_version >= 4 {
        conn.execute_batch(
            "
            CREATE TABLE swarm_capmail_peers (
                member_id TEXT PRIMARY KEY,
                capmail_address TEXT NOT NULL,
                node_pubkey_b64 TEXT NOT NULL,
                p2p_addr TEXT,
                last_beacon_at TEXT,
                last_ping_sent_at TEXT,
                last_pong_rtt_ms INTEGER,
                last_seen_at TEXT NOT NULL
            );
            CREATE TABLE swarm_capmail_state (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                server_url TEXT,
                server_domain TEXT,
                server_pubkey_b64 TEXT,
                last_poll_at TEXT,
                last_beacon_at TEXT,
                last_error TEXT
            );
            INSERT OR IGNORE INTO swarm_capmail_state(singleton) VALUES(1);
            CREATE TABLE swarm_member_keys (
                member_id TEXT PRIMARY KEY,
                node_pubkey_b64 TEXT NOT NULL,
                cert_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );",
        )
        .map_err(|e| MonarrError::Database(format!("swarm.db v4 migration failed: {e}")))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(4, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    if from_version < 5 && target_version >= 5 {
        conn.execute_batch(
            "ALTER TABLE swarm_staged_torrents ADD COLUMN generation TEXT NOT NULL DEFAULT '';
             ALTER TABLE swarm_staged_torrents ADD COLUMN verified_map BLOB;
             UPDATE swarm_staged_torrents SET generation=lower(hex(randomblob(16)));
             CREATE TRIGGER swarm_initial_generation AFTER INSERT ON swarm_staged_torrents
             WHEN NEW.generation='' BEGIN
                UPDATE swarm_staged_torrents SET generation=lower(hex(randomblob(16)))
                WHERE info_hash_v1=NEW.info_hash_v1;
             END;
             CREATE TABLE swarm_file_repairs (
                id TEXT PRIMARY KEY, basis TEXT UNIQUE NOT NULL, info_hash_v1 TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('running','finished','failed','interrupted','superseded')),
                updated_at INTEGER NOT NULL
             );
             CREATE INDEX swarm_repairs_latest ON swarm_file_repairs(info_hash_v1,updated_at DESC);
             CREATE TRIGGER swarm_pause_frozen AFTER UPDATE OF cryo ON swarm_controls
             WHEN NEW.cryo=1 AND OLD.cryo=0 BEGIN
                UPDATE swarm_staged_torrents SET state='paused',generation=lower(hex(randomblob(16))),
                    last_error='Sharing frozen. Choose Resume after unfreezing.'
                WHERE state IN ('downloading','verifying');
             END;
             CREATE TRIGGER swarm_supersede_repair AFTER UPDATE OF generation ON swarm_staged_torrents
             WHEN NEW.generation<>OLD.generation BEGIN
                UPDATE swarm_file_repairs SET state='superseded',updated_at=unixepoch()
                WHERE id=OLD.generation AND state='running';
             END;
             CREATE TRIGGER swarm_cancel_repair AFTER DELETE ON swarm_staged_torrents BEGIN
                UPDATE swarm_file_repairs SET state='superseded',updated_at=unixepoch()
                WHERE id=OLD.generation AND state='running';
             END;"
        ).map_err(|e| MonarrError::Database(format!("swarm.db v5 migration failed: {e}")))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(5, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    if from_version < 6 && target_version >= 6 {
        conn.execute_batch("ALTER TABLE swarm_staged_torrents ADD COLUMN submission_marker TEXT;")
            .map_err(|e| MonarrError::Database(format!("swarm.db v6 migration failed: {e}")))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(6, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    if from_version < 7 && target_version >= 7 {
        // Only SQL NULL selects the legacy downloader. Even an unreadable
        // binding must stay read-only. Removing a staged job leaves the
        // broker's payload in place, so retain its reservation across restarts.
        conn.execute_batch(
            "ALTER TABLE swarm_staged_torrents ADD COLUMN broker_seed TEXT;
             -- Distinct torrents can contain the same file. A dedicated
             -- reader profile must never create a local download, even when
             -- the broker or the original approval directory is unavailable.
             CREATE TABLE swarm_broker_profile (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1)
             ) WITHOUT ROWID;
             CREATE TRIGGER swarm_broker_profile_insert BEFORE INSERT ON swarm_broker_profile
             WHEN EXISTS (SELECT 1 FROM swarm_staged_torrents WHERE broker_seed IS NULL)
             BEGIN
                SELECT RAISE(ABORT,'Existing legacy transfers require a separate broker profile');
             END;
             CREATE TRIGGER swarm_broker_profile_delete BEFORE DELETE ON swarm_broker_profile
             BEGIN
                SELECT RAISE(ABORT,'Cannot remove the read-only broker profile marker');
             END;
             CREATE TRIGGER swarm_broker_profile_legacy BEFORE INSERT ON swarm_staged_torrents
             WHEN NEW.broker_seed IS NULL AND EXISTS (SELECT 1 FROM swarm_broker_profile)
             BEGIN
                SELECT RAISE(ABORT,'Legacy transfers are disabled in a read-only broker profile');
             END;
             CREATE TABLE swarm_broker_seed_reservations (
                info_hash_v1 TEXT COLLATE NOCASE PRIMARY KEY NOT NULL,
                info_hash_v2 TEXT COLLATE NOCASE UNIQUE NOT NULL,
                broker_seed TEXT NOT NULL
             ) WITHOUT ROWID;
             -- REPLACE implicitly deletes conflicting rows, even when SQLite
             -- is configured not to fire recursive deletion triggers.
             CREATE TRIGGER swarm_broker_reservation_insert BEFORE INSERT ON swarm_broker_seed_reservations
             WHEN EXISTS (SELECT 1 FROM swarm_broker_seed_reservations
                          WHERE info_hash_v1=NEW.info_hash_v1 OR info_hash_v2=NEW.info_hash_v2)
               OR NOT EXISTS (SELECT 1 FROM swarm_staged_torrents
                              WHERE info_hash_v1=NEW.info_hash_v1 AND info_hash_v2=NEW.info_hash_v2
                                AND broker_seed=NEW.broker_seed)
             BEGIN
                SELECT RAISE(ABORT,'Conflicting swarm seed reservation');
             END;
             CREATE TRIGGER swarm_broker_reservation_update BEFORE UPDATE ON swarm_broker_seed_reservations
             BEGIN
                SELECT RAISE(ABORT,'Cannot change a swarm seed reservation');
             END;
             CREATE TRIGGER swarm_broker_reservation_delete BEFORE DELETE ON swarm_broker_seed_reservations
             BEGIN
                SELECT RAISE(ABORT,'Cannot remove a swarm seed reservation');
             END;
             CREATE TRIGGER swarm_broker_seed_insert BEFORE INSERT ON swarm_staged_torrents
             WHEN (NEW.broker_seed IS NOT NULL AND NEW.state='downloading')
               OR EXISTS (SELECT 1 FROM swarm_broker_seed_reservations r
                          WHERE (r.info_hash_v1=NEW.info_hash_v1 OR r.info_hash_v2=NEW.info_hash_v2)
                            AND (r.info_hash_v1 IS NOT NEW.info_hash_v1 OR r.info_hash_v2 IS NOT NEW.info_hash_v2
                                 OR r.broker_seed IS NOT NEW.broker_seed))
               OR (NEW.broker_seed IS NOT NULL AND EXISTS (
                    SELECT 1 FROM swarm_staged_torrents t
                    WHERE (t.info_hash_v1=NEW.info_hash_v1 OR t.info_hash_v2=NEW.info_hash_v2)
                      AND t.broker_seed IS NULL))
             BEGIN
                SELECT RAISE(ABORT,'Conflicting read-only swarm seed');
             END;
             CREATE TRIGGER swarm_broker_seed_reserve AFTER INSERT ON swarm_staged_torrents
             WHEN NEW.broker_seed IS NOT NULL
             BEGIN
                INSERT INTO swarm_broker_seed_reservations(info_hash_v1,info_hash_v2,broker_seed)
                SELECT NEW.info_hash_v1,NEW.info_hash_v2,NEW.broker_seed
                WHERE NOT EXISTS (SELECT 1 FROM swarm_broker_seed_reservations WHERE info_hash_v1=NEW.info_hash_v1);
             END;
             CREATE TRIGGER swarm_broker_seed_update
             BEFORE UPDATE OF broker_seed,state,info_hash_v1,info_hash_v2 ON swarm_staged_torrents
             WHEN NEW.broker_seed IS NOT OLD.broker_seed
               OR NEW.info_hash_v1 IS NOT OLD.info_hash_v1
               OR NEW.info_hash_v2 IS NOT OLD.info_hash_v2
               OR (NEW.broker_seed IS NOT NULL AND NEW.state='downloading')
             BEGIN
                SELECT RAISE(ABORT,'Cannot change swarm seed identity or download a read-only seed');
             END;",
        )
        .map_err(|e| MonarrError::Database(format!("swarm.db v7 migration failed: {e}")))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(7, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    if from_version < 8 && target_version >= 8 {
        // Mailbox routes now come from the local operator. Retain the peer
        // observations, signed certificates and P2P endpoints. An old URL
        // containing a mailbox must still block automatic trust replacement.
        // Keep the domain and public key pinned and use an unparseable URL.
        let prior: i64 = conn
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA secure_delete = ON;
             ALTER TABLE swarm_capmail_peers DROP COLUMN capmail_address;
             UPDATE swarm_capmail_state SET last_error='CAPMail operation failed (details redacted)'
               WHERE last_error IS NOT NULL;
             UPDATE swarm_capmail_state SET server_url='[CAPMail endpoint withheld]'
               WHERE instr(server_url, '@') OR instr(server_url, '%40');
             -- Old signed nonces were arbitrary text. V2 rejects @, so
             -- these guards cannot match any valid new message. Keep each
             -- expiry under a unique key outside the member:nonce grammar.
             UPDATE swarm_replay_guards SET nonce_id='redacted-v1/' || rowid
               WHERE scope='capmail_rx' AND instr(nonce_id, '@');
             CREATE TRIGGER swarm_capmail_rx_private BEFORE INSERT ON swarm_replay_guards
             WHEN NEW.scope='capmail_rx' AND instr(NEW.nonce_id, '@')
             BEGIN
                SELECT RAISE(ABORT,'Invalid CAPMail replay key');
             END;",
        )
        .map_err(|e| MonarrError::Database(format!("swarm.db v8 migration failed: {e}")))?;
        conn.pragma_update(
            None,
            "secure_delete",
            match prior {
                0 => "OFF",
                2 => "FAST",
                _ => "ON",
            },
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute("INSERT INTO swarm_schema_migrations VALUES(8, ?1)", [&now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    Ok(())
}

fn migrate_catalog_db(conn: &Connection, from_version: i64, target_version: i64) -> Result<()> {
    if from_version < 1 && target_version >= 1 {
        conn.execute_batch(SWARM_CATALOG_V1_SQL).map_err(|e| {
            MonarrError::Database(format!("swarm_catalog.db v1 migration failed: {e}"))
        })?;
    }
    Ok(())
}

/// Single leg of a balanced multi-leg `mBP` ledger transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerLegInput {
    pub account_id: String,
    pub delta_mbp: i64,
}

/// Atomic multi-leg ledger transaction matching `swarm_ledger_tx` + `swarm_ledger_legs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerTxInput {
    pub tx_id: String,
    pub idem_key: String,
    pub epoch_day: i64,
    pub kind: String,
    pub ref_id: Option<String>,
    pub quorum_sigs_json: Option<String>,
    pub legs: Vec<LedgerLegInput>,
}

/// Result of attempting to commit a multi-leg ledger transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerCommitOutcome {
    Applied,
    Duplicate,
}

/// Isolated `swarm-data/swarm.db` actor.
#[derive(Clone)]
pub struct SwarmDb {
    handle: SqliteHandle,
}

impl SwarmDb {
    pub fn open(path: &Path) -> Result<Self> {
        let handle = SqliteHandle::open_file(
            "swarm-db",
            path,
            SWARM_DB_APPLICATION_ID,
            SWARM_DB_SCHEMA_VERSION,
            migrate_swarm_db,
        )?;
        Ok(Self { handle })
    }

    /// Reserve this profile for broker-backed readers before attempting to
    /// connect or stage approvals. Keep the marker even after the last removal.
    pub(crate) async fn reserve_broker_profile(&self) -> Result<()> {
        self.call_conn(|conn| {
            let legacy: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_staged_torrents WHERE broker_seed IS NULL)",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if legacy {
                return Err(MonarrError::Policy(
                    "Choose a separate broker profile to preserve existing Mycelium transfers.".into(),
                ));
            }
            conn.execute(
                "INSERT INTO swarm_broker_profile(singleton) VALUES(1) ON CONFLICT(singleton) DO NOTHING",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Test/upgrade helper permitting custom `target_version` and migration callback
    /// to verify `rusqlite::backup` pre-migration snapshots end-to-end.
    #[cfg(test)]
    pub(crate) fn open_with_migration<F>(
        path: &Path,
        target_version: i64,
        migrate_fn: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Connection, i64, i64) -> Result<()> + Send + 'static,
    {
        let handle = SqliteHandle::open_file(
            "swarm-db",
            path,
            SWARM_DB_APPLICATION_ID,
            target_version,
            migrate_fn,
        )?;
        Ok(Self { handle })
    }

    pub fn path(&self) -> Option<&Path> {
        self.handle.path()
    }

    pub async fn integrity_check(&self) -> Result<String> {
        self.handle.integrity_check().await
    }

    pub async fn pragma_snapshot(&self) -> Result<DbPragmaSnapshot> {
        self.handle.pragma_snapshot().await
    }

    pub async fn checkpoint_truncate(&self) -> Result<(i64, i64, i64)> {
        self.handle.checkpoint_truncate().await
    }

    /// Atomically commit a balanced multi-leg `mBP` ledger transaction.
    ///
    /// Enforces:
    /// - Non-empty `tx_id` and `idem_key`; duplicate `idem_key` returns `Duplicate` with zero delta
    /// - `legs.len() >= 2` and every `delta_mbp != 0`
    /// - Checked `i64` `SUM(delta_mbp) == 0`
    /// - Non-negative post-commit balance for every touched `USER:*` and `ESCROW:*` account
    pub async fn commit_ledger_tx(&self, tx_in: LedgerTxInput) -> Result<LedgerCommitOutcome> {
        self.handle
            .call(move |conn| {
                let tx_id = tx_in.tx_id.trim();
                let idem_key = tx_in.idem_key.trim();
                if tx_id.is_empty() || idem_key.is_empty() {
                    return Err(MonarrError::Policy(
                        "ledger transaction requires non-empty tx_id and idem_key".into(),
                    ));
                }
                if tx_in.legs.len() < 2 {
                    return Err(MonarrError::Policy(
                        "ledger transaction requires at least 2 legs".into(),
                    ));
                }
                let mut sum: i64 = 0;
                for leg in &tx_in.legs {
                    let acct = leg.account_id.as_str();
                    // Match the closed AccountId taxonomy. Unrecognized spellings must not
                    // create unrestricted accounts that can fund a credit out of thin air.
                    if !matches!(acct, "SYS:TREASURY_MINT" | "SYS:BURN_SINK" | "SYS:CLAWBACK_SINK")
                        && !["USER:", "ESCROW:REQ:", "ESCROW:DISPUTE:", "ESCROW:FLAG:"]
                            .iter()
                            .any(|prefix| acct.strip_prefix(*prefix).is_some_and(|id| {
                                !id.is_empty() && id == id.trim() && !id.chars().any(char::is_control)
                            }))
                    {
                        return Err(MonarrError::Policy(
                            "ledger leg requires a canonical system, user or escrow account".into(),
                        ));
                    }
                    if leg.delta_mbp == 0 {
                        return Err(MonarrError::Policy(
                            "ledger leg delta_mbp must be non-zero".into(),
                        ));
                    }
                    sum = sum.checked_add(leg.delta_mbp).ok_or_else(|| {
                        MonarrError::Policy("ledger transaction sum overflowed i64".into())
                    })?;
                }
                if sum != 0 {
                    return Err(MonarrError::Policy(format!(
                        "unbalanced ledger transaction: SUM(delta_mbp) == {sum} (expected 0)"
                    )));
                }

                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("ledger begin failed: {e}")))?;

                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM swarm_ledger_tx WHERE idem_key = ?1",
                        params![idem_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("ledger idem check failed: {e}")))?;
                if exists.is_some() {
                    tx.commit().ok();
                    return Ok(LedgerCommitOutcome::Duplicate);
                }

                let now = Utc::now().to_rfc3339();
                tx.execute(
                    "INSERT INTO swarm_ledger_tx \
                     (tx_id, idem_key, epoch_day, kind, ref_id, quorum_sigs_json, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        tx_id,
                        idem_key,
                        tx_in.epoch_day,
                        tx_in.kind,
                        tx_in.ref_id,
                        tx_in.quorum_sigs_json,
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("ledger tx insert failed: {e}")))?;

                let mut touched_wallets = std::collections::BTreeSet::new();
                for (idx, leg) in tx_in.legs.iter().enumerate() {
                    let leg_idx = i64::try_from(idx).map_err(|_| {
                        MonarrError::Policy("ledger leg index exceeded i64".into())
                    })?;
                    tx.execute(
                        "INSERT INTO swarm_ledger_legs (tx_id, leg_idx, account_id, delta_mbp) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![tx_id, leg_idx, leg.account_id, leg.delta_mbp],
                    )
                    .map_err(|e| MonarrError::Database(format!("ledger leg insert failed: {e}")))?;
                    if !leg.account_id.starts_with("SYS:") {
                        touched_wallets.insert(leg.account_id.clone());
                    }
                }

                for acct in touched_wallets {
                    let bal: i64 = tx
                        .query_row(
                            "SELECT COALESCE(SUM(delta_mbp), 0) FROM swarm_ledger_legs WHERE account_id = ?1",
                            params![acct],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(format!("ledger balance check failed: {e}")))?;
                    if bal < 0 {
                        return Err(MonarrError::Policy(format!(
                            "insufficient balance for '{acct}': resulting balance {bal} mBP < 0"
                        )));
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("ledger commit failed: {e}")))?;
                Ok(LedgerCommitOutcome::Applied)
            })
            .await
    }

    pub async fn account_balance_mbp(&self, account_id: String) -> Result<i64> {
        self.handle
            .call(move |conn| {
                let bal: i64 = conn
                    .query_row(
                        "SELECT COALESCE(SUM(delta_mbp), 0) FROM swarm_ledger_legs WHERE account_id = ?1",
                        params![account_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(format!("ledger balance query failed: {e}")))?;
                Ok(bal)
            })
            .await
    }

    /// Atomically claim the one-time Cohort activation proof (`0 -> 1`).
    /// Returns `Ok(true)` on the first claim, `Ok(false)` if already claimed.
    /// Zero `ticket_id` or sequential seat numbers are stored in `swarm_member_state`.
    pub async fn claim_activation_proof_once(&self, member_id: String) -> Result<bool> {
        self.handle
            .call(move |conn| {
                let now = Utc::now().to_rfc3339();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("activation begin failed: {e}")))?;
                tx.execute(
                    "INSERT OR IGNORE INTO swarm_member_state \
                     (member_id, unpaid_clawback_debt_mbp, activation_proof_claimed, self_retract_count_90d, updated_at) \
                     VALUES (?1, 0, 0, 0, ?2)",
                    params![member_id, now],
                )
                .map_err(|e| MonarrError::Database(format!("member state init failed: {e}")))?;
                let changed = tx
                    .execute(
                        "UPDATE swarm_member_state \
                         SET activation_proof_claimed = 1, updated_at = ?2 \
                         WHERE member_id = ?1 AND activation_proof_claimed = 0",
                        params![member_id, now],
                    )
                    .map_err(|e| MonarrError::Database(format!("activation claim update failed: {e}")))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("activation commit failed: {e}")))?;
                Ok(changed == 1)
            })
            .await
    }

    /// Check and insert a replay guard nonce atomically; returns `true` if newly inserted.
    pub async fn record_replay_guard(
        &self,
        scope: String,
        nonce_id: String,
        expires_at: String,
    ) -> Result<bool> {
        self.handle
            .call(move |conn| {
                let changed = conn
                    .execute(
                        "INSERT OR IGNORE INTO swarm_replay_guards (scope, nonce_id, expires_at) \
                         VALUES (?1, ?2, ?3)",
                        params![scope, nonce_id, expires_at],
                    )
                    .map_err(|e| {
                        MonarrError::Database(format!("replay guard insert failed: {e}"))
                    })?;
                Ok(changed == 1)
            })
            .await
    }

    /// List table names present in `swarm.db` (useful for schema & privacy audits).
    pub async fn table_names(&self) -> Result<Vec<String>> {
        self.handle
            .call(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name ASC",
                    )
                    .map_err(|e| {
                        MonarrError::Database(format!("table_names prepare failed: {e}"))
                    })?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(format!("table_names query failed: {e}")))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(format!("row error: {e}")))?);
                }
                Ok(out)
            })
            .await
    }

    /// List column names for a table (validates identifier strictly).
    pub async fn column_names(&self, table: &'static str) -> Result<Vec<String>> {
        if !table
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(MonarrError::Policy("invalid SQLite table name".into()));
        }
        self.handle
            .call(move |conn| {
                let mut stmt = conn
                    .prepare(&format!("PRAGMA table_info({table});"))
                    .map_err(|e| {
                        MonarrError::Database(format!("table_info prepare failed: {e}"))
                    })?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(1))
                    .map_err(|e| MonarrError::Database(format!("table_info query failed: {e}")))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(format!("row error: {e}")))?);
                }
                Ok(out)
            })
            .await
    }

    /// Crate-internal access to the dedicated single-writer `swarm.db` actor
    /// so `ingest.rs`, `requests.rs`, and `flagging.rs` reuse the same `EXCLUSIVE`
    /// connection without reopening the file.
    pub(crate) async fn call_conn<T, F>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        self.handle.call(op).await
    }
}

/// File metadata row for `catalog_release_files` (`pieces_root_hex` O(1) index).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogFileInput {
    pub pieces_root_hex: String,
    pub file_index: i64,
    pub rel_path: String,
    pub length_bytes: i64,
}

/// Release input row for `catalog_releases`.
#[derive(Debug, Clone)]
pub struct CatalogReleaseInput {
    pub info_hash_v1: String,
    pub info_hash_v2: String,
    pub raw_info_sha256: String,
    pub log_seq: i64,
    pub title: String,
    pub clean_title: String,
    pub category: i64,
    pub media_kind: String,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub year: Option<i64>,
    pub resolution: Option<String>,
    pub video_codec: Option<String>,
    pub hdr_format: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_channels: Option<String>,
    pub edition: Option<String>,
    pub release_group: Option<String>,
    pub tags_text: String,
    pub total_bytes: i64,
    pub piece_length: i64,
    pub file_count: i64,
    pub uploader_id: String,
    pub published_at: String,
    pub manifest_json: String,
    pub publisher_sig_b64: String,
    pub files: Vec<CatalogFileInput>,
}

/// Minimal FTS5 search hit from `catalog_releases`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSearchResult {
    pub info_hash_v1: String,
    pub raw_info_sha256: String,
    pub title: String,
    pub release_group: Option<String>,
    pub edition: Option<String>,
    pub quarantined_state: String,
}

fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let cleaned: String = tok
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(format!("\"{}\"", cleaned.replace('"', "\"\"")))
            }
        })
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

/// Isolated `swarm-data/swarm_catalog.db` actor (FTS5 + `128 MiB` LRU torrent cache).
#[derive(Clone)]
pub struct SwarmCatalogDb {
    handle: SqliteHandle,
    torrent_cache_max_bytes: usize,
}

impl SwarmCatalogDb {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_cache_limit(path, DEFAULT_TORRENT_CACHE_MAX_BYTES)
    }

    pub fn open_with_cache_limit(path: &Path, torrent_cache_max_bytes: usize) -> Result<Self> {
        let handle = SqliteHandle::open_file(
            "swarm-catalog-db",
            path,
            SWARM_CATALOG_APPLICATION_ID,
            SWARM_CATALOG_SCHEMA_VERSION,
            migrate_catalog_db,
        )?;
        Ok(Self {
            handle,
            torrent_cache_max_bytes: torrent_cache_max_bytes.max(1),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.handle.path()
    }

    pub async fn integrity_check(&self) -> Result<String> {
        self.handle.integrity_check().await
    }

    pub async fn pragma_snapshot(&self) -> Result<DbPragmaSnapshot> {
        self.handle.pragma_snapshot().await
    }

    pub async fn checkpoint_truncate(&self) -> Result<(i64, i64, i64)> {
        self.handle.checkpoint_truncate().await
    }

    pub async fn upsert_release(&self, rel: CatalogReleaseInput) -> Result<()> {
        self.handle
            .call(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("catalog begin failed: {e}")))?;
                tx.execute(
                    "INSERT INTO catalog_releases (
                        info_hash_v1, info_hash_v2, raw_info_sha256, log_seq,
                        title, clean_title, category, media_kind,
                        imdb_id, tmdb_id, tvdb_id, season, episode, year,
                        resolution, video_codec, hdr_format, audio_codec, audio_channels,
                        edition, release_group, tags_text,
                        total_bytes, piece_length, file_count, uploader_id, published_at,
                        manifest_json, publisher_sig_b64
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                        ?9, ?10, ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18, ?19,
                        ?20, ?21, ?22,
                        ?23, ?24, ?25, ?26, ?27,
                        ?28, ?29
                     )
                     ON CONFLICT(info_hash_v1) DO UPDATE SET
                        title = excluded.title,
                        clean_title = excluded.clean_title,
                        edition = excluded.edition,
                        release_group = excluded.release_group,
                        tags_text = excluded.tags_text,
                        manifest_json = excluded.manifest_json,
                        publisher_sig_b64 = excluded.publisher_sig_b64",
                    params![
                        rel.info_hash_v1,
                        rel.info_hash_v2,
                        rel.raw_info_sha256,
                        rel.log_seq,
                        rel.title,
                        rel.clean_title,
                        rel.category,
                        rel.media_kind,
                        rel.imdb_id,
                        rel.tmdb_id,
                        rel.tvdb_id,
                        rel.season,
                        rel.episode,
                        rel.year,
                        rel.resolution,
                        rel.video_codec,
                        rel.hdr_format,
                        rel.audio_codec,
                        rel.audio_channels,
                        rel.edition,
                        rel.release_group,
                        rel.tags_text,
                        rel.total_bytes,
                        rel.piece_length,
                        rel.file_count,
                        rel.uploader_id,
                        rel.published_at,
                        rel.manifest_json,
                        rel.publisher_sig_b64,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("catalog upsert failed: {e}")))?;

                tx.execute(
                    "DELETE FROM catalog_release_files WHERE info_hash_v1 = ?1",
                    params![rel.info_hash_v1],
                )
                .map_err(|e| MonarrError::Database(format!("catalog files clear failed: {e}")))?;
                for file in rel.files {
                    tx.execute(
                        "INSERT INTO catalog_release_files \
                         (pieces_root_hex, info_hash_v1, file_index, rel_path, length_bytes) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            file.pieces_root_hex,
                            rel.info_hash_v1,
                            file.file_index,
                            file.rel_path,
                            file.length_bytes,
                        ],
                    )
                    .map_err(|e| {
                        MonarrError::Database(format!("catalog file insert failed: {e}"))
                    })?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("catalog commit failed: {e}")))?;
                Ok(())
            })
            .await
    }

    pub async fn delete_release(&self, info_hash_v1: String) -> Result<bool> {
        self.handle
            .call(move |conn| {
                let changed = conn
                    .execute(
                        "DELETE FROM catalog_releases WHERE info_hash_v1 = ?1",
                        params![info_hash_v1],
                    )
                    .map_err(|e| MonarrError::Database(format!("catalog delete failed: {e}")))?;
                Ok(changed > 0)
            })
            .await
    }

    pub async fn search_fts(
        &self,
        raw_query: String,
        limit: usize,
    ) -> Result<Vec<CatalogSearchResult>> {
        let Some(query) = sanitize_fts5_query(&raw_query) else {
            return Ok(Vec::new());
        };
        let cap = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        self.handle
            .call(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT r.info_hash_v1, r.raw_info_sha256, r.title, r.release_group, \
                                r.edition, r.quarantined_state \
                         FROM catalog_releases_fts f \
                         JOIN catalog_releases r ON r.rowid = f.rowid \
                         WHERE catalog_releases_fts MATCH ?1 \
                         ORDER BY bm25(catalog_releases_fts), r.published_at DESC \
                         LIMIT ?2",
                    )
                    .map_err(|e| {
                        MonarrError::Database(format!("fts search prepare failed: {e}"))
                    })?;
                let rows = stmt
                    .query_map(params![query, cap], |r| {
                        Ok(CatalogSearchResult {
                            info_hash_v1: r.get(0)?,
                            raw_info_sha256: r.get(1)?,
                            title: r.get(2)?,
                            release_group: r.get(3)?,
                            edition: r.get(4)?,
                            quarantined_state: r.get(5)?,
                        })
                    })
                    .map_err(|e| MonarrError::Database(format!("fts search query failed: {e}")))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|e| MonarrError::Database(format!("row error: {e}")))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn lookup_by_pieces_root(
        &self,
        pieces_root_hex: String,
        length_bytes: i64,
    ) -> Result<Vec<String>> {
        self.handle
            .call(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT info_hash_v1 FROM catalog_release_files \
                         WHERE pieces_root_hex = ?1 AND length_bytes = ?2",
                    )
                    .map_err(|e| {
                        MonarrError::Database(format!("pieces_root lookup prepare failed: {e}"))
                    })?;
                let rows = stmt
                    .query_map(params![pieces_root_hex, length_bytes], |r| {
                        r.get::<_, String>(0)
                    })
                    .map_err(|e| {
                        MonarrError::Database(format!("pieces_root lookup query failed: {e}"))
                    })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|e| MonarrError::Database(format!("row error: {e}")))?);
                }
                Ok(out)
            })
            .await
    }

    /// Store a canonical `.torrent` blob in `catalog_torrent_cache` and evict LRU
    /// entries until total cached bytes are `<= max_bytes` (default `128 MiB`).
    pub async fn put_cached_torrent(
        &self,
        raw_info_sha256: String,
        torrent_bytes: Vec<u8>,
        accessed_at_rfc3339: Option<String>,
    ) -> Result<usize> {
        let max_bytes = i64::try_from(self.torrent_cache_max_bytes).unwrap_or(i64::MAX);
        self.handle
            .call(move |conn| {
                let byte_len = i64::try_from(torrent_bytes.len()).map_err(|_| {
                    MonarrError::Policy("torrent cache entry exceeds i64 byte length".into())
                })?;
                if byte_len > max_bytes {
                    warn!(
                        bytes = byte_len,
                        max_bytes,
                        "skipping catalog_torrent_cache insert larger than cache ceiling"
                    );
                    return Ok(0);
                }
                let ts = accessed_at_rfc3339.unwrap_or_else(|| Utc::now().to_rfc3339());
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("cache begin failed: {e}")))?;
                tx.execute(
                    "INSERT INTO catalog_torrent_cache \
                     (raw_info_sha256, torrent_bytes, byte_len, last_accessed_at) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(raw_info_sha256) DO UPDATE SET \
                        torrent_bytes = excluded.torrent_bytes, \
                        byte_len = excluded.byte_len, \
                        last_accessed_at = excluded.last_accessed_at",
                    params![raw_info_sha256, torrent_bytes, byte_len, ts],
                )
                .map_err(|e| MonarrError::Database(format!("cache insert failed: {e}")))?;

                let mut total: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(byte_len), 0) FROM catalog_torrent_cache",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(format!("cache sum failed: {e}")))?;
                let mut evicted = 0usize;
                while total > max_bytes {
                    let victim: Option<(String, i64)> = tx
                        .query_row(
                            "SELECT raw_info_sha256, byte_len FROM catalog_torrent_cache \
                             ORDER BY last_accessed_at ASC, rowid ASC LIMIT 1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .map_err(|e| {
                            MonarrError::Database(format!("cache victim query failed: {e}"))
                        })?;
                    let Some((key, victim_len)) = victim else {
                        break;
                    };
                    tx.execute(
                        "DELETE FROM catalog_torrent_cache WHERE raw_info_sha256 = ?1",
                        params![key],
                    )
                    .map_err(|e| MonarrError::Database(format!("cache evict failed: {e}")))?;
                    total = total.saturating_sub(victim_len);
                    evicted += 1;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("cache commit failed: {e}")))?;
                Ok(evicted)
            })
            .await
    }

    pub async fn get_cached_torrent(
        &self,
        raw_info_sha256: String,
        accessed_at_rfc3339: Option<String>,
    ) -> Result<Option<Vec<u8>>> {
        self.handle
            .call(move |conn| {
                let ts = accessed_at_rfc3339.unwrap_or_else(|| Utc::now().to_rfc3339());
                let blob: Option<Vec<u8>> = conn
                    .query_row(
                        "SELECT torrent_bytes FROM catalog_torrent_cache WHERE raw_info_sha256 = ?1",
                        params![raw_info_sha256],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("cache get failed: {e}")))?;
                if blob.is_some() {
                    let _ = conn.execute(
                        "UPDATE catalog_torrent_cache SET last_accessed_at = ?2 \
                         WHERE raw_info_sha256 = ?1",
                        params![raw_info_sha256, ts],
                    );
                }
                Ok(blob)
            })
            .await
    }

    pub async fn cache_total_bytes(&self) -> Result<usize> {
        self.handle
            .call(|conn| {
                let total: i64 = conn
                    .query_row(
                        "SELECT COALESCE(SUM(byte_len), 0) FROM catalog_torrent_cache",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(format!("cache total failed: {e}")))?;
                Ok(usize::try_from(total.max(0)).unwrap_or(0))
            })
            .await
    }

    /// Crate-internal access to the dedicated single-writer `swarm_catalog.db` actor
    /// so `catalog.rs` reuses the same `EXCLUSIVE` connection without reopening the file.
    pub(crate) async fn call_conn<T, F>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        self.handle.call(op).await
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn interrupted_snapshot_keeps_last_complete_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("swarm.db");
        let mut source = Connection::open(&path).unwrap();
        source
            .execute_batch("CREATE TABLE fixture(id INTEGER); INSERT INTO fixture VALUES(1);")
            .unwrap();
        let backup = create_premigrate_backup_with_rusqlite(&source, &path, 6).unwrap();
        let previous = fs::read(&backup).unwrap();

        // SQLite refuses to copy from a connection with an active write.
        // This reaches backup.step after creating the private staging file.
        let write = source.transaction().unwrap();
        write.execute("INSERT INTO fixture VALUES(2)", []).unwrap();
        let error = create_premigrate_backup_with_rusqlite(&write, &path, 6).unwrap_err();
        assert!(error.to_string().contains("snapshot incomplete"), "{error}");
        write.rollback().unwrap();
        assert_eq!(fs::read(&backup).unwrap(), previous);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        let restored =
            Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert_eq!(
            restored
                .query_row("SELECT count(*) FROM fixture", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
