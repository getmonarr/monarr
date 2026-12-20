//! Optional, explicitly invoked reader delivery using async transport injection.
//!
//! Performs no background activity, no full-library scans, and zero remote or
//! user actions on construction.

use async_trait::async_trait;
use monarr_core::{MonarrError, Result};
use monarr_db::{Database, ReaderDeliveryAction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::reader_observation::{is_canonical_identifier, ReaderExpectation};

const TARGET_DIGEST_DOMAIN: &[u8] = b"monarr.reader_delivery.target.v1";

/// Supported external reader products.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderProduct {
    Komga,
    Audiobookshelf,
    Calibre,
}

impl ReaderProduct {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Komga => "komga",
            Self::Audiobookshelf => "audiobookshelf",
            Self::Calibre => "calibre",
        }
    }
}

impl From<&ReaderExpectation> for ReaderProduct {
    fn from(expectation: &ReaderExpectation) -> Self {
        match expectation {
            ReaderExpectation::Komga { .. } => Self::Komga,
            ReaderExpectation::Audiobookshelf { .. } => Self::Audiobookshelf,
            ReaderExpectation::Calibre { .. } => Self::Calibre,
        }
    }
}

/// Stable destination descriptor used to derive the reader delivery target digest.
///
/// Excludes volatile reading progress, local filesystem paths, and credentials.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReaderTarget {
    pub principal: String,
    pub instance: String,
    pub product: ReaderProduct,
    pub edition: Option<String>,
    pub remote_item: String,
    pub identity: String,
}

impl std::fmt::Debug for ReaderTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaderTarget")
            .field("product", &self.product)
            .field("has_complete_identity", &self.has_complete_identity())
            .finish_non_exhaustive()
    }
}

impl ReaderTarget {
    /// Build a stable target from explicit destination metadata and the non-volatile
    /// identity fields of a [`ReaderExpectation`].
    pub fn from_expectation(
        principal: impl Into<String>,
        instance: impl Into<String>,
        edition: Option<String>,
        identity: impl Into<String>,
        expectation: &ReaderExpectation,
    ) -> Self {
        Self {
            principal: principal.into(),
            instance: instance.into(),
            product: ReaderProduct::from(expectation),
            edition,
            remote_item: stable_remote_item(expectation),
            identity: identity.into(),
        }
    }

    pub fn has_complete_identity(&self) -> bool {
        is_canonical_identifier(&self.principal)
            && is_canonical_identifier(&self.instance)
            && self.edition.as_deref().is_none_or(is_canonical_identifier)
            && is_canonical_identifier(&self.remote_item)
            && is_canonical_identifier(&self.identity)
    }

    fn matches_expectation(&self, expectation: &ReaderExpectation) -> bool {
        self.product == ReaderProduct::from(expectation)
            && self.remote_item == stable_remote_item(expectation)
    }

    /// Derive a collision-free SHA-256 digest over the stable target fields.
    pub fn digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(TARGET_DIGEST_DOMAIN);
        update_len_prefixed(&mut hasher, self.principal.trim().as_bytes());
        update_len_prefixed(&mut hasher, self.instance.trim().as_bytes());
        update_len_prefixed(&mut hasher, self.product.as_str().as_bytes());
        match self
            .edition
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(edition) => {
                hasher.update([1u8]);
                update_len_prefixed(&mut hasher, edition.as_bytes());
            }
            None => hasher.update([0u8]),
        }
        update_len_prefixed(&mut hasher, self.remote_item.trim().as_bytes());
        update_len_prefixed(&mut hasher, self.identity.trim().as_bytes());
        hasher.finalize().into()
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn stable_remote_item(expectation: &ReaderExpectation) -> String {
    match expectation {
        ReaderExpectation::Komga {
            library,
            series,
            book,
            ..
        } => serde_json::json!([library, series, book]).to_string(),
        ReaderExpectation::Audiobookshelf { library, item, .. } => {
            serde_json::json!([library, item]).to_string()
        }
        ReaderExpectation::Calibre {
            book_id,
            identifier_key,
            identifier_value,
            format,
        } => serde_json::json!([book_id, identifier_key, identifier_value, format]).to_string(),
    }
}

/// Raw readback payload returned by a client-owned reader transport.
#[derive(Clone, PartialEq)]
pub struct ReaderReadback {
    pub primary: serde_json::Value,
    pub progress: Option<serde_json::Value>,
}

impl std::fmt::Debug for ReaderReadback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaderReadback")
            .field("has_progress", &self.progress.is_some())
            .finish_non_exhaustive()
    }
}

/// Client-owned transport boundary for triggering a refresh and reading back state.
#[async_trait]
pub trait ReaderDeliveryTransport: Send + Sync {
    /// Synchronously authorize delivery for the exact target and expectation
    /// before claiming a durable receipt.
    fn authorize_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()>;

    /// Synchronously authorize read-only recovery (`ReadBack` / `Confirmed`)
    /// for an existing claim when scan refresh is disabled.
    fn authorize_readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.authorize_delivery(target, expectation)
    }

    async fn refresh(&self, target: &ReaderTarget, expectation: &ReaderExpectation) -> Result<()>;

    async fn readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<ReaderReadback>;
}

/// Reason a reader delivery is held before contacting the remote reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderHoldReason {
    UnknownIdentity,
    UnknownRevision,
}

/// Result of an explicit reader delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderDeliveryOutcome {
    Held(ReaderHoldReason),
    ReadbackMismatch,
    Confirmed,
}

/// Explicit single-item reader delivery request.
#[derive(Clone)]
pub struct ReaderDeliveryRequest {
    pub media_file_id: String,
    pub revision: Option<[u8; 32]>,
    pub target: ReaderTarget,
    pub expectation: ReaderExpectation,
}

/// Explicitly invoked reader delivery coordinator backed by persistent DB receipts.
#[derive(Clone)]
pub struct ReaderDelivery<T> {
    db: Database,
    transport: T,
}

impl<T> ReaderDelivery<T> {
    /// Construct a delivery handle with zero remote, DB, or background activity.
    pub fn new(db: Database, transport: T) -> Self {
        Self { db, transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: ReaderDeliveryTransport> ReaderDelivery<T> {
    /// Claim or resume delivery for one media file revision and verify readback.
    pub async fn deliver(&self, request: &ReaderDeliveryRequest) -> Result<ReaderDeliveryOutcome> {
        if !is_canonical_identifier(&request.media_file_id)
            || !request.target.has_complete_identity()
            || !request.expectation.is_valid()
            || !request.target.matches_expectation(&request.expectation)
        {
            return Ok(ReaderDeliveryOutcome::Held(
                ReaderHoldReason::UnknownIdentity,
            ));
        }
        let Some(revision) = request.revision.filter(|r| *r != [0u8; 32]) else {
            return Ok(ReaderDeliveryOutcome::Held(
                ReaderHoldReason::UnknownRevision,
            ));
        };

        let target_digest = request.target.digest();
        let action = match self
            .transport
            .authorize_delivery(&request.target, &request.expectation)
        {
            Ok(()) => {
                self.db
                    .claim_reader_delivery(&request.media_file_id, target_digest, revision)
                    .await?
            }
            Err(write_err) => {
                self.transport
                    .authorize_readback(&request.target, &request.expectation)?;
                match self
                    .db
                    .reader_delivery_status(&request.media_file_id, target_digest, revision)
                    .await?
                {
                    Some(
                        action @ (ReaderDeliveryAction::ReadBack | ReaderDeliveryAction::Confirmed),
                    ) => action,
                    Some(ReaderDeliveryAction::SendOnce) | None => return Err(write_err),
                }
            }
        };

        match action {
            ReaderDeliveryAction::Confirmed => Ok(ReaderDeliveryOutcome::Confirmed),
            ReaderDeliveryAction::SendOnce => {
                self.transport
                    .refresh(&request.target, &request.expectation)
                    .await?;
                self.verify_and_confirm(request, target_digest, revision)
                    .await
            }
            ReaderDeliveryAction::ReadBack => {
                self.verify_and_confirm(request, target_digest, revision)
                    .await
            }
        }
    }

    async fn verify_and_confirm(
        &self,
        request: &ReaderDeliveryRequest,
        target_digest: [u8; 32],
        revision: [u8; 32],
    ) -> Result<ReaderDeliveryOutcome> {
        let mut last_err = None;
        let mut readback = None;
        for attempt in 0..3u32 {
            match self
                .transport
                .readback(&request.target, &request.expectation)
                .await
            {
                Ok(rb) => {
                    readback = Some(rb);
                    break;
                }
                Err(err @ MonarrError::NotFound(_)) if attempt < 2 => {
                    // Async reader scans (Komga / Audiobookshelf) may briefly 404 right after POST .../scan.
                    last_err = Some(err);
                    tokio::time::sleep(std::time::Duration::from_millis(
                        100 * u64::from(attempt + 1),
                    ))
                    .await;
                }
                Err(err) => return Err(err),
            }
        }
        let readback = match readback {
            Some(rb) => rb,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    MonarrError::NotFound("reader readback unavailable".into())
                }))
            }
        };
        if !request
            .expectation
            .matches_readback(&readback.primary, readback.progress.as_ref())
        {
            return Ok(ReaderDeliveryOutcome::ReadbackMismatch);
        }
        self.db
            .confirm_reader_delivery(&request.media_file_id, target_digest, revision)
            .await?;
        Ok(ReaderDeliveryOutcome::Confirmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind, MonarrError, MonarrEvent};
    use monarr_db::MediaFileEntry;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct FakeTransport {
        authorize_calls: AtomicUsize,
        authorize_readback_calls: AtomicUsize,
        refresh_calls: AtomicUsize,
        readback_calls: AtomicUsize,
        authorize_results: Mutex<VecDeque<Result<()>>>,
        authorize_readback_results: Mutex<VecDeque<Result<()>>>,
        refresh_results: Mutex<VecDeque<Result<()>>>,
        readback_results: Mutex<VecDeque<Result<ReaderReadback>>>,
    }

    impl FakeTransport {
        fn new(
            refresh_results: Vec<Result<()>>,
            readback_results: Vec<Result<ReaderReadback>>,
        ) -> Self {
            Self {
                authorize_calls: AtomicUsize::new(0),
                authorize_readback_calls: AtomicUsize::new(0),
                refresh_calls: AtomicUsize::new(0),
                readback_calls: AtomicUsize::new(0),
                authorize_results: Mutex::new(VecDeque::new()),
                authorize_readback_results: Mutex::new(VecDeque::new()),
                refresh_results: Mutex::new(refresh_results.into()),
                readback_results: Mutex::new(readback_results.into()),
            }
        }

        fn with_authorize_results(mut self, authorize_results: Vec<Result<()>>) -> Self {
            self.authorize_results = Mutex::new(authorize_results.into());
            self
        }

        fn with_authorize_readback_results(
            mut self,
            authorize_readback_results: Vec<Result<()>>,
        ) -> Self {
            self.authorize_readback_results = Mutex::new(authorize_readback_results.into());
            self
        }
    }

    #[async_trait]
    impl ReaderDeliveryTransport for FakeTransport {
        fn authorize_delivery(
            &self,
            _target: &ReaderTarget,
            _expectation: &ReaderExpectation,
        ) -> Result<()> {
            self.authorize_calls.fetch_add(1, Ordering::SeqCst);
            self.authorize_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        fn authorize_readback(
            &self,
            _target: &ReaderTarget,
            _expectation: &ReaderExpectation,
        ) -> Result<()> {
            self.authorize_readback_calls.fetch_add(1, Ordering::SeqCst);
            self.authorize_readback_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(MonarrError::Policy("readback denied".into())))
        }

        async fn refresh(
            &self,
            _target: &ReaderTarget,
            _expectation: &ReaderExpectation,
        ) -> Result<()> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            self.refresh_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        async fn readback(
            &self,
            _target: &ReaderTarget,
            _expectation: &ReaderExpectation,
        ) -> Result<ReaderReadback> {
            self.readback_calls.fetch_add(1, Ordering::SeqCst);
            self.readback_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Ok(ReaderReadback {
                        primary: serde_json::json!({}),
                        progress: None,
                    })
                })
        }
    }

    fn komga_expectation(saved_page: u32) -> ReaderExpectation {
        ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-1".into(),
            page_count: 100,
            saved_page,
        }
    }

    #[test]
    fn target_digest_is_stable_across_progress_and_distinct_by_identity() {
        let k1 = komga_expectation(1);
        let k2 = komga_expectation(42);
        let t1 = ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:1", &k1);
        let t2 = ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:1", &k2);
        assert_eq!(t1.digest(), t2.digest());

        let abs1 = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-9".into(),
            duration_ms: 600_000,
            progress_ms: 0,
        };
        let abs2 = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-9".into(),
            duration_ms: 600_000,
            progress_ms: 120_000,
        };
        assert_eq!(
            ReaderTarget::from_expectation("user-a", "abs-main", None, "asin:1", &abs1).digest(),
            ReaderTarget::from_expectation("user-a", "abs-main", None, "asin:1", &abs2).digest()
        );

        let t_other = ReaderTarget::from_expectation("user-b", "komga-main", None, "isbn:1", &k1);
        assert_ne!(t1.digest(), t_other.digest());
    }

    #[tokio::test]
    async fn holds_for_unknown_identity_or_revision_without_transport_calls() -> Result<()> {
        let db = Database::open_in_memory()?;
        let transport = FakeTransport::new(vec![], vec![]);
        let delivery = ReaderDelivery::new(db, transport);

        assert_eq!(delivery.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            delivery.transport().readback_calls.load(Ordering::SeqCst),
            0
        );

        let exp = komga_expectation(5);
        let valid_target =
            ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:1", &exp);

        let missing_id = ReaderDeliveryRequest {
            media_file_id: "   ".into(),
            revision: Some([7u8; 32]),
            target: valid_target.clone(),
            expectation: exp.clone(),
        };
        assert_eq!(
            delivery.deliver(&missing_id).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        let missing_identity = ReaderDeliveryRequest {
            media_file_id: "mf-1".into(),
            revision: Some([7u8; 32]),
            target: ReaderTarget::from_expectation("user-a", "komga-main", None, "", &exp),
            expectation: exp.clone(),
        };
        assert_eq!(
            delivery.deliver(&missing_identity).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        let missing_rev = ReaderDeliveryRequest {
            media_file_id: "mf-1".into(),
            revision: None,
            target: valid_target.clone(),
            expectation: exp.clone(),
        };
        assert_eq!(
            delivery.deliver(&missing_rev).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownRevision)
        );

        let zero_rev = ReaderDeliveryRequest {
            media_file_id: "mf-1".into(),
            revision: Some([0u8; 32]),
            target: valid_target,
            expectation: exp,
        };
        assert_eq!(
            delivery.deliver(&zero_rev).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownRevision)
        );

        assert_eq!(delivery.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            delivery.transport().readback_calls.load(Ordering::SeqCst),
            0
        );
        Ok(())
    }

    async fn publish_committed_book(
        db: &Database,
        root: &Path,
        item_id: &str,
    ) -> Result<(String, [u8; 32])> {
        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.into(),
            kind: MediaKind::Book,
            title: "Book".into(),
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

        let book_path = root.join("book.epub");
        fs::write(&book_path, b"epub-payload")?;
        let meta = fs::metadata(&book_path)?;
        let file = MediaFileEntry::discovered(&item.id, book_path, &meta);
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
            source_path: root.join("downloads").join("book.epub"),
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
        assert!(
            db.finish_import_effect(&media_file_id, "done", None)
                .await?
        );

        Ok((media_file_id, revision))
    }

    #[tokio::test]
    async fn fresh_receipt_lost_ack_and_reopen_readback_never_reissues_refresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("reader.db");
        let db = Database::open(&db_path)?;

        let (media_file_id, revision) = publish_committed_book(&db, dir.path(), "book-1").await?;

        let exp = komga_expectation(3);
        let req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("epub".into()),
                "isbn:123",
                &exp,
            ),
            expectation: exp,
        };

        let first = ReaderDelivery::new(
            db,
            FakeTransport::new(
                vec![Err(MonarrError::Network("lost acknowledgement".into()))],
                vec![],
            ),
        );
        let err = first.deliver(&req).await.unwrap_err();
        assert!(matches!(err, MonarrError::Network(_)));
        assert_eq!(first.transport().refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.transport().readback_calls.load(Ordering::SeqCst), 0);
        drop(first);

        let reopened = Database::open(&db_path)?;
        let second = ReaderDelivery::new(
            reopened,
            FakeTransport::new(
                vec![],
                vec![Ok(ReaderReadback {
                    primary: serde_json::json!({}),
                    progress: None,
                })],
            ),
        );
        assert_eq!(
            second.deliver(&req).await?,
            ReaderDeliveryOutcome::ReadbackMismatch
        );
        assert_eq!(second.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(second.transport().readback_calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_delivery_persists_and_skips_repeat_transport_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let (media_file_id, revision) = publish_committed_book(&db, dir.path(), "book-2").await?;

        let exp = komga_expectation(3);
        let req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("epub".into()),
                "isbn:123",
                &exp,
            ),
            expectation: exp,
        };

        let delivery = ReaderDelivery::new(
            db,
            FakeTransport::new(
                vec![Ok(())],
                vec![Ok(ReaderReadback {
                    primary: serde_json::json!({
                        "id": "book-1",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 100 },
                        "readProgress": { "page": 3, "completed": false }
                    }),
                    progress: None,
                })],
            ),
        );

        assert_eq!(
            delivery.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(delivery.transport().refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            delivery.transport().readback_calls.load(Ordering::SeqCst),
            1
        );

        assert_eq!(
            delivery.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(delivery.transport().refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            delivery.transport().readback_calls.load(Ordering::SeqCst),
            1
        );
        Ok(())
    }

    async fn count_reader_delivery_receipts(db: &Database) -> Result<i64> {
        db.with_conn(|conn| {
            conn.query_row("SELECT COUNT(*) FROM reader_deliveries", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    #[tokio::test]
    async fn rejects_mismatched_target_and_expectation_before_db_or_transport() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("mismatch.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            publish_committed_book(&db, dir.path(), "book-mismatch").await?;

        let exp_a = komga_expectation(5);
        let target_a =
            ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:1", &exp_a);
        let exp_b = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-2".into(),
            page_count: 100,
            saved_page: 5,
        };
        let abs_exp = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-9".into(),
            duration_ms: 600_000,
            progress_ms: 10_000,
        };

        let delivery = ReaderDelivery::new(db, FakeTransport::new(vec![], vec![]));

        let same_product_mismatch = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target: target_a.clone(),
            expectation: exp_b,
        };
        assert_eq!(
            delivery.deliver(&same_product_mismatch).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        let cross_product_mismatch = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target: target_a,
            expectation: abs_exp,
        };
        assert_eq!(
            delivery.deliver(&cross_product_mismatch).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        assert_eq!(delivery.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            delivery.transport().readback_calls.load(Ordering::SeqCst),
            0
        );
        drop(delivery);

        let reopened = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&reopened).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn denied_authorization_does_not_strand_receipt_before_authorized_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("auth_guard.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            publish_committed_book(&db, dir.path(), "book-auth").await?;

        let exp = komga_expectation(3);
        let req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("epub".into()),
                "isbn:auth-1",
                &exp,
            ),
            expectation: exp,
        };

        let denied = ReaderDelivery::new(
            db,
            FakeTransport::new(vec![], vec![])
                .with_authorize_results(vec![Err(MonarrError::Policy("scan denied".into()))]),
        );
        let err = denied.deliver(&req).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(denied.transport().authorize_calls.load(Ordering::SeqCst), 1);
        assert_eq!(denied.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(denied.transport().readback_calls.load(Ordering::SeqCst), 0);
        drop(denied);

        let reopened = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&reopened).await?, 0);

        let authorized = ReaderDelivery::new(
            reopened,
            FakeTransport::new(
                vec![Ok(())],
                vec![Ok(ReaderReadback {
                    primary: serde_json::json!({
                        "id": "book-1",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 100 },
                        "readProgress": { "page": 3, "completed": false }
                    }),
                    progress: None,
                })],
            ),
        );
        assert_eq!(
            authorized.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(
            authorized
                .transport()
                .authorize_calls
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(
            authorized.transport().refresh_calls.load(Ordering::SeqCst),
            1
        );
        assert_eq!(
            authorized.transport().readback_calls.load(Ordering::SeqCst),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_malformed_or_uncanonical_expectation_before_db_or_transport() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("malformed.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            publish_committed_book(&db, dir.path(), "book-malformed").await?;

        let delivery = ReaderDelivery::new(db, FakeTransport::new(vec![], vec![]));

        let uncanonical_exp = ReaderExpectation::Komga {
            library: " lib-1 ".into(),
            series: "series-1".into(),
            book: "book-1".into(),
            page_count: 100,
            saved_page: 5,
        };
        let uncanonical_req = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                None,
                "isbn:1",
                &uncanonical_exp,
            ),
            expectation: uncanonical_exp,
        };
        assert_eq!(
            delivery.deliver(&uncanonical_req).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        let impossible_pages = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-1".into(),
            page_count: 100,
            saved_page: 101,
        };
        let impossible_pages_req = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                None,
                "isbn:1",
                &impossible_pages,
            ),
            expectation: impossible_pages,
        };
        assert_eq!(
            delivery.deliver(&impossible_pages_req).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        let impossible_abs = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-9".into(),
            duration_ms: 0,
            progress_ms: 0,
        };
        let impossible_abs_req = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "abs-main",
                None,
                "asin:1",
                &impossible_abs,
            ),
            expectation: impossible_abs,
        };
        assert_eq!(
            delivery.deliver(&impossible_abs_req).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        let valid_exp = komga_expectation(5);
        let uncanonical_media_id_req = ReaderDeliveryRequest {
            media_file_id: format!(" {media_file_id} "),
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                None,
                "isbn:1",
                &valid_exp,
            ),
            expectation: valid_exp,
        };
        assert_eq!(
            delivery.deliver(&uncanonical_media_id_req).await?,
            ReaderDeliveryOutcome::Held(ReaderHoldReason::UnknownIdentity)
        );

        assert_eq!(delivery.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            delivery.transport().readback_calls.load(Ordering::SeqCst),
            0
        );
        drop(delivery);

        let reopened = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&reopened).await?, 0);
        Ok(())
    }

    #[test]
    fn debug_formatting_omits_sensitive_target_and_readback_fields() {
        let exp = komga_expectation(3);
        let target = ReaderTarget::from_expectation(
            "secret-user",
            "https://reader.internal",
            Some("secret-edition".into()),
            "isbn:secret-999",
            &exp,
        );
        let target_dbg = format!("{target:?}");
        assert!(!target_dbg.contains("secret-user"));
        assert!(!target_dbg.contains("reader.internal"));
        assert!(!target_dbg.contains("secret-edition"));
        assert!(!target_dbg.contains("secret-999"));
        assert!(!target_dbg.contains("book-1"));

        let readback = ReaderReadback {
            primary: serde_json::json!({ "secretField": "sensitive-value" }),
            progress: Some(serde_json::json!({ "token": "secret-token" })),
        };
        let readback_dbg = format!("{readback:?}");
        assert!(!readback_dbg.contains("sensitive-value"));
        assert!(!readback_dbg.contains("secret-token"));
    }

    #[tokio::test]
    async fn read_only_recovery_confirms_existing_claim_and_blocks_fresh_or_stale_identity(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("ro_recovery.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            publish_committed_book(&db, dir.path(), "book-ro-rec").await?;

        let exp = komga_expectation(7);
        let req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("epub".into()),
                "isbn:ro-rec",
                &exp,
            ),
            expectation: exp,
        };

        let fresh_ro = ReaderDelivery::new(
            db,
            FakeTransport::new(vec![], vec![])
                .with_authorize_results(vec![Err(MonarrError::Policy("scan opt-in off".into()))])
                .with_authorize_readback_results(vec![Ok(())]),
        );
        let err = fresh_ro.deliver(&req).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(fresh_ro.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            fresh_ro.transport().readback_calls.load(Ordering::SeqCst),
            0
        );
        drop(fresh_ro);

        let reopened = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&reopened).await?, 0);

        let first = ReaderDelivery::new(
            reopened,
            FakeTransport::new(vec![Err(MonarrError::Network("lost ack".into()))], vec![]),
        );
        assert!(matches!(
            first.deliver(&req).await.unwrap_err(),
            MonarrError::Network(_)
        ));
        assert_eq!(first.transport().refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.transport().readback_calls.load(Ordering::SeqCst), 0);
        drop(first);

        let reopened = Database::open(&db_path)?;
        let stale_identity = ReaderDelivery::new(
            reopened,
            FakeTransport::new(vec![], vec![])
                .with_authorize_results(vec![Err(MonarrError::Policy("scan opt-in off".into()))])
                .with_authorize_readback_results(vec![Err(MonarrError::Policy(
                    "stale identity".into(),
                ))]),
        );
        assert!(matches!(
            stale_identity.deliver(&req).await.unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert_eq!(
            stale_identity
                .transport()
                .refresh_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            stale_identity
                .transport()
                .readback_calls
                .load(Ordering::SeqCst),
            0
        );
        drop(stale_identity);

        let reopened = Database::open(&db_path)?;
        let ro_recover = ReaderDelivery::new(
            reopened,
            FakeTransport::new(
                vec![],
                vec![Ok(ReaderReadback {
                    primary: serde_json::json!({
                        "id": "book-1",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 100 },
                        "readProgress": { "page": 7, "completed": false }
                    }),
                    progress: None,
                })],
            )
            .with_authorize_results(vec![Err(MonarrError::Policy("scan opt-in off".into()))])
            .with_authorize_readback_results(vec![Ok(())]),
        );
        assert_eq!(
            ro_recover.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(
            ro_recover.transport().refresh_calls.load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            ro_recover.transport().readback_calls.load(Ordering::SeqCst),
            1
        );
        drop(ro_recover);

        let reopened = Database::open(&db_path)?;
        let ro_confirmed = ReaderDelivery::new(
            reopened,
            FakeTransport::new(vec![], vec![])
                .with_authorize_results(vec![Err(MonarrError::Policy("scan opt-in off".into()))])
                .with_authorize_readback_results(vec![Ok(())]),
        );
        assert_eq!(
            ro_confirmed.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(
            ro_confirmed
                .transport()
                .refresh_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            ro_confirmed
                .transport()
                .readback_calls
                .load(Ordering::SeqCst),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn read_only_status_returns_original_denied_error_on_none_and_rejects_mismatched_revision(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("ro_status_none.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            publish_committed_book(&db, dir.path(), "book-ro-status").await?;

        let exp = komga_expectation(7);
        let req = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("epub".into()),
                "isbn:ro-status",
                &exp,
            ),
            expectation: exp.clone(),
        };

        let denied = ReaderDelivery::new(
            db,
            FakeTransport::new(vec![], vec![])
                .with_authorize_results(vec![Err(MonarrError::Policy("scan opt-in off".into()))])
                .with_authorize_readback_results(vec![Ok(())]),
        );
        match denied.deliver(&req).await.unwrap_err() {
            MonarrError::Policy(msg) => assert_eq!(msg, "scan opt-in off"),
            other => panic!("expected Policy error, got {other:?}"),
        }
        assert_eq!(denied.transport().refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(denied.transport().readback_calls.load(Ordering::SeqCst), 0);
        drop(denied);

        let reopened = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&reopened).await?, 0);

        let first = ReaderDelivery::new(
            reopened,
            FakeTransport::new(vec![Err(MonarrError::Network("lost ack".into()))], vec![]),
        );
        assert!(matches!(
            first.deliver(&req).await.unwrap_err(),
            MonarrError::Network(_)
        ));
        drop(first);

        let reopened = Database::open(&db_path)?;
        let wrong_rev_req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some([9u8; 32]),
            target: req.target,
            expectation: exp,
        };
        let ro_wrong_rev = ReaderDelivery::new(
            reopened,
            FakeTransport::new(vec![], vec![])
                .with_authorize_results(vec![Err(MonarrError::Policy("scan opt-in off".into()))])
                .with_authorize_readback_results(vec![Ok(())]),
        );
        assert!(matches!(
            ro_wrong_rev.deliver(&wrong_rev_req).await.unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert_eq!(
            ro_wrong_rev
                .transport()
                .refresh_calls
                .load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            ro_wrong_rev
                .transport()
                .readback_calls
                .load(Ordering::SeqCst),
            0
        );
        Ok(())
    }
}
