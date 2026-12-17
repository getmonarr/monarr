//! External labels are a one-way projection of current file evidence. They
//! grant no permissions. The optional worker reads a bounded revision page,
//! not the video library, and gives recent imports priority.
use super::*;
use monarr_db::rusqlite::{params, OptionalExtension};
use std::time::Duration;

const ACTION: &str = "sync_verified_labels";

#[derive(Clone, Copy)]
struct Policy {
    dry_run: bool,
    owner: Option<&'static str>,
}

impl Policy {
    fn from_mode(mode: &str, pilot: Option<&'static str>) -> Option<Self> {
        let (dry_run, owner) = match mode {
            "preview" => (true, None),
            "pilot" => (false, Some(pilot?)),
            "live" => (false, None),
            _ => return None,
        };
        Some(Self { dry_run, owner })
    }

    fn includes(self, owner: &str) -> bool {
        self.owner.is_none_or(|id| id == owner)
    }
}

async fn next(db: &Database, scope: Policy, after: String) -> Result<Option<String>> {
    // SMTP can lose its acknowledgement after publication. The import event
    // already triggered a label check. On restart, allow the same file to be
    // checked again without claiming, updating or retrying its mail delivery.
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT r.media_file_id FROM media_file_revisions r
             JOIN media_files f ON f.id=r.media_file_id JOIN catalog_items c ON c.id=f.catalog_item_id
             WHERE r.media_file_id>?1 AND f.superseded=0 AND c.kind IN ('tv','movie')
               AND (?2 IS NULL OR f.catalog_item_id=?2)
               AND NOT EXISTS (SELECT 1 FROM import_effects e WHERE e.media_file_id=f.id
                               AND e.state NOT IN ('done','suppressed')
                               AND NOT (e.state='held' AND e.reason IS 'smtp_unconfirmed'
                                   AND e.policy_digest IS NOT NULL AND e.revision=r.sha256
                                   AND e.catalog_item_id=c.id AND e.kind=c.kind
                                   AND e.imported_at=f.imported_at))
             ORDER BY r.media_file_id LIMIT 1",
            params![after, scope.owner], |row|row.get(0)
        ).optional().map_err(|e|MonarrError::Database(e.to_string()))
    }).await
}

async fn project(rt: &MonarrRuntime, scope: Policy, id: &str) -> Result<()> {
    let Some(file) = rt.db.get_media_file(id).await? else {
        return Ok(());
    };
    if !scope.includes(&file.catalog_item_id) {
        return Ok(());
    }
    let Some(item) = rt.db.get_catalog_item(&file.catalog_item_id).await? else {
        return Ok(());
    };
    if !matches!(item.kind, MediaKind::Movie | MediaKind::Tv)
        || item.root_path.as_os_str().is_empty()
        || !file.path.starts_with(&item.root_path)
    {
        return Ok(());
    }
    let _guard = rt.try_acquire_transition_read_gate(ACTION)?;
    rt.gate_catalog_item(&item.id).await?;
    rt.ensure_mutations_allowed_for_kind(item.kind, ACTION)
        .await?;
    rt.storage
        .ensure_public_paths(&[file.path.as_path()])
        .await?;
    #[cfg(all(feature = "bt-external", feature = "media-library"))]
    if file.source_info_hash.is_some() && rt.gate(ModuleId::BtExternal).is_ok() {
        match qbit::sync(rt, &file, scope.dry_run).await {
            Ok(res) => {
                tracing::debug!(action=?res["action"],preview=scope.dry_run,"Verified torrent tag")
            }
            Err(_) => tracing::debug!("Verified torrent tag held"),
        }
    }
    #[cfg(feature = "plex")]
    if rt.gate(ModuleId::Plex).is_ok() && !rt.core_cancel.is_cancelled() {
        for key in plex::targets(&rt.plex, &file).await? {
            rt.gate(ModuleId::Plex)?;
            rt.gate_catalog_item(&item.id).await?;
            rt.ensure_mutations_allowed_for_kind(item.kind, ACTION)
                .await?;
            let result = plex::sync_for(&rt.plex, &file, &key, scope.dry_run).await?;
            tracing::debug!(action=?result["action"],preview=scope.dry_run,"Verified Plex label");
        }
    }
    Ok(())
}

impl MonarrRuntime {
    pub(in crate::runtime) fn start_verified_labels(
        self: &Arc<Self>,
        events: &EventBus,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mode = std::env::var("MONARR_VERIFIED_LABELS").ok()?;
        let owner = monarr_core::movie_owner::current()
            .ok()?
            .map(|o| o.item_id.as_str());
        let policy = Policy::from_mode(&mode, owner)?;
        let mut rx = events.subscribe();
        let rt = Arc::clone(self);
        Some(tokio::spawn(async move {
            let mut after = String::new();
            let mut due = tokio::time::Instant::now() + Duration::from_secs(45);
            loop {
                let id = tokio::select! {
                    biased;
                    _ = rt.core_cancel.cancelled() => return,
                    _ = tokio::time::sleep_until(due) => {
                        match next(&rt.db,policy,after.clone()).await {
                            Ok(Some(id)) => {
                                after.clone_from(&id);
                                due = tokio::time::Instant::now() + Duration::from_secs(10);
                                id
                            }
                            Ok(None) => {
                                after.clear();
                                due = tokio::time::Instant::now() + Duration::from_secs(900);
                                continue;
                            }
                            Err(_) => {
                                due=tokio::time::Instant::now()+Duration::from_secs(60);
                                continue;
                            }
                        }
                    }
                    event = rx.recv() => match event {
                        Ok(monarr_core::MonarrEvent::FileImported {media_file_id:Some(id),catalog_item_id, ..}) if policy.includes(&catalog_item_id) => id,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        _ => continue,
                    },
                };
                if project(&rt, policy, &id).await.is_err() {
                    tracing::debug!("Verified labels held until the next reconciliation");
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_label_policy_requires_explicit_opt_in_and_a_bound_pilot() {
        assert!(Policy::from_mode("", Some("a")).is_none());
        assert!(Policy::from_mode("pilot", None).is_none());
        assert!(Policy::from_mode("preview", None).unwrap().dry_run);
        let policy = Policy::from_mode("pilot", Some("a")).unwrap();
        assert!(policy.includes("a"));
        assert!(!policy.includes("b"));
    }

    #[tokio::test]
    async fn published_file_badge_survives_restart_without_rearming_uncertain_mail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.db");
        let db = Database::open(&path)?;
        let scope = Policy::from_mode("pilot", Some("film")).unwrap();
        let now = chrono::Utc::now();
        db.upsert_catalog_item(&monarr_core::CatalogItem {
            id: "film".into(),
            kind: MediaKind::Movie,
            title: "Test".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let movie = dir.path().join("film.mkv");
        std::fs::write(&movie, b"movie")?;
        let file = monarr_db::MediaFileEntry::discovered("film", movie.clone(), &movie.metadata()?);
        db.insert_media_file(&file).await?;
        db.record_import_event(&monarr_core::MonarrEvent::FileImported {
            catalog_item_id: "film".into(),
            kind: MediaKind::Movie,
            source_path: dir.path().join("source.mkv"),
            dest_path: movie,
            hardlinked: false,
            media_file_id: Some(file.id.clone()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: file.imported_at,
        })
        .await?;
        assert!(next(&db, scope, String::new()).await?.is_none());
        let recipient = "smtp:test".to_owned();
        db.claim_import_email_with_recipients(&file.id, [1; 32], std::slice::from_ref(&recipient))
            .await?;
        db.record_import_recipient_outcome(
            &file.id,
            &recipient,
            "uncertain",
            Some("test"),
            Some("smtp_unconfirmed"),
        )
        .await?;
        drop(db);
        let db = Database::open(&path)?;
        assert_eq!(
            next(&db, scope, String::new()).await?,
            Some(file.id.clone())
        );
        assert!(db.due_import_effects().await?.is_empty());
        assert_eq!(
            db.import_recipient_states(&file.id).await?,
            vec![(recipient, "uncertain".into())]
        );
        Ok(())
    }
}
