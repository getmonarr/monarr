//! Historical transfer observations, never a source of driver bindings.
use super::{source_ref, ClientEvidence, Kind, PreservedDownloadClient};
use crate::harvesters::{
    ensure_snapshot_disk_headroom, sqlite_sidecar_path, MAX_SNAPSHOT_DB_BYTES,
};
use monarr_core::TransferState;
use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MAX_ROWS: usize = 100_000;
const MAX_COMPACT_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn is_export(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name.ends_with(".monarr-bt.sqlite")
        || name.strip_suffix(".json").is_some_and(|stem| {
            matches!(stem.len(), 40 | 64) || path.parent().is_some_and(|p| p.ends_with("state"))
        })
}

fn normalize_hash(s: &str) -> Option<String> {
    (matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| s.to_ascii_lowercase())
}

fn standalone(path: &Path) -> Option<Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || !meta.permissions().readonly() || meta.len() > MAX_SNAPSHOT_DB_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return None;
        }
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(path, suffix);
        if !matches!(fs::symlink_metadata(sidecar), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            return None;
        }
    }
    Some(meta)
}

fn same_revision(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if a.dev() != b.dev() || a.ino() != b.ino() {
            return false;
        }
    }
    a.len() == b.len() && a.modified().is_ok() && a.modified().ok() == b.modified().ok()
}

struct Observation {
    hash: Option<String>,
    alternate: Option<String>,
    held: Option<PreservedDownloadClient>,
}

// a78e0e4, crates/monarr-bt/src/resume.rs. Read only the identity and
// observation fields of the flattened envelope. Never open referenced files,
// deserialize tracker credentials, quarantine exports or start a swarm.
#[derive(serde::Deserialize)]
struct CompactState<'a> {
    schema_version: u32,
    info_hash: &'a str,
    state: TransferState,
    #[serde(default)]
    start_paused_after_metadata: bool,
    #[serde(borrow)]
    metainfo_fallback: Option<CompactHashes<'a>>,
}

#[derive(serde::Deserialize)]
struct CompactHashes<'a> {
    info_hash_v1_hex: &'a str,
    info_hash_v2_hex: Option<&'a str>,
}

fn load_compact(path: &Path) -> Option<Observation> {
    let hash = normalize_hash(path.file_stem()?.to_str()?)?;
    let before = standalone(path)?;
    if before.len() > MAX_COMPACT_BYTES {
        return None;
    }
    let source = File::open(path).ok()?;
    if !same_revision(&before, &source.metadata().ok()?) {
        return None;
    }
    let mut raw = zeroize::Zeroizing::new(Vec::new());
    let copied = source.take(before.len() + 1).read_to_end(&mut raw).ok()?;
    if copied as u64 != before.len() || !same_revision(&before, &standalone(path)?) {
        return None;
    }
    let parsed: CompactState<'_> = serde_json::from_slice(&raw).ok()?;
    if parsed.schema_version != 1 || !hash.eq_ignore_ascii_case(parsed.info_hash) {
        return None;
    }
    let alternate = if let Some(fallback) = parsed.metainfo_fallback {
        let v1 = normalize_hash(fallback.info_hash_v1_hex).filter(|s| s.len() == 40)?;
        let v2 = match fallback.info_hash_v2_hex {
            Some(s) => Some(normalize_hash(s).filter(|s| s.len() == 64)?),
            None => None,
        };
        if hash == v1 {
            v2
        } else if v2.as_ref() == Some(&hash) {
            Some(v1)
        } else {
            return None;
        }
    } else {
        None
    };
    Some(Observation {
        hash: Some(hash),
        alternate,
        held: Some(PreservedDownloadClient::new(
            Kind::MonarrBt,
            path.as_os_str().as_encoded_bytes(),
            ClientEvidence::CompactStateV1 {
                observed_state: parsed.state,
                start_paused_after_metadata: parsed.start_paused_after_metadata,
                ambiguous_identity: false,
            },
            None,
        )),
    })
}

fn load_snapshot(path: &Path, remaining: usize) -> Option<Vec<Observation>> {
    // Never attach the source to SQLite. Even a read-only SQLite connection
    // could acquire locks or create sidecars next to an original export.
    let before = standalone(path)?;
    let source = File::open(path).ok()?;
    if !same_revision(&before, &source.metadata().ok()?) {
        return None;
    }
    let tmp = tempfile::tempdir().ok()?;
    ensure_snapshot_disk_headroom(tmp.path(), before.len()).ok()?;
    let copy = tmp.path().join("snapshot.sqlite");
    let copied = io::copy(
        &mut source.take(before.len() + 1),
        &mut File::create(&copy).ok()?,
    )
    .ok()?;
    if copied != before.len() || !same_revision(&before, &standalone(path)?) {
        return None;
    }
    let db = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .ok()?;
    let kind: String = db
        .query_row("PRAGMA main.table_list('transfers')", [], |r| r.get(2))
        .ok()?;
    if kind != "table" {
        return None;
    }
    // 0043 retained the old transfers_v41 table. Only the current table is
    // authoritative for this export. Avoid the normal qBittorrent display alias.
    let has_v2: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('transfers') WHERE name='info_hash_v2')",
            [],
            |r| r.get(0),
        )
        .ok()?;
    let v2_column = if has_v2 { "info_hash_v2" } else { "NULL" };
    let mut stmt = db.prepare(&format!(
        "SELECT rowid, backend, info_hash, state, {v2_column} FROM main.transfers NOT INDEXED ORDER BY rowid LIMIT ?1"
    )).ok()?;
    let mut rows = stmt.query([remaining as i64 + 1]).ok()?;
    let mut observations = Vec::new();
    while let Some(row) = rows.next().ok()? {
        if observations.len() == remaining {
            return None;
        }
        let hash = row.get_ref(2).ok()?.as_str().ok().and_then(normalize_hash);
        let raw_v2 = match row.get_ref(4).ok()? {
            rusqlite::types::ValueRef::Null => None,
            rusqlite::types::ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                Ok("") => None,
                Ok(text) => Some(Ok(text)),
                Err(_) => Some(Err(())),
            },
            _ => Some(Err(())),
        };
        let (alternate, malformed_v2) = match raw_v2 {
            None => (None, false),
            Some(Ok(text)) => match normalize_hash(text).filter(|v2| v2.len() == 64) {
                Some(v2) => ((Some(&v2) != hash.as_ref()).then_some(v2), false),
                None => (None, true),
            },
            Some(Err(())) => (None, true),
        };
        let backend = row.get_ref(1).ok()?.as_str().ok()?;
        let held = if backend.len() <= 64 && super::historical_backend(backend) {
            let observed_state = match row.get_ref(3).ok()?.as_str().unwrap_or_default() {
                "Paused" | "paused" => Some(TransferState::Paused),
                "Seeding" | "seeding" => Some(TransferState::Seeding),
                "Downloading" | "downloading" => Some(TransferState::Downloading),
                "FetchingMetadata" | "fetching_metadata" => Some(TransferState::FetchingMetadata),
                "Queued" | "queued" => Some(TransferState::Queued),
                "Checking" | "checking" => Some(TransferState::Checking),
                "Completed" | "completed" => Some(TransferState::Completed),
                "Error" | "error" => Some(TransferState::Error),
                _ => None,
            };
            Some(PreservedDownloadClient::new(
                Kind::MonarrBt,
                path.as_os_str().as_encoded_bytes(),
                ClientEvidence::OfflineSnapshot {
                    row_id: row.get(0).ok()?,
                    observed_state,
                    ambiguous_identity: hash.is_none() || malformed_v2,
                },
                None,
            ))
        } else {
            None
        };
        observations.push(Observation {
            hash,
            alternate,
            held,
        });
    }
    Some(observations)
}

pub(crate) fn inventory_exports(
    explicit: &[PathBuf],
    preserved: &mut Vec<PreservedDownloadClient>,
    warnings: &mut Vec<String>,
) {
    let paths: BTreeSet<_> = explicit.iter().filter(|p| is_export(p)).collect();
    let mut observations = Vec::new();
    let mut incomplete = false;
    for path in paths {
        if path.extension().is_some_and(|ext| ext == "json") {
            if let Some(entry) = load_compact(path).filter(|_| observations.len() < MAX_ROWS) {
                observations.push(entry);
            } else {
                incomplete = true;
                warnings.push(format!(
                    "Skipped compact Monarr BT export {}. Supply a standalone read-only version 1 state file up to 16 MiB with a matching 40 or 64 digit hexadecimal JSON filename.",
                    source_ref(path.as_os_str().as_encoded_bytes())
                ));
            }
        } else if let Some(entries) = load_snapshot(path, MAX_ROWS - observations.len()) {
            observations.extend(entries);
        } else {
            incomplete = true;
            warnings.push(format!(
                "Skipped offline Monarr BT snapshot {}. Supply a standalone read-only SQLite export without links or sidecars, up to 512 MiB and {MAX_ROWS} transfers in total.",
                source_ref(path.as_os_str().as_encoded_bytes())
            ));
        }
    }
    // A hash can occur on another driver, instance or export. Keep every
    // native observation distinct and never choose an owner or latest state.
    let mut counts = BTreeMap::new();
    for hash in observations
        .iter()
        .flat_map(|o| o.hash.iter().chain(o.alternate.iter()))
    {
        *counts.entry(hash.clone()).or_insert(0usize) += 1;
    }
    for observation in observations {
        if let Some(mut entry) = observation.held {
            if let ClientEvidence::OfflineSnapshot {
                ambiguous_identity, ..
            }
            | ClientEvidence::CompactStateV1 {
                ambiguous_identity, ..
            } = &mut entry.evidence
            {
                *ambiguous_identity |= incomplete
                    || observation.hash.is_none_or(|h| counts[&h] > 1)
                    || observation.alternate.is_some_and(|h| counts[&h] > 1);
            }
            preserved.push(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        build_cutover_patch, build_transition_plan, discover_and_harvest, ClientDisposition,
        CutoverRequest, DiscoverRequest, DiscoveryBundle, ModuleId, TopologyReport,
    };

    fn seal(path: &Path) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }

    async fn discover(paths: &[&Path]) -> DiscoveryBundle {
        discover_and_harvest(&DiscoverRequest {
            search_roots: paths.iter().map(|p| p.to_path_buf()).collect(),
            use_default_paths: false,
            probe_localhost: false,
            docker_host: Some("disabled".into()),
            ..DiscoverRequest::default()
        })
        .await
    }

    fn compact(hash: &str, state: &str, requested: bool) -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1, "info_hash": hash, "state": state,
            "start_paused_after_metadata": requested,
            "save_path": "../../private-media", "tags": ["private-tag"],
            "downloaded_bytes": 1024, "uploaded_bytes": 7, "seed_time_secs": 0,
            "added_at": "2025-01-01T00:00:00Z",
            "tracker_status": "http://private.invalid/?token=sensitive-key"
        })
    }

    #[tokio::test]
    async fn preserved_clients_compact_states_distinguish_pause_requests_and_snapshot_collisions() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        fs::create_dir(&state).unwrap();
        let v1 = "a".repeat(40);
        let v2 = "b".repeat(64);
        let paused = state.join(format!("{v1}.json"));
        let waiting = state.join(format!("{v2}.json"));
        let first = compact(&v1.to_uppercase(), "paused", false).to_string();
        let second = compact(&v2, "fetching_metadata", true).to_string();
        fs::write(&paused, &first).unwrap();
        fs::write(&waiting, &second).unwrap();
        seal(&paused);
        seal(&waiting);
        let implicit = discover(&[&state]).await;
        assert!(implicit
            .report
            .ecosystem
            .preserved_download_clients
            .is_empty());
        let explicit = discover(&[&waiting, &paused, &paused]).await;
        assert!(explicit.report.apps.is_empty() && explicit.secrets.is_empty());
        let plan = build_transition_plan(&explicit.report, &TopologyReport::default());
        assert_eq!(plan.preserved_download_clients.len(), 2);
        for (row, observed_state, requested) in [
            (0, TransferState::Paused, false),
            (1, TransferState::FetchingMetadata, true),
        ] {
            let held = &plan.preserved_download_clients[row];
            assert_eq!(held.disposition, ClientDisposition::HistoricalHeldReadOnly);
            assert_eq!(
                held.evidence,
                ClientEvidence::CompactStateV1 {
                    observed_state,
                    start_paused_after_metadata: requested,
                    ambiguous_identity: false,
                }
            );
        }
        assert!(plan.summary_notes.iter().any(|s| s.contains("1 paused")));
        assert!(
            plan.default_backend.is_none() && plan.shadow_config_patch.get("clients").is_none()
        );
        assert!(plan.artifacts.stop_commands.is_empty());

        let sqlite = root.path().join("private-copy.monarr-bt.sqlite");
        let db = Connection::open(&sqlite).unwrap();
        db.execute_batch(
            "CREATE TABLE transfers(info_hash TEXT, info_hash_v2 TEXT, backend TEXT, state TEXT)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO transfers VALUES(?1, ?2, 'native_bt', 'Seeding')",
            [&v1, &v2],
        )
        .unwrap();
        drop(db);
        seal(&sqlite);
        let mixed = discover(&[&sqlite, &waiting, &paused]).await.report;
        let held = &mixed.ecosystem.preserved_download_clients;
        assert_eq!(held.len(), 3);
        assert!(held.iter().all(|e| matches!(
            e.evidence,
            ClientEvidence::CompactStateV1 {
                ambiguous_identity: true,
                ..
            } | ClientEvidence::OfflineSnapshot {
                ambiguous_identity: true,
                ..
            }
        )));
        let cutover = build_cutover_patch(&mixed, &CutoverRequest::default());
        assert!(cutover.domains.is_empty() && cutover.stop_commands.is_empty());
        let repeated = discover(&[&paused, &waiting, &sqlite]).await.report;
        assert_eq!(held, &repeated.ecosystem.preserved_download_clients);
        let rendered = serde_json::to_string(&(&mixed, &plan, &cutover)).unwrap();
        for private in [
            v1.as_str(),
            v2.as_str(),
            "private-",
            "private.invalid",
            "sensitive-key",
        ] {
            assert!(!rendered.contains(private));
        }
        assert_eq!(fs::read_to_string(paused).unwrap(), first);
        assert_eq!(fs::read_to_string(waiting).unwrap(), second);
    }

    #[tokio::test]
    async fn preserved_clients_compact_reject_wrong_version_identity_or_unsafe_source() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        fs::create_dir(&state).unwrap();
        let mut paths = Vec::new();
        for n in 0..8 {
            let hash = format!("{n:040x}");
            let mut data = compact(&hash, "paused", false);
            let mut path = state.join(format!("{hash}.json"));
            match n {
                0 => path = state.join("invalid-sensitive.json"),
                1 => data["schema_version"] = 2.into(),
                2 => {
                    data.as_object_mut().unwrap().remove("schema_version");
                }
                3 => data["info_hash"] = "b".repeat(40).into(),
                4 => data["state"] = "unknown".into(),
                5 => {
                    data["metainfo_fallback"] =
                        serde_json::json!({"info_hash_v1_hex": "a".repeat(40)})
                }
                6 => data["start_paused_after_metadata"] = "yes".into(),
                _ => {} // Leave this valid file writable.
            }
            fs::write(&path, data.to_string()).unwrap();
            if n != 7 {
                seal(&path);
            }
            paths.push(path);
        }
        let result = discover(&paths.iter().map(PathBuf::as_path).collect::<Vec<_>>()).await;
        assert_eq!(result.report.warnings.len(), paths.len());
        assert!(result
            .report
            .ecosystem
            .preserved_download_clients
            .is_empty());
        assert!(result.secrets.is_empty() && result.report.apps.is_empty());
        assert!(!serde_json::to_string(&result.report)
            .unwrap()
            .contains("sensitive"));
        assert!(paths.iter().all(|p| p.exists()));
    }

    #[tokio::test]
    async fn preserved_clients_offline_pre_and_post_0043_are_held_without_rebinding() {
        let tmp = tempfile::tempdir().unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        for current in [false, true] {
            let path = tmp
                .path()
                .join(format!("private-{current}.monarr-bt.sqlite"));
            if current {
                monarr_db::Database::open_in_memory()
                    .unwrap()
                    .backup_into(&path)
                    .await
                    .unwrap();
            }
            let db = Connection::open(&path).unwrap();
            if !current {
                db.execute_batch(include_str!(
                    "../../../monarr-db/migrations/0001_initial.sql"
                ))
                .unwrap();
            }
            let insert = "INSERT INTO transfers(info_hash, backend, state, name, save_path, added_at, updated_at)
                VALUES (?1, ?2, ?3, 'http://private.invalid/?token=sensitive-key', '../../private-file', 'then', 'then')";
            db.execute(insert, [hash, "native_bt", "Paused"]).unwrap();
            db.execute(
                insert,
                [
                    "http://private.invalid/secret",
                    "monarr_bt",
                    "sensitive-key",
                ],
            )
            .unwrap();
            if current {
                // Retained pre-migration rows must not duplicate current observations.
                db.execute("INSERT INTO transfers_v41(info_hash, backend, state, name, save_path, added_at, updated_at)
                    VALUES (?1, 'native_bt', 'Seeding', 'old', '/old', 'then', 'then')", [hash]).unwrap();
                db.execute(insert, [hash, "qbittorrent", "Downloading"])
                    .unwrap();
                db.execute(insert, [hash, "monarr-bt", "Seeding"]).unwrap();
            }
            drop(db);
            seal(&path);
            let before = fs::read(&path).unwrap();
            let bundle = discover(&[&path, &path]).await;
            let report = bundle.report;
            assert!(bundle.secrets.is_empty() && report.apps.is_empty());
            assert!(report.ecosystem.download_clients.is_empty());
            let plan = build_transition_plan(&report, &TopologyReport::default());
            assert!(plan.default_backend.is_none());
            assert!(!plan.recommended_modules.contains(&ModuleId::BtExternal));
            assert!(plan.shadow_config_patch.get("clients").is_none());
            assert!(
                plan.artifacts.stop_commands.is_empty()
                    && plan.artifacts.rollback_commands.is_empty()
            );
            assert!(plan.summary_notes.iter().any(|s| s.contains("1 paused")));
            let cut = build_cutover_patch(&report, &CutoverRequest::default());
            assert!(cut.domains.is_empty() && cut.stop_commands.is_empty());
            let held = &plan.preserved_download_clients;
            assert_eq!(held.len(), if current { 3 } else { 2 });
            assert!(held.iter().all(|e| e.engine == Kind::MonarrBt
                && e.disposition == ClientDisposition::HistoricalHeldReadOnly));
            assert_eq!(
                held[0].evidence,
                ClientEvidence::OfflineSnapshot {
                    row_id: 1,
                    observed_state: Some(TransferState::Paused),
                    ambiguous_identity: current,
                }
            );
            assert_eq!(
                held[1].evidence,
                ClientEvidence::OfflineSnapshot {
                    row_id: 2,
                    observed_state: None,
                    ambiguous_identity: true,
                }
            );
            if current {
                assert!(matches!(
                    held[2].evidence,
                    ClientEvidence::OfflineSnapshot {
                        observed_state: Some(TransferState::Seeding),
                        ambiguous_identity: true,
                        ..
                    }
                ));
            }
            let json = serde_json::to_string(&(&report, &plan, &cut)).unwrap();
            for private in [
                hash,
                "private.invalid",
                "sensitive-key",
                "private-file",
                "private-true",
                "private-false",
            ] {
                assert!(!json.contains(private));
            }
            let repeated = discover(&[&path]).await;
            assert_eq!(held, &repeated.report.ecosystem.preserved_download_clients);
            assert_eq!(fs::read(&path).unwrap(), before);
            assert!(standalone(&path).is_some());
        }
        // A directory scan does not authorize discovery of DB exports.
        assert!(discover(&[tmp.path()])
            .await
            .report
            .ecosystem
            .preserved_download_clients
            .is_empty());
    }

    #[tokio::test]
    async fn preserved_clients_offline_reject_unsafe_files_without_disclosing_paths() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sensitive.monarr-bt.sqlite");
        let live = root.path().join("monarr.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE transfers(info_hash TEXT, backend TEXT, state TEXT);
            INSERT INTO transfers VALUES('abc','native_bt','Paused')",
        )
        .unwrap();
        drop(db);
        fs::copy(&path, &live).unwrap();
        seal(&live);
        let before = fs::read(&path).unwrap();
        let rejected = discover(&[&path, &live]).await.report;
        assert!(rejected.ecosystem.preserved_download_clients.is_empty());
        assert_eq!(rejected.warnings.len(), 1);
        assert!(!rejected.warnings[0].contains("sensitive"));
        let fake = root.path().join("directory.monarr-bt.sqlite");
        fs::create_dir(&fake).unwrap();
        fs::write(fake.join("qBittorrent.conf"), b"forged").unwrap();
        let rejected = discover(&[&fake]).await.report;
        assert!(rejected.apps.is_empty());
        assert_eq!(rejected.warnings.len(), 1);
        seal(&path);
        #[cfg(unix)]
        {
            let linked = root.path().join("linked.monarr-bt.sqlite");
            std::os::unix::fs::symlink(&path, &linked).unwrap();
            let report = discover(&[&linked]).await.report;
            assert!(report.ecosystem.preserved_download_clients.is_empty());
            assert_eq!(report.warnings.len(), 1);
        }
        let wal = sqlite_sidecar_path(&path, "-wal");
        fs::write(&wal, b"uncheckpointed").unwrap();
        let report = discover(&[&path]).await.report;
        assert!(report.ecosystem.preserved_download_clients.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(fs::read(&wal).unwrap(), b"uncheckpointed");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read(live).unwrap(), before);
    }

    #[tokio::test]
    async fn preserved_clients_missing_and_truncated_exports_emit_warnings_and_mark_ambiguity() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        fs::create_dir(&state).unwrap();

        let missing_sqlite = root.path().join("missing.monarr-bt.sqlite");
        let missing_json = state.join(format!("{}.json", "c".repeat(40)));
        let missing_report = discover(&[&missing_sqlite, &missing_json]).await.report;
        assert!(missing_report
            .ecosystem
            .preserved_download_clients
            .is_empty());
        assert_eq!(missing_report.warnings.len(), 2);
        assert!(!missing_sqlite.exists() && !missing_json.exists());

        let empty_json = state.join(format!("{}.json", "d".repeat(40)));
        let trunc_json = state.join(format!("{}.json", "e".repeat(40)));
        let empty_sqlite = root.path().join("empty.monarr-bt.sqlite");
        let trunc_sqlite = root.path().join("truncated.monarr-bt.sqlite");
        let full_sqlite = root.path().join("source.sqlite");
        let db = Connection::open(&full_sqlite).unwrap();
        db.execute_batch(
            "CREATE TABLE transfers(info_hash TEXT, backend TEXT, state TEXT);
             INSERT INTO transfers VALUES('0123456789abcdef0123456789abcdef01234567','native_bt','Paused');",
        )
        .unwrap();
        drop(db);
        let trunc_bytes = fs::read(&full_sqlite).unwrap()[..100].to_vec();

        fs::write(&empty_json, b"").unwrap();
        fs::write(&trunc_json, br#"{"schema_version":1,"info_hash":"#).unwrap();
        fs::write(&empty_sqlite, b"").unwrap();
        fs::write(&trunc_sqlite, &trunc_bytes).unwrap();
        for path in [&empty_json, &trunc_json, &empty_sqlite, &trunc_sqlite] {
            seal(path);
        }

        let truncated_report = discover(&[&empty_json, &trunc_json, &empty_sqlite, &trunc_sqlite])
            .await
            .report;
        assert!(truncated_report
            .ecosystem
            .preserved_download_clients
            .is_empty());
        assert_eq!(truncated_report.warnings.len(), 4);

        let paused_hash = "f".repeat(40);
        let valid_paused = state.join(format!("{paused_hash}.json"));
        let paused_body = compact(&paused_hash, "paused", false).to_string();
        fs::write(&valid_paused, &paused_body).unwrap();
        seal(&valid_paused);

        let first = discover(&[&valid_paused, &trunc_sqlite]).await.report;
        let second = discover(&[&trunc_sqlite, &valid_paused]).await.report;
        assert_eq!(first.warnings.len(), 1);
        assert_eq!(second.warnings.len(), 1);
        assert_eq!(
            first.ecosystem.preserved_download_clients,
            second.ecosystem.preserved_download_clients
        );
        let held = &first.ecosystem.preserved_download_clients;
        assert_eq!(held.len(), 1);
        assert_eq!(
            held[0].disposition,
            ClientDisposition::HistoricalHeldReadOnly
        );
        assert_eq!(
            held[0].evidence,
            ClientEvidence::CompactStateV1 {
                observed_state: TransferState::Paused,
                start_paused_after_metadata: false,
                ambiguous_identity: true,
            }
        );
        let plan = build_transition_plan(&first, &TopologyReport::default());
        assert!(plan.default_backend.is_none());
        assert!(plan.artifacts.stop_commands.is_empty());
        assert!(fs::metadata(&valid_paused)
            .unwrap()
            .permissions()
            .readonly());
        assert_eq!(fs::read_to_string(&valid_paused).unwrap(), paused_body);
        assert_eq!(fs::read(&trunc_sqlite).unwrap(), trunc_bytes);
    }

    #[tokio::test]
    async fn preserved_clients_real_unsupported_client_path_stays_disabled_and_read_only() {
        let root = tempfile::tempdir().unwrap();
        let deluge_dir = root.path().join("deluge");
        let deluge_state_dir = deluge_dir.join("state");
        fs::create_dir_all(&deluge_state_dir).unwrap();

        let deluge_conf = deluge_dir.join("core.conf");
        let deluge_state = deluge_state_dir.join("torrents.json");
        let aria2_conf = root.path().join("aria2.conf");
        let rtorrent_rc = root.path().join(".rtorrent.rc");

        let deluge_body =
            r#"{"file":1}{"daemon_port":58846,"listen_ports":[6881,6891],"password":"secret"}"#;
        let state_body = r#"{"torrents":[]}"#;
        let aria2_body = "rpc-secret=secret\n";
        let rtorrent_body = "network.xmlrpc.dialect.set = i8\n";

        fs::write(&deluge_conf, deluge_body).unwrap();
        fs::write(&deluge_state, state_body).unwrap();
        fs::write(&aria2_conf, aria2_body).unwrap();
        fs::write(&rtorrent_rc, rtorrent_body).unwrap();
        for path in [&deluge_conf, &deluge_state, &aria2_conf, &rtorrent_rc] {
            seal(path);
        }

        let bundle = discover(&[&deluge_conf, &deluge_state, &aria2_conf, &rtorrent_rc]).await;
        assert!(bundle.report.apps.is_empty());
        assert!(bundle.secrets.is_empty());
        assert!(bundle.report.ecosystem.download_clients.is_empty());
        assert_eq!(bundle.report.warnings.len(), 1);

        let preserved = &bundle.report.ecosystem.preserved_download_clients;
        assert_eq!(preserved.len(), 3);
        assert!(preserved.iter().all(|c| {
            c.disposition == ClientDisposition::UnsupportedDisabledReadOnly
                && c.evidence == ClientEvidence::LocalConfig
        }));
        assert!(preserved.iter().any(|c| c.engine == Kind::Deluge));
        assert!(preserved.iter().any(|c| c.engine == Kind::Aria2));
        assert!(preserved.iter().any(|c| c.engine == Kind::Rtorrent));

        let plan = build_transition_plan(&bundle.report, &TopologyReport::default());
        assert!(plan.default_backend.is_none());
        assert!(plan.shadow_config_patch.get("clients").is_none());
        assert!(plan.artifacts.stop_commands.is_empty());

        let cutover = build_cutover_patch(&bundle.report, &CutoverRequest::default());
        assert!(cutover.domains.is_empty() && cutover.stop_commands.is_empty());

        for (path, expected) in [
            (&deluge_conf, deluge_body),
            (&deluge_state, state_body),
            (&aria2_conf, aria2_body),
            (&rtorrent_rc, rtorrent_body),
        ] {
            assert!(fs::metadata(path).unwrap().permissions().readonly());
            assert_eq!(fs::read_to_string(path).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn preserved_clients_paused_export_reopens_twice_with_unowned_slots() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("private-archive.monarr-bt.sqlite");
        monarr_db::Database::open_in_memory()
            .unwrap()
            .backup_into(&archive)
            .await
            .unwrap();

        let paused_hash = "1111222233334444555566667777888899990000";
        let sibling_hash = "aaaa222233334444555566667777888899990000";
        let save_path = "/downloads/private-media/season-01";
        let expected_slots = [
            (0i64, "private-dir/ep01.mkv", 1_048_576i64),
            (2i64, "private-dir/extras/ep02.mkv", 2_097_152i64),
            (5i64, "private-dir/subtitles/ep02.srt", 4_096i64),
        ];

        let db = Connection::open(&archive).unwrap();
        let insert_transfer = "INSERT INTO transfers(
                info_hash, name, backend, state, tracker_status, save_path, added_at, updated_at, instance_id, remote_id
            ) VALUES (?1, 'http://private.invalid/?token=sensitive-key', 'native_bt', ?2,
                'http://private.invalid/announce?passkey=secret-cred', ?3, '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z', '', '')";
        db.execute(insert_transfer, [paused_hash, "Paused", save_path])
            .unwrap();
        db.execute(insert_transfer, [sibling_hash, "UnknownState", save_path])
            .unwrap();

        let insert_slot = "INSERT INTO transfer_file_bindings(
                info_hash, file_index, relative_path, size_bytes, catalog_item_id, match_source, confidence, updated_at, binding_id
            ) VALUES (?1, ?2, ?3, ?4, 'item-1', 'filename', 0.9, '2025-01-01T00:00:00Z', '')";
        for &(file_index, relative_path, size_bytes) in &expected_slots {
            db.execute(
                insert_slot,
                rusqlite::params![paused_hash, file_index, relative_path, size_bytes],
            )
            .unwrap();
        }
        drop(db);
        seal(&archive);

        let before_bytes = fs::read(&archive).unwrap();
        let mut source = archive.clone();
        for generation in [1, 2] {
            let reopened = root
                .path()
                .join(format!("private-gen{generation}.monarr-bt.sqlite"));
            fs::copy(&source, &reopened).unwrap();
            seal(&reopened);

            assert!(standalone(&archive).is_some());
            assert!(standalone(&reopened).is_some());

            let ro =
                Connection::open_with_flags(&reopened, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            ro.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
                .unwrap();

            let mut transfer_stmt = ro
                .prepare(
                    "SELECT info_hash, backend, state, save_path, instance_id, remote_id
                     FROM main.transfers ORDER BY rowid",
                )
                .unwrap();
            let transfers: Vec<(String, String, String, String, String, String)> = transfer_stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(
                transfers,
                vec![
                    (
                        paused_hash.to_string(),
                        "native_bt".to_string(),
                        "Paused".to_string(),
                        save_path.to_string(),
                        String::new(),
                        String::new(),
                    ),
                    (
                        sibling_hash.to_string(),
                        "native_bt".to_string(),
                        "UnknownState".to_string(),
                        save_path.to_string(),
                        String::new(),
                        String::new(),
                    ),
                ]
            );

            let mut slot_stmt = ro
                .prepare(
                    "SELECT info_hash, file_index, relative_path, size_bytes, binding_id
                     FROM main.transfer_file_bindings ORDER BY file_index",
                )
                .unwrap();
            let slots: Vec<(String, i64, String, i64, String)> = slot_stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(
                slots,
                expected_slots
                    .iter()
                    .map(|&(idx, rel, size)| (
                        paused_hash.to_string(),
                        idx,
                        rel.to_string(),
                        size,
                        String::new()
                    ))
                    .collect::<Vec<_>>()
            );
            drop(slot_stmt);
            drop(transfer_stmt);
            drop(ro);

            let bundle = discover(&[&reopened]).await;
            assert!(bundle.secrets.is_empty() && bundle.report.apps.is_empty());
            assert!(bundle.report.ecosystem.download_clients.is_empty());
            let held = &bundle.report.ecosystem.preserved_download_clients;
            assert_eq!(held.len(), 2);
            assert!(held.iter().all(|e| e.engine == Kind::MonarrBt
                && e.disposition == ClientDisposition::HistoricalHeldReadOnly));
            assert_eq!(
                held[0].evidence,
                ClientEvidence::OfflineSnapshot {
                    row_id: 1,
                    observed_state: Some(TransferState::Paused),
                    ambiguous_identity: false,
                }
            );
            assert_eq!(
                held[1].evidence,
                ClientEvidence::OfflineSnapshot {
                    row_id: 2,
                    observed_state: None,
                    ambiguous_identity: false,
                }
            );

            let plan = build_transition_plan(&bundle.report, &TopologyReport::default());
            assert!(plan.default_backend.is_none());
            assert!(!plan.recommended_modules.contains(&ModuleId::BtExternal));
            assert!(plan.shadow_config_patch.get("clients").is_none());
            assert!(
                plan.artifacts.stop_commands.is_empty()
                    && plan.artifacts.rollback_commands.is_empty()
            );
            assert!(plan.summary_notes.iter().any(|s| s.contains("1 paused")));

            let cutover = build_cutover_patch(&bundle.report, &CutoverRequest::default());
            assert!(cutover.domains.is_empty() && cutover.stop_commands.is_empty());

            let rendered = serde_json::to_string(&(&bundle.report, &plan, &cutover)).unwrap();
            for private in [
                paused_hash,
                sibling_hash,
                "private-archive",
                "private-gen",
                "private-media",
                "season-01",
                "private-dir",
                "ep01.mkv",
                "ep02.mkv",
                "ep02.srt",
                "private.invalid",
                "sensitive-key",
                "secret-cred",
            ] {
                assert!(!rendered.contains(private));
            }

            for path in [&archive, &reopened] {
                assert!(fs::metadata(path).unwrap().permissions().readonly());
                assert_eq!(fs::read(path).unwrap(), before_bytes);
                for suffix in ["-wal", "-shm", "-journal"] {
                    assert!(!sqlite_sidecar_path(path, suffix).exists());
                }
            }
            source = reopened;
        }
    }

    #[tokio::test]
    async fn preserved_clients_compact_and_sqlite_reopen_twice_with_incomplete_ownership_disabled_writes(
    ) {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        fs::create_dir(&state_dir).unwrap();

        let compact_hash = "222233334444555566667777888899990000aaaa";
        let compact_path = state_dir.join(format!("{compact_hash}.json"));
        // Minimal compact export with incomplete ownership metadata (no save_path/tags/metainfo_fallback).
        let compact_body = serde_json::json!({
            "schema_version": 1,
            "info_hash": compact_hash,
            "state": "paused",
            "start_paused_after_metadata": true
        })
        .to_string();
        fs::write(&compact_path, &compact_body).unwrap();
        seal(&compact_path);

        let sqlite_hash = "33334444555566667777888899990000aaaabbbb";
        let malformed_v2_hash = "4444555566667777888899990000aaaabbbbcccc";
        let archive = root.path().join("incomplete-owner.monarr-bt.sqlite");
        let db = Connection::open(&archive).unwrap();
        db.execute_batch(
            "CREATE TABLE transfers(info_hash TEXT, info_hash_v2 TEXT, backend TEXT, state TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO transfers VALUES (?1, '', 'native_bt', 'paused')",
            [sqlite_hash],
        )
        .unwrap();
        db.execute(
            "INSERT INTO transfers VALUES (?1, 'not-a-valid-v2-hash', 'monarr-bt', 'UnknownCustomState')",
            [malformed_v2_hash],
        )
        .unwrap();
        drop(db);
        seal(&archive);

        let deluge_conf = root.path().join("core.conf");
        let aria2_conf = root.path().join("aria2.conf");
        let rtorrent_rc = root.path().join(".rtorrent.rc");
        fs::write(
            &deluge_conf,
            r#"{"file":1}{"daemon_port":58846,"listen_ports":[6881,6891]}"#,
        )
        .unwrap();
        fs::write(&aria2_conf, "enable-rpc=true\n").unwrap();
        fs::write(&rtorrent_rc, "network.scgi.open_local = /tmp/rt.sock\n").unwrap();
        for p in [&deluge_conf, &aria2_conf, &rtorrent_rc] {
            seal(p);
        }

        let compact_before = fs::read(&compact_path).unwrap();
        let archive_before = fs::read(&archive).unwrap();

        let mut baseline = None;
        for _reopen in 0..2 {
            let bundle = discover(&[
                &compact_path,
                &archive,
                &deluge_conf,
                &aria2_conf,
                &rtorrent_rc,
            ])
            .await;
            assert!(bundle.secrets.is_empty());
            assert!(bundle.report.apps.is_empty());
            assert!(bundle.report.ecosystem.download_clients.is_empty());
            assert!(bundle.report.warnings.is_empty());

            let held = &bundle.report.ecosystem.preserved_download_clients;
            assert_eq!(held.len(), 6);
            assert!(held.iter().any(|e| {
                e.engine == Kind::MonarrBt
                    && e.disposition == ClientDisposition::HistoricalHeldReadOnly
                    && e.evidence
                        == ClientEvidence::CompactStateV1 {
                            observed_state: TransferState::Paused,
                            start_paused_after_metadata: true,
                            ambiguous_identity: false,
                        }
            }));
            assert!(held.iter().any(|e| {
                e.engine == Kind::MonarrBt
                    && e.disposition == ClientDisposition::HistoricalHeldReadOnly
                    && e.evidence
                        == ClientEvidence::OfflineSnapshot {
                            row_id: 1,
                            observed_state: Some(TransferState::Paused),
                            ambiguous_identity: false,
                        }
            }));
            assert!(held.iter().any(|e| {
                e.engine == Kind::MonarrBt
                    && e.disposition == ClientDisposition::HistoricalHeldReadOnly
                    && e.evidence
                        == ClientEvidence::OfflineSnapshot {
                            row_id: 2,
                            observed_state: None,
                            ambiguous_identity: true,
                        }
            }));
            for kind in [Kind::Deluge, Kind::Aria2, Kind::Rtorrent] {
                assert!(held.iter().any(|e| {
                    e.engine == kind
                        && e.disposition == ClientDisposition::UnsupportedDisabledReadOnly
                        && e.evidence == ClientEvidence::LocalConfig
                }));
            }

            let plan = build_transition_plan(&bundle.report, &TopologyReport::default());
            assert!(plan.default_backend.is_none());
            assert!(plan.shadow_config_patch.get("clients").is_none());
            assert!(plan.artifacts.stop_commands.is_empty());
            assert!(plan.artifacts.rollback_commands.is_empty());

            let cutover = build_cutover_patch(&bundle.report, &CutoverRequest::default());
            assert!(cutover.domains.is_empty() && cutover.stop_commands.is_empty());

            if let Some(prev) = &baseline {
                assert_eq!(prev, held);
            } else {
                baseline = Some(held.clone());
            }

            assert_eq!(fs::read(&compact_path).unwrap(), compact_before);
            assert_eq!(fs::read(&archive).unwrap(), archive_before);
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(!sqlite_sidecar_path(&archive, suffix).exists());
            }
        }
    }
}
