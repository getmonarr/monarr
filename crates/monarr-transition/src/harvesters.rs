mod illustrated;
pub mod ombi;
mod readarr;
mod request_preview;

pub use illustrated::{
    extract_kaizoku_sqlite, extract_kapowarr_sqlite, extract_mylar3_sqlite,
    extract_suwayomi_sqlite, import_kapowarr_snapshot, import_kapowarr_snapshot_file,
    import_manga_snapshot, import_manga_snapshot_file, stage_illustrated_preview_to_shadow_catalog,
    stage_kapowarr_snapshot_to_shadow_catalog, stage_manga_snapshot_to_shadow_catalog,
    ExtractedIllustratedLibrary, ExtractedIllustratedSeries, ExtractedIllustratedUnit,
    IllustratedItemInput, IllustratedItemKind, IllustratedManagerKind, IllustratedRunInput,
    IllustratedShadowStageOutcome, IllustratedSnapshotInput, IllustratedSourceKind,
};
pub use readarr::{
    book_app_snapshot_preview, readarr_snapshot_preview,
    stage_app_edition_preview_to_shadow_catalog, stage_edition_preview_to_shadow_catalog,
    BookHarvesterAppKind, ReadarrShadowStageOutcome,
};
pub use request_preview::{
    read_staged_request_totals, stage_request_preview_to_conn, stage_request_preview_to_path,
    RequestStagingOutcome, RequestStagingTotals,
};

use crate::discover::infer_app_kind;
use crate::types::{
    AuthHarvestStatus, DiscoveredApp, DiscoverySource, HarvestedDownloadClient,
    HarvestedEcosystemData, HarvestedIndexer, HarvestedIrcNetwork, HarvestedNotification,
    HarvestedRemotePathMapping, HarvestedRetentionRule, HarvestedSecretEntry,
    HarvestedUsenetServer, UpstreamAppKind,
};
use monarr_core::{MonarrError, Result, SecretString};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tempfile::TempDir;
use tracing::warn;

pub(crate) const MAX_SNAPSHOT_DB_BYTES: u64 = 512 * 1024 * 1024;
const SNAPSHOT_HEADROOM_MARGIN_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn ensure_snapshot_disk_headroom(dst_dir: &Path, required_bytes: u64) -> Result<()> {
    let info = monarr_storage::StorageEngine::disk_space(dst_dir);
    let needed = required_bytes.saturating_add(SNAPSHOT_HEADROOM_MARGIN_BYTES);
    if info.total_space_bytes > 0 && info.free_space_bytes < needed {
        return Err(MonarrError::Storage(format!(
            "insufficient temporary disk headroom in '{}' for SQLite snapshot: need {} bytes ({} payload + {} margin), available {} bytes",
            dst_dir.display(),
            needed,
            required_bytes,
            SNAPSHOT_HEADROOM_MARGIN_BYTES,
            info.free_space_bytes,
        )));
    }
    Ok(())
}

pub use monarr_core::{
    is_strict_whitelist_tracker_domain as is_strict_whitelist_domain,
    STRICT_WHITELIST_TRACKER_DOMAINS,
};

#[derive(Default)]
pub struct HarvestOutput {
    pub ecosystem: HarvestedEcosystemData,
    pub secrets: Vec<HarvestedSecretEntry>,
    pub warnings: Vec<String>,
}

pub(crate) fn sqlite_sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn is_recoverable_snapshot_error(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(ffi, _) => matches!(
            ffi.code,
            rusqlite::ErrorCode::DatabaseBusy
                | rusqlite::ErrorCode::DatabaseLocked
                | rusqlite::ErrorCode::ReadOnly
                | rusqlite::ErrorCode::CannotOpen
                | rusqlite::ErrorCode::SystemIoFailure
                | rusqlite::ErrorCode::PermissionDenied
        ),
        _ => false,
    }
}

pub(crate) fn read_file_bounded_no_symlink(
    path: &Path,
    max_bytes: usize,
) -> Result<zeroize::Zeroizing<String>> {
    let bytes = read_bytes_bounded_no_symlink(path, max_bytes)?;
    let s = String::from_utf8(bytes.to_vec())
        .map_err(|e| MonarrError::Parse(format!("invalid UTF-8 in '{}': {e}", path.display())))?;
    Ok(zeroize::Zeroizing::new(s))
}

#[cfg(unix)]
pub(crate) fn open_regular_no_symlink(path: &Path) -> Result<(std::fs::File, std::fs::Metadata)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let pre = std::fs::symlink_metadata(path)?;
    if pre.file_type().is_symlink() || !pre.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular or symlink path '{}'",
            path.display()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    opts.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    opts.custom_flags(0x20000 | 0x0800); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    opts.custom_flags(0x8000 | 0x0800); // O_NOFOLLOW | O_NONBLOCK
    let file = opts.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.dev() != pre.dev() || opened.ino() != pre.ino() {
        return Err(MonarrError::Policy(format!(
            "refusing path '{}' due to concurrent replacement or non-regular file",
            path.display()
        )));
    }
    Ok((file, opened))
}

#[cfg(not(unix))]
pub(crate) fn open_regular_no_symlink(path: &Path) -> Result<(std::fs::File, std::fs::Metadata)> {
    let pre = std::fs::symlink_metadata(path)?;
    if pre.file_type().is_symlink() || !pre.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular or symlink path '{}'",
            path.display()
        )));
    }
    let file = std::fs::File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular path '{}'",
            path.display()
        )));
    }
    Ok((file, opened))
}

pub(crate) fn read_bytes_bounded_no_symlink(
    path: &Path,
    max_bytes: usize,
) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    let (file, meta) = open_regular_no_symlink(path)?;
    if meta.len() > max_bytes as u64 {
        return Err(MonarrError::Parse(format!(
            "file '{}' exceeds {} byte limit",
            path.display(),
            max_bytes
        )));
    }
    let mut buf = zeroize::Zeroizing::new(Vec::new());
    let n = file
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if n > max_bytes {
        return Err(MonarrError::Parse(format!(
            "file '{}' exceeds {} byte limit",
            path.display(),
            max_bytes
        )));
    }
    Ok(buf)
}

const MAX_HARVEST_CONFIG_BYTES: usize = 4 * 1024 * 1024;

fn format_host_port_url(scheme: &str, host: &str, port: u16, url_base: Option<&str>) -> String {
    let raw_host = host.trim();
    let (eff_scheme, host_part) = if let Some(rest) = raw_host.strip_prefix("https://") {
        ("https", rest.trim_end_matches('/'))
    } else if let Some(rest) = raw_host.strip_prefix("http://") {
        ("http", rest.trim_end_matches('/'))
    } else {
        (scheme, raw_host)
    };
    let formatted_host =
        if host_part.contains(':') && !host_part.starts_with('[') && !host_part.contains('/') {
            format!("[{host_part}]")
        } else {
            host_part.to_string()
        };
    let base = url_base.unwrap_or("");
    if formatted_host.contains('/') {
        format!("{eff_scheme}://{formatted_host}{base}")
    } else {
        format!("{eff_scheme}://{formatted_host}:{port}{base}")
    }
}

fn strip_js_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            out.push(src[i..].chars().next().unwrap_or(' '));
            let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            i += ch_len;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if matches!(b, b'\'' | b'"' | b'`') {
            in_quote = Some(b);
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn try_online_sqlite_backup(
    src_db: &Path,
    dst_db: &Path,
) -> std::result::Result<Connection, rusqlite::Error> {
    let src = Connection::open_with_flags(
        src_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src.busy_timeout(Duration::from_secs(2))?;
    src.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;

    {
        let mut dst = Connection::open(dst_db)?;
        dst.busy_timeout(Duration::from_secs(2))?;
        dst.execute_batch("PRAGMA trusted_schema = OFF;")?;
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        backup.run_to_completion(100, Duration::from_millis(25), None)?;
    }
    drop(src);

    let conn = Connection::open_with_flags(
        dst_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
    Ok(conn)
}

fn copy_no_symlink_writable(src: &Path, dst: &Path, max_bytes: u64) -> Result<u64> {
    let (mut src_file, meta) = open_regular_no_symlink(src)?;
    if meta.len() > max_bytes {
        return Err(MonarrError::Parse(format!(
            "upstream SQLite file '{}' exceeds {} byte snapshot cap",
            src.display(),
            max_bytes
        )));
    }
    let mut dst_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let copied = std::io::copy(&mut src_file.by_ref().take(max_bytes + 1), &mut dst_file)?;
    if copied > max_bytes {
        return Err(MonarrError::Parse(format!(
            "upstream SQLite file '{}' grew beyond {} byte snapshot cap",
            src.display(),
            max_bytes
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o600));
    }
    Ok(copied)
}

fn open_degraded_file_copy_snapshot(
    src_db: &Path,
    tmp: &TempDir,
    fname: &str,
) -> Result<Connection> {
    let src_meta = std::fs::symlink_metadata(src_db)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular or symlink SQLite DB '{}'",
            src_db.display()
        )));
    }
    let mut total_copy_bytes = src_meta.len();
    let mut sidecars: Vec<(PathBuf, &str)> = Vec::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar_src = sqlite_sidecar_path(src_db, suffix);
        match std::fs::symlink_metadata(&sidecar_src) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(MonarrError::Policy(format!(
                        "refusing non-regular or symlink SQLite sidecar '{}'",
                        sidecar_src.display()
                    )));
                }
                let sidecar_len = meta.len();
                if sidecar_len > MAX_SNAPSHOT_DB_BYTES {
                    return Err(MonarrError::Parse(format!(
                        "upstream SQLite sidecar '{}' exceeds 512 MiB snapshot cap",
                        sidecar_src.display()
                    )));
                }
                total_copy_bytes = total_copy_bytes.saturating_add(sidecar_len);
                sidecars.push((sidecar_src, suffix));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    ensure_snapshot_disk_headroom(tmp.path(), total_copy_bytes)?;

    let dst_db = tmp.path().join(format!("degraded-{fname}"));
    copy_no_symlink_writable(src_db, &dst_db, MAX_SNAPSHOT_DB_BYTES)?;

    for (sidecar_src, suffix) in sidecars {
        let sidecar_dst = sqlite_sidecar_path(&dst_db, suffix);
        copy_no_symlink_writable(&sidecar_src, &sidecar_dst, MAX_SNAPSHOT_DB_BYTES)?;
    }

    let conn = Connection::open_with_flags(
        &dst_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MonarrError::Database(format!("snapshot open '{}': {e}", src_db.display())))?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")
        .map_err(|e| MonarrError::Database(format!("snapshot query_only failed: {e}")))?;

    let mut stmt = conn
        .prepare("PRAGMA quick_check(1)")
        .map_err(|e| MonarrError::Database(format!("snapshot quick_check prepare failed: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| MonarrError::Database(format!("snapshot quick_check query failed: {e}")))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| MonarrError::Database(format!("snapshot quick_check read failed: {e}")))?;
    if rows.len() != 1 || rows[0] != "ok" {
        return Err(MonarrError::Database(format!(
            "degraded SQLite snapshot failed PRAGMA quick_check(1) for '{}': {:?}",
            src_db.display(),
            rows
        )));
    }
    drop(stmt);
    Ok(conn)
}

/// Safely open a read-only SQLite snapshot using `rusqlite::backup::Backup` from a read-only
/// handle into a temporary directory, falling back to `.db`+`-wal`+`-shm`+`-journal` file copy +
/// `PRAGMA quick_check(1)` ONLY when a read-only WAL/bind-mount open or busy lock prevents
/// online backup (returning an explicit warning when degraded).
pub fn open_sqlite_snapshot_with_warning(
    src_db: &Path,
) -> Result<Option<(TempDir, Connection, Option<String>)>> {
    let meta = match std::fs::symlink_metadata(src_db) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular or symlink SQLite DB '{}'",
            src_db.display()
        )));
    }
    if meta.len() > MAX_SNAPSHOT_DB_BYTES {
        return Err(MonarrError::Parse(format!(
            "upstream SQLite DB '{}' exceeds 512 MiB snapshot cap",
            src_db.display()
        )));
    }
    let tmp = TempDir::new()?;
    ensure_snapshot_disk_headroom(tmp.path(), meta.len())?;
    let fname = src_db
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("snapshot.db");
    let dst_db = tmp.path().join(fname);

    match try_online_sqlite_backup(src_db, &dst_db) {
        Ok(conn) => Ok(Some((tmp, conn, None))),
        Err(err) if is_recoverable_snapshot_error(&err) => {
            warn!(
                path = %src_db.display(),
                error = %err,
                "online SQLite backup failed; falling back to degraded .db/-wal/-shm/-journal copy + quick_check"
            );
            let conn = open_degraded_file_copy_snapshot(src_db, &tmp, fname)?;
            let warning = format!(
                "degraded SQLite file-copy snapshot fallback used for '{}' after online backup failed ({err}); PRAGMA quick_check(1) passed",
                src_db.display()
            );
            Ok(Some((tmp, conn, Some(warning))))
        }
        Err(err) => Err(MonarrError::Database(format!(
            "snapshot online backup '{}': {err}",
            src_db.display()
        ))),
    }
}

/// Safely open a read-only SQLite snapshot into a temporary directory so the live upstream
/// database is never mutated or exclusively locked.
pub fn open_sqlite_snapshot(src_db: &Path) -> Result<Option<(TempDir, Connection)>> {
    Ok(open_sqlite_snapshot_with_warning(src_db)?.map(|(tmp, conn, _)| (tmp, conn)))
}

const STAGING_PURPOSE_MARKER_TABLE: &str = "monarr_staging_purpose";
const STAGING_PURPOSE_VALUE: &str = "monarr.transition.offline-staging.v1";

pub(super) fn ensure_disposable_staging_path_safe(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(MonarrError::Policy(
            "staging database path must not be empty".to_string(),
        ));
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing to stage into symlink or non-file path '{}'",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Ok(());
    }
    if meta.len() < 16 {
        return Err(MonarrError::Policy(format!(
            "refusing to stage into non-SQLite file '{}'",
            path.display()
        )));
    }
    let mut header = [0u8; 16];
    let (mut f, _) = open_regular_no_symlink(path)?;
    f.read_exact(&mut header)?;
    if &header != b"SQLite format 3\0" {
        return Err(MonarrError::Policy(format!(
            "refusing to stage into non-SQLite file '{}'",
            path.display()
        )));
    }
    let ro_conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        MonarrError::Database(format!("staging preflight open '{}': {e}", path.display()))
    })?;
    ro_conn
        .execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")
        .map_err(|e| MonarrError::Database(format!("staging preflight query_only: {e}")))?;
    ensure_disposable_staging_conn_safe(&ro_conn)
}

pub(super) fn ensure_disposable_staging_conn_safe(conn: &Connection) -> Result<()> {
    let object_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| MonarrError::Database(format!("staging preflight schema check: {e}")))?;
    if object_count == 0 {
        return Ok(());
    }
    let has_marker_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [STAGING_PURPOSE_MARKER_TABLE],
            |row| row.get(0),
        )
        .map_err(|e| MonarrError::Database(format!("staging preflight marker table check: {e}")))?;
    if !has_marker_table {
        return Err(MonarrError::Policy(
            "refusing to stage into existing non-empty SQLite database without staging purpose marker"
                .to_string(),
        ));
    }
    let marker: Option<String> = conn
        .query_row(
            "SELECT purpose FROM monarr_staging_purpose WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(format!("staging preflight marker read: {e}")))?;
    if marker.as_deref() != Some(STAGING_PURPOSE_VALUE) {
        return Err(MonarrError::Policy(
            "refusing to stage into SQLite database with missing or mismatched staging purpose marker"
                .to_string(),
        ));
    }
    Ok(())
}

pub(super) fn write_staging_purpose_marker(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS monarr_staging_purpose (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            purpose TEXT NOT NULL
        );",
    )
    .map_err(|e| MonarrError::Database(format!("create staging purpose marker: {e}")))?;
    tx.execute(
        "INSERT OR IGNORE INTO monarr_staging_purpose (id, purpose) VALUES (1, ?1)",
        [STAGING_PURPOSE_VALUE],
    )
    .map_err(|e| MonarrError::Database(format!("write staging purpose marker: {e}")))?;
    Ok(())
}

pub fn harvest_all_apps(apps: &mut Vec<DiscoveredApp>) -> HarvestOutput {
    let mut out = HarvestOutput::default();
    let mut synthesized: Vec<DiscoveredApp> = Vec::new();
    let mut cross_secrets: Vec<CrossSecretHint> = Vec::new();

    for app in apps.iter_mut() {
        match app.kind {
            UpstreamAppKind::Sonarr
            | UpstreamAppKind::Radarr
            | UpstreamAppKind::Prowlarr
            | UpstreamAppKind::Lidarr
            | UpstreamAppKind::Readarr
            | UpstreamAppKind::Chaptarr
            | UpstreamAppKind::Whisparr => harvest_servarr(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Jackett => harvest_jackett(app, &mut out),
            UpstreamAppKind::Bazarr => harvest_bazarr(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Qbittorrent => harvest_qbittorrent(app, &mut out),
            UpstreamAppKind::Transmission => harvest_transmission(app, &mut out),
            UpstreamAppKind::Sabnzbd => harvest_sabnzbd(app, &mut out),
            UpstreamAppKind::Nzbget => harvest_nzbget(app, &mut out),
            UpstreamAppKind::Plex => harvest_plex(app, &mut out),
            UpstreamAppKind::Jellyfin => harvest_jellyfin(app, &mut out),
            UpstreamAppKind::Overseerr | UpstreamAppKind::Jellyseerr | UpstreamAppKind::Seerr => {
                harvest_seerr(app, &mut out, &mut cross_secrets)
            }
            UpstreamAppKind::Autobrr => harvest_autobrr(app, &mut out),
            UpstreamAppKind::CrossSeed => harvest_crossseed(app, &mut out),
            UpstreamAppKind::Recyclarr => harvest_recyclarr(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Kapowarr => harvest_kapowarr(app, &mut out),
            UpstreamAppKind::Maintainerr => harvest_maintainerr(app, &mut out),
            UpstreamAppKind::Tautulli => harvest_tautulli(app, &mut out, &mut cross_secrets),
            UpstreamAppKind::Dispatcharr => harvest_dispatcharr_local(app, &mut out),
        }
    }

    // Apply cross-enrichment hints to existing apps or synthesize missing apps
    apply_cross_enrichment(apps, &mut synthesized, &cross_secrets, &mut out);
    apps.extend(synthesized);
    if out.ecosystem.usenet_servers.is_empty()
        && out
            .ecosystem
            .download_clients
            .iter()
            .any(|dc| matches!(dc.kind, UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget))
        && !out
            .warnings
            .iter()
            .any(|w| w.contains("no enabled usenet providers"))
    {
        out.warnings.push(
            "Servarr DownloadClients references SABnzbd/NZBGet but no enabled usenet providers were harvested; obsolete downloader credentials were not retained."
                .to_string(),
        );
    }
    out
}

#[derive(Clone)]
struct CrossSecretHint {
    kind: UpstreamAppKind,
    url: Option<String>,
    username: Option<String>,
    secret_field: String,
    secret_value: Option<SecretString>,
    discovered_from: String,
}

fn push_secret(
    out: &mut HarvestOutput,
    app: &mut DiscoveredApp,
    vault_key: String,
    label: String,
    field: &str,
    plaintext: &str,
) {
    let trimmed = plaintext.trim();
    if trimmed.is_empty() {
        return;
    }
    if !app.vault_slots.contains(&vault_key) {
        app.vault_slots.push(vault_key.clone());
    }
    if !out.secrets.iter().any(|s| s.vault_key == vault_key) {
        out.secrets.push(HarvestedSecretEntry {
            vault_key,
            label,
            app_id: app.id.clone(),
            field: field.to_string(),
            value: SecretString::new(trimmed.to_string()),
        });
    }
}

fn sanitize_slot_fragment(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
            s.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !s.is_empty() {
            s.push('-');
            prev_dash = true;
        }
    }
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn bounded_slot_fragment(raw: &str, max_len: usize) -> String {
    let base = sanitize_slot_fragment(raw);
    if base.len() <= max_len {
        return base;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let suffix = format!("{:08x}", (hash ^ (hash >> 32)) as u32);
    let prefix_budget = max_len.saturating_sub(suffix.len() + 1);
    let prefix = base
        .get(..prefix_budget)
        .unwrap_or(&base)
        .trim_end_matches('-');
    if prefix.is_empty() {
        suffix
    } else {
        format!("{prefix}-{suffix}")
    }
}

fn is_secret_param_name(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "apikey"
            | "api_key"
            | "key"
            | "passkey"
            | "torrentpass"
            | "torrent_pass"
            | "authkey"
            | "token"
            | "x-plex-token"
            | "password"
            | "pass"
            | "secret"
            | "cookie"
            | "cookies"
            | "rsskey"
            | "rss_key"
            | "pid"
            | "auth"
            | "session"
            | "pin"
            | "2fa"
            | "totp"
            | "otp"
    ) || low.contains("password")
        || low.contains("passkey")
        || low.contains("secret")
        || low.contains("apikey")
        || low.contains("api_key")
        || low.contains("token")
        || low.contains("cookie")
        || low.contains("authkey")
        || low.contains("rsskey")
        || low.contains("rss_key")
}

/// Remove userinfo (`user:pass@`) and secret query parameters from a URL before persisting
/// into `discovery_json`, `native_indexers`, or artifacts.
pub fn scrub_url_secrets(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        let had_trailing_slash = trimmed.split('?').next().is_some_and(|p| p.ends_with('/'));
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        let kept_pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !is_secret_param_name(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept_pairs.is_empty() {
            parsed.set_query(None);
        } else {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in kept_pairs {
                qp.append_pair(&k, &v);
            }
        }
        if let Some(frag) = parsed.fragment() {
            let fl = frag.to_ascii_lowercase();
            if fl.contains('=')
                || [
                    "token", "passkey", "apikey", "api_key", "secret", "password", "auth",
                    "session", "cookie",
                ]
                .iter()
                .any(|pat| fl.contains(pat))
            {
                parsed.set_fragment(None);
            }
        }
        let out = parsed.to_string();
        if !had_trailing_slash && parsed.path() == "/" && out.ends_with('/') {
            return out.trim_end_matches('/').to_string();
        }
        return out;
    }

    static USERINFO_RE: OnceLock<Regex> = OnceLock::new();
    let ui_re = USERINFO_RE
        .get_or_init(|| Regex::new(r"(?i)(https?://)[^/@\s]+@").expect("valid userinfo regex"));
    let no_ui = ui_re.replace_all(trimmed, "$1");
    static QUERY_SEC_RE: OnceLock<Regex> = OnceLock::new();
    let qs_re = QUERY_SEC_RE.get_or_init(|| {
        Regex::new(r"(?i)([?&])(apikey|api_key|passkey|torrent_pass|torrentpass|authkey|token|x-plex-token|password|pass|secret|cookie|rsskey|rss_key|pid)=[^&#]*")
            .expect("valid query secret regex")
    });
    let cleaned = qs_re.replace_all(&no_ui, "$1");
    cleaned
        .replace("?&", "?")
        .replace("&&", "&")
        .trim_end_matches(['?', '&'])
        .to_string()
}

fn canonical_strict_tracker_domain(host: Option<&str>, kind: &str) -> Option<String> {
    if let Some(h) = host {
        let low = h.trim().trim_end_matches('.').to_ascii_lowercase();
        if low == "broadcasthe.net" || low.ends_with(".broadcasthe.net") {
            return Some("broadcasthe.net".to_string());
        }
        if low == "landof.tv" || low.ends_with(".landof.tv") {
            return Some("landof.tv".to_string());
        }
        if low == "passthepopcorn.me" || low.ends_with(".passthepopcorn.me") {
            return Some("passthepopcorn.me".to_string());
        }
        if !low.is_empty() {
            return Some(low);
        }
    }
    match kind {
        "btn_json_rpc" => Some("broadcasthe.net".to_string()),
        "ptp" => Some("passthepopcorn.me".to_string()),
        _ => None,
    }
}

fn table_columns(conn: &Connection, table: &str) -> BTreeSet<String> {
    let mut cols = BTreeSet::new();
    if !table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return cols;
    }
    if let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                cols.insert(col.trim().to_ascii_lowercase());
            }
        }
    }
    cols
}

/// The text an event adds to its element. The parser reports every entity by itself.
pub(crate) fn xml_text(event: &quick_xml::events::Event<'_>) -> Option<String> {
    use quick_xml::events::Event;
    match event {
        Event::Text(t) => t.decode().ok().map(|s| s.into_owned()),
        Event::GeneralRef(r) => match r.resolve_char_ref() {
            Ok(Some(c)) => Some(c.to_string()),
            _ => quick_xml::escape::resolve_xml_entity(&r.decode().ok()?).map(str::to_string),
        },
        _ => None,
    }
}

pub(crate) fn xml_attr(attr: &quick_xml::events::attributes::Attribute<'_>) -> String {
    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned())
}

/// The trimmed text of the first `tag` that has any.
pub(crate) fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut text = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == tag.as_bytes() => {
                text = Some(String::new());
            }
            Ok(Event::End(e)) if e.name().as_ref() == tag.as_bytes() => {
                let found = text.take().unwrap_or_default();
                if !found.trim().is_empty() {
                    return Some(found.trim().to_string());
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            Ok(event) => {
                if let Some(text) = &mut text {
                    text.push_str(&xml_text(&event).unwrap_or_default());
                }
            }
        }
    }
}

// ---- 1. Servarr Harvester (Sonarr/Radarr/Prowlarr/Lidarr/Readarr/Chaptarr/Whisparr) ----

fn harvest_servarr(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["api_key".into()],
        };
        return;
    };

    let cfg_xml = dir.join("config.xml");
    if cfg_xml.exists() {
        app.config_file = Some(cfg_xml.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&cfg_xml, MAX_HARVEST_CONFIG_BYTES) {
            if let Some(port) = extract_xml_tag(&raw, "Port").and_then(|s| s.parse::<u16>().ok()) {
                if app.port.is_none() {
                    app.port = Some(port);
                }
                if app.url.is_none() {
                    app.url = Some(format!("http://127.0.0.1:{port}"));
                }
            }
            if let Some(ub) = extract_xml_tag(&raw, "UrlBase") {
                let clean = format!("/{}", ub.trim_matches('/'));
                if clean != "/" {
                    app.url_base = Some(clean);
                }
            }
            if let Some(inst) = extract_xml_tag(&raw, "InstanceName") {
                app.name = inst;
            }
            if let Some(key) = extract_xml_tag(&raw, "ApiKey") {
                match app.kind {
                    UpstreamAppKind::Sonarr => {
                        let slot = if out
                            .secrets
                            .iter()
                            .any(|s| s.vault_key == "web.sonarr_compat_api_key")
                        {
                            format!(
                                "web.sonarr_compat.{}.api_key",
                                bounded_slot_fragment(&app.id, 50)
                            )
                        } else {
                            "web.sonarr_compat_api_key".into()
                        };
                        push_secret(
                            out,
                            app,
                            slot,
                            "Sonarr Compat Legacy API Key".into(),
                            "compat_api_key",
                            &key,
                        );
                    }
                    UpstreamAppKind::Radarr => {
                        let slot = if out
                            .secrets
                            .iter()
                            .any(|s| s.vault_key == "web.radarr_compat_api_key")
                        {
                            format!(
                                "web.radarr_compat.{}.api_key",
                                bounded_slot_fragment(&app.id, 50)
                            )
                        } else {
                            "web.radarr_compat_api_key".into()
                        };
                        push_secret(
                            out,
                            app,
                            slot,
                            "Radarr Compat Legacy API Key".into(),
                            "compat_api_key",
                            &key,
                        );
                    }
                    _ => {
                        let slot =
                            format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60));
                        push_secret(
                            out,
                            app,
                            slot,
                            format!("{} API Key", app.name),
                            "api_key",
                            &key,
                        );
                    }
                }
                app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
            }
        }
    }

    let db_name = match app.kind {
        UpstreamAppKind::Sonarr => "sonarr.db",
        UpstreamAppKind::Radarr => "radarr.db",
        UpstreamAppKind::Prowlarr => "prowlarr.db",
        UpstreamAppKind::Lidarr => "lidarr.db",
        UpstreamAppKind::Readarr => "readarr.db",
        UpstreamAppKind::Chaptarr => "chaptarr.db",
        UpstreamAppKind::Whisparr => "whisparr.db",
        _ => "",
    };
    let db_path = dir.join(db_name);
    if !db_path.exists() {
        if app.vault_slots.is_empty() {
            app.auth_status = AuthHarvestStatus::NeedsManualSecret {
                missing_fields: vec!["api_key".into()],
            };
        }
        return;
    }

    app.db_file = Some(db_path.clone());
    match open_sqlite_snapshot_with_warning(&db_path) {
        Ok(Some((_tmp, conn, warn_msg))) => {
            if let Some(w) = warn_msg {
                out.warnings.push(format!("{} DB snapshot: {w}", app.name));
            }
            harvest_servarr_db(app, &conn, out, cross);
            if app.vault_slots.is_empty() {
                app.auth_status = AuthHarvestStatus::NeedsManualSecret {
                    missing_fields: vec!["api_key".into()],
                };
            }
        }
        Ok(None) => {}
        Err(e) => out.warnings.push(format!("{} DB snapshot: {e}", app.name)),
    }
}

fn harvest_servarr_db(
    app: &mut DiscoveredApp,
    conn: &Connection,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    // RootFolders
    if let Ok(mut stmt) = conn.prepare("SELECT Path FROM RootFolders") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for p in rows.flatten() {
                let pb = PathBuf::from(p);
                if !app.root_folders.contains(&pb) {
                    app.root_folders.push(pb);
                }
            }
        }
    }

    // RemotePathMappings
    if let Ok(mut stmt) = conn.prepare("SELECT Host, RemotePath, LocalPath FROM RemotePathMappings")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (host, remote, local) in rows.flatten() {
                out.ecosystem
                    .remote_path_mappings
                    .push(HarvestedRemotePathMapping {
                        source_app_id: app.id.clone(),
                        host,
                        remote_path: PathBuf::from(remote),
                        local_path: PathBuf::from(local),
                    });
            }
        }
    }

    if matches!(
        app.kind,
        UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr
    ) {
        readarr::attach_edition_preview(app, conn, out);
    }

    // Catalog item count estimate
    let catalog_tables = match app.kind {
        UpstreamAppKind::Sonarr => &["Series"][..],
        UpstreamAppKind::Radarr => &["Movies"][..],
        UpstreamAppKind::Lidarr => &["Artists"][..],
        UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr => &["Books", "Authors"][..],
        UpstreamAppKind::Whisparr => &["Movies", "Series"][..],
        _ => &[][..],
    };
    for tbl in catalog_tables {
        let q = format!("SELECT COUNT(*) FROM {tbl}");
        if let Ok(cnt) = conn.query_row(&q, [], |r| r.get::<_, i64>(0)) {
            out.ecosystem.estimated_catalog_items += usize::try_from(cnt).unwrap_or(0);
            app.metadata.insert(
                format!("db_{}_count", tbl.to_ascii_lowercase()),
                Value::from(cnt),
            );
        }
    }
    if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM QualityProfiles", [], |r| {
        r.get::<_, i64>(0)
    }) {
        out.ecosystem.quality_profile_count += usize::try_from(cnt).unwrap_or(0);
    }
    if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM CustomFormats", [], |r| {
        r.get::<_, i64>(0)
    }) {
        out.ecosystem.custom_format_count += usize::try_from(cnt).unwrap_or(0);
    }

    // Prowlarr AppProfiles (sync/search profile flags & minimum seeders)
    let mut app_profile_enabled: HashMap<i64, bool> = HashMap::new();
    let ap_cols = table_columns(conn, "AppProfiles");
    if ap_cols.contains("id") && ap_cols.contains("name") {
        let rss_expr = if ap_cols.contains("enablerss") {
            "COALESCE(EnableRss, 1)"
        } else {
            "1"
        };
        let auto_expr = if ap_cols.contains("enableautomaticsearch") {
            "COALESCE(EnableAutomaticSearch, 1)"
        } else {
            "1"
        };
        let inter_expr = if ap_cols.contains("enableinteractivesearch") {
            "COALESCE(EnableInteractiveSearch, 1)"
        } else {
            "1"
        };
        let min_seed_expr = if ap_cols.contains("minimumseeders") {
            "COALESCE(MinimumSeeders, 1)"
        } else {
            "1"
        };
        let sql = format!(
            "SELECT Id, Name, {rss_expr}, {auto_expr}, {inter_expr}, {min_seed_expr} FROM AppProfiles"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2).unwrap_or(1) != 0,
                    r.get::<_, i64>(3).unwrap_or(1) != 0,
                    r.get::<_, i64>(4).unwrap_or(1) != 0,
                    r.get::<_, i64>(5).unwrap_or(1),
                ))
            }) {
                let mut profiles = Vec::new();
                for (ap_id, ap_name, rss, auto_s, inter_s, min_seeders) in rows.flatten() {
                    let active = rss || auto_s || inter_s;
                    app_profile_enabled.insert(ap_id, active);
                    profiles.push(serde_json::json!({
                        "id": ap_id,
                        "name": ap_name,
                        "enable_rss": rss,
                        "enable_automatic_search": auto_s,
                        "enable_interactive_search": inter_s,
                        "minimum_seeders": min_seeders,
                    }));
                }
                if !profiles.is_empty() {
                    app.metadata.insert(
                        "prowlarr_app_profiles_count".into(),
                        Value::from(profiles.len()),
                    );
                    app.metadata
                        .insert("prowlarr_app_profiles".into(), Value::Array(profiles));
                }
            }
        }
    }

    // Prowlarr Applications (cross-enriches Sonarr/Radarr/Lidarr/Readarr/Whisparr URLs & API keys)
    let app_cols = table_columns(conn, "Applications");
    if app_cols.contains("name")
        && app_cols.contains("implementation")
        && app_cols.contains("settings")
    {
        let sync_expr = if app_cols.contains("synclevel") {
            "COALESCE(SyncLevel, '')"
        } else {
            "''"
        };
        let sql = format!("SELECT Name, Implementation, Settings, {sync_expr} FROM Applications");
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3).unwrap_or_default(),
                ))
            }) {
                let mut app_summaries = Vec::new();
                for (app_name, imp, settings_raw, sync_level) in rows.flatten() {
                    let Ok(s) = serde_json::from_str::<Value>(&settings_raw) else {
                        continue;
                    };
                    let target_kind = infer_app_kind(&imp).or_else(|| infer_app_kind(&app_name));
                    let raw_base_url = json_str(&s, &["baseUrl", "BaseUrl", "url", "Url"]);
                    let clean_base_url = raw_base_url
                        .as_deref()
                        .map(scrub_url_secrets)
                        .filter(|u| !u.is_empty());
                    let api_key = json_str(&s, &["apiKey", "ApiKey"]);

                    app_summaries.push(serde_json::json!({
                        "name": app_name,
                        "implementation": imp,
                        "kind": target_kind.map(|k| k.as_str()),
                        "url": clean_base_url,
                        "sync_level": (!sync_level.is_empty()).then_some(sync_level),
                    }));

                    if let (Some(kind), Some(ak)) = (target_kind, api_key) {
                        cross.push(CrossSecretHint {
                            kind,
                            url: clean_base_url,
                            username: None,
                            secret_field: "api_key".into(),
                            secret_value: Some(SecretString::new(ak)),
                            discovered_from: app.id.clone(),
                        });
                    }
                }
                if !app_summaries.is_empty() {
                    app.metadata.insert(
                        "prowlarr_applications_count".into(),
                        Value::from(app_summaries.len()),
                    );
                    app.metadata
                        .insert("prowlarr_applications".into(), Value::Array(app_summaries));
                }
            }
        }
    }

    // Indexers (probe PRAGMA table_info(Indexers) across Prowlarr Enable vs Sonarr/Radarr EnableRss/EnableAutomaticSearch/EnableInteractiveSearch)
    let idx_cols = table_columns(conn, "Indexers");
    if idx_cols.contains("name")
        && idx_cols.contains("implementation")
        && idx_cols.contains("settings")
    {
        let id_expr = if idx_cols.contains("id") {
            "Id"
        } else {
            "rowid"
        };
        let mut enable_parts = Vec::new();
        if idx_cols.contains("enablerss") {
            enable_parts.push("COALESCE(EnableRss, 0) != 0");
        }
        if idx_cols.contains("enableautomaticsearch") {
            enable_parts.push("COALESCE(EnableAutomaticSearch, 0) != 0");
        }
        if idx_cols.contains("enableinteractivesearch") {
            enable_parts.push("COALESCE(EnableInteractiveSearch, 0) != 0");
        }
        let enable_expr = if idx_cols.contains("enable") {
            "CASE WHEN COALESCE(Enable, 1) != 0 THEN 1 ELSE 0 END".to_string()
        } else if !enable_parts.is_empty() {
            format!(
                "CASE WHEN ({}) THEN 1 ELSE 0 END",
                enable_parts.join(" OR ")
            )
        } else {
            "1".to_string()
        };
        let priority_expr = if idx_cols.contains("priority") {
            "COALESCE(Priority, 25)"
        } else {
            "25"
        };
        let profile_expr = if idx_cols.contains("appprofileid") {
            "COALESCE(AppProfileId, 0)"
        } else {
            "0"
        };
        let sql = format!(
            "SELECT {id_expr}, Name, Implementation, Settings, {enable_expr}, {priority_expr}, {profile_expr} FROM Indexers"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4).unwrap_or(1) != 0,
                    r.get::<_, i32>(5).unwrap_or(25),
                    r.get::<_, i64>(6).unwrap_or(0),
                ))
            }) {
                for (idx_id, name, imp, settings_raw, row_enabled, priority, profile_id) in
                    rows.flatten()
                {
                    let profile_active = app_profile_enabled
                        .get(&profile_id)
                        .copied()
                        .unwrap_or(true);
                    let enabled = row_enabled && profile_active;
                    if let Some(hi) = parse_servarr_indexer(
                        app,
                        idx_id,
                        &name,
                        &imp,
                        &settings_raw,
                        enabled,
                        priority,
                        out,
                    ) {
                        out.ecosystem.indexers.push(hi);
                    }
                }
            }
        }
    }

    // Classify before reading any name or settings. A disabled or incomplete
    // unsupported row is still migration evidence, never a credential hint.
    let dc_cols = table_columns(conn, "DownloadClients");
    if dc_cols.contains("implementation") {
        let column = |name: &'static str| if dc_cols.contains(name) { name } else { "NULL" };
        let id = if dc_cols.contains("id") {
            "Id"
        } else {
            "rowid"
        };
        let dc_sql = format!(
            "SELECT {id}, Implementation, {}, {}, {} FROM DownloadClients ORDER BY 1",
            column("enable"),
            column("name"),
            column("settings")
        );
        if let Ok(mut stmt) = conn.prepare(&dc_sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    let id = row.get::<_, i64>(0).unwrap_or_default();
                    let implementation = row.get::<_, String>(1).unwrap_or_default();
                    let enabled = row.get::<_, i64>(2).ok().map(|v| v != 0);
                    let client_kind = match crate::client_inventory::servarr_client(
                        app,
                        id,
                        &implementation,
                        enabled,
                    ) {
                        Ok(kind) => kind,
                        Err(entry) => {
                            out.ecosystem.preserved_download_clients.push(entry);
                            continue;
                        }
                    };
                    if enabled == Some(false) {
                        continue;
                    }
                    let (Ok(name), Ok(settings_raw)) =
                        (row.get::<_, String>(3), row.get::<_, String>(4))
                    else {
                        continue;
                    };
                    let Ok(s) = serde_json::from_str::<Value>(&settings_raw) else {
                        continue;
                    };
                    let host =
                        json_str(&s, &["host", "Host"]).unwrap_or_else(|| "127.0.0.1".into());
                    let port = json_u16(&s, &["port", "Port"])
                        .unwrap_or_else(|| client_kind.default_port());
                    let use_ssl = s
                        .get("useSsl")
                        .or_else(|| s.get("UseSsl"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let scheme = if use_ssl { "https" } else { "http" };
                    let url_base = json_str(&s, &["urlBase", "UrlBase"])
                        .map(|u| format!("/{}", u.trim_matches('/')))
                        .filter(|u| u != "/");
                    let url = scrub_url_secrets(&format_host_port_url(
                        scheme,
                        &host,
                        port,
                        url_base.as_deref(),
                    ));
                    let username = json_str(&s, &["username", "Username"]);
                    let category = json_str(
                        &s,
                        &[
                            "tvCategory",
                            "movieCategory",
                            "musicCategory",
                            "bookCategory",
                            "category",
                        ],
                    );
                    let password = json_str(&s, &["password", "Password"]);
                    let api_key = json_str(&s, &["apiKey", "ApiKey"]);
                    let is_obsolete_usenet_downloader = matches!(
                        client_kind,
                        UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget
                    );

                    let (retained_username, pw_slot, key_slot) = if is_obsolete_usenet_downloader {
                        (None, None, None)
                    } else {
                        let slot_base = bounded_slot_fragment(client_kind.as_str(), 60);
                        let pw_slot = password.as_deref().map(|pw| {
                            let k = format!("clients.{slot_base}.password");
                            push_secret(
                                out,
                                app,
                                k.clone(),
                                format!("{} Password", client_kind.display_name()),
                                "password",
                                pw,
                            );
                            k
                        });
                        let key_slot = api_key.as_deref().map(|ak| {
                            let k = format!("arr_sync.{slot_base}.api_key");
                            push_secret(
                                out,
                                app,
                                k.clone(),
                                format!("{} API Key", client_kind.display_name()),
                                "api_key",
                                ak,
                            );
                            k
                        });
                        (username.clone(), pw_slot, key_slot)
                    };

                    out.ecosystem
                        .download_clients
                        .push(HarvestedDownloadClient {
                            source_app_id: app.id.clone(),
                            kind: client_kind,
                            name: name.clone(),
                            url: url.clone(),
                            username: retained_username,
                            category,
                            password_slot: pw_slot,
                            api_key_slot: key_slot,
                        });

                    if !is_obsolete_usenet_downloader {
                        if let Some(secret_val) = password.or(api_key) {
                            let field = "password";
                            cross.push(CrossSecretHint {
                                kind: client_kind,
                                url: Some(url),
                                username,
                                secret_field: field.into(),
                                secret_value: Some(SecretString::new(secret_val)),
                                discovered_from: app.id.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    // Notifications & external hooks
    let notif_cols = table_columns(conn, "Notifications");
    if notif_cols.contains("name")
        && notif_cols.contains("implementation")
        && notif_cols.contains("settings")
    {
        let trigger_cols: Vec<(&str, &str)> = [
            ("ongrab", "OnGrab"),
            ("ondownload", "OnDownload"),
            ("onupgrade", "OnUpgrade"),
            ("onrename", "OnRename"),
            ("onhealthissue", "OnHealthIssue"),
            ("onapplicationupdate", "OnApplicationUpdate"),
        ]
        .into_iter()
        .filter(|(lc, _)| notif_cols.contains(*lc))
        .collect();
        let select_triggers = if trigger_cols.is_empty() {
            String::new()
        } else {
            format!(
                ", {}",
                trigger_cols
                    .iter()
                    .map(|(_, c)| *c)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let sql =
            format!("SELECT Name, Implementation, Settings{select_triggers} FROM Notifications");
        if let Ok(mut stmt) = conn.prepare(&sql) {
            let mut hook_entries = Vec::new();
            if let Ok(rows) = stmt.query_map([], |r| {
                let mut active_triggers = Vec::new();
                for (i, (_, label)) in trigger_cols.iter().enumerate() {
                    if r.get::<_, i64>(3 + i).unwrap_or(0) != 0 {
                        active_triggers.push(*label);
                    }
                }
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    active_triggers,
                ))
            }) {
                for (name, imp, settings_raw, active_triggers) in rows.flatten() {
                    let is_enabled = if trigger_cols.is_empty() {
                        true
                    } else {
                        !active_triggers.is_empty()
                    };
                    out.ecosystem.notifications.push(HarvestedNotification {
                        source_app_id: app.id.clone(),
                        name: name.clone(),
                        implementation: imp.clone(),
                        enabled: is_enabled,
                    });
                    let imp_low = imp.to_ascii_lowercase();
                    let parsed = serde_json::from_str::<Value>(&settings_raw).ok();
                    if imp_low.contains("customscript")
                        || imp_low.contains("script")
                        || imp_low.contains("webhook")
                        || imp_low.contains("autorun")
                    {
                        let target = parsed
                            .as_ref()
                            .and_then(|s| {
                                json_str(
                                    s,
                                    &["path", "Path", "url", "Url", "webhookUrl", "WebhookUrl"],
                                )
                            })
                            .map(|u| scrub_url_secrets(&u))
                            .unwrap_or_else(|| imp.clone());
                        hook_entries.push(serde_json::json!({
                            "name": name,
                            "implementation": imp,
                            "target": target,
                            "enabled": is_enabled,
                            "mutating": imp_low.contains("script") || imp_low.contains("autorun") || imp_low.contains("webhook"),
                            "triggers": active_triggers,
                        }));
                    }
                    if let Some(s) = parsed {
                        if imp_low.contains("plex") {
                            if let Some(tok) = json_str(&s, &["authToken", "AuthToken"]) {
                                let host = json_str(&s, &["host", "Host"])
                                    .unwrap_or_else(|| "127.0.0.1".into());
                                let port = json_u16(&s, &["port", "Port"]).unwrap_or(32400);
                                cross.push(CrossSecretHint {
                                    kind: UpstreamAppKind::Plex,
                                    url: Some(format_host_port_url("http", &host, port, None)),
                                    username: None,
                                    secret_field: "token".into(),
                                    secret_value: Some(SecretString::new(tok)),
                                    discovered_from: app.id.clone(),
                                });
                            }
                        }
                    }
                }
            }
            if !hook_entries.is_empty() {
                app.metadata.insert(
                    "external_hooks".into(),
                    serde_json::Value::Array(hook_entries),
                );
            }
        }
    }

    // ScheduledTasks table: capture task cadence fingerprint for fence invalidation.
    let sched_cols = table_columns(conn, "ScheduledTasks");
    if sched_cols.contains("typename") && sched_cols.contains("interval") {
        if let Ok(mut stmt) = conn.prepare("SELECT TypeName, Interval FROM ScheduledTasks") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "type_name": r.get::<_, String>(0)?,
                    "interval": r.get::<_, i64>(1)?,
                }))
            }) {
                let tasks: Vec<Value> = rows.flatten().collect();
                if !tasks.is_empty() {
                    app.metadata
                        .insert("scheduled_tasks".into(), Value::Array(tasks));
                }
            }
        }
    }
}

fn value_to_param_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().filter_map(value_to_param_string).collect();
            (!parts.is_empty()).then(|| parts.join(","))
        }
        _ => None,
    }
}

fn extract_extra_field_entries(settings: &Value) -> Vec<(String, Value)> {
    let mut entries = Vec::new();
    for container_key in [
        "extraFields",
        "ExtraFields",
        "extraFieldData",
        "ExtraFieldData",
    ] {
        let Some(raw_extra) = settings.get(container_key) else {
            continue;
        };
        match raw_extra {
            Value::Object(map) => {
                for (k, v) in map {
                    entries.push((k.clone(), v.clone()));
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    let key = item
                        .get("name")
                        .or_else(|| item.get("Name"))
                        .or_else(|| item.get("id"))
                        .or_else(|| item.get("Id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let (Some(k), Some(v)) =
                        (key, item.get("value").or_else(|| item.get("Value")))
                    {
                        entries.push((k.to_string(), v.clone()));
                    }
                }
            }
            _ => {}
        }
    }
    entries
}

fn load_custom_cardigann_yaml(config_dir: Option<&Path>, def_name: &str) -> Option<String> {
    let dir = config_dir?;
    let trimmed = def_name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    let custom_dir = dir.join("Definitions").join("Custom");
    let candidates = [
        custom_dir.join(format!("{trimmed}.yml")),
        custom_dir.join(format!("{trimmed}.yaml")),
        custom_dir.join(trimmed),
    ];
    for path in candidates {
        if let Ok(raw) = read_file_bounded_no_symlink(&path, 128 * 1024) {
            if !raw.trim().is_empty() {
                return Some(raw.to_string());
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_servarr_indexer(
    app: &mut DiscoveredApp,
    idx_id: i64,
    name: &str,
    imp: &str,
    settings_raw: &str,
    enabled: bool,
    priority: i32,
    out: &mut HarvestOutput,
) -> Option<HarvestedIndexer> {
    let settings: Value = serde_json::from_str(settings_raw).ok()?;
    let extra_entries = extract_extra_field_entries(&settings);
    let definition_file = json_str(
        &settings,
        &[
            "definitionFile",
            "DefinitionFile",
            "definitionName",
            "DefinitionName",
            "definition",
            "Definition",
        ],
    );

    let mut base_url =
        json_str(&settings, &["baseUrl", "BaseUrl", "url", "Url"]).unwrap_or_default();
    if base_url.is_empty() {
        for (k, v) in &extra_entries {
            let kl = k.trim().to_ascii_lowercase();
            if matches!(kl.as_str(), "baseurl" | "base_url" | "url" | "sitelink") {
                if let Some(s) = value_to_param_string(v) {
                    base_url = s;
                    break;
                }
            }
        }
    }
    let api_path = json_str(&settings, &["apiPath", "ApiPath"]).unwrap_or_default();
    let full_url = if !api_path.is_empty() && !base_url.ends_with(&api_path) && !base_url.is_empty()
    {
        format!(
            "{}/{}",
            base_url.trim_end_matches('/'),
            api_path.trim_start_matches('/')
        )
    } else {
        base_url.clone()
    };

    let mut combined_hint =
        format!("{name} {imp} {}", scrub_url_secrets(&full_url)).to_ascii_lowercase();
    if let Some(ref def) = definition_file {
        combined_hint.push(' ');
        combined_hint.push_str(&def.to_ascii_lowercase());
    }
    for (k, v) in &extra_entries {
        if !is_secret_param_name(k) {
            combined_hint.push(' ');
            combined_hint.push_str(&k.to_ascii_lowercase());
            if let Some(sv) = value_to_param_string(v) {
                combined_hint.push(' ');
                combined_hint.push_str(&scrub_url_secrets(&sv).to_ascii_lowercase());
            }
        }
    }

    let (kind, preset_id, privacy, default_url, max_qph) =
        detect_native_indexer_type(&combined_hint, imp);
    let raw_effective_url = if full_url.is_empty() {
        default_url.unwrap_or_default()
    } else {
        full_url
    };
    if raw_effective_url.is_empty() {
        return None;
    }

    let mut api_key_val = json_str(&settings, &["apiKey", "ApiKey", "key", "Key"]);
    let mut api_user_val = json_str(&settings, &["apiUser", "ApiUser", "user", "User"]);
    let mut passkey_val = json_str(
        &settings,
        &[
            "passkey",
            "Passkey",
            "torrentPass",
            "torrent_pass",
            "authkey",
        ],
    );
    let mut cookie_val = json_str(&settings, &["cookie", "Cookie"]);
    let mut extra_secret_slots: BTreeMap<String, String> = BTreeMap::new();
    let mut extra_params = BTreeMap::new();

    if let Ok(parsed_url) = url::Url::parse(raw_effective_url.trim()) {
        if !parsed_url.username().is_empty() && api_user_val.is_none() {
            api_user_val = Some(parsed_url.username().to_string());
        }
        if let Some(pw) = parsed_url.password() {
            if !pw.is_empty() && passkey_val.is_none() {
                passkey_val = Some(pw.to_string());
            }
        }
        for (qk, qv) in parsed_url.query_pairs() {
            let qv_t = qv.trim();
            if qv_t.is_empty() {
                continue;
            }
            let ql = qk.trim().to_ascii_lowercase();
            if matches!(ql.as_str(), "apikey" | "api_key" | "key" | "token")
                && api_key_val.is_none()
            {
                api_key_val = Some(qv_t.to_string());
            } else if matches!(
                ql.as_str(),
                "passkey" | "torrent_pass" | "torrentpass" | "authkey"
            ) && passkey_val.is_none()
            {
                passkey_val = Some(qv_t.to_string());
            }
        }
    }

    for (k, v) in extra_entries {
        let Some(val_str) = value_to_param_string(&v) else {
            continue;
        };
        let key_trim = k.trim();
        let kl = key_trim.to_ascii_lowercase();
        if matches!(kl.as_str(), "baseurl" | "base_url" | "url" | "sitelink") {
            continue;
        }
        if matches!(kl.as_str(), "apikey" | "api_key" | "key" | "token" | "pid") {
            if api_key_val.is_none() {
                api_key_val = Some(val_str);
            } else {
                extra_secret_slots.insert(key_trim.to_string(), val_str);
            }
        } else if matches!(
            kl.as_str(),
            "apiuser" | "api_user" | "username" | "user" | "login"
        ) {
            if api_user_val.is_none() {
                api_user_val = Some(val_str);
            } else {
                extra_secret_slots.insert(key_trim.to_string(), val_str);
            }
        } else if matches!(
            kl.as_str(),
            "passkey"
                | "torrentpass"
                | "torrent_pass"
                | "authkey"
                | "rsskey"
                | "rss_key"
                | "password"
        ) {
            if passkey_val.is_none() {
                passkey_val = Some(val_str);
            } else {
                extra_secret_slots.insert(key_trim.to_string(), val_str);
            }
        } else if matches!(kl.as_str(), "cookie" | "cookies") {
            if cookie_val.is_none() {
                cookie_val = Some(val_str);
            } else {
                extra_secret_slots.insert(key_trim.to_string(), val_str);
            }
        } else if is_secret_param_name(key_trim) {
            extra_secret_slots.insert(key_trim.to_string(), val_str);
        } else {
            let safe_val = if val_str.contains("://") {
                scrub_url_secrets(&val_str)
            } else {
                val_str
            };
            extra_params.insert(key_trim.to_string(), safe_val);
        }
    }

    if let Some(ref def_file) = definition_file {
        extra_params
            .entry("definition".to_string())
            .or_insert_with(|| def_file.clone());
        if let Some(yaml) = load_custom_cardigann_yaml(app.config_dir.as_deref(), def_file) {
            extra_params
                .entry("cardigann_yaml".to_string())
                .or_insert(yaml);
        }
    }

    let effective_url = scrub_url_secrets(&raw_effective_url);
    if effective_url.is_empty() {
        return None;
    }

    let raw_host = url::Url::parse(&effective_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let tracker_domain = canonical_strict_tracker_domain(raw_host.as_deref(), kind);
    let strict_wl = raw_host.as_deref().is_some_and(is_strict_whitelist_domain)
        || tracker_domain
            .as_deref()
            .is_some_and(is_strict_whitelist_domain)
        || kind == "btn_json_rpc"
        || kind == "ptp";

    // Bounded slug guarantees `native_idx.{slug}.<field>` stays strictly <= 96 chars for Vault.
    let slug = bounded_slot_fragment(&format!("{}-{}-{idx_id}", app.id, name), 60);

    let api_key_slot = api_key_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.api_key");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} API Key"),
            "api_key",
            v,
        );
        slot
    });
    let api_user_slot = api_user_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.api_user");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} API User"),
            "api_user",
            v,
        );
        slot
    });
    let passkey_slot = passkey_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.passkey");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} Passkey"),
            "passkey",
            v,
        );
        slot
    });
    let cookie_slot = cookie_val.as_deref().map(|v| {
        let slot = format!("native_idx.{slug}.cookie");
        push_secret(
            out,
            app,
            slot.clone(),
            format!("{name} Cookie"),
            "cookie",
            v,
        );
        slot
    });
    for (field_name, secret_val) in extra_secret_slots {
        let field_slug = bounded_slot_fragment(&field_name, 20);
        let slot = format!("native_idx.{slug}.{field_slug}");
        push_secret(
            out,
            app,
            slot,
            format!("{name} {field_name}"),
            &field_slug,
            &secret_val,
        );
    }

    let cats = settings
        .get("categories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(HarvestedIndexer {
        id: format!("tx-{slug}"),
        source_app_id: app.id.clone(),
        name: name.to_string(),
        implementation: imp.to_string(),
        preset_id: preset_id.map(str::to_string),
        kind: kind.to_string(),
        url: effective_url,
        privacy: privacy.to_string(),
        enabled,
        priority,
        categories: cats,
        tracker_domain,
        strict_whitelist: strict_wl,
        max_queries_per_hour: max_qph,
        api_key_slot,
        api_user_slot,
        passkey_slot,
        cookie_slot,
        extra_params,
    })
}

fn detect_native_indexer_type(
    hint: &str,
    imp: &str,
) -> (
    &'static str,
    Option<&'static str>,
    &'static str,
    Option<String>,
    Option<u32>,
) {
    if hint.contains("broadcasthe") || hint.contains("landof.tv") || hint.contains("btn") {
        return (
            "btn_json_rpc",
            Some("btn"),
            "private",
            Some("https://api.broadcasthe.net/".into()),
            Some(150),
        );
    }
    if hint.contains("passthepopcorn") || hint.contains("ptp") {
        return (
            "ptp",
            Some("ptp"),
            "private",
            Some("https://passthepopcorn.me".into()),
            Some(150),
        );
    }
    if hint.contains("hdbits") {
        return (
            "hdbits",
            Some("hdbits"),
            "private",
            Some("https://hdbits.org".into()),
            None,
        );
    }
    if hint.contains("beyond-hd") || hint.contains("beyondhd") {
        return (
            "beyond_hd",
            Some("bhd"),
            "private",
            Some("https://beyond-hd.me".into()),
            None,
        );
    }
    if hint.contains("filelist") {
        return (
            "file_list",
            Some("filelist"),
            "private",
            Some("https://filelist.io".into()),
            None,
        );
    }
    if hint.contains("avistaz") || hint.contains("cinemaz") || hint.contains("exoticaz") {
        return ("avistaz", Some("avistaz"), "private", None, None);
    }
    if hint.contains("nyaa") {
        return (
            "nyaa",
            Some("nyaa"),
            "public",
            Some("https://nyaa.si".into()),
            None,
        );
    }
    if imp.to_ascii_lowercase().contains("newznab") {
        return ("newznab", None, "private", None, None);
    }
    ("torznab", Some("torznab-generic"), "private", None, None)
}

// ---- 2. Jackett ----

fn harvest_jackett(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["api_key".into()],
        };
        return;
    };
    let srv_cfg = dir.join("ServerConfig.json");
    if srv_cfg.exists() {
        app.config_file = Some(srv_cfg.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&srv_cfg, MAX_HARVEST_CONFIG_BYTES) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(p) = v
                    .get("Port")
                    .and_then(Value::as_u64)
                    .and_then(|n| u16::try_from(n).ok())
                {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
                if let Some(k) = v.get("APIKey").and_then(Value::as_str) {
                    push_secret(
                        out,
                        app,
                        format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60)),
                        "Jackett API Key".into(),
                        "api_key",
                        k,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                }
            }
        }
    }
    let idx_dir = dir.join("Indexers");
    if idx_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&idx_dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().is_some_and(|e| e == "json") {
                    if let Ok(raw) = read_file_bounded_no_symlink(&p, MAX_HARVEST_CONFIG_BYTES) {
                        if let Ok(arr) = serde_json::from_str::<Value>(&raw) {
                            let name = p
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("jackett")
                                .to_string();
                            let slug = bounded_slot_fragment(&format!("{}-{name}", app.id), 60);
                            let find_entry = |needle: &str| -> Option<Value> {
                                arr.as_array().and_then(|items| {
                                    items.iter().find_map(|entry| {
                                        let id_lc = entry
                                            .get("id")
                                            .and_then(Value::as_str)
                                            .map(str::to_ascii_lowercase)?;
                                        (id_lc == needle).then(|| {
                                            entry.get("value").cloned().unwrap_or(Value::Null)
                                        })
                                    })
                                })
                            };
                            let raw_url = find_entry("sitelink")
                                .and_then(|v| v.as_str().map(ToOwned::to_owned))
                                .unwrap_or_default();
                            let enabled = if let Some(v) = find_entry("disabled") {
                                !v.as_bool().unwrap_or(false)
                            } else if let Some(v) = find_entry("enabled") {
                                v.as_bool().unwrap_or(true)
                            } else {
                                true
                            };
                            let url = scrub_url_secrets(&raw_url);
                            if !url.is_empty() {
                                let (kind, preset_id, privacy, _, max_qph) =
                                    detect_native_indexer_type(
                                        &format!("{name} {url}").to_ascii_lowercase(),
                                        "Torznab",
                                    );
                                let raw_host = url::Url::parse(&url)
                                    .ok()
                                    .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
                                let tracker_domain =
                                    canonical_strict_tracker_domain(raw_host.as_deref(), kind);
                                let strict_wl =
                                    raw_host.as_deref().is_some_and(is_strict_whitelist_domain)
                                        || tracker_domain
                                            .as_deref()
                                            .is_some_and(is_strict_whitelist_domain)
                                        || kind == "btn_json_rpc"
                                        || kind == "ptp";
                                let api_key_slot = find_entry("apikey")
                                    .or_else(|| find_entry("api_key"))
                                    .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                                    .filter(|s| !s.is_empty())
                                    .map(|val| {
                                        let slot = format!("native_idx.{slug}.api_key");
                                        push_secret(
                                            out,
                                            app,
                                            slot.clone(),
                                            format!("{name} API Key"),
                                            "api_key",
                                            &val,
                                        );
                                        slot
                                    });
                                let passkey_slot = find_entry("passkey")
                                    .or_else(|| find_entry("password"))
                                    .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                                    .filter(|s| !s.is_empty())
                                    .map(|val| {
                                        let slot = format!("native_idx.{slug}.passkey");
                                        push_secret(
                                            out,
                                            app,
                                            slot.clone(),
                                            format!("{name} Passkey"),
                                            "passkey",
                                            &val,
                                        );
                                        slot
                                    });
                                let cookie_slot = find_entry("cookie")
                                    .or_else(|| find_entry("cookies"))
                                    .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                                    .filter(|s| !s.is_empty())
                                    .map(|val| {
                                        let slot = format!("native_idx.{slug}.cookie");
                                        push_secret(
                                            out,
                                            app,
                                            slot.clone(),
                                            format!("{name} Cookie"),
                                            "cookie",
                                            &val,
                                        );
                                        slot
                                    });
                                out.ecosystem.indexers.push(HarvestedIndexer {
                                    id: format!("tx-{slug}"),
                                    source_app_id: app.id.clone(),
                                    name,
                                    implementation: "Jackett".into(),
                                    preset_id: preset_id.map(str::to_string),
                                    kind: kind.to_string(),
                                    url,
                                    privacy: privacy.to_string(),
                                    enabled,
                                    priority: 25,
                                    categories: Vec::new(),
                                    tracker_domain,
                                    strict_whitelist: strict_wl,
                                    max_queries_per_hour: max_qph,
                                    api_key_slot,
                                    api_user_slot: None,
                                    passkey_slot,
                                    cookie_slot,
                                    extra_params: BTreeMap::new(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---- 3. Bazarr ----

fn harvest_bazarr(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg_yaml = [dir.join("config/config.yaml"), dir.join("config.yaml")]
        .into_iter()
        .find(|p| p.exists());
    let Some(cfg_path) = cfg_yaml else {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
        return;
    };
    app.config_file = Some(cfg_path.clone());
    let Ok(raw) = read_file_bounded_no_symlink(&cfg_path, MAX_HARVEST_CONFIG_BYTES) else {
        return;
    };

    let mut languages = std::collections::BTreeSet::new();
    // Simple indented key/section scanner for Bazarr config.yaml
    let mut section = String::new();
    let mut sonarr_ip: Option<String> = None;
    let mut sonarr_port: Option<u16> = None;
    let mut sonarr_key: Option<String> = None;
    let mut radarr_ip: Option<String> = None;
    let mut radarr_port: Option<u16> = None;
    let mut radarr_key: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        if indent == 0 && trimmed.ends_with(':') {
            section = trimmed.trim_end_matches(':').to_ascii_lowercase();
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if val.is_empty() {
                continue;
            }
            match (section.as_str(), key.as_str()) {
                ("general", "port") => {
                    if let Ok(p) = val.parse::<u16>() {
                        app.port = Some(p);
                        if app.url.is_none() {
                            app.url = Some(format!("http://127.0.0.1:{p}"));
                        }
                    }
                }
                ("auth", "apikey") => {
                    push_secret(
                        out,
                        app,
                        format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60)),
                        "Bazarr API Key".into(),
                        "api_key",
                        &val,
                    );
                }
                ("opensubtitlescom" | "opensubtitles", "apikey") => {
                    push_secret(
                        out,
                        app,
                        "media.opensubtitles_api_key".into(),
                        "OpenSubtitles API Key".into(),
                        "opensubtitles_api_key",
                        &val,
                    );
                }
                ("opensubtitlescom" | "opensubtitles", "password") => {
                    push_secret(
                        out,
                        app,
                        "media.opensubtitles_password".into(),
                        "OpenSubtitles Password".into(),
                        "opensubtitles_password",
                        &val,
                    );
                }
                ("sonarr", "ip") => sonarr_ip = Some(val),
                ("sonarr", "port") => sonarr_port = val.parse().ok(),
                ("sonarr", "apikey") => sonarr_key = Some(val),
                ("radarr", "ip") => radarr_ip = Some(val),
                ("radarr", "port") => radarr_port = val.parse().ok(),
                ("radarr", "apikey") => radarr_key = Some(val),
                _ => {}
            }
        } else if let Some(lang) = trimmed.strip_prefix("- ") {
            if section.contains("language") {
                let l = lang.trim().trim_matches('"').trim_matches('\'').to_string();
                if (2..=5).contains(&l.len()) {
                    languages.insert(l.clone());
                    if !out.ecosystem.subtitle_languages.contains(&l) {
                        out.ecosystem.subtitle_languages.push(l);
                    }
                }
            }
        }
    }

    if !languages.is_empty() {
        app.metadata.insert(
            "subtitle_languages_count".into(),
            Value::from(languages.len()),
        );
    }
    if let Some(k) = sonarr_key {
        cross.push(CrossSecretHint {
            kind: UpstreamAppKind::Sonarr,
            url: Some(format_host_port_url(
                "http",
                sonarr_ip.as_deref().unwrap_or("127.0.0.1"),
                sonarr_port.unwrap_or(8989),
                None,
            )),
            username: None,
            secret_field: "api_key".into(),
            secret_value: Some(SecretString::new(k)),
            discovered_from: app.id.clone(),
        });
    }
    if let Some(k) = radarr_key {
        cross.push(CrossSecretHint {
            kind: UpstreamAppKind::Radarr,
            url: Some(format_host_port_url(
                "http",
                radarr_ip.as_deref().unwrap_or("127.0.0.1"),
                radarr_port.unwrap_or(7878),
                None,
            )),
            username: None,
            secret_field: "api_key".into(),
            secret_value: Some(SecretString::new(k)),
            discovered_from: app.id.clone(),
        });
    }
    app.auth_status = if app.vault_slots.is_empty() {
        AuthHarvestStatus::NoAuthRequired
    } else {
        AuthHarvestStatus::HarvestedFromConfig
    };
}

// ---- 4. qBittorrent ----

fn harvest_qbittorrent(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".into()],
        };
        return;
    };
    let candidates = [
        dir.join("qBittorrent/qBittorrent.conf"),
        dir.join("qBittorrent.conf"),
        dir.join("config/qBittorrent.conf"),
    ];
    if let Some(conf) = candidates.into_iter().find(|p| p.exists()) {
        app.config_file = Some(conf.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&conf, MAX_HARVEST_CONFIG_BYTES) {
            for line in raw.lines() {
                let t = line.trim();
                if let Some((k, v)) = t.split_once('=') {
                    let key = k.trim();
                    let val = v.trim();
                    match key {
                        "WebUI\\Port" | "WebUIPort" => {
                            if let Ok(p) = val.parse::<u16>() {
                                app.port = Some(p);
                                if app.url.is_none() {
                                    app.url = Some(format!("http://127.0.0.1:{p}"));
                                }
                            }
                        }
                        "WebUI\\Username" if !val.is_empty() => {
                            app.username = Some(val.to_string());
                        }
                        "Downloads\\SavePath" | "Session\\DefaultSavePath" if !val.is_empty() => {
                            let pb = PathBuf::from(val);
                            if !app.download_dirs.contains(&pb) {
                                app.download_dirs.push(pb);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let cats_candidates = [
        dir.join("qBittorrent/categories.json"),
        dir.join("categories.json"),
    ];
    if let Some(cats_path) = cats_candidates.into_iter().find(|p| p.exists()) {
        if let Ok(raw) = read_file_bounded_no_symlink(&cats_path, MAX_HARVEST_CONFIG_BYTES) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                for v in map.values() {
                    if let Some(sp) = v.get("save_path").and_then(Value::as_str) {
                        if !sp.trim().is_empty() {
                            let pb = PathBuf::from(sp);
                            if !app.download_dirs.contains(&pb) {
                                app.download_dirs.push(pb);
                            }
                        }
                    }
                }
            }
        }
    }

    for bt_dir in [dir.join("qBittorrent/BT_backup"), dir.join("BT_backup")] {
        if bt_dir.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&bt_dir) {
                let count = rd
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "torrent"))
                    .count();
                out.ecosystem.qbittorrent_backup_torrents += count;
                app.metadata
                    .insert("bt_backup_torrents".into(), Value::from(count));
            }
        }
    }

    // qBittorrent hashes its password with PBKDF2 in qBittorrent.conf; plaintext comes via cross-enrichment or user prompt
    if app.vault_slots.is_empty() {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".into()],
        };
    }
}

// ---- 5. Transmission ----

fn harvest_transmission(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg = [dir.join("settings.json"), dir.join("config/settings.json")]
        .into_iter()
        .find(|p| p.exists());
    let Some(cfg_path) = cfg else {
        return;
    };
    app.config_file = Some(cfg_path.clone());
    if let Ok(raw) = read_file_bounded_no_symlink(&cfg_path, MAX_HARVEST_CONFIG_BYTES) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(p) = v
                .get("rpc-port")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
            {
                app.port = Some(p);
                if app.url.is_none() {
                    app.url = Some(format!("http://127.0.0.1:{p}"));
                }
            }
            if let Some(dd) = v.get("download-dir").and_then(Value::as_str) {
                let pb = PathBuf::from(dd);
                if !app.download_dirs.contains(&pb) {
                    app.download_dirs.push(pb);
                }
            }
            if let Some(u) = v.get("rpc-username").and_then(Value::as_str) {
                if !u.is_empty() {
                    app.username = Some(u.to_string());
                }
            }
            let auth_req = v
                .get("rpc-authentication-required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(pw) = v.get("rpc-password").and_then(Value::as_str) {
                // Transmission hashes passwords starting with '{' once started; plaintext doesn't start with '{'
                if !pw.is_empty() && !pw.starts_with('{') {
                    let tr_slot = if app.id == "transmission" {
                        "clients.transmission.password".into()
                    } else {
                        format!(
                            "clients.transmission.{}.password",
                            bounded_slot_fragment(&app.id, 50)
                        )
                    };
                    push_secret(
                        out,
                        app,
                        tr_slot,
                        "Transmission RPC Password".into(),
                        "password",
                        pw,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                } else if auth_req {
                    app.auth_status = AuthHarvestStatus::NeedsManualSecret {
                        missing_fields: vec!["password".into()],
                    };
                }
            } else if !auth_req {
                app.auth_status = AuthHarvestStatus::NoAuthRequired;
            }
        }
    }
}

// ---- 6. SABnzbd ----

fn push_usenet_provider_password(
    out: &mut HarvestOutput,
    app: &mut DiscoveredApp,
    host: &str,
    plaintext: &str,
) -> Option<String> {
    let trimmed = plaintext.trim();
    if trimmed.is_empty() {
        return None;
    }
    let slot = format!("usenet.{}.password", bounded_slot_fragment(host, 60));
    if let Some(existing) = out.secrets.iter().find(|s| s.vault_key == slot) {
        if existing.value.expose_secret() != trimmed {
            out.warnings.push(
                "Usenet provider password reference rejected due to sanitized host slot collision ([redacted]); no credential mixup performed."
                    .to_string(),
            );
            return None;
        }
        if !app.vault_slots.contains(&slot) {
            app.vault_slots.push(slot.clone());
        }
        return Some(slot);
    }
    push_secret(
        out,
        app,
        slot.clone(),
        format!("Usenet ({host}) Password"),
        "password",
        trimmed,
    );
    Some(slot)
}

/// SABnzbd quotes empty values and those with characters such as `#`.
fn unquote_ini(value: &str) -> &str {
    ["\"\"\"", "'''", "\"", "'"]
        .into_iter()
        .find_map(|q| value.strip_prefix(q)?.strip_suffix(q))
        .unwrap_or(value)
}

fn harvest_sabnzbd(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let ini = [dir.join("sabnzbd.ini"), dir.join("config/sabnzbd.ini")]
        .into_iter()
        .find(|p| p.exists());
    let Some(ini_path) = ini else {
        return;
    };
    app.config_file = Some(ini_path.clone());
    let Ok(raw) = read_file_bounded_no_symlink(&ini_path, MAX_HARVEST_CONFIG_BYTES) else {
        return;
    };

    let mut section = String::new();
    let mut sub_section = String::new();
    let mut srv_host: Option<String> = None;
    let mut srv_port: u16 = 563;
    let mut srv_ssl = true;
    let mut srv_user: Option<String> = None;
    let mut srv_pass: Option<String> = None;
    let mut srv_conns: u16 = 8;
    let mut srv_prio: i32 = 0;
    let mut srv_ret: Option<u32> = None;
    let mut srv_enabled = true;
    let mut saw_obsolete_auth = false;
    let mut harvested_providers = 0usize;

    let flush_server = |srv_name: &str,
                        host: &mut Option<String>,
                        port: &mut u16,
                        ssl: &mut bool,
                        user: &mut Option<String>,
                        pass: &mut Option<String>,
                        conns: &mut u16,
                        prio: &mut i32,
                        ret: &mut Option<u32>,
                        enabled: &mut bool,
                        harvested_providers: &mut usize,
                        app: &mut DiscoveredApp,
                        out: &mut HarvestOutput| {
        if let Some(h) = host.take() {
            if *enabled && !h.is_empty() {
                let slot = pass
                    .take()
                    .and_then(|pw| push_usenet_provider_password(out, app, &h, &pw));
                out.ecosystem.usenet_servers.push(HarvestedUsenetServer {
                    source_app_id: app.id.clone(),
                    name: srv_name.to_string(),
                    host: h,
                    port: *port,
                    tls: *ssl,
                    username: user.take(),
                    connections: *conns,
                    priority: *prio,
                    retention_days: ret.take(),
                    password_slot: slot,
                });
                *harvested_providers += 1;
            }
        }
        *port = 563;
        *ssl = true;
        *user = None;
        *pass = None;
        *conns = 8;
        *prio = 0;
        *ret = None;
        *enabled = true;
    };

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with("[[") && t.ends_with("]]") {
            if section == "servers" && !sub_section.is_empty() {
                flush_server(
                    &sub_section,
                    &mut srv_host,
                    &mut srv_port,
                    &mut srv_ssl,
                    &mut srv_user,
                    &mut srv_pass,
                    &mut srv_conns,
                    &mut srv_prio,
                    &mut srv_ret,
                    &mut srv_enabled,
                    &mut harvested_providers,
                    app,
                    out,
                );
            }
            sub_section = t.trim_start_matches('[').trim_end_matches(']').to_string();
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            if section == "servers" && !sub_section.is_empty() {
                flush_server(
                    &sub_section,
                    &mut srv_host,
                    &mut srv_port,
                    &mut srv_ssl,
                    &mut srv_user,
                    &mut srv_pass,
                    &mut srv_conns,
                    &mut srv_prio,
                    &mut srv_ret,
                    &mut srv_enabled,
                    &mut harvested_providers,
                    app,
                    out,
                );
            }
            section = t.trim_matches(['[', ']']).to_ascii_lowercase();
            sub_section.clear();
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote_ini(v.trim());
        if section == "misc" {
            match key.as_str() {
                "port" => {
                    if let Ok(p) = val.parse::<u16>() {
                        app.port = Some(p);
                        if app.url.is_none() {
                            app.url = Some(format!("http://127.0.0.1:{p}"));
                        }
                    }
                }
                "url_base" if !val.is_empty() => {
                    app.url_base = Some(format!("/{}", val.trim_matches('/')));
                }
                "api_key" if !val.is_empty() => {
                    saw_obsolete_auth = true;
                }
                "complete_dir" | "download_dir" if !val.is_empty() => {
                    let pb = PathBuf::from(val);
                    if !app.download_dirs.contains(&pb) {
                        app.download_dirs.push(pb);
                    }
                }
                _ => {}
            }
        } else if section == "servers" && !sub_section.is_empty() {
            match key.as_str() {
                "host" => srv_host = Some(val.to_string()),
                "port" => srv_port = val.parse().unwrap_or(563),
                "ssl" => srv_ssl = val == "1" || val.eq_ignore_ascii_case("true"),
                "username" if !val.is_empty() => srv_user = Some(val.to_string()),
                "password" if !val.is_empty() => srv_pass = Some(val.to_string()),
                "connections" => srv_conns = val.parse().unwrap_or(8),
                "priority" => srv_prio = val.parse().unwrap_or(0),
                "retention" => srv_ret = val.parse().ok(),
                "enable" => srv_enabled = val != "0" && !val.eq_ignore_ascii_case("false"),
                _ => {}
            }
        }
    }
    if section == "servers" && !sub_section.is_empty() {
        flush_server(
            &sub_section,
            &mut srv_host,
            &mut srv_port,
            &mut srv_ssl,
            &mut srv_user,
            &mut srv_pass,
            &mut srv_conns,
            &mut srv_prio,
            &mut srv_ret,
            &mut srv_enabled,
            &mut harvested_providers,
            app,
            out,
        );
    }
    if saw_obsolete_auth && harvested_providers == 0 {
        out.warnings.push(format!(
            "{} ({}) has downloader API key configured but no enabled usenet providers; obsolete downloader credentials were not harvested",
            app.kind.display_name(),
            app.id
        ));
    }
    app.auth_status = if app.vault_slots.is_empty() {
        AuthHarvestStatus::NoAuthRequired
    } else {
        AuthHarvestStatus::HarvestedFromConfig
    };
}

// ---- 7. NZBGet ----

fn harvest_nzbget(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let conf = [dir.join("nzbget.conf"), dir.join("config/nzbget.conf")]
        .into_iter()
        .find(|p| p.exists());
    let Some(conf_path) = conf else {
        return;
    };
    app.config_file = Some(conf_path.clone());
    let Ok(raw) = read_file_bounded_no_symlink(&conf_path, MAX_HARVEST_CONFIG_BYTES) else {
        return;
    };

    #[derive(Default)]
    struct NzbSrv {
        name: Option<String>,
        host: Option<String>,
        port: Option<u16>,
        tls: Option<bool>,
        user: Option<String>,
        pass: Option<String>,
        conns: Option<u16>,
        level: Option<i32>,
        retention: Option<u32>,
        active: Option<bool>,
    }
    let mut servers: BTreeMap<String, NzbSrv> = BTreeMap::new();
    let mut saw_obsolete_auth = false;
    let mut harvested_providers = 0usize;

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "ControlPort" => {
                if let Ok(p) = val.parse::<u16>() {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
            }
            "ControlUsername" | "ControlPassword" if !val.is_empty() => {
                saw_obsolete_auth = true;
            }
            "DestDir" if !val.is_empty() => {
                let pb = PathBuf::from(val);
                if !app.download_dirs.contains(&pb) {
                    app.download_dirs.push(pb);
                }
            }
            _ if key.starts_with("Server") => {
                if let Some((prefix, prop)) = key.split_once('.') {
                    let entry = servers.entry(prefix.to_string()).or_default();
                    match prop {
                        "Name" if !val.is_empty() => entry.name = Some(val.to_string()),
                        "Host" if !val.is_empty() => entry.host = Some(val.to_string()),
                        "Port" => entry.port = val.parse().ok(),
                        "Encryption" => {
                            entry.tls = Some(val.eq_ignore_ascii_case("yes") || val == "1")
                        }
                        "Username" if !val.is_empty() => entry.user = Some(val.to_string()),
                        "Password" if !val.is_empty() => entry.pass = Some(val.to_string()),
                        "Connections" => entry.conns = val.parse().ok(),
                        "Level" => entry.level = val.parse().ok(),
                        "Retention" => entry.retention = val.parse().ok(),
                        "Active" => {
                            entry.active = Some(!val.eq_ignore_ascii_case("no") && val != "0")
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    for (prefix, srv) in servers {
        if srv.active == Some(false) {
            continue;
        }
        let Some(host) = srv.host else {
            continue;
        };
        let slot = srv
            .pass
            .and_then(|pw| push_usenet_provider_password(out, app, &host, &pw));
        let eff_tls = srv.tls.unwrap_or_else(|| srv.port == Some(563));
        let eff_port = srv.port.unwrap_or(if eff_tls { 563 } else { 119 });
        out.ecosystem.usenet_servers.push(HarvestedUsenetServer {
            source_app_id: app.id.clone(),
            name: srv.name.unwrap_or(prefix),
            host,
            port: eff_port,
            tls: eff_tls,
            username: srv.user,
            connections: srv.conns.unwrap_or(8),
            priority: srv.level.unwrap_or(0),
            retention_days: srv.retention,
            password_slot: slot,
        });
        harvested_providers += 1;
    }
    if saw_obsolete_auth && harvested_providers == 0 {
        out.warnings.push(format!(
            "{} ({}) has control credentials configured but no enabled usenet providers; obsolete downloader credentials were not harvested",
            app.kind.display_name(),
            app.id
        ));
    }
    app.auth_status = if app.vault_slots.is_empty() {
        AuthHarvestStatus::NoAuthRequired
    } else {
        AuthHarvestStatus::HarvestedFromConfig
    };
}

// ---- 8. Plex ----

fn harvest_plex(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["token".into()],
        };
        return;
    };
    let candidates = [
        dir.join("Preferences.xml"),
        dir.join("Library/Application Support/Plex Media Server/Preferences.xml"),
        dir.join("Plex Media Server/Preferences.xml"),
    ];
    let Some(pref) = candidates.into_iter().find(|p| p.exists()) else {
        return;
    };
    app.config_file = Some(pref.clone());
    let Ok(raw) = read_file_bounded_no_symlink(&pref, MAX_HARVEST_CONFIG_BYTES) else {
        return;
    };
    let mut reader = quick_xml::Reader::from_str(&raw);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Empty(e)) | Ok(quick_xml::events::Event::Start(e))
                if e.name().as_ref() == b"Preferences" =>
            {
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_string();
                    let v = xml_attr(&attr);
                    match k.as_str() {
                        "PlexOnlineToken" if !v.trim().is_empty() => {
                            let plex_slot = if app.id == "plex" {
                                "plex.token".into()
                            } else {
                                format!("plex.{}.token", bounded_slot_fragment(&app.id, 50))
                            };
                            push_secret(
                                out,
                                app,
                                plex_slot,
                                "Plex X-Plex-Token".into(),
                                "token",
                                &v,
                            );
                            app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                        }
                        "FriendlyName" if !v.trim().is_empty() => {
                            app.name = v;
                        }
                        "ManualPortMappingPort" => {
                            if let Ok(p) = v.parse::<u16>() {
                                if app.port.is_none() {
                                    app.port = Some(p);
                                    if app.url.is_none() {
                                        app.url = Some(format!("http://127.0.0.1:{p}"));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if app.url.is_none() {
        app.port = Some(32400);
        app.url = Some("http://127.0.0.1:32400".into());
    }
    if app.vault_slots.is_empty() && matches!(app.auth_status, AuthHarvestStatus::NoAuthRequired) {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["token".into()],
        };
    }
}

// ---- 9. Jellyfin ----

fn harvest_jellyfin(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let net_xml = [dir.join("config/network.xml"), dir.join("network.xml")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(np) = net_xml {
        app.config_file = Some(np.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&np, MAX_HARVEST_CONFIG_BYTES) {
            if let Some(p) = extract_xml_tag(&raw, "InternalHttpPort")
                .or_else(|| extract_xml_tag(&raw, "HttpServerPortNumber"))
                .and_then(|s| s.parse::<u16>().ok())
            {
                app.port = Some(p);
                if app.url.is_none() {
                    app.url = Some(format!("http://127.0.0.1:{p}"));
                }
            }
            if let Some(bu) = extract_xml_tag(&raw, "BaseUrl") {
                app.url_base = Some(format!("/{}", bu.trim_matches('/')));
            }
        }
    }
    let db_path = [dir.join("data/jellyfin.db"), dir.join("jellyfin.db")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(dp) = db_path {
        app.db_file = Some(dp.clone());
        match open_sqlite_snapshot_with_warning(&dp) {
            Ok(Some((_tmp, conn, warn_msg))) => {
                if let Some(w) = warn_msg {
                    out.warnings.push(format!("{} DB snapshot: {w}", app.name));
                }
                if let Ok(tok) = conn.query_row(
                    "SELECT AccessToken FROM ApiKeys ORDER BY DateCreated DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                ) {
                    let jf_slot = if app.id == "jellyfin" {
                        "jellyfin.api_key".into()
                    } else {
                        format!("jellyfin.{}.api_key", bounded_slot_fragment(&app.id, 50))
                    };
                    push_secret(
                        out,
                        app,
                        jf_slot,
                        "Jellyfin API Key".into(),
                        "api_key",
                        &tok,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromDb;
                }
            }
            Ok(None) => {}
            Err(e) => out.warnings.push(format!("{} DB snapshot: {e}", app.name)),
        }
    }
    if app.vault_slots.is_empty() {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

// ---- 10. Overseerr / Jellyseerr / Seerr ----

fn harvest_seerr(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let settings = [dir.join("settings.json"), dir.join("config/settings.json")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(sp) = settings {
        app.config_file = Some(sp.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&sp, MAX_HARVEST_CONFIG_BYTES) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(ak) = v.pointer("/main/apiKey").and_then(Value::as_str) {
                    push_secret(
                        out,
                        app,
                        format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60)),
                        format!("{} API Key", app.name),
                        "api_key",
                        ak,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
                }
                if let Some(arr) = v.get("sonarr").and_then(Value::as_array) {
                    for s in arr {
                        if let Some(ak) = s.get("apiKey").and_then(Value::as_str) {
                            let host = s
                                .get("hostname")
                                .and_then(Value::as_str)
                                .unwrap_or("127.0.0.1");
                            let port = s.get("port").and_then(Value::as_u64).unwrap_or(8989);
                            cross.push(CrossSecretHint {
                                kind: UpstreamAppKind::Sonarr,
                                url: Some(format_host_port_url(
                                    "http",
                                    host,
                                    u16::try_from(port).unwrap_or(8989),
                                    None,
                                )),
                                username: None,
                                secret_field: "api_key".into(),
                                secret_value: Some(SecretString::new(ak.to_string())),
                                discovered_from: app.id.clone(),
                            });
                        }
                    }
                }
                if let Some(arr) = v.get("radarr").and_then(Value::as_array) {
                    for s in arr {
                        if let Some(ak) = s.get("apiKey").and_then(Value::as_str) {
                            let host = s
                                .get("hostname")
                                .and_then(Value::as_str)
                                .unwrap_or("127.0.0.1");
                            let port = s.get("port").and_then(Value::as_u64).unwrap_or(7878);
                            cross.push(CrossSecretHint {
                                kind: UpstreamAppKind::Radarr,
                                url: Some(format_host_port_url(
                                    "http",
                                    host,
                                    u16::try_from(port).unwrap_or(7878),
                                    None,
                                )),
                                username: None,
                                secret_field: "api_key".into(),
                                secret_value: Some(SecretString::new(ak.to_string())),
                                discovered_from: app.id.clone(),
                            });
                        }
                    }
                }
            }
        }
    }
    let db_path = [dir.join("db/db.sqlite3"), dir.join("db.sqlite3")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(dp) = db_path {
        app.db_file = Some(dp.clone());
        match open_sqlite_snapshot_with_warning(&dp) {
            Ok(Some((_tmp, conn, warn_msg))) => {
                if let Some(w) = warn_msg {
                    out.warnings.push(format!("{} DB snapshot: {w}", app.name));
                }
                if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM media_request", [], |r| {
                    r.get::<_, i64>(0)
                }) {
                    app.metadata
                        .insert("db_requests_count".into(), Value::from(cnt));
                }
                if let Ok(pending_cnt) = conn.query_row(
                    "SELECT COUNT(*) FROM media_request WHERE status = 1",
                    [],
                    |r| r.get::<_, i64>(0),
                ) {
                    out.ecosystem.seerr_pending_requests +=
                        usize::try_from(pending_cnt).unwrap_or(0);
                }
                if matches!(
                    app.kind,
                    UpstreamAppKind::Overseerr
                        | UpstreamAppKind::Jellyseerr
                        | UpstreamAppKind::Seerr
                ) {
                    request_preview::attach_request_preview(app, &conn, out);
                }
            }
            Ok(None) => {}
            Err(e) => {
                if matches!(
                    app.kind,
                    UpstreamAppKind::Overseerr
                        | UpstreamAppKind::Jellyseerr
                        | UpstreamAppKind::Seerr
                ) {
                    out.warnings.push(format!(
                        "{} ({}) request preview unavailable: database snapshot failed",
                        app.kind.display_name(),
                        app.id
                    ));
                    out.ecosystem
                        .request_previews
                        .push(request_preview::unavailable_preview(app));
                } else {
                    out.warnings.push(format!("{} DB snapshot: {e}", app.name));
                }
            }
        }
    }
}

// ---- 11. autobrr ----

fn harvest_autobrr(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg_toml = [dir.join("config.toml"), dir.join("config/config.toml")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(cp) = cfg_toml {
        app.config_file = Some(cp.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&cp, MAX_HARVEST_CONFIG_BYTES) {
            if let Ok(val) = toml::from_str::<toml::Value>(&raw) {
                if let Some(p) = val
                    .get("port")
                    .and_then(|v| v.as_integer())
                    .and_then(|n| u16::try_from(n).ok())
                {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
            }
        }
    }

    let db_path = [dir.join("autobrr.db"), dir.join("config/autobrr.db")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(dp) = db_path {
        app.db_file = Some(dp.clone());
        match open_sqlite_snapshot_with_warning(&dp) {
            Ok(Some((_tmp, conn, warn_msg))) => {
                if let Some(w) = warn_msg {
                    out.warnings.push(format!("{} DB snapshot: {w}", app.name));
                }
                let cols = table_columns(&conn, "irc_network");
                if cols.contains("id") && cols.contains("name") && cols.contains("server") {
                    let pass_expr = if cols.contains("pass") {
                        "pass"
                    } else {
                        "NULL"
                    };
                    let mech_expr = if cols.contains("auth_mechanism") {
                        "auth_mechanism"
                    } else {
                        "NULL"
                    };
                    let account_expr = if cols.contains("auth_account") {
                        "auth_account"
                    } else {
                        "NULL"
                    };
                    let auth_pw_expr = if cols.contains("auth_password") {
                        "auth_password"
                    } else {
                        "NULL"
                    };
                    let port_expr = if cols.contains("port") {
                        "COALESCE(port, 6697)"
                    } else {
                        "6697"
                    };
                    let tls_expr = if cols.contains("tls") {
                        "COALESCE(tls, 1)"
                    } else {
                        "1"
                    };
                    let nick_expr = if cols.contains("nick") {
                        "COALESCE(nick, '')"
                    } else {
                        "''"
                    };
                    let enabled_expr = if cols.contains("enabled") {
                        "COALESCE(enabled, 1)"
                    } else {
                        "1"
                    };
                    let sql = format!(
                    "SELECT id, name, server, {port_expr}, {tls_expr}, {nick_expr}, {pass_expr}, {mech_expr}, {account_expr}, {auth_pw_expr}, {enabled_expr} FROM irc_network"
                );
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, i64>(4).unwrap_or(1) != 0,
                                r.get::<_, String>(5)?,
                                r.get::<_, Option<String>>(6)?,
                                r.get::<_, Option<String>>(7)?,
                                r.get::<_, Option<String>>(8)?,
                                r.get::<_, Option<String>>(9)?,
                                r.get::<_, i64>(10).unwrap_or(1) != 0,
                            ))
                        }) {
                            for (
                                net_id,
                                name,
                                server,
                                port,
                                tls,
                                nick,
                                pass,
                                auth_mechanism,
                                auth_account,
                                auth_password,
                                enabled,
                            ) in rows.flatten()
                            {
                                let mut channels = Vec::new();
                                if let Ok(mut cstmt) = conn.prepare(
                                "SELECT name FROM irc_channel WHERE network_id = ?1 AND enabled = 1",
                            ) {
                                if let Ok(crows) =
                                    cstmt.query_map([net_id], |r| r.get::<_, String>(0))
                                {
                                    channels.extend(crows.flatten());
                                }
                            }
                                let slug = bounded_slot_fragment(&name, 60);
                                let mech = auth_mechanism
                                    .as_deref()
                                    .unwrap_or("")
                                    .trim()
                                    .to_ascii_lowercase();
                                let clean_pass = pass
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|p| !p.is_empty())
                                    .map(ToOwned::to_owned);
                                let clean_auth_pw = auth_password
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|p| !p.is_empty())
                                    .map(ToOwned::to_owned);
                                let sasl_username = auth_account
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned);

                                let (nickserv_secret, sasl_secret) = if mech.contains("sasl") {
                                    let sasl = clean_auth_pw.clone().or_else(|| clean_pass.clone());
                                    let nickserv = match (&clean_auth_pw, &clean_pass) {
                                        (Some(a), Some(p)) if a != p => Some(p.clone()),
                                        _ => None,
                                    };
                                    (nickserv, sasl)
                                } else {
                                    let nickserv = clean_auth_pw.or(clean_pass);
                                    (nickserv, None)
                                };

                                let nickserv_slot = nickserv_secret.as_deref().map(|p| {
                                    let k = format!("racer.{slug}.nickserv_password");
                                    push_secret(
                                        out,
                                        app,
                                        k.clone(),
                                        format!("IRC ({name}) NickServ Password"),
                                        "nickserv_password",
                                        p,
                                    );
                                    k
                                });
                                let sasl_slot = sasl_secret.as_deref().map(|p| {
                                    let k = format!("racer.{slug}.sasl_password");
                                    push_secret(
                                        out,
                                        app,
                                        k.clone(),
                                        format!("IRC ({name}) SASL Password"),
                                        "sasl_password",
                                        p,
                                    );
                                    k
                                });
                                out.ecosystem.irc_networks.push(HarvestedIrcNetwork {
                                    source_app_id: app.id.clone(),
                                    name,
                                    server,
                                    port: u16::try_from(port).unwrap_or(6697),
                                    tls,
                                    nick,
                                    sasl_username,
                                    channels,
                                    enabled,
                                    nickserv_password_slot: nickserv_slot,
                                    sasl_password_slot: sasl_slot,
                                });
                                app.auth_status = AuthHarvestStatus::HarvestedFromDb;
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => out.warnings.push(format!("{} DB snapshot: {e}", app.name)),
        }
    }
    if app.auth_status != AuthHarvestStatus::HarvestedFromDb {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

// ---- 12. cross-seed (Safe Static Parser — NEVER Executed) ----

fn harvest_crossseed(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let cfg_js = [dir.join("config.js"), dir.join("config/config.js")]
        .into_iter()
        .find(|p| p.exists());
    let Some(js_path) = cfg_js else {
        return;
    };
    app.config_file = Some(js_path.clone());
    let Ok(raw) = read_file_bounded_no_symlink(&js_path, MAX_HARVEST_CONFIG_BYTES) else {
        return;
    };
    let raw = strip_js_comments(&raw);

    let mut link_dir_strings = Vec::new();
    for p in extract_js_string_array(&raw, "linkDirs") {
        let pb = PathBuf::from(&p);
        link_dir_strings.push(p);
        if !out.ecosystem.cross_seed_link_dirs.contains(&pb) {
            out.ecosystem.cross_seed_link_dirs.push(pb.clone());
        }
        if !app.root_folders.contains(&pb) {
            app.root_folders.push(pb);
        }
    }
    if !link_dir_strings.is_empty() {
        app.metadata
            .insert("link_dirs".into(), serde_json::json!(link_dir_strings));
    }
    for p in extract_js_string_array(&raw, "dataDirs") {
        let pb = PathBuf::from(&p);
        if !out.ecosystem.cross_seed_data_dirs.contains(&pb) {
            out.ecosystem.cross_seed_data_dirs.push(pb.clone());
        }
        if !app.download_dirs.contains(&pb) {
            app.download_dirs.push(pb);
        }
    }
    if let Some(od) = extract_js_string_prop(&raw, "outputDir") {
        app.metadata
            .insert("output_dir".into(), serde_json::json!(&od));
        out.ecosystem.cross_seed_output_dir = Some(PathBuf::from(od));
    }
    if let Some(api_key) = extract_js_string_prop(&raw, "apiKey") {
        let slot = format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60));
        push_secret(
            out,
            app,
            slot,
            "cross-seed API Key".into(),
            "api_key",
            &api_key,
        );
        app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
    } else {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

fn cached_js_prop_regex(key: &str) -> Option<Regex> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, Option<Regex>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(re) = guard.get(key) {
        return re.clone();
    }
    if guard.len() >= 128 {
        guard.clear();
    }
    let pat = format!(r#"(?m)\b{}\s*:\s*["']([^"']+)["']"#, regex::escape(key));
    let compiled = Regex::new(&pat).ok();
    guard.insert(key.to_string(), compiled.clone());
    compiled
}

fn cached_js_array_regex(key: &str) -> Option<Regex> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, Option<Regex>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(re) = guard.get(key) {
        return re.clone();
    }
    if guard.len() >= 128 {
        guard.clear();
    }
    let pat = format!(r#"(?s)\b{}\s*:\s*\[(.*?)\]"#, regex::escape(key));
    let compiled = Regex::new(&pat).ok();
    guard.insert(key.to_string(), compiled.clone());
    compiled
}

fn extract_js_string_prop(js: &str, key: &str) -> Option<String> {
    let re = cached_js_prop_regex(key)?;
    re.captures(js)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_js_string_array(js: &str, key: &str) -> Vec<String> {
    let Some(re) = cached_js_array_regex(key) else {
        return Vec::new();
    };
    let Some(body) = re.captures(js).and_then(|c| c.get(1)).map(|m| m.as_str()) else {
        return Vec::new();
    };
    static STR_RE: OnceLock<Regex> = OnceLock::new();
    let str_re = STR_RE.get_or_init(|| Regex::new(r#"["']([^"']+)["']"#).expect("valid regex"));
    str_re
        .captures_iter(body)
        .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

// ---- 13. Recyclarr ----

fn harvest_recyclarr(
    app: &mut DiscoveredApp,
    _out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let yml = [dir.join("recyclarr.yml"), dir.join("config/recyclarr.yml")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(yp) = yml {
        app.config_file = Some(yp.clone());
        if let Ok(raw) = read_file_bounded_no_symlink(&yp, MAX_HARVEST_CONFIG_BYTES) {
            let mut active_kind: Option<UpstreamAppKind> = None;
            let mut cur_url: Option<String> = None;
            for line in raw.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                let indent = line.chars().take_while(|c| *c == ' ').count();
                if indent == 0 {
                    if t.starts_with("sonarr:") {
                        active_kind = Some(UpstreamAppKind::Sonarr);
                    } else if t.starts_with("radarr:") {
                        active_kind = Some(UpstreamAppKind::Radarr);
                    }
                }
                if let Some((k, v)) = t.split_once(':') {
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    match k.trim() {
                        "base_url" if !val.is_empty() => cur_url = Some(val.to_string()),
                        "api_key" if !val.is_empty() && !val.starts_with('!') => {
                            if let Some(kind) = active_kind {
                                cross.push(CrossSecretHint {
                                    kind,
                                    url: cur_url.clone(),
                                    username: None,
                                    secret_field: "api_key".into(),
                                    secret_value: Some(SecretString::new(val.to_string())),
                                    discovered_from: app.id.clone(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    app.auth_status = AuthHarvestStatus::NoAuthRequired;
}

// ---- 14. Kapowarr ----

fn harvest_kapowarr(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let dp = [dir.join("Kapowarr.db"), dir.join("db/Kapowarr.db")]
        .into_iter()
        .find(|p| p.exists());
    if let Some(db_path) = dp {
        app.db_file = Some(db_path.clone());
        match open_sqlite_snapshot_with_warning(&db_path) {
            Ok(Some((_tmp, conn, warn_msg))) => {
                if let Some(w) = warn_msg {
                    out.warnings.push(format!("{} DB snapshot: {w}", app.name));
                }
                if let Ok(ak) =
                    conn.query_row("SELECT value FROM config WHERE key = 'api_key'", [], |r| {
                        r.get::<_, String>(0)
                    })
                {
                    let slot = format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60));
                    push_secret(
                        out,
                        app,
                        slot,
                        format!("{} API Key", app.name),
                        "api_key",
                        &ak,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromDb;
                }
                if let Ok(mut stmt) = conn.prepare("SELECT folder FROM root_folders") {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                        for f in rows.flatten() {
                            let pb = PathBuf::from(f);
                            if !app.root_folders.contains(&pb) {
                                app.root_folders.push(pb);
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => out.warnings.push(format!("{} DB snapshot: {e}", app.name)),
        }
    }
}

// ---- 15. Maintainerr ----

fn harvest_maintainerr(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let dp = [
        dir.join("maintainerr.sqlite"),
        dir.join("data/maintainerr.sqlite"),
    ]
    .into_iter()
    .find(|p| p.exists());
    if let Some(db_path) = dp {
        app.db_file = Some(db_path.clone());
        match open_sqlite_snapshot_with_warning(&db_path) {
            Ok(Some((_tmp, conn, warn_msg))) => {
                if let Some(w) = warn_msg {
                    out.warnings.push(format!("{} DB snapshot: {w}", app.name));
                }
                if let Ok(ak) = conn.query_row("SELECT apikey FROM settings LIMIT 1", [], |r| {
                    r.get::<_, String>(0)
                }) {
                    let slot = format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60));
                    push_secret(
                        out,
                        app,
                        slot,
                        format!("{} API Key", app.name),
                        "api_key",
                        &ak,
                    );
                    app.auth_status = AuthHarvestStatus::HarvestedFromDb;
                }
                let rg_cols = table_columns(&conn, "rule_group");
                if rg_cols.contains("name") {
                    let active_expr = if rg_cols.contains("isactive") {
                        "isActive"
                    } else {
                        "1"
                    };
                    let type_expr = ["mediatype", "type"]
                        .into_iter()
                        .find(|c| rg_cols.contains(*c))
                        .unwrap_or("NULL");
                    let days_expr = ["minunwatchedays", "deleteafterdays", "days"]
                        .into_iter()
                        .find(|c| rg_cols.contains(*c))
                        .unwrap_or("NULL");
                    let sql = format!(
                        "SELECT name, {active_expr}, {type_expr}, {days_expr} FROM rule_group"
                    );
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            let name: String = r.get(0)?;
                            let enabled = r.get::<_, i64>(1).unwrap_or(1) != 0;
                            let media_type = r
                                .get::<_, Option<String>>(2)
                                .ok()
                                .flatten()
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "unknown".into());
                            let min_days = r
                                .get::<_, Option<i64>>(3)
                                .ok()
                                .flatten()
                                .and_then(|d| u32::try_from(d).ok());
                            Ok((name, enabled, media_type, min_days))
                        }) {
                            for (name, enabled, media_type, min_unwatched_days) in rows.flatten() {
                                out.ecosystem.retention_rules.push(HarvestedRetentionRule {
                                    source_app_id: app.id.clone(),
                                    name,
                                    media_type,
                                    min_unwatched_days,
                                    enabled,
                                });
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => out.warnings.push(format!("{} DB snapshot: {e}", app.name)),
        }
    }
    if app.vault_slots.is_empty() {
        app.auth_status = AuthHarvestStatus::NoAuthRequired;
    }
}

// ---- 16. Tautulli ----

fn harvest_tautulli(
    app: &mut DiscoveredApp,
    out: &mut HarvestOutput,
    cross: &mut Vec<CrossSecretHint>,
) {
    let Some(dir) = app.config_dir.clone() else {
        return;
    };
    let ini = [dir.join("config.ini"), dir.join("config/config.ini")]
        .into_iter()
        .find(|p| p.exists());
    let Some(ini_path) = ini else {
        return;
    };
    app.config_file = Some(ini_path.clone());
    let Ok(raw) = read_file_bounded_no_symlink(&ini_path, MAX_HARVEST_CONFIG_BYTES) else {
        return;
    };

    let mut pms_ip: Option<String> = None;
    let mut pms_port: u16 = 32400;
    let mut pms_token: Option<String> = None;

    for line in raw.lines() {
        let t = line.trim();
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "api_key" => {
                let slot = format!("arr_sync.{}.api_key", bounded_slot_fragment(&app.id, 60));
                push_secret(
                    out,
                    app,
                    slot,
                    format!("{} API Key", app.name),
                    "api_key",
                    val,
                );
                app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
            }
            "http_port" => {
                if let Ok(p) = val.parse::<u16>() {
                    app.port = Some(p);
                    if app.url.is_none() {
                        app.url = Some(format!("http://127.0.0.1:{p}"));
                    }
                }
            }
            "http_root" => app.url_base = Some(format!("/{}", val.trim_matches('/'))),
            "pms_ip" => pms_ip = Some(val.to_string()),
            "pms_port" => pms_port = val.parse().unwrap_or(32400),
            "pms_token" => pms_token = Some(val.to_string()),
            _ => {}
        }
    }

    if let Some(tok) = pms_token {
        cross.push(CrossSecretHint {
            kind: UpstreamAppKind::Plex,
            url: Some(format_host_port_url(
                "http",
                pms_ip.as_deref().unwrap_or("127.0.0.1"),
                pms_port,
                None,
            )),
            username: None,
            secret_field: "token".into(),
            secret_value: Some(SecretString::new(tok)),
            discovered_from: app.id.clone(),
        });
    }
}

// ---- Cross-Enrichment ----

fn url_host_port(raw: &str) -> (Option<String>, Option<u16>) {
    url::Url::parse(raw.trim())
        .ok()
        .map(|u| {
            (
                u.host_str().map(str::to_ascii_lowercase),
                u.port_or_known_default(),
            )
        })
        .unwrap_or((None, None))
}

fn find_matching_app_idx(apps: &[DiscoveredApp], hint: &CrossSecretHint) -> Option<usize> {
    let same_kind: Vec<usize> = apps
        .iter()
        .enumerate()
        .filter(|(_, a)| a.kind == hint.kind)
        .map(|(i, _)| i)
        .collect();
    if same_kind.is_empty() {
        return None;
    }
    if let Some(ref hint_url) = hint.url {
        let (hint_host, hint_port) = url_host_port(hint_url);
        if let Some(exact) = same_kind.iter().copied().find(|&idx| {
            let a = &apps[idx];
            let port_match = match (a.port, hint_port) {
                (Some(p1), Some(p2)) => p1 == p2,
                _ => false,
            };
            let host_match = a
                .url
                .as_deref()
                .map(url_host_port)
                .and_then(|(h, _)| h)
                .zip(hint_host.as_ref())
                .is_some_and(|(h1, h2)| h1 == *h2);
            port_match && (host_match || hint_host.is_none())
        }) {
            return Some(exact);
        }
        if let Some(by_port) = same_kind
            .iter()
            .copied()
            .find(|&idx| matches!((apps[idx].port, hint_port), (Some(p1), Some(p2)) if p1 == p2))
        {
            return Some(by_port);
        }
        // Only fall back to an app whose port doesn't conflict with hint_port.
        if let Some(non_conflicting) =
            same_kind
                .iter()
                .copied()
                .find(|&idx| match (apps[idx].port, hint_port) {
                    (Some(p1), Some(p2)) => p1 == p2,
                    _ => true,
                })
        {
            return Some(non_conflicting);
        }
        return None;
    }
    Some(same_kind[0])
}

fn apply_cross_enrichment(
    apps: &mut [DiscoveredApp],
    synthesized: &mut Vec<DiscoveredApp>,
    hints: &[CrossSecretHint],
    out: &mut HarvestOutput,
) {
    for hint in hints {
        if matches!(
            hint.kind,
            UpstreamAppKind::Sabnzbd
                | UpstreamAppKind::Nzbget
                | UpstreamAppKind::Sonarr
                | UpstreamAppKind::Radarr
        ) {
            continue;
        }
        let clean_hint_url = hint
            .url
            .as_deref()
            .map(scrub_url_secrets)
            .filter(|s| !s.is_empty());
        if let Some(idx) = find_matching_app_idx(apps, hint) {
            let target = &mut apps[idx];
            if !target.sources.contains(&DiscoverySource::CrossEnriched) {
                target.sources.push(DiscoverySource::CrossEnriched);
            }
            if target.url.is_none() {
                target.url = clean_hint_url.clone();
            } else if let Some(ref cu) = clean_hint_url {
                if !target.candidate_urls.contains(cu) && target.url.as_deref() != Some(cu.as_str())
                {
                    target.candidate_urls.push(cu.clone());
                }
            }
            if target.username.is_none() {
                target.username = hint.username.clone();
            }
            if let Some(ref sv) = hint.secret_value {
                if let Some(slot) = canonical_slot_for(hint.kind, &target.id, &hint.secret_field) {
                    push_secret(
                        out,
                        target,
                        slot,
                        format!("{} {}", target.name, hint.secret_field),
                        &hint.secret_field,
                        sv.expose_secret(),
                    );
                    target.auth_status = AuthHarvestStatus::HarvestedFromDb;
                }
            }
        } else if !synthesized.iter().any(|a| {
            a.kind == hint.kind
                && match (
                    a.port,
                    clean_hint_url.as_deref().and_then(|u| url_host_port(u).1),
                ) {
                    (Some(p1), Some(p2)) => p1 == p2,
                    _ => true,
                }
        }) {
            let port = clean_hint_url
                .as_deref()
                .and_then(|u| url::Url::parse(u).ok())
                .and_then(|u| u.port_or_known_default());
            let same_kind_count = apps
                .iter()
                .chain(synthesized.iter())
                .filter(|a| a.kind == hint.kind)
                .count();
            let id = if same_kind_count == 0 {
                hint.kind.as_str().to_string()
            } else if let Some(p) = port {
                format!("{}-{p}", hint.kind.as_str())
            } else {
                format!("{}-{}", hint.kind.as_str(), same_kind_count + 1)
            };
            let mut app = DiscoveredApp {
                id,
                kind: hint.kind,
                name: hint.kind.display_name().to_string(),
                family: hint.kind.family(),
                sources: vec![DiscoverySource::CrossEnriched],
                url: clean_hint_url.clone(),
                candidate_urls: clean_hint_url.into_iter().collect(),
                url_base: None,
                port,
                reachable: false,
                container_id: None,
                container_name: None,
                container_image: None,
                container_running: None,
                compose_file: None,
                compose_service: None,
                unraid_template: None,
                config_dir: None,
                config_file: None,
                db_file: None,
                mounts: Vec::new(),
                root_folders: Vec::new(),
                download_dirs: Vec::new(),
                username: hint.username.clone(),
                vault_slots: Vec::new(),
                auth_status: AuthHarvestStatus::HarvestedFromDb,
                recommended_modules: hint.kind.recommended_modules().to_vec(),
                notes: vec![format!("Synthesized via {}", hint.discovered_from)],
                metadata: BTreeMap::new(),
            };
            if let Some(ref sv) = hint.secret_value {
                if let Some(slot) = canonical_slot_for(hint.kind, &app.id, &hint.secret_field) {
                    let label = format!("{} {}", app.name, hint.secret_field);
                    push_secret(
                        out,
                        &mut app,
                        slot,
                        label,
                        &hint.secret_field,
                        sv.expose_secret(),
                    );
                }
            }
            synthesized.push(app);
        }
    }
}

fn canonical_slot_for(kind: UpstreamAppKind, app_id: &str, field: &str) -> Option<String> {
    match (kind, field) {
        (
            UpstreamAppKind::Sabnzbd
            | UpstreamAppKind::Nzbget
            | UpstreamAppKind::Sonarr
            | UpstreamAppKind::Radarr,
            _,
        ) => None,
        (UpstreamAppKind::Plex, "token") => Some("plex.token".into()),
        (UpstreamAppKind::Qbittorrent, "password") => {
            if app_id == "qbittorrent" {
                Some("clients.qbittorrent.password".into())
            } else {
                Some(format!(
                    "clients.qbittorrent.{}.password",
                    bounded_slot_fragment(app_id, 50)
                ))
            }
        }
        (UpstreamAppKind::Transmission, "password") => Some("clients.transmission.password".into()),
        _ => Some(format!(
            "arr_sync.{}.{}",
            bounded_slot_fragment(app_id, 55),
            bounded_slot_fragment(field, 20)
        )),
    }
}

fn json_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn json_u16(v: &Value, keys: &[&str]) -> Option<u16> {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(Value::as_u64) {
            if let Ok(p) = u16::try_from(n) {
                return Some(p);
            }
        }
    }
    None
}

fn harvest_dispatcharr_local(app: &mut DiscoveredApp, out: &mut HarvestOutput) {
    // Check optional local `.env` / `config.json` in Dispatcharr config_dir for an API token or
    // credentials; full M3U/channel/group/EPG import is executed via `harvest_dispatcharr_api`.
    let mut harvested_any = false;
    if let Some(ref cfg_dir) = app.config_dir.clone() {
        let env_path = cfg_dir.join(".env");
        if let Ok(raw) = read_file_bounded_no_symlink(&env_path, 256 * 1024) {
            for line in raw.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let key = k.trim();
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    if val.is_empty() {
                        continue;
                    }
                    if key.eq_ignore_ascii_case("DISPATCHARR_API_TOKEN")
                        || key.eq_ignore_ascii_case("DISPATCHARR_TOKEN")
                    {
                        let slot = format!(
                            "dispatcharr.{}.bearer_token",
                            bounded_slot_fragment(&app.id, 60)
                        );
                        push_secret(
                            out,
                            app,
                            slot,
                            format!("{} API Token", app.name),
                            "bearer_token",
                            val,
                        );
                        harvested_any = true;
                    }
                }
            }
        }
    }

    if harvested_any {
        app.auth_status = AuthHarvestStatus::HarvestedFromConfig;
    } else if matches!(app.auth_status, AuthHarvestStatus::NoAuthRequired) {
        app.auth_status = AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".to_string()],
        };
    }
    app.notes.push(
        "Use Dispatcharr API harvester (/api/accounts/token/, /api/m3u/accounts/, /api/channels/groups/, /api/channels/channels/, /api/epg/sources/) to import sources, channels, and EPG into Monarr Live TV."
            .to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_sqlite_snapshot_online_backup_clean_under_concurrent_wal_writer() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("live_upstream.db");

        {
            let writer_init = Connection::open(&db_path).unwrap();
            writer_init
                .execute_batch(
                    "PRAGMA journal_mode = WAL;
                     PRAGMA synchronous = NORMAL;
                     CREATE TABLE items (id INTEGER PRIMARY KEY, val TEXT NOT NULL);
                     INSERT INTO items (val) VALUES ('seed-1'), ('seed-2');",
                )
                .unwrap();
        }

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_w = std::sync::Arc::clone(&stop);
        let db_for_writer = db_path.clone();
        let writer = std::thread::spawn(move || {
            let conn = Connection::open(&db_for_writer).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let mut i = 0usize;
            while !stop_w.load(std::sync::atomic::Ordering::Relaxed) && i < 200 {
                let tx = conn.unchecked_transaction().unwrap();
                for j in 0..10 {
                    tx.execute(
                        "INSERT INTO items (val) VALUES (?1)",
                        [format!("batch-{i}-{j}")],
                    )
                    .unwrap();
                }
                tx.commit().unwrap();
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });

        // Give writer a brief head start so -wal / -shm are active concurrently.
        std::thread::sleep(std::time::Duration::from_millis(15));

        let (snap_tmp, snap_conn, warning) = open_sqlite_snapshot_with_warning(&db_path)
            .unwrap()
            .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();

        assert!(
            warning.is_none(),
            "expected online Backup::new without degraded fallback warning, got {warning:?}"
        );
        let qc: String = snap_conn
            .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(qc, "ok");
        let count: i64 = snap_conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert!(count >= 2);
        // Snapshot must remain strictly read-only.
        assert!(snap_conn
            .execute("INSERT INTO items (val) VALUES ('mutate')", [])
            .is_err());
        drop(snap_conn);
        drop(snap_tmp);
    }

    #[test]
    fn strict_whitelist_domains_reexported_from_monarr_core() {
        assert_eq!(
            STRICT_WHITELIST_TRACKER_DOMAINS,
            monarr_core::STRICT_WHITELIST_TRACKER_DOMAINS
        );
        assert!(is_strict_whitelist_domain("tracker.broadcasthe.net."));
        assert!(is_strict_whitelist_domain("landof.tv:443"));
        assert!(is_strict_whitelist_domain("please.passthepopcorn.me"));
        assert!(!is_strict_whitelist_domain("evil-landof.tv"));
    }

    #[cfg(unix)]
    #[test]
    fn open_sqlite_snapshot_readonly_wal_fallback_runs_quick_check_and_warns() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let rw_dir = dir.path().join("rw");
        let ro_dir = dir.path().join("ro");
        std::fs::create_dir_all(&rw_dir).unwrap();
        std::fs::create_dir_all(&ro_dir).unwrap();

        let rw_db = rw_dir.join("app.db");
        let writer = Connection::open(&rw_db).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 CREATE TABLE cfg (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO cfg VALUES ('api_key', 'from-wal');",
            )
            .unwrap();

        // Snapshot .db and -wal (WITHOUT -shm) into ro_dir while writer holds WAL open, then make ro_dir 0555
        // to simulate a Docker `:ro` bind mount where SQLite cannot create `-shm` during read-only Backup::new.
        let ro_db = ro_dir.join("app.db");
        std::fs::copy(&rw_db, &ro_db).unwrap();
        std::fs::copy(
            sqlite_sidecar_path(&rw_db, "-wal"),
            sqlite_sidecar_path(&ro_db, "-wal"),
        )
        .unwrap();
        drop(writer);

        std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(
            sqlite_sidecar_path(&ro_db, "-wal"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let res = open_sqlite_snapshot_with_warning(&ro_db);

        // Restore writable permissions so TempDir cleanup always succeeds even on failure.
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&ro_db, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::set_permissions(
            sqlite_sidecar_path(&ro_db, "-wal"),
            std::fs::Permissions::from_mode(0o644),
        );

        let (_tmp, conn, warn_opt) = res.unwrap().unwrap();
        assert!(
            warn_opt
                .as_deref()
                .unwrap_or("")
                .contains("degraded SQLite file-copy snapshot"),
            "expected explicit degraded snapshot warning, got {warn_opt:?}"
        );
        let val: String = conn
            .query_row("SELECT v FROM cfg WHERE k = 'api_key'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(val, "from-wal");
    }

    #[test]
    fn degraded_snapshot_headroom_check_rejects_insufficient_free_space() {
        let tmp = TempDir::new().unwrap();
        let info = monarr_storage::StorageEngine::disk_space(tmp.path());
        if info.total_space_bytes > 0 {
            let err = ensure_snapshot_disk_headroom(tmp.path(), info.free_space_bytes)
                .expect_err("must reject when free space lacks safety margin");
            assert!(matches!(err, MonarrError::Storage(_)));
        }
        if info.free_space_bytes > SNAPSHOT_HEADROOM_MARGIN_BYTES + 4096 {
            ensure_snapshot_disk_headroom(tmp.path(), 4096).unwrap();
        }
    }

    fn make_test_app(
        id: &str,
        kind: UpstreamAppKind,
        config_dir: Option<PathBuf>,
    ) -> DiscoveredApp {
        DiscoveredApp {
            id: id.to_string(),
            kind,
            name: kind.display_name().to_string(),
            family: kind.family(),
            sources: vec![DiscoverySource::LocalFilesystem],
            url: None,
            candidate_urls: Vec::new(),
            url_base: None,
            port: None,
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir,
            config_file: None,
            db_file: None,
            mounts: Vec::new(),
            root_folders: Vec::new(),
            download_dirs: Vec::new(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: kind.recommended_modules().to_vec(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn sabnzbd_values_lose_only_their_quotes() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("sabnzbd.ini"),
            "[servers]\n\
             [[open]]\nhost = news.open.example\nusername = \"\"\npassword = \"\"\n\
             [[paid]]\nhost = news.paid.example\nusername = me\npassword = \"p#1, 'x'\"\n",
        )
        .unwrap();
        let dir = Some(tmp.path().to_path_buf());
        let mut apps = vec![make_test_app("sabnzbd", UpstreamAppKind::Sabnzbd, dir)];
        let out = harvest_all_apps(&mut apps);
        let [open, paid] = out.ecosystem.usenet_servers.as_slice() else {
            panic!("{:?}", out.ecosystem.usenet_servers);
        };
        assert_eq!((&open.username, &open.password_slot), (&None, &None));
        assert_eq!(paid.username.as_deref(), Some("me"));
        let [password] = out.secrets.as_slice() else {
            panic!("one password expected");
        };
        assert_eq!(password.value.expose_secret(), "p#1, 'x'");
    }

    #[test]
    fn mixed_offline_provider_vs_downloader_credentials_and_no_reharvest_on_replay() {
        let tmp = TempDir::new().unwrap();

        let sab_dir = tmp.path().join("sabnzbd");
        std::fs::create_dir_all(&sab_dir).unwrap();
        std::fs::write(
            sab_dir.join("sabnzbd.ini"),
            "[misc]\n\
             port = 8081\n\
             api_key = sab-raw-api-key-123\n\
             [servers]\n\
             [[news.alpha.example]]\n\
             host = news.alpha.example\n\
             port = 563\n\
             ssl = 1\n\
             username = nntp-user-1\n\
             password = nntp-pass-1\n\
             connections = 20\n\
             priority = 1\n\
             retention = 3000\n\
             enable = 1\n\
             [[news.disabled.example]]\n\
             host = news.disabled.example\n\
             username = disabled-user\n\
             password = disabled-pass\n\
             enable = 0\n",
        )
        .unwrap();

        let nzb_dir = tmp.path().join("nzbget");
        std::fs::create_dir_all(&nzb_dir).unwrap();
        std::fs::write(
            nzb_dir.join("nzbget.conf"),
            "ControlPort=6789\n\
             ControlUsername=nzbget-admin\n\
             ControlPassword=nzbget-raw-pass\n\
             Server1.Name=BetaUsenet\n\
             Server1.Host=news.beta.example\n\
             Server1.Port=563\n\
             Server1.Encryption=yes\n\
             Server1.Username=nntp-user-2\n\
             Server1.Password=nntp-pass-2\n\
             Server1.Connections=15\n\
             Server1.Level=2\n\
             Server1.Retention=4000\n\
             Server1.Active=yes\n",
        )
        .unwrap();

        let sonarr_dir = tmp.path().join("sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        let sonarr_db = sonarr_dir.join("sonarr.db");
        {
            let conn = Connection::open(&sonarr_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE DownloadClients (Id INTEGER PRIMARY KEY, Enable INTEGER, Name TEXT, Implementation TEXT, Settings TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO DownloadClients (Id, Enable, Name, Implementation, Settings) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    1,
                    1,
                    "SAB",
                    "Sabnzbd",
                    r#"{"host":"127.0.0.1","port":8081,"apiKey":"sonarr-sab-key","username":"sonarr-sab-user","password":"sonarr-sab-pw","tvCategory":"tv"}"#,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO DownloadClients (Id, Enable, Name, Implementation, Settings) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    2,
                    1,
                    "NZBGet",
                    "Nzbget",
                    r#"{"host":"127.0.0.1","port":6789,"username":"sonarr-nzb-user","password":"sonarr-nzb-pw","tvCategory":"tv"}"#,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO DownloadClients (Id, Enable, Name, Implementation, Settings) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    3,
                    1,
                    "qBittorrent",
                    "QBittorrent",
                    r#"{"host":"127.0.0.1","port":8080,"username":"qbit-user","password":"qbit-pass","tvCategory":"tv-sonarr"}"#,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO DownloadClients (Id, Enable, Name, Implementation, Settings) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    4,
                    1,
                    "Transmission",
                    "Transmission",
                    r#"{"host":"127.0.0.1","port":9091,"username":"tr-user","password":"tr-pass","tvCategory":"tv-tr"}"#,
                ],
            )
            .unwrap();
        }

        let mut apps = vec![
            make_test_app("sabnzbd", UpstreamAppKind::Sabnzbd, Some(sab_dir)),
            make_test_app("nzbget", UpstreamAppKind::Nzbget, Some(nzb_dir)),
            make_test_app("sonarr", UpstreamAppKind::Sonarr, Some(sonarr_dir)),
        ];

        let first = harvest_all_apps(&mut apps);

        // Obsolete downloader login credentials must never be harvested or retained.
        for forbidden in [
            "sab-raw-api-key-123",
            "nzbget-raw-pass",
            "sonarr-sab-key",
            "sonarr-sab-pw",
            "sonarr-nzb-pw",
        ] {
            assert!(
                !first
                    .secrets
                    .iter()
                    .any(|s| s.value.expose_secret() == forbidden),
                "obsolete downloader secret leaked into harvested secrets"
            );
        }
        assert!(
            !first.secrets.iter().any(|s| {
                s.vault_key.starts_with("arr_sync.sabnzbd")
                    || s.vault_key.starts_with("clients.sabnzbd")
                    || s.vault_key.starts_with("clients.nzbget")
                    || s.vault_key.starts_with("arr_sync.nzbget")
            }),
            "unexpected downloader slot generated for SABnzbd/NZBGet: {:?}",
            first
                .secrets
                .iter()
                .map(|s| &s.vault_key)
                .collect::<Vec<_>>()
        );

        let nzb_app = apps
            .iter()
            .find(|a| a.kind == UpstreamAppKind::Nzbget)
            .unwrap();
        assert_eq!(nzb_app.username, None);

        // Valid NNTP provider credentials and attributes are preserved.
        assert_eq!(first.ecosystem.usenet_servers.len(), 2);
        let alpha = first
            .ecosystem
            .usenet_servers
            .iter()
            .find(|s| s.host == "news.alpha.example")
            .unwrap();
        assert_eq!(alpha.username.as_deref(), Some("nntp-user-1"));
        assert_eq!(alpha.priority, 1);
        assert_eq!(
            alpha.password_slot.as_deref(),
            Some("usenet.news.alpha.example.password")
        );

        let beta = first
            .ecosystem
            .usenet_servers
            .iter()
            .find(|s| s.host == "news.beta.example")
            .unwrap();
        assert_eq!(beta.username.as_deref(), Some("nntp-user-2"));
        assert_eq!(beta.priority, 2);
        assert_eq!(
            beta.password_slot.as_deref(),
            Some("usenet.news.beta.example.password")
        );

        // Legitimate qBittorrent/Transmission routes are preserved; Sabnzbd/Nzbget DownloadClients have no credential slots.
        let sab_dc = first
            .ecosystem
            .download_clients
            .iter()
            .find(|c| c.kind == UpstreamAppKind::Sabnzbd)
            .unwrap();
        assert_eq!(sab_dc.username, None);
        assert_eq!(sab_dc.password_slot, None);
        assert_eq!(sab_dc.api_key_slot, None);

        let nzb_dc = first
            .ecosystem
            .download_clients
            .iter()
            .find(|c| c.kind == UpstreamAppKind::Nzbget)
            .unwrap();
        assert_eq!(nzb_dc.username, None);
        assert_eq!(nzb_dc.password_slot, None);
        assert_eq!(nzb_dc.api_key_slot, None);

        let qbit_dc = first
            .ecosystem
            .download_clients
            .iter()
            .find(|c| c.kind == UpstreamAppKind::Qbittorrent)
            .unwrap();
        assert_eq!(qbit_dc.username.as_deref(), Some("qbit-user"));
        assert_eq!(
            qbit_dc.password_slot.as_deref(),
            Some("clients.qbittorrent.password")
        );

        let tr_dc = first
            .ecosystem
            .download_clients
            .iter()
            .find(|c| c.kind == UpstreamAppKind::Transmission)
            .unwrap();
        assert_eq!(tr_dc.username.as_deref(), Some("tr-user"));
        assert_eq!(
            tr_dc.password_slot.as_deref(),
            Some("clients.transmission.password")
        );

        // Replay: no re-harvest of obsolete credentials, no duplicate slots or false collision warnings.
        let replay = harvest_all_apps(&mut apps);
        assert!(
            replay.warnings.is_empty(),
            "unexpected warnings on replay: {:?}",
            replay.warnings
        );
        assert_eq!(replay.ecosystem.usenet_servers.len(), 2);
        assert_eq!(replay.secrets.len(), first.secrets.len());
        let sab_app = apps
            .iter()
            .find(|a| a.kind == UpstreamAppKind::Sabnzbd)
            .unwrap();
        assert_eq!(
            sab_app.vault_slots,
            vec!["usenet.news.alpha.example.password".to_string()]
        );
    }

    #[test]
    fn usenet_host_slot_collision_rejects_different_password_with_redacted_warning() {
        let tmp = TempDir::new().unwrap();

        let sab_dir = tmp.path().join("sab");
        std::fs::create_dir_all(&sab_dir).unwrap();
        std::fs::write(
            sab_dir.join("sabnzbd.ini"),
            "[servers]\n\
             [[Primary]]\n\
             host = news+1.example.com\n\
             username = user-one\n\
             password = provider-secret-one\n\
             enable = 1\n",
        )
        .unwrap();

        let nzb_dir = tmp.path().join("nzb");
        std::fs::create_dir_all(&nzb_dir).unwrap();
        std::fs::write(
            nzb_dir.join("nzbget.conf"),
            "Server1.Name=Secondary\n\
             Server1.Host=news/1.example.com\n\
             Server1.Username=user-two\n\
             Server1.Password=provider-secret-two\n\
             Server1.Active=yes\n",
        )
        .unwrap();

        let mut apps = vec![
            make_test_app("sabnzbd", UpstreamAppKind::Sabnzbd, Some(sab_dir)),
            make_test_app("nzbget", UpstreamAppKind::Nzbget, Some(nzb_dir)),
        ];

        let out = harvest_all_apps(&mut apps);
        assert_eq!(out.ecosystem.usenet_servers.len(), 2);
        assert_eq!(
            out.ecosystem.usenet_servers[0].password_slot.as_deref(),
            Some("usenet.news-1.example.com.password")
        );
        assert_eq!(out.ecosystem.usenet_servers[1].password_slot, None);
        assert!(!out
            .secrets
            .iter()
            .any(|s| s.value.expose_secret() == "provider-secret-two"));
        assert!(out
            .warnings
            .iter()
            .any(|w| w.contains("sanitized host slot collision") && w.contains("[redacted]")));
        for w in &out.warnings {
            assert!(!w.contains("provider-secret-one"));
            assert!(!w.contains("provider-secret-two"));
        }
    }

    #[test]
    fn obsolete_downloader_auth_without_providers_emits_redacted_warning() {
        let tmp = TempDir::new().unwrap();

        let sab_dir = tmp.path().join("sab");
        std::fs::create_dir_all(&sab_dir).unwrap();
        std::fs::write(
            sab_dir.join("sabnzbd.ini"),
            "[misc]\napi_key = raw-sab-secret\n",
        )
        .unwrap();

        let nzb_dir = tmp.path().join("nzb");
        std::fs::create_dir_all(&nzb_dir).unwrap();
        std::fs::write(
            nzb_dir.join("nzbget.conf"),
            "ControlUsername=ctrluser\nControlPassword=ctrlpass\n",
        )
        .unwrap();

        let mut apps = vec![
            make_test_app("sabnzbd", UpstreamAppKind::Sabnzbd, Some(sab_dir)),
            make_test_app("nzbget", UpstreamAppKind::Nzbget, Some(nzb_dir)),
        ];

        let out = harvest_all_apps(&mut apps);
        assert!(out.secrets.is_empty());
        assert!(apps.iter().all(|a| a.vault_slots.is_empty()));
        assert_eq!(out.warnings.len(), 2);
        for w in &out.warnings {
            assert!(w.contains("no enabled usenet providers"));
            assert!(!w.contains("raw-sab-secret"));
            assert!(!w.contains("ctrluser"));
            assert!(!w.contains("ctrlpass"));
        }
    }

    #[test]
    fn retired_sonarr_radarr_aliased_ids_forbid_outgoing_arr_sync_and_cross_compat_override() {
        let tmp = TempDir::new().unwrap();

        // Aliased Sonarr ("tv-arr") with direct config.xml key + historical catalog DB
        let sonarr_dir = tmp.path().join("tv-arr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>8989</Port><ApiKey>direct_sonarr_compat_key</ApiKey><InstanceName>TV Arr</InstanceName></Config>",
        )
        .unwrap();
        {
            let conn = Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE Series (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE QualityProfiles (Id INTEGER PRIMARY KEY, Name TEXT);
                 INSERT INTO Series VALUES (1, 'Show A'), (2, 'Show B');
                 INSERT INTO QualityProfiles VALUES (1, 'HD-1080p');",
            )
            .unwrap();
        }

        // Aliased Radarr ("movie-arr") without config.xml ApiKey (must NOT get implicit web compat key)
        let radarr_dir = tmp.path().join("movie-arr");
        std::fs::create_dir_all(&radarr_dir).unwrap();
        std::fs::write(
            radarr_dir.join("config.xml"),
            "<Config><Port>7878</Port><InstanceName>Movie Arr</InstanceName></Config>",
        )
        .unwrap();
        {
            let conn = Connection::open(radarr_dir.join("radarr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE Movies (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE QualityProfiles (Id INTEGER PRIMARY KEY, Name TEXT);
                 INSERT INTO Movies VALUES (1, 'Film A');
                 INSERT INTO QualityProfiles VALUES (1, 'Bluray-1080p');",
            )
            .unwrap();
        }

        // Non-retired Prowlarr ("idx-hub") with Applications pointing to Sonarr, Radarr, and Lidarr
        let prowlarr_dir = tmp.path().join("idx-hub");
        std::fs::create_dir_all(&prowlarr_dir).unwrap();
        std::fs::write(
            prowlarr_dir.join("config.xml"),
            "<Config><Port>9696</Port><ApiKey>prowlarr_hub_key</ApiKey><InstanceName>Prowlarr</InstanceName></Config>",
        )
        .unwrap();
        {
            let conn = Connection::open(prowlarr_dir.join("prowlarr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE Applications (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, SyncLevel TEXT);
                 INSERT INTO Applications VALUES
                    (1, 'TV Arr', 'Sonarr', '{\"baseUrl\":\"http://127.0.0.1:8989\",\"apiKey\":\"prowlarr_override_sonarr_key\"}', 'fullSync'),
                    (2, 'Movie Arr', 'Radarr', '{\"baseUrl\":\"http://127.0.0.1:7878\",\"apiKey\":\"prowlarr_implicit_radarr_key\"}', 'fullSync'),
                    (3, 'Music Arr', 'Lidarr', '{\"baseUrl\":\"http://127.0.0.1:8686\",\"apiKey\":\"prowlarr_lidarr_key\"}', 'fullSync');",
            )
            .unwrap();
        }

        // Bazarr ("sub-arr") with Sonarr/Radarr cross-hints
        let bazarr_dir = tmp.path().join("sub-arr");
        std::fs::create_dir_all(&bazarr_dir).unwrap();
        std::fs::write(
            bazarr_dir.join("config.yaml"),
            "auth:\n  apikey: bazarr_sub_key\nsonarr:\n  ip: 127.0.0.1\n  port: 8989\n  apikey: bazarr_override_sonarr_key\nradarr:\n  ip: 127.0.0.1\n  port: 7878\n  apikey: bazarr_implicit_radarr_key\n",
        )
        .unwrap();

        // Recyclarr ("sync-cfg") with Sonarr/Radarr cross-hints
        let recyclarr_dir = tmp.path().join("sync-cfg");
        std::fs::create_dir_all(&recyclarr_dir).unwrap();
        std::fs::write(
            recyclarr_dir.join("recyclarr.yml"),
            "sonarr:\n  main:\n    base_url: http://127.0.0.1:8989\n    api_key: recyclarr_override_sonarr_key\nradarr:\n  main:\n    base_url: http://127.0.0.1:7878\n    api_key: recyclarr_implicit_radarr_key\n",
        )
        .unwrap();

        let mut apps = vec![
            make_test_app("tv-arr", UpstreamAppKind::Sonarr, Some(sonarr_dir)),
            make_test_app("movie-arr", UpstreamAppKind::Radarr, Some(radarr_dir)),
            make_test_app("idx-hub", UpstreamAppKind::Prowlarr, Some(prowlarr_dir)),
            make_test_app("sub-arr", UpstreamAppKind::Bazarr, Some(bazarr_dir)),
            make_test_app("sync-cfg", UpstreamAppKind::Recyclarr, Some(recyclarr_dir)),
        ];

        let out = harvest_all_apps(&mut apps);

        // Historical catalog data is preserved
        assert_eq!(out.ecosystem.estimated_catalog_items, 3);
        assert_eq!(out.ecosystem.quality_profile_count, 2);
        let tv_app = apps.iter().find(|a| a.id == "tv-arr").unwrap();
        assert_eq!(tv_app.metadata["db_series_count"], 2);
        let movie_app = apps.iter().find(|a| a.id == "movie-arr").unwrap();
        assert_eq!(movie_app.metadata["db_movies_count"], 1);

        // Direct compat key preserved without replacement; no implicit radarr compat key created
        assert!(out.secrets.iter().any(|s| {
            s.vault_key == "web.sonarr_compat_api_key"
                && s.value.expose_secret() == "direct_sonarr_compat_key"
        }));
        assert!(!out
            .secrets
            .iter()
            .any(|s| s.vault_key == "web.radarr_compat_api_key"));

        // Non-retired apps retain their arr_sync slots (including cross-enriched Lidarr)
        assert!(out.secrets.iter().any(|s| {
            s.vault_key == "arr_sync.idx-hub.api_key"
                && s.value.expose_secret() == "prowlarr_hub_key"
        }));
        assert!(out.secrets.iter().any(|s| {
            s.vault_key == "arr_sync.sub-arr.api_key" && s.value.expose_secret() == "bazarr_sub_key"
        }));
        assert!(out.secrets.iter().any(|s| {
            s.vault_key == "arr_sync.lidarr.api_key"
                && s.value.expose_secret() == "prowlarr_lidarr_key"
        }));

        // Outgoing arr_sync slots and cross-enrichment secrets for retired apps are strictly forbidden
        for forbidden_key in [
            "arr_sync.tv-arr.api_key",
            "arr_sync.movie-arr.api_key",
            "arr_sync.sonarr.api_key",
            "arr_sync.radarr.api_key",
        ] {
            assert!(
                !out.secrets.iter().any(|s| s.vault_key == forbidden_key),
                "retired outgoing slot '{forbidden_key}' must not be harvested"
            );
        }
        for forbidden_secret in [
            "prowlarr_override_sonarr_key",
            "prowlarr_implicit_radarr_key",
            "bazarr_override_sonarr_key",
            "bazarr_implicit_radarr_key",
            "recyclarr_override_sonarr_key",
            "recyclarr_implicit_radarr_key",
        ] {
            assert!(
                !out.secrets
                    .iter()
                    .any(|s| s.value.expose_secret() == forbidden_secret),
                "retired cross-enrichment secret '{forbidden_secret}' must not be harvested"
            );
        }
    }

    #[test]
    fn wave_a_harvester_security_and_edge_cases() {
        let tmp = tempfile::tempdir().unwrap();
        // CDS-13: dangling symlink rejected by ensure_disposable_staging_path_safe
        #[cfg(unix)]
        {
            let target = tmp.path().join("never-create.db");
            let link = tmp.path().join("dangling.db");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(ensure_disposable_staging_path_safe(&link).is_err());
            assert!(!target.exists());
            // CDS-15: symlinked Cardigann YAML ignored
            let secret_file = tmp.path().join("secret.key");
            std::fs::write(&secret_file, "VAULT_MASTER_SECRET").unwrap();
            let custom_dir = tmp.path().join("Definitions/Custom");
            std::fs::create_dir_all(&custom_dir).unwrap();
            std::os::unix::fs::symlink(&secret_file, custom_dir.join("evil.yml")).unwrap();
            assert!(load_custom_cardigann_yaml(Some(tmp.path()), "evil").is_none());
            // CDS-55: symlinked DB rejected by open_sqlite_snapshot_with_warning
            let db_link = tmp.path().join("linked.db");
            std::os::unix::fs::symlink(&secret_file, &db_link).unwrap();
            assert!(open_sqlite_snapshot_with_warning(&db_link).is_err());
        }
        // CDS-99: JS comments stripped before cross-seed parsing
        let js = "// apiKey: 'COMMENTED_KEY'\n/* linkDirs: ['/bad'] */\nlinkDirs: ['/good'],\n";
        let stripped = strip_js_comments(js);
        assert!(extract_js_string_prop(&stripped, "apiKey").is_none());
        assert_eq!(
            extract_js_string_array(&stripped, "linkDirs"),
            vec!["/good"]
        );
        // CDS-97: IPv6 and pre-schemed host URL formatting
        assert_eq!(
            format_host_port_url("http", "::1", 8080, None),
            "http://[::1]:8080"
        );
        assert_eq!(
            format_host_port_url("http", "https://example.com", 443, Some("/api")),
            "https://example.com:443/api"
        );
        // CDS-62: scrub_url_secrets strips secret #fragment
        let scrubbed = scrub_url_secrets("https://example.com/path#access_token=SECRET123");
        assert!(!scrubbed.contains("SECRET123"), "{scrubbed}");
    }
}
