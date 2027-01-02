//! An owner that only understands v1 grants cannot administer a profile
//! containing follow or Web delegations. Set the floor with the first approval,
//! in the same transaction. Never lower it on disable or revocation.
use super::{Journal, Result};

const INVALID: &str = "invalid_follow_journal";
const PIN: &str = "follow_format";
const FORMAT: &str = "bindings.v2";

impl Journal {
    pub(super) fn check_follow_format(&self) -> Result<bool> {
        let (version, grants, tables): (u32, bool, u32) = self
            .db
            .query_row(
                "SELECT (SELECT user_version FROM pragma_user_version),
                 EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='reader_grants'),
                 (SELECT COUNT(*) FROM sqlite_schema
                  WHERE type='table' AND name IN ('follow_heads','follow_operations'))",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|_| INVALID)?;
        let pinned = self.check_pin(PIN, FORMAT).map_err(|_| INVALID)?;
        match (version, pinned, grants, tables) {
            (1, false, _, 0) => Ok(false),
            (2, true, true, 2) => Ok(true),
            _ => Err(INVALID),
        }
    }

    pub(crate) fn enable_follow_format(&self) -> Result<()> {
        if self.db.is_autocommit() {
            return Err(INVALID);
        }
        if !self.check_follow_format()? {
            self.db.execute_batch(
                "CREATE TABLE follow_heads(
                     actor TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL
                 );
                 CREATE TABLE follow_operations(
                     actor TEXT NOT NULL, sequence INTEGER NOT NULL CHECK (sequence > 0),
                     subject TEXT NOT NULL, request_id TEXT NOT NULL, confirmation TEXT UNIQUE NOT NULL,
                     record TEXT NOT NULL,
                     PRIMARY KEY(actor, sequence), UNIQUE(subject, request_id)
                 );
                 PRAGMA user_version=2;",
            ).map_err(|_| INVALID)?;
            self.pin(PIN, FORMAT)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn interrupted_approval_keeps_v1_and_incomplete_or_future_formats_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let db = Journal::open(path).unwrap();
        db.db
            .execute_batch("CREATE TABLE reader_grants(id TEXT PRIMARY KEY)")
            .unwrap();
        assert!(!db.check_follow_format().unwrap());
        assert!(db.enable_follow_format().is_err());
        {
            let _rollback = db.db.unchecked_transaction().unwrap();
            db.enable_follow_format().unwrap();
            assert!(db.check_follow_format().unwrap());
        }
        assert!(!db.check_follow_format().unwrap());
        let tx = db.db.unchecked_transaction().unwrap();
        db.enable_follow_format().unwrap();
        tx.commit().unwrap();
        drop(db);
        let db = Journal::open(path).unwrap();
        assert!(db.check_follow_format().unwrap());
        for sabotage in [
            "PRAGMA user_version=1",
            "PRAGMA user_version=3",
            "DROP TABLE follow_heads",
            "DROP TABLE follow_operations",
            "DROP TABLE reader_grants",
            "DELETE FROM pins WHERE kind='follow_format'",
            "UPDATE pins SET signature='invalid' WHERE kind='follow_format'",
        ] {
            let _rollback = db.db.unchecked_transaction().unwrap();
            db.db.execute_batch(sabotage).unwrap();
            assert_eq!(db.check_follow_format(), Err(INVALID));
        }
        drop(db);
        let file = path.join("bindings.db");
        Connection::open(&file)
            .unwrap()
            .execute_batch("DROP TABLE follow_operations")
            .unwrap();
        assert!(Journal::open(path).is_err());
        let db = Connection::open(file).unwrap();
        assert!(db.prepare("SELECT * FROM follow_operations").is_err());
    }
}
