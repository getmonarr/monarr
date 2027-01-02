//! Metadata-only recovery. Never include a payload directory in a backup.
use super::*;
use crate::db::migrate_swarm_db;
use monarr_core::MonarrError;
use rusqlite::{Connection, OpenFlags};

fn check_rows(conn: &Connection, version: i64) {
    let number = |sql| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(number("PRAGMA user_version"), version);
    assert_eq!(
        number("PRAGMA application_id"),
        i64::from(SWARM_DB_APPLICATION_ID)
    );
    assert_eq!(
        number("SELECT count(*) FROM swarm_schema_migrations"),
        version
    );
    assert_eq!(
        number(
            "SELECT count(*) FROM swarm_staged_torrents
                WHERE generation='0123456789abcdef0123456789abcdef' AND verified_map=x'80'
                  AND total_pieces=2 AND verified_pieces=1 AND state='paused'"
        ),
        1
    );
    assert_eq!(
        number(
            "SELECT count(*) FROM swarm_requests
                WHERE request_id='request' AND escrow_mbp=19 AND burn_mbp=1 AND status='open'"
        ),
        1
    );
    assert_eq!(
        number(
            "SELECT count(*) FROM swarm_standing_leases
                WHERE member_id='member' AND lease_id='lease' AND revoked_at IS NOT NULL"
        ),
        1
    );
    if version == 5 {
        assert_eq!(
            number(
                "SELECT count(*) FROM pragma_table_info('swarm_staged_torrents')
                    WHERE name='submission_marker'"
            ),
            0
        );
    } else {
        assert_eq!(
            number("SELECT submission_marker IS NULL FROM swarm_staged_torrents"),
            1
        );
    }
    if version >= 7 {
        assert_eq!(
            number("SELECT broker_seed IS NULL FROM swarm_staged_torrents"),
            1
        );
    }
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

pub(super) fn private_snapshot(path: &Path) -> Connection {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    let integrity: String = conn
        .pragma_query_value(None, "integrity_check", |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    conn
}

fn check_snapshot(path: &Path) {
    check_rows(&private_snapshot(path), 5);
}

#[test]
fn future_schemas_are_refused_without_downgrade() {
    let tmp = TempDir::new().unwrap();
    for (name, id, supported) in [
        ("swarm.db", SWARM_DB_APPLICATION_ID, SWARM_DB_SCHEMA_VERSION),
        (
            "swarm_catalog.db",
            SWARM_CATALOG_APPLICATION_ID,
            SWARM_CATALOG_SCHEMA_VERSION,
        ),
    ] {
        let path = tmp.path().join(name);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "application_id", id).unwrap();
        conn.pragma_update(None, "user_version", supported + 1)
            .unwrap();
        conn.execute_batch("CREATE TABLE future(id INTEGER); INSERT INTO future VALUES(42);")
            .unwrap();
        drop(conn);
        let error = if id == SWARM_DB_APPLICATION_ID {
            SwarmDb::open(&path).err().unwrap()
        } else {
            SwarmCatalogDb::open(&path).err().unwrap()
        };
        assert!(
            error.to_string().contains("newer than supported"),
            "{error}"
        );
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA query_only=ON;")
            .unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, supported + 1);
        assert_eq!(
            conn.query_row("SELECT id FROM future", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            42
        );
        assert!(!tmp
            .path()
            .join(format!("{name}.pre-v{supported}.bak"))
            .exists());
    }
    assert_no_shm_files(tmp.path());
}

#[tokio::test]
async fn v5_interrupted_upgrade_retry_and_restore() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("swarm.db");
    let backup = tmp.path().join("swarm.db.pre-v6.bak");
    let v5 = SwarmDb::open_with_migration(&path, 5, migrate_swarm_db).unwrap();
    v5.call_conn(|conn| {
        conn.execute(
            "INSERT INTO swarm_staged_torrents(info_hash_v1,info_hash_v2,total_bytes,added_at,
             generation,verified_map,total_pieces,verified_pieces)
             VALUES(?1,?2,32768,1767225600,'0123456789abcdef0123456789abcdef',x'80',2,1)",
            rusqlite::params!["a".repeat(40), "b".repeat(64)],
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO swarm_requests(request_id,requester_id,media_kind,title,quality_contract_json,
             escrow_mbp,burn_mbp,status,expires_at,signed_manifest_json,updated_at)
             VALUES('request','member','movie','fixture','{}',19,1,'open','2026-02-01','{}','2026-01-01');
             INSERT INTO swarm_standing_leases(lease_id,member_id,standing,capabilities_json,
             witness_sigs_json,raw_token,issued_at,expires_at,revoked_at)
             VALUES('lease','member','active','[]','[]','fixture','2026-01-01','2026-02-01','2026-01-02');"
        ).unwrap();
        check_rows(conn, 5);
        Ok(())
    }).await.unwrap();
    drop(v5);

    // An occupied, non-file backup destination must prevent the upgrade.
    fs::create_dir(&backup).unwrap();
    let failure = SwarmDb::open_with_migration(&path, 6, migrate_swarm_db)
        .err()
        .unwrap();
    assert!(
        failure.to_string().contains("pre-migration backup path"),
        "{failure}"
    );
    assert!(!fs::read_dir(tmp.path()).unwrap().any(|e| e
        .unwrap()
        .path()
        .extension()
        .is_some_and(|x| x == "tmp")));
    fs::remove_dir(&backup).unwrap();

    // Run the real DDL, then interrupt the exclusive transaction before commit.
    let failure = SwarmDb::open_with_migration(&path, 6, |conn, from, to| {
        check_rows(conn, 5);
        migrate_swarm_db(conn, from, to)?;
        Err(MonarrError::Database("injected interruption".into()))
    })
    .err()
    .unwrap();
    assert!(failure.to_string().contains("injected interruption"));
    check_snapshot(&backup);
    let restored = tmp.path().join("restored.db");
    fs::copy(&backup, &restored).unwrap();
    check_snapshot(&restored);

    // Retry through v6 on the original. Upgrade the independent restore directly.
    let v6 = SwarmDb::open_with_migration(&path, 6, migrate_swarm_db).unwrap();
    v6.call_conn(|conn| {
        check_rows(conn, 6);
        Ok(())
    })
    .await
    .unwrap();
    drop(v6);
    check_snapshot(&backup);
    for file in [&path, &restored] {
        let current = SwarmDb::open(file).unwrap();
        current
            .call_conn(|conn| {
                check_rows(conn, SWARM_DB_SCHEMA_VERSION);
                Ok(())
            })
            .await
            .unwrap();
        drop(current);
        assert!(SwarmDb::open_with_migration(file, 6, migrate_swarm_db).is_err());
    }
    check_snapshot(&backup);
    assert_no_shm_files(tmp.path());
}
