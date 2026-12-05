pub mod auth;
pub mod issues;

pub use auth::{
    AuthService, CreateInviteInput, CreateUserInput, IssuedSession, PasswordHasher,
    Pbkdf2PasswordHasher, Permission, PermissionFlags, PlexUserLinkInput, RedeemInviteInput,
    SeerrUserRecord, SessionConfig, SessionRecord, UpdateUserInput, UserInviteRecord,
    UserInviteRedemptionRecord, UserRole,
};
pub use issues::{
    AddIssueCommentInput, IssueListFilter, IssueStatus, IssueType, IssuesService, MediaIssueDetail,
    ReportIssueInput,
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
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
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
    pub approved_by: Option<String>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    #[serde(default)]
    pub override_exclusion: bool,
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
        let cfg = self.current_cfg();
        let title = input.title.trim();
        if title.is_empty() {
            return Err(MonarrError::Parse("request title cannot be empty".into()));
        }
        let user_label = if input.requested_by.trim().is_empty() {
            "anonymous".to_string()
        } else {
            input.requested_by.trim().to_string()
        };

        let week_ago = Utc::now() - ChronoDuration::days(7);
        let user_recent = self
            .db
            .count_user_requests_since(&user_label, week_ago)
            .await?;
        if user_recent >= usize::try_from(cfg.default_weekly_quota).unwrap_or(10) {
            return Err(MonarrError::Policy(format!(
                "user '{user_label}' reached weekly request quota ({})",
                cfg.default_weekly_quota
            )));
        }

        if let Some(dup) = self
            .db
            .find_active_duplicate_request(input.kind, title, input.external_id.as_deref())
            .await?
        {
            return Err(MonarrError::Policy(format!(
                "duplicate active request '{}' (status: {})",
                dup.title, dup.status
            )));
        }

        let ext_norm = input
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tmdb_id = parse_tmdb_id_from_external(ext_norm, input.kind);
        let tvdb_id = parse_tvdb_id_from_external(ext_norm);
        let catalog = self.db.list_catalog_items(Some(input.kind)).await?;
        let existing_item = catalog
            .iter()
            .find(|c| {
                c.title.eq_ignore_ascii_case(title)
                    || ext_norm.is_some_and(|eid| c.external_id.as_deref() == Some(eid))
            })
            .cloned();

        let now = Utc::now();
        let is_already_available = existing_item
            .as_ref()
            .is_some_and(|c| c.status == "available");
        let auto_approve = cfg.auto_approve_default
            || (input.kind == MediaKind::Movie && cfg.auto_approve_movies)
            || (input.kind == MediaKind::Tv && cfg.auto_approve_tv);

        let (initial_status, initial_media_status) = if is_already_available {
            ("available".to_string(), "available".to_string())
        } else if auto_approve {
            ("approved".to_string(), "processing".to_string())
        } else {
            ("pending".to_string(), "pending".to_string())
        };

        let mut rec = MediaRequestRecord {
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
            season_numbers: None,
            seasons_available: Vec::new(),
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            approved_by: if auto_approve && !is_already_available {
                Some("auto".to_string())
            } else {
                None
            },
            declined_reason: None,
            media_status: initial_media_status,
            plex_rating_key: None,
            poster_url: None,
            year: None,
        };

        if rec.status == "approved" && rec.catalog_item_id.is_none() {
            let outcome = self.provision_request_with_outcome(&rec, false).await?;
            if outcome.blocked_by_exclusion {
                rec.status = "pending".to_string();
                rec.media_status = "pending".to_string();
                rec.approved_by = None;
                rec.note = outcome.message.or_else(|| {
                    Some("Blocked by import exclusion; admin override required".to_string())
                });
            } else {
                rec.catalog_item_id = Some(outcome.catalog_item_id);
            }
        }

        upsert_full_media_request(&self.db, &rec).await?;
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

        // Enforce sliding-window Movie/TV quota (Admins bypass quotas).
        if !user.is_admin() {
            let quota = self.get_user_quota_status(user).await?;
            match input.kind {
                MediaKind::Movie => {
                    if let Some(limit) = quota.movie_limit {
                        if quota.movie_used >= usize::try_from(limit).unwrap_or(usize::MAX) {
                            return Err(MonarrError::Policy(format!(
                                "movie request quota reached ({}/{} in {} days)",
                                quota.movie_used, limit, quota.movie_days
                            )));
                        }
                    }
                }
                MediaKind::Tv => {
                    if let Some(limit) = quota.tv_limit {
                        if quota.tv_used >= usize::try_from(limit).unwrap_or(usize::MAX) {
                            return Err(MonarrError::Policy(format!(
                                "TV request quota reached ({}/{} in {} days)",
                                quota.tv_used, limit, quota.tv_days
                            )));
                        }
                    }
                }
                _ => {
                    let limit = cfg.default_weekly_quota;
                    let since = Utc::now() - ChronoDuration::days(7);
                    let used = count_user_requests_for_kind_since(
                        &self.db,
                        &user.id,
                        &user.username,
                        input.kind,
                        since,
                    )
                    .await?;
                    if used >= usize::try_from(limit).unwrap_or(usize::MAX) {
                        return Err(MonarrError::Policy(format!(
                            "weekly request quota reached ({used}/{limit})"
                        )));
                    }
                }
            }
        }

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

        // Check existing matching requests on the same 4K tier.
        let matching_requests = find_matching_requests_for_slot(
            &self.db,
            input.kind,
            title,
            tmdb_id,
            external_id.as_deref(),
            input.is_4k,
        )
        .await?;

        let existing_catalog = self
            .find_matching_catalog_item(input.kind, title, tmdb_id, tvdb_id, external_id.as_deref())
            .await?;

        // Duplicate / already-available guard + additive TV season filtering.
        let mut requested_seasons: Option<Vec<i32>> = input
            .season_numbers
            .map(|list| {
                let set: BTreeSet<i32> = list.into_iter().filter(|&s| s >= 0).collect();
                set.into_iter().collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());

        if input.kind == MediaKind::Tv {
            let mut covered_seasons: BTreeSet<i32> = BTreeSet::new();
            for prev in &matching_requests {
                if matches!(
                    prev.status.as_str(),
                    "pending" | "approved" | "processing" | "partially_available" | "available"
                ) {
                    if let Some(ref seasons) = prev.season_numbers {
                        covered_seasons.extend(seasons.iter().copied());
                    } else if prev.season_numbers.is_none() && requested_seasons.is_none() {
                        return Err(MonarrError::Policy(format!(
                            "TV show '{}' already has an active or available request (status: {})",
                            prev.title, prev.status
                        )));
                    }
                    covered_seasons.extend(prev.seasons_available.iter().copied());
                }
            }
            if !input.is_4k {
                if let Some(ref cat) = existing_catalog {
                    let avail = available_tv_seasons_in_catalog(&self.db, &cat.id).await?;
                    covered_seasons.extend(avail);
                }
            }

            if let Some(ref wanted) = requested_seasons {
                let remaining: Vec<i32> = wanted
                    .iter()
                    .copied()
                    .filter(|s| !covered_seasons.contains(s))
                    .collect();
                if remaining.is_empty() {
                    return Err(MonarrError::Policy(format!(
                        "all requested seasons for '{}' are already requested or available",
                        title
                    )));
                }
                requested_seasons = Some(remaining);
            } else if !matching_requests
                .iter()
                .all(|r| matches!(r.status.as_str(), "declined" | "failed"))
            {
                return Err(MonarrError::Policy(format!(
                    "duplicate active or available request for '{}'",
                    title
                )));
            }
        } else {
            if let Some(prev) = matching_requests.iter().find(|r| {
                matches!(
                    r.status.as_str(),
                    "pending" | "approved" | "processing" | "available"
                )
            }) {
                return Err(MonarrError::Policy(format!(
                    "request for '{}' ({}) already exists with status '{}'",
                    prev.title,
                    if input.is_4k { "4K" } else { "HD" },
                    prev.status
                )));
            }
            if !input.is_4k {
                if let Some(ref cat) = existing_catalog {
                    if cat.status == "available" {
                        return Err(MonarrError::Policy(format!(
                            "'{}' is already available in library",
                            cat.title
                        )));
                    }
                }
            }
        }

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

        let resolved_profile = input
            .quality_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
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
        let mut rec = MediaRequestRecord {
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

        if auto_approve {
            let outcome = self.provision_request_with_outcome(&rec, false).await?;
            if outcome.blocked_by_exclusion {
                rec.status = "pending".to_string();
                rec.media_status = "pending".to_string();
                rec.approved_by = None;
                rec.note = outcome.message.or_else(|| {
                    Some("Blocked by import exclusion; admin override required".to_string())
                });
            } else {
                rec.catalog_item_id = Some(outcome.catalog_item_id);
            }
        }

        upsert_full_media_request(&self.db, &rec).await?;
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

    pub async fn get_user_quota_status(&self, user: &SeerrUserRecord) -> Result<UserQuotaStatus> {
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
        let movie_days = user.movie_quota_days.max(1);
        let tv_days = user.tv_quota_days.max(1);
        let movie_since = Utc::now() - ChronoDuration::days(i64::from(movie_days));
        let tv_since = Utc::now() - ChronoDuration::days(i64::from(tv_days));

        let movie_used = count_user_requests_for_kind_since(
            &self.db,
            &user.id,
            &user.username,
            MediaKind::Movie,
            movie_since,
        )
        .await?;
        let tv_used = count_user_requests_for_kind_since(
            &self.db,
            &user.id,
            &user.username,
            MediaKind::Tv,
            tv_since,
        )
        .await?;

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
        opts: ApproveRequestOptions,
    ) -> Result<MediaRequestRecord> {
        let mut req = get_full_media_request(&self.db, request_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;

        if let Some(qp) = opts
            .quality_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req.quality_profile = Some(qp.to_string());
        }
        if let Some(rp) = opts
            .root_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req.root_path = Some(rp.to_string());
        }

        if req.catalog_item_id.is_none() || opts.override_exclusion {
            let outcome = self
                .provision_request_with_outcome(&req, opts.override_exclusion)
                .await?;
            if outcome.blocked_by_exclusion {
                return Err(MonarrError::Policy(outcome.message.unwrap_or_else(|| {
                    "blocked by import exclusion; pass override_exclusion=true to approve".into()
                })));
            }
            req.catalog_item_id = Some(outcome.catalog_item_id);
        }

        let now = Utc::now();
        req.status = "approved".to_string();
        req.media_status = "processing".to_string();
        req.approved_by = opts
            .approved_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| Some("admin".to_string()));
        req.declined_reason = None;
        req.updated_at = now;
        upsert_full_media_request(&self.db, &req).await?;

        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: req.id.clone(),
            kind: req.kind,
            title: req.title.clone(),
            status: "approved".to_string(),
            requested_by: req.requested_by.clone(),
            actor: req.approved_by.clone(),
            reason: None,
            at: now,
        });
        Ok(req)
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
        let mut req = get_full_media_request(&self.db, request_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;
        let now = Utc::now();
        req.status = "declined".to_string();
        req.media_status = "declined".to_string();
        req.declined_reason = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        req.updated_at = now;
        upsert_full_media_request(&self.db, &req).await?;

        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: req.id.clone(),
            kind: req.kind,
            title: req.title.clone(),
            status: "declined".to_string(),
            requested_by: req.requested_by.clone(),
            actor: actor.map(ToOwned::to_owned),
            reason: req.declined_reason.clone(),
            at: now,
        });
        Ok(req)
    }

    pub async fn mark_request_failed(
        &self,
        request_id: &str,
        reason: Option<&str>,
    ) -> Result<MediaRequestRecord> {
        let mut req = get_full_media_request(&self.db, request_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;
        let now = Utc::now();
        req.status = "failed".to_string();
        req.media_status = "failed".to_string();
        req.declined_reason = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        req.updated_at = now;
        upsert_full_media_request(&self.db, &req).await?;

        self.events.publish(MonarrEvent::MediaRequestUpdated {
            request_id: req.id.clone(),
            kind: req.kind,
            title: req.title.clone(),
            status: "failed".to_string(),
            requested_by: req.requested_by.clone(),
            actor: None,
            reason: req.declined_reason.clone(),
            at: now,
        });
        Ok(req)
    }

    pub async fn delete_request(&self, request_id: &str) -> Result<bool> {
        self.db.delete_media_request(request_id).await
    }

    pub async fn mark_fulfilled_for_item(&self, catalog_item_id: &str) -> Result<usize> {
        let requests = self.list_requests().await?;
        let mut updated = 0usize;
        let now = Utc::now();
        for mut req in requests {
            if req.catalog_item_id.as_deref() == Some(catalog_item_id) && req.status != "available"
            {
                req.status = "available".to_string();
                req.media_status = "available".to_string();
                req.updated_at = now;
                upsert_full_media_request(&self.db, &req).await?;
                self.events.publish(MonarrEvent::MediaRequestUpdated {
                    request_id: req.id.clone(),
                    kind: req.kind,
                    title: req.title.clone(),
                    status: "available".to_string(),
                    requested_by: req.requested_by.clone(),
                    actor: Some("system".to_string()),
                    reason: None,
                    at: now,
                });
                updated += 1;
            }
        }
        Ok(updated)
    }

    /// Reconcile request availability (`processing`, `partially_available`, `available`) against
    /// `catalog_nodes`, `media_files`, `transfer_bindings`, and `plex_items`.
    pub async fn reconcile_availability(
        &self,
        catalog_item_id: Option<&str>,
    ) -> Result<AvailabilityReconcileReport> {
        let requests = self.list_requests().await?;
        let mut report = AvailabilityReconcileReport::default();
        let now = Utc::now();

        for mut req in requests {
            if matches!(req.status.as_str(), "pending" | "declined" | "failed") {
                continue;
            }
            if let Some(target_cid) = catalog_item_id {
                if req.catalog_item_id.as_deref() != Some(target_cid) {
                    continue;
                }
            }
            let Some(ref cid) = req.catalog_item_id else {
                continue;
            };
            report.checked += 1;

            let eval = evaluate_catalog_availability(
                &self.db,
                cid,
                req.kind,
                req.season_numbers.as_deref(),
            )
            .await?;

            let changed = req.status != eval.status
                || req.media_status != eval.media_status
                || req.seasons_available != eval.seasons_available
                || (eval.plex_rating_key.is_some() && req.plex_rating_key != eval.plex_rating_key);

            if !changed {
                continue;
            }

            let prev_status = req.status.clone();
            req.status = eval.status.clone();
            req.media_status = eval.media_status.clone();
            req.seasons_available = eval.seasons_available;
            if eval.plex_rating_key.is_some() {
                req.plex_rating_key = eval.plex_rating_key;
            }
            req.updated_at = now;
            upsert_full_media_request(&self.db, &req).await?;

            if req.status != prev_status {
                match req.status.as_str() {
                    "available" => report.transitioned_available += 1,
                    "partially_available" => report.transitioned_partial += 1,
                    "processing" => report.transitioned_processing += 1,
                    _ => {}
                }
                self.events.publish(MonarrEvent::MediaRequestUpdated {
                    request_id: req.id.clone(),
                    kind: req.kind,
                    title: req.title.clone(),
                    status: req.status.clone(),
                    requested_by: req.requested_by.clone(),
                    actor: Some("availability_sync".to_string()),
                    reason: None,
                    at: now,
                });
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
        tmdb_id: Option<u64>,
        tvdb_id: Option<u64>,
        external_id: Option<&str>,
    ) -> Result<Option<CatalogItem>> {
        let catalog = self.db.list_catalog_items(Some(kind)).await?;
        if let Some(tid) = tmdb_id {
            let tid_s = tid.to_string();
            let tmdb_pref = format!("tmdb:{tid}");
            if let Some(found) = catalog.iter().find(|c| {
                c.external_id.as_deref() == Some(tid_s.as_str())
                    || c.external_id.as_deref() == Some(tmdb_pref.as_str())
            }) {
                return Ok(Some(found.clone()));
            }
            if let Some(cid) = find_catalog_id_by_external_scheme(&self.db, "tmdb", &tid_s).await? {
                if let Some(found) = catalog.into_iter().find(|c| c.id == cid) {
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
        if let Some(tvid) = tvdb_id {
            let tvid_s = tvid.to_string();
            let tvdb_pref = format!("tvdb:{tvid}");
            if let Some(found) = catalog.iter().find(|c| {
                c.external_id.as_deref() == Some(tvid_s.as_str())
                    || c.external_id.as_deref() == Some(tvdb_pref.as_str())
            }) {
                return Ok(Some(found.clone()));
            }
        }
        Ok(catalog.into_iter().find(|c| {
            c.title.eq_ignore_ascii_case(title)
                || external_id.is_some_and(|eid| c.external_id.as_deref() == Some(eid))
        }))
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
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::FileImported { catalog_item_id, .. }) => {
                            let report = self.reconcile_availability(Some(&catalog_item_id)).await;
                            if report.as_ref().is_ok_and(|r| r.checked == 0) {
                                let _ = self.mark_fulfilled_for_item(&catalog_item_id).await;
                            }
                        }
                        Ok(MonarrEvent::PlexLibrarySynced { .. }) => {
                            let _ = self.reconcile_availability(None).await;
                        }
                        Ok(MonarrEvent::CatalogItemDeleted { catalog_item_id, .. }) => {
                            let _ = clear_catalog_link_for_deleted_item(&self.db, &catalog_item_id).await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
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
 FROM media_requests";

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
    let r = req.clone();
    let seasons_req_json = r
        .season_numbers
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let seasons_avail_json =
        serde_json::to_string(&r.seasons_available).unwrap_or_else(|_| "[]".to_string());
    db.with_conn(move |conn| {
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
                year = excluded.year",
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
    })
    .await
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

pub async fn list_full_media_requests(
    db: &Database,
    filter: &RequestListFilter,
) -> Result<Vec<MediaRequestRecord>> {
    let f = filter.clone();
    let limit = f.limit.unwrap_or(500).clamp(1, 2000);
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "{FULL_REQUEST_SELECT_SQL} ORDER BY created_at DESC LIMIT ?1"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(
                params![i64::try_from(limit).unwrap_or(500)],
                map_full_request_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            let rec = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(ref st) = f.status {
                if !rec.status.eq_ignore_ascii_case(st.trim()) {
                    continue;
                }
            }
            if let Some(kind) = f.kind {
                if rec.kind != kind {
                    continue;
                }
            }
            if let Some(ref uid) = f.user_id {
                if rec.user_id.as_deref() != Some(uid.as_str()) {
                    continue;
                }
            }
            if let Some(is_4k) = f.is_4k {
                if rec.is_4k != is_4k {
                    continue;
                }
            }
            out.push(rec);
        }
        Ok(out)
    })
    .await
}

async fn count_user_requests_for_kind_since(
    db: &Database,
    user_id: &str,
    username: &str,
    kind: MediaKind,
    since: DateTime<Utc>,
) -> Result<usize> {
    let uid = user_id.to_string();
    let uname = username.to_string();
    let kind_s = kind.as_str().to_string();
    let since_s = since.to_rfc3339();
    db.with_conn(move |conn| {
        let c: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM media_requests
                 WHERE (user_id = ?1 OR (user_id IS NULL AND requested_by = ?2))
                   AND kind = ?3
                   AND created_at >= ?4
                   AND status NOT IN ('declined', 'failed')",
                params![uid, uname, kind_s, since_s],
                |row| row.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(usize::try_from(c).unwrap_or(0))
    })
    .await
}

async fn find_matching_requests_for_slot(
    db: &Database,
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
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(&format!(
                "{FULL_REQUEST_SELECT_SQL}
                 WHERE kind = ?1 AND is_4k = ?2
                   AND (
                       (?3 IS NOT NULL AND tmdb_id = ?3)
                    OR (?4 IS NOT NULL AND external_id = ?4)
                    OR lower(trim(title)) = lower(?5)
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
    })
    .await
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

async fn available_tv_seasons_in_catalog(db: &Database, catalog_item_id: &str) -> Result<Vec<i32>> {
    let cid = catalog_item_id.to_string();
    let now_s = Utc::now().to_rfc3339();
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT index_number,
                        SUM(CASE WHEN air_or_release_at IS NULL OR air_or_release_at <= ?2 THEN 1 ELSE 0 END) AS aired,
                        SUM(CASE WHEN (air_or_release_at IS NULL OR air_or_release_at <= ?2) AND status = 'available' THEN 1 ELSE 0 END) AS avail
                 FROM catalog_nodes
                 WHERE catalog_item_id = ?1 AND node_kind = 'episode' AND index_number IS NOT NULL AND index_number > 0
                 GROUP BY index_number",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![cid, now_s], |r| {
                let s: i32 = r.get(0)?;
                let aired: i64 = r.get(1)?;
                let avail: i64 = r.get(2)?;
                Ok((s, aired, avail))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            let (season, aired, avail) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            if aired > 0 && avail >= aired {
                out.push(season);
            }
        }
        Ok(out)
    })
    .await
}

struct AvailabilityEval {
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
) -> Result<AvailabilityEval> {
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
                    "SELECT index_number, status, air_or_release_at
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
                    ))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut by_season: std::collections::BTreeMap<i32, (usize, usize)> =
                std::collections::BTreeMap::new();
            for r in rows {
                let (season_opt, status, air_at) =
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
                if status == "available" {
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

            let (status, media_status) = if aired_total > 0 && aired_avail >= aired_total {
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

        // Movies / other single-item media:
        let file_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM media_files WHERE catalog_item_id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let item_status: Option<String> = conn
            .query_row(
                "SELECT status FROM catalog_items WHERE id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);

        let is_available = if plex_configured {
            plex_rating_key.is_some()
                && (file_count > 0 || item_status.as_deref() == Some("available"))
        } else {
            file_count > 0 || item_status.as_deref() == Some("available")
        };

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
             WHERE catalog_item_id = ?1",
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
                domain_meta: json!({}),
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
            domain_meta: json!({}),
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

        // Approve Dune HD and add media_file -> reconciles to available.
        let approved_mov = eng
            .approve_request_with_options(
                &mov_hd.id,
                ApproveRequestOptions {
                    approved_by: Some("admin".into()),
                    quality_profile: Some("Remux-1080p".into()),
                    root_path: None,
                    override_exclusion: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(approved_mov.status, "approved");
        let mov_cid = approved_mov.catalog_item_id.clone().unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-dune".into(),
            catalog_item_id: mov_cid.clone(),
            path: PathBuf::from("/movies/Dune.mkv"),
            size_bytes: 1024,
            dev: 1,
            ino: 99,
            quality_label: "Remux-1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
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
}
