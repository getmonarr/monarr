use super::{
    invalid, params, random_id, Connection, File, MetadataExt, OpenOptions, OpenOptionsExt,
    OptionalExtension, Path, Pool, Protection,
};
use std::fs;
use std::io::{self, ErrorKind, Write};

pub(super) fn db(err: rusqlite::Error) -> io::Error {
    if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
        return io::Error::new(
            ErrorKind::AlreadyExists,
            "storage claim conflicts with existing owner",
        );
    }
    io::Error::other("storage journal unavailable")
}

pub(super) struct Journal {
    pub conn: Connection,
    pub pool_id: String,
    pub key: ring::hmac::Key,
    pub generation: Option<String>,
    pub protection: Protection,
    pub fresh: bool,
}

pub(super) fn open(state: &Path, pool: &Pool, user: u32) -> io::Result<Journal> {
    let path = state.join("payload.db");
    for name in [
        "payload.db",
        "payload.db-wal",
        "payload.db-shm",
        "payload.db-journal",
        "lookup.key",
    ] {
        match fs::symlink_metadata(state.join(name)) {
            Ok(m) if m.is_file() && m.nlink() == 1 && m.uid() == user && m.mode() & 0o077 == 0 => {}
            Ok(_) => return Err(invalid("unexpected journal file attribute")),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    let key = state.join("lookup.key");
    if !path.try_exists()? {
        let mut secret = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&key)?;
        let mut bytes = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| invalid("randomness unavailable"))?;
        secret.write_all(&bytes)?;
        secret.sync_all()?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
            .sync_all()?;
        File::open(state)?.sync_all()?;
    }
    let bytes = fs::read(key)?;
    if bytes.len() != 32 {
        return Err(invalid("pool key unavailable"));
    }
    let secret = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &bytes);
    let mut conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db)?;
    let v: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(db)?;
    if !(0..=4).contains(&v) {
        return Err(invalid("unsupported storage journal version"));
    }
    if v == 0
        && conn
            .query_row("SELECT COUNT(*) FROM sqlite_schema", [], |r| {
                r.get::<_, u64>(0)
            })
            .map_err(db)?
            > 0
    {
        return Err(invalid("unrecognized storage journal"));
    }
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=FULL;
         PRAGMA foreign_keys=ON;
         PRAGMA trusted_schema=OFF;",
    )
    .map_err(db)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(db)?;
    if v == 0 {
        tx.execute_batch("
            CREATE TABLE pool (id TEXT PRIMARY KEY, dev TEXT NOT NULL, ino TEXT NOT NULL,
                fingerprint BLOB NOT NULL, generation TEXT NOT NULL);
            CREATE TABLE objects (
                id TEXT PRIMARY KEY, dev TEXT NOT NULL, ino TEXT NOT NULL, size INTEGER NOT NULL,
                tag TEXT UNIQUE NOT NULL, locator TEXT UNIQUE NOT NULL, UNIQUE(dev,ino)
            );
            CREATE TABLE bindings (
                owner TEXT PRIMARY KEY, id TEXT NOT NULL REFERENCES objects(id),
                locator TEXT NOT NULL, pending INTEGER NOT NULL CHECK (pending IN (0,1))
            );
            CREATE INDEX refs ON bindings(id);
            CREATE TABLE claims (
                owner TEXT PRIMARY KEY, id TEXT UNIQUE NOT NULL, size INTEGER NOT NULL, tag TEXT UNIQUE NOT NULL,
                locator TEXT UNIQUE NOT NULL, epoch TEXT, progress INTEGER NOT NULL DEFAULT 0,
                dev TEXT, ino TEXT, chain BLOB NOT NULL, UNIQUE(dev,ino)
            );
            PRAGMA user_version=2;
        ").map_err(db)?;
        let id = random_id();
        tx.execute(
            "INSERT INTO pool VALUES (?1,?2,?3,?4,?1)",
            params![
                id,
                pool.dev.to_string(),
                pool.ino.to_string(),
                ring::hmac::sign(&secret, id.as_bytes()).as_ref()
            ],
        )
        .map_err(db)?;
    }
    let id: String = tx
        .query_row(
            "SELECT id FROM pool WHERE dev=?1 AND ino=?2",
            params![pool.dev.to_string(), pool.ino.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?
        .ok_or_else(|| invalid("pool identity mismatch"))?;
    let fingerprint: Vec<u8> = tx
        .query_row("SELECT fingerprint FROM pool WHERE id=?1", [&id], |r| {
            r.get(0)
        })
        .map_err(db)?;
    ring::hmac::verify(&secret, id.as_bytes(), &fingerprint)
        .map_err(|_| invalid("pool key mismatch"))?;
    // A v1 pool lacks an independent allocation record. Never silently
    // declare a restored v1 journal to be current or rewrite its marker.
    let generation = if v == 1 {
        None
    } else {
        let value: String = tx
            .query_row("SELECT generation FROM pool WHERE id=?1", [&id], |r| {
                r.get(0)
            })
            .map_err(db)?;
        if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("invalid allocation generation"));
        }
        // The range check runs for every append. Avoid scanning every stored
        // object and every partial claim for each 16 KiB block. These indexes
        // add no new fields or payload data and leave legacy v1 pools alone.
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS objects_by_size ON objects(size);
             CREATE INDEX IF NOT EXISTS claims_by_size ON claims(size);
             CREATE INDEX IF NOT EXISTS bindings_by_locator ON bindings(locator,id);",
        )
        .map_err(db)?;
        // Only an empty pre-registration pool can initialize this table.
        // A missing table on later versions is damage.
        if v < 3 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS protected_files (
                    size INTEGER NOT NULL, tag TEXT NOT NULL, PRIMARY KEY(size,tag)
                 ) WITHOUT ROWID;",
            )
            .map_err(db)?;
        }
        Some(value)
    };
    // The key and pool identity above remain mandatory for reads. Damage to
    // the additional acquisition guard holds mutations without losing seeds.
    let protection = match generation.as_deref() {
        Some(generation) => {
            Protection::check(&tx, &secret, &id, generation, v).unwrap_or(Protection::Damaged)
        }
        None => Protection::Empty,
    };
    if generation.is_some() {
        // This auxiliary index stores no path names. A missing entry (including
        // pre-upgrade intents) holds new names conservatively until replay.
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS pending_links ON bindings(owner) WHERE pending=1;
             CREATE INDEX IF NOT EXISTS unassigned_claims ON claims(owner) WHERE dev IS NULL;
             CREATE TABLE IF NOT EXISTS pending_parents (
                 owner TEXT PRIMARY KEY, locator TEXT NOT NULL, parent TEXT NOT NULL
             ) WITHOUT ROWID;
             CREATE TRIGGER IF NOT EXISTS rekey_pending_link AFTER UPDATE OF locator ON bindings
                 WHEN NEW.pending=1
                 BEGIN UPDATE pending_parents SET locator=NEW.locator
                       WHERE owner=OLD.owner AND locator=OLD.locator; END;
             CREATE TRIGGER IF NOT EXISTS finish_pending_link AFTER UPDATE OF pending ON bindings
                 WHEN OLD.pending=1 AND NEW.pending=0
                 BEGIN DELETE FROM pending_parents WHERE owner=OLD.owner; END;
             CREATE TRIGGER IF NOT EXISTS finish_pending_create AFTER UPDATE OF dev ON claims
                 WHEN OLD.dev IS NULL AND NEW.dev IS NOT NULL
                 BEGIN DELETE FROM pending_parents WHERE owner=OLD.owner; END;",
        )
        .map_err(db)?;
    }
    tx.execute("UPDATE claims SET epoch=NULL", []).map_err(db)?;
    tx.commit().map_err(db)?;
    Ok(Journal {
        conn,
        pool_id: id,
        key: secret,
        generation,
        protection,
        fresh: v == 0,
    })
}
