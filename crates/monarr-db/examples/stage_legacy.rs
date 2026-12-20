//! Stage independently matched legacy files in an isolated copy. Never promote
//! this database. Consumers must recheck live identities and reconcile jobs.
//! Usage: stage_legacy <numeric-snapshot-guid> [--additional | --historical].
//! The only writable mount is
//! /stage (new private directory or the same directory from an earlier run).
//! Supplemental proofs require a separate /stage, a finished read-only
//! /additional/supplemental.db and its original /ownership/piece-evidence.json.
//! Historical proofs also require /ownership/arr/arr-candidates.json and
//! /arrstate/arr.db. Keep all three stages separate.
use monarr_core::MonarrError;
use monarr_db::{Database, LATEST_SCHEMA_VERSION};
use ring::digest::{Context, SHA256};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use rustix::fs::{flock, openat, statvfs, FlockOperation, Mode, OFlags, StatVfsMountFlags};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Stamp = [i64; 5];

struct Paths {
    source: PathBuf,
    ledger: PathBuf,
    library: PathBuf,
    stage: PathBuf,
    additional: Option<Additional>,
}

struct Additional {
    inventory: PathBuf,
    db: PathBuf,
    historical: Option<Historical>,
}

struct Historical {
    manifest: PathBuf,
    db: PathBuf,
}

impl Additional {
    fn databases(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.db).chain(self.historical.iter().map(|h| &h.db))
    }

    fn inputs(&self) -> impl Iterator<Item = &PathBuf> {
        self.databases()
            .chain(std::iter::once(&self.inventory))
            .chain(self.historical.iter().map(|h| &h.manifest))
    }
}

fn ensure(test: bool, error: &'static str) -> Result<()> {
    if !test {
        return Err(error.into());
    }
    Ok(())
}

fn hash(file: &mut impl Read) -> Result<String> {
    let mut ctx = Context::new(&SHA256);
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(ctx
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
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

fn token(m: &Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.ctime(),
        m.ctime_nsec(),
        m.mtime(),
        m.mtime_nsec()
    )
}

#[derive(Clone)]
enum Proof {
    Snapshot(Option<Stamp>),
    SnapshotAlias(Stamp),
    CatalogHash(String),
    Import(Box<ImportRecord>),
}

// The historical verifier checks the retired databases. Re-bind its exact
// manifest, download slot and catalog ownership at the point of staging.
#[derive(serde::Deserialize)]
struct ImportManifest {
    hashes: HashMap<String, String>,
    candidates: Vec<ImportRecord>,
}

#[derive(Clone, serde::Deserialize)]
struct ImportRecord {
    media_file_id: String,
    catalog_item_id: String,
    application: String,
    source_id: i64,
    external_scheme: String,
    external_id: i64,
    source_file_id: i64,
    source_episode_id: Value,
    source_history_id: i64,
    original_download_id: String,
    source_imported_at: String,
    grab_history_ids: Vec<i64>,
    recorded_path: String,
    payload_path: String,
    file_index: i64,
    dev: i64,
    ino: i64,
    size_bytes: i64,
    metainfo_sha256: String,
}

impl ImportRecord {
    fn valid(&self, row: &Receipt) -> bool {
        let kind = match (self.application.as_str(), self.external_scheme.as_str()) {
            ("sonarr", "tvdb") => self.source_episode_id.as_i64().is_some_and(|id| id > 0),
            ("radarr", "tmdb") => self.source_episode_id.is_null(),
            _ => false,
        };
        kind && self.catalog_item_id == row.owner
            && self.media_file_id == row.id
            && self.recorded_path == row.path
            && (self.dev, self.ino, self.size_bytes) == (row.dev, row.ino, row.size)
            && self.external_id > 0
            && self.source_file_id > 0
            && self.source_id > 0
            && self.source_history_id > 0
            && self.grab_history_ids.iter().all(|i| *i > 0)
            && !self.source_imported_at.trim().is_empty()
    }

    fn maps(&self, db: &Connection) -> rusqlite::Result<bool> {
        let kind = if self.application == "sonarr" {
            "tv"
        } else {
            "movie"
        };
        // An import without a grab also needs both the recorded hardlink
        // sibling and the original transfer index. A name match cannot suffice.
        db.prepare_cached(
            "SELECT EXISTS(
            SELECT 1 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
            JOIN external_ids e ON e.catalog_item_id=c.id
            WHERE f.id=?1 AND f.source_info_hash IS NULL AND c.kind=?2
              AND lower(e.scheme)=?3 AND e.value=?4
              AND (?5 OR (
                EXISTS(SELECT 1 FROM media_files s WHERE s.id<>f.id AND s.path<>f.path
                  AND s.superseded=0 AND s.catalog_item_id=f.catalog_item_id
                  AND s.dev=f.dev AND s.ino=f.ino AND s.size_bytes=f.size_bytes
                  AND lower(s.source_info_hash)=?6)
                AND EXISTS(SELECT 1 FROM inode_index i WHERE i.path=?7
                  AND i.dev=f.dev AND i.ino=f.ino AND i.size_bytes=f.size_bytes
                  AND lower(i.source_transfer_hash)=?6)
              )))",
        )?
        .query_row(
            rusqlite::params![
                self.media_file_id,
                kind,
                self.external_scheme,
                self.external_id.to_string(),
                !self.grab_history_ids.is_empty(),
                self.original_download_id,
                self.payload_path
            ],
            |r| r.get(0),
        )
    }
}

#[derive(Clone)]
struct Receipt {
    id: String,
    owner: String,
    root: String,
    path: String,
    size: i64,
    ino: i64,
    dev: i64,
    digest: Vec<u8>,
    live: Option<Stamp>,
    proof: Proof,
}

impl Receipt {
    fn valid(&self, library: &Path) -> bool {
        let Some(a) = self.live else {
            return false;
        };
        let proven = match &self.proof {
            Proof::Snapshot(Some(b)) | Proof::SnapshotAlias(b) => {
                b[0] > 0 && b[0] != a[0] && b[1..3] == a[1..3]
            }
            Proof::Snapshot(None) => false,
            Proof::CatalogHash(h) => valid_hex(h, 40),
            Proof::Import(i) => i.valid(self),
        };
        let path = Path::new(&self.path);
        let root = Path::new(&self.root);
        !self.owner.trim().is_empty()
            && !self.id.trim().is_empty()
            && self.digest.len() == 32
            && self.dev > 0
            && self.ino > 0
            && self.size > 0
            && a[..3] == [self.dev, self.ino, self.size]
            && proven
            && root.starts_with(library)
            && path.starts_with(root)
            && path != library
            && [&self.path, &self.root].iter().all(|p| {
                !p.contains(['\0', '\\'])
                    && p.trim_end_matches('/')
                        .split('/')
                        .skip(1)
                        .all(|s| !matches!(s, "" | "." | ".."))
            })
            && !monarr_core::types::is_restricted_catalog_path(path)
    }

    fn maps(&self, db: &Connection) -> rusqlite::Result<bool> {
        let source = match &self.proof {
            Proof::Snapshot(_) => None,
            Proof::SnapshotAlias(_) => Some(""),
            Proof::Import(i) => {
                if !i.maps(db)? {
                    return Ok(false);
                }
                Some("")
            }
            Proof::CatalogHash(h) => Some(h.as_str()),
        };
        db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM media_files f
            JOIN catalog_items c ON c.id=f.catalog_item_id
            WHERE f.id=?1 AND f.catalog_item_id=?2 AND c.root_path=?3 AND f.path=?4
              AND f.size_bytes=?5 AND f.ino=?6 AND f.dev=?7 AND f.superseded=0
              AND c.kind IN ('tv','movie')
              AND (?8 IS NULL OR lower(coalesce(f.source_info_hash,''))=?8))",
        )?
        .query_row(
            rusqlite::params![
                self.id, self.owner, self.root, self.path, self.size, self.ino, self.dev, source
            ],
            |r| r.get(0),
        )
    }

    fn open_live(&self) -> Result<File> {
        let expected = self.live.ok_or("missing live stamp")?;
        let mut parent = File::open("/")?;
        let mut parts = self.path[1..].split('/').peekable();
        while let Some(part) = parts.next() {
            let mut flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            if parts.peek().is_some() {
                flags |= OFlags::DIRECTORY;
            }
            parent = openat(&parent, part, flags, Mode::empty())?.into();
        }
        let m = parent.metadata()?;
        ensure(m.is_file() && stamp(&m) == expected, "live stamp mismatch")?;
        #[cfg(not(test))]
        ensure(
            rustix::fs::fstatvfs(&parent)?
                .f_flag
                .contains(StatVfsMountFlags::RDONLY),
            "nested writable mount",
        )?;
        Ok(parent)
    }
}

fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// The Python verifier records seconds and nanoseconds separately, using
// Monarr's descriptor token. Require its canonical representation.
fn parse_token(value: &str) -> Result<Stamp> {
    let fields = value
        .split(':')
        .map(str::parse::<i64>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let [dev, ino, size, ct, cn, mt, mn]: [i64; 7] =
        fields.try_into().map_err(|_| "invalid token")?;
    ensure(
        value == format!("{dev}:{ino}:{size}:{ct}:{cn}:{mt}:{mn}"),
        "invalid token",
    )?;
    let nanos = |s: i64, n: i64| -> Result<i64> {
        ensure((0..1_000_000_000).contains(&n), "invalid nanoseconds")?;
        Ok((s as i128 * 1_000_000_000 + n as i128).try_into()?)
    };
    Ok([dev, ino, size, nanos(ct, cn)?, nanos(mt, mn)?])
}

fn import_records(
    tx: &Connection,
    historical: &Historical,
    guid: &str,
    catalog: &str,
    inventory: &str,
    binding: &mut Value,
) -> Result<HashMap<String, ImportRecord>> {
    let bytes = fs::read(&historical.manifest)?;
    let manifest = hash(&mut bytes.as_slice())?;
    let pinned: bool = tx.query_row(
        "SELECT count(*)=1 AND count(*) FILTER(WHERE guid=?1 AND catalog=?2 AND inventory=?3)=1
             AND (SELECT arr_manifest FROM proof.source)=?4 FROM prior.source",
        [guid, catalog, inventory, &manifest],
        |r| r.get(0),
    )?;
    ensure(pinned, "unbound historical proof")?;
    let doc: ImportManifest = serde_json::from_slice(&bytes)?;
    ensure(
        doc.hashes
            .get("/copy/monarr.db")
            .is_some_and(|s| s == catalog)
            && doc
                .hashes
                .get("/review/piece-evidence.json")
                .is_some_and(|s| s == inventory)
            && [
                "/oldsonarr/sonarr.db",
                "/oldsonarr/sonarr.db-wal",
                "/radarr/radarr.db",
            ]
            .iter()
            .all(|path| doc.hashes.get(*path).is_some_and(|s| valid_hex(s, 64))),
        "unbound historical inputs",
    )?;
    let mut records = HashMap::new();
    let mut slots = HashSet::new();
    ensure(!doc.candidates.is_empty(), "empty historical manifest")?;
    for entry in doc.candidates {
        ensure(
            slots.insert((entry.original_download_id.clone(), entry.file_index)),
            "duplicate historical slot",
        )?;
        ensure(
            records.insert(entry.media_file_id.clone(), entry).is_none(),
            "duplicate historical candidate",
        )?;
    }
    let consistent: bool = tx.query_row(
        "WITH evidence(dev,ino,sha256) AS (
            SELECT p.dev,p.ino,c.sha256 FROM main.plan p JOIN main.checks c ON c.id=p.id
                WHERE c.result='matched'
            UNION ALL SELECT dev,ino,sha256 FROM prior.verified
            UNION ALL SELECT dev,ino,sha256 FROM proof.verified
        )
        SELECT NOT EXISTS(SELECT 1 FROM proof.verified JOIN prior.verified USING(media_file_id))
           AND NOT EXISTS(SELECT 1 FROM evidence e JOIN proof.verified v USING(dev,ino)
                            WHERE e.sha256 IS NOT v.sha256)",
        [],
        |r| r.get(0),
    )?;
    ensure(consistent, "overlap or inconsistent hardlink digest")?;
    binding["arr_manifest"] = Value::String(manifest);
    binding["arr_db"] = Value::String(hash(&mut File::open(&historical.db)?)?);
    Ok(records)
}

fn additional_receipts(
    tx: &Connection,
    extra: &Additional,
    guid: &str,
    catalog: &str,
) -> Result<(Vec<Receipt>, Option<Value>)> {
    let bytes = fs::read(&extra.inventory)?;
    let inventory = hash(&mut bytes.as_slice())?;
    let pinned: bool = tx.query_row(
        "SELECT count(*)=1 AND count(*) FILTER(WHERE guid=?1 AND catalog=?2 AND inventory=?3)=1
         FROM proof.source",
        [guid, catalog, &inventory],
        |r| r.get(0),
    )?;
    ensure(pinned, "unbound supplemental proof")?;
    // Hold the SQLite read transaction across the file digest and row reads.
    let mut binding = json!({"inventory":inventory});
    let mut records = if let Some(history) = &extra.historical {
        import_records(tx, history, guid, catalog, &inventory, &mut binding)?
    } else {
        HashMap::new()
    };
    binding["supplemental"] = Value::String(hash(&mut File::open(&extra.db)?)?);
    let doc: Value = serde_json::from_slice(&bytes)?;
    let mut items = HashMap::new();
    for item in doc["items"].as_array().ok_or("missing inventory")? {
        let id = item["id"].as_str().ok_or("missing inventory id")?;
        ensure(items.insert(id, item).is_none(), "duplicate inventory id")?;
    }
    let count: usize = tx.query_row("SELECT count(*) FROM proof.verified", [], |r| r.get(0))?;
    let mut query = tx.prepare(
        "SELECT p.id,p.owner,p.root,p.path,p.size,p.ino,p.dev,
                v.sha256,v.stat_token,v.snapshot_token,v.source,v.info_hash,v.file_index,
                v.payload_path,v.metainfo_sha256,v.ctime_ns,v.mtime_ns
         FROM proof.verified v JOIN main.plan p ON p.id=v.media_file_id
            AND p.size=v.size_bytes AND p.ino=v.ino AND p.dev=v.dev
         WHERE NOT EXISTS(SELECT 1 FROM main.checks c WHERE c.id=p.id AND c.result='matched')
           AND NOT EXISTS(SELECT 1 FROM proof.holds h WHERE h.media_file_id=p.id)
           AND v.verified_at>0 ORDER BY p.seq",
    )?;
    let mut rows = query.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let item = items.remove(id.as_str()).ok_or("unbound supplemental id")?;
        let path: String = r.get(3)?;
        let size: i64 = r.get(4)?;
        let ino: i64 = r.get(5)?;
        let dev: i64 = r.get(6)?;
        let live = parse_token(&r.get::<_, String>(8)?)?;
        let snapshot: Option<String> = r.get(9)?;
        let source: String = r.get(10)?;
        let info: String = r.get(11)?;
        let index: i64 = r.get(12)?;
        let alias: String = r.get(13)?;
        let metadata: String = r.get(14)?;
        ensure(
            item["path"] == path
                && item["size_bytes"] == size
                && item["dev"] == dev
                && item["ino"] == ino
                && live == [dev, ino, size, r.get(15)?, r.get(16)?]
                && valid_hex(&info, 40)
                && valid_hex(&metadata, 64)
                && index >= 0
                && !alias.starts_with("Library/")
                && !alias.contains(['\0', '\\'])
                && alias.split('/').all(|s| !matches!(s, "" | "." | ".."))
                && !monarr_core::types::is_restricted_catalog_path(Path::new(&alias)),
            "invalid supplemental identity",
        )?;
        let matches_slot = |field: &str| {
            let Some([slot]) = item[field].as_array().map(Vec::as_slice) else {
                return false;
            };
            slot["hash"] == info
                && slot["index"] == index
                && slot["file_size"] == size
                && slot["path"] == format!("/data/{alias}")
                && slot["info_sha256"] == metadata
        };
        ensure(matches_slot("current"), "mismatched current slot")?;
        let proof = match (
            extra.historical.is_some(),
            source.as_str(),
            snapshot,
            item.get("source_info_hash"),
        ) {
            (false, "catalog_hash", None, Some(Value::String(h)))
                if h.eq_ignore_ascii_case(&info) =>
            {
                Proof::CatalogHash(info)
            }
            (false, "snapshot_alias", Some(old), Some(Value::Null))
                if matches_slot("historical") =>
            {
                Proof::SnapshotAlias(parse_token(&old)?)
            }
            (true, "arr_grab_import" | "arr_import_alias", None, Some(Value::Null)) => {
                let entry = records.remove(&id).ok_or("missing historical candidate")?;
                ensure(
                    entry.original_download_id == info
                        && entry.file_index == index
                        && entry.payload_path == format!("/data/{alias}")
                        && entry.metainfo_sha256 == metadata
                        && entry.grab_history_ids.is_empty() == (source == "arr_import_alias"),
                    "mismatched historical slot",
                )?;
                Proof::Import(Box::new(entry))
            }
            _ => return Err("unproven supplemental source".into()),
        };
        out.push(Receipt {
            id,
            owner: r.get(1)?,
            root: r.get(2)?,
            path,
            size,
            ino,
            dev,
            digest: r.get(7)?,
            live: Some(live),
            proof,
        });
    }
    ensure(
        out.len() == count,
        "overlapping, held or unbound supplemental row",
    )?;
    ensure(
        binding["supplemental"] == hash(&mut File::open(&extra.db)?)?,
        "supplement changed",
    )?;
    if let Some(h) = &extra.historical {
        ensure(
            binding["arr_db"] == hash(&mut File::open(&h.db)?)?,
            "historical receipts changed",
        )?;
    }
    Ok((out, Some(binding)))
}

// Take one short read transaction. The comparison process may keep appending
// results while this process hashes large media files.
fn receipts(p: &Paths, guid: &str, catalog: &str) -> Result<(Vec<Receipt>, Option<Value>)> {
    let mut conn = Connection::open_with_flags(&p.ledger, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(20))?;
    conn.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;",
    )?;
    if let Some(extra) = &p.additional {
        let current = if let Some(h) = &extra.historical {
            conn.execute(
                "ATTACH DATABASE ?1 AS prior",
                [extra.db.to_str().ok_or("prior path")?],
            )?;
            &h.db
        } else {
            &extra.db
        };
        conn.execute(
            "ATTACH DATABASE ?1 AS proof",
            [current.to_str().ok_or("proof path")?],
        )?;
    }
    let tx = conn.transaction()?;
    let pinned: bool = tx.query_row(
        "SELECT count(*)=1 AND count(*) FILTER(WHERE guid=?1 AND catalog=?2)=1 FROM source",
        [guid, catalog],
        |r| r.get(0),
    )?;
    ensure(pinned, "unbound source")?;
    if let Some(extra) = &p.additional {
        let result = additional_receipts(&tx, extra, guid, catalog)?;
        tx.commit()?;
        return Ok(result);
    }
    let count: usize = tx.query_row(
        "SELECT count(*) FROM checks WHERE result='matched'",
        [],
        |r| r.get(0),
    )?;
    let sql = "SELECT p.id,p.owner,p.root,p.path,p.size,p.ino,p.dev,
                      c.sha256,c.live_stamp,c.reference_stamp
               FROM checks c JOIN plan p ON p.id=c.id AND p.seq=c.seq AND p.size=c.size
               WHERE c.result='matched' ORDER BY p.seq";
    let rows = tx
        .prepare(sql)?
        .query_map([], |r| {
            Ok(Receipt {
                id: r.get(0)?,
                owner: r.get(1)?,
                root: r.get(2)?,
                path: r.get(3)?,
                size: r.get(4)?,
                ino: r.get(5)?,
                dev: r.get(6)?,
                digest: r.get(7)?,
                live: serde_json::from_str(&r.get::<_, String>(8)?).ok(),
                proof: Proof::Snapshot(serde_json::from_str(&r.get::<_, String>(9)?).ok()),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure(count == rows.len(), "unmatched ledger row")?;
    tx.commit()?;
    Ok((rows, None))
}

fn private_file(path: &Path) -> Result<Metadata> {
    let m = path.symlink_metadata()?;
    ensure(
        m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0,
        "non-private stage file",
    )?;
    Ok(m)
}

fn prepare_stage(
    p: &Paths,
    guid: &str,
    catalog: &str,
    dir: &File,
    additional: Option<Value>,
) -> Result<PathBuf> {
    let stage = p.stage.join("monarr.db");
    let marker = p.stage.join("identity.json");
    let identity = |m: &Metadata| {
        let mut value = json!({"catalog":catalog,"guid":guid,"dev":m.dev(),"ino":m.ino()});
        if let Some(proof) = &additional {
            value["additional"] = proof.clone();
        }
        value
    };
    if stage.try_exists()? {
        private_file(&marker)?;
        let meta = private_file(&stage)?;
        ensure(
            meta.len() > 0
                && serde_json::from_reader::<_, serde_json::Value>(File::open(marker)?)?
                    == identity(&meta),
            "stage identity mismatch",
        )?;
        for entry in fs::read_dir(&p.stage)? {
            let entry = entry?;
            ensure(
                matches!(
                    entry.file_name().to_str(),
                    Some("identity.json" | "monarr.db" | "monarr.db-wal")
                ),
                "unexpected stage contents",
            )?;
            private_file(&entry.path())?;
        }
    } else {
        ensure(
            fs::read_dir(&p.stage)?.next().is_none(),
            "stage must be empty",
        )?;
        let mut copy = tempfile::NamedTempFile::new_in(&p.stage)?;
        std::io::copy(&mut File::open(&p.source)?, &mut copy)?;
        copy.as_file().sync_all()?;
        ensure(
            hash(&mut copy.reopen()?)? == catalog,
            "copy checksum mismatch",
        )?;
        let mut pinned = tempfile::NamedTempFile::new_in(&p.stage)?;
        serde_json::to_writer(&mut pinned, &identity(&copy.as_file().metadata()?))?;
        pinned.as_file().sync_all()?;
        pinned.persist_noclobber(marker)?;
        copy.persist_noclobber(&stage)?;
        dir.sync_all()?;
    }
    Ok(stage)
}

fn db_error(_: rusqlite::Error) -> MonarrError {
    MonarrError::Database("staging query failed".into())
}

#[derive(Default, Debug)]
struct Counts {
    staged: usize,
    previous: usize,
    rejected: usize,
}

async fn stage(p: &Paths, guid: &str) -> Result<Counts> {
    ensure(
        guid.bytes().all(|b| b.is_ascii_digit()) && guid.parse::<u64>()? > 0,
        "invalid GUID",
    )?;
    for path in [&p.source, &p.ledger, &p.library, &p.stage] {
        ensure(path.canonicalize()? == *path, "noncanonical mount")?;
    }
    if let Some(extra) = &p.additional {
        for path in extra.inputs() {
            ensure(
                path.canonicalize()? == *path && path.is_file(),
                "invalid proof mounts",
            )?;
        }
    }
    for db in std::iter::once(&p.source).chain(p.additional.iter().flat_map(Additional::databases))
    {
        for suffix in ["-wal", "-shm", "-journal", ".cli.sock"] {
            ensure(
                fs::symlink_metadata(format!("{}{suffix}", db.display()))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                "source is not detached",
            )?;
        }
    }
    let dir = File::open(&p.stage)?;
    let sm = dir.metadata()?;
    ensure(
        sm.is_dir()
            && sm.mode() & 0o077 == 0
            && p.source.is_file()
            && p.ledger.is_file()
            && p.library.is_dir(),
        "invalid staging mounts",
    )?;
    flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
    let catalog = hash(&mut File::open(&p.source)?)?;
    let (rows, additional) = receipts(p, guid, &catalog)?;
    let original = Connection::open_with_flags(
        format!("file:{}?mode=ro&immutable=1", p.source.display()),
        OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    original.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;",
    )?;
    let sql = "SELECT (SELECT max(version) FROM schema_migrations)=?1
      AND NOT EXISTS(SELECT 1 FROM media_file_revisions)
      AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE kind IS NULL OR kind NOT IN ('tv','movie'))
      AND NOT EXISTS(SELECT 1 FROM arr_commands WHERE lower(trim(status))='started' AND ended_at IS NULL
        AND ((lower(trim(domain)) IN ('sonarr','radarr') AND lower(trim(name))='backup')
         OR (lower(trim(domain))='lidarr' AND lower(trim(name))='rescanfolders')))";
    let ok: bool = original.query_row(sql, [LATEST_SCHEMA_VERSION], |r| r.get(0))?;
    ensure(
        ok,
        "expected a legacy TV/movie snapshot without revisions or startup repairs",
    )?;
    if additional.is_some() {
        for row in &rows {
            ensure(
                row.valid(&p.library) && row.maps(&original)?,
                "invalid supplemental mapping",
            )?;
        }
    }
    let path = prepare_stage(p, guid, &catalog, &dir, additional)?;
    let db = Database::open(&path)?;
    let previous = db
        .with_conn(|conn| {
            let invalid: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)
          OR EXISTS(SELECT 1 FROM catalog_items WHERE kind IS NULL OR kind NOT IN ('tv','movie'))",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if invalid {
                return Err(MonarrError::Policy("corrupt stage".into()));
            }
            // The worker hashes off the actor. Fence its actual descriptor stamp
            // and digest inside the insert transaction as well as at both opens.
            // No guard or receipt table is persisted in the detached database.
            conn.execute_batch(
                "CREATE TEMP TABLE expected_revision(id TEXT, digest BLOB, token TEXT);
                 CREATE TEMP TRIGGER match_receipt BEFORE INSERT ON main.media_file_revisions
                 WHEN NOT EXISTS (SELECT 1 FROM expected_revision WHERE id=NEW.media_file_id
                                  AND digest=NEW.sha256 AND token=NEW.stat_token)
                 BEGIN SELECT RAISE(ABORT, 'revision no longer matches receipt'); END;",
            )
            .map_err(db_error)?;
            let mut stmt = conn
                .prepare("SELECT media_file_id FROM media_file_revisions")
                .map_err(db_error)?;
            let ids = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<rusqlite::Result<HashSet<_>>>()
                .map_err(db_error)?;
            Ok(ids)
        })
        .await?;
    let mut counts = Counts::default();
    let included: HashSet<_> = rows.iter().map(|r| r.id.as_str()).collect();
    ensure(
        included.len() == rows.len() && previous.iter().all(|id| included.contains(id.as_str())),
        "unaccounted staged revisions",
    )?;
    for row in rows {
        let old = previous.contains(&row.id);
        let candidate = if row.valid(&p.library) && row.maps(&original)? {
            row.open_live().ok()
        } else {
            None
        };
        let Some(file) = candidate else {
            ensure(!old, "previously checked file changed")?;
            counts.rejected += 1;
            continue;
        };
        let before = file.metadata()?;
        ensure(Some(stamp(&before)) == row.live, "changed before read")?;
        let expected = token(&before);
        let r = row.clone();
        let mapped = db
            .with_conn(move |conn| {
                if !r.maps(conn).map_err(db_error)? {
                    return Ok(false);
                }
                let stored: Option<(Vec<u8>, String)> = conn
                    .query_row(
                        "SELECT sha256,stat_token FROM media_file_revisions WHERE media_file_id=?1",
                        [&r.id],
                        |rec| Ok((rec.get(0)?, rec.get(1)?)),
                    )
                    .optional()
                    .map_err(db_error)?;
                if old {
                    return Ok(stored == Some((r.digest, expected)));
                }
                conn.execute("DELETE FROM temp.expected_revision", [])
                    .map_err(db_error)?;
                conn.execute(
                    "INSERT INTO temp.expected_revision VALUES(?1,?2,?3)",
                    rusqlite::params![r.id, r.digest, expected],
                )
                .map_err(db_error)?;
                Ok(stored.is_none())
            })
            .await?;
        ensure(mapped, "stage mapping changed")?;
        if old {
            counts.previous += 1;
        } else {
            if !db.verify_legacy_media_file(&row.id, &row.digest).await? {
                counts.rejected += 1;
                continue;
            }
            ensure(
                stamp(&file.metadata()?) == stamp(&before)
                    && stamp(&row.open_live()?.metadata()?) == stamp(&before),
                "file changed during verification",
            )?;
            counts.staged += 1;
            if counts.staged % 100 == 0 {
                println!(
                    "{}",
                    json!({"staged":counts.staged,"previous":counts.previous,"rejected":counts.rejected})
                );
            }
        }
    }
    ensure(db.checkpoint_truncate().await?.0 == 0, "checkpoint busy")?;
    Ok(counts)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().collect();
    let flag = args.get(2).map(String::as_str);
    let additional = matches!(flag, Some("--additional" | "--historical"));
    let paths = Paths {
        source: "/input/monarr.db".into(),
        ledger: "/ledger/results.db".into(),
        library: "/data/Library".into(),
        stage: "/stage".into(),
        additional: additional.then(|| Additional {
            inventory: "/ownership/piece-evidence.json".into(),
            db: "/additional/supplemental.db".into(),
            historical: (flag == Some("--historical")).then(|| Historical {
                manifest: "/ownership/arr/arr-candidates.json".into(),
                db: "/arrstate/arr.db".into(),
            }),
        }),
    };
    if args.len() != 2 + usize::from(additional)
        || [&paths.source, &paths.ledger, &paths.library]
            .into_iter()
            .chain(paths.additional.iter().flat_map(Additional::inputs))
            .any(|p| !statvfs(p).is_ok_and(|s| s.f_flag.contains(StatVfsMountFlags::RDONLY)))
    {
        eprintln!("Usage: stage_legacy GUID [--additional | --historical] with all inputs mounted read-only");
        std::process::exit(2);
    }
    match stage(&paths, &args[1]).await {
        Ok(c) => println!(
            "{}",
            json!({"complete":true,"staged":c.staged,"previous":c.previous,"rejected":c.rejected})
        ),
        Err(_) => {
            eprintln!("Staging failed. Keep the stage isolated and recheck the pinned inputs and file identities.");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn fixture() -> Result<(tempfile::TempDir, Paths)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let p = Paths {
            source: root.join("catalog.db"),
            ledger: root.join("ledger.db"),
            library: root.join("Library"),
            stage: root.join("stage"),
            additional: None,
        };
        fs::create_dir(&p.stage)?;
        fs::set_permissions(&p.stage, fs::Permissions::from_mode(0o700))?;
        fs::create_dir(&p.library)?;
        fs::create_dir(p.library.join("actual"))?;
        symlink("actual", p.library.join("alias"))?;
        drop(Database::open(&p.source)?);
        let original = Connection::open(&p.source)?;
        let ledger = Connection::open(&p.ledger)?;
        ledger.execute_batch("CREATE TABLE source(catalog TEXT,guid TEXT);
         CREATE TABLE plan(seq INTEGER PRIMARY KEY,id TEXT UNIQUE,owner TEXT,path TEXT,size INTEGER,ino INTEGER,dev INTEGER,root TEXT);
         CREATE TABLE checks(seq INTEGER PRIMARY KEY,id TEXT UNIQUE,result TEXT,size INTEGER,sha256 BLOB,live_stamp TEXT,reference_stamp TEXT);")?;
        original.execute(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
            VALUES('item','tv','test',?1,'now','now')",
            [p.library.to_str()],
        )?;
        for (n, id) in [
            "good",
            "later",
            "mismatch",
            "changed",
            "alias/episode",
            "wrongowner",
            "old",
            "held",
            "wrongstamp",
            "samedevice",
            "xxx/video",
        ]
        .iter()
        .enumerate()
        {
            let path = p.library.join(id);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, b"input")?;
            let a = stamp(&path.metadata()?);
            let mut b = a;
            if *id != "samedevice" {
                b[0] += 1;
            }
            let archived = if *id == "old" {
                1
            } else if *id == "held" {
                2
            } else {
                0
            };
            original.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,superseded)
             VALUES(?1,'item',?2,?3,?4,?5,'2026-01-01T00:00:00Z',?6)",params![id,path.to_str(),a[2],a[0],a[1],archived])?;
            let owner = if *id == "wrongowner" { "other" } else { "item" };
            ledger.execute(
                "INSERT INTO plan VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    n,
                    id,
                    owner,
                    path.to_str(),
                    a[2],
                    a[1],
                    a[0],
                    p.library.to_str()
                ],
            )?;
            let digest = ring::digest::digest(
                &SHA256,
                if *id == "mismatch" {
                    b"wrong"
                } else {
                    b"input"
                },
            );
            let mut live = a;
            if *id == "wrongstamp" {
                live[3] -= 1;
            }
            if *id == "changed" {
                fs::write(&path, b"updated")?;
            }
            ledger.execute(
                "INSERT INTO checks VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    n,
                    id,
                    if *id == "later" { "pending" } else { "matched" },
                    a[2],
                    digest.as_ref(),
                    json!(live).to_string(),
                    json!(b).to_string()
                ],
            )?;
        }
        original.execute("INSERT INTO postprocess_jobs(id,module_id,catalog_item_id,media_file_id,job_kind,status,created_at,updated_at)
            VALUES('blocked','subtitles','item','good','subtitle_fetch','blocked','now','now')",[])?;
        drop(original);
        ledger.execute(
            "INSERT INTO source VALUES(?1,'123')",
            [hash(&mut File::open(&p.source)?)?],
        )?;
        Ok((tmp, p))
    }

    fn supplemental_fixture() -> Result<(tempfile::TempDir, Paths)> {
        let (tmp, mut p) = fixture()?;
        let root = p.source.parent().unwrap();
        let extra = Additional {
            inventory: root.join("piece-evidence.json"),
            db: root.join("supplemental.db"),
            historical: None,
        };
        let info = "a".repeat(40);
        let meta = "b".repeat(64);
        Connection::open(&p.source)?.execute(
            "UPDATE media_files SET source_info_hash=?1 WHERE id='good'",
            [info.to_uppercase()],
        )?;
        let catalog = hash(&mut File::open(&p.source)?)?;
        let ledger = Connection::open(&p.ledger)?;
        ledger.execute("UPDATE source SET catalog=?1", [&catalog])?;
        ledger.execute(
            "UPDATE checks SET result='no_reference' WHERE id IN ('good','later')",
            [],
        )?;
        let proof = Connection::open(&extra.db)?;
        proof.execute_batch("CREATE TABLE source(catalog TEXT,inventory TEXT,guid TEXT);
            CREATE TABLE holds(media_file_id TEXT PRIMARY KEY,reason TEXT);
            CREATE TABLE verified(media_file_id TEXT PRIMARY KEY,sha256 BLOB,dev INTEGER,ino INTEGER,
            size_bytes INTEGER,mtime_ns INTEGER,ctime_ns INTEGER,stat_token TEXT,snapshot_token TEXT,
            source TEXT,verified_at INTEGER,info_hash TEXT,file_index INTEGER,payload_path TEXT,metainfo_sha256 TEXT);")?;
        let mut items = Vec::new();
        for (idx, id) in ["good", "later"].iter().enumerate() {
            let path = p.library.join(id);
            let m = path.metadata()?;
            let s = stamp(&m);
            let alias = format!("downloads/{id}");
            let slot = json!({"hash":info,"index":idx,"file_size":s[2],
                "path":format!("/data/{alias}"),"info_sha256":meta});
            let historical = idx == 1;
            let old = if historical {
                vec![slot.clone()]
            } else {
                Vec::new()
            };
            items.push(json!({"id":id,"path":path,"size_bytes":s[2],"dev":s[0],"ino":s[1],
                "source_info_hash":(!historical).then_some(&info),"current":[slot],"historical":old}));
            let value = token(&m);
            let snapshot =
                historical.then(|| format!("{}:{}", s[0] + 1, value.split_once(':').unwrap().1));
            let source = if historical {
                "snapshot_alias"
            } else {
                "catalog_hash"
            };
            proof.execute(
                "INSERT INTO verified VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11,?12,?13,?14)",
                params![
                    id,
                    ring::digest::digest(&SHA256, b"input").as_ref(),
                    s[0],
                    s[1],
                    s[2],
                    s[4],
                    s[3],
                    value,
                    snapshot,
                    source,
                    info,
                    idx,
                    alias,
                    meta
                ],
            )?;
        }
        fs::write(
            &extra.inventory,
            serde_json::to_vec(&json!({"items":items}))?,
        )?;
        proof.execute(
            "INSERT INTO source VALUES(?1,?2,'123')",
            params![catalog, hash(&mut File::open(&extra.inventory)?)?],
        )?;
        p.additional = Some(extra);
        Ok((tmp, p))
    }

    fn historical_fixture(alias: bool) -> Result<(tempfile::TempDir, Paths)> {
        let (tmp, mut p) = supplemental_fixture()?;
        let extra = p.additional.as_mut().unwrap();
        let root = p.source.parent().unwrap();
        let history = Historical {
            manifest: root.join("imports.json"),
            db: root.join("arr.db"),
        };
        let path = p.library.join("later");
        let info = "a".repeat(40);
        let payload = "/data/downloads/later";
        let source = Connection::open(&p.source)?;
        source.execute(
            "INSERT INTO external_ids VALUES('series','item','TVDB','42')",
            [],
        )?;
        if alias {
            let sibling = p.library.join("sibling");
            fs::hard_link(&path, &sibling)?;
            source.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,source_info_hash,imported_at)
                SELECT 'sibling',catalog_item_id,?1,size_bytes,dev,ino,?2,imported_at FROM media_files WHERE id='later'",
                params![sibling.to_str(),info])?;
            source.execute("INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,source_transfer_hash,modified_at)
                SELECT ?1,dev,ino,2,size_bytes,?2,'now' FROM media_files WHERE id='later'",params![payload,info])?;
        }
        drop(source);
        let catalog = hash(&mut File::open(&p.source)?)?;
        for db in [&p.ledger, &extra.db] {
            Connection::open(db)?.execute("UPDATE source SET catalog=?1", [&catalog])?;
        }
        let m = path.metadata()?;
        let s = stamp(&m);
        let grabs = if alias { vec![] } else { vec![12] };
        let manifest = json!({
            "hashes":{"/copy/monarr.db":catalog, "/review/piece-evidence.json":hash(&mut File::open(&extra.inventory)?)?,
                "/oldsonarr/sonarr.db":"1".repeat(64), "/oldsonarr/sonarr.db-wal":"2".repeat(64),
                "/radarr/radarr.db":"3".repeat(64)},
            "candidates":[{"media_file_id":"later","catalog_item_id":"item","application":"sonarr",
                "source_id":1,"external_scheme":"tvdb","external_id":42,"source_file_id":2,
                "source_episode_id":3,"source_history_id":4,"original_download_id":info,
                "source_imported_at":"2026-12-01","grab_history_ids":grabs,"recorded_path":path,
                "payload_path":payload,"file_index":1,"dev":s[0],"ino":s[1],"size_bytes":s[2],
                "metainfo_sha256":"b".repeat(64)}]
        });
        fs::write(&history.manifest, serde_json::to_vec(&manifest)?)?;
        fs::copy(&extra.db, &history.db)?;
        Connection::open(&extra.db)?
            .execute("DELETE FROM verified WHERE media_file_id='later'", [])?;
        let proof = Connection::open(&history.db)?;
        proof.execute_batch(
            "ALTER TABLE source ADD COLUMN arr_manifest TEXT;
            DELETE FROM verified WHERE media_file_id='good'",
        )?;
        proof.execute(
            "UPDATE source SET arr_manifest=?1",
            [hash(&mut File::open(&history.manifest)?)?],
        )?;
        proof.execute(
            "UPDATE verified SET snapshot_token=NULL,source=?1,stat_token=?2,ctime_ns=?3",
            params![
                if alias {
                    "arr_import_alias"
                } else {
                    "arr_grab_import"
                },
                token(&m),
                s[3]
            ],
        )?;
        extra.historical = Some(history);
        Ok((tmp, p))
    }

    #[tokio::test]
    async fn historical_import_checks_all_ledgers_and_manifest() -> Result<()> {
        let (_tmp, p) = historical_fixture(false)?;
        let extra = p.additional.as_ref().unwrap();
        let h = extra.historical.as_ref().unwrap();
        let prior = fs::read(&extra.db)?;
        for edit in [
            "UPDATE source SET guid='456'",
            "UPDATE verified SET media_file_id='later'",
        ] {
            Connection::open(&extra.db)?.execute(edit, [])?;
            assert!(stage(&p, "123").await.is_err());
            fs::write(&extra.db, &prior)?;
        }
        let m = p.library.join("later").metadata()?;
        Connection::open(&extra.db)?.execute(
            "UPDATE verified SET dev=?1,ino=?2,sha256=zeroblob(32)",
            params![m.dev(), m.ino()],
        )?;
        assert!(stage(&p, "123").await.is_err());
        fs::write(&extra.db, &prior)?;
        let ledger = Connection::open(&p.ledger)?;
        ledger.execute("UPDATE checks SET result='matched' WHERE id='later'", [])?;
        assert!(stage(&p, "123").await.is_err());
        ledger.execute(
            "UPDATE checks SET result='no_reference' WHERE id='later'",
            [],
        )?;
        let raw = fs::read(&h.manifest)?;
        let mut doc: Value = serde_json::from_slice(&raw)?;
        doc["candidates"][0]["external_id"] = json!(99);
        fs::write(&h.manifest, serde_json::to_vec(&doc)?)?;
        assert!(stage(&p, "123").await.is_err());
        let update_manifest = || -> Result<()> {
            Connection::open(&h.db)?.execute(
                "UPDATE source SET arr_manifest=?1",
                [hash(&mut File::open(&h.manifest)?)?],
            )?;
            Ok(())
        };
        update_manifest()?;
        assert!(stage(&p, "123").await.is_err());
        fs::write(&h.manifest, &raw)?;
        update_manifest()?;
        assert!(fs::read_dir(&p.stage)?.next().is_none());
        assert_eq!(stage(&p, "123").await?.staged, 1);
        assert_eq!(stage(&p, "123").await?.previous, 1);
        Connection::open(&h.db)?.execute("UPDATE verified SET verified_at=2", [])?;
        assert!(stage(&p, "123").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn historical_alias_requires_both_sibling_and_transfer_index() -> Result<()> {
        let (_tmp, p) = historical_fixture(true)?;
        let h = p.additional.as_ref().unwrap().historical.as_ref().unwrap();
        let proof = Connection::open(&h.db)?;
        proof.execute("UPDATE verified SET source='arr_grab_import'", [])?;
        assert!(stage(&p, "123").await.is_err());
        proof.execute("UPDATE verified SET source='arr_import_alias'", [])?;
        assert_eq!(stage(&p, "123").await?.staged, 1);
        let db = p.stage.join("monarr.db");
        Connection::open(&db)?
            .execute("UPDATE inode_index SET source_transfer_hash='wrong'", [])?;
        assert_eq!(
            stage(&p, "123").await.unwrap_err().to_string(),
            "stage mapping changed"
        );
        Connection::open(&db)?.execute(
            "UPDATE inode_index SET source_transfer_hash=?1",
            ["a".repeat(40)],
        )?;
        assert_eq!(stage(&p, "123").await?.previous, 1);
        Connection::open(&db)?
            .execute("UPDATE media_files SET superseded=1 WHERE id='sibling'", [])?;
        assert_eq!(
            stage(&p, "123").await.unwrap_err().to_string(),
            "stage mapping changed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn stages_only_supplemental_files_and_pins_the_exact_evidence() -> Result<()> {
        let (_tmp, mut p) = supplemental_fixture()?;
        let first = stage(&p, "123").await?;
        assert_eq!((first.staged, first.rejected), (2, 0));
        let second = stage(&p, "123").await?;
        assert_eq!((second.staged, second.previous), (0, 2));
        let extra = p.additional.take().unwrap();
        assert!(stage(&p, "123").await.is_err());
        let marker: Value = serde_json::from_slice(&fs::read(p.stage.join("identity.json"))?)?;
        assert_eq!(
            marker["additional"]["inventory"],
            hash(&mut File::open(&extra.inventory)?)?
        );
        assert_eq!(
            marker["additional"]["supplemental"],
            hash(&mut File::open(&extra.db)?)?
        );
        Connection::open(&extra.db)?.execute("UPDATE verified SET verified_at=2", [])?;
        p.additional = Some(extra);
        assert!(stage(&p, "123").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_conflicting_proof_before_copying_anything() -> Result<()> {
        let (_tmp, p) = supplemental_fixture()?;
        let extra = p.additional.as_ref().unwrap();
        let initial = fs::read(&extra.db)?;
        for edit in [
            "UPDATE source SET guid='456'",
            "UPDATE source SET inventory='wrong'",
            "UPDATE source SET catalog='wrong'",
            "UPDATE verified SET snapshot_token=stat_token",
            "UPDATE verified SET snapshot_token=NULL WHERE source='snapshot_alias'",
            "UPDATE verified SET snapshot_token=stat_token WHERE source='snapshot_alias'",
            "UPDATE verified SET file_index=99",
            "UPDATE verified SET info_hash=lower(hex(zeroblob(20)))",
            "UPDATE verified SET ctime_ns=0",
            "UPDATE verified SET payload_path='downloads/other'",
            "UPDATE verified SET metainfo_sha256=lower(hex(zeroblob(32)))",
            "INSERT INTO holds VALUES('later','conflicting evidence')",
        ] {
            Connection::open(&extra.db)?.execute(edit, [])?;
            assert!(stage(&p, "123").await.is_err(), "{edit}");
            assert!(fs::read_dir(&p.stage)?.next().is_none());
            fs::write(&extra.db, &initial)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejects_overlap_and_rechecks_original_catalog_and_live_bytes() -> Result<()> {
        let (_tmp, p) = supplemental_fixture()?;
        let ledger = Connection::open(&p.ledger)?;
        ledger.execute("UPDATE checks SET result='matched' WHERE id='later'", [])?;
        assert!(stage(&p, "123").await.is_err());
        ledger.execute(
            "UPDATE checks SET result='no_reference' WHERE id='later'",
            [],
        )?;
        let extra = p.additional.as_ref().unwrap();
        Connection::open(&extra.db)?.execute(
            "UPDATE verified SET sha256=zeroblob(32) WHERE media_file_id='good'",
            [],
        )?;
        fs::write(p.library.join("later"), b"changed")?;
        let result = stage(&p, "123").await?;
        assert_eq!((result.staged, result.rejected), (0, 2));
        let (_tmp, p) = supplemental_fixture()?;
        Connection::open(&p.source)?.execute(
            "UPDATE media_files SET source_info_hash=NULL WHERE id='good'",
            [],
        )?;
        let catalog = hash(&mut File::open(&p.source)?)?;
        for path in [&p.ledger, &p.additional.as_ref().unwrap().db] {
            Connection::open(path)?.execute("UPDATE source SET catalog=?1", [&catalog])?;
        }
        assert!(stage(&p, "123").await.is_err());
        assert!(fs::read_dir(&p.stage)?.next().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn bound_only_incremental_and_no_job_change() -> Result<()> {
        let (_tmp, p) = fixture()?;
        let pinned = hash(&mut File::open(&p.source)?)?;
        assert!(stage(&p, "321").await.is_err());
        assert!(!p.stage.join("monarr.db").exists());
        let first = stage(&p, "123").await?;
        assert_eq!((first.staged, first.previous, first.rejected), (1, 0, 9));
        Connection::open(&p.ledger)?
            .execute("UPDATE checks SET result='matched' WHERE id='later'", [])?;
        let second = stage(&p, "123").await?;
        assert_eq!((second.staged, second.previous, second.rejected), (1, 1, 9));
        {
            let db = Connection::open(p.stage.join("monarr.db"))?;
            assert!(db.query_row("SELECT count(*)=2 FROM media_file_revisions WHERE media_file_id IN ('good','later')",[],|r|r.get::<_,bool>(0))?);
            assert!(db.query_row(
                "SELECT status='blocked' AND attempts=0 FROM postprocess_jobs WHERE id='blocked'",
                [],
                |r| r.get::<_, bool>(0)
            )?);
        }
        assert_eq!(hash(&mut File::open(&p.source)?)?, pinned);
        Connection::open(&p.ledger)?.execute("UPDATE source SET guid='456'", [])?;
        assert!(stage(&p, "456").await.is_err());
        Connection::open(&p.ledger)?.execute("UPDATE source SET guid='123'", [])?;
        fs::write(p.library.join("good"), b"broken")?;
        assert!(stage(&p, "123").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn refuses_unowned_stage_competing_writer_and_changed_source() -> Result<()> {
        let (_tmp, p) = fixture()?;
        let lock = File::open(&p.stage)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        assert!(stage(&p, "123").await.is_err());
        drop(lock);
        let db = p.stage.join("monarr.db");
        symlink(&p.source, &db)?;
        assert!(stage(&p, "123").await.is_err());
        fs::remove_file(&db)?;
        fs::copy(&p.source, &db)?;
        assert!(stage(&p, "123").await.is_err());
        fs::remove_file(&db)?;
        Connection::open(&p.source)?
            .execute("UPDATE media_files SET size_bytes=10 WHERE id='good'", [])?;
        assert!(stage(&p, "123").await.is_err());
        assert!(fs::read_dir(&p.stage)?.next().is_none());
        Ok(())
    }
}
