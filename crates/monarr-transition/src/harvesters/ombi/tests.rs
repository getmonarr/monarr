use super::*;
use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;

const PINNED_OMBI_SCHEMA: &str = "
CREATE TABLE AspNetUsers (
    Id TEXT NOT NULL PRIMARY KEY,
    EpisodeRequestLimit INTEGER NULL,
    MovieRequestLimit INTEGER NULL,
    MusicRequestLimit INTEGER NULL,
    UserName TEXT NULL,
    Email TEXT NULL,
    PasswordHash TEXT NULL,
    SecurityStamp TEXT NULL,
    StreamingToken TEXT NULL
);
CREATE TABLE TvRequests (
    Id INTEGER NOT NULL PRIMARY KEY,
    TvDbId INTEGER NOT NULL
);
CREATE TABLE MovieRequests (
    Id INTEGER NOT NULL PRIMARY KEY,
    RequestedUserId TEXT NULL,
    RequestedDate TEXT NOT NULL,
    Approved INTEGER NOT NULL,
    Denied INTEGER NULL,
    Available INTEGER NOT NULL,
    TheMovieDbId INTEGER NOT NULL,
    DeniedReason TEXT NULL
);
CREATE TABLE ChildRequests (
    Id INTEGER NOT NULL PRIMARY KEY,
    ParentRequestId INTEGER NOT NULL,
    RequestedUserId TEXT NULL,
    RequestedDate TEXT NOT NULL,
    Approved INTEGER NOT NULL,
    Denied INTEGER NULL,
    Available INTEGER NOT NULL,
    DeniedReason TEXT NULL,
    FOREIGN KEY (ParentRequestId) REFERENCES TvRequests(Id)
);
CREATE TABLE AlbumRequests (
    Id INTEGER NOT NULL PRIMARY KEY,
    ForeignAlbumId TEXT NOT NULL,
    RequestedUserId TEXT NULL,
    RequestedDate TEXT NOT NULL,
    Approved INTEGER NOT NULL,
    Denied INTEGER NULL,
    Available INTEGER NOT NULL,
    DeniedReason TEXT NULL
);
CREATE TABLE RequestLog (
    Id INTEGER NOT NULL PRIMARY KEY,
    RequestId INTEGER NOT NULL,
    RequestType INTEGER NOT NULL,
    UserId TEXT NOT NULL,
    RequestDate TEXT NOT NULL,
    EpisodeCount INTEGER NOT NULL
);
";

const UUID_SHARED: &str = "11111111-1111-4111-8111-111111111111";
const UUID_ALPHA_ONLY: &str = "22222222-2222-4222-8222-222222222222";
const UUID_MISSING_OWNER: &str = "99999999-9999-4999-8999-999999999999";

const CANARY_EMAIL: &str = "alice.canary@example.invalid";
const CANARY_USERNAME: &str = "alice_canary_user";
const CANARY_PASSWORD_HASH: &str = "AQAAAAEAACcQAAAAECanarySecretHashValue==";
const CANARY_SECURITY_STAMP: &str = "CANARY_SECURITY_STAMP_TOKEN_999";
const CANARY_STREAMING_TOKEN: &str = "CANARY_OMBI_API_TOKEN_SECRET_123";
const CANARY_DENIAL_REASON: &str = "CANARY_DENIAL_REASON_PRIVATE_42";

fn create_sqlite_with_sql(path: &Path, sql: &str) {
    let conn = Connection::open(path).expect("open fixture sqlite");
    conn.execute_batch(sql).expect("seed fixture sqlite");
}

fn create_valid_alpha_fixture(path: &Path) {
    let sql = format!(
        "{PINNED_OMBI_SCHEMA}
        INSERT INTO AspNetUsers (
            Id, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit,
            UserName, Email, PasswordHash, SecurityStamp, StreamingToken
        ) VALUES
            ('{UUID_SHARED}', 5, 10, NULL, '{CANARY_USERNAME}', '{CANARY_EMAIL}', '{CANARY_PASSWORD_HASH}', '{CANARY_SECURITY_STAMP}', '{CANARY_STREAMING_TOKEN}'),
            ('{UUID_ALPHA_ONLY}', NULL, NULL, 3, 'bob_canary', 'bob.canary@example.invalid', 'AQAAAAEAACcQAAAAEBobCanaryHash==', 'CANARY_STAMP_BOB', 'CANARY_TOKEN_BOB');

        INSERT INTO TvRequests (Id, TvDbId) VALUES (100, 73244);

        -- Same numeric Id = 10 across MovieRequests, ChildRequests, and AlbumRequests
        INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId, DeniedReason) VALUES
            (10, '{UUID_SHARED}', '2026-01-15T10:30:00Z', 1, NULL, 1, 603, NULL),
            (11, NULL, '2026-01-16T11:00:00Z', 1, 1, 0, 550, '{CANARY_DENIAL_REASON}');

        INSERT INTO ChildRequests (Id, ParentRequestId, RequestedUserId, RequestedDate, Approved, Denied, Available, DeniedReason) VALUES
            (10, 100, '{UUID_ALPHA_ONLY}', '2026-01-17T12:15:00Z', 0, NULL, 0, NULL),
            (12, 100, '{UUID_SHARED}', '2026-01-18T08:45:30Z', 0, 0, 0, NULL);

        INSERT INTO AlbumRequests (Id, ForeignAlbumId, RequestedUserId, RequestedDate, Approved, Denied, Available, DeniedReason) VALUES
            (10, 'album-mbid-001', '{UUID_MISSING_OWNER}', '2026-01-19T09:00:00Z', 0, 1, 0, '{CANARY_DENIAL_REASON}');

        INSERT INTO RequestLog (Id, RequestId, RequestType, UserId, RequestDate, EpisodeCount) VALUES
            (1, 10, 0, '{UUID_SHARED}', '2026-01-15T10:30:00Z', 0),
            (2, 10, 1, '{UUID_ALPHA_ONLY}', '2026-01-17T12:15:00Z', 10);
        "
    );
    create_sqlite_with_sql(path, &sql);
}

fn create_valid_beta_fixture(path: &Path) {
    let sql = format!(
        "{PINNED_OMBI_SCHEMA}
        INSERT INTO AspNetUsers (
            Id, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit,
            UserName, Email, PasswordHash, SecurityStamp, StreamingToken
        ) VALUES
            ('{UUID_SHARED}', 2, 4, 1, '{CANARY_USERNAME}', '{CANARY_EMAIL}', '{CANARY_PASSWORD_HASH}', '{CANARY_SECURITY_STAMP}', '{CANARY_STREAMING_TOKEN}');

        INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId, DeniedReason) VALUES
            (10, '{UUID_SHARED}', '2026-02-01T00:00:00Z', 0, NULL, 0, 999, NULL);

        INSERT INTO RequestLog (Id, RequestId, RequestType, UserId, RequestDate, EpisodeCount) VALUES
            (1, 10, 0, '{UUID_SHARED}', '2026-02-01T00:00:00Z', 0);
        "
    );
    create_sqlite_with_sql(path, &sql);
}

fn assert_no_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(
            !crate::harvesters::sqlite_sidecar_path(path, suffix).exists(),
            "unexpected SQLite sidecar {suffix} created for {}",
            path.display()
        );
    }
}

#[test]
fn stage_and_reopen_two_ombi_sources_with_shared_uuid_and_canary_isolation() {
    let tmp = TempDir::new().expect("create tempdir");
    let alpha_db = tmp.path().join("ombi_alpha.db");
    let beta_db = tmp.path().join("ombi_beta.db");
    let staging_db = tmp.path().join("disposable_ombi_staging.sqlite3");

    create_valid_alpha_fixture(&alpha_db);
    create_valid_beta_fixture(&beta_db);

    let alpha_bytes_before = std::fs::read(&alpha_db).expect("read alpha bytes");
    let beta_bytes_before = std::fs::read(&beta_db).expect("read beta bytes");

    let alpha_first =
        stage_ombi_snapshot("ombi-alpha", &alpha_db, &staging_db).expect("stage alpha first");
    let beta_first =
        stage_ombi_snapshot("ombi-beta", &beta_db, &staging_db).expect("stage beta first");
    let alpha_second =
        stage_ombi_snapshot("ombi-alpha", &alpha_db, &staging_db).expect("stage alpha second");

    assert_eq!(alpha_first, alpha_second);
    assert_eq!(alpha_first.users, 2);
    assert_eq!(alpha_first.movie, 2);
    assert_eq!(alpha_first.tv, 2);
    assert_eq!(alpha_first.music, 1);
    assert_eq!(alpha_first.approved, 1);
    assert_eq!(alpha_first.denied, 1);
    assert_eq!(alpha_first.pending, 2);
    assert_eq!(alpha_first.conflicts, 1);
    assert!(alpha_first.unresolved >= 3);
    assert_eq!(alpha_first.grants, 0);
    assert_eq!(alpha_first.log_entries, 2);

    assert_eq!(beta_first.users, 1);
    assert_eq!(beta_first.movie, 1);
    assert_eq!(beta_first.tv, 0);
    assert_eq!(beta_first.music, 0);
    assert_eq!(beta_first.approved, 0);
    assert_eq!(beta_first.denied, 0);
    assert_eq!(beta_first.pending, 1);
    assert_eq!(beta_first.conflicts, 0);
    assert!(beta_first.unresolved >= 1);
    assert_eq!(beta_first.grants, 0);
    assert_eq!(beta_first.log_entries, 1);

    let reopened_alpha = read_ombi_counts("ombi-alpha", &staging_db).expect("reopen alpha counts");
    let reopened_beta = read_ombi_counts("ombi-beta", &staging_db).expect("reopen beta counts");
    assert_eq!(reopened_alpha, alpha_first);
    assert_eq!(reopened_beta, beta_first);
    assert_eq!(reopened_alpha.grants, 0);
    assert_eq!(reopened_beta.grants, 0);

    // Source databases must remain completely untouched.
    assert_eq!(
        std::fs::read(&alpha_db).expect("read alpha after"),
        alpha_bytes_before
    );
    assert_eq!(
        std::fs::read(&beta_db).expect("read beta after"),
        beta_bytes_before
    );
    assert_no_sidecars(&alpha_db);
    assert_no_sidecars(&beta_db);

    // None of the secret/PII/denial-reason canaries may appear anywhere in the staged DB.
    let staged_bytes = std::fs::read(&staging_db).expect("read staged db bytes");
    for canary in [
        CANARY_EMAIL,
        CANARY_USERNAME,
        CANARY_PASSWORD_HASH,
        CANARY_SECURITY_STAMP,
        CANARY_STREAMING_TOKEN,
        CANARY_DENIAL_REASON,
        "bob.canary@example.invalid",
        "bob_canary",
        "CANARY_STAMP_BOB",
        "CANARY_TOKEN_BOB",
    ] {
        assert!(
            !staged_bytes
                .windows(canary.len())
                .any(|w| w == canary.as_bytes()),
            "secret/canary string '{canary}' leaked into staged database"
        );
    }
}

#[test]
fn rejects_missing_schema_and_incompatible_types_without_partial_staging() {
    let tmp = TempDir::new().expect("create tempdir");
    let valid_beta = tmp.path().join("valid_beta.db");
    let staging_db = tmp.path().join("staging.sqlite3");
    create_valid_beta_fixture(&valid_beta);

    let beta_counts =
        stage_ombi_snapshot("ombi-beta", &valid_beta, &staging_db).expect("seed valid beta");

    // 1. Missing required table (AlbumRequests omitted).
    let missing_table_db = tmp.path().join("missing_table.db");
    create_sqlite_with_sql(
        &missing_table_db,
        "CREATE TABLE AspNetUsers (Id TEXT PRIMARY KEY, EpisodeRequestLimit INTEGER, MovieRequestLimit INTEGER, MusicRequestLimit INTEGER);
         CREATE TABLE TvRequests (Id INTEGER PRIMARY KEY, TvDbId INTEGER NOT NULL);
         CREATE TABLE MovieRequests (Id INTEGER PRIMARY KEY, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL, TheMovieDbId INTEGER NOT NULL);
         CREATE TABLE ChildRequests (Id INTEGER PRIMARY KEY, ParentRequestId INTEGER NOT NULL, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL);
         CREATE TABLE RequestLog (Id INTEGER PRIMARY KEY, RequestId INTEGER NOT NULL, RequestType INTEGER NOT NULL, UserId TEXT NOT NULL, RequestDate TEXT NOT NULL, EpisodeCount INTEGER NOT NULL);",
    );
    assert!(stage_ombi_snapshot("ombi-bad-table", &missing_table_db, &staging_db).is_err());

    // 2. Missing required column (TheMovieDbId omitted from MovieRequests).
    let missing_col_db = tmp.path().join("missing_col.db");
    create_sqlite_with_sql(
        &missing_col_db,
        "CREATE TABLE AspNetUsers (Id TEXT PRIMARY KEY, EpisodeRequestLimit INTEGER, MovieRequestLimit INTEGER, MusicRequestLimit INTEGER);
         CREATE TABLE TvRequests (Id INTEGER PRIMARY KEY, TvDbId INTEGER NOT NULL);
         CREATE TABLE MovieRequests (Id INTEGER PRIMARY KEY, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL);
         CREATE TABLE ChildRequests (Id INTEGER PRIMARY KEY, ParentRequestId INTEGER NOT NULL, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL);
         CREATE TABLE AlbumRequests (Id INTEGER PRIMARY KEY, ForeignAlbumId TEXT NOT NULL, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL);
         CREATE TABLE RequestLog (Id INTEGER PRIMARY KEY, RequestId INTEGER NOT NULL, RequestType INTEGER NOT NULL, UserId TEXT NOT NULL, RequestDate TEXT NOT NULL, EpisodeCount INTEGER NOT NULL);",
    );
    assert!(stage_ombi_snapshot("ombi-bad-col", &missing_col_db, &staging_db).is_err());

    // 3. Incompatible column type (MovieRequests.Id declared as TEXT with non-integer value).
    let bad_type_db = tmp.path().join("bad_type.db");
    create_sqlite_with_sql(
        &bad_type_db,
        "CREATE TABLE AspNetUsers (Id TEXT PRIMARY KEY, EpisodeRequestLimit INTEGER, MovieRequestLimit INTEGER, MusicRequestLimit INTEGER);
         CREATE TABLE TvRequests (Id INTEGER PRIMARY KEY, TvDbId INTEGER NOT NULL);
         CREATE TABLE MovieRequests (Id TEXT PRIMARY KEY, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL, TheMovieDbId INTEGER NOT NULL);
         CREATE TABLE ChildRequests (Id INTEGER PRIMARY KEY, ParentRequestId INTEGER NOT NULL, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL);
         CREATE TABLE AlbumRequests (Id INTEGER PRIMARY KEY, ForeignAlbumId TEXT NOT NULL, RequestedUserId TEXT, RequestedDate TEXT NOT NULL, Approved INTEGER NOT NULL, Denied INTEGER, Available INTEGER NOT NULL);
         CREATE TABLE RequestLog (Id INTEGER PRIMARY KEY, RequestId INTEGER NOT NULL, RequestType INTEGER NOT NULL, UserId TEXT NOT NULL, RequestDate TEXT NOT NULL, EpisodeCount INTEGER NOT NULL);
         INSERT INTO MovieRequests VALUES ('not-an-int', NULL, '2026-01-01T00:00:00Z', 0, NULL, 0, 123);",
    );
    assert!(stage_ombi_snapshot("ombi-bad-type", &bad_type_db, &staging_db).is_err());

    // Existing staged source must be intact, and failed sources must not be partially staged.
    assert_eq!(
        read_ombi_counts("ombi-beta", &staging_db).expect("beta remains intact"),
        beta_counts
    );
    assert!(read_ombi_counts("ombi-bad-table", &staging_db).is_err());
    assert!(read_ombi_counts("ombi-bad-col", &staging_db).is_err());
    assert!(read_ombi_counts("ombi-bad-type", &staging_db).is_err());
}

#[test]
fn rejects_malformed_values_and_exceeding_row_bound_without_partial_staging() {
    let tmp = TempDir::new().expect("create tempdir");
    let valid_db = tmp.path().join("valid.db");
    let staging_db = tmp.path().join("staging.sqlite3");
    create_valid_beta_fixture(&valid_db);

    // Invalid source_id values must fail closed.
    let too_long_id = "a".repeat(65);
    for bad_id in [
        "",
        "bad id",
        "../escape",
        "ombi:colon",
        too_long_id.as_str(),
    ] {
        assert!(
            stage_ombi_snapshot(bad_id, &valid_db, &staging_db).is_err(),
            "expected invalid source_id '{bad_id}' to be rejected"
        );
    }
    assert!(!staging_db.exists());

    // Malformed datetime in MovieRequests.
    let bad_date_db = tmp.path().join("bad_date.db");
    create_sqlite_with_sql(
        &bad_date_db,
        &format!(
            "{PINNED_OMBI_SCHEMA}
            INSERT INTO AspNetUsers (Id, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit)
            VALUES ('{UUID_SHARED}', 1, 1, 1);
            INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId)
            VALUES (1, '{UUID_SHARED}', 'not-a-valid-datetime', 0, NULL, 0, 100);"
        ),
    );
    assert!(stage_ombi_snapshot("ombi-bad-date", &bad_date_db, &staging_db).is_err());

    // Negative limit/count values must fail closed.
    let bad_limit_db = tmp.path().join("bad_limit.db");
    create_sqlite_with_sql(
        &bad_limit_db,
        &format!(
            "{PINNED_OMBI_SCHEMA}
            INSERT INTO AspNetUsers (Id, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit)
            VALUES ('{UUID_SHARED}', -1, 1, 1);"
        ),
    );
    assert!(stage_ombi_snapshot("ombi-bad-limit", &bad_limit_db, &staging_db).is_err());

    let bad_log_count_db = tmp.path().join("bad_log_count.db");
    create_sqlite_with_sql(
        &bad_log_count_db,
        &format!(
            "{PINNED_OMBI_SCHEMA}
            INSERT INTO RequestLog (Id, RequestId, RequestType, UserId, RequestDate, EpisodeCount)
            VALUES (1, 10, 1, '{UUID_SHARED}', '2026-01-01T00:00:00Z', -5);"
        ),
    );
    assert!(stage_ombi_snapshot("ombi-bad-log", &bad_log_count_db, &staging_db).is_err());

    // Corrupted non-SQLite source file and missing source file must fail closed.
    let corrupt_db = tmp.path().join("corrupt.db");
    std::fs::write(&corrupt_db, b"not a valid sqlite database").expect("write corrupt file");
    assert!(stage_ombi_snapshot("ombi-corrupt", &corrupt_db, &staging_db).is_err());
    assert!(
        stage_ombi_snapshot("ombi-missing", &tmp.path().join("missing.db"), &staging_db).is_err()
    );

    // Strictly bounded 5000 rows per table: 5001 rows must fail closed without partial staging.
    let over_cap_db = tmp.path().join("over_cap.db");
    {
        let mut conn = Connection::open(&over_cap_db).expect("open over_cap db");
        conn.execute_batch(PINNED_OMBI_SCHEMA)
            .expect("create schema");
        let tx = conn.transaction().expect("begin tx");
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO MovieRequests (Id, RequestedUserId, RequestedDate, Approved, Denied, Available, TheMovieDbId)
                     VALUES (?1, NULL, '2026-01-01T00:00:00Z', 0, NULL, 0, ?1)",
                )
                .expect("prepare insert");
            for id in 1..=5_001_i64 {
                stmt.execute([id]).expect("insert row");
            }
        }
        tx.commit().expect("commit 5001 rows");
    }
    assert!(stage_ombi_snapshot("ombi-over-cap", &over_cap_db, &staging_db).is_err());
}

#[test]
fn disallows_staging_into_unrelated_db_non_sqlite_file_or_unknown_source() {
    let tmp = TempDir::new().expect("create tempdir");
    let valid_db = tmp.path().join("valid.db");
    create_valid_beta_fixture(&valid_db);

    // Unrelated SQLite database without staging purpose marker must be rejected untouched.
    let unrelated_db = tmp.path().join("production_like.sqlite3");
    create_sqlite_with_sql(
        &unrelated_db,
        "CREATE TABLE production_like (id INTEGER PRIMARY KEY, note TEXT NOT NULL);
         INSERT INTO production_like VALUES (1, 'keep-intact');",
    );
    let unrelated_bytes_before = std::fs::read(&unrelated_db).expect("read unrelated db");

    assert!(stage_ombi_snapshot("ombi-beta", &valid_db, &unrelated_db).is_err());
    assert_eq!(
        std::fs::read(&unrelated_db).expect("read unrelated db after"),
        unrelated_bytes_before
    );
    assert_no_sidecars(&unrelated_db);
    assert!(read_ombi_counts("ombi-beta", &unrelated_db).is_err());

    // Non-SQLite file must be rejected untouched.
    let plain_file = tmp.path().join("notes.txt");
    std::fs::write(&plain_file, b"do not overwrite this file").expect("write plain file");
    assert!(stage_ombi_snapshot("ombi-beta", &valid_db, &plain_file).is_err());
    assert_eq!(
        std::fs::read(&plain_file).expect("read plain file after"),
        b"do not overwrite this file"
    );

    // Directory path as staging target must be rejected.
    let dir_target = tmp.path().join("some_dir");
    std::fs::create_dir(&dir_target).expect("create dir target");
    assert!(stage_ombi_snapshot("ombi-beta", &valid_db, &dir_target).is_err());
}

#[test]
fn preserves_qualified_ids_unresolved_markers_and_rejects_oversized_text() {
    let tmp = TempDir::new().expect("create tempdir");
    let alpha_db = tmp.path().join("ombi_alpha.db");
    let staging_db = tmp.path().join("staging.sqlite3");
    create_valid_alpha_fixture(&alpha_db);

    let alpha_counts =
        stage_ombi_snapshot("ombi-alpha", &alpha_db, &staging_db).expect("stage alpha");

    let conn = Connection::open(&staging_db).expect("open staging db");
    let (qualified_user_id, quota_period, resolution, granted_permissions): (
        String,
        String,
        String,
        i64,
    ) = conn
        .query_row(
            "SELECT qualified_user_id, quota_period, resolution, granted_permissions
             FROM ombi_staging_users
             WHERE source_id = 'ombi-alpha' AND source_user_uuid = ?1",
            [UUID_SHARED],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("query staged user");
    assert_eq!(
        qualified_user_id,
        format!("ombi:ombi-alpha:user:{UUID_SHARED}")
    );
    assert_eq!(quota_period, "unknown");
    assert_eq!(resolution, "unresolved");
    assert_eq!(granted_permissions, 0);

    for (media_kind, expected_id) in [
        ("movie", "ombi:ombi-alpha:movie:10"),
        ("tv", "ombi:ombi-alpha:tv:10"),
        ("music", "ombi:ombi-alpha:music:10"),
    ] {
        let (qualified_request_id, req_resolution, moderator_actor): (String, String, String) =
            conn.query_row(
                "SELECT qualified_request_id, requester_resolution, moderator_actor
                 FROM ombi_staging_requests
                 WHERE source_id = 'ombi-alpha' AND media_kind = ?1 AND source_request_id = 10",
                [media_kind],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query staged request");
        assert_eq!(qualified_request_id, expected_id);
        assert_eq!(req_resolution, "unresolved");
        assert_eq!(moderator_actor, "unknown");
    }

    let (qualified_log_id, user_resolution): (String, String) = conn
        .query_row(
            "SELECT qualified_log_id, user_resolution
             FROM ombi_staging_request_logs
             WHERE source_id = 'ombi-alpha' AND source_log_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("query staged log");
    assert_eq!(qualified_log_id, "ombi:ombi-alpha:log:1");
    assert_eq!(user_resolution, "unresolved");
    drop(conn);

    // Oversized ForeignAlbumId (> 256 chars) and invalid user GUID must fail closed without partial staging.
    let oversized_db = tmp.path().join("oversized.db");
    let too_long_album = "x".repeat(257);
    create_sqlite_with_sql(
        &oversized_db,
        &format!(
            "{PINNED_OMBI_SCHEMA}
            INSERT INTO AlbumRequests (Id, ForeignAlbumId, RequestedUserId, RequestedDate, Approved, Denied, Available)
            VALUES (1, '{too_long_album}', NULL, '2026-01-01T00:00:00Z', 0, NULL, 0);"
        ),
    );
    assert!(stage_ombi_snapshot("ombi-oversized", &oversized_db, &staging_db).is_err());
    assert!(read_ombi_counts("ombi-oversized", &staging_db).is_err());

    let bad_guid_db = tmp.path().join("bad_guid.db");
    create_sqlite_with_sql(
        &bad_guid_db,
        &format!(
            "{PINNED_OMBI_SCHEMA}
            INSERT INTO AspNetUsers (Id, EpisodeRequestLimit, MovieRequestLimit, MusicRequestLimit)
            VALUES ('not-a-valid-guid', 1, 1, 1);"
        ),
    );
    assert!(stage_ombi_snapshot("ombi-bad-guid", &bad_guid_db, &staging_db).is_err());
    assert!(read_ombi_counts("ombi-bad-guid", &staging_db).is_err());

    assert_eq!(
        read_ombi_counts("ombi-alpha", &staging_db).expect("alpha remains intact"),
        alpha_counts
    );
}
