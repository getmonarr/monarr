use super::*;
use tempfile::{tempdir, TempDir};

const CRASH_EXIT_CODE: i32 = 86;
const ENV_CRASH_POINT: &str = "MONARR_TDARR_TEST_CRASH_POINT";
const ENV_CRASH_CHILD: &str = "MONARR_TDARR_TEST_CRASH_CHILD";
const ENV_CRASH_DB: &str = "MONARR_TDARR_TEST_CRASH_DB";
const ENV_CRASH_FILE_ID: &str = "MONARR_TDARR_TEST_CRASH_FILE_ID";
const ENV_CRASH_SOURCE: &str = "MONARR_TDARR_TEST_CRASH_SOURCE";
const ENV_CRASH_STAGED: &str = "MONARR_TDARR_TEST_CRASH_STAGED";
const ENV_CRASH_MODE: &str = "MONARR_TDARR_TEST_CRASH_MODE";

const ORIGINAL_BYTES: &[u8] = b"ORIGINAL-SEED-BYTES";
const TRANSCODED_BYTES: &[u8] = b"TRANSCODED-HEVC-PAYLOAD";
const EXTERNAL_BYTES: &[u8] = b"EXTERNAL-USER-MODIFIED";

/// Exits with code 86 only when the explicit test crash-point env, child-name env,
/// and exact child test argument all match.
pub(super) fn exit_if_requested(point: &str) {
    let Ok(requested_point) = std::env::var(ENV_CRASH_POINT) else {
        return;
    };
    if requested_point != point {
        return;
    }
    let Ok(expected_child) = std::env::var(ENV_CRASH_CHILD) else {
        return;
    };
    if !expected_child.is_empty() && std::env::args().any(|arg| arg == expected_child) {
        std::process::exit(CRASH_EXIT_CODE);
    }
}

fn child_test_name() -> String {
    let mod_path = module_path!()
        .split_once("::")
        .map(|(_, rest)| rest)
        .unwrap_or(module_path!());
    format!("{mod_path}::transcode_crash_child_publish")
}

fn sample_item(id: &str, title: &str, root_path: PathBuf) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.into(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: Some(2016),
        external_id: Some("tt15239678".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path,
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn test_engine(db: Database) -> TranscodeEngine {
    TranscodeEngine::new(
        TranscodeModuleConfig {
            dry_run: false,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        },
        db,
        EventBus::default(),
    )
}

fn has_scratch_dir(root: &Path) -> bool {
    std::fs::read_dir(root).unwrap().flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with(".monarr-transcode-")
    })
}

fn spawn_crash_child(
    crash_point: &str,
    db_path: &Path,
    file_id: &str,
    source: &Path,
    staged_path: &Path,
    mode: TranscodeActionMode,
) {
    let exe = std::env::current_exe().unwrap();
    let child_name = child_test_name();
    let mode_val = match mode {
        TranscodeActionMode::CopyOnWrite => "cow",
        TranscodeActionMode::SafeInPlace => "inplace",
        TranscodeActionMode::Block => panic!("unsupported crash test mode"),
    };
    let output = std::process::Command::new(exe)
        .args(["--exact", &child_name])
        .env(ENV_CRASH_POINT, crash_point)
        .env(ENV_CRASH_CHILD, &child_name)
        .env(ENV_CRASH_DB, db_path)
        .env(ENV_CRASH_FILE_ID, file_id)
        .env(ENV_CRASH_SOURCE, source)
        .env(ENV_CRASH_STAGED, staged_path)
        .env(ENV_CRASH_MODE, mode_val)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(CRASH_EXIT_CODE),
        "child did not exit with {CRASH_EXIT_CODE}: status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct CrashFixture {
    _dir: TempDir,
    root: PathBuf,
    db_path: PathBuf,
    source: PathBuf,
    seed: Option<PathBuf>,
    file: MediaFileEntry,
    orig_identity: FileIdentity,
    staged_path: PathBuf,
}

async fn setup_crash_fixture(mode: TranscodeActionMode, crash_point: &str) -> CrashFixture {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db_path = root.join("tdarr_crash.db");
    let source = root.join(match mode {
        TranscodeActionMode::CopyOnWrite => "BladeRunner.mkv",
        TranscodeActionMode::SafeInPlace => "Standalone.mkv",
        TranscodeActionMode::Block => panic!("unsupported crash test mode"),
    });
    std::fs::write(&source, ORIGINAL_BYTES).unwrap();

    let seed = if mode == TranscodeActionMode::CopyOnWrite {
        let seed_path = root.join("seed-BladeRunner.mkv");
        std::fs::hard_link(&source, &seed_path).unwrap();
        Some(seed_path)
    } else {
        None
    };

    let orig_identity = StorageEngine::inspect_file(&source).unwrap();
    let db = Database::open(&db_path).unwrap();
    let item = sample_item("mv-crash", "Blade Runner", root.clone());
    let file = MediaFileEntry {
        id: "mf-crash".into(),
        catalog_item_id: item.id.clone(),
        path: source.clone(),
        size_bytes: orig_identity.size_bytes,
        dev: orig_identity.dev,
        ino: orig_identity.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    };
    db.register_verified_media(&[item], vec![file.clone()])
        .await
        .unwrap();
    drop(db);

    let target = match mode {
        TranscodeActionMode::CopyOnWrite => cow_output_path(&source),
        TranscodeActionMode::SafeInPlace => source.clone(),
        TranscodeActionMode::Block => unreachable!(),
    };
    let mut staged = StagedOutput::new(staging_temp_path(&source, &target)).unwrap();
    std::fs::write(&staged.path, TRANSCODED_BYTES).unwrap();
    std::fs::File::open(&staged.path)
        .unwrap()
        .sync_all()
        .unwrap();
    let staged_path = staged.path.clone();
    staged.disarm();

    spawn_crash_child(crash_point, &db_path, &file.id, &source, &staged_path, mode);

    CrashFixture {
        _dir: dir,
        root,
        db_path,
        source,
        seed,
        file,
        orig_identity,
        staged_path,
    }
}

#[tokio::test]
async fn transcode_crash_child_publish() {
    if std::env::var_os(ENV_CRASH_POINT).is_none() {
        return;
    }
    let db_path = PathBuf::from(std::env::var_os(ENV_CRASH_DB).unwrap());
    let file_id = std::env::var(ENV_CRASH_FILE_ID).unwrap();
    let source = PathBuf::from(std::env::var_os(ENV_CRASH_SOURCE).unwrap());
    let staged_path = PathBuf::from(std::env::var_os(ENV_CRASH_STAGED).unwrap());
    let mode = match std::env::var(ENV_CRASH_MODE).unwrap().as_str() {
        "cow" => TranscodeActionMode::CopyOnWrite,
        "inplace" => TranscodeActionMode::SafeInPlace,
        other => panic!("unexpected crash mode: {other}"),
    };

    let db = Database::open(&db_path).unwrap();
    let file = db.verified_media_file(&file_id).await.unwrap().unwrap();
    let original = StorageEngine::inspect_file(&source).unwrap();
    let staged = StagedOutput {
        path: staged_path,
        armed: true,
    };
    let res = test_engine(db)
        .publish_transcode(staged, file, source, original, mode)
        .await;
    panic!("child publish_transcode did not hit crash point: {res:?}");
}

#[tokio::test]
async fn transcode_crash_copy_on_write_roll_forward() {
    for point in ["installed", "committed"] {
        let fx = setup_crash_fixture(TranscodeActionMode::CopyOnWrite, point).await;
        let db = Database::open(&fx.db_path).unwrap();
        let engine = test_engine(db.clone());

        let recovered = engine
            .recover_publication(&fx.file, &fx.source)
            .await
            .unwrap()
            .expect("expected CopyOnWrite publication recovery");
        let expected_cow = cow_output_path(&fx.source);
        assert_eq!(recovered.path, expected_cow);
        assert_eq!(std::fs::read(&expected_cow).unwrap(), TRANSCODED_BYTES);

        let verified = db
            .verified_media_file(&recovered.id)
            .await
            .unwrap()
            .expect("recovered CopyOnWrite revision must be verified");
        let stat = StorageEngine::inspect_file(&expected_cow).unwrap();
        assert_eq!(
            (verified.size_bytes, verified.dev, verified.ino),
            (stat.size_bytes, stat.dev, stat.ino)
        );
        assert!(db.verified_media_file(&fx.file.id).await.unwrap().is_some());

        let seed = fx.seed.as_ref().unwrap();
        assert_eq!(std::fs::read(seed).unwrap(), ORIGINAL_BYTES);
        assert_eq!(
            StorageEngine::inspect_file(seed).unwrap().ino,
            fx.orig_identity.ino
        );
        assert_eq!(
            StorageEngine::inspect_file(&fx.source).unwrap().ino,
            fx.orig_identity.ino
        );
        assert_ne!(stat.ino, fx.orig_identity.ino);
        assert!(!has_scratch_dir(&fx.root));

        assert!(engine
            .recover_publication(&fx.file, &fx.source)
            .await
            .unwrap()
            .is_none());
        assert_eq!(db.list_media_files(None).await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn transcode_crash_safe_in_place_roll_forward() {
    for point in ["installed", "committed"] {
        let fx = setup_crash_fixture(TranscodeActionMode::SafeInPlace, point).await;
        let db = Database::open(&fx.db_path).unwrap();
        let engine = test_engine(db.clone());

        let recovered = engine
            .recover_publication(&fx.file, &fx.source)
            .await
            .unwrap()
            .expect("expected SafeInPlace publication recovery");
        assert_eq!(recovered.id, fx.file.id);
        assert_eq!(recovered.path, fx.source);
        assert_eq!(std::fs::read(&fx.source).unwrap(), TRANSCODED_BYTES);

        let verified = db
            .verified_media_file(&fx.file.id)
            .await
            .unwrap()
            .expect("recovered SafeInPlace revision must be verified");
        let stat = StorageEngine::inspect_file(&fx.source).unwrap();
        assert_eq!(
            (verified.size_bytes, verified.dev, verified.ino),
            (stat.size_bytes, stat.dev, stat.ino)
        );
        assert!(!has_scratch_dir(&fx.root));

        assert!(engine
            .recover_publication(&fx.file, &fx.source)
            .await
            .unwrap()
            .is_none());
        assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn transcode_crash_external_modification_refuses_safely() {
    // 1. CopyOnWrite precommit: external replacement of destination must fail closed
    // without altering the user's file, staging output, or protected seed.
    let cow_fx = setup_crash_fixture(TranscodeActionMode::CopyOnWrite, "installed").await;
    let cow_dest = cow_output_path(&cow_fx.source);
    let user_tmp = cow_fx.root.join("external-user.tmp");
    std::fs::write(&user_tmp, EXTERNAL_BYTES).unwrap();
    std::fs::rename(&user_tmp, &cow_dest).unwrap();

    let cow_db = Database::open(&cow_fx.db_path).unwrap();
    let cow_engine = test_engine(cow_db);
    assert!(cow_engine
        .recover_publication(&cow_fx.file, &cow_fx.source)
        .await
        .is_err());
    assert_eq!(std::fs::read(&cow_dest).unwrap(), EXTERNAL_BYTES);
    assert_eq!(
        std::fs::read(&cow_fx.staged_path).unwrap(),
        TRANSCODED_BYTES
    );
    assert_eq!(
        std::fs::read(cow_fx.seed.as_ref().unwrap()).unwrap(),
        ORIGINAL_BYTES
    );

    // 2. SafeInPlace postcommit: external modification of output must fail closed
    // without altering the user's file or retained backup.
    let inplace_fx = setup_crash_fixture(TranscodeActionMode::SafeInPlace, "committed").await;
    std::fs::write(&inplace_fx.source, EXTERNAL_BYTES).unwrap();
    let backup_path = inplace_fx.staged_path.with_file_name("original");

    let inplace_db = Database::open(&inplace_fx.db_path).unwrap();
    let inplace_engine = test_engine(inplace_db);
    assert!(inplace_engine
        .recover_publication(&inplace_fx.file, &inplace_fx.source)
        .await
        .is_err());
    assert_eq!(std::fs::read(&inplace_fx.source).unwrap(), EXTERNAL_BYTES);
    assert_eq!(std::fs::read(&backup_path).unwrap(), ORIGINAL_BYTES);
}

#[tokio::test]
async fn tdarr_unmanic_fileflows_recipe_translation_and_fail_closed_hold() {
    let tdarr_preset = serde_json::json!({
        "source": "tdarr",
        "name": "H264 to HEVC MKV",
        "flowPlugins": [
            { "pluginName": "inputFile" },
            { "pluginName": "checkVideoCodec", "inputsDB": { "codecs": ["h264"] } },
            { "pluginName": "checkVideoResolution", "inputsDB": { "minWidth": 1280 } },
            { "pluginName": "ffmpegCommandRemuxContainer", "inputsDB": { "container": "mkv" } },
            { "pluginName": "ffmpegCommandKeepAudioLanguages", "inputsDB": { "keep_audio_languages": ["eng", "jpn"] } },
            { "pluginName": "ffmpegCommandSetVideoEncoder", "inputsDB": { "codec": "hevc", "hardware": "cpu", "threads": 4, "crf": 22 } },
            { "pluginName": "ffmpegCommandVerify" }
        ]
    });
    let tdarr_out = translate_flow_preset(&tdarr_preset);
    let tdarr_recipe = tdarr_out
        .recipe()
        .expect("supported Tdarr flow preset should translate");
    assert_eq!(tdarr_recipe.version, CONVERSION_RECIPE_VERSION);
    assert_eq!(tdarr_recipe.source_kind, ConversionSourceKind::Tdarr);
    assert!(!tdarr_recipe.distributed_execution);
    assert!(tdarr_recipe.steps.iter().any(|s| matches!(
        s,
        ConversionStep::HealthCheck {
            require_full_decode: true,
            ..
        }
    )));

    let unmanic_preset = serde_json::json!({
        "source": "unmanic",
        "name": "Unmanic AV1",
        "plugins": [
            { "plugin_id": "filter_container", "config": { "containers": ["mp4", "mkv"] } },
            { "plugin_id": "strip_subtitle_streams", "config": { "keep_subtitle_languages": ["eng"] } },
            { "plugin_id": "encoder_video_av1", "config": { "hardware": "cpu", "threads": 8 } }
        ]
    });
    let unmanic_out = translate_flow_preset(&unmanic_preset);
    let unmanic_recipe = unmanic_out
        .recipe()
        .expect("supported Unmanic preset should translate");
    assert_eq!(unmanic_recipe.source_kind, ConversionSourceKind::Unmanic);
    assert!(unmanic_recipe.steps.iter().any(|s| matches!(
        s,
        ConversionStep::HealthCheck {
            require_full_decode: true,
            ..
        }
    )));

    let fileflows_preset = serde_json::json!({
        "source": "fileflows",
        "name": "FileFlows Remux & Encode",
        "Nodes": [
            { "FlowElementUid": "FileFlows.VideoNodes.VideoFile" },
            { "FlowElementUid": "FileFlows.VideoNodes.FFmpegBuilderRemuxToMKV" },
            { "FlowElementUid": "FileFlows.VideoNodes.FFmpegBuilderVideoEncode", "Model": { "codec": "hevc", "hardware": "nvenc", "threads": 4 } }
        ]
    });
    let ff_out = translate_flow_preset(&fileflows_preset);
    let ff_recipe = ff_out
        .recipe()
        .expect("supported FileFlows preset should translate");
    assert_eq!(ff_recipe.source_kind, ConversionSourceKind::FileFlows);

    // FileFlows node graph cycles or dangling connections MUST fail-closed into Held.
    let cyclic_fileflows = serde_json::json!({
        "source": "fileflows",
        "name": "Cyclic Flow",
        "Nodes": [
            { "Uid": "n1", "FlowElementUid": "FileFlows.VideoNodes.VideoFile" },
            { "Uid": "n2", "FlowElementUid": "FileFlows.VideoNodes.FFmpegBuilderRemuxToMKV" },
            { "Uid": "n3", "FlowElementUid": "FileFlows.VideoNodes.FFmpegBuilderVideoEncode", "Model": { "codec": "hevc", "hardware": "cpu", "threads": 4 } }
        ],
        "Connections": [
            { "InputNode": "n1", "OutputNode": "n2" },
            { "InputNode": "n2", "OutputNode": "n3" },
            { "InputNode": "n3", "OutputNode": "n2" }
        ]
    });
    let cyclic_held = translate_flow_preset(&cyclic_fileflows);
    assert!(cyclic_held.is_held(), "cyclic FileFlows graph must hold");
    assert!(
        cyclic_held
            .held_reason()
            .is_some_and(|r| r.contains("cycle")),
        "expected cycle hold reason, got {:?}",
        cyclic_held.held_reason()
    );

    // Unknown plugins across all three ecosystems MUST fail-closed into Held naming the plugin.
    for (source, bad_preset, expected_plugin) in [
        (
            "tdarr",
            serde_json::json!({
                "source": "tdarr",
                "flowPlugins": [
                    { "pluginName": "Tdarr_Plugin_unknown_custom_script" }
                ]
            }),
            "Tdarr_Plugin_unknown_custom_script",
        ),
        (
            "unmanic",
            serde_json::json!({
                "source": "unmanic",
                "plugins": [
                    { "plugin_id": "unmanic_custom_arbitrary_shell" }
                ]
            }),
            "unmanic_custom_arbitrary_shell",
        ),
        (
            "fileflows",
            serde_json::json!({
                "source": "fileflows",
                "Nodes": [
                    { "FlowElementUid": "FileFlows.Custom.RunShellBinary" }
                ]
            }),
            "FileFlows.Custom.RunShellBinary",
        ),
    ] {
        let held = translate_flow_preset(&bad_preset);
        assert!(held.is_held(), "{source} unknown plugin must hold");
        assert_eq!(
            held.unrecognized_plugin(),
            Some(expected_plugin),
            "{source} must name unrecognized plugin"
        );
    }

    // Distributed/remote conversion workers must remain disabled (held).
    let remote_preset = serde_json::json!({
        "source": "tdarr",
        "remoteWorker": true,
        "flowPlugins": [
            { "pluginName": "ffmpegCommandSetVideoEncoder", "inputsDB": { "codec": "hevc" } }
        ]
    });
    assert!(translate_flow_preset(&remote_preset).is_held());

    // Execute claimed postprocess job with an unknown plugin: MUST return Held without
    // spawning FFmpeg, touching the source file, or overwriting postprocess_jobs.status.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = Database::open(&root.join("held.db")).unwrap();
    let source = root.join("Movie.mkv");
    std::fs::write(&source, ORIGINAL_BYTES).unwrap();
    let orig_id = StorageEngine::inspect_file(&source).unwrap();
    let item = sample_item("mv-held", "Held Movie", root.clone());
    let file = MediaFileEntry {
        id: "mf-held".into(),
        catalog_item_id: item.id.clone(),
        path: source.clone(),
        size_bytes: orig_id.size_bytes,
        dev: orig_id.dev,
        ino: orig_id.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    };
    db.register_verified_media(&[item], vec![file.clone()])
        .await
        .unwrap();

    let now = Utc::now();
    let job = PostprocessJobV2Row {
        id: "pp-held-1".into(),
        module_id: "transcode".into(),
        catalog_item_id: Some("mv-held".into()),
        media_file_id: Some("mf-held".into()),
        job_kind: "transcode".into(),
        status: "running".into(),
        priority: 50,
        attempts: 1,
        max_attempts: 3,
        next_run_at: now,
        started_at: Some(now),
        finished_at: None,
        lease_owner: Some("boot#claim-1".into()),
        lease_expires_at: Some(now + chrono::Duration::seconds(60)),
        last_error: None,
        inode_lock_checked: true,
        dry_run: false,
        detail_json: serde_json::json!({
            "preset": {
                "source": "tdarr",
                "flowPlugins": [
                    { "pluginName": "Tdarr_Plugin_unknown_custom_x" }
                ]
            }
        }),
        result_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.insert_postprocess_job_v2(&job).await.unwrap();

    let canary_ffmpeg = root.join("nonexistent-ffmpeg");
    let canary_ffprobe = root.join("nonexistent-ffprobe");
    let engine = test_engine(db.clone());
    let outcome = engine
        .execute_claimed_postprocess_job_with_tools(
            &job,
            &canary_ffmpeg,
            &canary_ffprobe,
            Some(std::slice::from_ref(&root)),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(outcome["outcome"], "held");
    assert_eq!(outcome["held"], true);
    assert_eq!(outcome["executed"], false);
    assert_eq!(
        outcome["unrecognized_plugin"],
        "Tdarr_Plugin_unknown_custom_x"
    );
    assert_eq!(std::fs::read(&source).unwrap(), ORIGINAL_BYTES);
    let stored = db
        .list_postprocess_jobs_v2(Some("mv-held".into()))
        .await
        .unwrap();
    assert_eq!(stored[0].status, "running");
}

#[tokio::test]
async fn publication_invalidates_probe_cache_and_flags_dependent_subtitles_while_preserving_seeds()
{
    use monarr_core::MediaInfoSummary;

    // 1. SafeInPlace publication invalidates media_file_details probe cache, flags
    //    dependent subtitle_tracks for timing revalidation, and enqueues subtitle_sync.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = Database::open(&root.join("inplace_invalidate.db")).unwrap();
    let source = root.join("Standalone.mkv");
    std::fs::write(&source, ORIGINAL_BYTES).unwrap();
    let orig_id = StorageEngine::inspect_file(&source).unwrap();
    let item = sample_item("mv-sub-inval", "Standalone", root.clone());
    let file = MediaFileEntry {
        id: "mf-sub-inval".into(),
        catalog_item_id: item.id.clone(),
        path: source.clone(),
        size_bytes: orig_id.size_bytes,
        dev: orig_id.dev,
        ino: orig_id.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    };
    db.register_verified_media(&[item], vec![file.clone()])
        .await
        .unwrap();

    // Seed stale cached probe metadata and a previously synced subtitle track.
    let summary = MediaInfoSummary {
        video_codec: Some("h264".into()),
        probe_source: "ffprobe".into(),
        ..Default::default()
    };
    db.save_verified_mediainfo(&file.id, &summary, "old-fp-123")
        .await
        .unwrap();
    let sub_path = root.join("Standalone.en.srt");
    std::fs::write(&sub_path, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
    let sub_sha = "b".repeat(64);
    let now_s = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO subtitle_tracks (
                id, media_file_id, catalog_item_id, path, language, format,
                forced, hearing_impaired, synced, sync_engine, sync_offset_ms,
                size_bytes, sha256, created_at, updated_at
             ) VALUES ('sub-1', 'mf-sub-inval', 'mv-sub-inval', ?1, 'en', 'srt',
                0, 0, 1, 'rust_audio', 120, 42, ?2, ?3, ?3)",
            params![sub_path.to_string_lossy(), sub_sha, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let staged = StagedOutput::new(staging_temp_path(&source, &source)).unwrap();
    std::fs::write(&staged.path, TRANSCODED_BYTES).unwrap();
    let engine = test_engine(db.clone());
    engine
        .publish_transcode(
            staged,
            file.clone(),
            source.clone(),
            orig_id,
            TranscodeActionMode::SafeInPlace,
        )
        .await
        .unwrap();

    let _details = db
        .get_media_file_details(&file.id)
        .await
        .unwrap()
        .expect("details row preserved");
    let file_id_for_probe = file.id.clone();
    let (mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint): (
        Option<String>,
        Option<String>,
        Option<String>,
    ) = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint
                 FROM media_file_details WHERE media_file_id = ?1",
                params![file_id_for_probe],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert!(mediainfo_json.is_none());
    assert!(mediainfo_probed_at.is_none());
    assert!(mediainfo_fingerprint.is_none());

    let (synced, sync_engine, sync_offset_ms, sync_error, track_updated_at): (
        i64,
        String,
        Option<i64>,
        Option<String>,
        String,
    ) = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT synced, sync_engine, sync_offset_ms, sync_error, updated_at
                 FROM subtitle_tracks WHERE id='sub-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(synced, 0);
    assert_eq!(sync_engine, "none");
    assert_eq!(sync_offset_ms, None);
    assert_eq!(sync_error.as_deref(), Some("transcode_revision_changed"));

    let sync_jobs = db
        .list_postprocess_jobs_v2(Some("mv-sub-inval".into()))
        .await
        .unwrap();
    let recheck = sync_jobs
        .iter()
        .find(|j| j.job_kind == "subtitle_sync" && j.id.starts_with("sub-recheck:sub-1:"))
        .expect("expected enqueued subtitle_sync recheck job");
    assert_eq!(recheck.status, "queued");
    assert_eq!(
        recheck.detail_json["expected_track_updated_at"],
        track_updated_at
    );
    assert_eq!(recheck.detail_json["reason"], "transcode_revision_changed");

    // 2. CopyOnWrite publication preserves hardlinked seed & original subtitle_tracks,
    //    does not copy stale probe cache, and enqueues subtitle discovery for new CoW file.
    let cow_dir = tempdir().unwrap();
    let cow_root = cow_dir.path().canonicalize().unwrap();
    let cow_db = Database::open(&cow_root.join("cow_invalidate.db")).unwrap();
    let cow_source = cow_root.join("Linked.mkv");
    let cow_seed = cow_root.join("seed-Linked.mkv");
    std::fs::write(&cow_source, ORIGINAL_BYTES).unwrap();
    std::fs::hard_link(&cow_source, &cow_seed).unwrap();
    let cow_orig = StorageEngine::inspect_file(&cow_source).unwrap();
    let cow_item = sample_item("mv-cow-sub", "Linked", cow_root.clone());
    let cow_file = MediaFileEntry {
        id: "mf-cow-sub".into(),
        catalog_item_id: cow_item.id.clone(),
        path: cow_source.clone(),
        size_bytes: cow_orig.size_bytes,
        dev: cow_orig.dev,
        ino: cow_orig.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    };
    cow_db
        .register_verified_media(&[cow_item], vec![cow_file.clone()])
        .await
        .unwrap();
    let cow_sub = cow_root.join("Linked.en.srt");
    std::fs::write(&cow_sub, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
    let cow_now_s = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    cow_db
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO subtitle_tracks (
                    id, media_file_id, catalog_item_id, path, language, format,
                    forced, hearing_impaired, synced, sync_engine, size_bytes, created_at, updated_at
                 ) VALUES ('sub-cow', 'mf-cow-sub', 'mv-cow-sub', ?1, 'en', 'srt',
                    0, 0, 1, 'rust_audio', 42, ?2, ?2)",
                params![cow_sub.to_string_lossy(), cow_now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let cow_dest = cow_output_path(&cow_source);
    let cow_staged = StagedOutput::new(staging_temp_path(&cow_source, &cow_dest)).unwrap();
    std::fs::write(&cow_staged.path, TRANSCODED_BYTES).unwrap();
    test_engine(cow_db.clone())
        .publish_transcode(
            cow_staged,
            cow_file.clone(),
            cow_source.clone(),
            cow_orig.clone(),
            TranscodeActionMode::CopyOnWrite,
        )
        .await
        .unwrap();

    assert_eq!(std::fs::read(&cow_seed).unwrap(), ORIGINAL_BYTES);
    assert_eq!(
        StorageEngine::inspect_file(&cow_seed).unwrap().ino,
        cow_orig.ino
    );
    let cow_files = cow_db.list_media_files(None).await.unwrap();
    assert_eq!(cow_files.len(), 2);
    let published_cow = cow_files
        .iter()
        .find(|f| f.id != "mf-cow-sub")
        .expect("published cow file");
    assert!(cow_db
        .get_media_file_details(&published_cow.id)
        .await
        .unwrap()
        .is_none());
    let cow_jobs = cow_db
        .list_postprocess_jobs_v2(Some("mv-cow-sub".into()))
        .await
        .unwrap();
    assert!(cow_jobs
        .iter()
        .any(|j| j.id == format!("bazarr:fetch:{}", published_cow.id) && j.status == "queued"));
}

#[tokio::test]
async fn w09_plan_separates_preview_blocked_live_unknown_safety_emits_zero_completion_and_preserves_legacy_planned(
) {
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = Database::open(&root.join("w09_plan.db")).unwrap();
    let events = EventBus::default();

    let safe_path = root.join("Safe.mkv");
    std::fs::write(&safe_path, ORIGINAL_BYTES).unwrap();
    let safe_id = StorageEngine::inspect_file(&safe_path).unwrap();

    let linked_path = root.join("Linked.mkv");
    let seed_path = root.join("seed-Linked.mkv");
    std::fs::write(&linked_path, ORIGINAL_BYTES).unwrap();
    std::fs::hard_link(&linked_path, &seed_path).unwrap();
    let linked_id = StorageEngine::inspect_file(&linked_path).unwrap();

    // File missing on disk -> inspect_file fails -> Unknown safety MUST block!
    let missing_path = root.join("Missing.mkv");

    let item = sample_item("mv-w09-plan", "W09 Plan", root.clone());
    db.upsert_catalog_item(&item).await.unwrap();
    for (id, path, dev, ino, size) in [
        (
            "mf-safe",
            &safe_path,
            safe_id.dev,
            safe_id.ino,
            safe_id.size_bytes,
        ),
        (
            "mf-linked",
            &linked_path,
            linked_id.dev,
            linked_id.ino,
            linked_id.size_bytes,
        ),
        ("mf-missing", &missing_path, safe_id.dev, 999_999, 100),
    ] {
        db.insert_media_file(&MediaFileEntry {
            id: id.into(),
            catalog_item_id: item.id.clone(),
            path: path.clone(),
            size_bytes: size,
            dev,
            ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
    }

    // Seed legacy planned rows that must NEVER be mass-activated.
    let old_s = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    db.with_conn({
        let old_s = old_s.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO postprocess_jobs (
                    id, module_id, catalog_item_id, media_file_id, job_kind, status,
                    priority, attempts, max_attempts, next_run_at,
                    inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                 ) VALUES
                 ('legacy-planned-1', 'transcode', 'mv-w09-plan', 'mf-safe', 'transcode', 'planned', 50, 0, 5, ?1, 1, 1, '{}', '{}', ?1, ?1),
                 ('tdarr:mf-linked', 'transcode', 'mv-w09-plan', 'mf-linked', 'transcode', 'planned_copy_on_write', 50, 0, 5, ?1, 1, 1, '{}', '{}', ?1, ?1)",
                params![old_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();

    let engine = TranscodeEngine::new(
        monarr_core::config::TranscodeModuleConfig {
            dry_run: true,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        },
        db.clone(),
        events.clone(),
    );

    // 1. Preview / dry-run emits 0 PostProcessCompleted events and uses canonical `planned`/`blocked`.
    let preview = engine.plan_library_transcodes(Some(true)).await.unwrap();
    assert_eq!(preview.total_files, 3);
    assert!(
        events.recent(20).is_empty(),
        "plan must emit 0 completion events"
    );
    let prev_missing = preview
        .jobs
        .iter()
        .find(|j| j.media_file_id == "mf-missing")
        .unwrap();
    assert_eq!(prev_missing.status, "blocked");
    assert!(prev_missing.copy_on_write_required);
    let prev_linked = preview
        .jobs
        .iter()
        .find(|j| j.media_file_id == "mf-linked")
        .unwrap();
    assert_eq!(prev_linked.status, "planned");
    assert!(prev_linked.copy_on_write_required);

    // 2. Approved live plan queues live jobs cleanly without activating legacy rows or emitting completions.
    let live = engine.plan_library_transcodes(Some(false)).await.unwrap();
    assert_eq!(live.total_files, 3);
    assert!(
        events.recent(20).is_empty(),
        "live plan must emit 0 completion events"
    );

    // Dedup re-plan must not create duplicate queued rows.
    let live_dup = engine.plan_library_transcodes(Some(false)).await.unwrap();
    assert_eq!(live_dup.jobs[0].id, live.jobs[0].id);

    let all_jobs = db
        .list_postprocess_jobs_v2(Some("mv-w09-plan".into()))
        .await
        .unwrap();
    let queued_safe = all_jobs
        .iter()
        .find(|j| j.media_file_id.as_deref() == Some("mf-safe") && j.status == "queued")
        .unwrap();
    assert!(!queued_safe.dry_run);
    assert_eq!(queued_safe.detail_json["execution_mode"], "safe_in_place");
    assert_eq!(queued_safe.detail_json["safety_disposition"], "known_safe");

    let queued_linked = all_jobs
        .iter()
        .find(|j| j.media_file_id.as_deref() == Some("mf-linked") && j.status == "queued")
        .unwrap();
    assert_eq!(queued_linked.detail_json["execution_mode"], "copy_on_write");
    assert_eq!(queued_linked.detail_json["safety_disposition"], "protected");

    let blocked_missing = all_jobs
        .iter()
        .find(|j| j.media_file_id.as_deref() == Some("mf-missing") && !j.dry_run)
        .unwrap();
    assert_eq!(blocked_missing.status, "blocked");
    assert_eq!(blocked_missing.detail_json["safety_disposition"], "unknown");
    assert_eq!(blocked_missing.detail_json["execution_mode"], "block");

    // Legacy rows untouched!
    assert_eq!(
        all_jobs
            .iter()
            .find(|j| j.id == "legacy-planned-1")
            .unwrap()
            .status,
        "planned"
    );
    assert_eq!(
        all_jobs
            .iter()
            .find(|j| j.id == "tdarr:mf-linked")
            .unwrap()
            .status,
        "planned_copy_on_write"
    );

    // 3. Changing policy (`target_codec = av1`) produces a distinct dedup_key and new job.
    let av1_engine = TranscodeEngine::new(
        monarr_core::config::TranscodeModuleConfig {
            dry_run: false,
            target_codec: "av1".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        },
        db.clone(),
        events.clone(),
    );
    let av1_plan = av1_engine
        .plan_library_transcodes(Some(false))
        .await
        .unwrap();
    let av1_safe = av1_plan
        .jobs
        .iter()
        .find(|j| j.media_file_id == "mf-safe")
        .unwrap();
    assert_ne!(av1_safe.id, queued_safe.id);
    assert_eq!(seed_path.metadata().unwrap().ino(), linked_id.ino);
}

#[tokio::test]
async fn w09_claimed_exec_emits_zero_direct_completions_clears_checkpoint_and_enforces_expiry_and_bytes(
) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = Database::open(&root.join("w09_claimed.db")).unwrap();
    let events = EventBus::default();

    let source = root.join("Standalone.mkv");
    std::fs::write(&source, ORIGINAL_BYTES).unwrap();
    let orig_id = StorageEngine::inspect_file(&source).unwrap();
    let item = sample_item("mv-w09-exec", "W09 Exec", root.clone());
    let file = MediaFileEntry {
        id: "mf-w09-exec".into(),
        catalog_item_id: item.id.clone(),
        path: source.clone(),
        size_bytes: orig_id.size_bytes,
        dev: orig_id.dev,
        ino: orig_id.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    };
    db.register_verified_media(&[item], vec![file.clone()])
        .await
        .unwrap();

    let ffprobe_bin = root.join("ffprobe");
    std::fs::write(
        &ffprobe_bin,
        r#"#!/bin/sh
case "$*" in
  *.monarr-transcode-*)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080}],"format":{"format_name":"matroska,webm","duration":"20.0"}}'
    ;;
  *)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}],"format":{"format_name":"matroska,webm","duration":"20.0"}}'
    ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ffprobe_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let good_ffmpeg = root.join("good_ffmpeg");
    std::fs::write(
        &good_ffmpeg,
        "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=20000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'TRANSCODED-HEVC-PAYLOAD' > \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&good_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Expired lease MUST be rejected before execution starts.
    let past = Utc::now() - chrono::Duration::seconds(30);
    let mut job = PostprocessJobV2Row {
        id: "pp-w09-claimed".into(),
        module_id: "transcode".into(),
        catalog_item_id: Some("mv-w09-exec".into()),
        media_file_id: Some(file.id.clone()),
        job_kind: "transcode".into(),
        status: "running".into(),
        priority: 50,
        attempts: 1,
        max_attempts: 5,
        next_run_at: past,
        started_at: Some(past),
        finished_at: None,
        lease_owner: Some("boot-a#claim-1".into()),
        lease_expires_at: Some(past),
        last_error: None,
        inode_lock_checked: true,
        dry_run: false,
        detail_json: serde_json::json!({}),
        result_json: serde_json::json!({}),
        created_at: past,
        updated_at: past,
    };
    db.insert_postprocess_job_v2(&job).await.unwrap();

    let engine = TranscodeEngine::new(
        monarr_core::config::TranscodeModuleConfig {
            dry_run: false,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        },
        db.clone(),
        events.clone(),
    );
    let exp_err = engine
        .execute_claimed_postprocess_job_with_tools(
            &job,
            &good_ffmpeg,
            &ffprobe_bin,
            Some(std::slice::from_ref(&root)),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        exp_err.to_string().contains("expired"),
        "unexpected: {exp_err}"
    );
    assert!(events.recent(10).is_empty());

    // 2. Valid live lease executes, clears pre-exec checkpoint on commit, and emits 0 direct events
    //    (`PostProcessWorker` owns completion emission only after DB status commit).
    let future = Utc::now() + chrono::Duration::seconds(120);
    job.id = "pp-w09-claimed-live".into();
    job.lease_expires_at = Some(future);
    db.insert_postprocess_job_v2(&job).await.unwrap();
    let out = engine
        .execute_claimed_postprocess_job_with_tools(
            &job,
            &good_ffmpeg,
            &ffprobe_bin,
            Some(std::slice::from_ref(&root)),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out["status"], "succeeded");
    assert_eq!(out["execution_mode"], "safe_in_place");
    assert!(
        events.recent(10).is_empty(),
        "claimed tdarr execution must not publish premature PostProcessCompleted"
    );
    assert!(db
        .get_kv(&format!("publication.transcode.pending.v1.{}", file.id))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn w09_double_reopen_recovery_and_w02_w06_contract_reconciliation() {
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db_path = root.join("w09_double_reopen.db");

    let source = root.join("Seeded.mkv");
    let seed = root.join("seed-Seeded.mkv");
    std::fs::write(&source, ORIGINAL_BYTES).unwrap();
    std::fs::hard_link(&source, &seed).unwrap();
    let orig_id = StorageEngine::inspect_file(&source).unwrap();
    assert_eq!(orig_id.nlink, 2);

    let item = sample_item("mv-w09-reopen", "W09 Reopen", root.clone());
    let file = MediaFileEntry {
        id: "mf-w09-reopen".into(),
        catalog_item_id: item.id.clone(),
        path: source.clone(),
        size_bytes: orig_id.size_bytes,
        dev: orig_id.dev,
        ino: orig_id.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: Some("00112233445566778899aabbccddeeff00112233".into()),
        imported_at: Utc::now(),
    };

    let cow_dest = cow_output_path(&source);
    let stage_path = super::staging_temp_path(&source, &cow_dest);
    let intent_key;

    {
        let db1 = Database::open(&db_path).unwrap();
        db1.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();
        // Bind active W06 HnR-protected transfer.
        db1.upsert_transfer_binding(&monarr_core::TransferBinding {
            id: "bind-w06-hnr".into(),
            info_hash: "00112233445566778899aabbccddeeff00112233".into(),
            catalog_item_id: item.id.clone(),
            node_ids: Vec::new(),
            indexer_id: Some("btn".into()),
            release_title: "W09.Reopen.1080p".into(),
            grab_score: Some(1000),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Seeding,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

        // Simulate crash AFTER placement (destination exists on disk) and BEFORE commit!
        let mut staged = StagedOutput::new(stage_path.clone()).unwrap();
        std::fs::write(&staged.path, TRANSCODED_BYTES).unwrap();
        let prod_entry = MediaFileEntry {
            id: "mf-w09-cow".into(),
            path: cow_dest.clone(),
            size_bytes: TRANSCODED_BYTES.len() as u64,
            dev: orig_id.dev,
            ino: StorageEngine::inspect_file(&staged.path).unwrap().ino,
            source_info_hash: None,
            ..file.clone()
        };
        let orig_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();
        let prod_sha = Database::capture_media_revision(&MediaFileEntry {
            path: staged.path.clone(),
            ..prod_entry.clone()
        })
        .await
        .unwrap()
        .sha256();
        let intent = super::publication::TranscodePublicationIntent {
            publication_id: Uuid::new_v4().to_string(),
            mode: TranscodeActionMode::CopyOnWrite,
            original: file.clone(),
            produced: prod_entry,
            destination: cow_dest.clone(),
            stage_path: stage_path.clone(),
            backup_path: None,
            revert_backup_path: None,
            original_identity: Some(orig_id.clone()),
            produced_identity: Some(StorageEngine::inspect_file(&staged.path).unwrap()),
            job_id: None,
            lease_owner: None,
            policy_revision: None,
            original_sha256: orig_sha,
            produced_sha256: prod_sha,
        };
        intent_key = super::publication::intent_key_for(&file.id);
        db1.set_kv(&intent_key, &serde_json::to_value(&intent).unwrap())
            .await
            .unwrap();
        staged.disarm();
        std::fs::hard_link(&stage_path, &cow_dest).unwrap();
    }

    // Reopen #1: recovers placed CoW file without re-encoding and commits DB row.
    {
        let db2 = Database::open(&db_path).unwrap();
        let eng2 = test_engine(db2.clone());
        let recovered = eng2
            .recover_publication(&file, &source)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.id, "mf-w09-cow");
        assert!(db2.get_kv(&intent_key).await.unwrap().is_none());
        assert!(!stage_path.exists());
        assert_eq!(std::fs::read(&seed).unwrap(), ORIGINAL_BYTES);
        assert_eq!(seed.metadata().unwrap().ino(), orig_id.ino);
    }

    // Reopen #2: idempotent no-op, W02 seed untouched, W06 HnR binding preserved.
    {
        let db3 = Database::open(&db_path).unwrap();
        let eng3 = test_engine(db3.clone());
        assert!(eng3
            .recover_publication(&file, &source)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            db3.list_media_files(Some(item.id.clone()))
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(
            db3.find_transfer_bindings_by_hash("00112233445566778899aabbccddeeff00112233")
                .await
                .unwrap()[0]
                .hnr_protected
        );
        assert_eq!(std::fs::read(&cow_dest).unwrap(), TRANSCODED_BYTES);
    }
}

fn write_p09d_stub_tools(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let ffprobe_bin = root.join("w14_ffprobe");
    std::fs::write(
        &ffprobe_bin,
        r#"#!/bin/sh
case "$*" in
  *.monarr-transcode-*)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080}],"format":{"format_name":"matroska,webm","duration":"20.0"}}'
    ;;
  *)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}],"format":{"format_name":"matroska,webm","duration":"20.0"}}'
    ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ffprobe_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let good_ffmpeg = root.join("w14_good_ffmpeg");
    std::fs::write(
        &good_ffmpeg,
        "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=20000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'TRANSCODED-HEVC-PAYLOAD' > \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&good_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let canary_marker = root.join("replay_ffmpeg_invoked.canary");
    let canary_ffmpeg = root.join("w14_canary_ffmpeg");
    std::fs::write(
        &canary_ffmpeg,
        format!(
            "#!/bin/sh\nprintf 'invoked' > \"{}\"\nexit 99\n",
            canary_marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&canary_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    (ffprobe_bin, good_ffmpeg, canary_ffmpeg, canary_marker)
}

fn make_p09d_entry(id: &str, catalog_item_id: &str, path: &Path) -> MediaFileEntry {
    let ident = StorageEngine::inspect_file(path).unwrap();
    MediaFileEntry {
        id: id.into(),
        catalog_item_id: catalog_item_id.into(),
        path: path.to_path_buf(),
        size_bytes: ident.size_bytes,
        dev: ident.dev,
        ino: ident.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn p09d_safe_in_place_success_reopen_replay_reverse_and_reader_reopen_verification() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db_path = root.join("p09d_reversible_inplace.db");

    let source = root.join("W14.Reversible.Cut.S02E04.mkv");
    std::fs::write(&source, ORIGINAL_BYTES).unwrap();
    let orig_id = StorageEngine::inspect_file(&source).unwrap();

    let neighbor = root.join("W14.Unrelated.Neighbor.S02E05.mkv");
    std::fs::write(&neighbor, b"W14-UNRELATED-NEIGHBOR-KEEP").unwrap();
    let neighbor_id = StorageEngine::inspect_file(&neighbor).unwrap();

    let linked = root.join("W14.Seeded.Linked.S02E06.mkv");
    let seed = root.join("seed-W14.Seeded.Linked.S02E06.mkv");
    std::fs::write(&linked, b"W14-SEEDED-LINKED-ORIGINAL").unwrap();
    std::fs::hard_link(&linked, &seed).unwrap();
    let seed_id = StorageEngine::inspect_file(&seed).unwrap();

    let (ffprobe_bin, good_ffmpeg, canary_ffmpeg, canary_marker) = write_p09d_stub_tools(&root);

    let item_target = sample_item("mv-w14-rev", "W14 Reversible Cut", root.clone());
    let item_neighbor = sample_item("mv-w14-neighbor", "W14 Unrelated Neighbor", root.clone());
    let file_target = make_p09d_entry("mf-w14-rev", &item_target.id, &source);
    let file_neighbor = make_p09d_entry("mf-w14-neighbor", &item_neighbor.id, &neighbor);
    let orig_sha = Database::capture_media_revision(&file_target)
        .await
        .unwrap()
        .sha256();

    let future = Utc::now() + chrono::Duration::seconds(300);
    let now = Utc::now();
    let job = PostprocessJobV2Row {
        id: "pp-w14-rev-1".into(),
        module_id: "transcode".into(),
        catalog_item_id: Some(item_target.id.clone()),
        media_file_id: Some(file_target.id.clone()),
        job_kind: "transcode".into(),
        status: "running".into(),
        priority: 50,
        attempts: 1,
        max_attempts: 5,
        next_run_at: now,
        started_at: Some(now),
        finished_at: None,
        lease_owner: Some("w14-worker#claim-1".into()),
        lease_expires_at: Some(future),
        last_error: None,
        inode_lock_checked: true,
        dry_run: false,
        detail_json: serde_json::json!({}),
        result_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };

    let pub_id: String;
    {
        let db = Database::open(&db_path).unwrap();
        db.register_verified_media(
            &[item_target.clone(), item_neighbor.clone()],
            vec![file_target.clone(), file_neighbor.clone()],
        )
        .await
        .unwrap();
        db.save_verified_mediainfo(
            &file_target.id,
            &monarr_core::MediaInfoSummary {
                video_codec: Some("h264".into()),
                probe_source: "ffprobe".into(),
                ..Default::default()
            },
            "w14-orig-fp",
        )
        .await
        .unwrap();
        let sub_path = root.join("W14.Reversible.Cut.S02E04.en.srt");
        std::fs::write(&sub_path, b"1\n00:00:01,000 --> 00:00:02,000\nW14\n").unwrap();
        let sub_s = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        db.with_conn({
            let sub_path_s = sub_path.to_string_lossy().into_owned();
            move |conn| {
                conn.execute(
                    "INSERT INTO subtitle_tracks (
                        id, media_file_id, catalog_item_id, path, language, format,
                        forced, hearing_impaired, synced, sync_engine, size_bytes, created_at, updated_at
                     ) VALUES ('sub-w14', 'mf-w14-rev', 'mv-w14-rev', ?1, 'en', 'srt',
                        0, 0, 1, 'rust_audio', 41, ?2, ?2)",
                    params![sub_path_s, sub_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        db.insert_postprocess_job_v2(&job).await.unwrap();

        let engine = test_engine(db.clone());
        let out = engine
            .execute_claimed_postprocess_job_with_tools(
                &job,
                &good_ffmpeg,
                &ffprobe_bin,
                Some(std::slice::from_ref(&root)),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out["status"], "succeeded");
        assert_eq!(out["execution_mode"], "safe_in_place");
        assert_eq!(out["reversible"], true);
        assert_eq!(out["replayed"], false);
        pub_id = out["publication_id"].as_str().unwrap().to_string();

        assert_eq!(std::fs::read(&source).unwrap(), TRANSCODED_BYTES);
        assert!(!has_scratch_dir(&root));
        let backup = root.join(".monarr-revert").join(&pub_id).join("original");
        assert_eq!(std::fs::read(&backup).unwrap(), ORIGINAL_BYTES);
        assert_eq!(
            StorageEngine::inspect_file(&backup).unwrap().ino,
            orig_id.ino
        );

        let (reader_entry, _reader_file) = db
            .open_verified_media_file(&file_target.id)
            .await
            .unwrap()
            .expect("published reader mapping must succeed");
        assert_ne!(reader_entry.ino, orig_id.ino);
    }

    // Reopen DB and replay: zero duplicate publication, zero ffmpeg spawn, zero duplicate plan.
    {
        let db2 = Database::open(&db_path).unwrap();
        let eng2 = test_engine(db2.clone());
        assert!(eng2
            .recover_publication(&file_target, &source)
            .await
            .unwrap()
            .is_none());

        let replay = eng2
            .execute_claimed_postprocess_job_with_tools(
                &job,
                &canary_ffmpeg,
                &ffprobe_bin,
                Some(std::slice::from_ref(&root)),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(replay["status"], "succeeded");
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["executed"], false);
        assert_eq!(replay["publication_id"], pub_id);
        assert!(
            !canary_marker.exists(),
            "replay must never invoke ffmpeg again"
        );

        let plan_after = eng2.plan_library_transcodes(Some(false)).await.unwrap();
        assert!(
            !plan_after
                .jobs
                .iter()
                .any(|j| j.media_file_id == file_target.id),
            "replay plan must not duplicate already-published file"
        );
        assert_eq!(
            db2.list_media_files(Some(item_target.id.clone()))
                .await
                .unwrap()
                .len(),
            1
        );

        // Dry-run reversal validates without modifying disk or DB.
        let preview = eng2
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item_target.id,
                expected_media_file_id: &file_target.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: Some("w14-worker#claim-1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&root)),
                dry_run: true,
            })
            .await
            .unwrap();
        assert!(preview.dry_run && !preview.reversed && preview.reversible);
        assert_eq!(std::fs::read(&source).unwrap(), TRANSCODED_BYTES);

        // Execute live reversal.
        let reversed = eng2
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item_target.id,
                expected_media_file_id: &file_target.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: Some("w14-worker#claim-1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&root)),
                dry_run: false,
            })
            .await
            .unwrap();
        assert!(!reversed.dry_run && reversed.reversed && !reversed.reversible);
        assert_eq!(reversed.restored_sha256, orig_sha);
        assert_eq!(reversed.restored_media_file_id, file_target.id);
    }

    // Reopen DB after reversal and verify previous digest, reader mapping, cleanup,
    // replay refusal, and preservation of unrelated/shared files.
    {
        let db3 = Database::open(&db_path).unwrap();
        let eng3 = test_engine(db3.clone());

        assert_eq!(std::fs::read(&source).unwrap(), ORIGINAL_BYTES);
        let restored_stat = StorageEngine::inspect_file(&source).unwrap();
        assert_eq!(
            (
                restored_stat.dev,
                restored_stat.ino,
                restored_stat.size_bytes
            ),
            (orig_id.dev, orig_id.ino, orig_id.size_bytes)
        );
        assert!(!root.join(".monarr-revert").exists());

        let (verified, _handle) = db3
            .open_verified_media_file(&file_target.id)
            .await
            .unwrap()
            .expect("restored reader mapping must verify after reopen");
        assert_eq!(verified.id, file_target.id);
        assert_eq!(verified.path, source);
        assert_eq!(
            (verified.dev, verified.ino, verified.size_bytes),
            (orig_id.dev, orig_id.ino, orig_id.size_bytes)
        );

        let stored_sha: String = db3
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT lower(hex(sha256)) FROM media_file_revisions WHERE media_file_id='mf-w14-rev'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(stored_sha, orig_sha);
        assert!(eng3
            .get_publication_receipt(&pub_id)
            .await
            .unwrap()
            .is_none());

        // Second reverse attempt and post-reverse replay of the same job must both refuse cleanly.
        let rev_again = eng3
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item_target.id,
                expected_media_file_id: &file_target.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: Some("w14-worker#claim-1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&root)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(rev_again.to_string().contains("already reversed"));

        let replay_after_rev = eng3
            .execute_claimed_postprocess_job_with_tools(
                &job,
                &canary_ffmpeg,
                &ffprobe_bin,
                Some(std::slice::from_ref(&root)),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(replay_after_rev.to_string().contains("already reversed"));
        assert!(!canary_marker.exists());

        // Pending subtitle_sync recheck targeted at transcoded bytes is blocked on reverse.
        let jobs = db3
            .list_postprocess_jobs_v2(Some(item_target.id.clone()))
            .await
            .unwrap();
        assert!(jobs
            .iter()
            .find(|j| j.job_kind == "subtitle_sync")
            .is_some_and(|j| j.status == "blocked"));

        // Unrelated neighbor and hardlinked seed remain untouched.
        assert_eq!(
            std::fs::read(&neighbor).unwrap(),
            b"W14-UNRELATED-NEIGHBOR-KEEP"
        );
        let cur_neighbor = db3
            .verified_media_file(&file_neighbor.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cur_neighbor.ino, neighbor_id.ino);
        assert_eq!(std::fs::read(&seed).unwrap(), b"W14-SEEDED-LINKED-ORIGINAL");
        assert_eq!(StorageEngine::inspect_file(&seed).unwrap().ino, seed_id.ino);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn p09d_reverse_refuses_changed_destination_stale_owner_and_unsafe_revert_dir() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (ffprobe_bin, good_ffmpeg, canary_ffmpeg, canary_marker) = write_p09d_stub_tools(&root);

    // 1. CopyOnWrite clean success -> reopen -> replay -> reverse -> reopen; plus changed CoW dest refusal.
    {
        let cow_dir = root.join("cow");
        std::fs::create_dir_all(&cow_dir).unwrap();
        let db_path = cow_dir.join("cow.db");
        let source = cow_dir.join("W14.Linked.Show.S01E01.mkv");
        let seed = cow_dir.join("seed-W14.Linked.Show.S01E01.mkv");
        std::fs::write(&source, ORIGINAL_BYTES).unwrap();
        std::fs::hard_link(&source, &seed).unwrap();
        let orig_id = StorageEngine::inspect_file(&source).unwrap();

        let item = sample_item("mv-w14-cow", "W14 CoW", cow_dir.clone());
        let file = make_p09d_entry("mf-w14-cow", &item.id, &source);
        let db = Database::open(&db_path).unwrap();
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();
        let orig_sha = Database::capture_media_revision(&file)
            .await
            .unwrap()
            .sha256();
        let now = Utc::now();
        let cow_job = PostprocessJobV2Row {
            id: "pp-w14-cow-1".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some(item.id.clone()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 5,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("w14-cow-worker#1".into()),
            lease_expires_at: Some(now + chrono::Duration::seconds(300)),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: serde_json::json!({}),
            result_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&cow_job).await.unwrap();

        let eng = test_engine(db.clone());
        let out = eng
            .execute_claimed_postprocess_job_with_tools(
                &cow_job,
                &good_ffmpeg,
                &ffprobe_bin,
                Some(std::slice::from_ref(&cow_dir)),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let pub_id = out["publication_id"].as_str().unwrap().to_string();
        let cow_dest = cow_output_path(&source);
        assert_eq!(std::fs::read(&cow_dest).unwrap(), TRANSCODED_BYTES);
        assert_eq!(
            db.list_media_files(Some(item.id.clone()))
                .await
                .unwrap()
                .len(),
            2
        );

        // Changed CoW destination must be refused without deleting user edit or touching seed.
        std::fs::write(&cow_dest, b"EDITED-COW-BY-USER").unwrap();
        let err = eng
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item.id,
                expected_media_file_id: &file.id,
                expected_job_id: Some(&cow_job.id),
                expected_lease_owner: Some("w14-cow-worker#1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&cow_dir)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("changed") || err.to_string().contains("mismatch"));
        assert_eq!(std::fs::read(&cow_dest).unwrap(), b"EDITED-COW-BY-USER");
        assert_eq!(std::fs::read(&seed).unwrap(), ORIGINAL_BYTES);
        assert_eq!(StorageEngine::inspect_file(&seed).unwrap().ino, orig_id.ino);

        // Clean CoW cycle: reopen -> replay -> reverse -> original + seed intact after reopen.
        let cow_clean_dir = root.join("cow-clean");
        std::fs::create_dir_all(&cow_clean_dir).unwrap();
        let clean_db_path = cow_clean_dir.join("cow_clean.db");
        let c_src = cow_clean_dir.join("W14.Linked.Clean.mkv");
        let c_seed = cow_clean_dir.join("seed-W14.Linked.Clean.mkv");
        std::fs::write(&c_src, ORIGINAL_BYTES).unwrap();
        std::fs::hard_link(&c_src, &c_seed).unwrap();
        let c_orig_id = StorageEngine::inspect_file(&c_src).unwrap();
        let c_item = sample_item("mv-w14-cow-clean", "W14 CoW Clean", cow_clean_dir.clone());
        let c_file = make_p09d_entry("mf-w14-cow-clean", &c_item.id, &c_src);
        let c_orig_sha = Database::capture_media_revision(&c_file)
            .await
            .unwrap()
            .sha256();
        let c_pub_id: String;
        {
            let c_db = Database::open(&clean_db_path).unwrap();
            c_db.register_verified_media(std::slice::from_ref(&c_item), vec![c_file.clone()])
                .await
                .unwrap();
            let mut c_job = cow_job.clone();
            c_job.id = "pp-w14-cow-clean".into();
            c_job.catalog_item_id = Some(c_item.id.clone());
            c_job.media_file_id = Some(c_file.id.clone());
            c_db.insert_postprocess_job_v2(&c_job).await.unwrap();
            let c_out = test_engine(c_db.clone())
                .execute_claimed_postprocess_job_with_tools(
                    &c_job,
                    &good_ffmpeg,
                    &ffprobe_bin,
                    Some(std::slice::from_ref(&cow_clean_dir)),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            c_pub_id = c_out["publication_id"].as_str().unwrap().to_string();
        }

        {
            let mut c_job = cow_job.clone();
            c_job.id = "pp-w14-cow-clean".into();
            c_job.catalog_item_id = Some(c_item.id.clone());
            c_job.media_file_id = Some(c_file.id.clone());
            let c_db2 = Database::open(&clean_db_path).unwrap();
            let c_eng2 = test_engine(c_db2.clone());
            let c_rep = c_eng2
                .execute_claimed_postprocess_job_with_tools(
                    &c_job,
                    &canary_ffmpeg,
                    &ffprobe_bin,
                    Some(std::slice::from_ref(&cow_clean_dir)),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(c_rep["replayed"], true);
            assert!(!canary_marker.exists());

            let c_rev = c_eng2
                .reverse_publication(super::ReverseTranscodePublicationRequest {
                    publication_id: &c_pub_id,
                    expected_catalog_item_id: &c_item.id,
                    expected_media_file_id: &c_file.id,
                    expected_job_id: Some(&c_job.id),
                    expected_lease_owner: Some("w14-cow-worker#1"),
                    active_reverse_lease: None,
                    allowed_media_roots: Some(std::slice::from_ref(&cow_clean_dir)),
                    dry_run: false,
                })
                .await
                .unwrap();
            assert!(c_rev.reversed);
            assert_eq!(c_rev.restored_sha256, c_orig_sha);
        }

        let c_db3 = Database::open(&clean_db_path).unwrap();
        assert!(!cow_output_path(&c_src).exists());
        assert_eq!(
            c_db3.list_media_files(Some(c_item.id)).await.unwrap().len(),
            1
        );
        let (c_reader, _) = c_db3
            .open_verified_media_file(&c_file.id)
            .await
            .unwrap()
            .expect("CoW original reader mapping remains verified");
        assert_eq!(c_reader.ino, c_orig_id.ino);
        assert_eq!(std::fs::read(&c_seed).unwrap(), ORIGINAL_BYTES);
        assert_eq!(orig_sha.len(), 64);
    }

    // 2. Hostile symlinked `.monarr-revert` MUST hold destructive SafeInPlace replacement cleanly.
    {
        let hostile_dir = root.join("hostile-revert");
        let outside_dir = root.join("outside-revert-target");
        std::fs::create_dir_all(&hostile_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::os::unix::fs::symlink(&outside_dir, hostile_dir.join(".monarr-revert")).unwrap();

        let source = hostile_dir.join("W14.Hostile.Revert.mkv");
        std::fs::write(&source, ORIGINAL_BYTES).unwrap();
        let item = sample_item("mv-w14-hostile", "W14 Hostile", hostile_dir.clone());
        let file = make_p09d_entry("mf-w14-hostile", &item.id, &source);
        let db = Database::open(&hostile_dir.join("hostile.db")).unwrap();
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();
        let now = Utc::now();
        let job = PostprocessJobV2Row {
            id: "pp-w14-hostile".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some(item.id.clone()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 5,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("w14-hostile#1".into()),
            lease_expires_at: Some(now + chrono::Duration::seconds(300)),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: serde_json::json!({}),
            result_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&job).await.unwrap();
        let err = test_engine(db.clone())
            .execute_claimed_postprocess_job_with_tools(
                &job,
                &good_ffmpeg,
                &ffprobe_bin,
                Some(std::slice::from_ref(&hostile_dir)),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(std::fs::read(&source).unwrap(), ORIGINAL_BYTES);
        assert!(db.verified_media_file(&file.id).await.unwrap().is_some());
    }

    // 3. Stale owner & changed destination refusals on SafeInPlace publication.
    {
        let own_dir = root.join("ownership-check");
        std::fs::create_dir_all(&own_dir).unwrap();
        let source = own_dir.join("W14.Ownership.Test.mkv");
        std::fs::write(&source, ORIGINAL_BYTES).unwrap();
        let item = sample_item("mv-w14-own", "W14 Ownership", own_dir.clone());
        let file = make_p09d_entry("mf-w14-own", &item.id, &source);
        let db = Database::open(&own_dir.join("ownership.db")).unwrap();
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();
        let now = Utc::now();
        let future = now + chrono::Duration::seconds(300);
        let past = now - chrono::Duration::seconds(30);
        let job = PostprocessJobV2Row {
            id: "pp-w14-own-1".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some(item.id.clone()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 5,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("worker-a#1".into()),
            lease_expires_at: Some(future),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: serde_json::json!({}),
            result_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&job).await.unwrap();

        let eng = test_engine(db.clone());
        let out = eng
            .execute_claimed_postprocess_job_with_tools(
                &job,
                &good_ffmpeg,
                &ffprobe_bin,
                Some(std::slice::from_ref(&own_dir)),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let pub_id = out["publication_id"].as_str().unwrap().to_string();

        // Wrong catalog item / media file / job / lease owner must refuse.
        for (cat, mf, jid, lowner) in [
            (
                "mv-wrong",
                file.id.as_str(),
                Some(job.id.as_str()),
                Some("worker-a#1"),
            ),
            (
                item.id.as_str(),
                "mf-wrong",
                Some(job.id.as_str()),
                Some("worker-a#1"),
            ),
            (
                item.id.as_str(),
                file.id.as_str(),
                Some("pp-wrong"),
                Some("worker-a#1"),
            ),
            (
                item.id.as_str(),
                file.id.as_str(),
                Some(job.id.as_str()),
                Some("worker-stale#0"),
            ),
        ] {
            let err = eng
                .reverse_publication(super::ReverseTranscodePublicationRequest {
                    publication_id: &pub_id,
                    expected_catalog_item_id: cat,
                    expected_media_file_id: mf,
                    expected_job_id: jid,
                    expected_lease_owner: lowner,
                    active_reverse_lease: None,
                    allowed_media_roots: Some(std::slice::from_ref(&own_dir)),
                    dry_run: false,
                })
                .await
                .unwrap_err();
            assert!(err.to_string().contains("mismatch") || err.to_string().contains("stale"));
        }

        // Foreign active lease blocks manual/unclaimed reverse, and stolen/expired owner lease refuses.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET lease_owner='worker-b#2' WHERE id='pp-w14-own-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let stolen_err = eng
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item.id,
                expected_media_file_id: &file.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: Some("worker-a#1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&own_dir)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(stolen_err.to_string().contains("stale owner"));

        // Foreign running lease without expected owner refuses.
        let foreign_err = eng
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item.id,
                expected_media_file_id: &file.id,
                expected_job_id: None,
                expected_lease_owner: None,
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&own_dir)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(foreign_err.to_string().contains("active lease"));

        // Expired lease on job refuses.
        let past_s = past.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET lease_owner='worker-a#1', lease_expires_at=?1 WHERE id='pp-w14-own-1'",
                params![past_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let exp_err = eng
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item.id,
                expected_media_file_id: &file.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: Some("worker-a#1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&own_dir)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(exp_err.to_string().contains("stale owner"));

        // Clear running lease -> same-length destination overwrite must STILL refuse!
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET status='succeeded', lease_owner=NULL, lease_expires_at=NULL WHERE id='pp-w14-own-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(TRANSCODED_BYTES.len(), b"USER-TAMPERED-SAME-LEN!".len());
        std::fs::write(&source, b"USER-TAMPERED-SAME-LEN!").unwrap();
        let changed_err = eng
            .reverse_publication(super::ReverseTranscodePublicationRequest {
                publication_id: &pub_id,
                expected_catalog_item_id: &item.id,
                expected_media_file_id: &file.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: Some("worker-a#1"),
                active_reverse_lease: None,
                allowed_media_roots: Some(std::slice::from_ref(&own_dir)),
                dry_run: false,
            })
            .await
            .unwrap_err();
        assert!(
            changed_err.to_string().contains("changed")
                || changed_err.to_string().contains("mismatch")
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"USER-TAMPERED-SAME-LEN!");
        assert_eq!(
            std::fs::read(
                own_dir
                    .join(".monarr-revert")
                    .join(&pub_id)
                    .join("original")
            )
            .unwrap(),
            ORIGINAL_BYTES
        );
    }
}
