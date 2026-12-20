#[allow(unused_imports)]
use super::*;

const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;
const LIDARR_RESCAN_FAILED_MESSAGE: &str = "artist folder rescan failed";

fn validate_idempotency_key(raw: Option<&str>) -> Result<Option<String>> {
    let Some(key) = raw else {
        return Ok(None);
    };
    if key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        || key.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(MonarrError::Parse("invalid Idempotency-Key header".into()));
    }
    Ok(Some(key.to_string()))
}

struct ParsedLidarrRescanRequest {
    artist_id: u64,
    folder: Option<String>,
}

fn parse_lidarr_rescan_request(body: &Value) -> Result<ParsedLidarrRescanRequest> {
    let obj = body
        .as_object()
        .ok_or_else(|| MonarrError::Parse("lidarr command body must be a JSON object".into()))?;

    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "name" | "artistIds" | "folders" | "filter" | "addNewArtists"
        ) {
            return Err(MonarrError::Parse(format!(
                "unsupported lidarr command field '{key}'"
            )));
        }
    }

    if obj.get("name").and_then(Value::as_str) != Some("RescanFolders") {
        return Err(MonarrError::Parse(
            "only lidarr command 'RescanFolders' is supported".into(),
        ));
    }

    if let Some(filter_val) = obj.get("filter") {
        if filter_val.as_str() != Some("known") {
            return Err(MonarrError::Parse(
                "lidarr RescanFolders 'filter' must be 'known'".into(),
            ));
        }
    }

    if let Some(add_new_val) = obj.get("addNewArtists") {
        if add_new_val.as_bool() != Some(false) {
            return Err(MonarrError::Parse(
                "lidarr RescanFolders 'addNewArtists' must be false".into(),
            ));
        }
    }

    let artist_ids = obj
        .get("artistIds")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MonarrError::Parse("lidarr RescanFolders requires 'artistIds' array".into())
        })?;
    if artist_ids.len() != 1 {
        return Err(MonarrError::Parse(
            "lidarr RescanFolders requires exactly one artistId".into(),
        ));
    }
    let artist_id = artist_ids[0]
        .as_u64()
        .filter(|&id| id > 0 && i32::try_from(id).is_ok())
        .ok_or_else(|| {
            MonarrError::Parse(
                "lidarr RescanFolders 'artistIds' must contain a positive int32".into(),
            )
        })?;

    let folder = match obj.get("folders") {
        None => None,
        Some(val) => {
            let arr = val.as_array().ok_or_else(|| {
                MonarrError::Parse("lidarr RescanFolders 'folders' must be an array".into())
            })?;
            if arr.len() != 1 {
                return Err(MonarrError::Parse(
                    "lidarr RescanFolders 'folders' must contain a single artist path".into(),
                ));
            }
            let path = arr[0].as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                MonarrError::Parse(
                    "lidarr RescanFolders 'folders' entry must be a non-empty string".into(),
                )
            })?;
            Some(path.to_string())
        }
    };

    Ok(ParsedLidarrRescanRequest { artist_id, folder })
}

fn is_nonterminal_lidarr_command(item: &Value) -> bool {
    let not_ended = item.get("ended").is_none_or(Value::is_null);
    let active_status = item.get("status").and_then(Value::as_str).is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "queued" | "started" | "in-progress" | "in_progress" | "inprogress" | "running"
        )
    });
    not_ended && active_status
}

impl MonarrRuntime {
    pub(super) async fn cp_lidarr_command_list(&self) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        let all = self.media.arr_compat_commands_list("lidarr").await?;
        let active = match all {
            Value::Array(items) => items
                .into_iter()
                .filter(is_nonterminal_lidarr_command)
                .collect(),
            _ => Vec::new(),
        };
        Ok(Value::Array(active))
    }

    pub(super) async fn cp_lidarr_command_get(&self, id: u64) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        self.media.arr_compat_command_get("lidarr", id).await
    }

    pub(super) async fn cp_lidarr_command_execute(
        &self,
        body: Value,
        idempotency_key: Option<String>,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaMusic)?;
        self.ensure_mutations_allowed_for_kind(MediaKind::Music, "lidarr_command_execute")
            .await?;

        let validated_key = validate_idempotency_key(idempotency_key.as_deref())?;
        let parsed = parse_lidarr_rescan_request(&body)?;

        let internal_id = self
            .db
            .resolve_compat_id("lidarr", "artist", parsed.artist_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("lidarr artist {} not found", parsed.artist_id))
            })?;

        let snapshot = monarr_arr::domains::music::catalog_api::music_catalog_snapshot(
            &self.db,
            Some(parsed.artist_id),
        )
        .await?;
        let projected_path = snapshot
            .get("artists")
            .and_then(Value::as_array)
            .and_then(|artists| {
                artists
                    .iter()
                    .find(|a| a.get("id").and_then(Value::as_u64) == Some(parsed.artist_id))
            })
            .and_then(|a| a.get("path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::NotFound(format!("lidarr artist {} not found", parsed.artist_id))
            })?
            .to_string();

        if let Some(ref requested_folder) = parsed.folder {
            if requested_folder != &projected_path {
                return Err(MonarrError::Policy(
                    "lidarr RescanFolders folder does not match artist path".into(),
                ));
            }
        }

        let (cmd_id, is_new) = self
            .db
            .claim_lidarr_rescan(parsed.artist_id, &internal_id, validated_key.as_deref())
            .await?;

        let resource = self.media.arr_compat_command_get("lidarr", cmd_id).await?;
        if is_new {
            let db = self.db.clone();
            let expected_folder = std::path::PathBuf::from(projected_path);
            let handle = tokio::spawn(async move {
                let outcome = monarr_arr::domains::music::catalog_api::rescan_artist_folder(
                    &db,
                    &internal_id,
                    &expected_folder,
                )
                .await;
                match outcome {
                    Ok(counts) => {
                        let _ = db
                            .finish_arr_command(
                                cmd_id,
                                "completed",
                                "successful",
                                Some("Completed"),
                                &counts,
                            )
                            .await;
                    }
                    Err(_) => {
                        let _ = db
                            .finish_arr_command(
                                cmd_id,
                                "failed",
                                "unsuccessful",
                                Some(LIDARR_RESCAN_FAILED_MESSAGE),
                                &json!({
                                    "error": LIDARR_RESCAN_FAILED_MESSAGE,
                                    "outcome": "failed",
                                }),
                            )
                            .await;
                    }
                }
            });
            self.register_core_task("lidarr_rescan", handle).await;
        }

        Ok(resource)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn lidarr_rescan_request_validation_rejects_disallowed_fields_and_values() {
        assert!(parse_lidarr_rescan_request(&json!({
            "name": "RescanFolders",
            "artistIds": [7],
        }))
        .is_ok());

        assert!(parse_lidarr_rescan_request(&json!({
            "name": "RescanFolders",
            "artistIds": [7],
            "folders": ["/music/Artist"],
            "filter": "known",
            "addNewArtists": false,
        }))
        .is_ok());

        for bad in [
            json!("not-an-object"),
            json!({ "name": "RescanArtist", "artistIds": [7] }),
            json!({ "name": "RescanFolders" }),
            json!({ "name": "RescanFolders", "artistIds": [] }),
            json!({ "name": "RescanFolders", "artistIds": [1, 2] }),
            json!({ "name": "RescanFolders", "artistIds": [0] }),
            json!({ "name": "RescanFolders", "artistIds": [-1] }),
            json!({ "name": "RescanFolders", "artistIds": [2_147_483_648u64] }),
            json!({ "name": "RescanFolders", "artistIds": [7], "filter": "all" }),
            json!({ "name": "RescanFolders", "artistIds": [7], "addNewArtists": true }),
            json!({ "name": "RescanFolders", "artistIds": [7], "folders": [] }),
            json!({ "name": "RescanFolders", "artistIds": [7], "folders": ["/a", "/b"] }),
            json!({ "name": "RescanFolders", "artistIds": [7], "folders": [""] }),
            json!({ "name": "RescanFolders", "artistIds": [7], "extra": true }),
            json!({ "name": "RescanFolders", "artistId": 7 }),
        ] {
            let err = parse_lidarr_rescan_request(&bad)
                .err()
                .expect("must reject");
            assert!(matches!(err, MonarrError::Parse(_)), "got {err:?}");
        }

        assert!(validate_idempotency_key(None).unwrap().is_none());
        assert_eq!(
            validate_idempotency_key(Some("abc-123"))
                .unwrap()
                .as_deref(),
            Some("abc-123")
        );
        for bad_key in ["", " ", "has space", "has\ttab", "has\nnewline"] {
            let err = validate_idempotency_key(Some(bad_key)).unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)));
            assert!(!err.to_string().contains(bad_key) || bad_key.trim().is_empty());
        }
        let oversized = "a".repeat(MAX_IDEMPOTENCY_KEY_BYTES + 1);
        let err = validate_idempotency_key(Some(&oversized)).unwrap_err();
        assert!(!err.to_string().contains(&oversized));
    }

    #[tokio::test]
    async fn lidarr_command_execute_gates_validates_claims_and_replays_idempotently() {
        let disabled_tmp = TempDirGuard::new("monarr-lidarr-cmd-disabled");
        let mut disabled_cfg = MonarrConfig::default();
        disabled_cfg.general.data_dir = disabled_tmp.0.clone();
        disabled_cfg.general.db_path = Some(disabled_tmp.0.join("disabled.db"));
        disabled_cfg.modules.music_catalog = false;
        disabled_cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt_disabled = MonarrRuntime::build(disabled_cfg).await.unwrap();
        assert!(matches!(
            rt_disabled.lidarr_command_list().await.unwrap_err(),
            MonarrError::ModuleDisabled(ModuleId::MediaMusic)
        ));
        assert!(matches!(
            rt_disabled.lidarr_command_get(1).await.unwrap_err(),
            MonarrError::ModuleDisabled(ModuleId::MediaMusic)
        ));
        assert!(matches!(
            rt_disabled
                .lidarr_command_execute(json!({ "name": "RescanFolders", "artistIds": [1] }), None)
                .await
                .unwrap_err(),
            MonarrError::ModuleDisabled(ModuleId::MediaMusic)
        ));
        rt_disabled
            .shutdown(std::time::Duration::from_secs(2))
            .await;
        drop(rt_disabled);
        drop(disabled_tmp);

        let enabled_tmp = TempDirGuard::new("monarr-lidarr-cmd-enabled");
        let music_root = enabled_tmp.0.join("music");
        std::fs::create_dir_all(&music_root).unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = enabled_tmp.0.clone();
        cfg.general.db_path = Some(enabled_tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.music_catalog = true;
        cfg.web.enable_lidarr_compat = true;
        cfg.web.enable_lidarr_rescan = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        let now = chrono::Utc::now();
        let artist = CatalogItem {
            id: "lidarr:art-1".to_string(),
            kind: MediaKind::Music,
            title: "Test Artist".to_string(),
            year: None,
            external_id: Some("mb-art-1".to_string()),
            monitored: true,
            quality_profile: "lossless-flac".to_string(),
            root_path: music_root.clone(),
            status: "missing".to_string(),
            metadata_json: json!({ "foreign_artist_id": "mb-art-1", "source_artist_id": 7 }),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&artist).await.unwrap();
        let artist_dir = music_root.join("Test Artist");
        std::fs::create_dir_all(&artist_dir).unwrap();

        let snap = rt.music_catalog_snapshot(None).await.unwrap();
        let artist_id = snap["artists"][0]["id"].as_u64().unwrap();
        let projected_path = snap["artists"][0]["path"].as_str().unwrap().to_string();

        // Wrong ID and path mismatch must be rejected before claiming any command.
        assert!(matches!(
            rt.lidarr_command_execute(
                json!({ "name": "RescanFolders", "artistIds": [999_999] }),
                Some("missing-artist-key".to_string())
            )
            .await
            .unwrap_err(),
            MonarrError::NotFound(_)
        ));
        assert!(matches!(
            rt.lidarr_command_execute(
                json!({
                    "name": "RescanFolders",
                    "artistIds": [artist_id],
                    "folders": ["/wrong/path"],
                }),
                Some("mismatch-key".to_string())
            )
            .await
            .unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert_eq!(rt.lidarr_command_list().await.unwrap(), json!([]));

        // Valid execution claims command and runs rescan to terminal.
        let created = rt
            .lidarr_command_execute(
                json!({
                    "name": "RescanFolders",
                    "artistIds": [artist_id],
                    "folders": [projected_path],
                    "filter": "known",
                    "addNewArtists": false,
                }),
                Some("idem-1".to_string()),
            )
            .await
            .unwrap();
        let cmd_id = created["id"].as_u64().unwrap();
        assert_eq!(created["name"], json!("RescanFolders"));
        assert_eq!(
            created["body"],
            json!({ "name": "RescanFolders", "artistIds": [artist_id] })
        );

        let mut terminal = created.clone();
        for _ in 0..50 {
            terminal = rt.lidarr_command_get(cmd_id).await.unwrap();
            if terminal["ended"].is_string() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(terminal["status"], json!("completed"));
        assert_eq!(rt.lidarr_command_list().await.unwrap(), json!([]));

        // Replaying the same Idempotency-Key returns the same command ID without rescanning.
        let replayed = rt
            .lidarr_command_execute(
                json!({
                    "name": "RescanFolders",
                    "artistIds": [artist_id],
                }),
                Some("idem-1".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(replayed["id"], json!(cmd_id));

        // Mutation lock blocks execution.
        rt.config.write().await.general.lock_runtime_mutations = true;
        assert!(matches!(
            rt.lidarr_command_execute(
                json!({ "name": "RescanFolders", "artistIds": [artist_id] }),
                Some("locked-key".to_string())
            )
            .await
            .unwrap_err(),
            MonarrError::Policy(_)
        ));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}
