//! A marker protects against restoring a whole older journal. A seal also
//! detects losing just a row from a season, even if the marker still agrees.
//! The SQLite transaction that advances the generation also stores the seal.
//! The pool key and the enrolled operator remain trusted.

use super::{content::MAX_FILE, db, hold, params, Connection, Digest, Hash, Sha256};
use ring::hmac;
use std::io;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Protection {
    Empty,
    Legacy(Hash),
    Sealed(Hash),
    Damaged,
}

// Hash fixed-width fields in primary key order. Stream the metadata only
// when opening a pool or changing the protected set, never per payload block.
fn digest(conn: &Connection) -> io::Result<Hash> {
    let mut stmt = conn
        .prepare("SELECT size,tag FROM protected_files ORDER BY size,tag")
        .map_err(db)?;
    let mut rows = stmt.query([]).map_err(db)?;
    let mut hash = Sha256::new();
    let mut any = false;
    while let Some(row) = rows.next().map_err(db)? {
        let size: u64 = row.get(0).map_err(db)?;
        let tag: String = row.get(1).map_err(db)?;
        if !(1..=MAX_FILE).contains(&size)
            || tag.len() != 64
            || !tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(hold());
        }
        any = true;
        hash.update(size.to_be_bytes());
        hash.update(tag.as_bytes());
    }
    // Neither v3 nor v4 is issued until at least one identity is protected.
    if !any {
        return Err(hold());
    }
    Ok(hash.finalize().into())
}

fn message(pool: &str, generation: &str, hash: &Hash) -> Vec<u8> {
    [
        b"monarr-storage/protected-files/v4\0".as_slice(),
        pool.as_bytes(),
        generation.as_bytes(),
        hash.as_slice(),
    ]
    .concat()
}

impl Protection {
    pub(super) fn write_hold(self) -> Option<&'static str> {
        match self {
            Self::Legacy(_) => Some("legacy_protections"),
            Self::Damaged => Some("protection_integrity"),
            _ => None,
        }
    }

    pub(super) fn check(
        conn: &Connection,
        key: &hmac::Key,
        pool: &str,
        generation: &str,
        version: i64,
    ) -> io::Result<Self> {
        // A schema downgrade cannot opt back into the unsealed v3 path.
        let column: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('pool') WHERE name='protection_seal')",
                [],
                |row| row.get(0),
            )
            .map_err(db)?;
        if column != (version == 4) {
            return Err(hold());
        }
        if version < 3 {
            let any: bool = conn
                .query_row("SELECT EXISTS(SELECT 1 FROM protected_files)", [], |row| {
                    row.get(0)
                })
                .map_err(db)?;
            return if any { Err(hold()) } else { Ok(Self::Empty) };
        }
        let hash = digest(conn)?;
        if version == 3 {
            return Ok(Self::Legacy(hash));
        }
        let seal: Vec<u8> = conn
            .query_row(
                "SELECT protection_seal FROM pool WHERE id=?1",
                [pool],
                |row| row.get(0),
            )
            .map_err(db)?;
        hmac::verify(key, &message(pool, generation, &hash), &seal).map_err(|_| hold())?;
        Ok(Self::Sealed(hash))
    }

    // Each commit uses a fresh generation. Ordinary writer reservations
    // reuse the already verified digest, signing only the new generation.
    pub(super) fn advance(
        self,
        tx: &rusqlite::Transaction<'_>,
        key: &hmac::Key,
        pool: &str,
        generation: &str,
        changed: bool,
    ) -> io::Result<Self> {
        let hash = match self {
            Self::Empty if !changed => return Ok(self),
            Self::Sealed(hash) if !changed => hash,
            Self::Sealed(_) => digest(tx)?,
            Self::Legacy(_) | Self::Empty if changed => {
                let hash = digest(tx)?;
                if matches!(self, Self::Legacy(expected) if expected != hash) {
                    return Err(hold());
                }
                tx.execute_batch(
                    "ALTER TABLE pool ADD COLUMN protection_seal BLOB;
                     PRAGMA user_version=4;",
                )
                .map_err(db)?;
                hash
            }
            _ => return Err(hold()),
        };
        let seal = hmac::sign(key, &message(pool, generation, &hash));
        if tx
            .execute(
                "UPDATE pool SET protection_seal=?1 WHERE id=?2",
                params![seal.as_ref(), pool],
            )
            .map_err(db)?
            != 1
        {
            return Err(hold());
        }
        Ok(Self::Sealed(hash))
    }
}
