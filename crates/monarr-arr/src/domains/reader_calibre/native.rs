//! Read-only Calibre catalog snapshot. Never open a write connection or load extensions.
use super::*;
use monarr_db::rusqlite::{Connection, OpenFlags};

/// Return the catalog's identifiers and format names for one book. This
/// reads metadata only and does not verify the bytes of any ebook file.
pub fn inspect(library: &Path, id: u64) -> Result<Value> {
    validate_canonical_dir(library, "calibre library directory")?;
    let path = library.join("metadata.db");
    validate_regular_non_symlink_file(&path, "calibre metadata.db")?;
    if id == 0 || id > i64::MAX as u64 {
        return Err(MonarrError::Policy("invalid Calibre book ID".into()));
    }
    snapshot(&path, id as i64)
        .map_err(|e| MonarrError::Database(format!("Calibre snapshot failed: {e}")))
}

fn snapshot(path: &Path, id: i64) -> monarr_db::rusqlite::Result<Value> {
    use monarr_db::rusqlite::Error::InvalidQuery;
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let tx = db.transaction()?;
    let matches: i64 = tx.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM books WHERE id=?1 LIMIT 2)",
        [id],
        |r| r.get(0),
    )?;
    match matches {
        0 => return Ok(serde_json::json!([])),
        1 => (),
        _ => return Err(InvalidQuery),
    }
    let mut identifiers = serde_json::Map::new();
    // SQLite substr(TEXT) stops at a NUL. Reject the entire value instead
    // of accepting a prefix as a matching identifier or format.
    let mut statement = tx.prepare(
        "SELECT CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                CASE WHEN length(CAST(val AS BLOB)) <= 1024 THEN val END
         FROM identifiers WHERE book=?1 LIMIT 129",
    )?;
    let mut rows = statement.query([id])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let val: String = row.get(1)?;
        if identifiers.len() >= 128
            || key.is_empty()
            || key.contains('\0')
            || val.contains('\0')
            || identifiers.insert(key, Value::String(val)).is_some()
        {
            return Err(InvalidQuery);
        }
    }
    let mut formats = Vec::new();
    let mut statement = tx.prepare(
        "SELECT CASE WHEN length(CAST(format AS BLOB)) <= 32 THEN format END
         FROM data WHERE book=?1 LIMIT 129",
    )?;
    let mut rows = statement.query([id])?;
    while let Some(row) = rows.next()? {
        let format: String = row.get(0)?;
        if formats.len() >= 128
            || format.is_empty()
            || !format
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(InvalidQuery);
        }
        formats.push(format);
    }
    Ok(serde_json::json!([{"id":id,"identifiers":identifiers,"formats":formats}]))
}

#[test]
fn native_calibre_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.join("metadata.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE books(id INTEGER PRIMARY KEY);
        CREATE TABLE identifiers(book INTEGER,type TEXT,val TEXT);
        CREATE TABLE data(book INTEGER,format TEXT);
        INSERT INTO books VALUES(42);
        INSERT INTO identifiers VALUES(42,'isbn','123');
        INSERT INTO data VALUES(42,'EPUB');",
    )
    .unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    let book = inspect(&root, 42).unwrap();
    assert_eq!(book[0]["identifiers"]["isbn"], "123");
    assert_eq!(book[0]["formats"][0], "EPUB");
    assert_eq!(inspect(&root, 9).unwrap(), serde_json::json!([]));
    assert_eq!(fs::read(&path).unwrap(), before);
    let db = Connection::open(&path).unwrap();
    db.execute("UPDATE identifiers SET val=?1", ["123\0other"])
        .unwrap();
    assert!(inspect(&root, 42).is_err());
}
