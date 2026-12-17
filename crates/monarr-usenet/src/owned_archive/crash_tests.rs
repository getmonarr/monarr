#[cfg(unix)]
mod unix_crash_tests {
    use super::super::tests::{build_stored_zip, enabled_cfg, make_entry, private_dir, sha256_hex};
    use super::super::{
        open_or_extract_owned_archive, open_or_extract_owned_archive_with_passwords,
        ArchivePasswords, OwnedArchiveOrigin, OwnedArchiveRequest,
    };
    use std::collections::BTreeSet;
    use std::fs as stdfs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use tokio_util::sync::CancellationToken;

    const ENV_ROOT: &str = "MONARR_TEST_OWNED_ARCHIVE_CRASH_ROOT";
    const ENV_WORKER_DIR: &str = "MONARR_TEST_OWNED_ARCHIVE_WORKER_DIR";
    const ENV_STAGE: &str = "MONARR_TEST_OWNED_ARCHIVE_CRASH_STAGE";
    const ENV_BINDING: &str = "MONARR_TEST_OWNED_ARCHIVE_BINDING_ID";

    const PAYLOAD: &[u8] = b"crash-test-zip-media-payload-0123456789";
    const MEMBER_PATH: &str = "Season 1/episode.mkv";
    const ZIP_NAME: &str = "release.zip";

    fn child_test_path() -> String {
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        format!("{module}::owned_archive_crash_child_runner")
    }

    fn verify_single_output_tree(verified_dir: &Path) {
        let top_entries: BTreeSet<String> = stdfs::read_dir(verified_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            top_entries,
            BTreeSet::from([
                ".monarr-owned-archive-receipt.json".to_owned(),
                "Season 1".to_owned(),
            ])
        );
        let season_entries: BTreeSet<String> = stdfs::read_dir(verified_dir.join("Season 1"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(season_entries, BTreeSet::from(["episode.mkv".to_owned()]));
    }

    async fn run_crash_case(stage: &str, binding_id: &str) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let zip_bytes = build_stored_zip(MEMBER_PATH, PAYLOAD);
        let zip_path = src_root.join(ZIP_NAME);
        stdfs::write(&zip_path, &zip_bytes).unwrap();

        let worker_dir = tempfile::tempdir_in("/tmp").unwrap();
        stdfs::set_permissions(worker_dir.path(), stdfs::Permissions::from_mode(0o700)).unwrap();
        let worker_root = worker_dir.path().canonicalize().unwrap();
        let sock_path = worker_root.join("worker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        stdfs::set_permissions(&sock_path, stdfs::Permissions::from_mode(0o600)).unwrap();

        let req = OwnedArchiveRequest {
            binding_id: binding_id.to_owned(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root,
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&zip_path, ZIP_NAME, &zip_bytes)],
        };
        let mut cfg = enabled_cfg(&dl_root);
        cfg.processing.worker_dir = Some(worker_root.clone());
        let cancel = CancellationToken::new();

        let member = MEMBER_PATH.as_bytes();
        let mut body = monarr_archive::stream::MAGIC.to_vec();
        body.push(monarr_archive::stream::FILE);
        body.extend((member.len() as u16).to_be_bytes());
        body.extend((PAYLOAD.len() as u64).to_be_bytes());
        body.extend(member);
        body.extend(PAYLOAD);
        body.push(monarr_archive::stream::END);

        let extractions = Arc::new(AtomicUsize::new(0));
        let extractions_worker = Arc::clone(&extractions);
        let worker_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                extractions_worker.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = vec![0u8; 4096];
                let mut used = 0usize;
                let line_end = loop {
                    let n = socket.read(&mut req_buf[used..]).await.unwrap();
                    assert!(n > 0, "unexpected EOF reading worker request");
                    used += n;
                    if let Some(pos) = req_buf[..used].iter().position(|&b| b == b'\n') {
                        break pos;
                    }
                };
                let header: serde_json::Value =
                    serde_json::from_slice(&req_buf[..line_end]).unwrap();
                assert_eq!(header["tool"], "monarr-archive");
                assert_eq!(header["write"], false);
                assert_eq!(
                    header["args"],
                    serde_json::json!([monarr_archive::stream::OP, ZIP_NAME])
                );
                for chunk in body.chunks(7) {
                    socket.write_u32(chunk.len() as u32).await.unwrap();
                    socket.write_all(chunk).await.unwrap();
                }
                socket.write_u32(0).await.unwrap();
                socket.write_u8(0).await.unwrap();
            }
        });

        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", &child_test_path(), "--nocapture"])
                .env_clear()
                .env("TMPDIR", &root)
                .env(ENV_ROOT, &root)
                .env(ENV_WORKER_DIR, &worker_root)
                .env(ENV_STAGE, stage)
                .env(ENV_BINDING, binding_id);
            for var in [
                "LD_LIBRARY_PATH",
                "DYLD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ] {
                if let Some(val) = std::env::var_os(var) {
                    cmd.env(var, val);
                }
            }
            let child_out = cmd.output().await.unwrap();
            assert_eq!(
                child_out.status.code(),
                Some(86),
                "expected child exit(86), got {:?}, stderr: {}",
                child_out.status,
                String::from_utf8_lossy(&child_out.stderr)
            );

            let binding_hash = sha256_hex(binding_id.as_bytes());
            let verified_dir = scratch_root.join(&binding_hash);
            let receipt_path = verified_dir.join(".monarr-owned-archive-receipt.json");
            let stage_prefix = format!(".stage-{binding_hash}-");

            if stage == "before_rename" {
                assert!(!verified_dir.exists());
                assert!(!receipt_path.exists());
                let has_stage = stdfs::read_dir(&scratch_root).unwrap().any(|e| {
                    e.unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(&stage_prefix)
                });
                assert!(has_stage, "expected uncommitted stage dir before rename");
                assert_eq!(extractions.load(Ordering::SeqCst), 1);

                let files = open_or_extract_owned_archive(&cfg, &req, &cancel)
                    .await
                    .unwrap();
                assert_eq!(extractions.load(Ordering::SeqCst), 2);
                files
            } else {
                assert!(verified_dir.is_dir());
                assert!(receipt_path.is_file());
                assert_eq!(extractions.load(Ordering::SeqCst), 1);

                let files = open_or_extract_owned_archive(&cfg, &req, &cancel)
                    .await
                    .unwrap();
                assert_eq!(extractions.load(Ordering::SeqCst), 1);
                files
            }
        })
        .await;

        worker_task.abort();
        let files = result.unwrap();

        let binding_hash = sha256_hex(binding_id.as_bytes());
        let verified_dir = scratch_root.join(&binding_hash);
        let receipt_path = verified_dir.join(".monarr-owned-archive-receipt.json");

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, MEMBER_PATH);
        assert_eq!(files[0].size_bytes, PAYLOAD.len() as u64);
        assert_eq!(files[0].sha256, sha256_hex(PAYLOAD));
        assert!(files[0].path.starts_with(&verified_dir));
        assert_eq!(stdfs::read(&files[0].path).unwrap(), PAYLOAD);
        assert!(receipt_path.is_file());

        let replay = open_or_extract_owned_archive(&cfg, &req, &cancel)
            .await
            .unwrap();
        assert_eq!(replay, files);
        verify_single_output_tree(&verified_dir);
        assert_eq!(stdfs::read(&zip_path).unwrap(), zip_bytes);
    }

    #[tokio::test]
    async fn owned_archive_crash_child_runner() {
        let Some(root_os) = std::env::var_os(ENV_ROOT) else {
            return;
        };
        let root = PathBuf::from(root_os);
        let worker_root = PathBuf::from(std::env::var_os(ENV_WORKER_DIR).expect("worker dir env"));
        let binding_id = std::env::var(ENV_BINDING).expect("binding id env");

        let dl_root = root.join("downloads");
        let src_root = root.join("seeds");
        let scratch_root = root.join("scratch");
        let zip_path = src_root.join(ZIP_NAME);
        let zip_bytes = stdfs::read(&zip_path).expect("read seed zip");

        let req = OwnedArchiveRequest {
            binding_id,
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root,
            scratch_root,
            entries: vec![make_entry(&zip_path, ZIP_NAME, &zip_bytes)],
        };
        let mut cfg = enabled_cfg(&dl_root);
        cfg.processing.worker_dir = Some(worker_root);
        let cancel = CancellationToken::new();

        let _ = open_or_extract_owned_archive(&cfg, &req, &cancel).await;
        panic!("child process should have exited with status 86");
    }

    #[tokio::test]
    async fn owned_archive_crash_before_rename_recovers_on_replay() {
        run_crash_case("before_rename", "torrent-crash-before-rename").await;
    }

    #[tokio::test]
    async fn owned_archive_crash_after_rename_replays_verified_output() {
        run_crash_case("after_rename", "torrent-crash-after-rename").await;
    }

    fn framed_episode_payload(member_path: &str, payload: &[u8]) -> Vec<u8> {
        let member = member_path.as_bytes();
        let mut body = monarr_archive::stream::MAGIC.to_vec();
        body.push(monarr_archive::stream::FILE);
        body.extend((member.len() as u16).to_be_bytes());
        body.extend((payload.len() as u64).to_be_bytes());
        body.extend(member);
        body.extend(payload);
        body.push(monarr_archive::stream::END);
        body
    }

    fn bind_mock_worker() -> (tempfile::TempDir, PathBuf, UnixListener) {
        let worker_dir = tempfile::tempdir_in("/tmp").unwrap();
        stdfs::set_permissions(worker_dir.path(), stdfs::Permissions::from_mode(0o700)).unwrap();
        let worker_root = worker_dir.path().canonicalize().unwrap();
        let sock_path = worker_root.join("worker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        stdfs::set_permissions(&sock_path, stdfs::Permissions::from_mode(0o600)).unwrap();
        (worker_dir, worker_root, listener)
    }

    async fn read_worker_header(
        socket: &mut tokio::net::UnixStream,
    ) -> (serde_json::Value, Vec<u8>) {
        let mut req_buf = vec![0u8; 4096];
        let mut used = 0usize;
        let line_end = loop {
            let n = socket.read(&mut req_buf[used..]).await.unwrap();
            assert!(n > 0, "unexpected EOF reading worker request");
            used += n;
            if let Some(pos) = req_buf[..used].iter().position(|&b| b == b'\n') {
                break pos;
            }
        };
        let header: serde_json::Value = serde_json::from_slice(&req_buf[..line_end]).unwrap();
        let trailing = req_buf[line_end + 1..used].to_vec();
        (header, trailing)
    }

    #[tokio::test]
    async fn owned_archive_completed_receipt_causes_zero_helper_invocations_on_replay() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let zip_bytes = build_stored_zip(MEMBER_PATH, PAYLOAD);
        let zip_path = src_root.join(ZIP_NAME);
        stdfs::write(&zip_path, &zip_bytes).unwrap();
        let expected_src_sha = sha256_hex(&zip_bytes);

        let (_worker_dir, worker_root, listener) = bind_mock_worker();
        let req = OwnedArchiveRequest {
            binding_id: "torrent-replay-zero-helper".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root,
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&zip_path, ZIP_NAME, &zip_bytes)],
        };
        let mut cfg = enabled_cfg(&dl_root);
        cfg.processing.worker_dir = Some(worker_root);
        let cancel = CancellationToken::new();

        let body = framed_episode_payload(MEMBER_PATH, PAYLOAD);
        let extractions = Arc::new(AtomicUsize::new(0));
        let extractions_worker = Arc::clone(&extractions);

        let worker_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                extractions_worker.fetch_add(1, Ordering::SeqCst);
                let (header, _) = read_worker_header(&mut socket).await;
                assert_eq!(header["tool"], "monarr-archive");
                assert_eq!(header["write"], false);
                assert_eq!(
                    header["args"],
                    serde_json::json!([monarr_archive::stream::OP, ZIP_NAME])
                );
                for chunk in body.chunks(11) {
                    socket.write_u32(chunk.len() as u32).await.unwrap();
                    socket.write_all(chunk).await.unwrap();
                }
                socket.write_u32(0).await.unwrap();
                socket.write_u8(0).await.unwrap();
            }
        });

        let files1 = tokio::time::timeout(
            Duration::from_secs(5),
            open_or_extract_owned_archive_with_passwords(&cfg, &req, None, &cancel),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(extractions.load(Ordering::SeqCst), 1);

        // Stop the helper listener entirely before replaying to prove zero helper invocations.
        worker_task.abort();
        let _ = worker_task.await;

        let files2 = open_or_extract_owned_archive_with_passwords(&cfg, &req, None, &cancel)
            .await
            .unwrap();
        let files3 = open_or_extract_owned_archive(&cfg, &req, &cancel)
            .await
            .unwrap();
        assert_eq!(extractions.load(Ordering::SeqCst), 1);
        assert_eq!(files2, files1);
        assert_eq!(files3, files1);

        let verified_dir = scratch_root.join(sha256_hex(req.binding_id.as_bytes()));
        verify_single_output_tree(&verified_dir);
        let src_after = stdfs::read(&zip_path).unwrap();
        assert_eq!(sha256_hex(&src_after), expected_src_sha);
        assert_eq!(stdfs::symlink_metadata(&zip_path).unwrap().nlink(), 1);
    }

    #[tokio::test]
    async fn owned_archive_nonzero_worker_exit_after_valid_frames_publishes_zero_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let zip_bytes = build_stored_zip(MEMBER_PATH, PAYLOAD);
        let zip_path = src_root.join(ZIP_NAME);
        stdfs::write(&zip_path, &zip_bytes).unwrap();
        let expected_src_sha = sha256_hex(&zip_bytes);

        let (_worker_dir, worker_root, listener) = bind_mock_worker();
        let req = OwnedArchiveRequest {
            binding_id: "torrent-nonzero-exit".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root,
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&zip_path, ZIP_NAME, &zip_bytes)],
        };
        let mut cfg = enabled_cfg(&dl_root);
        cfg.processing.worker_dir = Some(worker_root.clone());
        let cancel = CancellationToken::new();

        let body = framed_episode_payload(MEMBER_PATH, PAYLOAD);
        let invocations = Arc::new(AtomicUsize::new(0));
        let invocations_worker = Arc::clone(&invocations);

        let worker_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            invocations_worker.fetch_add(1, Ordering::SeqCst);
            let (header, _) = read_worker_header(&mut socket).await;
            assert_eq!(header["tool"], "monarr-archive");
            for chunk in body.chunks(9) {
                socket.write_u32(chunk.len() as u32).await.unwrap();
                socket.write_all(chunk).await.unwrap();
            }
            // Valid MNAR0001 END marker followed by non-zero worker exit code.
            socket.write_u32(0).await.unwrap();
            socket.write_u8(3).await.unwrap();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            open_or_extract_owned_archive_with_passwords(&cfg, &req, None, &cancel),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        worker_task.await.unwrap();
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        let binding_hash = sha256_hex(req.binding_id.as_bytes());
        let verified_dir = scratch_root.join(&binding_hash);
        assert!(!verified_dir.exists());
        assert!(!verified_dir
            .join(".monarr-owned-archive-receipt.json")
            .exists());
        for entry in stdfs::read_dir(&scratch_root).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                name.starts_with(".lock-"),
                "unexpected scratch entry after failed exit: {name}"
            );
        }
        for entry in stdfs::read_dir(&worker_root).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".processing-"),
                "leftover .processing-* in worker_root: {name}"
            );
        }
        let src_after = stdfs::read(&zip_path).unwrap();
        assert_eq!(sha256_hex(&src_after), expected_src_sha);
        assert_eq!(stdfs::symlink_metadata(&zip_path).unwrap().nlink(), 1);
    }

    #[tokio::test]
    async fn owned_archive_encrypted_zip_delivers_keys_over_private_pipe_and_holds_without_vault_secret(
    ) {
        struct MapPasswords {
            expected_id: String,
            password: Option<String>,
        }

        #[async_trait::async_trait]
        impl ArchivePasswords for MapPasswords {
            async fn for_native_job(
                &self,
                id: &str,
            ) -> monarr_core::Result<Option<monarr_core::SecretString>> {
                assert_eq!(id, self.expected_id);
                Ok(self
                    .password
                    .as_ref()
                    .map(|p| monarr_core::SecretString::new(p.clone())))
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let zip_bytes = build_stored_zip(MEMBER_PATH, PAYLOAD);
        let zip_path = src_root.join(ZIP_NAME);
        stdfs::write(&zip_path, &zip_bytes).unwrap();
        let expected_src_sha = sha256_hex(&zip_bytes);

        let (_worker_dir, worker_root, listener) = bind_mock_worker();
        let binding_id = "torrent-encrypted-zip-vault";
        let req = OwnedArchiveRequest {
            binding_id: binding_id.into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root,
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&zip_path, ZIP_NAME, &zip_bytes)],
        };
        let mut cfg = enabled_cfg(&dl_root);
        cfg.processing.worker_dir = Some(worker_root);
        cfg.processing.encrypted_zip = true;
        let cancel = CancellationToken::new();

        // AES-256 plan tuple matching encrypted_zip::tests for password " spaced ".
        let mut aes_plan = monarr_archive::stream::AES_MAGIC.to_vec();
        aes_plan.extend(1u16.to_be_bytes());
        aes_plan.push(3u8);
        aes_plan.extend(0u8..16u8);
        aes_plan.extend([0x3a, 0x04]);

        let body = framed_episode_payload(MEMBER_PATH, PAYLOAD);
        let plan_calls = Arc::new(AtomicUsize::new(0));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let plan_calls_w = Arc::clone(&plan_calls);
        let open_calls_w = Arc::clone(&open_calls);

        let worker_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let (header, mut trailing) = read_worker_header(&mut socket).await;
                assert_eq!(header["tool"], "monarr-archive");
                assert_eq!(header["write"], false);
                let args: Vec<String> = serde_json::from_value(header["args"].clone()).unwrap();
                match args.first().map(String::as_str) {
                    Some(op) if op == monarr_archive::stream::AES_PLAN => {
                        plan_calls_w.fetch_add(1, Ordering::SeqCst);
                        assert!(header["key_len"].is_null());
                        assert_eq!(
                            args,
                            [
                                monarr_archive::stream::AES_PLAN,
                                monarr_archive::stream::OP,
                                ZIP_NAME
                            ]
                        );
                        socket.write_u32(aes_plan.len() as u32).await.unwrap();
                        socket.write_all(&aes_plan).await.unwrap();
                        socket.write_u32(0).await.unwrap();
                        socket.write_u8(0).await.unwrap();
                    }
                    Some(op) if op == monarr_archive::stream::AES_OPEN => {
                        open_calls_w.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(
                            args,
                            [
                                monarr_archive::stream::AES_OPEN,
                                monarr_archive::stream::OP,
                                ZIP_NAME
                            ]
                        );
                        let key_len = header["key_len"].as_u64().unwrap() as usize;
                        assert_eq!(key_len, 64);
                        if trailing.len() < key_len {
                            let need = key_len - trailing.len();
                            let mut rest = vec![0u8; need];
                            socket.read_exact(&mut rest).await.unwrap();
                            trailing.extend_from_slice(&rest);
                        }
                        assert_eq!(trailing.len(), key_len);
                        assert_eq!(
                            sha256_hex(&trailing),
                            "45a8b6dbcccb4b7a1ce58eda7bb4f046e8c2ce4de1355fcb072326c726de2154"
                        );
                        // Raw plaintext password must never be sent to the helper.
                        assert!(!trailing.windows(8).any(|w| w == b" spaced "));
                        for chunk in body.chunks(13) {
                            socket.write_u32(chunk.len() as u32).await.unwrap();
                            socket.write_all(chunk).await.unwrap();
                        }
                        socket.write_u32(0).await.unwrap();
                        socket.write_u8(0).await.unwrap();
                    }
                    other => panic!("unexpected worker operation: {other:?}"),
                }
            }
        });

        let verified_dir = scratch_root.join(sha256_hex(binding_id.as_bytes()));

        // 1. Missing vault provider or absent vault secret fails closed before AES_OPEN.
        let err_none = open_or_extract_owned_archive_with_passwords(&cfg, &req, None, &cancel)
            .await
            .unwrap_err();
        assert!(err_none.to_string().contains("requires a password"));
        assert_eq!(plan_calls.load(Ordering::SeqCst), 1);
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        assert!(!verified_dir.exists());

        let absent_vault = MapPasswords {
            expected_id: binding_id.into(),
            password: None,
        };
        let err_absent =
            open_or_extract_owned_archive_with_passwords(&cfg, &req, Some(&absent_vault), &cancel)
                .await
                .unwrap_err();
        assert!(err_absent.to_string().contains("requires a password"));
        assert_eq!(plan_calls.load(Ordering::SeqCst), 2);
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        assert!(!verified_dir.exists());

        // 2. Wrong password fails local PBKDF2 verifier before AES_OPEN.
        let wrong_vault = MapPasswords {
            expected_id: binding_id.into(),
            password: Some("spaced".into()),
        };
        let err_wrong =
            open_or_extract_owned_archive_with_passwords(&cfg, &req, Some(&wrong_vault), &cancel)
                .await
                .unwrap_err();
        assert!(err_wrong
            .to_string()
            .contains("password verification failed"));
        assert_eq!(plan_calls.load(Ordering::SeqCst), 3);
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        assert!(!verified_dir.exists());

        // 3. Valid vault secret derives keys in Zeroizing memory and delivers them over private pipe.
        let valid_vault = MapPasswords {
            expected_id: binding_id.into(),
            password: Some(" spaced ".into()),
        };
        let files = tokio::time::timeout(
            Duration::from_secs(5),
            open_or_extract_owned_archive_with_passwords(&cfg, &req, Some(&valid_vault), &cancel),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(plan_calls.load(Ordering::SeqCst), 4);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(files.len(), 1);
        assert_eq!(stdfs::read(&files[0].path).unwrap(), PAYLOAD);
        verify_single_output_tree(&verified_dir);

        // 4. Replay after receipt causes zero helper calls.
        worker_task.abort();
        let _ = worker_task.await;
        let replay =
            open_or_extract_owned_archive_with_passwords(&cfg, &req, Some(&valid_vault), &cancel)
                .await
                .unwrap();
        assert_eq!(replay, files);
        assert_eq!(plan_calls.load(Ordering::SeqCst), 4);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            sha256_hex(&stdfs::read(&zip_path).unwrap()),
            expected_src_sha
        );
    }
}
