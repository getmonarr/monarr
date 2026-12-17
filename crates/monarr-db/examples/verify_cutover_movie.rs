//! Offline, one-movie verification. All inputs must be detached read-only mounts.
//! Arguments: input DB SHA-256, trial review SHA-256, ledger SHA-256, snapshot GUID.
//! On success, independently audit /trial/monarr.db before considering any live change.
//! --rehearse-backup accepts one in-flight backup record and writes only rehearsal.db.
//! Never point /trial at a daemon directory. Discard the entire trial on failure.
use monarr_core::MonarrError;
use monarr_db::Database;
use ring::digest::{digest, Context, SHA256};
use rusqlite::{
    backup::{Backup, StepResult},
    params, Connection, DatabaseName, OpenFlags,
};
use rustix::fs::{flock, fstatvfs, openat, FlockOperation, Mode, OFlags, StatVfsMountFlags};
use serde::Deserialize;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const INPUT: &str = "/input/monarr.db";
const REVIEW: &str = "/candidate/trial-review.json";
const LEDGER: &str = "/ledger/results.db";
const REPAIRS: &str =
    "SELECT count(*),coalesce(sum(lower(trim(domain))='radarr' AND lower(trim(name))='backup'),0)
  FROM arr_commands WHERE lower(trim(status))='started' AND ended_at IS NULL
  AND ((lower(trim(domain)) IN ('sonarr','radarr') AND lower(trim(name))='backup')
    OR (lower(trim(domain))='lidarr' AND lower(trim(name))='rescanfolders'))";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Stamp = [i64; 5];

#[derive(Deserialize)]
struct Review {
    status: String,
    requires_live_review: bool,
    guid: String,
    catalog: String,
    media_file_id: String,
    owner: String,
    root: String,
    path: String,
    dev: i64,
    ino: i64,
    size: i64,
    live_stamp: Stamp,
    reference_stamp: Stamp,
    sha256: String,
}

fn require(condition: bool, reason: &'static str) -> Result<()> {
    if !condition {
        return Err(reason.into());
    }
    Ok(())
}

fn stamp(m: &Metadata) -> Stamp {
    [
        m.dev() as i64,
        m.ino() as i64,
        m.len() as i64,
        m.ctime() * 1_000_000_000 + m.ctime_nsec(),
        m.mtime() * 1_000_000_000 + m.mtime_nsec(),
    ]
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash(mut file: File) -> Result<String> {
    let mut ctx = Context::new(&SHA256);
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(ctx.finish().as_ref()));
        }
        ctx.update(&buf[..n]);
    }
}

// Resolve every component without following links, including inside the library.
fn read_only(path: &str) -> Result<File> {
    let mut f = File::open("/")?;
    let mut parts = path
        .strip_prefix('/')
        .ok_or("relative path")?
        .split('/')
        .peekable();
    while let Some(part) = parts.next() {
        require(!matches!(part, "" | "." | ".."), "noncanonical path")?;
        let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if parts.peek().is_some() {
            flags |= OFlags::DIRECTORY;
        }
        f = openat(&f, part, flags, Mode::empty())?.into();
    }
    let m = f.metadata()?;
    require(
        m.is_file() && m.nlink() == 1 && fstatvfs(&f)?.f_flag.contains(StatVfsMountFlags::RDONLY),
        "expected an unshared file on a read-only mount",
    )?;
    Ok(f)
}

fn standalone(path: &str) -> Result<Connection> {
    for suffix in ["-wal", "-shm", "-journal", ".cli.sock"] {
        require(
            fs::symlink_metadata(format!("{path}{suffix}"))
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            "database side files present",
        )?;
    }
    let db = Connection::open_with_flags(
        format!("file:{path}?mode=ro&immutable=1"),
        OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    Ok(db)
}

fn pinned(path: &str, pin: &str) -> Result<Stamp> {
    let file = read_only(path)?;
    let before = stamp(&file.metadata()?);
    require(
        hash(file)? == pin && stamp(&read_only(path)?.metadata()?) == before,
        "input fingerprint mismatch",
    )?;
    Ok(before)
}

impl Review {
    fn proof(&self, guid: &str) -> Result<Vec<u8>> {
        let path = Path::new(&self.path);
        require(
            self.status == "review only"
                && self.requires_live_review
                && self.guid == guid
                && !self.media_file_id.is_empty()
                && !self.owner.is_empty()
                && self.root.starts_with("/data/Library/movies/")
                && path.parent() == Some(Path::new(&self.root))
                && !monarr_core::types::is_restricted_catalog_path(path)
                && self.dev > 0
                && self.ino > 0
                && self.size > 0
                && self.live_stamp[..3] == [self.dev, self.ino, self.size]
                && self.reference_stamp[0] > 0
                && self.reference_stamp[0] != self.dev
                && self.reference_stamp[1..3] == [self.ino, self.size],
            "invalid movie or snapshot identity",
        )?;
        let ledger = standalone(LEDGER)?;
        let source: bool = ledger.query_row(
            "SELECT count(*)=1 AND min(catalog)=?1 AND min(guid)=?2 FROM source",
            params![self.catalog, guid],
            |r| r.get(0),
        )?;
        require(source, "ledger source changed")?;
        let mut statement = ledger.prepare(
            "SELECT c.sha256,c.live_stamp,c.reference_stamp
            FROM plan p JOIN checks c ON c.seq=p.seq AND c.id=p.id
            WHERE c.result='matched' AND p.size=c.size AND p.id=?1 AND p.owner=?2 AND p.path=?3
            AND p.root=?4 AND p.dev=?5 AND p.ino=?6 AND p.size=?7",
        )?;
        let mut rows = statement.query(params![
            self.media_file_id,
            self.owner,
            self.path,
            self.root,
            self.dev,
            self.ino,
            self.size
        ])?;
        let row = rows.next()?.ok_or("missing ledger proof")?;
        let digest: Vec<u8> = row.get(0)?;
        require(
            digest.len() == 32
                && hex(&digest) == self.sha256
                && serde_json::from_str::<Stamp>(&row.get::<_, String>(1)?)? == self.live_stamp
                && serde_json::from_str::<Stamp>(&row.get::<_, String>(2)?)?
                    == self.reference_stamp
                && rows.next()?.is_none(),
            "ledger proof changed or ambiguous",
        )?;
        Ok(digest)
    }

    fn mapped(&self, db: &Connection) -> rusqlite::Result<bool> {
        db.query_row("SELECT (SELECT max(version) FROM schema_migrations)=71
            AND EXISTS (SELECT 1 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
              WHERE f.id=?1 AND c.id=?2 AND c.kind='movie' AND c.root_path=?3 AND f.path=?4
              AND f.dev=?5 AND f.ino=?6 AND f.size_bytes=?7 AND f.superseded=0 AND coalesce(f.source_info_hash,'')='')
            AND NOT EXISTS (SELECT 1 FROM media_files WHERE id<>?1 AND
              (catalog_item_id=?2 OR (dev=?5 AND ino=?6) OR path=?4 OR substr(path,1,length(?3)+1)=?3||'/'))
            AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id<>?2 AND root_path<>'' AND
              (root_path=?3 OR substr(root_path,1,length(?3)+1)=?3||'/' OR substr(?3,1,length(root_path)+1)=root_path||'/'))
            AND (SELECT count(*) FROM postprocess_jobs WHERE catalog_item_id=?2 OR media_file_id=?1)=3
            AND (SELECT count(DISTINCT job_kind) FROM postprocess_jobs WHERE catalog_item_id=?2 AND media_file_id=?1 AND dry_run=1
              AND (job_kind,status) IN (('subtitle_fetch','planned'),('integrity_check','healthy'),
                                        ('transcode','planned_in_place_dry_run')))=3
            AND NOT EXISTS (SELECT 1 FROM transfer_bindings WHERE catalog_item_id=?2)
            AND NOT EXISTS (SELECT 1 FROM transfer_file_bindings WHERE catalog_item_id=?2 OR media_file_id=?1 OR (dev=?5 AND ino=?6))",
            params![self.media_file_id,self.owner,self.root,self.path,self.dev,self.ino,self.size], |r| r.get(0))
    }
}

fn db_error(_: rusqlite::Error) -> MonarrError {
    MonarrError::Database("trial fence failed".into())
}

async fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let rehearsal = args.first().is_some_and(|arg| arg == "--rehearse-backup");
    let path = if rehearsal {
        "/trial/rehearsal.db"
    } else {
        "/trial/monarr.db"
    };
    let [source_pin, review_pin, ledger_pin, guid] = &args[usize::from(rehearsal)..] else {
        return Err("expected three SHA-256 pins and snapshot GUID".into());
    };
    require(guid.parse::<u64>()? > 0, "bad GUID")?;
    let dir = File::open("/trial")?;
    let meta = dir.metadata()?;
    flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
    require(
        meta.is_dir()
            && meta.mode() & 0o777 == 0o700
            && fs::canonicalize("/trial")? == Path::new("/trial")
            && fs::read_dir("/trial")?.next().is_none(),
        "expected empty private trial directory",
    )?;
    let file = read_only(REVIEW)?;
    let review = stamp(&file.metadata()?);
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    require(
        bytes.len() <= 65536 && hex(digest(&SHA256, &bytes).as_ref()) == *review_pin,
        "input fingerprint mismatch",
    )?;
    let r: Review = serde_json::from_slice(&bytes)?;
    let ledger = pinned(LEDGER, ledger_pin)?;
    let input = pinned(INPUT, source_pin)?;
    let digest = r.proof(guid)?;
    let live = read_only(&r.path)?;
    let m = live.metadata()?;
    require(stamp(&m) == r.live_stamp, "movie changed before read")?;
    let token = format!(
        "{}:{}:{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.ctime(),
        m.ctime_nsec(),
        m.mtime(),
        m.mtime_nsec()
    );
    let original = standalone(INPUT)?;
    require(
        r.mapped(&original)?
            && !original.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id=?1)",
                [&r.media_file_id],
                |row| row.get::<_, bool>(0),
            )?,
        "catalog ownership changed or revision exists",
    )?;
    let expected_repairs = if rehearsal { (1, 1) } else { (0, 0) };
    let repairs = |db: &Connection| {
        db.query_row(REPAIRS, [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
    };
    require(
        repairs(&original)? == expected_repairs,
        "unexpected interrupted commands",
    )?;
    // Loading the source through Database::open would run startup command
    // recovery and ANALYZE. Restore into Monarr's isolated in-memory actor
    // instead, retaining its policy functions without touching source rows.
    let db = Database::open_in_memory()?;
    let id = r.media_file_id.clone();
    let expected = digest.clone();
    let expected_token = token.clone();
    db.with_conn(move |conn| {
        let step = Backup::new(&original, conn)
            .map_err(db_error)?
            .step(-1)
            .map_err(db_error)?;
        if !matches!(step, StepResult::Done) {
            return Err(MonarrError::Database("incomplete restore".into()));
        }
        conn.execute_batch(
            "PRAGMA trusted_schema=OFF;
             CREATE TEMP TABLE expected_revision(id TEXT, digest BLOB, token TEXT);
             CREATE TEMP TRIGGER match_receipt BEFORE INSERT ON main.media_file_revisions
             WHEN NOT EXISTS (SELECT 1 FROM expected_revision WHERE id=NEW.media_file_id
                              AND digest=NEW.sha256 AND token=NEW.stat_token)
             BEGIN SELECT RAISE(ABORT, 'unexpected revision'); END;",
        )
        .map_err(db_error)?;
        conn.execute(
            "INSERT INTO temp.expected_revision VALUES(?1,?2,?3)",
            params![id, expected, expected_token],
        )
        .map_err(db_error)?;
        Ok(())
    })
    .await?;
    require(
        db.verify_legacy_media_file(&r.media_file_id, &digest)
            .await?,
        "live digest or mapping mismatch",
    )?;
    let dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    db.with_conn(move |conn| {
        conn.backup(DatabaseName::Main, path, None)
            .map_err(db_error)
    })
    .await?;
    drop(db);
    dst.sync_all()?;
    let staged = standalone(path)?;
    require(
        stamp(&dst.metadata()?) == stamp(&fs::metadata(path)?)
            && repairs(&staged)? == expected_repairs,
        "output identity or interrupted commands changed",
    )?;
    require(
        fs::read_dir("/trial")?.count() == 1
            && fs::symlink_metadata(path)?.is_file()
            && fs::metadata(path)?.nlink() == 1,
        "unexpected trial contents",
    )?;
    require(
        r.mapped(&staged)?
            && staged.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_file_revisions
        WHERE media_file_id=?1 AND sha256=?2 AND stat_token=?3)",
                params![r.media_file_id, digest, token],
                |row| row.get::<_, bool>(0),
            )?,
        "staged revision mismatch",
    )?;
    drop(staged);
    dir.sync_all()?;
    let output = hash(File::open(path)?)?;
    require(
        pinned(INPUT, source_pin)? == input
            && pinned(LEDGER, ledger_pin)? == ledger
            && pinned(REVIEW, review_pin)? == review
            && stamp(&live.metadata()?) == r.live_stamp
            && stamp(&read_only(&r.path)?.metadata()?) == r.live_stamp,
        "input changed during trial",
    )?;
    println!(
        "{}",
        serde_json::json!({"staged":1,"rehearsal":rehearsal,"verified_bytes":r.size,"output_sha256":output,"live_authority":false})
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = run().await {
        // Never log paths, identifiers or raw database errors from external inputs.
        let reason = error
            .downcast_ref::<io::Error>()
            .map(|e| e.kind().to_string())
            .unwrap_or_else(|| {
                if error.is::<rusqlite::Error>() {
                    "SQLite check failed".into()
                } else if error.is::<MonarrError>() {
                    "Monarr verification failed".into()
                } else if error.is::<serde_json::Error>() {
                    "review parsing failed".into()
                } else {
                    error.to_string()
                }
            });
        eprintln!("HOLD {reason}");
        std::process::exit(1);
    }
}
