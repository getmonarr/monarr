//! Offline, selected recovery only. Mount a stopped, private /queue/monarr.db,
//! read-only /data/Library and /policy/subtitles.json, and disable networking.
//! --check runs the same queue transitions on a discarded copy in /tmp.
//! --check-trusted also verifies missing revisions on that disposable copy.
//! --apply affects only existing stale jobs and verified media probe caches.
//! --apply-trusted matches --check-trusted for independently verified manifests.
//! stdin is a JSON array of 1..100 {media_file_id,catalog_item_id,sha256,stat_token}.
//! No worker, provider, publication or automatic library scan is started.
//! Media inspection runs in Rust. Older --ffprobe-bin arguments are accepted
//! and ignored, as is the MONARR_REFRESH_FFPROBE_BIN environment variable.
use monarr_db::{
    rusqlite::{Connection, OpenFlags},
    Database, LATEST_SCHEMA_VERSION,
};
use monarr_postprocess::legacy_subtitles::{
    refresh, refresh_trusted, validate, Policy, Report, Selection,
};
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn ensure(ok: bool, msg: &'static str) -> Result<()> {
    if !ok {
        return Err(msg.into());
    }
    Ok(())
}

fn detached(source: &Path) -> Result<()> {
    let m = source.symlink_metadata()?;
    ensure(
        m.is_file()
            && m.nlink() == 1
            && m.mode() & 0o077 == 0
            && source.parent().ok_or("missing parent")?.metadata()?.mode() & 0o077 == 0
            && source.canonicalize()?.as_os_str() == source.as_os_str(),
        "private queue required",
    )?;
    for suffix in ["-wal", "-shm", "-journal", ".cli.sock"] {
        ensure(
            fs::symlink_metadata(format!("{}{suffix}", source.display()))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "offline database required",
        )?;
    }
    let ro = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let c =
        Connection::open_with_flags(format!("file:{}?mode=ro&immutable=1", source.display()), ro)?;
    c.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    let ok=c.query_row("SELECT (SELECT max(version) FROM schema_migrations)=?1
        AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE kind IS NULL OR kind NOT IN ('tv','movie'))
        AND NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)
        AND NOT EXISTS(SELECT 1 FROM arr_commands WHERE lower(trim(status))='started' AND ended_at IS NULL
          AND ((lower(trim(domain)) IN ('sonarr','radarr') AND lower(trim(name))='backup')
            OR (lower(trim(domain))='lidarr' AND lower(trim(name))='rescanfolders')))",[LATEST_SCHEMA_VERSION],|r|r.get::<_,bool>(0))?;
    ensure(ok, "unexpected or unclean queue")
}

async fn run(
    source: &Path,
    library: &Path,
    policy: &Policy,
    batch: &[Selection],
    mode: &str,
) -> Result<Report> {
    validate(policy, batch)?;
    ensure(
        library.canonicalize()?.as_os_str() == library.as_os_str() && library.is_dir(),
        "invalid library",
    )?;
    detached(source)?;
    let apply = matches!(mode, "--apply" | "--apply-trusted");
    let scratch = if apply {
        None
    } else {
        Some(tempfile::tempdir()?)
    };
    let path = if let Some(d) = &scratch {
        let copy = d.path().join("monarr.db");
        fs::copy(source, &copy)?;
        copy
    } else {
        source.to_owned()
    };
    let db = Database::open(&path)?;
    let native = Path::new("native");
    let mut report = match mode {
        "--check-trusted" | "--apply-trusted" => {
            refresh_trusted(&db, batch, library, native, policy).await?
        }
        "--check" | "--apply" => refresh(&db, batch, library, native, policy).await?,
        _ => {
            return Err(
                "explicit --check, --check-trusted, --apply, or --apply-trusted required".into(),
            )
        }
    };
    ensure(db.checkpoint_truncate().await?.0 == 0, "checkpoint failed")?;
    drop(db);
    if !apply {
        report.would_queue = std::mem::take(&mut report.queued);
    }
    Ok(report)
}

async fn cli() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut mode: Option<String> = None;
    let mut queue_db = std::env::var("MONARR_REFRESH_QUEUE_DB")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/queue/monarr.db".to_string());
    let mut library_root = std::env::var("MONARR_REFRESH_LIBRARY_ROOT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/data/Library".to_string());
    let mut policy_file = std::env::var("MONARR_REFRESH_POLICY_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/policy/subtitles.json".to_string());
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            m @ ("--check" | "--check-trusted" | "--apply" | "--apply-trusted") => {
                if mode.replace(m.to_string()).is_some() {
                    return Err("specify exactly one mode flag".into());
                }
                idx += 1;
            }
            "--queue-db" if idx + 1 < args.len() => {
                queue_db.clone_from(&args[idx + 1]);
                idx += 2;
            }
            "--library-root" if idx + 1 < args.len() => {
                library_root.clone_from(&args[idx + 1]);
                idx += 2;
            }
            "--policy-file" if idx + 1 < args.len() => {
                policy_file.clone_from(&args[idx + 1]);
                idx += 2;
            }
            "--ffprobe-bin" if idx + 1 < args.len() => {
                // Compatibility only. Never resolve or execute the supplied path.
                idx += 2;
            }
            _ => {
                return Err(
                    "explicit --check, --check-trusted, --apply, or --apply-trusted required"
                        .into(),
                );
            }
        }
    }
    let Some(mode) = mode else {
        return Err(
            "explicit --check, --check-trusted, --apply, or --apply-trusted required".into(),
        );
    };
    let policy = serde_json::from_reader(File::open(&policy_file)?.take(16_384))?;
    let batch: Vec<Selection> = serde_json::from_reader(std::io::stdin().lock().take(256 * 1024))?;
    let report = run(
        Path::new(&queue_db),
        Path::new(&library_root),
        &policy,
        &batch,
        &mode,
    )
    .await?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(err) = cli().await {
        eprintln!(
            "Subtitle recovery stopped: {err}. Check the offline queue, policy, selected receipts and file identities before resuming."
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_db::{rusqlite::params, MediaFileEntry};
    use monarr_postprocess::{
        legacy_subtitles::{recovery_languages, refresh_trusted_guarded},
        providers::resolve_effective_profile_for_item,
        subtitles::file_mediainfo_fingerprint,
    };
    use serde_json::{json, Value};
    use std::{os::unix::fs::PermissionsExt, sync::Arc};
    fn policy() -> Policy {
        Policy {
            languages: ["en", "es", "fr", "ru"].map(str::to_owned).into(),
            enabled: true,
            live_enabled: true,
            providers_enabled: 2,
        }
    }
    // Build the actual track table before capturing the stat token and SHA.
    // The native metadata reader needs one complete finite segment and cluster.
    fn matroska(audio: &[&str]) -> Vec<u8> {
        fn element(id: u32, body: &[u8]) -> Vec<u8> {
            assert!(body.len() < 0x3fff);
            let mut out: Vec<_> = id
                .to_be_bytes()
                .into_iter()
                .skip_while(|b| *b == 0)
                .collect();
            out.extend((0x4000 | body.len() as u16).to_be_bytes());
            out.extend(body);
            out
        }
        let mut tracks = Vec::new();
        let mut number = 0u8;
        let mut track = |kind, codec: &str, language: &str, settings: Vec<u8>| {
            number += 1;
            let fields = [
                element(0xd7, &[number]),
                element(0x73c5, &[number]),
                element(0x83, &[kind]),
                element(0x86, codec.as_bytes()),
                element(0x22b59d, language.as_bytes()),
                settings,
            ]
            .concat();
            tracks.extend(element(0xae, &fields));
        };
        let size = [
            element(0xb0, &1280u16.to_be_bytes()),
            element(0xba, &720u16.to_be_bytes()),
        ]
        .concat();
        track(1, "V_VP9", "und", element(0xe0, &size));
        for language in audio {
            track(2, "A_AAC", language, element(0xe1, &element(0x9f, &[2])));
        }
        track(17, "S_TEXT/UTF8", "spa", vec![]);
        let mut cue = vec![0x80 | number, 0, 0, 0x80];
        cue.extend(b"hola");
        let cluster = [element(0xe7, &[0]), element(0xa3, &cue)].concat();
        let segment = [element(0x1654ae6b, &tracks), element(0x1f43b675, &cluster)].concat();
        [
            element(0x1a45dfa3, &element(0x4282, b"matroska")),
            element(0x18538067, &segment),
        ]
        .concat()
    }

    async fn fixture(audio: &[&str]) -> Result<(tempfile::TempDir, Vec<Selection>)> {
        let d = tempfile::tempdir()?;
        let root = d.path().canonicalize()?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let path = root.join("monarr.db");
        drop(Database::open(&path)?);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let c = Connection::open(&path)?;
        let mut batch = Vec::new();
        let langs: Vec<_> = policy()
            .languages
            .into_iter()
            .map(|lang| json!({"lang":lang,"audio_exclude":true}))
            .collect();
        c.execute(
            "UPDATE subtitle_language_profiles SET cutoff_lang=NULL,items_json=?1",
            [json!(langs).to_string()],
        )?;
        let video = matroska(audio);
        for id in [
            "good", "held", "active", "retry", "disabled", "wrong", "leased", "planned", "manual",
            "other",
        ] {
            let path = root.join(format!("{id}.mkv"));
            fs::write(&path, &video)?;
            let m = path.metadata()?;
            let item = MediaFileEntry {
                id: id.to_owned(),
                catalog_item_id: id.to_owned(),
                path: path.clone(),
                size_bytes: m.len(),
                dev: m.dev(),
                ino: m.ino(),
                quality_label: String::new(),
                score: 0,
                source_info_hash: None,
                imported_at: chrono::Utc::now(),
            };
            let rev = Database::capture_media_revision(&item).await?;
            c.execute("INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES(?1,'movie','m',?2,'now','now')",params![id,root.to_str()])?;
            c.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at) VALUES(?1,?1,?2,?3,?4,?5,'now')",params![id,path.to_str(),m.len(),m.dev(),m.ino()])?;
            c.execute("INSERT INTO postprocess_jobs(id,module_id,catalog_item_id,media_file_id,job_kind,status,dry_run,last_error,detail_json,created_at,updated_at)
              VALUES('bazarr:fetch:'||?1,'subtitles',?1,?1,'subtitle_fetch','blocked',0,'media file revision unavailable before processing',?2,'now','now')",
              params![id,json!({"missing_languages":["es","ru"]}).to_string()])?;
            if id == "other" {
                continue;
            }
            batch.push(Selection {
                media_file_id: id.to_owned(),
                catalog_item_id: id.to_owned(),
                sha256: if id == "wrong" {
                    "0".repeat(64)
                } else {
                    rev.sha256()
                },
                stat_token: format!(
                    "{}:{}:{}:{}:{}:{}:{}",
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.ctime(),
                    m.ctime_nsec(),
                    m.mtime(),
                    m.mtime_nsec()
                ),
            });
        }
        c.execute_batch("INSERT INTO postprocess_jobs(id,module_id,catalog_item_id,media_file_id,job_kind,status,dry_run,created_at,updated_at)
            SELECT 'plan:'||id,'subtitles',id,id,'subtitle_fetch','planned',id='good','now','now' FROM media_files WHERE id IN ('planned','good');
            INSERT INTO item_subtitle_profiles VALUES('disabled',NULL,1,'now');
            UPDATE postprocess_jobs SET lease_owner='owner' WHERE media_file_id='leased';
            UPDATE postprocess_jobs SET status='queued' WHERE media_file_id='active';
            UPDATE postprocess_jobs SET status='retry_wait' WHERE media_file_id='retry';
            UPDATE postprocess_jobs SET detail_json=json_object('action','delete_track') WHERE media_file_id='manual';
            INSERT INTO kv_settings VALUES('publication.subtitle.v1.test',json_object('state','held','media_file_id','held'),'now');")?;
        Ok((d, batch))
    }

    #[tokio::test]
    async fn trusted_rehearsal_and_single_requeue_preserve_other_jobs() -> Result<()> {
        let (d, batch) = fixture(&["eng"]).await?;
        let root = d.path().canonicalize()?;
        let file = root.join("monarr.db");
        let ff = root.join("absent-legacy-probe");
        let before = fs::read(&file)?;
        let r = run(&file, &root, &policy(), &batch, "--check-trusted").await?;
        assert_eq!((r.would_queue, r.reverified, r.ineligible), (1, 1, 8));
        assert_eq!(before, fs::read(&file)?);
        let db = Database::open(&file)?;
        let r = refresh(&db, &batch, &root, &ff, &policy()).await?;
        assert_eq!(r.queued, 0);
        let r = refresh_trusted(&db, &batch, &root, &ff, &policy()).await?;
        assert_eq!((r.queued, r.reverified), (1, 1));
        let repeated = refresh_trusted(&db, &batch, &root, &ff, &policy()).await?;
        assert_eq!(repeated.queued, 0);
        drop(db);
        let c = Connection::open(&file)?;
        let raw:String=c.query_row("SELECT detail_json FROM postprocess_jobs WHERE id='bazarr:fetch:good' AND status='queued' AND attempts=0",[],|r|r.get(0))?;
        let detail: Value = serde_json::from_str(&raw)?;
        assert_eq!(detail["missing_languages"], json!(["fr", "ru"]));
        assert_eq!(detail["media_fingerprint"]["sha256"], batch[0].sha256);
        assert!(detail["file_revision"].is_string());
        let (snapshot, fingerprint): (String, String) = c.query_row(
            "SELECT mediainfo_json,mediainfo_fingerprint FROM media_file_details WHERE media_file_id='good'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(
            Some(fingerprint),
            file_mediainfo_fingerprint(&root.join("good.mkv"))
        );
        let info: Value = serde_json::from_str(&snapshot)?;
        assert_eq!(info["schema_version"], 1);
        assert_eq!(info["probe_source"], "native_container");
        assert_eq!(info["video_codec"], "vp9");
        assert_eq!(info["video_width"], 1280);
        assert_eq!(info["video_height"], 720);
        assert_eq!(info["audio_languages"], json!(["en"]));
        assert_eq!(info["subtitle_languages"], json!(["es"]));
        assert_eq!(info["subtitle_tracks"][0]["stream_index"], 2);
        assert!(c.query_row("SELECT (SELECT count(*) FROM postprocess_jobs)=12 AND (SELECT count(*) FROM media_file_revisions)=1 AND EXISTS(SELECT 1 FROM postprocess_jobs WHERE id='plan:good' AND dry_run=1 AND status='planned')",[],|r|r.get::<_,bool>(0))?);
        Ok(())
    }
    #[tokio::test]
    async fn french_audio_on_any_track_satisfies_french_without_fetching() -> Result<()> {
        for french in ["fre", "fra", "fr-CA"] {
            let (d, batch) = fixture(&["eng", "rus", french]).await?;
            let root = d.path().canonicalize()?;
            let file = root.join("monarr.db");
            let ff = root.join("absent-legacy-probe");
            let db = Database::open(&file)?;
            // Spanish is embedded. All three other languages have audio.
            let r = refresh_trusted(&db, &batch[..1], &root, &ff, &policy()).await?;
            assert_eq!((r.satisfied, r.queued, r.probe_deferred), (1, 0, 0));
            drop(db);
            let status: String = Connection::open(&file)?.query_row(
                "SELECT status FROM postprocess_jobs WHERE id='bazarr:fetch:good'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(status, "succeeded");
            // Subsequent pass must skip the already-succeeded job without re-probing.
            let db = Database::open(&file)?;
            let repeat = refresh_trusted(&db, &batch[..1], &root, &ff, &policy()).await?;
            assert_eq!(
                (repeat.ineligible, repeat.satisfied, repeat.queued),
                (1, 0, 0)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn requires_valid_language_set_and_matching_profile() -> Result<()> {
        let (d, batch) = fixture(&["eng"]).await?;
        let root = d.path().canonicalize()?;
        let file = root.join("monarr.db");
        let mut p = policy();
        p.languages = ["rus", "fra", "spa", "eng"].map(str::to_owned).into();
        validate(&p, &batch)?;
        let r = run(&file, &root, &p, &batch[..1], "--check-trusted").await?;
        assert_eq!(r.would_queue, 1);
        for invalid in [
            vec![],
            vec![""],
            vec!["und"],
            vec!["mul"],
            vec!["zxx"],
            vec!["mis"],
            vec!["qaa"],
            vec!["aaa"],
            vec!["xx"],
            vec!["es--MX"],
            vec![" en"],
            vec!["en", "en"],
            vec!["ja", "jpn"],
            vec!["en", "es", "ru", "fr", "fre"],
        ] {
            p.languages = invalid.into_iter().map(str::to_owned).collect();
            assert!(validate(&p, &batch).is_err());
        }
        for mismatch in [vec!["en", "es", "ru"], vec!["en", "es", "ru", "de"]] {
            p.languages = mismatch.into_iter().map(str::to_owned).collect();
            let r = run(&file, &root, &p, &batch[..1], "--check-trusted").await?;
            assert_eq!((r.profile_deferred, r.reverified, r.would_queue), (1, 0, 0));
        }
        for edit in [
            "UPDATE subtitle_language_profiles SET items_json=json_set(items_json,'$[2].audio_exclude',json('false'))",
            "UPDATE subtitle_language_profiles SET items_json=json_remove(items_json,'$[2]')",
        ] {
            Connection::open(&file)?.execute(edit,[])?;
            let r=run(&file,&root,&policy(),&batch[..1],"--check-trusted").await?;
            assert_eq!((r.profile_deferred,r.reverified,r.would_queue),(1,0,0));
        }
        Ok(())
    }

    #[tokio::test]
    async fn selected_item_profile_controls_languages_order_and_audio_exclusion() -> Result<()> {
        let (d, batch) = fixture(&["eng", "jpn"]).await?;
        let root = d.path().canonicalize()?;
        let file = root.join("monarr.db");
        let ff = root.join("absent-legacy-probe");
        let items = ["ja", "ben", "ar"].map(|lang| json!({"lang":lang, "audio_exclude":true}));
        let c = Connection::open(&file)?;
        c.execute(
            "INSERT INTO subtitle_language_profiles(id,name,items_json,created_at,updated_at)
             VALUES('custom','Custom',?1,'now','now')",
            [json!(items).to_string()],
        )?;
        c.execute(
            "INSERT INTO item_subtitle_profiles VALUES('good','custom',0,'now')",
            [],
        )?;
        drop(c);
        let db = Database::open(&file)?;
        let profile = resolve_effective_profile_for_item(&db, "good")
            .await?
            .unwrap();
        let languages = recovery_languages(&profile).unwrap();
        assert_eq!(languages, ["ar", "bn", "ja"]);
        let mismatch = refresh_trusted(&db, &batch[..1], &root, &ff, &policy()).await?;
        assert_eq!(
            (
                mismatch.profile_deferred,
                mismatch.reverified,
                mismatch.queued
            ),
            (1, 0, 0)
        );
        let actual = Policy {
            languages,
            ..policy()
        };
        let report = refresh_trusted(&db, &batch[..1], &root, &ff, &actual).await?;
        assert_eq!((report.queued, report.reverified), (1, 1));
        let job = monarr_postprocess::get_postprocess_job(&db, "bazarr:fetch:good")
            .await?
            .unwrap();
        assert_eq!(job.detail_json["missing_languages"], json!(["bn", "ar"]));
        let default = resolve_effective_profile_for_item(&db, "other")
            .await?
            .unwrap();
        assert_eq!(recovery_languages(&default), Some(policy().languages));
        Ok(())
    }

    #[tokio::test]
    async fn restricted_alias_and_revoked_live_gate_fail_closed() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (d, batch) = fixture(&["eng"]).await?;
        let root = d.path().canonicalize()?;
        let file = root.join("monarr.db");
        let ff = root.join("absent-legacy-probe");
        Connection::open(&file)?.execute_batch("UPDATE catalog_items SET kind='adult',root_path='/restricted' WHERE id='other';
            UPDATE media_files SET ino=(SELECT ino FROM media_files WHERE id='good') WHERE id='other';")?;
        let db = Database::open(&file)?;
        let r = refresh_trusted(&db, &batch[..1], &root, &ff, &policy()).await?;
        assert_eq!((r.ineligible, r.reverified, r.queued), (1, 0, 0));
        drop(db);
        Connection::open(&file)?
            .execute("UPDATE catalog_items SET kind='movie' WHERE id='other'", [])?;
        let db = Database::open(&file)?;
        let calls = AtomicUsize::new(0);
        let gate = Arc::new(move || calls.fetch_add(1, Ordering::SeqCst) == 0);
        assert!(
            refresh_trusted_guarded(&db, &batch[..1], &root, &ff, &policy(), gate)
                .await
                .is_err()
        );
        drop(db);
        let c = Connection::open(&file)?;
        assert!(c.query_row("SELECT NOT EXISTS(SELECT 1 FROM media_file_revisions) AND
              EXISTS(SELECT 1 FROM postprocess_jobs WHERE id='bazarr:fetch:good' AND status='blocked')",
              [],|r|r.get::<_,bool>(0))?);
        Ok(())
    }
    #[tokio::test]
    async fn audio_and_policy_block_before_revision() -> Result<()> {
        let (d, batch) = fixture(&["eng", "und"]).await?;
        let root = d.path().canonicalize()?;
        let file = root.join("monarr.db");
        let ff = root.join("absent-legacy-probe");
        let db = Database::open(&file)?;
        let r = refresh_trusted(&db, &batch[..1], &root, &ff, &policy()).await?;
        assert_eq!((r.probe_deferred, r.reverified), (1, 0));
        assert!(refresh_trusted_guarded(
            &db,
            &batch[..1],
            &root,
            &ff,
            &policy(),
            Arc::new(|| false)
        )
        .await
        .is_err());
        drop(db);
        Connection::open(&file)?
            .execute("UPDATE subtitle_language_profiles SET cutoff_lang='en'", [])?;
        let r = run(&file, &root, &policy(), &batch[..1], "--check-trusted").await?;
        assert_eq!((r.profile_deferred, r.reverified), (1, 0));
        Ok(())
    }
}
