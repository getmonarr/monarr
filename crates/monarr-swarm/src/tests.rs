use super::*;
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, TransferAction, TransferBackend,
    TransferBackendKind, TransferSource,
};
use monarr_metainfo::bencode::BencodeValue;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

fn build_torrent(
    name: &str,
    announce: &str,
    private: Option<i64>,
    source: Option<&str>,
) -> Vec<u8> {
    let mut info = BTreeMap::new();
    info.insert(b"length".to_vec(), BencodeValue::Int(16_384));
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(name.as_bytes().to_vec()),
    );
    info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0xAB; 20]));
    if let Some(p) = private {
        info.insert(b"private".to_vec(), BencodeValue::Int(p));
    }
    if let Some(s) = source {
        info.insert(
            b"source".to_vec(),
            BencodeValue::Bytes(s.as_bytes().to_vec()),
        );
    }
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(announce.as_bytes().to_vec()),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    BencodeValue::Dict(root).encode()
}

fn sample_release(seq: i64, hash_byte: u8, title: &str, root_hex: &str) -> CatalogReleaseInput {
    let h1 = hex::encode([hash_byte; 20]);
    let h2 = hex::encode([hash_byte; 32]);
    let sha = hex::encode([hash_byte.wrapping_add(1); 32]);
    CatalogReleaseInput {
        info_hash_v1: h1,
        info_hash_v2: h2,
        raw_info_sha256: sha,
        log_seq: seq,
        title: title.to_string(),
        clean_title: title.to_lowercase(),
        category: 2000,
        media_kind: "movie".to_string(),
        imdb_id: Some("tt1234567".to_string()),
        tmdb_id: Some(42),
        tvdb_id: None,
        season: None,
        episode: None,
        year: Some(2025),
        resolution: Some("2160p".to_string()),
        video_codec: Some("hevc".to_string()),
        hdr_format: Some("dv".to_string()),
        audio_codec: Some("truehd".to_string()),
        audio_channels: Some("7.1".to_string()),
        edition: Some("Criterion".to_string()),
        release_group: Some("MYC".to_string()),
        tags_text: "remux hdr".to_string(),
        total_bytes: 1_000_000,
        piece_length: 16_384,
        file_count: 1,
        uploader_id: "member-a".to_string(),
        published_at: "2026-01-01T00:00:00Z".to_string(),
        manifest_json: "{}".to_string(),
        publisher_sig_b64: "sig".to_string(),
        files: vec![CatalogFileInput {
            pieces_root_hex: root_hex.to_string(),
            file_index: 0,
            rel_path: "movie.mkv".to_string(),
            length_bytes: 1_000_000,
        }],
    }
}

fn assert_no_shm_files(dir: &Path) {
    let mut shm = Vec::new();
    for entry in fs::read_dir(dir).expect("read dir") {
        let name = entry.expect("dir entry").file_name();
        let s = name.to_string_lossy();
        if s.ends_with("-shm") {
            shm.push(s.into_owned());
        }
    }
    assert!(shm.is_empty(), "found forbidden SQLite -shm files: {shm:?}");
}

#[tokio::test]
async fn swarm_db_schema_pragmas_and_privacy_columns() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("swarm.db");
    let db = SwarmDb::open(&db_path).unwrap();

    let pragmas = db.pragma_snapshot().await.unwrap();
    assert_eq!(pragmas.locking_mode.to_ascii_lowercase(), "exclusive");
    assert_eq!(pragmas.journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(pragmas.synchronous, 2);
    assert!(pragmas.foreign_keys);
    assert_eq!(pragmas.user_version, SWARM_DB_SCHEMA_VERSION);
    assert_eq!(db.integrity_check().await.unwrap(), "ok");
    assert_no_shm_files(tmp.path());

    let tables = db.table_names().await.unwrap();
    for required in [
        "swarm_schema_migrations",
        "swarm_identity",
        "swarm_governance_epochs",
        "swarm_operational_epochs",
        "swarm_standing_leases",
        "swarm_revocation_deltas",
        "swarm_tree_edges",
        "swarm_obligations",
        "swarm_swap_receipts",
        "swarm_pos_journal",
        "swarm_choke_reports",
        "swarm_ledger_tx",
        "swarm_ledger_legs",
        "swarm_root_state",
        "swarm_member_state",
        "swarm_self_retracts",
        "swarm_requests",
        "swarm_flags",
        "swarm_ingest_queue",
        "swarm_staged_torrents",
        "swarm_broker_profile",
        "swarm_broker_seed_reservations",
        "swarm_replay_guards",
        "swarm_capmail_peers",
        "swarm_capmail_state",
        "swarm_member_keys",
    ] {
        assert!(
            tables.iter().any(|t| t == required),
            "missing required swarm.db table '{required}'"
        );
    }

    // No mailbox route, ticket_id or sequential seat columns in swarm.db.
    for table in tables {
        let cols = match table.as_str() {
            "swarm_schema_migrations" => db.column_names("swarm_schema_migrations").await.unwrap(),
            "swarm_controls" => db.column_names("swarm_controls").await.unwrap(),
            "swarm_invites" => db.column_names("swarm_invites").await.unwrap(),
            "swarm_invite_freezes" => db.column_names("swarm_invite_freezes").await.unwrap(),
            "swarm_identity" => db.column_names("swarm_identity").await.unwrap(),
            "swarm_governance_epochs" => db.column_names("swarm_governance_epochs").await.unwrap(),
            "swarm_operational_epochs" => {
                db.column_names("swarm_operational_epochs").await.unwrap()
            }
            "swarm_standing_leases" => db.column_names("swarm_standing_leases").await.unwrap(),
            "swarm_revocation_deltas" => db.column_names("swarm_revocation_deltas").await.unwrap(),
            "swarm_tree_edges" => db.column_names("swarm_tree_edges").await.unwrap(),
            "swarm_obligations" => db.column_names("swarm_obligations").await.unwrap(),
            "swarm_swap_receipts" => db.column_names("swarm_swap_receipts").await.unwrap(),
            "swarm_pos_journal" => db.column_names("swarm_pos_journal").await.unwrap(),
            "swarm_choke_reports" => db.column_names("swarm_choke_reports").await.unwrap(),
            "swarm_ledger_tx" => db.column_names("swarm_ledger_tx").await.unwrap(),
            "swarm_ledger_legs" => db.column_names("swarm_ledger_legs").await.unwrap(),
            "swarm_root_state" => db.column_names("swarm_root_state").await.unwrap(),
            "swarm_member_state" => db.column_names("swarm_member_state").await.unwrap(),
            "swarm_self_retracts" => db.column_names("swarm_self_retracts").await.unwrap(),
            "swarm_requests" => db.column_names("swarm_requests").await.unwrap(),
            "swarm_flags" => db.column_names("swarm_flags").await.unwrap(),
            "swarm_ingest_queue" => db.column_names("swarm_ingest_queue").await.unwrap(),
            "swarm_staged_torrents" => db.column_names("swarm_staged_torrents").await.unwrap(),
            "swarm_broker_profile" => db.column_names("swarm_broker_profile").await.unwrap(),
            "swarm_broker_seed_reservations" => db
                .column_names("swarm_broker_seed_reservations")
                .await
                .unwrap(),
            "swarm_replay_guards" => db.column_names("swarm_replay_guards").await.unwrap(),
            "swarm_capmail_peers" => db.column_names("swarm_capmail_peers").await.unwrap(),
            "swarm_capmail_state" => db.column_names("swarm_capmail_state").await.unwrap(),
            "swarm_member_keys" => db.column_names("swarm_member_keys").await.unwrap(),
            _ => continue,
        };
        for col in cols {
            let low = col.to_ascii_lowercase();
            assert!(
                low != "capmail_address"
                    && !low.contains("ticket_id")
                    && !low.contains("seat_num")
                    && !low.contains("seat_no"),
                "forbidden private column '{col}' found in table '{table}'"
            );
        }
    }

    // Atomic 0 -> 1 single-claim activation proof.
    assert!(db
        .claim_activation_proof_once("mem-1".into())
        .await
        .unwrap());
    assert!(!db
        .claim_activation_proof_once("mem-1".into())
        .await
        .unwrap());

    // Replay guards survive close/reopen.
    assert!(db
        .record_replay_guard("lease".into(), "n-1".into(), "2030-01-01T00:00:00Z".into())
        .await
        .unwrap());
    assert!(!db
        .record_replay_guard("lease".into(), "n-1".into(), "2030-01-01T00:00:00Z".into())
        .await
        .unwrap());
    db.checkpoint_truncate().await.unwrap();
    drop(db);

    let reopened = SwarmDb::open(&db_path).unwrap();
    assert!(!reopened
        .record_replay_guard("lease".into(), "n-1".into(), "2030-01-01T00:00:00Z".into())
        .await
        .unwrap());
    assert!(!reopened
        .claim_activation_proof_once("mem-1".into())
        .await
        .unwrap());
    assert_no_shm_files(tmp.path());
}

#[tokio::test]
async fn multi_leg_ledger_enforces_conservation_idempotency_and_non_negative_users() {
    let tmp = TempDir::new().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();

    // 2-leg mint: +1,000 BP to alice.
    let mint = LedgerTxInput {
        tx_id: "tx-1".into(),
        idem_key: "idem-mint-1".into(),
        epoch_day: 1,
        kind: "EPOCH_MINT".into(),
        ref_id: None,
        quorum_sigs_json: None,
        legs: vec![
            LedgerLegInput {
                account_id: "SYS:TREASURY_MINT".into(),
                delta_mbp: -1_000_000,
            },
            LedgerLegInput {
                account_id: "USER:alice".into(),
                delta_mbp: 1_000_000,
            },
        ],
    };
    assert_eq!(
        db.commit_ledger_tx(mint.clone()).await.unwrap(),
        LedgerCommitOutcome::Applied
    );
    // Duplicate idem_key is idempotent (0 double-credit).
    assert_eq!(
        db.commit_ledger_tx(mint).await.unwrap(),
        LedgerCommitOutcome::Duplicate
    );
    assert_eq!(
        db.account_balance_mbp("USER:alice".into()).await.unwrap(),
        1_000_000
    );

    // 3-leg HonestDefect fee: alice -200 BP, patrol +150 BP, burn +50 BP.
    let defect_3leg = LedgerTxInput {
        tx_id: "tx-2".into(),
        idem_key: "idem-defect-2".into(),
        epoch_day: 1,
        kind: "HONEST_DEFECT_FEE".into(),
        ref_id: Some("flag-1".into()),
        quorum_sigs_json: None,
        legs: vec![
            LedgerLegInput {
                account_id: "USER:alice".into(),
                delta_mbp: -200_000,
            },
            LedgerLegInput {
                account_id: "USER:patrol".into(),
                delta_mbp: 150_000,
            },
            LedgerLegInput {
                account_id: "SYS:BURN_SINK".into(),
                delta_mbp: 50_000,
            },
        ],
    };
    assert_eq!(
        db.commit_ledger_tx(defect_3leg).await.unwrap(),
        LedgerCommitOutcome::Applied
    );
    assert_eq!(
        db.account_balance_mbp("USER:alice".into()).await.unwrap(),
        800_000
    );
    assert_eq!(
        db.account_balance_mbp("USER:patrol".into()).await.unwrap(),
        150_000
    );
    assert_eq!(
        db.account_balance_mbp("SYS:BURN_SINK".into())
            .await
            .unwrap(),
        50_000
    );

    // Unbalanced tx rejected.
    let unbalanced = LedgerTxInput {
        tx_id: "tx-bad-sum".into(),
        idem_key: "idem-bad-sum".into(),
        epoch_day: 1,
        kind: "TEST".into(),
        ref_id: None,
        quorum_sigs_json: None,
        legs: vec![
            LedgerLegInput {
                account_id: "SYS:TREASURY_MINT".into(),
                delta_mbp: -100,
            },
            LedgerLegInput {
                account_id: "USER:alice".into(),
                delta_mbp: 101,
            },
        ],
    };
    assert!(db.commit_ledger_tx(unbalanced).await.is_err());

    // A balanced transaction cannot overdraw either wallet type or mint via an alias.
    for bad_acct in [
        "USER:bob",
        "user:bob",
        " USER:bob",
        "ESCROW:REQ:r",
        "ESCROW:DISPUTE:d",
        "ESCROW:FLAG:f",
        "escrow:FLAG:f",
        "SYS:unknown",
    ] {
        let bad_tx = LedgerTxInput {
            tx_id: format!("tx-bad-{bad_acct}"),
            idem_key: format!("idem-bad-{bad_acct}"),
            epoch_day: 1,
            kind: "TEST".into(),
            ref_id: None,
            quorum_sigs_json: None,
            legs: vec![
                LedgerLegInput {
                    account_id: bad_acct.into(),
                    delta_mbp: -50_000,
                },
                LedgerLegInput {
                    account_id: "SYS:BURN_SINK".into(),
                    delta_mbp: 50_000,
                },
            ],
        };
        assert!(
            db.commit_ledger_tx(bad_tx).await.is_err(),
            "must reject '{bad_acct}'"
        );
    }
    assert_eq!(db.account_balance_mbp("USER:bob".into()).await.unwrap(), 0);
    assert_eq!(
        db.account_balance_mbp("SYS:BURN_SINK".into())
            .await
            .unwrap(),
        50_000
    );

    // < 2 legs and zero-delta leg rejected.
    let one_leg = LedgerTxInput {
        tx_id: "tx-one".into(),
        idem_key: "idem-one".into(),
        epoch_day: 1,
        kind: "TEST".into(),
        ref_id: None,
        quorum_sigs_json: None,
        legs: vec![LedgerLegInput {
            account_id: "USER:alice".into(),
            delta_mbp: 0,
        }],
    };
    assert!(db.commit_ledger_tx(one_leg).await.is_err());
}

#[tokio::test]
async fn capmail_v8_removes_routes_and_preserves_peer_trust_and_replay_guards() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("swarm.db");
    let v7 = SwarmDb::open_with_migration(&path, 7, crate::db::migrate_swarm_db).unwrap();
    v7.call_conn(|c| {
        c.execute_batch(
            "INSERT INTO swarm_capmail_peers VALUES
                ('peer','peer@mail.example.test','key','seed.internal:7','beacon','ping',42,'seen');
             INSERT INTO swarm_member_keys VALUES ('peer','key','signed certificate bytes','updated');
             UPDATE swarm_capmail_state SET server_url='https://mail.example.test',
                server_domain='mail.example.test',server_pubkey_b64='server-key',
                last_poll_at='poll',last_beacon_at='broadcast',last_error='from peer@mail.example.test';
             INSERT INTO swarm_replay_guards VALUES
                ('capmail_rx','peer:valid','expires'),
                ('capmail_rx','peer:peer@mail.example.test','expires'),
                ('capmail_rx','other:peer@mail.example.test','later'),
                ('capmail_uid','inbox:12','expires'),
                ('capmail_pong_pending','pending','expires'),
                ('capmail_ping_out','outgoing','expires'),
                ('other','literal@key','expires');
             INSERT INTO swarm_broker_profile VALUES (1);
             INSERT INTO swarm_staged_torrents
                (info_hash_v1,info_hash_v2,total_bytes,added_at,state,broker_seed)
                VALUES (hex(zeroblob(20)),hex(zeroblob(32)),10,unixepoch(),'seeding','owner');",
        ).unwrap();
        Ok(())
    }).await.unwrap();
    drop(v7);

    let db = SwarmDb::open(&path).unwrap();
    assert_eq!(db.pragma_snapshot().await.unwrap().user_version, 8);
    assert_eq!(
        db.column_names("swarm_capmail_peers").await.unwrap(),
        [
            "member_id",
            "node_pubkey_b64",
            "p2p_addr",
            "last_beacon_at",
            "last_ping_sent_at",
            "last_pong_rtt_ms",
            "last_seen_at"
        ]
    );
    db.call_conn(|c| {
        for sql in [
            "SELECT count(*) FROM swarm_schema_migrations WHERE version=8",
            "SELECT count(*) FROM swarm_capmail_peers WHERE member_id='peer' AND node_pubkey_b64='key'
                AND p2p_addr='seed.internal:7' AND last_beacon_at='beacon'
                AND last_ping_sent_at='ping' AND last_pong_rtt_ms=42 AND last_seen_at='seen'",
            "SELECT count(*) FROM swarm_member_keys WHERE member_id='peer' AND node_pubkey_b64='key'
                AND cert_json='signed certificate bytes' AND updated_at='updated'",
            "SELECT count(*) FROM swarm_capmail_state WHERE server_url='https://mail.example.test'
                AND server_domain='mail.example.test' AND server_pubkey_b64='server-key'
                AND last_poll_at='poll' AND last_beacon_at='broadcast'
                AND last_error='CAPMail operation failed (details redacted)'",
            "SELECT count(*) FROM swarm_broker_seed_reservations
                WHERE info_hash_v1=hex(zeroblob(20)) AND info_hash_v2=hex(zeroblob(32))
                AND broker_seed='owner'",
            "SELECT count(*) FROM swarm_replay_guards WHERE scope='capmail_rx'
                AND nonce_id LIKE 'redacted-v1/%' AND expires_at='expires'",
            "SELECT count(*) FROM swarm_replay_guards WHERE scope='capmail_rx'
                AND nonce_id LIKE 'redacted-v1/%' AND expires_at='later'",
        ] {
            assert_eq!(c.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap(), 1, "{sql}");
        }
        assert!(c.execute("UPDATE swarm_staged_torrents SET broker_seed=NULL", []).is_err());
        Ok(())
    }).await.unwrap();
    assert!(db
        .record_replay_guard(
            "capmail_rx".into(),
            "peer:replayed@mail.example.test".into(),
            "expires".into()
        )
        .await
        .is_err());
    drop(db);

    let backup = tmp.path().join("swarm.db.pre-v8.bak");
    #[cfg(unix)]
    for file in [&path, &backup] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    let previous =
        rusqlite::Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(
        previous
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        7
    );
    assert_eq!(
        previous
            .query_row("SELECT capmail_address FROM swarm_capmail_peers", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "peer@mail.example.test"
    );
    drop(previous);
    assert!(SwarmDb::open_with_migration(&path, 7, crate::db::migrate_swarm_db).is_err());
    let reopened = SwarmDb::open(&path).unwrap();
    assert_eq!(reopened.integrity_check().await.unwrap(), "ok");
    for (scope, key) in [
        ("capmail_rx", "peer:valid"),
        ("capmail_uid", "inbox:12"),
        ("capmail_pong_pending", "pending"),
        ("capmail_ping_out", "outgoing"),
        ("other", "literal@key"),
    ] {
        assert!(!reopened
            .record_replay_guard(scope.into(), key.into(), "later".into())
            .await
            .unwrap());
    }
    drop(reopened);
    assert_no_shm_files(tmp.path());
}

#[test]
fn capmail_v8_withholds_address_bearing_endpoints_without_resetting_trust() {
    for marker in ["@", "%40"] {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate_swarm_db(&c, 0, 7).unwrap();
        let url = format!("https://mail.example.test/user{marker}mail.example.test");
        c.execute(
            "UPDATE swarm_capmail_state SET server_url=?1, server_domain='mail.example.test',
                    server_pubkey_b64='pin'",
            [url],
        )
        .unwrap();
        crate::db::migrate_swarm_db(&c, 7, 8).unwrap();
        let withheld: String = c.query_row("SELECT server_url FROM swarm_capmail_state
            WHERE server_domain='mail.example.test' AND server_pubkey_b64='pin' AND last_error IS NULL",
            [], |r| r.get(0)).unwrap();
        assert!(reqwest::Url::parse(&withheld).is_err());
        assert!(!withheld.contains("user"));
    }
}

#[tokio::test]
async fn premigration_backup_snapshot_created_on_upgrade() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("swarm.db");

    // Step 1: seed v1 database with pre-existing row.
    {
        let v1 = SwarmDb::open_with_migration(&db_path, 1, crate::db::migrate_swarm_db).unwrap();
        assert!(v1
            .claim_activation_proof_once("pre-upgrade-member".into())
            .await
            .unwrap());
        v1.call_conn(|conn| {
            conn.execute(
                "UPDATE swarm_member_state SET self_retract_count_90d=2, updated_at='2026-01-01T00:00:00Z'
                 WHERE member_id='pre-upgrade-member'",
                [],
            ).unwrap();
            Ok(())
        }).await.unwrap();
        v1.checkpoint_truncate().await.unwrap();
    }

    // Step 2: upgrade v1 -> v2 (creates 0600 pre-v2.bak) and seed a staged torrent row.
    {
        let v2 = SwarmDb::open_with_migration(&db_path, 2, crate::db::migrate_swarm_db).unwrap();
        assert_eq!(v2.pragma_snapshot().await.unwrap().user_version, 2);
        v2.call_conn(|conn| {
            conn.execute(
                "INSERT INTO swarm_staged_torrents(info_hash_v1, info_hash_v2, total_bytes, added_at) \
                 VALUES(?1, ?2, 4096, 1767225600)",
                rusqlite::params!["a".repeat(40), "b".repeat(64)],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        v2.checkpoint_truncate().await.unwrap();
    }

    let bak_v2 = tmp.path().join("swarm.db.pre-v2.bak");
    assert!(bak_v2.exists(), "expected automatic swarm.db.pre-v2.bak");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&bak_v2).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "pre-v2 backup must be 0600");
    }

    // Step 3: upgrade v2 -> v3 (creates 0600 pre-v3.bak) and verify row preservation + new columns.
    {
        let v3 = SwarmDb::open_with_migration(&db_path, 3, crate::db::migrate_swarm_db).unwrap();
        assert!(!v3
            .claim_activation_proof_once("pre-upgrade-member".into())
            .await
            .unwrap());
        let pragmas = v3.pragma_snapshot().await.unwrap();
        assert_eq!(pragmas.user_version, 3);
        assert_eq!(v3.integrity_check().await.unwrap(), "ok");
        v3.call_conn(|conn| {
            let prior: (i64, i64) = conn
                .query_row(
                    "SELECT retract_count, retracted_at FROM swarm_self_retracts
                     WHERE member_id='pre-upgrade-member' AND info_hash_v1 IS NULL",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(prior, (2, 1_767_225_600));

            let member_cols: (Option<String>, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT pending_voucher_nullifier, pending_voucher_prev_claimed_at, hosted_seat_id \
                     FROM swarm_member_state WHERE member_id='pre-upgrade-member'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(member_cols, (None, None, None));

            let staged: (i64, String, i64, i64, i64, i64, i64, Option<String>) = conn
                .query_row(
                    "SELECT total_bytes, state, downloaded_bytes, uploaded_bytes, verified_pieces, \
                            total_pieces, peer_count, last_error \
                     FROM swarm_staged_torrents WHERE info_hash_v1=?1",
                    rusqlite::params!["a".repeat(40)],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(staged, (4096, "paused".to_string(), 0, 0, 0, 0, 0, None));
            Ok(())
        })
        .await
        .unwrap();
        v3.checkpoint_truncate().await.unwrap();
    }

    let bak_path = tmp.path().join("swarm.db.pre-v3.bak");
    assert!(bak_path.exists(), "expected automatic swarm.db.pre-v3.bak");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "pre-v3 backup must be 0600");
    }

    // Step 4: upgrade v3 -> v4 (creates 0600 pre-v4.bak) and verify CAPMail tables + preservation.
    let v4 = SwarmDb::open_with_migration(&db_path, 4, crate::db::migrate_swarm_db).unwrap();
    let v4_pragmas = v4.pragma_snapshot().await.unwrap();
    assert_eq!(v4_pragmas.user_version, 4);
    assert_eq!(v4.integrity_check().await.unwrap(), "ok");
    let v4_tables = v4.table_names().await.unwrap();
    for t in [
        "swarm_capmail_peers",
        "swarm_capmail_state",
        "swarm_member_keys",
    ] {
        assert!(v4_tables.iter().any(|x| x == t), "missing v4 table {t}");
    }
    let bak_v4 = tmp.path().join("swarm.db.pre-v4.bak");
    assert!(bak_v4.exists(), "expected automatic swarm.db.pre-v4.bak");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&bak_v4).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "pre-v4 backup must be 0600");
    }
    let bak_v4_conn = rusqlite::Connection::open(&bak_v4).unwrap();
    let bak_v4_ver: i64 = bak_v4_conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bak_v4_ver, 3);
    drop(v4);
    // Keep an independent v4 input for the direct upgrade. This is a
    // metadata-only fixture. Never back up seed or staging directories.
    let direct = tmp.path().join("direct.db");
    {
        let source = rusqlite::Connection::open(&db_path).unwrap();
        let mut dest = rusqlite::Connection::open(&direct).unwrap();
        rusqlite::backup::Backup::new(&source, &mut dest)
            .unwrap()
            .run_to_completion(32, Duration::from_millis(5), None)
            .unwrap();
    }
    let db = SwarmDb::open_with_migration(&db_path, 5, crate::db::migrate_swarm_db).unwrap();
    assert_eq!(db.pragma_snapshot().await.unwrap().user_version, 5);
    let generation_v5 = db
        .call_conn(|c| {
            let (token, bits): (String, Option<Vec<u8>>) = c
                .query_row(
                    "SELECT generation,verified_map FROM swarm_staged_torrents",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(token.len(), 32);
            assert!(bits.is_none());
            Ok(token)
        })
        .await
        .unwrap();
    drop(db);
    let v4_snapshot = migration_recovery::private_snapshot(&tmp.path().join("swarm.db.pre-v5.bak"));
    let prior_version: i64 = v4_snapshot
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(prior_version, 4);
    assert!(v4_snapshot
        .prepare("SELECT generation FROM swarm_staged_torrents")
        .is_err());
    drop(v4_snapshot);
    for (path, previous) in [(&db_path, 5), (&direct, 4)] {
        let db = SwarmDb::open(path).unwrap();
        assert_eq!(
            db.pragma_snapshot().await.unwrap().user_version,
            SWARM_DB_SCHEMA_VERSION
        );
        assert_eq!(db.integrity_check().await.unwrap(), "ok");
        let expected = (previous == 5).then(|| generation_v5.clone());
        db.call_conn(move |c| {
            let (generation, marker, binding): (String, Option<String>, Option<String>) = c
                .query_row(
                    "SELECT generation, submission_marker, broker_seed FROM swarm_staged_torrents",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(generation.len(), 32);
            if let Some(expected) = expected {
                assert_eq!(generation, expected);
            }
            let versions = c
                .prepare("SELECT version FROM swarm_schema_migrations ORDER BY version")
                .unwrap()
                .query_map([], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(versions, (1..=SWARM_DB_SCHEMA_VERSION).collect::<Vec<_>>());
            assert!(marker.is_none());
            assert!(binding.is_none());
            Ok(())
        })
        .await
        .unwrap();
        drop(db);
        let snapshot = path.with_file_name(format!(
            "{}.pre-v{SWARM_DB_SCHEMA_VERSION}.bak",
            path.file_name().unwrap().to_string_lossy()
        ));
        let before = migration_recovery::private_snapshot(&snapshot);
        assert_eq!(
            before
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            previous
        );
        drop(before);
        let reopened = SwarmDb::open_with_migration(path, SWARM_DB_SCHEMA_VERSION, |_, _, _| {
            panic!("a current database must not rerun migrations")
        })
        .unwrap();
        assert_eq!(reopened.integrity_check().await.unwrap(), "ok");
        drop(reopened);
        assert!(SwarmDb::open_with_migration(path, 5, crate::db::migrate_swarm_db).is_err());
    }
    let bak_conn = rusqlite::Connection::open(&bak_path).unwrap();
    let bak_ver: i64 = bak_conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bak_ver, 2);
    let claimed: i64 = bak_conn
        .query_row(
            "SELECT activation_proof_claimed FROM swarm_member_state WHERE member_id = 'pre-upgrade-member'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claimed, 1);
    let bak_ok: String = bak_conn
        .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bak_ok, "ok");

    let bak_v2_conn = rusqlite::Connection::open(&bak_v2).unwrap();
    let bak_v2_ver: i64 = bak_v2_conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bak_v2_ver, 1);
    assert_no_shm_files(tmp.path());
}

mod migration_recovery;

#[tokio::test]
async fn catalog_fts5_triggers_and_lru_eviction() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(DEFAULT_TORRENT_CACHE_MAX_BYTES, 128 * 1024 * 1024);

    let db =
        SwarmCatalogDb::open_with_cache_limit(&tmp.path().join("swarm_catalog.db"), 1024).unwrap();
    assert_eq!(
        db.pragma_snapshot().await.unwrap().user_version,
        SWARM_CATALOG_SCHEMA_VERSION
    );
    db.call_conn(|conn| {
        let id: i32 = conn
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .unwrap();
        assert_eq!(id, SWARM_CATALOG_APPLICATION_ID);
        Ok(())
    })
    .await
    .unwrap();

    // INSERT sync.
    let mut r1 = sample_release(1, 0x11, "Solaris Remux 2160p", "aaaa1111");
    db.upsert_release(r1.clone()).await.unwrap();
    let hits = db.search_fts("Solaris".into(), 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Solaris Remux 2160p");
    assert_eq!(
        db.lookup_by_pieces_root("aaaa1111".into(), 1_000_000)
            .await
            .unwrap(),
        vec![r1.info_hash_v1.clone()]
    );

    // UPDATE sync (old token removed, new token searchable).
    r1.title = "Andrei Rublev Restoration".to_string();
    r1.clean_title = r1.title.to_lowercase();
    db.upsert_release(r1.clone()).await.unwrap();
    assert!(db
        .search_fts("Solaris".into(), 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(db.search_fts("Rublev".into(), 10).await.unwrap().len(), 1);

    // DELETE sync.
    assert!(db.delete_release(r1.info_hash_v1).await.unwrap());
    assert!(db.search_fts("Rublev".into(), 10).await.unwrap().is_empty());

    // LRU eviction (cap = 1024 bytes): insert A (400), B (400), touch A (newer), insert C (400) -> B evicted!
    db.put_cached_torrent(
        "aa".into(),
        vec![1u8; 400],
        Some("2026-01-01T00:00:01Z".into()),
    )
    .await
    .unwrap();
    db.put_cached_torrent(
        "bb".into(),
        vec![2u8; 400],
        Some("2026-01-01T00:00:02Z".into()),
    )
    .await
    .unwrap();
    assert!(db
        .get_cached_torrent("aa".into(), Some("2026-01-01T00:00:05Z".into()))
        .await
        .unwrap()
        .is_some());
    let evicted = db
        .put_cached_torrent(
            "cc".into(),
            vec![3u8; 400],
            Some("2026-01-01T00:00:06Z".into()),
        )
        .await
        .unwrap();
    assert_eq!(evicted, 1);
    assert_eq!(db.cache_total_bytes().await.unwrap(), 800);
    assert!(db
        .get_cached_torrent("bb".into(), None)
        .await
        .unwrap()
        .is_none());
    assert!(db
        .get_cached_torrent("aa".into(), None)
        .await
        .unwrap()
        .is_some());
    assert!(db
        .get_cached_torrent("cc".into(), None)
        .await
        .unwrap()
        .is_some());
    assert_no_shm_files(tmp.path());
}

#[tokio::test]
async fn backend_enforces_four_btn_ptp_isolation_walls() {
    let tmp = TempDir::new().unwrap();
    let cfg = SwarmConfig {
        enabled: true,
        data_dir: tmp.path().join("swarm-data"),
        ..SwarmConfig::default()
    };
    let module = SwarmModule::new(cfg.clone(), EventBus::new(16));
    let backend = module.ensure_opened().await.unwrap();

    // Wall 2: strict bt config disables all public discovery defaults and leaves approved empty.
    let bt_cfg = backend.bt_config();
    assert!(!bt_cfg.enable_dht_public);
    assert!(!bt_cfg.enable_pex_public);
    assert!(!bt_cfg.enable_lsd_public);
    assert!(!bt_cfg.enable_webseeds_public);
    assert!(bt_cfg.require_private_torrents);
    assert!(bt_cfg.approved_private_trackers.is_empty());
    const {
        assert!(!monarr_bt::PUBLIC_DISCOVERY_COMPILED);
    }

    // Wall 1: BTN/PTP/strict domains rejected fail-closed on every source type.
    for bad_host in [
        "https://tracker.broadcasthe.net/announce",
        "https://landof.tv:443/announce",
        "https://please.passthepopcorn.me/announce",
        "monarr-swarm+https://broadcasthe.net/manifest",
        "monarr-swarm+https://landof.tv/manifest",
        "monarr-swarm+https://passthepopcorn.me/manifest",
        "monarr-swarm+https://tracker.broadcasthe%2enet/m/1",
        "monarr-swarm+https://LANDOF%2eTV./m/1",
        "monarr-swarm+https://please.passthepopcorn%2eme/m/1",
        "monarr-swarm+https://tracker.broadcasthe%252enet/m/1",
        "monarr-swarm+https://tracker.broadcasthe.net\\@evil.example/m/1",
        "monarr-swarm+https://bad%ZZhost/m/1",
        r"monarr-swarm+https://safe.example\@landof.tv/m/1",
        "monarr-swarm+https://landof.tv@safe.example/m/1",
        "monarr-swarm+https://safe.example/m/1?tr=https%3A%2F%2Ftracker.example%2Fannounce",
        "https://landof.tv/m?tr=monarr-swarm%2Bhttps%3A%2F%2Fsafe.example%2Fm",
    ] {
        let req = AddTransferRequest::from_source(TransferSource::Magnet(bad_host.to_string()));
        assert!(
            backend.add_transfer(req).await.is_err(),
            "must block {bad_host}"
        );
    }
    let bad_btn_torrent = build_torrent(
        "btn-leak",
        "https://tracker.landof.tv/announce",
        Some(1),
        Some("MONARR-SWARM:abc123"),
    );
    assert!(backend
        .add_transfer(AddTransferRequest::from_source(
            TransferSource::TorrentBytes(bad_btn_torrent)
        ))
        .await
        .is_err());

    // Wall 1: plain magnet & NZB rejected.
    assert!(backend
        .add_transfer(AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into()
        )))
        .await
        .is_err());
    assert!(backend
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            b"<nzb/>".to_vec()
        )))
        .await
        .is_err());

    // Wall 3: non-private and missing/wrong info.source rejected.
    let public_t = build_torrent(
        "public",
        "https://swarm.example/announce",
        Some(0),
        Some("MONARR-SWARM:abc123"),
    );
    let no_src_t = build_torrent("nosrc", "https://swarm.example/announce", Some(1), None);
    let wrong_src_t = build_torrent(
        "wrongsrc",
        "https://swarm.example/announce",
        Some(1),
        Some("BTN"),
    );
    let empty_src_t = build_torrent(
        "emptysrc",
        "https://swarm.example/announce",
        Some(1),
        Some("MONARR-SWARM:"),
    );
    for bad in [public_t, no_src_t, wrong_src_t, empty_src_t] {
        assert!(backend
            .add_transfer(AddTransferRequest::from_source(
                TransferSource::TorrentBytes(bad)
            ))
            .await
            .is_err());
    }

    // Valid private MONARR-SWARM: torrent succeeds and persists 0600.
    let v1_t = build_torrent(
        "valid-release",
        "monarr-swarm+https://mirror.example/announce",
        Some(1),
        Some("MONARR-SWARM:node01"),
    );
    assert!(validate_swarm_metainfo(&v1_t, bt_cfg).is_err());
    let (valid_t, _, _) = crate::catalog::build_test_swarm_torrent(
        "release.mkv",
        b"test release",
        "MONARR-SWARM:node01",
        1,
    );
    let mut escape = AddTransferRequest::from_source(TransferSource::TorrentBytes(valid_t.clone()));
    escape.save_path = Some(tmp.path().join("external"));
    assert!(backend.add_transfer(escape).await.is_err());
    for tag in ["no-swarm", "Exclusive", "BTN", "ptp"] {
        let mut denied =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(valid_t.clone()));
        denied.tags.push(tag.to_string());
        assert!(backend.add_transfer(denied).await.is_err());
    }
    let mut stage = AddTransferRequest::from_source(TransferSource::TorrentBytes(valid_t));
    assert!(backend
        .add_transfer(stage.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("transport unavailable"));
    stage.paused = true;
    stage.tracker_hint = Some("monarr-swarm+https://mirror.example/secret?token=private".into());
    assert!(backend.add_bound_transfer(stage.clone()).await.is_err());
    let added = backend.add_transfer(stage.clone()).await.unwrap();
    assert_eq!(added.backend, TransferBackendKind::MonarrSwarm);
    assert_eq!(added.state, monarr_core::TransferState::Paused);
    assert!(backend.add_transfer(stage).await.is_err());
    let path = backend
        .paths()
        .torrents_dir()
        .join(format!("{}.torrent", added.info_hash));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(validate_swarm_metainfo(&fs::read(&path).unwrap(), bt_cfg).is_ok());
    drop(backend);
    module.shutdown_graceful(Duration::from_secs(8)).await;
    let backend = module.ensure_opened().await.unwrap();
    let recovered = backend.list_transfers().await.unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].added_at, added.added_at);
    assert_eq!(recovered[0].info_hash_v2, added.info_hash_v2);
    assert!(!serde_json::to_string(&recovered)
        .unwrap()
        .contains("mirror.example"));
    backend
        .control_transfer(
            &added.info_hash,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
    for action in [TransferAction::Resume, TransferAction::Recheck] {
        assert!(backend
            .control_transfer(&added.info_hash, action, DeletePolicy::TorrentOnly)
            .await
            .is_err());
    }
    assert!(backend.reannounce_transfer(&added.info_hash).await.is_err());
    assert_eq!(
        backend
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap()
            .state,
        monarr_core::TransferState::Paused
    );
    backend
        .control_transfer(
            &added.info_hash,
            TransferAction::Remove,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();

    // A valid manifest may be routed, but cannot be staged without resolved metainfo.
    let mut manifest = AddTransferRequest::from_source(TransferSource::Magnet(
        "monarr-swarm+https://mirror.example/m/abc".into(),
    ));
    manifest.paused = true;
    assert!(validate_swarm_request(&manifest, backend.bt_config())
        .unwrap()
        .is_none());
    assert!(backend.add_transfer(manifest).await.is_err());
    assert!(backend.list_transfers().await.unwrap().is_empty());

    // Wall 4: O_NOFOLLOW rejects symlinks and traversal.
    let seeds_dir = backend.paths().seeds_dir();
    let real_file = seeds_dir.join("ok.bin");
    fs::write(&real_file, b"payload").unwrap();
    assert!(open_seed_nofollow(&seeds_dir, Path::new("ok.bin")).is_ok());
    assert!(open_seed_nofollow(&seeds_dir, Path::new("../swarm.db")).is_err());
    let nested = seeds_dir.join("enrolled");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("item"), b"managed").unwrap();
    fs::write(nested.join(".monarr-storage-pool"), b"").unwrap();
    assert!(open_seed_nofollow(&seeds_dir, Path::new("enrolled/item")).is_err());
    #[cfg(unix)]
    {
        let link = seeds_dir.join("evil-link");
        std::os::unix::fs::symlink(&real_file, &link).unwrap();
        assert!(open_seed_nofollow(&seeds_dir, Path::new("evil-link")).is_err());
        std::os::unix::fs::symlink(backend.paths().root(), seeds_dir.join("external")).unwrap();
        assert!(open_seed_nofollow(&seeds_dir, Path::new("external/swarm.db")).is_err());
    }

    backend.health_check().await.unwrap();
    module.shutdown_graceful(Duration::from_secs(8)).await;
    assert_no_shm_files(backend.paths().root());
}

#[tokio::test]
async fn disabled_swarm_module_creates_no_directory_or_dbs() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("swarm-data");
    let cfg = SwarmConfig {
        enabled: false,
        data_dir: data_dir.clone(),
        ..SwarmConfig::default()
    };
    let module = SwarmModule::new(cfg, EventBus::new(4));
    assert!(!data_dir.exists());
    assert_eq!(module.health_check().await.unwrap(), "disabled");
    module.shutdown_graceful(Duration::from_secs(1)).await;
    assert!(!data_dir.exists());
}

#[cfg(unix)]
#[test]
fn sigkill_crash_recovery_keeps_integrity_exclusive_wal_and_zero_shm() {
    const CHILD_ENV: &str = "MONARR_SWARM_SIGKILL_CHILD_DIR";
    if let Ok(raw_dir) = std::env::var(CHILD_ENV) {
        let dir = PathBuf::from(raw_dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let sdb = SwarmDb::open(&dir.join("swarm.db")).unwrap();
            let cdb = SwarmCatalogDb::open(&dir.join("swarm_catalog.db")).unwrap();
            let _ = sdb
                .claim_activation_proof_once("crash-mem".into())
                .await
                .unwrap();
            cdb.upsert_release(sample_release(1, 0x33, "Stalker 1979", "cccc3333"))
                .await
                .unwrap();
            println!("MONARR_SWARM_SIGKILL_READY");
            use std::io::Write;
            let _ = std::io::stdout().flush();
            std::thread::sleep(Duration::from_secs(30));
        });
        return;
    }

    let tmp = TempDir::new().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("tests::sigkill_crash_recovery_keeps_integrity_exclusive_wal_and_zero_shm")
        .arg("--nocapture")
        .env(CHILD_ENV, tmp.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sigkill child");

    use std::io::{BufRead, BufReader};
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut saw_ready = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("wait READY");
        if n == 0 {
            break;
        }
        if line.trim() == "MONARR_SWARM_SIGKILL_READY" {
            saw_ready = true;
            break;
        }
    }
    assert!(saw_ready, "child exited before signaling ready");

    // Simulate hard SIGKILL mid-session without clean WAL checkpoint.
    let kill_status = Command::new("kill")
        .args(["-9", &child.id().to_string()])
        .status()
        .expect("send SIGKILL");
    assert!(kill_status.success());
    let _ = child.wait();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let sdb = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
        let cdb = SwarmCatalogDb::open(&tmp.path().join("swarm_catalog.db")).unwrap();

        let sp = sdb.pragma_snapshot().await.unwrap();
        assert_eq!(sp.locking_mode.to_ascii_lowercase(), "exclusive");
        assert_eq!(sp.journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(sp.synchronous, 2);
        assert_eq!(sdb.integrity_check().await.unwrap(), "ok");
        assert!(!sdb
            .claim_activation_proof_once("crash-mem".into())
            .await
            .unwrap());

        let cp = cdb.pragma_snapshot().await.unwrap();
        assert_eq!(cp.locking_mode.to_ascii_lowercase(), "exclusive");
        assert_eq!(cp.journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(cp.synchronous, 2);
        assert_eq!(cdb.integrity_check().await.unwrap(), "ok");
        assert_eq!(cdb.search_fts("Stalker".into(), 5).await.unwrap().len(), 1);

        assert_no_shm_files(tmp.path());
    });
}

#[tokio::test]
async fn fix003_peer_endpoint_refresh_preserves_cached_and_resolves_hostname() {
    let tmp = TempDir::new().unwrap();
    let paths = SwarmPaths::new(tmp.path().join("swarm-data"));
    paths.ensure_dirs_0700().unwrap();
    let db = SwarmDb::open(&paths.swarm_db_path()).unwrap();
    let cdb = SwarmCatalogDb::open(&paths.catalog_db_path()).unwrap();
    let signer = monarr_swarm_crypto::SwarmSigningKey::generate().unwrap();
    let id = crate::peer_transport::SwarmTransportIdentity {
        swarm_id: [0x11; 32],
        member_id: "00000000-0000-0000-0000-000000000001".into(),
        local_signer: signer,
        standing_lease_b64: String::new(),
        epoch_psk: [0x22; 32],
        prev_epoch_psk: None,
        epoch_day: 1,
        witness_roster: vec![],
        revocation_delta_seq: 0,
        sunset_policy: None,
        handshake_timeout: std::time::Duration::from_secs(2),
        is_revoked: None,
    };
    let transport =
        crate::peer_transport::SwarmPeerTransport::new(id, paths, &SwarmConfig::default(), db, cdb)
            .unwrap();
    let cached: std::net::SocketAddr = "127.0.0.1:51820".parse().unwrap();
    transport.register_peer_addr(cached).await;
    transport
        .register_peer_endpoint("nonexistent.invalid.example:51820")
        .await;
    assert_eq!(transport.peer_endpoints().await.len(), 1);
    let _ = transport.refresh_peer_addrs().await;
    assert!(
        transport.peer_addrs().await.contains(&cached),
        "cached SocketAddr must be preserved on transient DNS failure"
    );
    transport.register_peer_endpoint("localhost:51821").await;
    assert!(
        transport.refresh_peer_addrs().await >= 1,
        "localhost endpoint must resolve on refresh"
    );
    assert!(transport
        .peer_addrs()
        .await
        .iter()
        .any(|a| a.port() == 51821));
}

#[tokio::test]
async fn fix006_fix007_fix008_error_state_expired_lease_and_inspect_details() {
    use monarr_core::{AddTransferRequest, TransferBackend, TransferSource, TransferState};
    let tmp = TempDir::new().unwrap();
    let cfg = SwarmConfig {
        enabled: true,
        data_dir: tmp.path().join("swarm-data"),
        ..SwarmConfig::default()
    };
    let module = SwarmModule::new(cfg.clone(), monarr_core::EventBus::new(16));
    let backend = module.ensure_opened().await.unwrap();

    // FIX-008: sanitized metainfo name + inspect_transfer populates hashes & piece counts.
    let src_dir = tmp.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let sample = src_dir.join("Burnin.Signal.Test.mkv");
    fs::write(&sample, vec![0x7Au8; 64 * 1024]).unwrap();
    let built =
        monarr_maker::build_swarm_torrent(sample, "feedbeef01234567", "Monarr-Swarm/1.0".into())
            .unwrap();
    let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes));
    req.paused = true;
    let added = backend.add_transfer(req).await.unwrap();
    assert_eq!(added.name, "Burnin.Signal.Test.mkv");
    assert!(added.piece_size.unwrap_or(0) > 0);
    assert!(added.pieces_num.unwrap_or(0) > 0);
    assert_eq!(added.files.len(), 1);
    assert_eq!(
        added.files[0].path,
        std::path::Path::new("Burnin.Signal.Test.mkv")
    );
    assert_eq!(added.files[0].size_bytes, 64 * 1024);
    let detail = backend.inspect_transfer(&added.info_hash).await.unwrap();
    assert_eq!(detail.info.files.len(), 1);
    assert_eq!(
        detail.infohash_v1.as_deref(),
        Some(added.info_hash.as_str())
    );
    assert_eq!(detail.info_hash_v2, added.info_hash_v2);
    assert_eq!(detail.piece_size, added.piece_size);
    assert_eq!(detail.pieces_num, added.pieces_num);

    // FIX-006: error state maps to TransferState::Error when a live transport is attached.
    let signer = monarr_swarm_crypto::SwarmSigningKey::generate().unwrap();
    let transport = std::sync::Arc::new(
        crate::peer_transport::SwarmPeerTransport::new(
            crate::peer_transport::SwarmTransportIdentity {
                swarm_id: [0x11; 32],
                member_id: "00000000-0000-0000-0000-000000000002".into(),
                local_signer: signer,
                standing_lease_b64: String::new(),
                epoch_psk: [0x22; 32],
                prev_epoch_psk: None,
                epoch_day: 1,
                witness_roster: vec![],
                revocation_delta_seq: 0,
                sunset_policy: None,
                handshake_timeout: std::time::Duration::from_secs(2),
                is_revoked: None,
            },
            backend.paths().clone(),
            &cfg,
            backend.swarm_db().clone(),
            backend.catalog_db().clone(),
        )
        .unwrap(),
    );
    backend.attach_live_transport(transport).await;
    let ih = added.info_hash.clone();
    backend
        .swarm_db()
        .call_conn(move |conn| {
            conn.execute(
                "UPDATE swarm_staged_torrents SET state='error', last_error='peer refused piece 0 (PARTITION_GRACE_72H)' WHERE info_hash_v1=?1",
                [ih],
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    let errored = backend
        .get_transfer(&added.info_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(errored.state, TransferState::Error);
    assert_eq!(errored.client_state.as_deref(), Some("error"));
    assert!(errored
        .error_message
        .as_deref()
        .unwrap_or_default()
        .contains("PARTITION_GRACE_72H"));

    // FIX-007: expired standing lease emits 'EXPIRED' rather than contradicting 'No active lease'.
    backend
        .swarm_db()
        .call_conn(|conn| {
            conn.execute(
                "INSERT INTO swarm_identity(singleton, swarm_id, member_id, node_pubkey_b64, role, sponsor_cert_id, tree_depth, cluster_supernode_id, min_protocol_version, updated_at) VALUES(1, 'sw-1', 'm-exp', 'pk', 'member', 'sp-1', 1, 'sn-1', '1.0', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO swarm_standing_leases(lease_id, member_id, standing, capabilities_json, witness_sigs_json, raw_token, issued_at, expires_at) VALUES('l-exp', 'm-exp', 'ACTIVE', '[]', '[]', 'tok', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z')",
                [],
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    let standing = module
        .dispatch("standing", serde_json::json!({}), None, None)
        .await
        .unwrap();
    assert_eq!(standing["lease_ttl_secs"], 0);
    assert_eq!(standing["lease_standing"], "EXPIRED");
    assert_eq!(standing["standing_label"], "No active lease");
}

#[tokio::test]
async fn broker_profile_rejects_enrollment_without_changing_legacy_jobs() {
    let tmp = TempDir::new().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    db.call_conn(|c| {
        c.execute(
            "INSERT INTO swarm_staged_torrents
             (info_hash_v1,info_hash_v2,total_bytes,added_at,state,generation,verified_pieces,total_pieces)
             VALUES(?1,?2,10,unixepoch(),'paused','existing',1,2)",
            rusqlite::params!["1".repeat(40), "2".repeat(64)],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(matches!(
        db.reserve_broker_profile().await,
        Err(monarr_core::MonarrError::Policy(_))
    ));
    db.call_conn(|c| {
        assert!(c
            .execute("INSERT INTO swarm_broker_profile VALUES(1)", [])
            .is_err());
        let unchanged: bool = c
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM swarm_broker_profile)
                AND EXISTS(SELECT 1 FROM swarm_staged_torrents
                           WHERE generation='existing' AND state='paused' AND broker_seed IS NULL
                             AND verified_pieces=1 AND total_pieces=2)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(unchanged);
        c.execute(
            "INSERT INTO swarm_staged_torrents(info_hash_v1,info_hash_v2,total_bytes,added_at,state)
             VALUES(?1,?2,10,unixepoch(),'downloading')",
            rusqlite::params!["3".repeat(40), "4".repeat(64)],
        ).unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn broker_profile_blocks_unrelated_hashes_even_when_empty_and_after_restart() {
    const INSERT: &str = "INSERT OR REPLACE INTO swarm_staged_torrents
        (info_hash_v1,info_hash_v2,total_bytes,added_at,state,broker_seed)
        VALUES(?1,?2,10,unixepoch(),?3,?4)";
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("swarm.db");
    let db = SwarmDb::open(&path).unwrap();
    db.reserve_broker_profile().await.unwrap();
    db.reserve_broker_profile().await.unwrap();
    db.call_conn(|c| {
        // The first broker connection can fail before any approval is staged.
        let legacy = || {
            c.execute(
                INSERT,
                rusqlite::params!["1".repeat(40), "2".repeat(64), "paused", None::<String>],
            )
        };
        assert!(legacy().is_err());
        c.execute(
            INSERT,
            rusqlite::params!["3".repeat(40), "4".repeat(64), "paused", "approval"],
        )
        .unwrap();
        assert!(legacy().is_err());
        assert_eq!(
            c.execute("DELETE FROM swarm_staged_torrents", []).unwrap(),
            1
        );
        assert!(c.execute("DELETE FROM swarm_broker_profile", []).is_err());
        Ok(())
    })
    .await
    .unwrap();
    drop(db);
    let reopened = SwarmDb::open(&path).unwrap();
    reopened
        .call_conn(|c| {
            assert!(c
                .execute(
                    INSERT,
                    rusqlite::params![
                        "5".repeat(40),
                        "6".repeat(64),
                        "downloading",
                        None::<String>
                    ],
                )
                .is_err());
            c.execute(
                INSERT,
                rusqlite::params!["7".repeat(40), "8".repeat(64), "paused", "another"],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    reopened.reserve_broker_profile().await.unwrap();
}

#[tokio::test]
async fn broker_seed_schema_guards_legacy_upgrade_and_binding_identity() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("swarm.db");
    let v6 = SwarmDb::open_with_migration(&path, 6, crate::db::migrate_swarm_db).unwrap();
    v6.call_conn(|c| {
        c.execute(
            "INSERT INTO swarm_staged_torrents
             (info_hash_v1,info_hash_v2,total_bytes,added_at,state,submission_marker)
             VALUES(?1,?2,10,unixepoch(),'downloading','receipt')",
            rusqlite::params!["1".repeat(40), "2".repeat(64)],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    drop(v6);
    let db = SwarmDb::open(&path).unwrap();
    db.call_conn(|c| {
        assert_eq!(
            c.execute(
                "UPDATE swarm_staged_torrents SET state='seeding'
                 WHERE state='downloading' AND broker_seed IS NULL AND submission_marker='receipt'",
                [],
            )
            .unwrap(),
            1
        );
        let insert = "INSERT OR REPLACE INTO swarm_staged_torrents
            (info_hash_v1,info_hash_v2,total_bytes,added_at,state,broker_seed)
            VALUES(?1,?2,10,unixepoch(),?3,?4)";
        let key = "3".repeat(40);
        let v2 = "4".repeat(64);
        assert!(c
            .execute(insert, rusqlite::params![key, v2, "downloading", ""])
            .is_err());
        c.execute(insert, rusqlite::params![key, v2, "paused", ""])
            .unwrap();
        for sql in [
            "UPDATE swarm_staged_torrents SET state='downloading' WHERE broker_seed IS NOT NULL",
            "UPDATE swarm_staged_torrents SET broker_seed=NULL WHERE broker_seed IS NOT NULL",
            "UPDATE swarm_staged_torrents SET broker_seed='new' WHERE broker_seed IS NULL",
            "UPDATE swarm_staged_torrents SET broker_seed='new' WHERE broker_seed IS NOT NULL",
        ] {
            assert!(c.execute(sql, []).is_err(), "{sql}");
        }
        for (hash, hash_v2) in [(key, "5".repeat(64)), ("6".repeat(40), v2)] {
            assert!(c
                .execute(
                    insert,
                    rusqlite::params![hash, hash_v2, "paused", None::<String>]
                )
                .is_err());
        }
        assert_eq!(
            c.execute(
                "UPDATE swarm_staged_torrents SET state='verifying' WHERE broker_seed=''",
                []
            )
            .unwrap(),
            1
        );
        c.execute("DELETE FROM swarm_staged_torrents WHERE broker_seed=''", [])
            .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    drop(db);
    let reopened = SwarmDb::open(&path).unwrap();
    reopened
        .call_conn(|c| {
            let key = "3".repeat(40);
            let v2 = "4".repeat(64);
            let insert = "INSERT INTO swarm_staged_torrents
            (info_hash_v1,info_hash_v2,total_bytes,added_at,state,broker_seed)
            VALUES(?1,?2,10,unixepoch(),'paused',?3)";
            for binding in [None, Some(""), Some("different")] {
                assert!(c
                    .execute(insert, rusqlite::params![key, "5".repeat(64), binding])
                    .is_err());
                assert!(c
                    .execute(insert, rusqlite::params!["6".repeat(40), v2, binding])
                    .is_err());
            }
            assert!(c
                .execute(insert, rusqlite::params![key, v2, None::<String>])
                .is_err());
            assert!(c
                .execute(insert, rusqlite::params![key, v2, "different"])
                .is_err());
            assert!(c
                .execute("DELETE FROM swarm_broker_seed_reservations", [])
                .is_err());
            assert!(c
                .execute(
                    "UPDATE swarm_broker_seed_reservations SET broker_seed='new'",
                    []
                )
                .is_err());
            assert!(c
                .execute(
                    "INSERT OR REPLACE INTO swarm_broker_seed_reservations VALUES(?1,?2,'new')",
                    rusqlite::params![key, v2],
                )
                .is_err());
            assert_eq!(
                c.execute(insert, rusqlite::params![key, v2, ""]).unwrap(),
                1
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn broker_seed_restart_requires_recheck_and_blocks_legacy_repair() {
    let tmp = TempDir::new().unwrap();
    let cfg = SwarmConfig {
        enabled: true,
        data_dir: tmp.path().join("data"),
        ..Default::default()
    };
    let open = || SwarmModule::new(cfg.clone(), EventBus::new(16));
    let (torrent, meta, v2) = crate::catalog::build_test_swarm_torrent(
        "read-only.mkv",
        b"0123456789",
        "MONARR-SWARM:node01",
        1,
    );
    let hash = meta.info_hash_v1_hex;
    {
        let module = open();
        let backend = module.ensure_opened().await.unwrap();
        let key = hash.clone();
        backend.swarm_db().call_conn(move |c| {
            c.execute(
                "INSERT INTO swarm_staged_torrents
                 (info_hash_v1,info_hash_v2,total_bytes,added_at,state,generation,total_pieces,verified_pieces,verified_map,broker_seed)
                 VALUES(?1,?2,10,unixepoch(),'seeding','legacy',1,1,X'80',NULL),
                       (?3,?4,10,unixepoch(),'seeding','prior',1,1,X'80','malformed')",
                rusqlite::params!["1".repeat(40), "2".repeat(64), key, v2],
            ).unwrap();
            c.execute("INSERT INTO swarm_file_repairs VALUES('stale','old',?1,'interrupted',unixepoch())", [key]).unwrap();
            Ok(())
        }).await.unwrap();
    }
    let module = open();
    let backend = module.ensure_opened().await.unwrap();
    let generation = backend.swarm_db().call_conn(|c| {
        let generation: String = c.query_row(
            "SELECT generation FROM swarm_staged_torrents WHERE state='paused' AND broker_seed='malformed'
             AND verified_pieces=0 AND verified_map IS NULL", [], |r| r.get(0)
        ).unwrap();
        assert_ne!(generation, "prior");
        assert_eq!(c.execute(
            "DELETE FROM swarm_staged_torrents WHERE generation='legacy' AND state='seeding' AND verified_pieces=1",
            [],
        ).unwrap(), 1);
        // Even a full cached map and a previous receipt cannot authorize a rebuild.
        c.execute("UPDATE swarm_staged_torrents SET verified_pieces=1,verified_map=X'80' WHERE broker_seed IS NOT NULL", []).unwrap();
        Ok(generation)
    }).await.unwrap();
    let repairs = backend.file_repairs().await.unwrap();
    assert_eq!(repairs["repairs"], serde_json::json!([]));
    assert!(backend.rebuild_files(&hash, "old", false).await.is_err());
    assert!(backend
        .rebuild_files(&hash, &generation, true)
        .await
        .is_err());
    let path = backend
        .paths()
        .torrents_dir()
        .join(format!("{hash}.torrent"));
    let mut request =
        AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent.clone()));
    request.paused = true;
    assert!(backend.add_transfer(request.clone()).await.is_err());
    assert!(!path.exists());
    fs::write(&path, torrent).unwrap();
    let seed = backend.get_transfer(&hash).await.unwrap().unwrap();
    assert_eq!(seed.has_metadata, Some(true));
    assert!(seed.save_path.as_os_str().is_empty());
    assert!(backend.removal_inventory(true).await.is_err());
    for action in [TransferAction::Pause, TransferAction::Remove] {
        backend
            .control_transfer(&hash, action, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
    }
    assert!(backend.get_transfer(&hash).await.unwrap().is_none());
    assert!(backend.add_transfer(request).await.is_err());
    assert!(backend.get_transfer(&hash).await.unwrap().is_none());
    assert!(backend.rebuild_files(&hash, "old", false).await.is_err());
}

#[tokio::test]
async fn repair_receipts_survive_restart_and_cannot_override_pause_or_remove() {
    let tmp = TempDir::new().unwrap();
    let cfg = SwarmConfig {
        enabled: true,
        data_dir: tmp.path().join("data"),
        ..Default::default()
    };
    let hash = "1".repeat(40);
    let open = || SwarmModule::new(cfg.clone(), EventBus::new(16));
    {
        let module = open();
        let backend = module.ensure_opened().await.unwrap();
        let key = hash.clone();
        backend.swarm_db().call_conn(move |conn|{
            conn.execute("INSERT INTO swarm_staged_torrents
                (info_hash_v1,info_hash_v2,total_bytes,added_at,state,generation,total_pieces,verified_pieces)
                VALUES(?1,?2,10,unixepoch(),'verifying','first',1,1)",rusqlite::params![key,"2".repeat(64)]).unwrap();
            conn.execute("INSERT INTO swarm_file_repairs VALUES('first','initial',?1,'running',unixepoch())",[key]).unwrap();
            Ok(())
        }).await.unwrap();
    }
    let module = open();
    let backend = module.ensure_opened().await.unwrap();
    let rows = backend.file_repairs().await.unwrap();
    assert_eq!(rows["repairs"][0]["repair_status"], "interrupted");
    assert_eq!(rows["repairs"][0]["state"], "paused");
    assert_ne!(rows["repairs"][0]["generation"], "first");
    let retry = backend
        .rebuild_files(&hash, "initial", false)
        .await
        .unwrap();
    assert_eq!(retry["operation_id"], "first");
    assert_eq!(retry["repair_status"], "interrupted");
    for (action, id) in [
        (TransferAction::Pause, "second"),
        (TransferAction::Remove, "third"),
    ] {
        backend.swarm_db().call_conn(move |conn|{
            conn.execute("INSERT INTO swarm_file_repairs SELECT ?1,generation,info_hash_v1,'running',unixepoch() FROM swarm_staged_torrents",[id]).unwrap();
            conn.execute("UPDATE swarm_staged_torrents SET generation=?1, state='verifying'",[id]).unwrap();
            Ok(())
        }).await.unwrap();
        backend
            .control_transfer(&hash, action, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        backend.swarm_db().call_conn(move |conn|{
            let status:String=conn.query_row("SELECT state FROM swarm_file_repairs WHERE id=?1",[id],|r|r.get(0)).unwrap();
            assert_eq!(status,"superseded");
            assert_eq!(conn.execute("UPDATE swarm_staged_torrents SET state='seeding' WHERE generation=?1 AND state='verifying'",[id]).unwrap(),0);
            Ok(())
        }).await.unwrap();
    }
}
