use super::{ReaderHttpConfig, ReaderHttpTransport, ReaderTransportScope};
use crate::domains::reader_delivery::{
    ReaderDelivery, ReaderDeliveryOutcome, ReaderDeliveryRequest, ReaderDeliveryTransport,
    ReaderProduct, ReaderReadback, ReaderTarget,
};
use crate::domains::reader_observation::ReaderExpectation;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::{CatalogItem, MediaKind, MonarrError, MonarrEvent, Result, SecretString};
use monarr_db::{Database, MediaFileEntry, ReaderDeliveryAction};
use serde::Deserialize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_SCAN_POLL_ATTEMPTS: usize = 20;
const SCAN_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
struct RealReaderCase {
    product: String,
    port: u16,
    library: String,
    item: String,
    kind: String,
    series: Option<String>,
    page_count: Option<u32>,
    saved_page: Option<u32>,
    duration_ms: Option<u64>,
    progress_ms: Option<u64>,
}

struct ParsedReaderCase {
    product: ReaderProduct,
    port: u16,
    kind: MediaKind,
    kind_label: String,
    item_id: String,
    expectation: ReaderExpectation,
    wrong_expectation: ReaderExpectation,
}

fn is_canonical_id(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

fn load_case_from_env() -> Result<(ParsedReaderCase, SecretString)> {
    let raw_case = std::env::var("MONARR_TEST_READER_CASE").map_err(|_| {
        MonarrError::Config("MONARR_TEST_READER_CASE environment variable is required".into())
    })?;
    let case: RealReaderCase = serde_json::from_str(&raw_case)
        .map_err(|_| MonarrError::Config("MONARR_TEST_READER_CASE must be valid JSON".into()))?;

    let raw_key = std::env::var("MONARR_TEST_READER_KEY").map_err(|_| {
        MonarrError::Config("MONARR_TEST_READER_KEY environment variable is required".into())
    })?;
    if raw_key.trim().is_empty() {
        return Err(MonarrError::Config(
            "MONARR_TEST_READER_KEY must not be empty".into(),
        ));
    }
    let key = SecretString::new(raw_key);

    if case.port <= 1024 {
        return Err(MonarrError::Policy(
            "MONARR_TEST_READER_CASE port must be > 1024".into(),
        ));
    }
    if !is_canonical_id(&case.library) || !is_canonical_id(&case.item) {
        return Err(MonarrError::Config(
            "MONARR_TEST_READER_CASE library and item must be canonical non-blank identifiers"
                .into(),
        ));
    }

    let (kind, kind_label) = match case.kind.as_str() {
        "comic" => (MediaKind::Comic, "comic".to_string()),
        "manga" => (MediaKind::Manga, "manga".to_string()),
        "audiobook" => (MediaKind::Audiobook, "audiobook".to_string()),
        _ => {
            return Err(MonarrError::Config(
                "MONARR_TEST_READER_CASE kind must be 'comic', 'manga', or 'audiobook'".into(),
            ));
        }
    };

    let (product, expectation, wrong_expectation) = match case.product.as_str() {
        "komga" => {
            if !matches!(kind, MediaKind::Comic | MediaKind::Manga) {
                return Err(MonarrError::Config(
                    "komga case requires kind 'comic' or 'manga'".into(),
                ));
            }
            let series = case
                .series
                .ok_or_else(|| MonarrError::Config("komga case requires series".into()))?;
            if !is_canonical_id(&series) {
                return Err(MonarrError::Config(
                    "komga series must be a canonical non-blank identifier".into(),
                ));
            }
            let page_count = case
                .page_count
                .ok_or_else(|| MonarrError::Config("komga case requires page_count".into()))?;
            let saved_page = case
                .saved_page
                .ok_or_else(|| MonarrError::Config("komga case requires saved_page".into()))?;
            if page_count == 0 || saved_page == 0 || saved_page > page_count {
                return Err(MonarrError::Config(
                    "komga case requires 0 < saved_page <= page_count".into(),
                ));
            }
            let wrong_page = if saved_page > 1 {
                saved_page - 1
            } else if page_count > 1 {
                saved_page + 1
            } else {
                2
            };
            let wrong_page_count = if saved_page == 1 && page_count == 1 {
                2
            } else {
                page_count
            };
            (
                ReaderProduct::Komga,
                ReaderExpectation::Komga {
                    library: case.library.clone(),
                    series: series.clone(),
                    book: case.item.clone(),
                    page_count,
                    saved_page,
                },
                ReaderExpectation::Komga {
                    library: case.library,
                    series,
                    book: case.item.clone(),
                    page_count: wrong_page_count,
                    saved_page: wrong_page,
                },
            )
        }
        "audiobookshelf" => {
            if kind != MediaKind::Audiobook {
                return Err(MonarrError::Config(
                    "audiobookshelf case requires kind 'audiobook'".into(),
                ));
            }
            let duration_ms = case.duration_ms.ok_or_else(|| {
                MonarrError::Config("audiobookshelf case requires duration_ms".into())
            })?;
            let progress_ms = case.progress_ms.ok_or_else(|| {
                MonarrError::Config("audiobookshelf case requires progress_ms".into())
            })?;
            if duration_ms == 0 || progress_ms > duration_ms {
                return Err(MonarrError::Config(
                    "audiobookshelf case requires duration_ms > 0 and progress_ms <= duration_ms"
                        .into(),
                ));
            }
            let wrong_progress = if progress_ms > 0 {
                progress_ms - 1
            } else if duration_ms > 1 {
                progress_ms + 1
            } else {
                2
            };
            let wrong_duration = if progress_ms == 0 && duration_ms <= 1 {
                2
            } else {
                duration_ms
            };
            (
                ReaderProduct::Audiobookshelf,
                ReaderExpectation::Audiobookshelf {
                    library: case.library.clone(),
                    item: case.item.clone(),
                    duration_ms,
                    progress_ms,
                },
                ReaderExpectation::Audiobookshelf {
                    library: case.library,
                    item: case.item.clone(),
                    duration_ms: wrong_duration,
                    progress_ms: wrong_progress,
                },
            )
        }
        _ => {
            return Err(MonarrError::Config(
                "MONARR_TEST_READER_CASE product must be 'komga' or 'audiobookshelf'".into(),
            ));
        }
    };

    Ok((
        ParsedReaderCase {
            product,
            port: case.port,
            kind,
            kind_label,
            item_id: case.item,
            expectation,
            wrong_expectation,
        },
        key,
    ))
}

fn build_transport(
    case: &ParsedReaderCase,
    key: SecretString,
    pinned_identity: &str,
    allow_library_scan: bool,
) -> Result<ReaderHttpTransport> {
    let base_url = format!("http://127.0.0.1:{}", case.port);
    let config = match case.product {
        ReaderProduct::Komga => ReaderHttpConfig::komga(
            "real-reader-test",
            "komga-fixture",
            base_url,
            key,
            ReaderTransportScope::LoopbackFixture,
        ),
        ReaderProduct::Audiobookshelf => ReaderHttpConfig::audiobookshelf(
            "real-reader-test",
            "abs-fixture",
            base_url,
            key,
            ReaderTransportScope::LoopbackFixture,
        ),
        ReaderProduct::Calibre => {
            return Err(MonarrError::Policy(
                "calibre is separate and not supported by reader_http transport".into(),
            ));
        }
    }
    .with_library_scan_opt_in(allow_library_scan)
    .with_pinned_identity(pinned_identity);

    ReaderHttpTransport::new(config)
}

struct DropRefreshReplyTransport {
    inner: ReaderHttpTransport,
    drop_next_reply: AtomicBool,
    refresh_post_count: Arc<AtomicUsize>,
}

impl DropRefreshReplyTransport {
    fn new(
        inner: ReaderHttpTransport,
        drop_next_reply: bool,
        refresh_post_count: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            inner,
            drop_next_reply: AtomicBool::new(drop_next_reply),
            refresh_post_count,
        }
    }
}

#[async_trait]
impl ReaderDeliveryTransport for DropRefreshReplyTransport {
    fn authorize_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.inner.authorize_delivery(target, expectation)
    }

    fn authorize_readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.inner.authorize_readback(target, expectation)
    }

    async fn refresh(&self, target: &ReaderTarget, expectation: &ReaderExpectation) -> Result<()> {
        self.inner.refresh(target, expectation).await?;
        self.refresh_post_count.fetch_add(1, Ordering::SeqCst);
        if self.drop_next_reply.swap(false, Ordering::SeqCst) {
            return Err(MonarrError::Network(
                "simulated lost refresh reply after server acceptance".into(),
            ));
        }
        Ok(())
    }

    async fn readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<ReaderReadback> {
        self.inner.readback(target, expectation).await
    }
}

async fn seed_committed_media_for_kind(
    db: &Database,
    root: &Path,
    kind: MediaKind,
    item_id: &str,
    filename: &str,
) -> Result<(String, [u8; 32])> {
    let now = Utc::now();
    let item = CatalogItem {
        id: item_id.into(),
        kind,
        title: "Synthetic Reader Publication".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.to_owned(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await?;

    let file_path = root.join(filename);
    std::fs::write(&file_path, b"synthetic-reader-test-payload")?;
    let meta = std::fs::metadata(&file_path)?;
    let file = MediaFileEntry::discovered(&item.id, file_path, &meta);
    let media_file_id = db.insert_media_file(&file).await?;
    let rev = Database::capture_media_revision(&file).await?;
    let rev_bytes = hex::decode(rev.sha256())
        .map_err(|e| MonarrError::Internal(format!("invalid revision hex: {e}")))?;
    let revision: [u8; 32] = rev_bytes
        .try_into()
        .map_err(|_| MonarrError::Internal("revision digest must be 32 bytes".into()))?;

    let fid = media_file_id.clone();
    db.with_conn(move |conn| Database::reserve_import_effect(conn, &fid))
        .await?;
    let event = MonarrEvent::FileImported {
        catalog_item_id: item.id,
        kind: item.kind,
        source_path: root.join("downloads").join(filename),
        dest_path: file.path,
        hardlinked: false,
        media_file_id: Some(media_file_id.clone()),
        is_upgrade: false,
        quality_label: None,
        release_group: None,
        custom_format_score: None,
        season: None,
        episode: None,
        at: file.imported_at,
    };
    db.record_import_event(&event).await?;
    if !db
        .finish_import_effect(&media_file_id, "done", None)
        .await?
    {
        return Err(MonarrError::Internal(
            "failed to finalize synthetic import effect".into(),
        ));
    }

    Ok((media_file_id, revision))
}

async fn table_row_count(db: &Database, table: &str) -> Result<i64> {
    let query = match table {
        "reader_deliveries" => "SELECT COUNT(*) FROM reader_deliveries",
        "catalog_items" => "SELECT COUNT(*) FROM catalog_items",
        "media_files" => "SELECT COUNT(*) FROM media_files",
        _ => {
            return Err(MonarrError::Internal(
                "unsupported table count query".into(),
            ));
        }
    };
    db.with_conn(move |conn| {
        conn.query_row(query, [], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

#[tokio::test]
#[ignore = "opt-in real reader integration test; requires MONARR_TEST_READER_CASE and MONARR_TEST_READER_KEY"]
async fn real_reader_lost_refresh_reply_and_read_only_restart() -> Result<()> {
    let (case, key) = load_case_from_env()?;
    let pinned_identity = format!("reader:{}:{}", case.product.as_str(), case.item_id);
    let instance = match case.product {
        ReaderProduct::Komga => "komga-fixture",
        ReaderProduct::Audiobookshelf => "abs-fixture",
        ReaderProduct::Calibre => {
            return Err(MonarrError::Policy(
                "calibre is separate and not supported".into(),
            ));
        }
    };
    let filename = match case.kind {
        MediaKind::Audiobook => "synthetic.m4b",
        _ => "synthetic.cbz",
    };

    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("real_reader.db");
    let db = Database::open(&db_path)?;
    let (media_file_id, revision) = seed_committed_media_for_kind(
        &db,
        dir.path(),
        case.kind,
        &format!("real-reader-{}", case.item_id),
        filename,
    )
    .await?;

    let target = ReaderTarget::from_expectation(
        "real-reader-test",
        instance,
        Some(case.kind_label.clone()),
        &pinned_identity,
        &case.expectation,
    );
    let target_digest = target.digest();

    let real_req = ReaderDeliveryRequest {
        media_file_id: media_file_id.clone(),
        revision: Some(revision),
        target: target.clone(),
        expectation: case.expectation.clone(),
    };
    let wrong_req = ReaderDeliveryRequest {
        media_file_id: media_file_id.clone(),
        revision: Some(revision),
        target,
        expectation: case.wrong_expectation.clone(),
    };
    assert_eq!(wrong_req.target.digest(), target_digest);

    let refresh_post_count = Arc::new(AtomicUsize::new(0));

    // 1. Real refresh POST succeeds on the server, then the reply is dropped once via error,
    // leaving the SQLite receipt claimed/unconfirmed.
    let write_transport = DropRefreshReplyTransport::new(
        build_transport(&case, key.clone(), &pinned_identity, true)?,
        true,
        Arc::clone(&refresh_post_count),
    );
    let write_delivery = ReaderDelivery::new(db, write_transport);
    let err = write_delivery
        .deliver(&real_req)
        .await
        .expect_err("lost refresh reply must fail delivery before confirmation");
    assert!(matches!(err, MonarrError::Network(_)));
    assert_eq!(refresh_post_count.load(Ordering::SeqCst), 1);
    drop(write_delivery);

    // 2. Drop DB and reopen with scan opt-out; wrong expected progress must return ReadbackMismatch
    // without issuing another refresh write.
    let db = Database::open(&db_path)?;
    assert_eq!(
        db.reader_delivery_status(&media_file_id, target_digest, revision)
            .await?,
        Some(ReaderDeliveryAction::ReadBack)
    );
    let read_only_transport = DropRefreshReplyTransport::new(
        build_transport(&case, key.clone(), &pinned_identity, false)?,
        false,
        Arc::clone(&refresh_post_count),
    );
    let read_only_delivery = ReaderDelivery::new(db, read_only_transport);
    let mismatch = read_only_delivery.deliver(&wrong_req).await?;
    assert_eq!(mismatch, ReaderDeliveryOutcome::ReadbackMismatch);
    assert_eq!(refresh_post_count.load(Ordering::SeqCst), 1);

    // 3. Read real primary/progress and recover the exact edition and position,
    // polling boundedly only if the fixture is still finishing its scan.
    let mut confirmed = false;
    for attempt in 0..MAX_SCAN_POLL_ATTEMPTS {
        match read_only_delivery.deliver(&real_req).await {
            Ok(ReaderDeliveryOutcome::Confirmed) => {
                confirmed = true;
                break;
            }
            Ok(ReaderDeliveryOutcome::ReadbackMismatch) | Err(MonarrError::Network(_))
                if attempt + 1 < MAX_SCAN_POLL_ATTEMPTS =>
            {
                tokio::time::sleep(SCAN_POLL_INTERVAL).await;
            }
            Ok(other) => {
                return Err(MonarrError::Internal(format!(
                    "unexpected delivery outcome during read-only recovery: {other:?}"
                )));
            }
            Err(e) => return Err(e),
        }
    }
    assert!(confirmed, "real reader did not confirm within poll budget");
    assert_eq!(refresh_post_count.load(Ordering::SeqCst), 1);

    let readback = read_only_delivery
        .transport()
        .readback(&real_req.target, &real_req.expectation)
        .await?;
    assert!(real_req
        .expectation
        .matches_readback(&readback.primary, readback.progress.as_ref()));
    assert_eq!(
        real_req.target.edition.as_deref(),
        Some(case.kind_label.as_str())
    );
    drop(read_only_delivery);

    // 4. Reopen DB again in read-only mode: confirmed receipt succeeds with zero extra refreshes
    // and no extra DB rows.
    let db = Database::open(&db_path)?;
    assert_eq!(table_row_count(&db, "reader_deliveries").await?, 1);
    assert_eq!(table_row_count(&db, "catalog_items").await?, 1);
    assert_eq!(table_row_count(&db, "media_files").await?, 1);
    assert_eq!(
        db.reader_delivery_status(&media_file_id, target_digest, revision)
            .await?,
        Some(ReaderDeliveryAction::Confirmed)
    );

    let final_transport = DropRefreshReplyTransport::new(
        build_transport(&case, key, &pinned_identity, false)?,
        false,
        Arc::clone(&refresh_post_count),
    );
    let final_outcome = ReaderDelivery::new(db, final_transport)
        .deliver(&real_req)
        .await?;
    assert_eq!(final_outcome, ReaderDeliveryOutcome::Confirmed);
    assert_eq!(refresh_post_count.load(Ordering::SeqCst), 1);

    Ok(())
}
