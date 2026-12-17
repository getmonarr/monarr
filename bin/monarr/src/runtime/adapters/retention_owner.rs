use super::*;
use monarr_arr::ops::maintainerr::RetentionSafetyChecker;
use monarr_core::{
    CatalogItem, DeletePolicy, TransferBinding, TransferBindingState, TransferState,
};

struct Inventory(&'static str, Vec<TransferInfo>);

#[async_trait]
impl TransferBackend for Inventory {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }
    fn name(&self) -> &str {
        self.0
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.1.clone())
    }
    async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
        panic!("retention requires complete fresh inventory")
    }
    async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
        panic!("unexpected add")
    }
    async fn control_transfer(&self, _: &str, _: TransferAction, _: DeletePolicy) -> Result<()> {
        panic!("unexpected control")
    }
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn retention_owner_requires_the_bound_generation_and_client() -> Result<()> {
    let db = Database::open_in_memory()?;
    let transfers = TransferRouter::new(Default::default());
    let checker = RuntimeRetentionSafetyChecker {
        guardian: GuardianEngine::new(
            Default::default(),
            vec![],
            db.clone(),
            transfers.clone(),
            EventBus::default(),
        ),
        db: db.clone(),
        transfers: transfers.clone(),
    };
    let now = chrono::Utc::now();
    let hash = "a".repeat(40);
    let driver = TransferBackendKind::Qbittorrent;
    let mut previous = None;
    for (item, generation) in [("original", 1), ("replacement", 2)] {
        db.upsert_catalog_item(&CatalogItem {
            id: item.into(),
            kind: MediaKind::Movie,
            title: item.into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: "/library".into(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let binding = TransferBinding {
            id: format!("grab-{item}"),
            info_hash: hash.clone(),
            catalog_item_id: item.into(),
            node_ids: vec![],
            indexer_id: Some("fixture".into()),
            release_title: item.into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let owner = db.reserve_torrent(driver, "first", None, &binding).await?;
        assert_eq!(owner.generation, generation);
        let live = TransferInfo {
            id: hash.clone(),
            info_hash: hash.clone(),
            backend: driver,
            instance_id: "first".into(),
            name: item.into(),
            state: TransferState::Seeding,
            progress: 1.0,
            seed_time_secs: 365 * 86_400,
            ratio: 10.0,
            tags: vec![owner.marker()],
            ..Default::default()
        };
        db.accept_torrent(&owner.job_id, &live).await?;
        let observe = |rows| transfers.register_backend(Arc::new(Inventory("first", rows)));
        observe(vec![live.clone()]).await;
        assert!(checker.is_hnr_protected(item).await?, "still importing");
        db.update_transfer_import_state(&binding, TransferBindingState::Imported)
            .await?;
        assert!(!checker.is_hnr_protected(item).await?);
        if let Some(stale) = previous.take() {
            assert!(checker.is_hnr_protected("original").await?);
            observe(vec![stale]).await;
            assert!(checker.is_hnr_protected(item).await?, "old generation");
            break;
        }

        // The wrong client even supplies the correct remote ID and marker.
        transfers
            .register_backend(Arc::new(Inventory("second", vec![live.clone()])))
            .await;
        assert!(checker.is_hnr_protected(item).await?, "two clients");
        observe(vec![]).await;
        assert!(checker.is_hnr_protected(item).await?, "sole sibling");
        transfers
            .register_backend(Arc::new(Inventory("second", vec![])))
            .await;
        for changed in [
            TransferInfo {
                tags: vec![],
                ..live.clone()
            },
            TransferInfo {
                id: "reused".into(),
                ..live.clone()
            },
            TransferInfo {
                progress: 0.5,
                ..live.clone()
            },
            TransferInfo {
                state: TransferState::Error,
                ..live.clone()
            },
        ] {
            observe(vec![changed]).await;
            assert!(checker.is_hnr_protected(item).await?);
        }
        observe(vec![live.clone()]).await;
        assert!(!checker.is_hnr_protected(item).await?);
        db.confirm_torrent_removal(&owner.reference()?).await?;
        assert!(checker.is_hnr_protected(item).await?);
        previous = Some(live);
    }
    Ok(())
}
