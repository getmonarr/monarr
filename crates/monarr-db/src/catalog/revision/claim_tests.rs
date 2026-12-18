use super::*;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::{CatalogItem, MediaInfoSummary, MediaKind};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

async fn insert_running_job(
    db: &Database,
    job_id: &str,
    catalog_item_id: &str,
    media_file_id: &str,
    lease_owner: &str,
    dry_run: bool,
) -> Result<()> {
    let now = Utc::now();
    let now_s = now.to_rfc3339();
    let expires_s = (now + ChronoDuration::minutes(10)).to_rfc3339();
    let job_id = job_id.to_string();
    let catalog_item_id = catalog_item_id.to_string();
    let media_file_id = media_file_id.to_string();
    let lease_owner = lease_owner.to_string();
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO postprocess_jobs (
                id, module_id, catalog_item_id, media_file_id, job_kind, status,
                lease_owner, lease_expires_at, dry_run, created_at, updated_at
             ) VALUES (?1, 'mediainfo', ?2, ?3, 'mediainfo_probe', 'running', ?4, ?5, ?6, ?7, ?7)",
            params![
                job_id,
                catalog_item_id,
                media_file_id,
                lease_owner,
                expires_s,
                i64::from(dry_run),
                now_s,
            ],
        )
        .map_err(db_error)?;
        Ok(())
    })
    .await
}

async fn read_mediainfo_details(
    db: &Database,
    media_file_id: &str,
) -> Result<Option<(Option<String>, Option<String>)>> {
    let media_file_id = media_file_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT mediainfo_json, mediainfo_fingerprint
             FROM media_file_details
             WHERE media_file_id = ?1",
            params![media_file_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)
    })
    .await
}

#[tokio::test]
async fn save_verified_mediainfo_fenced_prior_owner_and_cancelled_do_not_overwrite_on_reopen(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("monarr.db");
    let db = Database::open(&db_path)?;

    let now = Utc::now();
    let item = CatalogItem {
        id: "movie-1".into(),
        kind: MediaKind::Movie,
        title: "Movie".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: dir.path().to_owned(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    let path = dir.path().join("movie.mkv");
    fs::write(&path, b"verified-bytes")?;
    let metadata = fs::metadata(&path)?;
    let file = MediaFileEntry::discovered("movie-1", path, &metadata);
    db.register_discovered_media(&[item], vec![file.clone()])
        .await?;

    insert_running_job(&db, "job-1", "movie-1", &file.id, "boot-2#claim-2", false).await?;

    let current_info = MediaInfoSummary {
        probe_source: "ffprobe".into(),
        video_codec: Some("hevc".into()),
        ..Default::default()
    };
    db.save_verified_mediainfo_fenced(
        &file.id,
        &current_info,
        "fp-current",
        "job-1",
        "boot-2#claim-2",
        || false,
    )
    .await?;

    let stale_info = MediaInfoSummary {
        probe_source: "ffprobe".into(),
        video_codec: Some("h264".into()),
        ..Default::default()
    };

    let prior_owner_err = db
        .save_verified_mediainfo_fenced(
            &file.id,
            &stale_info,
            "fp-prior-owner",
            "job-1",
            "boot-1#claim-1",
            || false,
        )
        .await
        .unwrap_err();
    assert!(matches!(prior_owner_err, MonarrError::Policy(_)));

    let cancelled_immediately_err = db
        .save_verified_mediainfo_fenced(
            &file.id,
            &stale_info,
            "fp-cancelled-early",
            "job-1",
            "boot-2#claim-2",
            || true,
        )
        .await
        .unwrap_err();
    assert!(matches!(cancelled_immediately_err, MonarrError::Policy(_)));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let cancelled_on_actor_err = db
        .save_verified_mediainfo_fenced(
            &file.id,
            &stale_info,
            "fp-cancelled-actor",
            "job-1",
            "boot-2#claim-2",
            move || calls_clone.fetch_add(1, Ordering::SeqCst) >= 2,
        )
        .await
        .unwrap_err();
    assert!(matches!(cancelled_on_actor_err, MonarrError::Policy(_)));
    assert!(calls.load(Ordering::SeqCst) >= 3);

    drop(db);
    let reopened = Database::open(&db_path)?;
    let details = read_mediainfo_details(&reopened, &file.id)
        .await?
        .expect("mediainfo details should exist after reopen");
    assert_eq!(details.1.as_deref(), Some("fp-current"));
    let stored: MediaInfoSummary =
        serde_json::from_str(details.0.as_deref().expect("mediainfo_json should exist"))
            .expect("valid stored MediaInfoSummary");
    assert_eq!(stored, current_info);

    Ok(())
}

#[tokio::test]
async fn save_verified_mediainfo_fenced_rejects_dry_run_and_blank_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("monarr.db");
    let db = Database::open(&db_path)?;

    let now = Utc::now();
    let item = CatalogItem {
        id: "movie-dry".into(),
        kind: MediaKind::Movie,
        title: "Dry Movie".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: dir.path().to_owned(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    let path = dir.path().join("dry.mkv");
    fs::write(&path, b"dry-run-bytes")?;
    let metadata = fs::metadata(&path)?;
    let file = MediaFileEntry::discovered("movie-dry", path, &metadata);
    db.register_discovered_media(&[item], vec![file.clone()])
        .await?;

    insert_running_job(
        &db,
        "job-dry",
        "movie-dry",
        &file.id,
        "boot-1#claim-1",
        true,
    )
    .await?;

    let info = MediaInfoSummary {
        probe_source: "ffprobe".into(),
        ..Default::default()
    };

    let blank_job_err = db
        .save_verified_mediainfo_fenced(
            &file.id,
            &info,
            "fp-blank",
            "   ",
            "boot-1#claim-1",
            || false,
        )
        .await
        .unwrap_err();
    assert!(matches!(blank_job_err, MonarrError::Policy(_)));

    let blank_owner_err = db
        .save_verified_mediainfo_fenced(&file.id, &info, "fp-blank", "job-dry", "", || false)
        .await
        .unwrap_err();
    assert!(matches!(blank_owner_err, MonarrError::Policy(_)));

    let dry_run_err = db
        .save_verified_mediainfo_fenced(
            &file.id,
            &info,
            "fp-dry",
            "job-dry",
            "boot-1#claim-1",
            || false,
        )
        .await
        .unwrap_err();
    assert!(matches!(dry_run_err, MonarrError::Policy(_)));

    drop(db);
    let reopened = Database::open(&db_path)?;
    assert_eq!(read_mediainfo_details(&reopened, &file.id).await?, None);

    Ok(())
}
