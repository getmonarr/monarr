//! Rehearse subtitle recovery on a disposable database. The launcher mounts
//! /input (pristine), /proof (audited stage) and /data/Library read-only,
//! disables networking and exposes only an empty private /scratch for writes.
//! No module loop, executor, provider or publication worker is started.
use monarr_db::rusqlite::{Connection, OpenFlags};
use monarr_db::{Database, LATEST_SCHEMA_VERSION};
use monarr_postprocess::subtitles::probe_embedded_tracks_cached;
use monarr_postprocess::SubtitleModule;
use serde_json::json;
use std::fs;
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn standalone(path: &str) -> Result<()> {
    if !fs::symlink_metadata(path)?.is_file() || Path::new(path).canonicalize()? != Path::new(path)
    {
        return Err("invalid input".into());
    }
    for suffix in ["-wal", "-shm", "-journal", ".cli.sock"] {
        if Path::new(&format!("{path}{suffix}")).try_exists()? {
            return Err("input in use".into());
        }
    }
    Ok(())
}

fn arg_or_env(flag: &str, env_key: &str, default: &str) -> String {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            if let Some(val) = args.next() {
                if !val.trim().is_empty() {
                    return val;
                }
            }
        }
    }
    std::env::var(env_key)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

async fn run() -> Result<()> {
    let input = arg_or_env("--input-db", "MONARR_PREVIEW_INPUT_DB", "/input/monarr.db");
    let proof = arg_or_env("--proof-db", "MONARR_PREVIEW_PROOF_DB", "/proof/monarr.db");
    let scratch_dir = arg_or_env("--scratch-dir", "MONARR_PREVIEW_SCRATCH_DIR", "/scratch");
    let library_root = arg_or_env(
        "--library-root",
        "MONARR_PREVIEW_LIBRARY_ROOT",
        "/data/Library",
    );
    if input.contains('\'') || input.contains('?') || input.contains('#') {
        return Err("invalid input path characters".into());
    }
    if proof.contains('\'') || proof.contains('?') || proof.contains('#') {
        return Err("invalid proof path characters".into());
    }
    let library_prefix = format!("{}/", library_root.trim_end_matches('/'));
    standalone(&input)?;
    standalone(&proof)?;
    let scratch = tempfile::tempdir_in(&scratch_dir)?;
    let copy = scratch.path().join("monarr.db");
    fs::copy(&input, &copy)?;
    let ro = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let ids = {
        // Both pinned inputs are checkpointed and read-only. Neither allows
        // creation of a WAL shared-memory file. The scratch copy stays mutable.
        let c = Connection::open_with_flags(format!("file:{proof}?mode=ro&immutable=1"), ro)?;
        c.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA query_only=ON;",
        )?;
        let mut stmt = c.prepare(
            "SELECT f.id, r.sha256, r.stat_token FROM media_files f
             JOIN catalog_items c ON c.id=f.catalog_item_id
             JOIN media_file_revisions r ON r.media_file_id=f.id
             JOIN postprocess_jobs j ON j.media_file_id=f.id AND j.catalog_item_id=c.id
             WHERE j.job_kind='subtitle_fetch' AND j.module_id='subtitles'
               AND j.id='bazarr:fetch:'||f.id AND j.status='blocked' AND j.dry_run=0
               AND j.last_error='media file revision unavailable before processing'
               AND j.lease_owner IS NULL AND j.lease_expires_at IS NULL
               AND f.superseded=0 AND c.kind IN ('movie','tv') AND length(r.sha256)=32
               AND f.size_bytes BETWEEN 10485760 AND 67108864
               AND substr(f.path,1,length(?1))=?1
               AND substr(f.path,1,length(rtrim(c.root_path,'/'))+1)=rtrim(c.root_path,'/')||'/'
             ORDER BY f.size_bytes,f.id LIMIT 12",
        )?;
        let rows = stmt.query_map([&library_prefix], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if ids.is_empty() {
        return Err("no eligible files".into());
    }
    {
        let c = Connection::open_with_flags(&copy, ro)?;
        if !c.query_row("SELECT (SELECT max(version) FROM schema_migrations)=?1
          AND NOT EXISTS (SELECT 1 FROM media_file_revisions)
          AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE kind IS NULL OR kind NOT IN ('movie','tv'))
          AND NOT EXISTS (SELECT 1 FROM kv_settings WHERE key GLOB 'publication.subtitle.v1.*'
            AND json_extract(value_json,'$.state') IS NOT 'committed')", [LATEST_SCHEMA_VERSION],|r|r.get::<_,bool>(0))? {
            return Err("unexpected source".into());
        }
    }
    let db = Database::open(&copy)?;
    let mut embedded = 0;
    for (id, sha, _) in &ids {
        if !db.verify_legacy_media_file(id, sha).await? {
            return Err("recheck failed".into());
        }
        let f = db.get_media_file(id).await?.ok_or("missing file")?;
        let probe = probe_embedded_tracks_cached(&db, id, &f.path).await?;
        embedded += usize::from(!probe.tracks.is_empty());
    }
    // New queue entries exist only inside the temporary copy. The configured
    // database language profile takes precedence over the English fallback.
    let scan = SubtitleModule::new(db.clone(), vec!["en".into()]);
    let result = scan.scan_library(false).await?;
    if result.scanned_files != ids.len()
        || result.truncated_embedded_probes
        || result.upgrade_count != 0
        || result.queued_count != result.missing_count
    {
        return Err("incomplete scan or unmatched queue".into());
    }
    drop(scan);
    if db.checkpoint_truncate().await?.0 != 0 {
        return Err("checkpoint failed".into());
    }
    drop(db);
    let db = Database::open(&copy)?;
    let repeated = SubtitleModule::new(db.clone(), vec!["en".into()])
        .scan_library(false)
        .await?;
    if repeated.queued_count != 0
        || repeated.scanned_files != ids.len()
        || repeated.truncated_embedded_probes
        || repeated.missing_count != result.missing_count
    {
        return Err("repeat scan unexpected".into());
    }
    if db.checkpoint_truncate().await?.0 != 0 {
        return Err("checkpoint failed".into());
    }
    drop(db);
    let c = Connection::open_with_flags(&copy, ro)?;
    c.execute_batch(&format!(
        "PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF;
        ATTACH DATABASE 'file:{input}?mode=ro&immutable=1' AS old; PRAGMA query_only=ON;"
    ))?;
    let mut queued = 0usize;
    for (id, sha, stamp) in &ids {
        let status: String = c.query_row(
            "SELECT j.status FROM postprocess_jobs j JOIN old.postprocess_jobs b ON j.id=b.id
             JOIN media_file_revisions r ON r.media_file_id=j.media_file_id
             JOIN media_files f ON f.id=j.media_file_id
             WHERE j.id='bazarr:fetch:'||?1 AND j.media_file_id=?1 AND b.status='blocked'
               AND b.media_file_id=j.media_file_id AND b.catalog_item_id=j.catalog_item_id
               AND j.job_kind='subtitle_fetch' AND j.module_id='subtitles'
               AND r.sha256=?2 AND r.stat_token=?3 AND f.superseded=0
               AND (j.status='blocked' OR (j.status='queued' AND j.attempts=0 AND j.dry_run=0
                AND j.lease_owner IS NULL AND j.last_error IS NULL
                AND json_extract(j.detail_json,'$.file_revision') IS NOT NULL
                AND json_extract(j.detail_json,'$.media_fingerprint.sha256')=lower(hex(r.sha256))
                AND json_extract(j.detail_json,'$.media_fingerprint.dev')=f.dev
                AND json_extract(j.detail_json,'$.media_fingerprint.ino')=f.ino
                AND json_extract(j.detail_json,'$.media_fingerprint.size_bytes')=f.size_bytes))",
            monarr_db::rusqlite::params![id, sha, stamp],
            |r| r.get(0),
        )?;
        queued += usize::from(status == "queued");
    }
    let counts = c.query_row("SELECT
        (SELECT count(*) FROM (SELECT * FROM postprocess_jobs EXCEPT SELECT * FROM old.postprocess_jobs)),
        (SELECT count(*) FROM (SELECT * FROM old.postprocess_jobs EXCEPT SELECT * FROM postprocess_jobs)),
        (SELECT count(*) FROM pragma_foreign_key_check)", [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if counts != (queued, queued, 0i64) || queued != result.queued_count {
        return Err("unexpected queue change".into());
    }
    println!(
        "{}",
        json!({"rechecked":ids.len(),"with_embedded_tracks":embedded,
        "missing":result.missing_count,"test_queue":queued,"repeat_queue":repeated.queued_count,
        "unrelated_job_changes":0,"providers_started":0})
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(err) = run().await {
        if let Some(sql) = err.downcast_ref::<monarr_db::rusqlite::Error>() {
            eprintln!(
                "Subtitle rehearsal failed a database check ({:?}).",
                sql.sqlite_error_code()
            );
        } else {
            eprintln!("Subtitle rehearsal stopped before completion.");
        }
        std::process::exit(1);
    }
}
