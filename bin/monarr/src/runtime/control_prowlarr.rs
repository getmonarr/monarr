//! Read-only projections of the registered clients, shared by discovery and grab.
//! No Prowlarr-specific credentials, submission worker or second queue.
use super::*;
use monarr_core::{prowlarr_stable_id, TransferSource};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Route {
    instance: String,
    kind: TransferBackendKind,
    implementation: &'static str,
    categories: Vec<String>,
}

impl Route {
    fn id(&self) -> i64 {
        prowlarr_stable_id(&format!(
            "client/{}/{}",
            self.implementation,
            self.instance.to_ascii_lowercase()
        ))
    }

    fn protocol(&self) -> &'static str {
        if self.kind == TransferBackendKind::Usenet {
            "usenet"
        } else {
            "torrent"
        }
    }

    fn project(&self) -> Value {
        json!({"id": self.id(), "name": self.instance, "monarrInstanceId": self.instance,
               "enable":true, "protocol":self.protocol(), "implementation":self.implementation,
               "priority":1,"fields":[],"tags":[]})
    }

    fn select(routes: &[Self], key: &Value, protocol: &str) -> Result<Self> {
        let mut choices = routes.iter().filter(|route| match key {
            Value::String(s) => route.instance.eq_ignore_ascii_case(s.trim()),
            Value::Number(n) => n.as_i64() == Some(route.id()),
            _ => false,
        });
        match (choices.next(), choices.next()) {
            (Some(r), None) if r.protocol() == protocol => Ok(r.clone()),
            _ => Err(MonarrError::Policy(
                "unknown, ambiguous or incompatible download client".into(),
            )),
        }
    }
}

fn is_valid_policy_revision(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn apply_route_category_policy(route: &Route, category: &mut Option<String>) -> Result<()> {
    if category.is_none() && route.categories.len() == 1 {
        *category = route.categories.first().cloned();
    }
    if !route.categories.is_empty()
        && !route
            .categories
            .iter()
            .any(|allowed| category.as_deref() == Some(allowed))
    {
        return Err(MonarrError::Policy(
            "an allowed category is required".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "media-library")]
fn build_catalog_grab_payload(
    candidate: &monarr_core::ReleaseCandidate,
    instance_id: &str,
    node_ids: Option<&Value>,
    category: Option<&str>,
    policy_revision: Option<&str>,
) -> Value {
    let mut grab = json!({
        "candidate": candidate,
        "instance_id": instance_id,
    });
    if let Some(nodes) = node_ids {
        grab["node_ids"] = nodes.clone();
    }
    if let Some(cat) = category {
        grab["category"] = json!(cat);
    }
    if let Some(rev) = policy_revision {
        grab["policy_revision"] = json!(rev);
    }
    grab
}

impl MonarrRuntime {
    async fn prowlarr_routes(&self) -> Result<Vec<Route>> {
        use TransferBackendKind::*;
        let mut routes = Vec::new();
        let mut names = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        // Never hold the configuration lock while waiting for the registry.
        let mut active = Vec::new();
        for kind in [Qbittorrent, Transmission, Usenet] {
            active.extend(self.transfers.backends_for_kind(kind).await);
        }
        let config = self.config.read().await;
        let qb = config.clients.all_qbittorrent_configs();
        for b in active {
            let kind = b.kind();
            let instance = b.instance_id().trim();
            if instance.is_empty() || !names.insert(instance.to_ascii_lowercase()) {
                return Err(MonarrError::Policy("ambiguous download client name".into()));
            }
            let mut categories = Vec::new();
            let implementation = match kind {
                Qbittorrent => {
                    let Some(client) = qb
                        .iter()
                        .find(|c| c.effective_instance_id().eq_ignore_ascii_case(instance))
                    else {
                        continue;
                    };
                    if client.read_only {
                        if client.allowed_write_categories.is_empty() {
                            continue;
                        }
                        categories.clone_from(&client.allowed_write_categories);
                    }
                    "QBittorrent"
                }
                Transmission
                    if config
                        .clients
                        .transmission_configs()
                        .any(|(id, t)| id.eq_ignore_ascii_case(instance) && !t.read_only) =>
                {
                    "Transmission"
                }
                Transmission => continue,
                Usenet if instance == "usenet" => "MonarrUsenet",
                Usenet => continue,
                MonarrSwarm => continue,
            };
            let route = Route {
                instance: instance.into(),
                kind,
                implementation,
                categories,
            };
            if !ids.insert(route.id()) {
                return Err(MonarrError::Policy("ambiguous download client ID".into()));
            }
            routes.push(route);
        }
        Ok(routes)
    }

    pub(super) async fn cp_prowlarr_download_clients(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        Ok(Value::Array(
            self.prowlarr_routes()
                .await?
                .iter()
                .map(Route::project)
                .collect(),
        ))
    }

    pub(super) async fn cp_prowlarr_grab(
        &self,
        principal: &str,
        indexer: &str,
        reference: &str,
        request: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("prowlarr_grab").await?;
        if !request.is_object() {
            return Err(MonarrError::Parse("missing catalogItemId".into()));
        }
        let mut category = request
            .get("category")
            .map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| MonarrError::Parse("invalid category".into()))
            })
            .transpose()?;
        let policy_revision = request
            .get("policyRevision")
            .map(|v| {
                v.as_str()
                    .filter(|s| is_valid_policy_revision(s))
                    .ok_or_else(|| MonarrError::Parse("invalid policyRevision".into()))
            })
            .transpose()?;
        if request.get("catalogItemId").is_none()
            && (request.get("nodeIds").is_some() || policy_revision.is_some())
        {
            return Err(MonarrError::Parse("missing catalogItemId".into()));
        }
        if let Some(item_val) = request.get("catalogItemId") {
            #[cfg(not(feature = "media-library"))]
            {
                let _ = (item_val, &category, policy_revision);
                return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv));
            }
            #[cfg(feature = "media-library")]
            {
                let item_id = item_val
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| MonarrError::Parse("invalid catalogItemId".into()))?;
                if request["downloadClientId"].is_null() {
                    return Err(MonarrError::Parse(
                        "downloadClientId is required for a catalog grab".into(),
                    ));
                }
                self.gate_catalog_item(item_id).await?;
                self.ensure_item_mutations_allowed(item_id, "library_item_grab")
                    .await?;
                let catalog_item = self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
                })?;
                self.gate(catalog_item.kind.catalog_module()?)?;
                let requested_nodes: Vec<String> = request
                    .get("nodeIds")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|_| MonarrError::Parse("nodeIds must be an array of strings".into()))?
                    .unwrap_or_default();
                if monarr_db::CatalogCoverage::supports(catalog_item.kind) {
                    if !catalog_item.monitored {
                        return Err(MonarrError::Policy(
                            "catalog item must be monitored for grab".into(),
                        ));
                    }
                    if policy_revision.is_none() {
                        return Err(MonarrError::Parse(
                            "policyRevision is required for catalog grab".into(),
                        ));
                    }
                    if requested_nodes.len() != 1 || requested_nodes[0].trim().is_empty() {
                        return Err(MonarrError::Policy(
                            "catalog grab requires one exact target node".into(),
                        ));
                    }
                    let nodes = self.db.list_catalog_nodes(item_id).await?;
                    monarr_db::CatalogCoverage::validate_targets(
                        &catalog_item,
                        &nodes,
                        &requested_nodes,
                    )?;
                }
            }
        }
        let candidate = self
            .indexers
            .resolve_prowlarr_release(principal, indexer, reference)
            .await?;
        let protocol = match candidate.protocol.to_ascii_lowercase().as_str() {
            "nzb" | "newznab" | "usenet" => "usenet",
            "torrent" | "torznab" => "torrent",
            _ => return Err(MonarrError::Policy("unknown candidate protocol".into())),
        };
        if request.get("protocol").is_some_and(|p| {
            !p.as_str().is_some_and(|s| {
                s.eq_ignore_ascii_case(protocol) || s.eq_ignore_ascii_case(&candidate.protocol)
            })
        }) {
            return Err(MonarrError::Policy("release protocol mismatch".into()));
        }
        let mut claim = if protocol == "usenet" {
            Some(
                self.indexers
                    .claim_prowlarr_grab(principal, indexer, reference)
                    .await?,
            )
        } else {
            None
        };
        let routes = self.prowlarr_routes().await?;
        let key = &request["downloadClientId"];
        let explicit = if key.is_null() {
            None
        } else {
            Some(Route::select(&routes, key, protocol)?)
        };
        if let Some(item) = request.get("catalogItemId") {
            #[cfg(not(feature = "media-library"))]
            {
                let _ = (item, &category, policy_revision);
                return Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv));
            }
            #[cfg(feature = "media-library")]
            {
                let item_id = item
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| MonarrError::Parse("invalid catalogItemId".into()))?;
                let route = explicit.ok_or_else(|| {
                    MonarrError::Parse("downloadClientId is required for a catalog grab".into())
                })?;
                apply_route_category_policy(&route, &mut category)?;
                let grab = build_catalog_grab_payload(
                    &candidate,
                    &route.instance,
                    request.get("nodeIds"),
                    category.as_deref(),
                    policy_revision,
                );
                let binding = self.cp_library_item_grab(item_id, grab).await?;
                if let Some(guard) = claim.as_mut() {
                    **guard = true;
                }
                return Ok(
                    json!({"jobId":binding["id"],"protocol":protocol,"downloadClientId":key, "instanceId":route.instance}),
                );
            }
        }
        if protocol == "torrent" {
            self.indexers.check_standalone_provider(indexer).await?;
            if url::Url::parse(candidate.download_url.trim())
                .ok()
                .is_some_and(|url| {
                    url.host_str()
                        .is_some_and(monarr_clients::is_strict_whitelist_tracker_domain)
                })
            {
                return Err(MonarrError::Policy(
                    "protected tracker requires catalog review".into(),
                ));
            }
        }
        if !routes.iter().any(|r| r.protocol() == protocol) {
            return Err(MonarrError::Policy("no writable download client".into()));
        }
        let route = match explicit {
            Some(r) => Some(r),
            None if protocol == "usenet" => Some(Route::select(
                &routes,
                &Value::String("usenet".into()),
                protocol,
            )?),
            None => None, // The torrent router uses the verified tracker's domain.
        };
        if let Some(r) = &route {
            apply_route_category_policy(r, &mut category)?;
        }
        // Return only cached public fields for the v1 response. In particular,
        // the provider's download URL must never appear in an add receipt.
        let release = json!({
            "id":reference, "indexer_id":indexer,"indexer_name":candidate.indexer_name,
            "title":candidate.title,"protocol":protocol,"size_bytes":candidate.size_bytes,
            "info_hash":candidate.info_hash,"seeders":candidate.seeders,
            "leechers":candidate.leechers,"published_at":candidate.published_at
        });
        let source = if protocol == "torrent"
            && monarr_indexers::download::is_magnet_uri(&candidate.download_url)
        {
            TransferSource::Magnet(candidate.download_url)
        } else {
            let (bytes, mime, _) = self
                .prowlarr_download(principal, indexer, reference)
                .await?;
            match (protocol, mime.as_str()) {
                ("usenet", "application/x-nzb") => TransferSource::NzbBytes(bytes),
                ("torrent", "application/x-bittorrent") => TransferSource::TorrentBytes(bytes),
                _ => return Err(MonarrError::Policy("release content mismatch".into())),
            }
        };
        // Fetching an attachment can outlive the provider or selected route.
        self.indexers
            .resolve_prowlarr_release(principal, indexer, reference)
            .await?;
        let mut req = AddTransferRequest::from_source(source);
        if protocol == "torrent" {
            TransferRouter::verified_release_hash(&req, candidate.info_hash.as_deref())?;
            if TransferRouter::is_strict_whitelist_request(&req).is_some() {
                return Err(MonarrError::Policy(
                    "protected tracker requires catalog review".into(),
                ));
            }
        }
        req.category = category;
        if let Some(r) = &route {
            if Route::select(&self.prowlarr_routes().await?, &json!(r.id()), protocol)? != *r {
                return Err(MonarrError::Policy("download client changed".into()));
            }
            req.instance_id = Some(r.instance.clone());
            req.preferred_backend = Some(r.kind);
        }
        let info = self.add_transfer(req).await?;
        // A failed history write cannot undo the remote add. Keep returning
        // the receipt rather than inviting a duplicate submission.
        let recorded = monarr_indexers::telemetry::record_standalone_grab(
            &self.db,
            indexer,
            &candidate.title,
            &info,
        )
        .await
        .is_ok();
        let id = routes
            .iter()
            .find(|r| r.kind == info.backend && r.instance.eq_ignore_ascii_case(&info.instance_id))
            .map(Route::id);
        drop(claim);
        Ok(
            json!({"release":release,"historyRecorded":recorded,"jobId":info.id, "protocol":protocol, "downloadClientId":id, "instanceId":info.instance_id}),
        )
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
    fn policy_revision_requires_64_ascii_hex_chars() {
        let valid_lower = "a1b2c3d4".repeat(8);
        let valid_upper = "A1B2C3D4".repeat(8);
        assert!(is_valid_policy_revision(&valid_lower));
        assert!(is_valid_policy_revision(&valid_upper));
        assert!(!is_valid_policy_revision(""));
        assert!(!is_valid_policy_revision(&"a".repeat(63)));
        assert!(!is_valid_policy_revision(&"a".repeat(65)));
        assert!(!is_valid_policy_revision(&format!("{}z", "a".repeat(63))));
    }

    #[test]
    fn route_category_policy_enforces_allowed_categories_and_single_default() {
        let route = Route {
            instance: "usenet".into(),
            kind: TransferBackendKind::Usenet,
            implementation: "MonarrUsenet",
            categories: vec!["tv".into()],
        };
        let mut omitted = None;
        apply_route_category_policy(&route, &mut omitted).expect("single category defaults");
        assert_eq!(omitted.as_deref(), Some("tv"));

        let mut allowed = Some("tv".into());
        apply_route_category_policy(&route, &mut allowed).expect("allowed category passes");

        let mut disallowed = Some("movies".into());
        let err = apply_route_category_policy(&route, &mut disallowed).unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(msg) if msg == "an allowed category is required")
        );
    }

    #[test]
    fn native_usenet_route_selection_rejects_legacy_client_ids_and_protocol_mismatch() {
        let route = Route {
            instance: "usenet".into(),
            kind: TransferBackendKind::Usenet,
            implementation: "MonarrUsenet",
            categories: Vec::new(),
        };
        let projected = route.project();
        assert_eq!(projected["name"], "usenet");
        assert_eq!(projected["monarrInstanceId"], "usenet");
        assert_eq!(projected["protocol"], "usenet");
        assert_eq!(projected["implementation"], "MonarrUsenet");

        let routes = [route.clone()];
        assert_eq!(
            Route::select(&routes, &json!("usenet"), "usenet").unwrap(),
            route
        );
        assert_eq!(
            Route::select(&routes, &json!(route.id()), "usenet").unwrap(),
            route
        );

        for obsolete in [
            json!("sab-main"),
            json!("nzbget-main"),
            json!(prowlarr_stable_id("client/Sabnzbd/sab-main")),
            json!(prowlarr_stable_id("client/Nzbget/nzbget-main")),
        ] {
            let err = Route::select(&routes, &obsolete, "usenet").unwrap_err();
            assert!(matches!(
                err,
                MonarrError::Policy(msg) if msg == "unknown, ambiguous or incompatible download client"
            ));
        }

        let mismatch = Route::select(&routes, &json!("usenet"), "torrent").unwrap_err();
        assert!(matches!(
            mismatch,
            MonarrError::Policy(msg) if msg == "unknown, ambiguous or incompatible download client"
        ));
    }

    #[cfg(feature = "media-library")]
    #[test]
    fn catalog_grab_payload_forwards_canonical_fields_without_overrides() {
        let candidate = monarr_core::ReleaseCandidate {
            id: "a".repeat(32),
            indexer_id: "idx-1".into(),
            indexer_name: "NZBIndexer".into(),
            title: "Example.Show.S01E01.1080p.WEB-DL".into(),
            download_url: "https://indexer.invalid/dl/1".into(),
            info_hash: None,
            size_bytes: 1_500_000_000,
            seeders: None,
            leechers: None,
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "usenet".into(),
            extra: Default::default(),
        };
        let nodes = json!(["ep-1", "ep-2"]);
        let rev = "0123456789abcdef".repeat(4);
        let payload =
            build_catalog_grab_payload(&candidate, "usenet", Some(&nodes), Some("tv"), Some(&rev));
        assert_eq!(payload["instance_id"], "usenet");
        assert_eq!(payload["node_ids"], nodes);
        assert_eq!(payload["category"], "tv");
        assert_eq!(payload["policy_revision"], rev);
        assert_eq!(payload["candidate"]["title"], candidate.title);
        assert!(payload.get("force").is_none());
        assert!(payload.get("profile").is_none());
    }

    #[tokio::test]
    async fn cp_prowlarr_grab_rejects_invalid_or_untargeted_policy_revision_before_fetch() {
        let tmp = TempDirGuard::new("monarr-prowlarr-grab-guard");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.modules.indexers = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let valid_rev = "0123456789abcdef".repeat(4);
        let err_untargeted = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &"a".repeat(32),
                json!({ "policyRevision": valid_rev }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_untargeted, MonarrError::Parse(msg) if msg == "missing catalogItemId")
        );

        let err_malformed = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &"a".repeat(32),
                json!({ "catalogItemId": "item-1", "policyRevision": "not-64-hex" }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_malformed, MonarrError::Parse(msg) if msg == "invalid policyRevision")
        );

        let err_category = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &"a".repeat(32),
                json!({ "catalogItemId": "item-1", "category": "   " }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_category, MonarrError::Parse(msg) if msg == "invalid category"));
    }

    #[cfg(feature = "media-music")]
    #[tokio::test]
    async fn cp_prowlarr_grab_rejects_invalid_catalog_authority_before_fetch() {
        let tmp = TempDirGuard::new("monarr-prowlarr-catalog-auth");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.indexers = true;
        cfg.modules.music_catalog = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let now = chrono::Utc::now();
        let mut item = CatalogItem {
            id: "music-prowlarr-1".to_string(),
            kind: MediaKind::Music,
            title: "Example Album".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: false,
            quality_profile: "lossless-flac".to_string(),
            root_path: tmp.0.join("music"),
            status: "missing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&item).await.unwrap();
        let node = monarr_core::CatalogNode {
            id: "track-1".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Track One".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_nodes_batch(&[node]).await.unwrap();

        let valid_rev = "0123456789abcdef".repeat(4);
        let release_ref = "a".repeat(32);

        let err_disabled = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &release_ref,
                json!({
                    "catalogItemId": item.id,
                    "downloadClientId": "usenet",
                    "nodeIds": ["track-1"],
                    "policyRevision": valid_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err_disabled,
            MonarrError::ModuleDisabled(ModuleId::MediaMusic)
        ));

        rt.apply_module_toggle(ModuleId::MediaMusic, true)
            .await
            .unwrap();

        let err_unmonitored = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &release_ref,
                json!({
                    "catalogItemId": item.id,
                    "downloadClientId": "usenet",
                    "nodeIds": ["track-1"],
                    "policyRevision": valid_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_unmonitored, MonarrError::Policy(_)));

        item.monitored = true;
        rt.db.upsert_catalog_item(&item).await.unwrap();

        let err_missing_rev = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &release_ref,
                json!({
                    "catalogItemId": item.id,
                    "downloadClientId": "usenet",
                    "nodeIds": ["track-1"],
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err_missing_rev,
            MonarrError::Parse(msg) if msg == "policyRevision is required for catalog grab"
        ));

        let err_missing_nodes = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &release_ref,
                json!({
                    "catalogItemId": item.id,
                    "downloadClientId": "usenet",
                    "nodeIds": [],
                    "policyRevision": valid_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_missing_nodes, MonarrError::Policy(_)));

        let err_multi_nodes = rt
            .cp_prowlarr_grab(
                "principal",
                "idx-1",
                &release_ref,
                json!({
                    "catalogItemId": item.id,
                    "downloadClientId": "usenet",
                    "nodeIds": ["track-1", "track-2"],
                    "policyRevision": valid_rev,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_multi_nodes, MonarrError::Policy(_)));

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}
