pub mod auth;
mod availability;
#[cfg(test)]
mod availability_tests;
pub mod compat_state;
pub mod issues;
pub mod legacy_import;
mod reservation;
#[cfg(test)]
mod reservation_tests;
mod suggestions;
mod watchlist;

pub use auth::{
    AuthService, CreateInviteInput, CreateUserInput, ExternalAuthProvider, ExternalIdentityBinding,
    ExternalIdentityInput, IssuedPasswordReset, IssuedSession, PasswordHasher,
    Pbkdf2PasswordHasher, Permission, PermissionFlags, PlexUserLinkInput, RedeemInviteInput,
    SeerrUserRecord, SessionConfig, SessionRecord, UpdateUserInput, UserInviteRecord,
    UserInviteRedemptionRecord, UserRole,
};
pub use compat_state::{
    parse_seerr_media_status_code, CollectionBlocklistEntry, OverrideRule, OverrideRuleInput,
    RequestEditMetadata, SeerrBlocklistEntry, SeerrBlocklistInput, SeerrMediaState,
    UserMainSettings, UserWatchlistEntry, UserWatchlistInput,
};
pub use issues::{
    AddIssueCommentInput, IssueListFilter, IssueStatus, IssueType, IssuesService, MediaIssueDetail,
    ReportIssueInput,
};
pub use legacy_import::{
    LegacySeerrImportBatch, LegacySeerrImportReport, LegacySeerrRequest, LegacySeerrSource,
    LegacySeerrUser,
};

use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::RequestsModuleConfig;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, LifecycleCoordinator, MediaIssueComment,
    MediaIssueRecord, MediaKind, MediaRequestRecord, Module, ModuleId, MonarrError, MonarrEvent,
    Result,
};
use monarr_db::rusqlite::{params, Connection, OptionalExtension};
use monarr_db::Database;
use reservation::{Principal, QuotaRule, ReservationPlan, Reserved, Settlement, SlotRule};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

/// Canonical lifecycle states for `media_requests.status` and `media_requests.media_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    #[default]
    Pending,
    Approved,
    Declined,
    Processing,
    PartiallyAvailable,
    Available,
    Failed,
}

impl RequestStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Declined => "declined",
            Self::Processing => "processing",
            Self::PartiallyAvailable => "partially_available",
            Self::Available => "available",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "declined" => Some(Self::Declined),
            "processing" => Some(Self::Processing),
            "partially_available" | "partially-available" => Some(Self::PartiallyAvailable),
            "available" => Some(Self::Available),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitRequestInput {
    pub kind: MediaKind,
    pub title: String,
    pub external_id: Option<String>,
    pub requested_by: String,
}

/// Selected by the authenticated caller, independently of the stored requester label.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LabeledRequestQuota {
    Weekly,
    AdminExempt,
}

/// Rich multi-user request payload supporting TMDB/TVDB IDs, season-level TV requests, and 4K slots.
#[derive(Debug, Clone, Deserialize)]
pub struct SubmitRichRequestInput {
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub external_id: Option<String>,
    pub season_numbers: Option<Vec<i32>>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    #[serde(default)]
    pub is_4k: bool,
    pub note: Option<String>,
    pub poster_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApproveRequestOptions {
    /// Request version the moderator reviewed, if supplied by the client.
    pub expected_revision: Option<DateTime<Utc>>,
    /// Stable account identity supplied by the authenticated transport.
    pub moderator_user_id: Option<String>,
    pub approved_by: Option<String>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    #[serde(default)]
    pub override_exclusion: bool,
}

/// Optimistic CAS patch for modifying a pending request before moderation.
#[derive(Debug, Clone)]
pub struct EditRequestInput {
    pub expected_revision: DateTime<Utc>,
    pub editor_user_id: Option<String>,
    pub is_privileged_editor: bool,
    pub season_numbers: Option<Option<Vec<i32>>>,
    pub is_4k: Option<bool>,
    pub quality_profile: Option<Option<String>>,
    pub root_path: Option<Option<String>>,
    pub note: Option<Option<String>>,
}

/// Result of cancelling/deleting a request while preserving jobs shared with sibling requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRequestOutcome {
    pub deleted: bool,
    pub preserved_shared_jobs: Vec<String>,
    pub releasable_jobs: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RequestListFilter {
    pub status: Option<String>,
    pub kind: Option<MediaKind>,
    pub user_id: Option<String>,
    pub is_4k: Option<bool>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserQuotaStatus {
    pub movie_used: usize,
    pub movie_limit: Option<u32>,
    pub movie_days: u32,
    pub movie_remaining: Option<u32>,
    pub tv_used: usize,
    pub tv_limit: Option<u32>,
    pub tv_days: u32,
    pub tv_remaining: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSummary {
    pub requests: Vec<MediaRequestRecord>,
    pub pending_count: usize,
    pub approved_count: usize,
    pub available_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AvailabilityReconcileReport {
    pub checked: usize,
    pub transitioned_available: usize,
    pub transitioned_partial: usize,
    pub transitioned_processing: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionRequestOutcome {
    pub catalog_item_id: String,
    pub blocked_by_exclusion: bool,
    pub message: Option<String>,
}

#[async_trait]
pub trait RequestCatalogProvisioner: Send + Sync {
    async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String>;

    /// Rich provisioning hook supporting exclusion enforcement, 4K profile/root overrides,
    /// and season-level TV provisioning. Defaults to `provision_request`.
    async fn provision_rich_request(
        &self,
        req: &MediaRequestRecord,
        _override_exclusion: bool,
    ) -> Result<ProvisionRequestOutcome> {
        let id = self.provision_request(req).await?;
        Ok(ProvisionRequestOutcome {
            catalog_item_id: id,
            blocked_by_exclusion: false,
            message: None,
        })
    }
}

/// Multi-user media request portal (Seerr / Overseerr / Jellyseerr).
/// Enforces sliding-window per-user TV/Movie quotas, 4K slots, additive season requests,
/// role-based auto-approval, issue tracking, and live Plex/catalog availability reconciliation.
#[derive(Clone)]
pub struct RequestsEngine {
    cfg: Arc<RwLock<RequestsModuleConfig>>,
    db: Database,
    events: EventBus,
    prov: Option<Arc<dyn RequestCatalogProvisioner>>,
}

impl RequestsEngine {
    pub fn new(cfg: RequestsModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            prov: None,
        }
    }

    pub fn with_provisioner(mut self, prov: Arc<dyn RequestCatalogProvisioner>) -> Self {
        self.prov = Some(prov);
        self
    }

    pub fn update_config(&self, cfg: RequestsModuleConfig) {
        if let Ok(mut guard) = self.cfg.write() {
            *guard = cfg;
        }
    }

    fn current_cfg(&self) -> RequestsModuleConfig {
        self.cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn issues(&self) -> IssuesService {
        IssuesService::new(self.db.clone(), self.events.clone())
    }

    pub async fn list_requests(&self) -> Result<Vec<MediaRequestRecord>> {
        list_full_media_requests(&self.db, &RequestListFilter::default()).await
    }

    pub async fn compat_request_snapshot(&self) -> Result<Vec<MediaRequestRecord>> {
        compat_request_snapshot(&self.db).await
    }

    pub async fn compat_user_request_snapshot(
        &self,
        user_id: &str,
    ) -> Result<Vec<MediaRequestRecord>> {
        compat_user_request_snapshot(&self.db, user_id).await
    }

    pub async fn list_requests_filtered(
        &self,
        filter: RequestListFilter,
    ) -> Result<Vec<MediaRequestRecord>> {
        list_full_media_requests(&self.db, &filter).await
    }

    pub async fn get_request(&self, request_id: &str) -> Result<Option<MediaRequestRecord>> {
        get_full_media_request(&self.db, request_id).await
    }

    /// Legacy request submission entry point (preserved for existing callers and tests).
    pub async fn submit_request(&self, input: SubmitRequestInput) -> Result<MediaRequestRecord> {
        self.submit_labeled_request(
            &input.requested_by,
            SubmitRichRequestInput {
                kind: input.kind,
                title: input.title,
                external_id: input.external_id,
                year: None,
                tmdb_id: None,
                tvdb_id: None,
                season_numbers: None,
                quality_profile: None,
                root_path: None,
                is_4k: false,
                note: None,
                poster_url: None,
            },
        )
        .await
    }

    async fn provision_reserved(&self, rec: &MediaRequestRecord) -> Result<MediaRequestRecord> {
        let (settled, _) = self.provision_reserved_with_override(rec, false).await?;
        Ok(settled)
    }

    async fn provision_reserved_with_override(
        &self,
        rec: &MediaRequestRecord,
        override_exclusion: bool,
    ) -> Result<(MediaRequestRecord, bool)> {
        reservation::claim_dispatch(&self.db, rec, override_exclusion).await?;
        let outcome = self
            .provision_request_with_outcome(rec, override_exclusion)
            .await?;
        let blocked = outcome.blocked_by_exclusion;
        let result = if blocked {
            Settlement::Blocked {
                note: outcome.message.or_else(|| {
                    Some("Blocked by import exclusion; admin override required".to_string())
                }),
                expected_updated_at: rec.updated_at.to_rfc3339(),
                expected_catalog_item_id: rec.catalog_item_id.clone(),
            }
        } else {
            self.sync_provisioned_catalog_metadata(&outcome.catalog_item_id, rec)
                .await?;
            reservation::record_provision_receipt(&self.db, rec, &outcome.catalog_item_id).await?;
            Settlement::Linked {
                catalog_item_id: outcome.catalog_item_id,
                expected_updated_at: rec.updated_at.to_rfc3339(),
                expected_catalog_item_id: rec.catalog_item_id.clone(),
            }
        };
        let settled = reservation::settle(&self.db, &rec.id, result).await?;
        Ok((settled, blocked))
    }

    /// Preserve discovery metadata for token-only installations without assigning
    /// a synthetic account or bypassing the legacy quota and approval policy.
    pub async fn submit_labeled_request(
        &self,
        requested_by: &str,
        input: SubmitRichRequestInput,
    ) -> Result<MediaRequestRecord> {
        self.submit_labeled_request_keyed(requested_by, input, None)
            .await
    }

    pub async fn submit_labeled_request_keyed(
        &self,
        requested_by: &str,
        input: SubmitRichRequestInput,
        key: Option<&str>,
    ) -> Result<MediaRequestRecord> {
        self.submit_labeled_request_with_quota(
            requested_by,
            input,
            key,
            LabeledRequestQuota::Weekly,
        )
        .await
    }

    pub async fn submit_labeled_request_with_quota(
        &self,
        requested_by: &str,
        input: SubmitRichRequestInput,
        key: Option<&str>,
        quota_policy: LabeledRequestQuota,
    ) -> Result<MediaRequestRecord> {
        input.kind.ensure_public_catalog()?;
        let cfg = self.current_cfg();
        let title = input.title.trim();
        if title.is_empty() {
            return Err(MonarrError::Parse("request title cannot be empty".into()));
        }
        let user_label = if requested_by.trim().is_empty() {
            "anonymous".to_string()
        } else {
            requested_by.trim().to_string()
        };

        let principal = Principal::Label(user_label.clone());
        let key = reservation::validate_key(key)?;
        let fingerprint = reservation::fingerprint(&input);
        if let Some(record) =
            reservation::replay(&self.db, &principal, key.as_deref(), &fingerprint).await?
        {
            return Ok(record);
        }

        let limit = cfg.default_weekly_quota;
        let label = user_label.clone();
        let quota = (quota_policy == LabeledRequestQuota::Weekly).then(|| QuotaRule {
            kind: None,
            since: Utc::now() - ChronoDuration::days(7),
            limit: limit as usize,
            exhausted: Box::new(move |_| {
                format!("user '{label}' reached weekly request quota ({limit})")
            }),
        });

        let ext_norm = input
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tmdb_id = input
            .tmdb_id
            .or_else(|| parse_tmdb_id_from_external(ext_norm, input.kind));
        let tvdb_id = input
            .tvdb_id
            .or_else(|| parse_tvdb_id_from_external(ext_norm));
        let existing_item = self
            .find_matching_catalog_item(input.kind, title, input.year, tmdb_id, tvdb_id, ext_norm)
            .await?;

        let now = Utc::now();
        let requested_seasons = normalize_requested_seasons(input.kind, input.season_numbers)?;
        let availability = if let Some(item) = &existing_item {
            Some(
                evaluate_catalog_availability(
                    &self.db,
                    &item.id,
                    input.kind,
                    requested_seasons.as_deref(),
                    input.is_4k,
                )
                .await?,
            )
        } else {
            None
        };
        let base_auto = cfg.auto_approve_default
            || (input.kind == MediaKind::Movie && cfg.auto_approve_movies)
            || (input.kind == MediaKind::Tv && cfg.auto_approve_tv);
        // A catalog match is evidence of availability, never an approval.
        // Labeled callers have no user-level 4K permission override.
        let auto_approve = base_auto && (!input.is_4k || cfg.auto_approve_4k);
        let availability = availability.filter(|_| auto_approve);
        let is_already_available = availability
            .as_ref()
            .is_some_and(|e| e.status == "available");

        let (initial_status, initial_media_status) = if is_already_available {
            ("available".to_string(), "available".to_string())
        } else if auto_approve {
            ("approved".to_string(), "processing".to_string())
        } else {
            ("pending".to_string(), "pending".to_string())
        };

        let rec = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: input.kind,
            title: title.to_string(),
            external_id: input.external_id,
            requested_by: user_label.clone(),
            status: initial_status,
            catalog_item_id: existing_item.map(|c| c.id),
            created_at: now,
            updated_at: now,
            user_id: None,
            tmdb_id,
            tvdb_id,
            season_numbers: requested_seasons,
            seasons_available: availability
                .as_ref()
                .map(|e| e.seasons_available.clone())
                .unwrap_or_default(),
            quality_profile: None,
            root_path: None,
            is_4k: input.is_4k,
            note: None,
            approved_by: auto_approve.then(|| "auto".to_string()),
            declined_reason: None,
            media_status: initial_media_status,
            plex_rating_key: availability.and_then(|e| e.plex_rating_key),
            poster_url: input.poster_url,
            year: input.year,
        };

        let provision = rec.status == "approved"
            && (rec.catalog_item_id.is_none()
                || ((rec.kind == MediaKind::Tv || rec.is_4k) && self.prov.is_some()));
        let rec = match reservation::reserve(
            &self.db,
            ReservationPlan {
                principal,
                key,
                fingerprint,
                quota,
                slot: SlotRule::Labeled,
                slot_tmdb_id: input.tmdb_id,
                record: rec,
                provision,
            },
        )
        .await?
        {
            Reserved::Replay(existing) => return Ok(existing),
            Reserved::New(record) if provision => self.provision_reserved(&record).await?,
            Reserved::New(record) => record,
        };
        self.events.publish(MonarrEvent::MediaRequested {
            request_id: rec.id.clone(),
            kind: rec.kind,
            title: rec.title.clone(),
            requested_by: user_label,
            at: now,
        });
        Ok(rec)
    }

    /// Authenticated multi-user request submission enforcing per-user sliding-window quotas,
    /// RBAC permissions, 4K slot permissions, additive TV season requests, and exclusion downgrade.
    pub async fn submit_user_request(
        &self,
        user: &SeerrUserRecord,
        input: SubmitRichRequestInput,
    ) -> Result<MediaRequestRecord> {
        self.submit_user_request_keyed(user, input, None).await
    }

    pub async fn submit_user_request_keyed(
        &self,
        user: &SeerrUserRecord,
        input: SubmitRichRequestInput,
        key: Option<&str>,
    ) -> Result<MediaRequestRecord> {
        self.submit_user_request_inner(user, input, key, None).await
    }

    /// Submit a request on behalf of a trusted-admin-selected `plex_watchlist` user,
    /// enforcing idempotency, quotas, permissions, anti-duplicate, approvals, and
    /// transactional re-verification of both the user account and the import list/item.
    pub async fn submit_watchlist_request(
        &self,
        user: &SeerrUserRecord,
        list_id: &str,
        list_updated_at: DateTime<Utc>,
        input: SubmitRichRequestInput,
    ) -> Result<MediaRequestRecord> {
        let list_id = watchlist::validate_list_id(list_id)?;
        let validated = watchlist::validate_watchlist_input(&input)?;
        let watchlist_principal = reservation::WatchlistPrincipal {
            list_id,
            list_updated_at,
            kind: validated.kind,
            scheme: validated.scheme,
            external_id: validated.external_id,
        };
        self.submit_user_request_inner(
            user,
            input,
            Some(&validated.idempotency_key),
            Some(watchlist_principal),
        )
        .await
    }

    /// Submit a native media request triggered by a Seerr user's watchlist entry
    /// when watchlist auto-request sync is enabled, enforcing quotas, blocklist,
    /// override rules, and auto-approve rules idempotently.
    pub async fn submit_seerr_watchlist_auto_request(
        &self,
        user: &SeerrUserRecord,
        item: &UserWatchlistEntry,
    ) -> Result<MediaRequestRecord> {
        let kind = MediaKind::parse(&item.media_type)
            .filter(|k| matches!(k, MediaKind::Movie | MediaKind::Tv))
            .ok_or_else(|| {
                MonarrError::Parse("watchlist auto-request requires movie or tv media".into())
            })?;
        let idem_key = format!(
            "seerr-watchlist:{}:{}:{}",
            user.id,
            kind.as_str(),
            item.tmdb_id
        );
        let input = SubmitRichRequestInput {
            kind,
            title: item.title.clone(),
            year: None,
            tmdb_id: Some(item.tmdb_id),
            tvdb_id: None,
            external_id: Some(format!("tmdb:{}", item.tmdb_id)),
            season_numbers: None,
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: Some("watchlist auto-request".to_string()),
            poster_url: None,
        };
        self.submit_user_request_inner(user, input, Some(&idem_key), None)
            .await
    }

    async fn submit_user_request_inner(
        &self,
        user: &SeerrUserRecord,
        input: SubmitRichRequestInput,
        key: Option<&str>,
        watchlist: Option<reservation::WatchlistPrincipal>,
    ) -> Result<MediaRequestRecord> {
        input.kind.ensure_public_catalog()?;
        let cfg = self.current_cfg();
        if !user.enabled {
            return Err(MonarrError::Policy("user account is disabled".into()));
        }
        if !user.can_request(input.is_4k) {
            return Err(MonarrError::Policy(if input.is_4k {
                "4K requests are not enabled for this account".into()
            } else {
                "account does not have permission to submit requests".into()
            }));
        }

        let title = input.title.trim();
        if title.is_empty() {
            return Err(MonarrError::Parse("request title cannot be empty".into()));
        }
        validate_request_override_scope(
            user.is_admin() || user.can_manage_requests(),
            input.quality_profile.as_deref(),
            input.root_path.as_deref(),
        )?;

        let principal = Principal::User {
            id: user.id.clone(),
            updated_at: user.updated_at,
            watchlist,
        };
        let key = reservation::validate_key(key)?;
        let fingerprint = reservation::fingerprint(&input);
        if let Some(record) =
            reservation::replay(&self.db, &principal, key.as_deref(), &fingerprint).await?
        {
            return Ok(record);
        }

        let quota = if user.is_admin() {
            None
        } else {
            let (limit, days, category) = match input.kind {
                MediaKind::Movie => (
                    user.movie_quota_limit
                        .unwrap_or(cfg.default_movie_weekly_quota),
                    user.movie_quota_days.max(1),
                    "movie",
                ),
                MediaKind::Tv => (
                    user.tv_quota_limit.unwrap_or(cfg.default_tv_weekly_quota),
                    user.tv_quota_days.max(1),
                    "TV",
                ),
                _ => (cfg.default_weekly_quota, 7, "weekly"),
            };
            Some(QuotaRule {
                kind: Some(input.kind),
                since: monarr_core::utc_days_ago(Utc::now(), u64::from(days)),
                limit: limit as usize,
                exhausted: Box::new(move |used| {
                    format!("{category} request quota reached ({used}/{limit} in {days} days)")
                }),
            })
        };

        let external_id = input
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| input.tmdb_id.map(|id| format!("tmdb:{id}")))
            .or_else(|| input.tvdb_id.map(|id| format!("tvdb:{id}")));

        let tmdb_id = input
            .tmdb_id
            .or_else(|| parse_tmdb_id_from_external(external_id.as_deref(), input.kind));
        let tvdb_id = input
            .tvdb_id
            .or_else(|| parse_tvdb_id_from_external(external_id.as_deref()));

        if !user.is_admin() {
            if let Some(tid) = tmdb_id {
                if self.is_media_blocklisted(input.kind, tid).await? {
                    return Err(MonarrError::Policy("requested media is blocklisted".into()));
                }
            }
        }

        let existing_catalog = self
            .find_matching_catalog_item(
                input.kind,
                title,
                input.year,
                tmdb_id,
                tvdb_id,
                external_id.as_deref(),
            )
            .await?;

        let requested_seasons = normalize_requested_seasons(input.kind, input.season_numbers)?;
        let availability = if let Some(cat) = &existing_catalog {
            Some(
                evaluate_catalog_availability(
                    &self.db,
                    &cat.id,
                    input.kind,
                    requested_seasons.as_deref(),
                    input.is_4k,
                )
                .await?,
            )
        } else {
            None
        };
        let slot = if input.kind == MediaKind::Tv {
            SlotRule::UserTv {
                library_seasons: availability
                    .map(|a| a.seasons_available)
                    .unwrap_or_default(),
            }
        } else {
            SlotRule::UserSingle {
                library_title: existing_catalog
                    .as_ref()
                    .filter(|_| availability.is_some_and(|a| a.status == "available"))
                    .map(|cat| cat.title.clone()),
            }
        };

        // Determine auto-approval based on user role, bitflags, and module config.
        let base_auto = user.is_admin()
            || user.permissions.contains(Permission::AutoApprove)
            || match input.kind {
                MediaKind::Movie => {
                    user.auto_approve_movies || cfg.auto_approve_movies || cfg.auto_approve_default
                }
                MediaKind::Tv => {
                    user.auto_approve_tv || cfg.auto_approve_tv || cfg.auto_approve_default
                }
                _ => cfg.auto_approve_default,
            };
        let auto_approve = if input.is_4k {
            base_auto
                && (user.is_admin()
                    || user.auto_approve_4k
                    || cfg.auto_approve_4k
                    || user.permissions.contains(Permission::AutoApprove4k))
        } else {
            base_auto
        };

        let (cat_lang, cat_genres, cat_keywords) =
            extract_override_metadata(existing_catalog.as_ref().map(|c| &c.metadata_json));
        let matched_override = self
            .match_override_rule(
                Some(&user.id),
                input.kind,
                cat_lang.as_deref(),
                &cat_genres,
                &cat_keywords,
            )
            .await?;
        let override_profile = matched_override
            .as_ref()
            .and_then(|r| r.profile_id)
            .map(|pid| format!("profile:{pid}"));
        let override_root = matched_override
            .as_ref()
            .and_then(|r| r.root_folder.clone());
        let override_server_id = matched_override.as_ref().and_then(|r| match input.kind {
            MediaKind::Movie => r.radarr_service_id,
            MediaKind::Tv => r.sonarr_service_id,
            _ => None,
        });
        let override_tags = matched_override.as_ref().and_then(|r| r.tags.clone());
        let override_profile_id = matched_override.as_ref().and_then(|r| r.profile_id);

        let resolved_profile = input
            .quality_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or(override_profile)
            .or_else(|| match (input.kind, input.is_4k) {
                (MediaKind::Movie, true) => cfg.default_4k_movie_profile.clone(),
                (MediaKind::Tv, true) => cfg.default_4k_tv_profile.clone(),
                (MediaKind::Movie, false) => Some(cfg.default_movie_profile.clone()),
                (MediaKind::Tv, false) => Some(cfg.default_tv_profile.clone()),
                _ => None,
            });
        let resolved_root = input
            .root_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or(override_root)
            .or_else(|| match (input.kind, input.is_4k) {
                (MediaKind::Movie, true) => cfg
                    .default_4k_movie_root
                    .as_ref()
                    .map(|p| p.display().to_string()),
                (MediaKind::Tv, true) => cfg
                    .default_4k_tv_root
                    .as_ref()
                    .map(|p| p.display().to_string()),
                _ => None,
            });

        let now = Utc::now();
        let rec = MediaRequestRecord {
            id: Uuid::new_v4().to_string(),
            kind: input.kind,
            title: title.to_string(),
            external_id,
            requested_by: user.username.clone(),
            status: if auto_approve {
                "approved".to_string()
            } else {
                "pending".to_string()
            },
            catalog_item_id: existing_catalog.map(|c| c.id),
            created_at: now,
            updated_at: now,
            user_id: Some(user.id.clone()),
            tmdb_id,
            tvdb_id,
            season_numbers: requested_seasons,
            seasons_available: Vec::new(),
            quality_profile: resolved_profile,
            root_path: resolved_root,
            is_4k: input.is_4k,
            note: input
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            approved_by: if auto_approve {
                Some("auto".to_string())
            } else {
                None
            },
            declined_reason: None,
            media_status: if auto_approve {
                "processing".to_string()
            } else {
                "pending".to_string()
            },
            plex_rating_key: None,
            poster_url: input.poster_url,
            year: input.year,
        };

        let provision = auto_approve;
        let rec = match reservation::reserve(
            &self.db,
            ReservationPlan {
                principal,
                key,
                fingerprint,
                quota,
                slot,
                slot_tmdb_id: tmdb_id,
                record: rec,
                provision,
            },
        )
        .await?
        {
            Reserved::Replay(existing) => return Ok(existing),
            Reserved::New(record) => {
                if override_server_id.is_some()
                    || override_tags.is_some()
                    || override_profile_id.is_some()
                {
                    self.set_request_edit_metadata_full(
                        &record.id,
                        override_server_id,
                        override_tags,
                        override_profile_id,
                    )
                    .await?;
                }
                if provision {
                    self.provision_reserved(&record).await?
                } else {
                    record
                }
            }
        };
        self.events.publish(MonarrEvent::MediaRequested {
            request_id: rec.id.clone(),
            kind: rec.kind,
            title: rec.title.clone(),
            requested_by: rec.requested_by.clone(),
            at: now,
        });
        if rec.status == "approved" {
            self.events.publish(MonarrEvent::MediaRequestUpdated {
                request_id: rec.id.clone(),
                kind: rec.kind,
                title: rec.title.clone(),
                status: "approved".to_string(),
                requested_by: rec.requested_by.clone(),
                actor: rec.approved_by.clone(),
                reason: None,
                at: now,
            });
        }
        Ok(rec)
    }

    /// Compute effective limits without doing per-user usage queries for the admin list.
    pub fn effective_quota_limits(&self, user: &SeerrUserRecord) -> (Option<u32>, Option<u32>) {
        let cfg = self.current_cfg();
        let movie_limit = if user.is_admin() {
            None
        } else {
            Some(
                user.movie_quota_limit
                    .unwrap_or(cfg.default_movie_weekly_quota),
            )
        };
        let tv_limit = if user.is_admin() {
            None
        } else {
            Some(user.tv_quota_limit.unwrap_or(cfg.default_tv_weekly_quota))
        };
        (movie_limit, tv_limit)
    }

    pub async fn get_user_quota_status(&self, user: &SeerrUserRecord) -> Result<UserQuotaStatus> {
        let (movie_limit, tv_limit) = self.effective_quota_limits(user);
        let movie_days = user.movie_quota_days.max(1);
        let tv_days = user.tv_quota_days.max(1);
        let movie_since = monarr_core::utc_days_ago(Utc::now(), u64::from(movie_days));
        let tv_since = monarr_core::utc_days_ago(Utc::now(), u64::from(tv_days));

        let movie_used =
            count_user_requests_for_kind_since(&self.db, &user.id, MediaKind::Movie, movie_since)
                .await?;
        let tv_used =
            count_user_requests_for_kind_since(&self.db, &user.id, MediaKind::Tv, tv_since).await?;

        Ok(UserQuotaStatus {
            movie_used,
            movie_limit,
            movie_days,
            movie_remaining: movie_limit
                .map(|lim| lim.saturating_sub(u32::try_from(movie_used).unwrap_or(u32::MAX))),
            tv_used,
            tv_limit,
            tv_days,
            tv_remaining: tv_limit
                .map(|lim| lim.saturating_sub(u32::try_from(tv_used).unwrap_or(u32::MAX))),
        })
    }

    pub async fn approve_request(&self, request_id: &str) -> Result<MediaRequestRecord> {
        self.approve_request_with_options(request_id, ApproveRequestOptions::default())
            .await
    }

    pub async fn approve_request_with_options(
        &self,
        request_id: &str,
        mut opts: ApproveRequestOptions,
    ) -> Result<MediaRequestRecord> {
        validate_request_override_scope(
            true,
            opts.quality_profile.as_deref(),
            opts.root_path.as_deref(),
        )?;
        type OverrideMetaFill = (Option<i64>, Option<Vec<i64>>, Option<i64>);
        let mut pending_meta_fill: Option<OverrideMetaFill> = None;
        if opts.quality_profile.is_none() || opts.root_path.is_none() {
            if let Some(existing) = self.get_request(request_id).await? {
                let cat_meta = if let Some(cid) = existing.catalog_item_id.as_deref() {
                    self.db
                        .get_catalog_item(cid)
                        .await?
                        .map(|c| c.metadata_json)
                } else {
                    None
                };
                let (cat_lang, cat_genres, cat_keywords) =
                    extract_override_metadata(cat_meta.as_ref());
                if let Some(rule) = self
                    .match_override_rule(
                        existing.user_id.as_deref(),
                        existing.kind,
                        cat_lang.as_deref(),
                        &cat_genres,
                        &cat_keywords,
                    )
                    .await?
                {
                    if opts.quality_profile.is_none() && existing.quality_profile.is_none() {
                        if let Some(pid) = rule.profile_id {
                            opts.quality_profile = Some(format!("profile:{pid}"));
                        }
                    }
                    if opts.root_path.is_none() && existing.root_path.is_none() {
                        if let Some(ref rf) = rule.root_folder {
                            opts.root_path = Some(rf.clone());
                        }
                    }
                    let prev_meta = self.get_request_edit_metadata(&existing.id).await?;
                    let rule_server_id = match existing.kind {
                        MediaKind::Movie => rule.radarr_service_id,
                        MediaKind::Tv => rule.sonarr_service_id,
                        _ => None,
                    };
                    let fill_server_id = if prev_meta.as_ref().and_then(|m| m.server_id).is_none() {
                        rule_server_id
                    } else {
                        None
                    };
                    let fill_tags = if prev_meta.as_ref().and_then(|m| m.tags.as_ref()).is_none() {
                        rule.tags.clone()
                    } else {
                        None
                    };
                    let fill_profile_id = if prev_meta.as_ref().and_then(|m| m.profile_id).is_none()
                        && existing.quality_profile.is_none()
                    {
                        rule.profile_id
                    } else {
                        None
                    };
                    if fill_server_id.is_some() || fill_tags.is_some() || fill_profile_id.is_some()
                    {
                        pending_meta_fill = Some((fill_server_id, fill_tags, fill_profile_id));
                    }
                }
            }
        }
        let override_exclusion = opts.override_exclusion;
        let approval =
            reservation::approve(&self.db, request_id, opts, self.prov.is_some()).await?;
        if let Some((fill_server_id, fill_tags, fill_profile_id)) = pending_meta_fill {
            let _ = self
                .set_request_edit_metadata_full(
                    &approval.record.id,
                    fill_server_id,
                    fill_tags,
                    fill_profile_id,
                )
                .await;
        }
        let rec = if approval.provision {
            let (settled, blocked) = self
                .provision_reserved_with_override(&approval.record, override_exclusion)
                .await?;
            if blocked {
                return Err(MonarrError::Policy(settled.note.unwrap_or_else(|| {
                    "blocked by import exclusion; pass override_exclusion=true to approve".into()
                })));
            }
            settled
        } else {
            approval.record
        };

        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: rec.id.clone(),
            kind: rec.kind,
            title: rec.title.clone(),
            status: "approved".to_string(),
            requested_by: rec.requested_by.clone(),
            actor: rec.approved_by.clone(),
            reason: None,
            at: rec.updated_at,
        });
        Ok(rec)
    }

    pub async fn decline_request(&self, request_id: &str) -> Result<MediaRequestRecord> {
        self.decline_request_with_reason(request_id, None, None)
            .await
    }

    pub async fn decline_request_with_reason(
        &self,
        request_id: &str,
        actor: Option<&str>,
        reason: Option<&str>,
    ) -> Result<MediaRequestRecord> {
        let req = reservation::decline(&self.db, request_id, reason).await?;

        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: req.id.clone(),
            kind: req.kind,
            title: req.title.clone(),
            status: "declined".to_string(),
            requested_by: req.requested_by.clone(),
            actor: actor.map(ToOwned::to_owned),
            reason: req.declined_reason.clone(),
            at: req.updated_at,
        });
        Ok(req)
    }

    pub async fn mark_request_failed(
        &self,
        request_id: &str,
        reason: Option<&str>,
    ) -> Result<MediaRequestRecord> {
        let req = reservation::mark_failed(&self.db, request_id, reason).await?;

        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: req.id.clone(),
            kind: req.kind,
            title: req.title.clone(),
            status: "failed".to_string(),
            requested_by: req.requested_by.clone(),
            actor: None,
            reason: req.declined_reason.clone(),
            at: req.updated_at,
        });
        Ok(req)
    }

    pub async fn edit_request(
        &self,
        request_id: &str,
        input: EditRequestInput,
    ) -> Result<MediaRequestRecord> {
        reservation::edit_pending(&self.db, request_id, input).await
    }

    pub async fn retry_request(
        &self,
        request_id: &str,
        opts: ApproveRequestOptions,
    ) -> Result<MediaRequestRecord> {
        validate_request_override_scope(
            true,
            opts.quality_profile.as_deref(),
            opts.root_path.as_deref(),
        )?;
        let override_exclusion = opts.override_exclusion;
        let approval = reservation::retry_failed(&self.db, request_id, opts).await?;
        let (rec, blocked) = self
            .provision_reserved_with_override(&approval.record, override_exclusion)
            .await?;
        if blocked {
            return Err(MonarrError::Policy(rec.note.unwrap_or_else(|| {
                "blocked by import exclusion; pass override_exclusion=true to retry".into()
            })));
        }
        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: rec.id.clone(),
            kind: rec.kind,
            title: rec.title.clone(),
            status: "approved".to_string(),
            requested_by: rec.requested_by.clone(),
            actor: rec.approved_by.clone(),
            reason: None,
            at: rec.updated_at,
        });
        Ok(rec)
    }

    pub async fn delete_request(&self, request_id: &str) -> Result<bool> {
        Ok(self.delete_request_safe(request_id).await?.deleted)
    }

    pub async fn delete_request_safe(&self, request_id: &str) -> Result<DeleteRequestOutcome> {
        reservation::delete_preserving_shared_jobs(&self.db, request_id).await
    }

    /// Atomically delete a requester's own `pending` request inside a single IMMEDIATE
    /// transaction so concurrent moderator approval cannot race with requester deletion.
    pub async fn delete_own_pending_request(
        &self,
        request_id: &str,
        user_id: &str,
    ) -> Result<bool> {
        let rid = request_id.trim().to_string();
        let uid = user_id.trim().to_string();
        if rid.is_empty() || uid.is_empty() {
            return Ok(false);
        }
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let changed = tx
                    .execute(
                        "DELETE FROM media_requests
                         WHERE id = ?1 AND user_id = ?2 AND status = 'pending'
                           AND NOT monarr_restricted_kind(kind)",
                        params![rid, uid],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if changed == 1 {
                    let _ = tx.execute(
                        "DELETE FROM request_reservations WHERE request_id = ?1",
                        params![rid],
                    );
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(changed == 1)
            })
            .await
    }

    pub async fn mark_fulfilled_for_item(&self, catalog_item_id: &str) -> Result<usize> {
        Ok(self
            .reconcile_availability(Some(catalog_item_id))
            .await?
            .transitioned_available)
    }

    /// Reconcile request availability (`processing`, `partially_available`, `available`) against
    /// `catalog_nodes`, `media_files`, `transfer_bindings`, and `plex_items`.
    pub async fn reconcile_availability(
        &self,
        catalog_item_id: Option<&str>,
    ) -> Result<AvailabilityReconcileReport> {
        if catalog_item_id.is_none() {
            reservation::recover_provision_receipts(&self.db).await?;
        }
        // Process stable, bounded pages independent of the user-facing list.
        // A concurrent insertion behind the cursor is picked up by the next sweep.
        const PAGE: usize = 64;
        let mut report = AvailabilityReconcileReport::default();
        let mut cursor = String::new();
        loop {
            let target = catalog_item_id.map(str::to_owned);
            let after = cursor;
            let requests = self
                .db
                .with_conn(move |conn| {
                    let filter = if target.is_some() {
                        "catalog_item_id=?1"
                    } else {
                        "catalog_item_id IS NOT NULL"
                    };
                    let mut stmt = conn
                        .prepare(&format!(
                            "{FULL_REQUEST_SELECT_SQL} WHERE {filter} AND id>?2
                     AND status IN ('approved','processing','partially_available','available')
                     AND EXISTS (
                         SELECT 1 FROM catalog_items c
                         WHERE c.id = mr.catalog_item_id AND c.kind = mr.kind
                     )
                     AND id NOT IN (
                         SELECT request_id FROM request_reservations
                         WHERE provision IN ('pending', 'blocked') AND request_id IS NOT NULL
                     )
                     ORDER BY id LIMIT ?3"
                        ))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![target, after, PAGE as i64], map_full_request_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                        .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?;
            let Some(last) = requests.last() else { break };
            cursor = last.id.clone();
            let complete = requests.len() < PAGE;
            for req in requests {
                let Some(ref cid) = req.catalog_item_id else {
                    continue;
                };
                report.checked += 1;

                let eval = evaluate_catalog_availability(
                    &self.db,
                    cid,
                    req.kind,
                    req.season_numbers.as_deref(),
                    req.is_4k,
                )
                .await?;

                let changed = req.status != eval.status
                    || req.media_status != eval.media_status
                    || req.seasons_available != eval.seasons_available
                    || req.plex_rating_key != eval.plex_rating_key;

                if !changed {
                    continue;
                }

                // Advance revision monotonically so rapid or skewed sweeps never reuse updated_at.
                let next_rev = req
                    .updated_at
                    .checked_add_signed(ChronoDuration::nanoseconds(1))
                    .ok_or_else(|| MonarrError::Policy("invalid request revision".into()))?;
                let now = Utc::now().max(next_rev);

                // Compare and set the projection only. A decline, deletion or relink
                // while we inspected the files wins over the stale observation.
                let updated =
                    availability::apply_reconciled_projection(&self.db, &req, &eval, now).await?;
                if updated && req.status != eval.status {
                    match (eval.status.as_str(), eval.media_status.as_str()) {
                        ("available", _) => report.transitioned_available += 1,
                        ("partially_available", _) => report.transitioned_partial += 1,
                        ("processing", _) | ("approved", "processing") => {
                            report.transitioned_processing += 1;
                        }
                        _ => {}
                    }
                    self.events.publish(MonarrEvent::MediaRequestUpdated {
                        request_id: req.id.clone(),
                        kind: req.kind,
                        title: req.title.clone(),
                        status: eval.status,
                        requested_by: req.requested_by.clone(),
                        actor: Some("availability_sync".to_string()),
                        reason: None,
                        at: now,
                    });
                }
            }
            if complete {
                break;
            }
        }
        Ok(report)
    }

    // ---- Issue Tracker Delegation Helpers ----

    pub async fn report_issue(&self, input: ReportIssueInput) -> Result<MediaIssueRecord> {
        self.issues().report_issue(input).await
    }

    pub async fn get_issue(&self, issue_id: &str) -> Result<Option<MediaIssueDetail>> {
        self.issues().get_issue(issue_id).await
    }

    pub async fn list_issues(&self, filter: IssueListFilter) -> Result<Vec<MediaIssueRecord>> {
        self.issues().list_issues(filter).await
    }

    pub async fn add_issue_comment(
        &self,
        input: AddIssueCommentInput,
    ) -> Result<MediaIssueComment> {
        self.issues().add_comment(input).await
    }

    pub async fn resolve_issue(
        &self,
        issue_id: &str,
        resolved_by_user_id: Option<&str>,
        resolved_by_name: &str,
        resolution_note: Option<&str>,
    ) -> Result<MediaIssueRecord> {
        self.issues()
            .resolve_issue(
                issue_id,
                resolved_by_user_id,
                resolved_by_name,
                resolution_note,
            )
            .await
    }

    pub async fn reopen_issue(&self, issue_id: &str) -> Result<MediaIssueRecord> {
        self.issues().reopen_issue(issue_id).await
    }

    pub async fn delete_issue(&self, issue_id: &str) -> Result<bool> {
        self.issues().delete_issue(issue_id).await
    }

    async fn provision_request_with_outcome(
        &self,
        req: &MediaRequestRecord,
        override_exclusion: bool,
    ) -> Result<ProvisionRequestOutcome> {
        if let Some(prov) = &self.prov {
            return prov.provision_rich_request(req, override_exclusion).await;
        }
        let id = self.ensure_fallback_catalog_item(req).await?;
        Ok(ProvisionRequestOutcome {
            catalog_item_id: id,
            blocked_by_exclusion: false,
            message: None,
        })
    }

    async fn ensure_fallback_catalog_item(&self, req: &MediaRequestRecord) -> Result<String> {
        let now = Utc::now();
        let item = CatalogItem {
            id: format!("req:{}", req.id),
            kind: req.kind,
            title: req.title.clone(),
            year: req.year,
            external_id: req.external_id.clone(),
            monitored: true,
            quality_profile: req.quality_profile.clone().unwrap_or_else(|| {
                if req.kind == MediaKind::Music {
                    "lossless-flac".to_string()
                } else {
                    "default".to_string()
                }
            }),
            root_path: req
                .root_path
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(format!("./monarr-data/media/{}", req.kind.as_str()))
                }),
            status: "wanted".to_string(),
            metadata_json: json!({
                "requested_by": req.requested_by,
                "request_id": req.id,
                "is_4k": req.is_4k,
                "tmdb_id": req.tmdb_id,
                "tvdb_id": req.tvdb_id,
                "season_numbers": req.season_numbers,
            }),
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_catalog_item(&item).await?;
        Ok(item.id)
    }

    async fn find_matching_catalog_item(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<u16>,
        tmdb_id: Option<u64>,
        tvdb_id: Option<u64>,
        external_id: Option<&str>,
    ) -> Result<Option<CatalogItem>> {
        let catalog = self.db.list_catalog_items(Some(kind)).await?;
        if let Some(tid) = tmdb_id {
            let tid_s = tid.to_string();
            let tmdb_pref = format!("tmdb:{tid}");
            if let Some(found) = catalog.iter().find(|c| {
                (kind == MediaKind::Movie && c.external_id.as_deref() == Some(tid_s.as_str()))
                    || c.external_id.as_deref() == Some(tmdb_pref.as_str())
                    || c.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid)
            }) {
                return Ok(Some(found.clone()));
            }
            if let Some(cid) = find_catalog_id_by_external_scheme(&self.db, "tmdb", &tid_s).await? {
                if let Some(found) = catalog.iter().find(|c| c.id == cid) {
                    return Ok(Some(found.clone()));
                }
            }
            if tvdb_id.is_none() {
                return Ok(None);
            }
        }
        if let Some(tvid) = tvdb_id {
            let tvid_s = tvid.to_string();
            let tvdb_pref = format!("tvdb:{tvid}");
            if let Some(found) = catalog.iter().find(|c| {
                c.external_id.as_deref() == Some(tvid_s.as_str())
                    || c.external_id.as_deref() == Some(tvdb_pref.as_str())
                    || c.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tvid)
            }) {
                return Ok(Some(found.clone()));
            }
            if let Some(cid) = find_catalog_id_by_external_scheme(&self.db, "tvdb", &tvid_s).await?
            {
                return Ok(catalog.into_iter().find(|c| c.id == cid));
            }
            return Ok(None);
        }
        Ok(catalog.into_iter().find(|c| match external_id {
            Some(eid) => c.external_id.as_deref() == Some(eid),
            None => {
                c.title.eq_ignore_ascii_case(title)
                    && year.is_none_or(|y| c.year.is_none_or(|cy| y == cy))
            }
        }))
    }

    pub async fn requester_suggestions(
        &self,
        user: &SeerrUserRecord,
        action: Option<Value>,
    ) -> Result<Value> {
        suggestions::requester_suggestions(&self.db, user, action).await
    }
}

#[async_trait]
impl LifecycleCoordinator for RequestsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Requests)
            .expect("seerr metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let list = self.list_requests().await?;
        Ok(json!({
            "total": list.len(),
            "pending": list.iter().filter(|r| r.status == "pending").count(),
            "approved": list.iter().filter(|r| matches!(r.status.as_str(), "approved" | "processing")).count(),
            "partially_available": list.iter().filter(|r| r.status == "partially_available").count(),
            "available": list.iter().filter(|r| r.status == "available").count(),
            "declined": list.iter().filter(|r| r.status == "declined").count(),
            "failed": list.iter().filter(|r| r.status == "failed").count(),
        }))
    }
}

#[async_trait]
impl Module for RequestsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Requests
    }

    fn display_name(&self) -> &'static str {
        "Media Requests Portal (Seerr)"
    }

    fn description(&self) -> &'static str {
        "Multi-user media request portal with quotas, season requests, issue tracking, and Plex availability sync"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        // A committed import can outlive the event bus. Subscribe first so
        // imports concurrent with the startup sweep still have a wakeup.
        let mut sweep = tokio::time::interval(std::time::Duration::from_secs(300));
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let target = tokio::select! {
                _ = cancel.cancelled() => break,
                _ = sweep.tick() => None,
                recv = rx.recv() => match recv {
                    Ok(MonarrEvent::FileImported { catalog_item_id, .. }) => Some(catalog_item_id),
                    Ok(MonarrEvent::PlexLibrarySynced { .. })
                    | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
                    Ok(MonarrEvent::CatalogItemDeleted { catalog_item_id, .. }) => {
                        if clear_catalog_link_for_deleted_item(&self.db, &catalog_item_id).await.is_err() {
                            tracing::warn!("could not clear deleted request catalog link");
                        }
                        continue;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => break,
                result = self.reconcile_availability(target.as_deref()) => {
                    if result.is_err() {
                        tracing::warn!("request availability reconciliation deferred until the next sweep");
                    }
                }
            }
        }
        debug!("seerr requests module stopped");
        Ok(())
    }
}

// ---- SQLite Persistence Helpers for Full 0015 + 0022 `media_requests` Schema ----

const FULL_REQUEST_SELECT_SQL: &str = "SELECT
    id, kind, title, external_id, requested_by, status, catalog_item_id, created_at, updated_at,
    tmdb_id, tvdb_id, season_numbers_json, quality_profile, root_path, note,
    user_id, is_4k, approved_by, declined_reason, media_status,
    seasons_available_json, plex_rating_key, poster_url, year
 FROM (SELECT * FROM media_requests WHERE NOT monarr_restricted_kind(kind)) mr";

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_full_request_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<MediaRequestRecord> {
    let kind_s: String = row.get(1)?;
    let seasons_req_s: Option<String> = row.get(11)?;
    let seasons_avail_s: String = row
        .get::<_, Option<String>>(20)?
        .unwrap_or_else(|| "[]".to_string());
    let season_numbers: Option<Vec<i32>> =
        seasons_req_s.and_then(|s| serde_json::from_str(&s).ok());
    let seasons_available: Vec<i32> = serde_json::from_str(&seasons_avail_s).unwrap_or_default();

    Ok(MediaRequestRecord {
        id: row.get(0)?,
        kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        title: row.get(2)?,
        external_id: row.get(3)?,
        requested_by: row.get(4)?,
        status: row.get(5)?,
        catalog_item_id: row.get(6)?,
        created_at: parse_dt(&row.get::<_, String>(7)?),
        updated_at: parse_dt(&row.get::<_, String>(8)?),
        tmdb_id: row
            .get::<_, Option<i64>>(9)?
            .and_then(|v| u64::try_from(v).ok()),
        tvdb_id: row
            .get::<_, Option<i64>>(10)?
            .and_then(|v| u64::try_from(v).ok()),
        season_numbers,
        seasons_available,
        quality_profile: row.get(12)?,
        root_path: row.get(13)?,
        note: row.get(14)?,
        user_id: row.get(15)?,
        is_4k: row.get::<_, i64>(16).unwrap_or(0) != 0,
        approved_by: row.get(17)?,
        declined_reason: row.get(18)?,
        media_status: row
            .get::<_, Option<String>>(19)?
            .unwrap_or_else(|| "pending".to_string()),
        plex_rating_key: row.get(21)?,
        poster_url: row.get(22)?,
        year: row
            .get::<_, Option<i64>>(23)?
            .and_then(|v| u16::try_from(v).ok()),
    })
}

pub async fn upsert_full_media_request(db: &Database, req: &MediaRequestRecord) -> Result<()> {
    req.kind.ensure_public_catalog()?;
    let r = req.clone();
    db.with_conn(move |conn| upsert_full_media_request_tx(conn, &r))
        .await
}

fn upsert_full_media_request_tx(conn: &Connection, r: &MediaRequestRecord) -> Result<()> {
    r.kind.ensure_public_catalog()?;
    let seasons_req_json = r
        .season_numbers
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let seasons_avail_json =
        serde_json::to_string(&r.seasons_available).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status, catalog_item_id, created_at, updated_at,
                tmdb_id, tvdb_id, season_numbers_json, quality_profile, root_path, note,
                user_id, is_4k, approved_by, declined_reason, media_status,
                seasons_available_json, plex_rating_key, poster_url, year
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20,
                ?21, ?22, ?23, ?24
             )
             ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                catalog_item_id = excluded.catalog_item_id,
                updated_at = excluded.updated_at,
                tmdb_id = excluded.tmdb_id,
                tvdb_id = excluded.tvdb_id,
                season_numbers_json = excluded.season_numbers_json,
                quality_profile = excluded.quality_profile,
                root_path = excluded.root_path,
                note = excluded.note,
                user_id = excluded.user_id,
                is_4k = excluded.is_4k,
                approved_by = excluded.approved_by,
                declined_reason = excluded.declined_reason,
                media_status = excluded.media_status,
                seasons_available_json = excluded.seasons_available_json,
                plex_rating_key = excluded.plex_rating_key,
                poster_url = excluded.poster_url,
                year = excluded.year
             WHERE NOT monarr_restricted_kind(media_requests.kind)",
            params![
                r.id,
                r.kind.as_str(),
                r.title,
                r.external_id,
                r.requested_by,
                r.status,
                r.catalog_item_id,
                r.created_at.to_rfc3339(),
                r.updated_at.to_rfc3339(),
                r.tmdb_id.and_then(|v| i64::try_from(v).ok()),
                r.tvdb_id.and_then(|v| i64::try_from(v).ok()),
                seasons_req_json,
                r.quality_profile,
                r.root_path,
                r.note,
                r.user_id,
                i64::from(r.is_4k),
                r.approved_by,
                r.declined_reason,
                r.media_status,
                seasons_avail_json,
                r.plex_rating_key,
                r.poster_url,
                r.year.map(i64::from),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub async fn get_full_media_request(
    db: &Database,
    request_id: &str,
) -> Result<Option<MediaRequestRecord>> {
    let id = request_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            &format!("{FULL_REQUEST_SELECT_SQL} WHERE id = ?1"),
            params![id],
            map_full_request_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

const COMPAT_REQUEST_SNAPSHOT_MAX: usize = 10_000;

fn validate_exact_user_id(user_id: &str) -> Result<String> {
    if user_id.is_empty() || user_id.trim() != user_id || user_id.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "user_id must be a non-empty exact identifier".into(),
        ));
    }
    Ok(user_id.to_owned())
}

async fn compat_request_snapshot(db: &Database) -> Result<Vec<MediaRequestRecord>> {
    compat_request_snapshot_scoped(db, None).await
}

async fn compat_user_request_snapshot(
    db: &Database,
    user_id: &str,
) -> Result<Vec<MediaRequestRecord>> {
    let uid = validate_exact_user_id(user_id)?;
    compat_request_snapshot_scoped(db, Some(uid)).await
}

async fn compat_request_snapshot_scoped(
    db: &Database,
    user_id: Option<String>,
) -> Result<Vec<MediaRequestRecord>> {
    db.with_conn(move |conn| {
        if let Some(uid) = user_id.as_deref() {
            let enabled: Option<bool> = conn
                .query_row(
                    "SELECT enabled FROM users WHERE id = ?1",
                    params![uid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if enabled != Some(true) {
                return Err(MonarrError::Policy(
                    "user account unavailable or disabled".into(),
                ));
            }
        }
        let limit = i64::try_from(COMPAT_REQUEST_SNAPSHOT_MAX + 1).unwrap_or(10_001);
        let mut stmt = conn
            .prepare(&format!(
                "{FULL_REQUEST_SELECT_SQL}
                 WHERE (?2 IS NULL OR user_id = ?2)
                 ORDER BY created_at DESC, id DESC LIMIT ?1"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit, user_id.as_deref()], map_full_request_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            let rec = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            if out.len() >= COMPAT_REQUEST_SNAPSHOT_MAX {
                return Err(MonarrError::Policy(format!(
                    "compat request snapshot exceeds maximum of {COMPAT_REQUEST_SNAPSHOT_MAX} requests"
                )));
            }
            out.push(rec);
        }
        Ok(out)
    })
    .await
}

pub async fn list_full_media_requests(
    db: &Database,
    filter: &RequestListFilter,
) -> Result<Vec<MediaRequestRecord>> {
    let f = filter.clone();
    let limit = f.limit.unwrap_or(500).clamp(1, 2000);
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "{FULL_REQUEST_SELECT_SQL}
                 WHERE (?2 IS NULL OR status = ?2 COLLATE NOCASE)
                   AND (?3 IS NULL OR kind = ?3)
                   AND (?4 IS NULL OR user_id = ?4)
                   AND (?5 IS NULL OR is_4k = ?5)
                 ORDER BY created_at DESC, id DESC LIMIT ?1"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(
                params![
                    i64::try_from(limit).unwrap_or(500),
                    f.status.as_deref().map(str::trim),
                    f.kind.map(|k| k.as_str()),
                    f.user_id,
                    f.is_4k,
                ],
                map_full_request_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

async fn count_user_requests_for_kind_since(
    db: &Database,
    user_id: &str,
    kind: MediaKind,
    since: DateTime<Utc>,
) -> Result<usize> {
    let uid = user_id.to_owned();
    db.with_conn(move |conn| count_user_requests_for_kind_since_tx(conn, &uid, kind, since))
        .await
}

fn count_user_requests_for_kind_since_tx(
    conn: &Connection,
    uid: &str,
    kind: MediaKind,
    since: DateTime<Utc>,
) -> Result<usize> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM media_requests WHERE user_id=?1 AND kind=?2
        AND created_at>=?3 AND status NOT IN ('declined','failed')",
            params![uid, kind.as_str(), since.to_rfc3339()],
            |row| row.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(count as usize)
}

fn find_matching_requests_for_slot_tx(
    conn: &Connection,
    kind: MediaKind,
    title: &str,
    tmdb_id: Option<u64>,
    external_id: Option<&str>,
    is_4k: bool,
) -> Result<Vec<MediaRequestRecord>> {
    let kind_s = kind.as_str().to_string();
    let title_s = title.trim().to_string();
    let ext_s = external_id.map(|s| s.trim().to_string());
    let tmdb_i = tmdb_id.and_then(|v| i64::try_from(v).ok());
    let is_4k_i = i64::from(is_4k);
    let mut stmt = conn
        .prepare(&format!(
            "{FULL_REQUEST_SELECT_SQL}
                 WHERE kind = ?1 AND is_4k = ?2
                   AND (
                       (?3 IS NOT NULL AND tmdb_id = ?3)
                    OR (?4 IS NOT NULL AND external_id = ?4)
                    OR (
                        (?3 IS NULL OR tmdb_id IS NULL)
                        AND (?4 IS NULL OR external_id IS NULL)
                        AND lower(trim(title)) = lower(?5)
                    )
                   )
                 ORDER BY created_at DESC"
        ))
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let rows = stmt
        .query_map(
            params![kind_s, is_4k_i, tmdb_i, ext_s, title_s],
            map_full_request_row,
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
    }
    Ok(out)
}

async fn find_catalog_id_by_external_scheme(
    db: &Database,
    scheme: &str,
    value: &str,
) -> Result<Option<String>> {
    let sch = scheme.to_string();
    let val = value.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT catalog_item_id FROM external_ids WHERE scheme = ?1 AND value = ?2 LIMIT 1",
            params![sch, val],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

fn extract_override_metadata(meta: Option<&Value>) -> (Option<String>, Vec<String>, Vec<String>) {
    let Some(m) = meta else {
        return (None, Vec::new(), Vec::new());
    };
    let language = m
        .get("original_language")
        .or_else(|| m.get("language"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let read_list = |keys: &[&str]| -> Vec<String> {
        for k in keys {
            if let Some(val) = m.get(*k) {
                match val {
                    Value::Array(arr) => {
                        let out: Vec<String> = arr
                            .iter()
                            .filter_map(|v| {
                                v.as_str()
                                    .or_else(|| v.get("name").and_then(Value::as_str))
                                    .or_else(|| v.get("id").and_then(Value::as_str))
                            })
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .collect();
                        if !out.is_empty() {
                            return out;
                        }
                    }
                    Value::String(s) => {
                        let out: Vec<String> = s
                            .split(',')
                            .map(str::trim)
                            .filter(|p| !p.is_empty())
                            .map(ToOwned::to_owned)
                            .collect();
                        if !out.is_empty() {
                            return out;
                        }
                    }
                    _ => {}
                }
            }
        }
        Vec::new()
    };
    let genres = read_list(&["genres", "genre"]);
    let keywords = read_list(&["keywords", "keyword"]);
    (language, genres, keywords)
}

fn validate_request_override_scope(
    is_privileged: bool,
    quality_profile: Option<&str>,
    root_path: Option<&str>,
) -> Result<()> {
    if let Some(qp) = quality_profile.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_privileged {
            return Err(MonarrError::Policy(
                "quality_profile override requires manager or admin permission".into(),
            ));
        }
        if qp.len() > 128 || qp.chars().any(char::is_control) {
            return Err(MonarrError::Parse(
                "quality_profile must be 1..=128 printable characters".into(),
            ));
        }
    }
    if let Some(rp) = root_path.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_privileged {
            return Err(MonarrError::Policy(
                "root_path override requires manager or admin permission".into(),
            ));
        }
        if rp.len() > 512
            || rp.chars().any(char::is_control)
            || rp.split(['/', '\\']).any(|seg| seg == "..")
        {
            return Err(MonarrError::Parse(
                "root_path must be a safe canonical path without traversal segments".into(),
            ));
        }
    }
    Ok(())
}

fn normalize_requested_seasons(
    kind: MediaKind,
    numbers: Option<Vec<i32>>,
) -> Result<Option<Vec<i32>>> {
    let Some(mut seasons) = numbers.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if kind != MediaKind::Tv || seasons.iter().any(|n| *n < 0) {
        return Err(MonarrError::Parse(
            "season_numbers requires non-negative TV seasons".into(),
        ));
    }
    seasons.sort_unstable();
    seasons.dedup();
    Ok(Some(seasons))
}

/// Resolve the same active revisions as playback. A matching path, size and
/// inode alone cannot establish that the requested bytes are still present.
async fn verified_files(
    db: &Database,
    cid: &str,
    kind: MediaKind,
    is_4k: bool,
) -> Result<BTreeSet<String>> {
    let matches_request = |file: &monarr_db::MediaFileEntry| {
        if file.catalog_item_id != cid {
            return false;
        }
        if !matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            return true;
        }
        let resolution =
            monarr_scoring::parse_quality(&file.quality_label, kind == MediaKind::Movie)
                .quality
                .resolution_px();
        resolution != 0 && (resolution >= 2160) == is_4k
    };
    let ids = db
        .list_media_files(Some(cid.to_owned()))
        .await?
        .into_iter()
        .filter(&matches_request)
        .map(|file| file.id)
        .collect::<Vec<_>>();
    // Recheck owner and version on the rows returned after the off-actor read.
    Ok(db
        .verified_media_files(&ids)
        .await?
        .into_values()
        .filter(matches_request)
        .map(|file| file.id)
        .collect())
}

#[derive(Clone)]
pub(super) struct AvailabilityEval {
    status: String,
    media_status: String,
    seasons_available: Vec<i32>,
    plex_rating_key: Option<String>,
}

async fn evaluate_catalog_availability(
    db: &Database,
    catalog_item_id: &str,
    kind: MediaKind,
    requested_seasons: Option<&[i32]>,
    is_4k: bool,
) -> Result<AvailabilityEval> {
    let files = verified_files(db, catalog_item_id, kind, is_4k).await?;
    let occurrences_complete = if monarr_db::CatalogCoverage::supports(kind) {
        db.catalog_coverage(catalog_item_id).await?.complete()
    } else {
        true
    };
    let mut covered_nodes = BTreeSet::new();
    if kind == MediaKind::Tv {
        for details in db.list_media_file_details_for_item(catalog_item_id).await? {
            if files.contains(&details.media_file_id) {
                covered_nodes.extend(details.node_ids);
            }
        }
    }
    let cid = catalog_item_id.to_string();
    let req_seasons = requested_seasons.map(|s| s.to_vec());
    let now_s = Utc::now().to_rfc3339();

    db.with_conn(move |conn| {
        let plex_rating_key: Option<String> = conn
            .query_row(
                "SELECT rating_key FROM plex_items WHERE catalog_item_id = ?1 LIMIT 1",
                params![cid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let plex_configured: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM plex_items)", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|v| v != 0)
            .unwrap_or(false);

        if kind == MediaKind::Tv {
            let mut stmt = conn
                .prepare(
                    "SELECT index_number, status, air_or_release_at, id,
                            json_extract(domain_meta_json, '$.episode_file_id')
                     FROM catalog_nodes
                     WHERE catalog_item_id = ?1 AND node_kind = 'episode'",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![cid], |r| {
                    Ok((
                        r.get::<_, Option<i32>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut by_season: std::collections::BTreeMap<i32, (usize, usize)> =
                std::collections::BTreeMap::new();
            for r in rows {
                let (season_opt, status, air_at, node_id, file_id) =
                    r.map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(season) = season_opt else {
                    continue;
                };
                if let Some(ref wanted) = req_seasons {
                    if !wanted.contains(&season) {
                        continue;
                    }
                } else if season <= 0 {
                    continue;
                }
                let is_aired = air_at.as_deref().is_none_or(|a| a <= now_s.as_str());
                if !is_aired {
                    continue;
                }
                let entry = by_season.entry(season).or_insert((0, 0));
                entry.0 += 1;
                if status == "available"
                    && (covered_nodes.contains(&node_id)
                        || file_id.as_ref().is_some_and(|id| files.contains(id)))
                {
                    entry.1 += 1;
                }
            }

            let mut aired_total = 0usize;
            let mut aired_avail = 0usize;
            let mut seasons_available = Vec::new();
            for (season, (tot, av)) in by_season {
                aired_total += tot;
                aired_avail += av;
                if tot > 0 && av >= tot {
                    seasons_available.push(season);
                }
            }

            let all_requested = req_seasons.as_ref().is_none_or(|wanted| {
                !wanted.is_empty() && wanted.iter().all(|s| seasons_available.contains(s))
            });
            let (status, media_status) =
                if all_requested && aired_total > 0 && aired_avail >= aired_total {
                    if !plex_configured || plex_rating_key.is_some() {
                        ("available".to_string(), "available".to_string())
                    } else {
                        (
                            "partially_available".to_string(),
                            "partially_available".to_string(),
                        )
                    }
                } else if aired_avail > 0 {
                    (
                        "partially_available".to_string(),
                        "partially_available".to_string(),
                    )
                } else {
                    ("approved".to_string(), "processing".to_string())
                };

            return Ok(AvailabilityEval {
                status,
                media_status,
                seasons_available,
                plex_rating_key,
            });
        }

        let is_available = occurrences_complete
            && !files.is_empty()
            && (!plex_configured || plex_rating_key.is_some());

        let (status, media_status) = if is_available {
            ("available".to_string(), "available".to_string())
        } else {
            ("approved".to_string(), "processing".to_string())
        };

        Ok(AvailabilityEval {
            status,
            media_status,
            seasons_available: Vec::new(),
            plex_rating_key,
        })
    })
    .await
}

async fn clear_catalog_link_for_deleted_item(db: &Database, catalog_item_id: &str) -> Result<()> {
    let cid = catalog_item_id.to_string();
    let now_s = Utc::now().to_rfc3339();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE media_requests
             SET catalog_item_id = NULL,
                 plex_rating_key = NULL,
                 media_status = CASE WHEN status = 'declined' THEN 'declined' ELSE 'pending' END,
                 updated_at = ?2
             WHERE catalog_item_id = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM request_reservations
                   WHERE request_id = media_requests.id AND provision = 'pending'
               )",
            params![cid, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

fn parse_tmdb_id_from_external(ext: Option<&str>, kind: MediaKind) -> Option<u64> {
    let s = ext?.trim();
    if let Some(id) = s.strip_prefix("tmdb:").and_then(|v| v.parse::<u64>().ok()) {
        return Some(id);
    }
    if kind == MediaKind::Movie {
        return s.parse::<u64>().ok();
    }
    None
}

fn parse_tvdb_id_from_external(ext: Option<&str>) -> Option<u64> {
    let s = ext?.trim();
    s.strip_prefix("tvdb:").and_then(|v| v.parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogNode, CatalogNodeKind, NodeStatus, SecretString, SecretVault};
    use monarr_db::MediaFileEntry;
    use tempfile::tempdir;

    fn test_auth(db: Database) -> AuthService {
        AuthService::new(db, SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
    }

    #[tokio::test]
    async fn password_hashing_and_session_validation_and_revocation() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("auth.db")).unwrap();
        let auth = test_auth(db.clone()).with_session_config(SessionConfig {
            absolute_ttl_secs: 3600,
            idle_ttl_secs: 1800,
            touch_throttle_secs: 0,
        });

        let user = auth
            .create_user(CreateUserInput {
                username: "alice".into(),
                email: Some("alice@example.com".into()),
                display_name: Some("Alice".into()),
                password: Some(SecretString::new("correct-horse-battery-staple")),
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: Some(3),
                movie_quota_days: Some(7),
                tv_quota_limit: Some(2),
                tv_quota_days: Some(7),
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap();
        assert_eq!(user.role, UserRole::Requester);
        assert!(user.permissions.contains(Permission::Request));
        assert!(!user.permissions.contains(Permission::ManageUsers));

        // Wrong password fails.
        assert!(auth
            .authenticate_local("alice", "wrong-password-123", None, None)
            .await
            .is_err());

        // Correct password issues session; DB stores SHA-256 hash, NOT raw token.
        let (authed_user, issued) = auth
            .authenticate_local(
                "alice@example.com",
                "correct-horse-battery-staple",
                Some("Mozilla/5.0"),
                Some("10.0.0.0/24"),
            )
            .await
            .unwrap();
        assert_eq!(authed_user.id, user.id);

        let raw_token = issued.raw_token.expose_secret().to_string();
        let stored_hash: String = db
            .with_conn({
                let sid = issued.session_id.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT token_hash FROM user_sessions WHERE id = ?1",
                        params![sid],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                }
            })
            .await
            .unwrap();
        assert_ne!(stored_hash, raw_token);
        assert_eq!(stored_hash.len(), 64);

        // Constant-time validation succeeds for valid token, fails for tampered token.
        let validated = auth.validate_session(&raw_token).await.unwrap();
        assert!(validated.is_some());
        let mut tampered = raw_token.clone();
        tampered.pop();
        tampered.push('X');
        assert!(auth.validate_session(&tampered).await.unwrap().is_none());

        // Expired session rejected.
        db.with_conn({
            let sid = issued.session_id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE user_sessions SET expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
                    params![sid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert!(auth.validate_session(&raw_token).await.unwrap().is_none());

        // Fresh session -> revoke -> rejected.
        let (_, issued2) = auth
            .authenticate_local("alice", "correct-horse-battery-staple", None, None)
            .await
            .unwrap();
        assert!(auth
            .validate_session(issued2.raw_token.expose_secret())
            .await
            .unwrap()
            .is_some());
        assert!(auth
            .revoke_session_by_token(issued2.raw_token.expose_secret())
            .await
            .unwrap());
        assert!(auth
            .validate_session(issued2.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn plex_oauth_linking_vault_and_concurrent_invite_redemption() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("invites.db")).unwrap();
        let auth = test_auth(db.clone());

        // Create a 1-use invite for Manager role with 4K allowed.
        let inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Manager,
                movie_quota_limit: Some(10),
                tv_quota_limit: Some(10),
                allow_4k_requests: true,
                max_uses: Some(1),
                expiry_hours: Some(24),
                note: Some("Friend invite".into()),
            })
            .await
            .unwrap();

        // Concurrent redemption race on 1-use invite: exactly ONE succeeds!
        let r1 = RedeemInviteInput {
            code: inv.code.clone(),
            username: "friend_one".into(),
            email: Some("f1@example.com".into()),
            display_name: None,
            password: Some(SecretString::new("super-secret-pass-1")),
            plex: Some(PlexUserLinkInput {
                plex_user_id: "998877".into(),
                plex_username: "PlexFriend1".into(),
                email: Some("f1@example.com".into()),
                thumb_url: Some("https://plex.tv/thumb.png".into()),
                plex_token: Some(SecretString::new("plex-oauth-secret-xyz")),
            }),
            user_agent: None,
            ip_hint: None,
        };
        let r2 = RedeemInviteInput {
            code: inv.code.clone(),
            username: "friend_two".into(),
            email: Some("f2@example.com".into()),
            display_name: None,
            password: Some(SecretString::new("super-secret-pass-2")),
            plex: None,
            user_agent: None,
            ip_hint: None,
        };

        let (res1, res2) = tokio::join!(auth.redeem_invite(r1), auth.redeem_invite(r2));
        let ok_count = usize::from(res1.is_ok()) + usize::from(res2.is_ok());
        assert_eq!(ok_count, 1, "only one concurrent redemption may succeed");

        let (user, upd_inv, sess) = res1.or(res2).unwrap();
        assert_eq!(upd_inv.uses, 1);
        assert_eq!(user.role, UserRole::Manager);
        assert!(user.can_manage_requests());
        assert!(user.can_manage_issues());
        assert!(!user.can_manage_users());
        assert!(user.can_request(true));
        assert!(auth
            .validate_session(sess.raw_token.expose_secret())
            .await
            .unwrap()
            .is_some());

        // Verify Plex token is sealed in Vault and decryptable if winner had Plex link.
        if user.plex_user_id.as_deref() == Some("998877") {
            let tok = auth.get_user_plex_token(&user.id).await.unwrap().unwrap();
            assert_eq!(tok.expose_secret(), "plex-oauth-secret-xyz");
        }
        let redemptions = auth.list_invite_redemptions(Some(&inv.id)).await.unwrap();
        assert_eq!(redemptions.len(), 1);
    }

    #[tokio::test]
    async fn linked_tv_requests_are_provisioned_on_manual_and_auto_approval() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Provisioner(AtomicUsize);
        #[async_trait]
        impl RequestCatalogProvisioner for Provisioner {
            async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(req.catalog_item_id.clone().expect("existing series"))
            }
        }
        let db = Database::open_in_memory().unwrap();
        let provider = Arc::new(Provisioner(AtomicUsize::new(0)));
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default())
            .with_provisioner(provider.clone());
        for auto in [false, true] {
            let id = format!("series-{auto}");
            db.upsert_catalog_item(&CatalogItem {
                id: id.clone(),
                kind: MediaKind::Tv,
                title: id.clone(),
                year: None,
                external_id: None,
                monitored: false,
                quality_profile: "default".into(),
                root_path: PathBuf::from(&id),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
            engine.update_config(RequestsModuleConfig {
                auto_approve_tv: true,
                auto_approve_4k: auto,
                ..Default::default()
            });
            let request = engine.submit_labeled_request("tester", serde_json::from_value(json!({
                "kind": "tv", "title": id, "year": 2020, "season_numbers": [3, 1, 3], "is_4k": true,
            })).unwrap()).await.unwrap();
            assert_eq!(request.season_numbers, Some(vec![1, 3]));
            assert_eq!(request.year, Some(2020));
            assert!(request.is_4k);
            assert_eq!(request.catalog_item_id.as_ref(), Some(&id));
            if !auto {
                assert_eq!(request.status, "pending");
                assert_eq!(provider.0.load(Ordering::Relaxed), 0);
                engine.approve_request(&request.id).await.unwrap();
            } else {
                assert_eq!(request.approved_by.as_deref(), Some("auto"));
            }
        }
        assert_eq!(provider.0.load(Ordering::Relaxed), 2);
    }

    async fn add_verified_file(
        db: &Database,
        root: &std::path::Path,
        cid: &str,
        id: &str,
        quality: &str,
    ) {
        let path = root.join(format!("{id}.mkv"));
        std::fs::write(&path, b"fixture").unwrap();
        let identity = monarr_storage::StorageEngine::inspect_file(&path).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: id.into(),
            catalog_item_id: cid.into(),
            path,
            dev: identity.dev,
            ino: identity.ino,
            size_bytes: identity.size_bytes,
            quality_label: quality.into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn request_filters_precede_paging_and_legacy_restricted_rows_stay_private() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let mut input: SubmitRichRequestInput = serde_json::from_value(json!({
            "kind":"movie", "title":"Sample", "is_4k":true
        }))
        .unwrap();
        input.kind = MediaKind::Adult;
        assert!(eng.submit_labeled_request("test", input).await.is_err());
        db.with_conn(|conn| conn.execute_batch(
            "INSERT INTO media_requests(id,kind,title,requested_by,status,created_at,updated_at,user_id,is_4k)
             VALUES ('a','movie','First','x','pending','2026-01-01','2026-01-01','u',1),
                    ('b','tv','Second','x','pending','2026-01-02','2026-01-02','v',0),
                    ('c','adult','Third','x','pending','2026-01-03','2026-01-03','u',1)"
        ).map_err(|e| MonarrError::Database(e.to_string()))).await?;
        let page = eng
            .list_requests_filtered(RequestListFilter {
                status: Some("PENDING".into()),
                kind: Some(MediaKind::Movie),
                user_id: Some("u".into()),
                is_4k: Some(true),
                limit: Some(1),
            })
            .await?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "a");
        assert_eq!(eng.list_requests().await?.len(), 2);
        assert!(eng.get_request("c").await?.is_none());
        assert!(!eng.delete_request("c").await?);
        assert_eq!(db.list_media_requests().await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn import_reconciliation_respects_moderation_and_live_variants() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        for state in ["pending", "declined", "approved"] {
            let title = format!("Fixture {state}");
            db.upsert_catalog_item(&CatalogItem {
                id: state.into(),
                kind: MediaKind::Movie,
                title: title.clone(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().into(),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
            add_verified_file(
                &db,
                dir.path(),
                state,
                &format!("hd-{state}"),
                "Bluray-1080p",
            )
            .await;
            let req = eng
                .submit_labeled_request(
                    "tester",
                    serde_json::from_value(json!({
                        "kind": "movie", "title": title, "is_4k": true,
                    }))
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(req.status, "pending");
            match state {
                "declined" => {
                    eng.decline_request(&req.id).await.unwrap();
                }
                "approved" => {
                    eng.approve_request(&req.id).await.unwrap();
                }
                _ => {}
            }
            assert_eq!(eng.mark_fulfilled_for_item(state).await.unwrap(), 0);
            let id = format!("uhd-{state}");
            add_verified_file(&db, dir.path(), state, &id, "WEBDL-2160p").await;
            assert_eq!(
                eng.mark_fulfilled_for_item(state).await.unwrap(),
                usize::from(state == "approved")
            );
            assert_eq!(eng.mark_fulfilled_for_item(state).await.unwrap(), 0);
            let stored = eng.get_request(&req.id).await.unwrap().unwrap();
            assert_eq!(
                stored.status,
                if state == "approved" {
                    "available"
                } else {
                    state
                }
            );
            std::fs::remove_file(dir.path().join(format!("{id}.mkv"))).unwrap();
            eng.reconcile_availability(None).await.unwrap();
            assert_eq!(
                eng.get_request(&req.id).await.unwrap().unwrap().status,
                state
            );
        }
    }

    #[tokio::test]
    async fn import_reconciliation_respects_moderation_and_live_variants_after_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("moderation.db");
        let db = Database::open(&path).unwrap();
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        db.upsert_catalog_item(&CatalogItem {
            id: "shared".into(),
            kind: MediaKind::Movie,
            title: "Shared".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        add_verified_file(&db, dir.path(), "shared", "installed", "Bluray-1080p").await;
        let pending = engine
            .submit_labeled_request(
                "pending",
                serde_json::from_value(json!({"kind":"movie","title":"Shared"})).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pending.status, "pending");
        assert_eq!(pending.catalog_item_id.as_deref(), Some("shared"));
        assert!(pending.approved_by.is_none());

        // Simulate imported rows from independent requesters in the same slot.
        let mut untouched = vec![pending.clone()];
        for (id, status) in [
            ("rejected", "declined"),
            ("hd", "approved"),
            ("uhd", "approved"),
            ("unlinked", "approved"),
        ] {
            let mut row = pending.clone();
            row.id = id.into();
            row.requested_by = id.into();
            row.status = status.into();
            row.media_status = if status == "declined" {
                "declined"
            } else {
                "processing"
            }
            .into();
            row.approved_by = (status == "approved").then(|| "moderator".into());
            row.is_4k = id == "uhd";
            if id == "unlinked" {
                row.catalog_item_id = None;
            }
            upsert_full_media_request(&db, &row).await.unwrap();
            if id != "hd" {
                untouched.push(row);
            }
        }
        assert_eq!(engine.mark_fulfilled_for_item("shared").await.unwrap(), 1);
        let approved = engine.get_request("hd").await.unwrap().unwrap();
        assert_eq!(approved.status, "available");
        drop(engine);
        drop(db);
        let db = Database::open(&path).unwrap();
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        for _ in 0..2 {
            assert_eq!(engine.mark_fulfilled_for_item("shared").await.unwrap(), 0);
            assert_eq!(
                engine.reconcile_availability(None).await.unwrap().checked,
                2
            );
        }
        for original in untouched.iter().chain([&approved]) {
            assert_eq!(
                json!(engine.get_request(&original.id).await.unwrap().unwrap()),
                json!(original)
            );
        }
        // The worker must advance by stable IDs even while updates reorder
        // the visible request list and a page ends on an approved sibling.
        for i in 0..65 {
            let mut older = approved.clone();
            older.id = format!("batch-{i:03}");
            older.requested_by = older.id.clone();
            older.status = "approved".into();
            older.media_status = "processing".into();
            upsert_full_media_request(&db, &older).await.unwrap();
        }
        let sweep = engine.reconcile_availability(None).await.unwrap();
        assert_eq!((sweep.checked, sweep.transitioned_available), (67, 65));
        assert_eq!(
            engine
                .get_request("batch-064")
                .await
                .unwrap()
                .unwrap()
                .status,
            "available"
        );
        // A same-size overwrite retains both the device and inode. It cannot
        // fulfill a request for the indexed bytes after a library refresh.
        let installed = dir.path().join("installed.mkv");
        let before = monarr_storage::StorageEngine::inspect_file(&installed).unwrap();
        std::fs::write(&installed, b"changed").unwrap();
        let after = monarr_storage::StorageEngine::inspect_file(&installed).unwrap();
        assert_eq!(
            (before.dev, before.ino, before.size_bytes),
            (after.dev, after.ino, after.size_bytes)
        );
        engine.reconcile_availability(None).await.unwrap();
        assert_eq!(
            engine.get_request("hd").await.unwrap().unwrap().status,
            "approved"
        );
        assert_eq!(
            engine
                .get_request("batch-064")
                .await
                .unwrap()
                .unwrap()
                .status,
            "approved"
        );
        assert_eq!(
            engine
                .get_request("rejected")
                .await
                .unwrap()
                .unwrap()
                .status,
            "declined"
        );
        assert_eq!(std::fs::read(&installed).unwrap(), b"changed");
        std::fs::remove_file(&installed).unwrap();
        add_verified_file(&db, dir.path(), "shared", "ambiguous", "unknown").await;
        engine.reconcile_availability(None).await.unwrap();
        assert_eq!(
            engine.get_request("hd").await.unwrap().unwrap().status,
            "approved"
        );
    }

    #[tokio::test]
    async fn quotas_4k_slots_additive_seasons_availability_and_issues() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("seerr_full.db")).unwrap();
        let events = EventBus::default();
        let auth = test_auth(db.clone());

        let requester = auth
            .create_user(CreateUserInput {
                username: "bob".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("bob-password-123")),
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: Some(1),
                movie_quota_days: Some(7),
                tv_quota_limit: Some(2),
                tv_quota_days: Some(7),
                auto_approve_movies: false,
                auto_approve_tv: true,
                auto_approve_4k: false,
                allow_4k_requests: true,
                enabled: true,
            })
            .await
            .unwrap();

        let eng = RequestsEngine::new(RequestsModuleConfig::default(), db.clone(), events.clone());

        // 1. Movie request -> pending (not auto-approved), uses 1/1 movie quota.
        let mov_hd = eng
            .submit_user_request(
                &requester,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Dune".into(),
                    year: Some(2021),
                    tmdb_id: Some(438631),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: Some("https://image.tmdb.org/t/p/w500/dune.jpg".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(mov_hd.status, "pending");
        assert_eq!(mov_hd.tmdb_id, Some(438631));

        // Movie quota exhausted -> rejected even for 4K.
        let over_mov = eng
            .submit_user_request(
                &requester,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Dune".into(),
                    year: Some(2021),
                    tmdb_id: Some(438631),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: true,
                    note: None,
                    poster_url: None,
                },
            )
            .await;
        assert!(matches!(over_mov, Err(MonarrError::Policy(_))));

        // TV quota is independent (still 0/2 used)!
        let tv_s1 = eng
            .submit_user_request(
                &requester,
                SubmitRichRequestInput {
                    kind: MediaKind::Tv,
                    title: "Severance".into(),
                    year: Some(2022),
                    tmdb_id: Some(95396),
                    tvdb_id: Some(371980),
                    external_id: None,
                    season_numbers: Some(vec![1]),
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(tv_s1.status, "approved"); // auto_approve_tv = true!
        assert_eq!(tv_s1.season_numbers, Some(vec![1]));
        let tv_cat_id = tv_s1.catalog_item_id.clone().unwrap();

        // Duplicate S01 request fails, while additive S02 request succeeds!
        let dup_s1 = eng
            .submit_user_request(
                &requester,
                SubmitRichRequestInput {
                    kind: MediaKind::Tv,
                    title: "Severance".into(),
                    year: Some(2022),
                    tmdb_id: Some(95396),
                    tvdb_id: Some(371980),
                    external_id: None,
                    season_numbers: Some(vec![1]),
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await;
        assert!(matches!(dup_s1, Err(MonarrError::Policy(_))));

        let tv_s2 = eng
            .submit_user_request(
                &requester,
                SubmitRichRequestInput {
                    kind: MediaKind::Tv,
                    title: "Severance".into(),
                    year: Some(2022),
                    tmdb_id: Some(95396),
                    tvdb_id: Some(371980),
                    external_id: None,
                    season_numbers: Some(vec![1, 2]),
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .unwrap();
        // Only unrequested season 2 is kept!
        assert_eq!(tv_s2.season_numbers, Some(vec![2]));

        // Populate 2 aired episodes in Season 1 (1 available, 1 wanted) -> partially_available.
        let now = Utc::now();
        for (ep_num, status) in [(1, NodeStatus::Available), (2, NodeStatus::Wanted)] {
            add_verified_file(
                &db,
                dir.path(),
                &tv_cat_id,
                &format!("file-{ep_num}"),
                "Webdl-1080p",
            )
            .await;
            db.upsert_catalog_node(&CatalogNode {
                id: format!("ep-s1-{ep_num}"),
                catalog_item_id: tv_cat_id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Ep {ep_num}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(10)),
                status,
                cutoff_met: false,
                domain_meta: json!({"episode_file_id": format!("file-{ep_num}")}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let rep_partial = eng.reconcile_availability(Some(&tv_cat_id)).await.unwrap();
        assert_eq!(rep_partial.transitioned_partial, 1);
        let s1_after = eng.get_request(&tv_s1.id).await.unwrap().unwrap();
        assert_eq!(s1_after.status, "partially_available");

        // Mark Ep 2 available -> tv_s1 transitions to available!
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-s1-2".into(),
            catalog_item_id: tv_cat_id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Ep 2".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(10)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({"episode_file_id": "file-2"}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let rep_avail = eng.reconcile_availability(Some(&tv_cat_id)).await.unwrap();
        assert_eq!(rep_avail.transitioned_available, 1);
        let s1_done = eng.get_request(&tv_s1.id).await.unwrap().unwrap();
        assert_eq!(s1_done.status, "available");
        assert_eq!(s1_done.seasons_available, vec![1]);

        let missing_season =
            evaluate_catalog_availability(&db, &tv_cat_id, MediaKind::Tv, Some(&[1, 3]), false)
                .await
                .unwrap();
        assert_eq!(missing_season.status, "partially_available");
        let missing_variant =
            evaluate_catalog_availability(&db, &tv_cat_id, MediaKind::Tv, Some(&[1]), true)
                .await
                .unwrap();
        assert_eq!(missing_variant.status, "approved");

        // Approve Dune HD and add media_file -> reconciles to available.
        let approved_mov = eng
            .approve_request_with_options(
                &mov_hd.id,
                ApproveRequestOptions {
                    approved_by: Some("admin".into()),
                    quality_profile: Some("Remux-1080p".into()),
                    root_path: None,
                    override_exclusion: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(approved_mov.status, "approved");
        let mov_cid = approved_mov.catalog_item_id.clone().unwrap();
        add_verified_file(&db, dir.path(), &mov_cid, "mf-dune", "Remux-1080p").await;
        eng.reconcile_availability(Some(&mov_cid)).await.unwrap();
        let mov_done = eng.get_request(&mov_hd.id).await.unwrap().unwrap();
        assert_eq!(mov_done.status, "available");

        // Issue Tracker: report -> comment -> resolve -> reopen -> delete.
        let issue = eng
            .report_issue(ReportIssueInput {
                catalog_item_id: Some(tv_cat_id.clone()),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                tmdb_id: Some(95396),
                season_number: Some(1),
                episode_number: Some(2),
                issue_type: IssueType::Audio,
                message: "Audio out of sync after 12:00".into(),
                reported_by_user_id: Some(requester.id.clone()),
                reported_by_name: requester.username.clone(),
            })
            .await
            .unwrap();
        assert_eq!(issue.status, "open");

        let comment = eng
            .add_issue_comment(AddIssueCommentInput {
                issue_id: issue.id.clone(),
                user_id: None,
                author_name: "admin".into(),
                body: "Replacing with PROPERS release".into(),
            })
            .await
            .unwrap();
        assert_eq!(comment.issue_id, issue.id);

        let resolved = eng
            .resolve_issue(&issue.id, None, "admin", Some("Replaced with fixed audio"))
            .await
            .unwrap();
        assert_eq!(resolved.status, "resolved");
        assert!(resolved.resolved_at.is_some());

        let detail = eng.get_issue(&issue.id).await.unwrap().unwrap();
        assert_eq!(detail.comments.len(), 1);

        let reopened = eng.reopen_issue(&issue.id).await.unwrap();
        assert_eq!(reopened.status, "open");
        assert!(eng.delete_issue(&issue.id).await.unwrap());
    }

    #[tokio::test]
    async fn tv_nonconsecutive_seasons_reconcile_across_restart_and_missing_file() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("tv_seasons.db");
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RequestsEngine::new(Default::default(), db.clone(), events);
        let now = Utc::now();
        let cid = "tv-noncon";
        db.upsert_catalog_item(&CatalogItem {
            id: cid.into(),
            kind: MediaKind::Tv,
            title: "Noncon Show".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let unrelated_cid = "tv-unrelated";
        db.upsert_catalog_item(&CatalogItem {
            id: unrelated_cid.into(),
            kind: MediaKind::Tv,
            title: "Unrelated Show".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let pending = eng
            .submit_labeled_request(
                "pending",
                serde_json::from_value(json!({
                    "kind": "tv", "title": "Noncon Show", "season_numbers": [3, 1, 3]
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pending.season_numbers, Some(vec![1, 3]));
        for (id, status, media_status, approved_by) in [
            ("declined", "declined", "declined", None),
            ("approved", "approved", "processing", Some("moderator")),
        ] {
            let mut row = pending.clone();
            row.id = id.into();
            row.requested_by = id.into();
            row.status = status.into();
            row.media_status = media_status.into();
            row.approved_by = approved_by.map(str::to_owned);
            upsert_full_media_request(&db, &row).await.unwrap();
        }
        let mut unrelated = pending.clone();
        unrelated.id = "unrelated".into();
        unrelated.title = "Unrelated Show".into();
        unrelated.requested_by = "unrelated".into();
        unrelated.catalog_item_id = Some(unrelated_cid.into());
        unrelated.status = "approved".into();
        unrelated.media_status = "processing".into();
        unrelated.approved_by = Some("moderator".into());
        upsert_full_media_request(&db, &unrelated).await.unwrap();

        while rx.try_recv().is_ok() {}
        let take_request_updates = |rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>| {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                if let MonarrEvent::MediaRequestUpdated {
                    request_id,
                    kind,
                    title,
                    status,
                    requested_by,
                    actor,
                    reason,
                    ..
                } = ev
                {
                    assert_eq!(kind, MediaKind::Tv);
                    assert_eq!(title, "Noncon Show");
                    assert_eq!(requested_by, "approved");
                    assert_eq!(reason, None);
                    out.push((request_id, status, actor));
                }
            }
            out
        };

        let upsert_ep =
            |db: Database, id: &'static str, season: i32, ep: i32, status: NodeStatus| async move {
                db.upsert_catalog_node(&CatalogNode {
                    id: id.into(),
                    catalog_item_id: cid.into(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Episode,
                    index_number: Some(season),
                    secondary_index: Some(ep),
                    title: format!("S{season:02}E{ep:02}"),
                    monitored: true,
                    air_or_release_at: Some(now - ChronoDuration::days(10)),
                    status,
                    cutoff_met: status == NodeStatus::Available,
                    domain_meta: json!({"episode_file_id": id}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
            };

        add_verified_file(&db, dir.path(), cid, "s1e1", "Webdl-1080p").await;
        add_verified_file(&db, dir.path(), cid, "s3e1", "Webdl-1080p").await;
        upsert_ep(db.clone(), "s1e1", 1, 1, NodeStatus::Available).await;
        upsert_ep(db.clone(), "s3e1", 3, 1, NodeStatus::Available).await;
        upsert_ep(db.clone(), "s3e2", 3, 2, NodeStatus::Wanted).await;

        let partial = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!((partial.checked, partial.transitioned_partial), (1, 1));
        assert_eq!(
            take_request_updates(&mut rx),
            vec![(
                "approved".to_string(),
                "partially_available".to_string(),
                Some("availability_sync".to_string()),
            )]
        );
        let replay_partial = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(
            (replay_partial.checked, replay_partial.transitioned_partial),
            (1, 0)
        );
        assert!(take_request_updates(&mut rx).is_empty());

        let req = eng.get_request("approved").await.unwrap().unwrap();
        assert_eq!(
            (req.status.as_str(), req.seasons_available.as_slice()),
            ("partially_available", &[1][..])
        );
        assert_eq!(
            eng.get_request(&pending.id).await.unwrap().unwrap().status,
            "pending"
        );
        assert_eq!(
            eng.get_request("declined").await.unwrap().unwrap().status,
            "declined"
        );
        assert_eq!(
            eng.get_request("unrelated").await.unwrap().unwrap().status,
            "approved"
        );

        drop(eng);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RequestsEngine::new(Default::default(), db.clone(), events);
        add_verified_file(&db, dir.path(), cid, "s3e2", "Webdl-1080p").await;
        upsert_ep(db.clone(), "s3e2", 3, 2, NodeStatus::Available).await;

        let avail = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!((avail.checked, avail.transitioned_available), (1, 1));
        assert_eq!(
            take_request_updates(&mut rx),
            vec![(
                "approved".to_string(),
                "available".to_string(),
                Some("availability_sync".to_string()),
            )]
        );
        let replay_avail = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(
            (replay_avail.checked, replay_avail.transitioned_available),
            (1, 0)
        );
        assert!(take_request_updates(&mut rx).is_empty());

        let req = eng.get_request("approved").await.unwrap().unwrap();
        assert_eq!(
            (req.status.as_str(), req.seasons_available.as_slice()),
            ("available", &[1, 3][..])
        );
        assert_eq!(
            eng.get_request(&pending.id).await.unwrap().unwrap().status,
            "pending"
        );
        assert_eq!(
            eng.get_request("declined").await.unwrap().unwrap().status,
            "declined"
        );
        assert_eq!(
            eng.get_request("unrelated").await.unwrap().unwrap().status,
            "approved"
        );

        std::fs::remove_file(dir.path().join("s3e2.mkv")).unwrap();
        let regressed = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!((regressed.checked, regressed.transitioned_partial), (1, 1));
        assert_eq!(
            take_request_updates(&mut rx),
            vec![(
                "approved".to_string(),
                "partially_available".to_string(),
                Some("availability_sync".to_string()),
            )]
        );
        let replay_regressed = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(
            (
                replay_regressed.checked,
                replay_regressed.transitioned_partial
            ),
            (1, 0)
        );
        assert!(take_request_updates(&mut rx).is_empty());

        let req = eng.get_request("approved").await.unwrap().unwrap();
        assert_eq!(
            (req.status.as_str(), req.seasons_available.as_slice()),
            ("partially_available", &[1][..])
        );

        // Same-size file replacement must fail verified byte checks and place
        // the file on identity hold rather than trusting file counts.
        let s1e1_path = dir.path().join("s1e1.mkv");
        std::fs::write(&s1e1_path, b"changed").unwrap();
        eng.reconcile_availability(Some(cid)).await.unwrap();
        assert!(db.catalog_item_has_identity_hold(cid).await.unwrap());
        let after_s1_replace = eng.get_request("approved").await.unwrap().unwrap();
        assert_eq!(
            (
                after_s1_replace.status.as_str(),
                after_s1_replace.seasons_available.as_slice()
            ),
            ("partially_available", &[][..])
        );
        assert!(take_request_updates(&mut rx).is_empty());

        std::fs::remove_file(dir.path().join("s3e1.mkv")).unwrap();
        let lost_all = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(lost_all.checked, 1);
        assert_eq!(
            take_request_updates(&mut rx),
            vec![(
                "approved".to_string(),
                "approved".to_string(),
                Some("availability_sync".to_string()),
            )]
        );
        eng.reconcile_availability(Some(cid)).await.unwrap();
        assert!(take_request_updates(&mut rx).is_empty());

        let req = eng.get_request("approved").await.unwrap().unwrap();
        assert_eq!(
            (req.status.as_str(), req.media_status.as_str()),
            ("approved", "processing")
        );
        assert!(req.seasons_available.is_empty());
        assert_eq!(
            eng.get_request(&pending.id).await.unwrap().unwrap().status,
            "pending"
        );
        assert_eq!(
            eng.get_request("declined").await.unwrap().unwrap().status,
            "declined"
        );
        assert_eq!(
            eng.get_request("unrelated").await.unwrap().unwrap().status,
            "approved"
        );

        // Restart while s1e1 is on identity hold: no-op replay must not advance or emit.
        drop(eng);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RequestsEngine::new(Default::default(), db.clone(), events);
        assert!(db.catalog_item_has_identity_hold(cid).await.unwrap());
        let held_replay = eng.reconcile_availability(None).await.unwrap();
        assert_eq!(held_replay.checked, 2);
        assert_eq!(
            (
                held_replay.transitioned_available,
                held_replay.transitioned_partial
            ),
            (0, 0)
        );
        assert!(take_request_updates(&mut rx).is_empty());

        // Held reservation (provision='pending') across restart must not advance even with files.
        add_verified_file(&db, dir.path(), unrelated_cid, "unrel-s1e1", "Webdl-1080p").await;
        db.upsert_catalog_node(&CatalogNode {
            id: "unrel-s1e1".into(),
            catalog_item_id: unrelated_cid.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "S01E01".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(10)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({"episode_file_id": "unrel-s1e1"}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.with_conn({
            let ts = now.to_rfc3339();
            move |conn| {
                conn.execute(
                    "INSERT INTO request_reservations
                     (request_id, principal_kind, principal, idempotency_key, fingerprint, provision, created_at, updated_at)
                     VALUES ('unrelated', 'label', 'unrelated', NULL, 'fp-unrelated', 'pending', ?1, ?1)",
                    params![ts],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        drop(eng);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RequestsEngine::new(Default::default(), db.clone(), events);
        let held_res = eng
            .reconcile_availability(Some(unrelated_cid))
            .await
            .unwrap();
        assert_eq!((held_res.checked, held_res.transitioned_available), (0, 0));
        assert_eq!(
            eng.get_request("unrelated").await.unwrap().unwrap().status,
            "approved"
        );
        assert!(take_request_updates(&mut rx).is_empty());

        // Orphaned catalog_item_id (deleted while offline) must be skipped without advancing.
        db.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM request_reservations WHERE request_id = 'unrelated'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "DELETE FROM catalog_items WHERE id = ?1",
                params![unrelated_cid],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let orphan_sweep = eng.reconcile_availability(None).await.unwrap();
        assert_eq!(orphan_sweep.checked, 1);
        assert_eq!(
            (
                orphan_sweep.transitioned_available,
                orphan_sweep.transitioned_partial
            ),
            (0, 0)
        );
        assert_eq!(
            eng.get_request("unrelated").await.unwrap().unwrap().status,
            "approved"
        );
        assert!(take_request_updates(&mut rx).is_empty());

        // Stale revision must be rejected without advancing or emitting.
        let stale_err = eng
            .approve_request_with_options(
                &pending.id,
                ApproveRequestOptions {
                    expected_revision: Some(pending.updated_at - ChronoDuration::seconds(1)),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(stale_err, Err(MonarrError::Policy(_))));
        assert_eq!(
            eng.get_request(&pending.id).await.unwrap().unwrap().status,
            "pending"
        );
        assert!(take_request_updates(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn prelinked_inflight_request_is_skipped_until_settled() {
        use tokio::sync::Notify;

        struct PausingProvisioner {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl RequestCatalogProvisioner for PausingProvisioner {
            async fn provision_request(&self, req: &MediaRequestRecord) -> Result<String> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(req.catalog_item_id.clone().expect("prelinked catalog item"))
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cid = "prelinked-4k";
        db.upsert_catalog_item(&CatalogItem {
            id: cid.into(),
            kind: MediaKind::Movie,
            title: "Prelinked Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        add_verified_file(&db, dir.path(), cid, "uhd-prelinked", "WEBDL-2160p").await;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default())
            .with_provisioner(Arc::new(PausingProvisioner {
                entered: entered.clone(),
                release: release.clone(),
            }));

        let req = eng
            .submit_labeled_request(
                "tester",
                serde_json::from_value(json!({
                    "kind": "movie",
                    "title": "Prelinked Movie",
                    "year": 2024,
                    "is_4k": true,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req.status, "pending");
        assert_eq!(req.catalog_item_id.as_deref(), Some(cid));

        let approve_fut = eng.approve_request(&req.id);
        tokio::pin!(approve_fut);
        tokio::select! {
            _ = entered.notified() => {}
            res = &mut approve_fut => panic!("approve finished before provisioner paused: {res:?}"),
        }

        let during_inflight = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(during_inflight.checked, 0);
        assert_eq!(during_inflight.transitioned_available, 0);
        assert_eq!(
            eng.get_request(&req.id).await.unwrap().unwrap().status,
            "approved"
        );

        clear_catalog_link_for_deleted_item(&db, cid).await.unwrap();
        assert_eq!(
            eng.get_request(&req.id)
                .await
                .unwrap()
                .unwrap()
                .catalog_item_id
                .as_deref(),
            Some(cid)
        );

        release.notify_one();
        let settled = approve_fut.await.unwrap();
        assert_eq!(settled.status, "approved");

        let after_settled = eng.reconcile_availability(Some(cid)).await.unwrap();
        assert_eq!(after_settled.checked, 1);
        assert_eq!(after_settled.transitioned_available, 1);
        assert_eq!(
            eng.get_request(&req.id).await.unwrap().unwrap().status,
            "available"
        );

        clear_catalog_link_for_deleted_item(&db, cid).await.unwrap();
        assert!(eng
            .get_request(&req.id)
            .await
            .unwrap()
            .unwrap()
            .catalog_item_id
            .is_none());
    }

    #[tokio::test]
    async fn compat_request_snapshot_exceeds_default_500_cap_and_fails_closed_at_limit(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());

        let insert_range = |start: usize, end: usize| {
            db.with_conn(move |conn| {
                conn.execute_batch("BEGIN")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let res = (|| -> Result<()> {
                    let mut stmt = conn
                        .prepare(
                            "INSERT INTO media_requests(id, kind, title, requested_by, status, created_at, updated_at)
                             VALUES (?1, 'movie', ?2, 'tester', 'pending', ?3, ?3)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for i in start..end {
                        let id = format!("req-{i:05}");
                        let title = format!("Movie {i}");
                        let ts = format!(
                            "2026-01-01T{:02}:{:02}:{:02}Z",
                            i / 3600,
                            (i / 60) % 60,
                            i % 60
                        );
                        stmt.execute(params![id, title, ts])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    Ok(())
                })();
                match res {
                    Ok(()) => conn
                        .execute_batch("COMMIT")
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                    Err(e) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        return Err(e);
                    }
                }
                Ok(())
            })
        };

        insert_range(0, 550).await?;

        // Existing native list_requests remains capped at 500.
        assert_eq!(eng.list_requests().await?.len(), 500);

        // Snapshot returns all 550 requests ordered created_at DESC, id DESC.
        let snap = eng.compat_request_snapshot().await?;
        assert_eq!(snap.len(), 550);
        assert_eq!(snap.first().map(|r| r.id.as_str()), Some("req-00549"));
        assert_eq!(snap.last().map(|r| r.id.as_str()), Some("req-00000"));

        // Overflow beyond 10000 fails closed with no partial list.
        insert_range(550, COMPAT_REQUEST_SNAPSHOT_MAX + 1).await?;
        let err = eng.compat_request_snapshot().await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        Ok(())
    }

    #[tokio::test]
    async fn compat_user_request_snapshot_scopes_by_exact_id_and_denies_stale_or_invalid_over_reopen(
    ) -> Result<()> {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("compat_user_snapshot.db");
        let db = Database::open(&db_path)?;
        let auth = test_auth(db.clone());
        let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());

        let mk_user = |username: &str, role: UserRole| CreateUserInput {
            username: username.into(),
            email: None,
            display_name: Some("Shared Display".into()),
            password: None,
            role,
            permissions: None,
            movie_quota_limit: None,
            movie_quota_days: None,
            tv_quota_limit: None,
            tv_quota_days: None,
            auto_approve_movies: false,
            auto_approve_tv: false,
            auto_approve_4k: false,
            allow_4k_requests: false,
            enabled: true,
        };

        let user_a = auth
            .create_user(mk_user("user_a", UserRole::Requester))
            .await?;
        let user_b = auth
            .create_user(mk_user("user_b", UserRole::Manager))
            .await?;
        let user_c = auth
            .create_user(mk_user("user_c", UserRole::Requester))
            .await?;

        let req_a = eng
            .submit_user_request(
                &user_a,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Movie A".into(),
                    year: None,
                    tmdb_id: Some(101),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await?;
        let req_b = eng
            .submit_user_request(
                &user_b,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Movie B".into(),
                    year: None,
                    tmdb_id: Some(202),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await?;
        // Unmapped legacy row sharing requested_by / display name must stay invisible to all user snapshots.
        let req_legacy = eng
            .submit_labeled_request(
                "Shared Display",
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Legacy Movie".into(),
                    year: None,
                    tmdb_id: Some(303),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await?;
        db.with_conn({
            let a_id = req_a.id.clone();
            let b_id = req_b.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET requested_by = 'Shared Display' WHERE id IN (?1, ?2)",
                    params![a_id, b_id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;

        for bad in ["", "   ", " user_a", "user_a ", "user\na"] {
            let err = eng.compat_user_request_snapshot(bad).await.unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)));
        }
        assert!(matches!(
            eng.compat_user_request_snapshot("missing-user-id").await,
            Err(MonarrError::Policy(_))
        ));

        let snap_a = eng.compat_user_request_snapshot(&user_a.id).await?;
        assert_eq!(
            snap_a.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![req_a.id.as_str()]
        );
        let snap_b = eng.compat_user_request_snapshot(&user_b.id).await?;
        assert_eq!(
            snap_b.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![req_b.id.as_str()]
        );
        assert!(eng
            .compat_user_request_snapshot(&user_c.id)
            .await?
            .is_empty());

        let global = eng.compat_request_snapshot().await?;
        assert_eq!(global.len(), 3);
        assert!(global.iter().any(|r| r.id == req_legacy.id));

        auth.update_user(
            &user_b.id,
            UpdateUserInput {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await?;
        drop(eng);
        drop(auth);
        drop(db);

        let db = Database::open(&db_path)?;
        let eng = RequestsEngine::new(Default::default(), db, EventBus::default());
        let reopened_a = eng.compat_user_request_snapshot(&user_a.id).await?;
        assert_eq!(
            reopened_a.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![req_a.id.as_str()]
        );
        assert!(matches!(
            eng.compat_user_request_snapshot(&user_b.id).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(eng
            .compat_user_request_snapshot(&user_c.id)
            .await?
            .is_empty());
        assert!(matches!(
            eng.compat_user_request_snapshot("missing-user-id").await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn as59_as60_remakes_allowed_unprivileged_profile_blocked_and_atomic_own_delete(
    ) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("as59.db"))?;
        let auth = test_auth(db.clone());
        let eng = RequestsEngine::new(Default::default(), db, EventBus::default());
        let user = auth
            .create_user(CreateUserInput {
                username: "req_as59".into(),
                email: None,
                display_name: None,
                password: Some(monarr_core::SecretString::new("Pass!123456")),
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await?;

        // AS-59: distinct tmdb_ids with identical title "Dune" must both succeed.
        let r1 = eng
            .submit_user_request(
                &user,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Dune".into(),
                    year: None,
                    tmdb_id: Some(841),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await?;
        let r2 = eng
            .submit_user_request(
                &user,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Dune".into(),
                    year: None,
                    tmdb_id: Some(438631),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: None,
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await?;
        assert_ne!(r1.id, r2.id);

        // AS-60: unprivileged quality_profile override rejected.
        let err = eng
            .submit_user_request(
                &user,
                SubmitRichRequestInput {
                    kind: MediaKind::Movie,
                    title: "Other".into(),
                    year: None,
                    tmdb_id: Some(999),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    quality_profile: Some("remux".into()),
                    root_path: None,
                    is_4k: false,
                    note: None,
                    poster_url: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // AS-60: atomic delete_own_pending_request deletes pending own request once.
        assert!(eng.delete_own_pending_request(&r1.id, &user.id).await?);
        assert!(!eng.delete_own_pending_request(&r1.id, &user.id).await?);
        Ok(())
    }
}
