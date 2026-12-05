use argon2::password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier as _, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{MonarrError, Result, SecretString, SecretVault, UserRole as CoreUserRole};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use rand::Rng;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use std::sync::Arc;
use tokio::sync::Semaphore;
use uuid::Uuid;

const PBKDF2_ITERATIONS: u32 = 600_000;
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;
const SESSION_TOKEN_BYTES: usize = 32;
const MAX_PASSWORD_LEN: usize = 1024;
const MIN_PASSWORD_LEN: usize = 8;
const KDF_ACQUIRE_TIMEOUT_SECS: u64 = 5;

/// Granular Seerr-compatible user roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserRole {
    Admin,
    Manager,
    #[default]
    Requester,
    Viewer,
}

impl UserRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Manager => "manager",
            Self::Requester => "requester",
            Self::Viewer => "viewer",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "admin" => Self::Admin,
            "manager" => Self::Manager,
            "viewer" => Self::Viewer,
            _ => Self::Requester,
        }
    }

    pub fn to_core_role(&self) -> CoreUserRole {
        match self {
            Self::Admin => CoreUserRole::Admin,
            Self::Manager => CoreUserRole::AutoApprove,
            Self::Requester | Self::Viewer => CoreUserRole::Requester,
        }
    }
}

impl From<CoreUserRole> for UserRole {
    fn from(role: CoreUserRole) -> Self {
        match role {
            CoreUserRole::Admin => Self::Admin,
            CoreUserRole::AutoApprove | CoreUserRole::Requester => Self::Requester,
        }
    }
}

/// Individual RBAC permission flags for multi-user portal access control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    AutoApprove,
    AutoApprove4k,
    Request,
    Request4k,
    ManageIssues,
    ManageUsers,
    ManageRequests,
    Admin,
}

impl Permission {
    pub const fn bit(self) -> u32 {
        match self {
            Self::Request => 1 << 0,
            Self::Request4k => 1 << 1,
            Self::AutoApprove => 1 << 2,
            Self::AutoApprove4k => 1 << 3,
            Self::ManageIssues => 1 << 4,
            Self::ManageRequests => 1 << 5,
            Self::ManageUsers => 1 << 6,
            Self::Admin => 1 << 7,
        }
    }
}

/// Compact bitflags representation of granular user permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PermissionFlags(pub u32);

impl PermissionFlags {
    pub const NONE: Self = Self(0);
    pub const REQUEST: Self = Self(Permission::Request.bit());
    pub const REQUEST_4K: Self = Self(Permission::Request4k.bit());
    pub const AUTO_APPROVE: Self = Self(Permission::AutoApprove.bit());
    pub const AUTO_APPROVE_4K: Self = Self(Permission::AutoApprove4k.bit());
    pub const MANAGE_ISSUES: Self = Self(Permission::ManageIssues.bit());
    pub const MANAGE_REQUESTS: Self = Self(Permission::ManageRequests.bit());
    pub const MANAGE_USERS: Self = Self(Permission::ManageUsers.bit());
    pub const ADMIN: Self = Self(Permission::Admin.bit());

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn contains(self, perm: Permission) -> bool {
        (self.0 & Permission::Admin.bit()) != 0 || (self.0 & perm.bit()) != 0
    }

    pub const fn has_raw_bit(self, perm: Permission) -> bool {
        (self.0 & perm.bit()) != 0
    }

    pub fn grant(&mut self, perm: Permission) {
        self.0 |= perm.bit();
    }

    pub fn revoke(&mut self, perm: Permission) {
        self.0 &= !perm.bit();
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn default_for_role(role: UserRole) -> Self {
        match role {
            UserRole::Admin => Self(
                Permission::Admin.bit()
                    | Permission::ManageUsers.bit()
                    | Permission::ManageRequests.bit()
                    | Permission::ManageIssues.bit()
                    | Permission::Request.bit()
                    | Permission::Request4k.bit()
                    | Permission::AutoApprove.bit()
                    | Permission::AutoApprove4k.bit(),
            ),
            UserRole::Manager => Self(
                Permission::ManageRequests.bit()
                    | Permission::ManageIssues.bit()
                    | Permission::Request.bit()
                    | Permission::Request4k.bit()
                    | Permission::AutoApprove.bit()
                    | Permission::AutoApprove4k.bit(),
            ),
            UserRole::Requester => Self(Permission::Request.bit()),
            UserRole::Viewer => Self::NONE,
        }
    }

    pub fn to_names(self) -> Vec<&'static str> {
        let all = [
            (Permission::Admin, "admin"),
            (Permission::ManageUsers, "manage_users"),
            (Permission::ManageRequests, "manage_requests"),
            (Permission::ManageIssues, "manage_issues"),
            (Permission::Request, "request"),
            (Permission::Request4k, "request_4k"),
            (Permission::AutoApprove, "auto_approve"),
            (Permission::AutoApprove4k, "auto_approve_4k"),
        ];
        all.into_iter()
            .filter(|(p, _)| self.has_raw_bit(*p))
            .map(|(_, name)| name)
            .collect()
    }
}

/// Pluggable password hashing trait so `monarr-web` (which links `argon2`) can inject
/// an Argon2id hasher in Stage 3 while `monarr-arr` provides a FIPS-grade `ring::pbkdf2` default.
#[async_trait]
pub trait PasswordHasher: Send + Sync {
    fn algorithm_id(&self) -> &'static str;
    async fn hash_password(&self, password: &str) -> Result<String>;
    async fn verify_password(&self, password: &str, encoded_hash: &str) -> Result<bool>;
}

/// Serialized Argon2id PHC password hasher backed by `argon2` and bounded by `Semaphore(1)`
/// (19 MiB memory cost for 256 MiB container safety). Seamlessly verifies legacy `$pbkdf2-sha256$`
/// PHC hashes on login so existing accounts upgrade transparently without lockout.
#[derive(Clone)]
pub struct Argon2idPasswordHasher {
    mem_kib: u32,
    iterations: u32,
    parallelism: u32,
    sem: Arc<Semaphore>,
    rng: SystemRandom,
}

impl Default for Argon2idPasswordHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Argon2idPasswordHasher {
    pub fn new() -> Self {
        Self {
            mem_kib: 19_456,
            iterations: 2,
            parallelism: 1,
            sem: Arc::new(Semaphore::new(1)),
            rng: SystemRandom::new(),
        }
    }

    /// Lightweight Argon2id preset strictly for fast unit tests.
    pub fn for_tests() -> Self {
        Self {
            mem_kib: 256,
            iterations: 1,
            parallelism: 1,
            sem: Arc::new(Semaphore::new(1)),
            rng: SystemRandom::new(),
        }
    }
}

#[async_trait]
impl PasswordHasher for Argon2idPasswordHasher {
    fn algorithm_id(&self) -> &'static str {
        "argon2id"
    }

    async fn hash_password(&self, password: &str) -> Result<String> {
        validate_password_bounds(password)?;
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(KDF_ACQUIRE_TIMEOUT_SECS),
            Arc::clone(&self.sem).acquire_owned(),
        )
        .await
        .map_err(|_| MonarrError::Policy("password hashing busy; retry shortly".into()))?
        .map_err(|_| MonarrError::Internal("password semaphore closed".into()))?;

        let pw = password.as_bytes().to_vec();
        let mem_kib = self.mem_kib;
        let iterations = self.iterations;
        let parallelism = self.parallelism;
        let rng = self.rng.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut salt_bytes = [0u8; SALT_LEN];
            rng.fill(&mut salt_bytes)
                .map_err(|_| MonarrError::Internal("CSPRNG failure generating salt".into()))?;
            let salt = SaltString::encode_b64(&salt_bytes)
                .map_err(|e| MonarrError::Internal(format!("argon2 salt encode: {e}")))?;
            let params = Params::new(mem_kib, iterations, parallelism, None)
                .map_err(|e| MonarrError::Internal(format!("argon2 params: {e}")))?;
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            argon2
                .hash_password(&pw, &salt)
                .map(|h| h.to_string())
                .map_err(|e| MonarrError::Internal(format!("argon2 hash: {e}")))
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("password hashing task panicked: {e}")))?
    }

    async fn verify_password(&self, password: &str, encoded_hash: &str) -> Result<bool> {
        if password.is_empty() || password.len() > MAX_PASSWORD_LEN {
            return Ok(false);
        }
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(KDF_ACQUIRE_TIMEOUT_SECS),
            Arc::clone(&self.sem).acquire_owned(),
        )
        .await
        .map_err(|_| MonarrError::Policy("password verification busy; retry shortly".into()))?
        .map_err(|_| MonarrError::Internal("password semaphore closed".into()))?;

        let pw = password.as_bytes().to_vec();
        let encoded = encoded_hash.to_string();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if encoded.starts_with("$pbkdf2-sha256$") {
                return verify_pbkdf2_phc(&pw, &encoded);
            }
            let Ok(parsed) = PasswordHash::new(&encoded) else {
                return Ok(false);
            };
            Ok(Argon2::default().verify_password(&pw, &parsed).is_ok())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("password verify task panicked: {e}")))?
    }
}

/// Serialized PBKDF2-HMAC-SHA256 PHC password hasher backed by `ring` and bounded by `Semaphore(1)`.
#[derive(Clone)]
pub struct Pbkdf2PasswordHasher {
    iterations: u32,
    sem: Arc<Semaphore>,
    rng: SystemRandom,
}

impl Default for Pbkdf2PasswordHasher {
    fn default() -> Self {
        Self::new(PBKDF2_ITERATIONS)
    }
}

impl Pbkdf2PasswordHasher {
    pub fn new(iterations: u32) -> Self {
        Self {
            iterations: iterations.max(10_000),
            sem: Arc::new(Semaphore::new(1)),
            rng: SystemRandom::new(),
        }
    }

    /// Lightweight hasher preset strictly for fast unit tests.
    pub fn for_tests() -> Self {
        Self {
            iterations: 1_000,
            sem: Arc::new(Semaphore::new(1)),
            rng: SystemRandom::new(),
        }
    }
}

#[async_trait]
impl PasswordHasher for Pbkdf2PasswordHasher {
    fn algorithm_id(&self) -> &'static str {
        "pbkdf2-sha256"
    }

    async fn hash_password(&self, password: &str) -> Result<String> {
        validate_password_bounds(password)?;
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(KDF_ACQUIRE_TIMEOUT_SECS),
            Arc::clone(&self.sem).acquire_owned(),
        )
        .await
        .map_err(|_| MonarrError::Policy("password hashing busy; retry shortly".into()))?
        .map_err(|_| MonarrError::Internal("password semaphore closed".into()))?;

        let pw = password.as_bytes().to_vec();
        let iters = NonZeroU32::new(self.iterations.max(1)).expect("non-zero iterations");
        let rng = self.rng.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut salt = [0u8; SALT_LEN];
            rng.fill(&mut salt)
                .map_err(|_| MonarrError::Internal("CSPRNG failure generating salt".into()))?;
            let mut out = [0u8; HASH_LEN];
            pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iters, &salt, &pw, &mut out);
            use base64::engine::general_purpose::STANDARD_NO_PAD;
            use base64::Engine;
            Ok(format!(
                "$pbkdf2-sha256$i={}${}${}",
                iters.get(),
                STANDARD_NO_PAD.encode(salt),
                STANDARD_NO_PAD.encode(out)
            ))
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("password hashing task panicked: {e}")))?
    }

    async fn verify_password(&self, password: &str, encoded_hash: &str) -> Result<bool> {
        if password.is_empty() || password.len() > MAX_PASSWORD_LEN {
            return Ok(false);
        }
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(KDF_ACQUIRE_TIMEOUT_SECS),
            Arc::clone(&self.sem).acquire_owned(),
        )
        .await
        .map_err(|_| MonarrError::Policy("password verification busy; retry shortly".into()))?
        .map_err(|_| MonarrError::Internal("password semaphore closed".into()))?;

        let pw = password.as_bytes().to_vec();
        let encoded = encoded_hash.to_string();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            verify_pbkdf2_phc(&pw, &encoded)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("password verify task panicked: {e}")))?
    }
}

fn validate_password_bounds(password: &str) -> Result<()> {
    if password.len() < MIN_PASSWORD_LEN {
        return Err(MonarrError::Parse(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(MonarrError::Parse(format!(
            "password exceeds maximum length ({MAX_PASSWORD_LEN})"
        )));
    }
    Ok(())
}

fn verify_pbkdf2_phc(password: &[u8], encoded: &str) -> Result<bool> {
    let parts: Vec<&str> = encoded.split('$').collect();
    // Format: ["", "pbkdf2-sha256", "i=600000", "<salt_b64>", "<hash_b64>"]
    if parts.len() != 5 || parts[1] != "pbkdf2-sha256" {
        return Ok(false);
    }
    let Some(iters_str) = parts[2].strip_prefix("i=") else {
        return Ok(false);
    };
    let Ok(iters_val) = iters_str.parse::<u32>() else {
        return Ok(false);
    };
    let Some(iters) = NonZeroU32::new(iters_val) else {
        return Ok(false);
    };
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use base64::Engine;
    let Ok(salt) = STANDARD_NO_PAD.decode(parts[3]) else {
        return Ok(false);
    };
    let Ok(expected) = STANDARD_NO_PAD.decode(parts[4]) else {
        return Ok(false);
    };
    Ok(pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        password,
        &expected,
    )
    .is_ok())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeerrUserRecord {
    pub id: String,
    pub username: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub role: UserRole,
    pub permissions: PermissionFlags,
    pub auth_provider: String,
    pub plex_user_id: Option<String>,
    pub plex_username: Option<String>,
    pub plex_thumb_url: Option<String>,
    pub movie_quota_limit: Option<u32>,
    pub movie_quota_days: u32,
    pub tv_quota_limit: Option<u32>,
    pub tv_quota_days: u32,
    pub auto_approve_movies: bool,
    pub auto_approve_tv: bool,
    pub auto_approve_4k: bool,
    pub allow_4k_requests: bool,
    pub notify_prefs_json: Value,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
}

impl SeerrUserRecord {
    pub fn is_admin(&self) -> bool {
        self.role == UserRole::Admin || self.permissions.has_raw_bit(Permission::Admin)
    }

    pub fn can_manage_requests(&self) -> bool {
        self.is_admin()
            || self.role == UserRole::Manager
            || self.permissions.contains(Permission::ManageRequests)
    }

    pub fn can_manage_issues(&self) -> bool {
        self.is_admin()
            || self.role == UserRole::Manager
            || self.permissions.contains(Permission::ManageIssues)
    }

    pub fn can_manage_users(&self) -> bool {
        self.is_admin() || self.permissions.contains(Permission::ManageUsers)
    }

    pub fn can_request(&self, is_4k: bool) -> bool {
        if self.is_admin() {
            return true;
        }
        if is_4k {
            self.allow_4k_requests || self.permissions.contains(Permission::Request4k)
        } else {
            self.role != UserRole::Viewer && self.permissions.contains(Permission::Request)
        }
    }

    pub fn to_core_record(&self) -> monarr_core::UserRecord {
        monarr_core::UserRecord {
            id: self.id.clone(),
            username: self.username.clone(),
            email: self.email.clone(),
            display_name: self.display_name.clone(),
            role: self.role.to_core_role(),
            auth_provider: self.auth_provider.clone(),
            plex_user_id: self.plex_user_id.clone(),
            plex_username: self.plex_username.clone(),
            plex_thumb_url: self.plex_thumb_url.clone(),
            movie_quota_limit: self.movie_quota_limit,
            movie_quota_days: self.movie_quota_days,
            tv_quota_limit: self.tv_quota_limit,
            tv_quota_days: self.tv_quota_days,
            auto_approve_movies: self.auto_approve_movies,
            auto_approve_tv: self.auto_approve_tv,
            auto_approve_4k: self.auto_approve_4k,
            allow_4k_requests: self.allow_4k_requests,
            notify_prefs_json: self.notify_prefs_json.clone(),
            enabled: self.enabled,
            created_at: self.created_at,
            updated_at: self.updated_at,
            last_login_at: self.last_login_at,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateUserInput {
    pub username: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub password: Option<SecretString>,
    #[serde(default)]
    pub role: UserRole,
    pub permissions: Option<PermissionFlags>,
    pub movie_quota_limit: Option<u32>,
    pub movie_quota_days: Option<u32>,
    pub tv_quota_limit: Option<u32>,
    pub tv_quota_days: Option<u32>,
    #[serde(default)]
    pub auto_approve_movies: bool,
    #[serde(default)]
    pub auto_approve_tv: bool,
    #[serde(default)]
    pub auto_approve_4k: bool,
    #[serde(default)]
    pub allow_4k_requests: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateUserInput {
    pub email: Option<Option<String>>,
    pub display_name: Option<Option<String>>,
    pub role: Option<UserRole>,
    pub permissions: Option<PermissionFlags>,
    pub movie_quota_limit: Option<Option<u32>>,
    pub movie_quota_days: Option<u32>,
    pub tv_quota_limit: Option<Option<u32>>,
    pub tv_quota_days: Option<u32>,
    pub auto_approve_movies: Option<bool>,
    pub auto_approve_tv: Option<bool>,
    pub auto_approve_4k: Option<bool>,
    pub allow_4k_requests: Option<bool>,
    pub enabled: Option<bool>,
    pub password: Option<SecretString>,
}

#[derive(Debug, Clone)]
pub struct PlexUserLinkInput {
    pub plex_user_id: String,
    pub plex_username: String,
    pub email: Option<String>,
    pub thumb_url: Option<String>,
    pub plex_token: Option<SecretString>,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub absolute_ttl_secs: i64,
    pub idle_ttl_secs: i64,
    pub touch_throttle_secs: i64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            absolute_ttl_secs: 30 * 86_400,
            idle_ttl_secs: 7 * 86_400,
            touch_throttle_secs: 300,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IssuedSession {
    pub session_id: String,
    pub user_id: String,
    pub raw_token: SecretString,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub user_id: String,
    pub user_agent: Option<String>,
    pub ip_hint: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInviteRecord {
    pub id: String,
    pub code: String,
    pub created_by_user_id: Option<String>,
    pub created_by_label: String,
    pub assigned_role: UserRole,
    pub movie_quota_limit: Option<u32>,
    pub tv_quota_limit: Option<u32>,
    pub allow_4k_requests: bool,
    pub max_uses: u32,
    pub uses: u32,
    pub expires_at: Option<DateTime<Utc>>,
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInviteRedemptionRecord {
    pub id: String,
    pub invite_id: String,
    pub user_id: String,
    pub redeemed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateInviteInput {
    pub created_by_user_id: Option<String>,
    pub created_by_label: String,
    #[serde(default)]
    pub assigned_role: UserRole,
    pub movie_quota_limit: Option<u32>,
    pub tv_quota_limit: Option<u32>,
    #[serde(default)]
    pub allow_4k_requests: bool,
    pub max_uses: Option<u32>,
    pub expiry_hours: Option<u64>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RedeemInviteInput {
    pub code: String,
    pub username: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub password: Option<SecretString>,
    pub plex: Option<PlexUserLinkInput>,
    pub user_agent: Option<String>,
    pub ip_hint: Option<String>,
}

/// Multi-user authentication, RBAC permissions, session tokens, Plex OAuth linking,
/// and transactional invite redemption backed by Migration `0022`.
#[derive(Clone)]
pub struct AuthService {
    db: Database,
    vault: SecretVault,
    hasher: Arc<dyn PasswordHasher>,
    session_cfg: SessionConfig,
    rng: SystemRandom,
}

impl AuthService {
    pub fn new(db: Database, vault: SecretVault) -> Self {
        Self {
            db,
            vault,
            hasher: Arc::new(Argon2idPasswordHasher::default()),
            session_cfg: SessionConfig::default(),
            rng: SystemRandom::new(),
        }
    }

    pub fn with_password_hasher(mut self, hasher: Arc<dyn PasswordHasher>) -> Self {
        self.hasher = hasher;
        self
    }

    pub fn with_session_config(mut self, session_cfg: SessionConfig) -> Self {
        self.session_cfg = session_cfg;
        self
    }

    pub async fn count_users(&self) -> Result<usize> {
        self.db
            .with_conn(|conn| {
                let c: i64 = conn
                    .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(usize::try_from(c).unwrap_or(0))
            })
            .await
    }

    pub async fn count_admins(&self) -> Result<usize> {
        self.db
            .with_conn(|conn| {
                let c: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM users WHERE lower(role) = 'admin' AND enabled = 1",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(usize::try_from(c).unwrap_or(0))
            })
            .await
    }

    pub async fn create_user(&self, input: CreateUserInput) -> Result<SeerrUserRecord> {
        let username = normalize_username(&input.username)?;
        let email = normalize_optional_email(input.email.as_deref())?;
        let display_name = input
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let password_hash = match input.password.as_ref() {
            Some(pw) if !pw.expose_secret().is_empty() => {
                Some(self.hasher.hash_password(pw.expose_secret()).await?)
            }
            _ => None,
        };

        let perms = resolve_user_permissions(
            input.role,
            input.permissions,
            input.auto_approve_movies,
            input.auto_approve_tv,
            input.auto_approve_4k,
            input.allow_4k_requests,
        );
        let notify_prefs = json!({ "permissions": perms.bits() });
        let now = Utc::now();
        let rec = SeerrUserRecord {
            id: Uuid::new_v4().to_string(),
            username,
            email,
            display_name,
            role: input.role,
            permissions: perms,
            auth_provider: "local".to_string(),
            plex_user_id: None,
            plex_username: None,
            plex_thumb_url: None,
            movie_quota_limit: input.movie_quota_limit,
            movie_quota_days: input.movie_quota_days.unwrap_or(7).max(1),
            tv_quota_limit: input.tv_quota_limit,
            tv_quota_days: input.tv_quota_days.unwrap_or(7).max(1),
            auto_approve_movies: input.auto_approve_movies
                || perms.contains(Permission::AutoApprove),
            auto_approve_tv: input.auto_approve_tv || perms.contains(Permission::AutoApprove),
            auto_approve_4k: input.auto_approve_4k || perms.contains(Permission::AutoApprove4k),
            allow_4k_requests: input.allow_4k_requests || perms.contains(Permission::Request4k),
            notify_prefs_json: notify_prefs,
            enabled: input.enabled,
            created_at: now,
            updated_at: now,
            last_login_at: None,
        };

        let r_clone = rec.clone();
        self.db
            .with_conn(move |conn| insert_user_row(conn, &r_clone, password_hash.as_deref()))
            .await?;
        Ok(rec)
    }

    pub async fn get_user_by_id(&self, user_id: &str) -> Result<Option<SeerrUserRecord>> {
        let id = user_id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                    params![id],
                    map_user_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn get_user_by_username(&self, username: &str) -> Result<Option<SeerrUserRecord>> {
        let u = username.trim().to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("{USER_SELECT_SQL} WHERE username = ?1"),
                    params![u],
                    map_user_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn get_user_by_plex_id(&self, plex_user_id: &str) -> Result<Option<SeerrUserRecord>> {
        let pid = plex_user_id.trim().to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("{USER_SELECT_SQL} WHERE plex_user_id = ?1"),
                    params![pid],
                    map_user_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn list_users(&self) -> Result<Vec<SeerrUserRecord>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(&format!("{USER_SELECT_SQL} ORDER BY created_at ASC"))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_user_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn update_user(
        &self,
        user_id: &str,
        patch: UpdateUserInput,
    ) -> Result<SeerrUserRecord> {
        let mut user = self
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;

        let new_pw_hash = match patch.password.as_ref() {
            Some(pw) if !pw.expose_secret().is_empty() => {
                Some(self.hasher.hash_password(pw.expose_secret()).await?)
            }
            _ => None,
        };

        if let Some(em) = patch.email {
            user.email = normalize_optional_email(em.as_deref())?;
        }
        if let Some(dn) = patch.display_name {
            user.display_name = dn
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if let Some(role) = patch.role {
            user.role = role;
            if patch.permissions.is_none() {
                user.permissions = PermissionFlags::default_for_role(role);
            }
        }
        if let Some(p) = patch.permissions {
            user.permissions = p;
        }
        if let Some(m) = patch.movie_quota_limit {
            user.movie_quota_limit = m;
        }
        if let Some(d) = patch.movie_quota_days {
            user.movie_quota_days = d.max(1);
        }
        if let Some(t) = patch.tv_quota_limit {
            user.tv_quota_limit = t;
        }
        if let Some(d) = patch.tv_quota_days {
            user.tv_quota_days = d.max(1);
        }
        if let Some(v) = patch.auto_approve_movies {
            user.auto_approve_movies = v;
        }
        if let Some(v) = patch.auto_approve_tv {
            user.auto_approve_tv = v;
        }
        if let Some(v) = patch.auto_approve_4k {
            user.auto_approve_4k = v;
        }
        if let Some(v) = patch.allow_4k_requests {
            user.allow_4k_requests = v;
        }
        if let Some(v) = patch.enabled {
            user.enabled = v;
        }

        user.permissions = resolve_user_permissions(
            user.role,
            Some(user.permissions),
            user.auto_approve_movies,
            user.auto_approve_tv,
            user.auto_approve_4k,
            user.allow_4k_requests,
        );
        if let Value::Object(ref mut obj) = user.notify_prefs_json {
            obj.insert("permissions".into(), json!(user.permissions.bits()));
        } else {
            user.notify_prefs_json = json!({ "permissions": user.permissions.bits() });
        }
        user.updated_at = Utc::now();

        let u_clone = user.clone();
        self.db
            .with_conn(move |conn| {
                let notify_s = serde_json::to_string(&u_clone.notify_prefs_json)
                    .unwrap_or_else(|_| "{}".to_string());
                conn.execute(
                    "UPDATE users SET
                        email = ?2,
                        display_name = ?3,
                        role = ?4,
                        movie_quota_limit = ?5,
                        movie_quota_days = ?6,
                        tv_quota_limit = ?7,
                        tv_quota_days = ?8,
                        auto_approve_movies = ?9,
                        auto_approve_tv = ?10,
                        auto_approve_4k = ?11,
                        allow_4k_requests = ?12,
                        notify_prefs_json = ?13,
                        enabled = ?14,
                        updated_at = ?15
                     WHERE id = ?1",
                    params![
                        u_clone.id,
                        u_clone.email,
                        u_clone.display_name,
                        u_clone.role.as_str(),
                        u_clone.movie_quota_limit.map(i64::from),
                        i64::from(u_clone.movie_quota_days),
                        u_clone.tv_quota_limit.map(i64::from),
                        i64::from(u_clone.tv_quota_days),
                        i64::from(u_clone.auto_approve_movies),
                        i64::from(u_clone.auto_approve_tv),
                        i64::from(u_clone.auto_approve_4k),
                        i64::from(u_clone.allow_4k_requests),
                        notify_s,
                        i64::from(u_clone.enabled),
                        u_clone.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| map_user_write_error(e))?;
                if let Some(ref pw_hash) = new_pw_hash {
                    conn.execute(
                        "UPDATE users SET password_hash = ?2,
                            auth_provider = CASE WHEN plex_user_id IS NOT NULL THEN 'both' ELSE 'local' END
                         WHERE id = ?1",
                        params![u_clone.id, pw_hash],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await?;

        if !user.enabled {
            let _ = self.revoke_all_user_sessions(&user.id).await;
        }
        Ok(user)
    }

    pub async fn delete_user(&self, user_id: &str) -> Result<bool> {
        let vault_key = plex_token_vault_key(user_id);
        let _ = self.db.delete_vault_secret(&vault_key).await;
        let id = user_id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute("DELETE FROM users WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    /// Authenticate a user via local username/email + password and issue a session token.
    pub async fn authenticate_local(
        &self,
        username_or_email: &str,
        password: &str,
        user_agent: Option<&str>,
        ip_hint: Option<&str>,
    ) -> Result<(SeerrUserRecord, IssuedSession)> {
        let ident = username_or_email.trim().to_string();
        if ident.is_empty() || password.is_empty() {
            return Err(MonarrError::Policy("invalid username or password".into()));
        }

        let found: Option<(SeerrUserRecord, Option<String>)> = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("{USER_SELECT_WITH_PW_SQL} WHERE username = ?1 OR email = ?1"),
                    params![ident],
                    |row| {
                        let user = map_user_row(row)?;
                        let pw_hash: Option<String> = row.get(22)?;
                        Ok((user, pw_hash))
                    },
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;

        let Some((user, Some(pw_hash))) = found else {
            return Err(MonarrError::Policy("invalid username or password".into()));
        };
        if !user.enabled {
            return Err(MonarrError::Policy("user account is disabled".into()));
        }
        let ok = self.hasher.verify_password(password, &pw_hash).await?;
        if !ok {
            return Err(MonarrError::Policy("invalid username or password".into()));
        }

        let session = self.create_session(&user.id, user_agent, ip_hint).await?;
        let updated = self.touch_user_last_login(&user.id).await.unwrap_or(user);
        Ok((updated, session))
    }

    /// Link an existing user account to a Plex.tv identity and encrypt `plex_token` in Vault.
    pub async fn link_plex_account(
        &self,
        user_id: &str,
        plex: PlexUserLinkInput,
    ) -> Result<SeerrUserRecord> {
        let pid = plex.plex_user_id.trim().to_string();
        let puname = plex.plex_username.trim().to_string();
        if pid.is_empty() || puname.is_empty() {
            return Err(MonarrError::Parse(
                "plex_user_id and plex_username are required".into(),
            ));
        }

        if let Some(ref token) = plex.plex_token {
            if !token.expose_secret().trim().is_empty() {
                self.seal_plex_token(user_id, token).await?;
            }
        }

        let uid = user_id.to_string();
        let thumb = plex.thumb_url.clone();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let changed = conn
                    .execute(
                        "UPDATE users SET
                            plex_user_id = ?2,
                            plex_username = ?3,
                            plex_thumb_url = COALESCE(?4, plex_thumb_url),
                            auth_provider = CASE WHEN password_hash IS NOT NULL THEN 'both' ELSE 'plex' END,
                            updated_at = ?5
                         WHERE id = ?1",
                        params![uid, pid, puname, thumb, now],
                    )
                    .map_err(map_user_write_error)?;
                if changed == 0 {
                    return Err(MonarrError::NotFound(format!("user '{uid}' not found")));
                }
                Ok(())
            })
            .await?;

        self.get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))
    }

    /// Sign in (or optionally auto-provision) a Plex user and seal their Plex OAuth token in Vault.
    pub async fn authenticate_plex(
        &self,
        plex: PlexUserLinkInput,
        allow_auto_create: bool,
        default_role: UserRole,
        user_agent: Option<&str>,
        ip_hint: Option<&str>,
    ) -> Result<(SeerrUserRecord, IssuedSession)> {
        let pid = plex.plex_user_id.trim().to_string();
        if pid.is_empty() {
            return Err(MonarrError::Parse("plex_user_id cannot be empty".into()));
        }

        let user = if let Some(existing) = self.get_user_by_plex_id(&pid).await? {
            if !existing.enabled {
                return Err(MonarrError::Policy("user account is disabled".into()));
            }
            self.link_plex_account(&existing.id, plex).await?
        } else {
            if !allow_auto_create {
                return Err(MonarrError::Policy(
                    "invite required before Plex account can sign in".into(),
                ));
            }
            let base_name = normalize_username(&plex.plex_username)?;
            let username = self.allocate_unique_username(&base_name).await?;
            let email = normalize_optional_email(plex.email.as_deref())?;
            let perms = PermissionFlags::default_for_role(default_role);
            let now = Utc::now();
            let rec = SeerrUserRecord {
                id: Uuid::new_v4().to_string(),
                username,
                email,
                display_name: Some(plex.plex_username.trim().to_string()),
                role: default_role,
                permissions: perms,
                auth_provider: "plex".to_string(),
                plex_user_id: Some(pid),
                plex_username: Some(plex.plex_username.trim().to_string()),
                plex_thumb_url: plex.thumb_url.clone(),
                movie_quota_limit: None,
                movie_quota_days: 7,
                tv_quota_limit: None,
                tv_quota_days: 7,
                auto_approve_movies: perms.contains(Permission::AutoApprove),
                auto_approve_tv: perms.contains(Permission::AutoApprove),
                auto_approve_4k: perms.contains(Permission::AutoApprove4k),
                allow_4k_requests: perms.contains(Permission::Request4k),
                notify_prefs_json: json!({ "permissions": perms.bits() }),
                enabled: true,
                created_at: now,
                updated_at: now,
                last_login_at: Some(now),
            };
            let r_clone = rec.clone();
            self.db
                .with_conn(move |conn| insert_user_row(conn, &r_clone, None))
                .await?;
            if let Some(ref token) = plex.plex_token {
                if !token.expose_secret().trim().is_empty() {
                    self.seal_plex_token(&rec.id, token).await?;
                }
            }
            rec
        };

        let session = self.create_session(&user.id, user_agent, ip_hint).await?;
        let updated = self.touch_user_last_login(&user.id).await.unwrap_or(user);
        Ok((updated, session))
    }

    pub async fn get_user_plex_token(&self, user_id: &str) -> Result<Option<SecretString>> {
        let key = plex_token_vault_key(user_id);
        let Some(blob) = self.db.get_vault_secret_blob(&key).await? else {
            return Ok(None);
        };
        let secret = self.vault.open(&key, &blob.ciphertext, &blob.nonce)?;
        Ok(Some(secret))
    }

    pub async fn unlink_plex_account(&self, user_id: &str) -> Result<SeerrUserRecord> {
        let _ = self
            .db
            .delete_vault_secret(&plex_token_vault_key(user_id))
            .await;
        let uid = user_id.to_string();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let changed = conn
                    .execute(
                        "UPDATE users SET
                            plex_user_id = NULL,
                            plex_username = NULL,
                            plex_thumb_url = NULL,
                            auth_provider = 'local',
                            updated_at = ?2
                         WHERE id = ?1",
                        params![uid, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if changed == 0 {
                    return Err(MonarrError::NotFound(format!("user '{uid}' not found")));
                }
                Ok(())
            })
            .await?;
        self.get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))
    }

    /// Create a new session in `user_sessions`, persisting ONLY the SHA-256 hash of the raw token.
    pub async fn create_session(
        &self,
        user_id: &str,
        user_agent: Option<&str>,
        ip_hint: Option<&str>,
    ) -> Result<IssuedSession> {
        let raw_token = generate_session_token(&self.rng)?;
        let token_hash = hash_session_token_hex(raw_token.expose_secret());
        let now = Utc::now();
        let expires_at = now + ChronoDuration::seconds(self.session_cfg.absolute_ttl_secs.max(60));
        let session_id = Uuid::new_v4().to_string();

        let sid = session_id.clone();
        let uid = user_id.to_string();
        let ua = user_agent
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(256).collect::<String>());
        let ip = ip_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(64).collect::<String>());
        let now_s = now.to_rfc3339();
        let exp_s = expires_at.to_rfc3339();

        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO user_sessions (
                        id, user_id, token_hash, user_agent, ip_hint,
                        created_at, last_seen_at, expires_at, revoked_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
                    params![sid, uid, token_hash, ua, ip, now_s, now_s, exp_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        Ok(IssuedSession {
            session_id,
            user_id: user_id.to_string(),
            raw_token,
            created_at: now,
            expires_at,
        })
    }

    /// Constant-time validation of a raw session token against `user_sessions`, enforcing
    /// revocation, user enabled status, absolute TTL, and sliding idle TTL.
    pub async fn validate_session(
        &self,
        raw_token: &str,
    ) -> Result<Option<(SeerrUserRecord, SessionRecord)>> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let digest = Sha256::digest(trimmed.as_bytes());
        let hash_hex = hex::encode(digest);
        let idle_ttl = self.session_cfg.idle_ttl_secs.max(60);
        let throttle = self.session_cfg.touch_throttle_secs.max(1);
        let now = Utc::now();

        self.db
            .with_conn(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT
                            u.id, u.username, u.email, u.display_name, u.role, u.auth_provider,
                            u.plex_user_id, u.plex_username, u.plex_thumb_url,
                            u.movie_quota_limit, u.movie_quota_days, u.tv_quota_limit, u.tv_quota_days,
                            u.auto_approve_movies, u.auto_approve_tv, u.auto_approve_4k, u.allow_4k_requests,
                            u.notify_prefs_json, u.enabled, u.created_at, u.updated_at, u.last_login_at,
                            s.id, s.user_id, s.token_hash, s.user_agent, s.ip_hint,
                            s.created_at, s.last_seen_at, s.expires_at, s.revoked_at
                         FROM user_sessions s
                         JOIN users u ON u.id = s.user_id
                         WHERE s.token_hash = ?1",
                        params![hash_hex],
                        |r| {
                            let user = map_user_row_at(r, 0)?;
                            let stored_hash: String = r.get(24)?;
                            let sess = SessionRecord {
                                id: r.get(22)?,
                                user_id: r.get(23)?,
                                user_agent: r.get(25)?,
                                ip_hint: r.get(26)?,
                                created_at: parse_dt_col(&r.get::<_, String>(27)?),
                                last_seen_at: parse_dt_col(&r.get::<_, String>(28)?),
                                expires_at: parse_dt_col(&r.get::<_, String>(29)?),
                                revoked_at: r.get::<_, Option<String>>(30)?.map(|s| parse_dt_col(&s)),
                            };
                            Ok((user, sess, stored_hash))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let Some((user, mut sess, stored_hash)) = row else {
                    return Ok(None);
                };

                let Ok(stored_bytes) = hex::decode(stored_hash.trim()) else {
                    return Ok(None);
                };
                if !constant_time_eq(digest.as_slice(), &stored_bytes) {
                    return Ok(None);
                }
                if !user.enabled || sess.revoked_at.is_some() {
                    return Ok(None);
                }
                if sess.expires_at <= now {
                    return Ok(None);
                }
                if (now - sess.last_seen_at).num_seconds() > idle_ttl {
                    return Ok(None);
                }

                // Throttled sliding last_seen_at update to avoid write amplification on GETs.
                if (now - sess.last_seen_at).num_seconds() >= throttle {
                    conn.execute(
                        "UPDATE user_sessions SET last_seen_at = ?2 WHERE id = ?1",
                        params![sess.id, now.to_rfc3339()],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    sess.last_seen_at = now;
                }

                Ok(Some((user, sess)))
            })
            .await
    }

    pub async fn list_user_sessions(&self, user_id: &str) -> Result<Vec<SessionRecord>> {
        let uid = user_id.to_string();
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, user_id, user_agent, ip_hint, created_at, last_seen_at, expires_at, revoked_at
                         FROM user_sessions
                         WHERE user_id = ?1 AND revoked_at IS NULL
                         ORDER BY last_seen_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![uid], |r| {
                        Ok(SessionRecord {
                            id: r.get(0)?,
                            user_id: r.get(1)?,
                            user_agent: r.get(2)?,
                            ip_hint: r.get(3)?,
                            created_at: parse_dt_col(&r.get::<_, String>(4)?),
                            last_seen_at: parse_dt_col(&r.get::<_, String>(5)?),
                            expires_at: parse_dt_col(&r.get::<_, String>(6)?),
                            revoked_at: r.get::<_, Option<String>>(7)?.map(|s| parse_dt_col(&s)),
                        })
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn revoke_session(&self, session_id: &str) -> Result<bool> {
        let sid = session_id.to_string();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        "UPDATE user_sessions SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
                        params![sid, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn revoke_session_by_token(&self, raw_token: &str) -> Result<bool> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let hash_hex = hash_session_token_hex(trimmed);
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        "UPDATE user_sessions SET revoked_at = ?2 WHERE token_hash = ?1 AND revoked_at IS NULL",
                        params![hash_hex, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn revoke_all_user_sessions(&self, user_id: &str) -> Result<usize> {
        let uid = user_id.to_string();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        "UPDATE user_sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL",
                        params![uid, now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }

    pub async fn prune_expired_sessions(&self) -> Result<usize> {
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let revoked_cutoff = (now - ChronoDuration::hours(24)).to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        "DELETE FROM user_sessions
                         WHERE expires_at <= ?1 OR (revoked_at IS NOT NULL AND revoked_at < ?2)",
                        params![now_s, revoked_cutoff],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }

    // ---- Invite Link System (0022 user_invites & user_invite_redemptions) ----

    pub async fn create_invite(&self, input: CreateInviteInput) -> Result<UserInviteRecord> {
        let now = Utc::now();
        let expires_at = input
            .expiry_hours
            .map(|h| now + ChronoDuration::hours(i64::try_from(h.max(1)).unwrap_or(72)));
        let rec = UserInviteRecord {
            id: Uuid::new_v4().to_string(),
            code: generate_invite_code(),
            created_by_user_id: input.created_by_user_id,
            created_by_label: if input.created_by_label.trim().is_empty() {
                "admin".to_string()
            } else {
                input.created_by_label.trim().to_string()
            },
            assigned_role: input.assigned_role,
            movie_quota_limit: input.movie_quota_limit,
            tv_quota_limit: input.tv_quota_limit,
            allow_4k_requests: input.allow_4k_requests,
            max_uses: input.max_uses.unwrap_or(1).max(1),
            uses: 0,
            expires_at,
            note: input
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            created_at: now,
        };
        let r = rec.clone();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO user_invites (
                        id, code, created_by_user_id, created_by_label, assigned_role,
                        movie_quota_limit, tv_quota_limit, allow_4k_requests,
                        max_uses, uses, expires_at, note, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        r.id,
                        r.code,
                        r.created_by_user_id,
                        r.created_by_label,
                        r.assigned_role.as_str(),
                        r.movie_quota_limit.map(i64::from),
                        r.tv_quota_limit.map(i64::from),
                        i64::from(r.allow_4k_requests),
                        i64::from(r.max_uses),
                        i64::from(r.uses),
                        r.expires_at.map(|d| d.to_rfc3339()),
                        r.note,
                        r.created_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
        Ok(rec)
    }

    pub async fn list_invites(&self) -> Result<Vec<UserInviteRecord>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, code, created_by_user_id, created_by_label, assigned_role,
                                movie_quota_limit, tv_quota_limit, allow_4k_requests,
                                max_uses, uses, expires_at, note, created_at
                         FROM user_invites ORDER BY created_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_invite_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_invite_by_code(&self, code: &str) -> Result<Option<UserInviteRecord>> {
        let c = code.trim().to_string();
        if c.is_empty() {
            return Ok(None);
        }
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id, code, created_by_user_id, created_by_label, assigned_role,
                            movie_quota_limit, tv_quota_limit, allow_4k_requests,
                            max_uses, uses, expires_at, note, created_at
                     FROM user_invites WHERE code = ?1",
                    params![c],
                    map_invite_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn delete_invite(&self, invite_id: &str) -> Result<bool> {
        let id = invite_id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute("DELETE FROM user_invites WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn list_invite_redemptions(
        &self,
        invite_id: Option<&str>,
    ) -> Result<Vec<UserInviteRedemptionRecord>> {
        let filter = invite_id.map(ToOwned::to_owned);
        self.db
            .with_conn(move |conn| {
                let mut out = Vec::new();
                if let Some(iid) = filter {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, invite_id, user_id, redeemed_at
                             FROM user_invite_redemptions
                             WHERE invite_id = ?1 ORDER BY redeemed_at DESC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![iid], map_redemption_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                } else {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, invite_id, user_id, redeemed_at
                             FROM user_invite_redemptions ORDER BY redeemed_at DESC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], map_redemption_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                }
                Ok(out)
            })
            .await
    }

    /// Atomically redeem an invite inside a SQLite `BEGIN IMMEDIATE` transaction,
    /// creating the `users` row, recording `user_invite_redemptions`, and issuing a session.
    pub async fn redeem_invite(
        &self,
        input: RedeemInviteInput,
    ) -> Result<(SeerrUserRecord, UserInviteRecord, IssuedSession)> {
        let code = input.code.trim().to_string();
        if code.is_empty() {
            return Err(MonarrError::Parse("invite code must not be empty".into()));
        }
        let username = normalize_username(&input.username)?;
        let email = normalize_optional_email(input.email.as_deref())?;
        let display_name = input
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let pw_hash = if let Some(ref pw) = input.password {
            Some(self.hasher.hash_password(pw.expose_secret()).await?)
        } else if input.plex.is_none() {
            return Err(MonarrError::Parse(
                "invite redemption requires a password or Plex OAuth identity".into(),
            ));
        } else {
            None
        };

        let raw_token = generate_session_token(&self.rng)?;
        let token_hash = hash_session_token_hex(raw_token.expose_secret());
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let expires_at = now + ChronoDuration::seconds(self.session_cfg.absolute_ttl_secs.max(60));
        let exp_s = expires_at.to_rfc3339();
        let session_id = Uuid::new_v4().to_string();
        let user_id = Uuid::new_v4().to_string();
        let redemption_id = Uuid::new_v4().to_string();
        let plex_info = input.plex.clone();
        let ua = input
            .user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(256).collect::<String>());
        let ip = input
            .ip_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(64).collect::<String>());

        let uid_for_tx = user_id.clone();
        let sid_for_tx = session_id.clone();
        let (created_user, updated_invite) = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let changed = tx
                    .execute(
                        "UPDATE user_invites
                         SET uses = uses + 1
                         WHERE code = ?1 AND uses < max_uses AND (expires_at IS NULL OR expires_at > ?2)",
                        params![code, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if changed == 0 {
                    let existing = tx
                        .query_row(
                            "SELECT id, code, created_by_user_id, created_by_label, assigned_role,
                                    movie_quota_limit, tv_quota_limit, allow_4k_requests,
                                    max_uses, uses, expires_at, note, created_at
                             FROM user_invites WHERE code = ?1",
                            params![code],
                            map_invite_row,
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return match existing {
                        None => Err(MonarrError::NotFound(format!(
                            "invite code '{code}' not found"
                        ))),
                        Some(inv) if inv.expires_at.is_some_and(|e| e <= now) => {
                            Err(MonarrError::Policy("invite code has expired".into()))
                        }
                        Some(_) => Err(MonarrError::Policy(
                            "invite code max uses exhausted".into(),
                        )),
                    };
                }

                let inv = tx
                    .query_row(
                        "SELECT id, code, created_by_user_id, created_by_label, assigned_role,
                                movie_quota_limit, tv_quota_limit, allow_4k_requests,
                                max_uses, uses, expires_at, note, created_at
                         FROM user_invites WHERE code = ?1",
                        params![code],
                        map_invite_row,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut perms = PermissionFlags::default_for_role(inv.assigned_role);
                if inv.allow_4k_requests {
                    perms.grant(Permission::Request4k);
                }
                let auth_provider = match (&pw_hash, &plex_info) {
                    (Some(_), Some(_)) => "both",
                    (Some(_), None) => "local",
                    (None, Some(_)) => "plex",
                    (None, None) => "local",
                };
                let user = SeerrUserRecord {
                    id: uid_for_tx.clone(),
                    username,
                    email,
                    display_name,
                    role: inv.assigned_role,
                    permissions: perms,
                    auth_provider: auth_provider.to_string(),
                    plex_user_id: plex_info.as_ref().map(|p| p.plex_user_id.trim().to_string()),
                    plex_username: plex_info.as_ref().map(|p| p.plex_username.trim().to_string()),
                    plex_thumb_url: plex_info.as_ref().and_then(|p| p.thumb_url.clone()),
                    movie_quota_limit: inv.movie_quota_limit,
                    movie_quota_days: 7,
                    tv_quota_limit: inv.tv_quota_limit,
                    tv_quota_days: 7,
                    auto_approve_movies: perms.contains(Permission::AutoApprove),
                    auto_approve_tv: perms.contains(Permission::AutoApprove),
                    auto_approve_4k: perms.contains(Permission::AutoApprove4k),
                    allow_4k_requests: inv.allow_4k_requests || perms.contains(Permission::Request4k),
                    notify_prefs_json: json!({ "permissions": perms.bits() }),
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    last_login_at: Some(now),
                };

                insert_user_row(&tx, &user, pw_hash.as_deref())?;

                tx.execute(
                    "INSERT INTO user_invite_redemptions (id, invite_id, user_id, redeemed_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![redemption_id, inv.id, user.id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                tx.execute(
                    "INSERT INTO user_sessions (
                        id, user_id, token_hash, user_agent, ip_hint,
                        created_at, last_seen_at, expires_at, revoked_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
                    params![sid_for_tx, user.id, token_hash, ua, ip, now_s, now_s, exp_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((user, inv))
            })
            .await?;

        if let Some(ref plex) = input.plex {
            if let Some(ref token) = plex.plex_token {
                if !token.expose_secret().trim().is_empty() {
                    self.seal_plex_token(&created_user.id, token).await?;
                }
            }
        }

        Ok((
            created_user,
            updated_invite,
            IssuedSession {
                session_id,
                user_id,
                raw_token,
                created_at: now,
                expires_at,
            },
        ))
    }

    async fn seal_plex_token(&self, user_id: &str, token: &SecretString) -> Result<()> {
        let key = plex_token_vault_key(user_id);
        let (ct, nonce) = self.vault.seal(&key, token.expose_secret())?;
        let hint = monarr_core::mask_secret_hint(token.expose_secret());
        self.db
            .upsert_vault_secret(&key, &ct, &nonce, "Seerr User Plex Token", &hint)
            .await
    }

    async fn touch_user_last_login(&self, user_id: &str) -> Result<SeerrUserRecord> {
        let uid = user_id.to_string();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE users SET last_login_at = ?2, updated_at = ?2 WHERE id = ?1",
                    params![uid, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
        self.get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))
    }

    async fn allocate_unique_username(&self, base: &str) -> Result<String> {
        if self.get_user_by_username(base).await?.is_none() {
            return Ok(base.to_string());
        }
        for i in 1..=999u32 {
            let candidate = format!("{base}_{i}");
            if self.get_user_by_username(&candidate).await?.is_none() {
                return Ok(candidate);
            }
        }
        Ok(format!(
            "{base}_{}",
            &Uuid::new_v4().simple().to_string()[..6]
        ))
    }
}

fn plex_token_vault_key(user_id: &str) -> String {
    format!("seerr.user.{user_id}.plex_token")
}

fn hash_session_token_hex(raw_token: &str) -> String {
    hex::encode(Sha256::digest(raw_token.as_bytes()))
}

fn generate_session_token(rng: &SystemRandom) -> Result<SecretString> {
    let mut bytes = [0u8; SESSION_TOKEN_BYTES];
    rng.fill(&mut bytes)
        .map_err(|_| MonarrError::Internal("CSPRNG failure generating session token".into()))?;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    Ok(SecretString::new(URL_SAFE_NO_PAD.encode(bytes)))
}

fn generate_invite_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..8)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

fn normalize_username(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse("username cannot be empty".into()));
    }
    if trimmed.len() > 64 {
        return Err(MonarrError::Parse("username exceeds 64 characters".into()));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "username contains invalid control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_optional_email(raw: Option<&str>) -> Result<Option<String>> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if !val.contains('@') || val.chars().any(char::is_whitespace) {
        return Err(MonarrError::Parse("email must be a valid address".into()));
    }
    Ok(Some(val.to_string()))
}

fn resolve_user_permissions(
    role: UserRole,
    explicit: Option<PermissionFlags>,
    auto_approve_movies: bool,
    auto_approve_tv: bool,
    auto_approve_4k: bool,
    allow_4k_requests: bool,
) -> PermissionFlags {
    let mut perms = explicit.unwrap_or_else(|| PermissionFlags::default_for_role(role));
    if auto_approve_movies && auto_approve_tv {
        perms.grant(Permission::AutoApprove);
    }
    if auto_approve_4k {
        perms.grant(Permission::AutoApprove4k);
        perms.grant(Permission::Request4k);
    }
    if allow_4k_requests {
        perms.grant(Permission::Request4k);
    }
    perms
}

fn parse_dt_col(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

const USER_SELECT_SQL: &str = "SELECT
    id, username, email, display_name, role, auth_provider,
    plex_user_id, plex_username, plex_thumb_url,
    movie_quota_limit, movie_quota_days, tv_quota_limit, tv_quota_days,
    auto_approve_movies, auto_approve_tv, auto_approve_4k, allow_4k_requests,
    notify_prefs_json, enabled, created_at, updated_at, last_login_at
 FROM users";

const USER_SELECT_WITH_PW_SQL: &str = "SELECT
    id, username, email, display_name, role, auth_provider,
    plex_user_id, plex_username, plex_thumb_url,
    movie_quota_limit, movie_quota_days, tv_quota_limit, tv_quota_days,
    auto_approve_movies, auto_approve_tv, auto_approve_4k, allow_4k_requests,
    notify_prefs_json, enabled, created_at, updated_at, last_login_at, password_hash
 FROM users";

fn map_user_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<SeerrUserRecord> {
    map_user_row_at(row, 0)
}

fn map_user_row_at(
    row: &monarr_db::rusqlite::Row<'_>,
    offset: usize,
) -> monarr_db::rusqlite::Result<SeerrUserRecord> {
    let role_s: String = row.get(offset + 4)?;
    let role = UserRole::parse(&role_s);
    let prefs_s: String = row.get(offset + 17)?;
    let prefs_json: Value = serde_json::from_str(&prefs_s).unwrap_or_else(|_| json!({}));

    let auto_approve_movies = row.get::<_, i64>(offset + 13)? != 0;
    let auto_approve_tv = row.get::<_, i64>(offset + 14)? != 0;
    let auto_approve_4k = row.get::<_, i64>(offset + 15)? != 0;
    let allow_4k_requests = row.get::<_, i64>(offset + 16)? != 0;

    let explicit_bits = prefs_json
        .get("permissions")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .map(PermissionFlags::from_bits)
        .or_else(|| {
            if role_s.trim().eq_ignore_ascii_case("auto_approve") {
                Some(
                    PermissionFlags::default_for_role(UserRole::Requester)
                        .union(PermissionFlags::AUTO_APPROVE),
                )
            } else {
                None
            }
        });
    let permissions = resolve_user_permissions(
        role,
        explicit_bits,
        auto_approve_movies,
        auto_approve_tv,
        auto_approve_4k,
        allow_4k_requests,
    );

    Ok(SeerrUserRecord {
        id: row.get(offset)?,
        username: row.get(offset + 1)?,
        email: row.get(offset + 2)?,
        display_name: row.get(offset + 3)?,
        role,
        permissions,
        auth_provider: row.get(offset + 5)?,
        plex_user_id: row.get(offset + 6)?,
        plex_username: row.get(offset + 7)?,
        plex_thumb_url: row.get(offset + 8)?,
        movie_quota_limit: row
            .get::<_, Option<i64>>(offset + 9)?
            .and_then(|n| u32::try_from(n).ok()),
        movie_quota_days: u32::try_from(row.get::<_, i64>(offset + 10)?).unwrap_or(7),
        tv_quota_limit: row
            .get::<_, Option<i64>>(offset + 11)?
            .and_then(|n| u32::try_from(n).ok()),
        tv_quota_days: u32::try_from(row.get::<_, i64>(offset + 12)?).unwrap_or(7),
        auto_approve_movies,
        auto_approve_tv,
        auto_approve_4k,
        allow_4k_requests,
        notify_prefs_json: prefs_json,
        enabled: row.get::<_, i64>(offset + 18)? != 0,
        created_at: parse_dt_col(&row.get::<_, String>(offset + 19)?),
        updated_at: parse_dt_col(&row.get::<_, String>(offset + 20)?),
        last_login_at: row
            .get::<_, Option<String>>(offset + 21)?
            .map(|s| parse_dt_col(&s)),
    })
}

fn insert_user_row(
    conn: &monarr_db::rusqlite::Connection,
    user: &SeerrUserRecord,
    password_hash: Option<&str>,
) -> Result<()> {
    let notify_s =
        serde_json::to_string(&user.notify_prefs_json).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO users (
            id, username, email, display_name, password_hash, role, auth_provider,
            plex_user_id, plex_username, plex_thumb_url,
            movie_quota_limit, movie_quota_days, tv_quota_limit, tv_quota_days,
            auto_approve_movies, auto_approve_tv, auto_approve_4k, allow_4k_requests,
            notify_prefs_json, enabled, created_at, updated_at, last_login_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
        params![
            user.id,
            user.username,
            user.email,
            user.display_name,
            password_hash,
            user.role.as_str(),
            user.auth_provider,
            user.plex_user_id,
            user.plex_username,
            user.plex_thumb_url,
            user.movie_quota_limit.map(i64::from),
            i64::from(user.movie_quota_days),
            user.tv_quota_limit.map(i64::from),
            i64::from(user.tv_quota_days),
            i64::from(user.auto_approve_movies),
            i64::from(user.auto_approve_tv),
            i64::from(user.auto_approve_4k),
            i64::from(user.allow_4k_requests),
            notify_s,
            i64::from(user.enabled),
            user.created_at.to_rfc3339(),
            user.updated_at.to_rfc3339(),
            user.last_login_at.map(|d| d.to_rfc3339()),
        ],
    )
    .map_err(map_user_write_error)?;
    Ok(())
}

fn map_user_write_error(err: monarr_db::rusqlite::Error) -> MonarrError {
    let msg = err.to_string();
    if msg.contains("UNIQUE constraint failed") {
        MonarrError::Policy(format!("user account already exists: {msg}"))
    } else {
        MonarrError::Database(msg)
    }
}

fn map_invite_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<UserInviteRecord> {
    let role_s: String = row.get(4)?;
    Ok(UserInviteRecord {
        id: row.get(0)?,
        code: row.get(1)?,
        created_by_user_id: row.get(2)?,
        created_by_label: row.get(3)?,
        assigned_role: UserRole::parse(&role_s),
        movie_quota_limit: row
            .get::<_, Option<i64>>(5)?
            .and_then(|n| u32::try_from(n).ok()),
        tv_quota_limit: row
            .get::<_, Option<i64>>(6)?
            .and_then(|n| u32::try_from(n).ok()),
        allow_4k_requests: row.get::<_, i64>(7)? != 0,
        max_uses: u32::try_from(row.get::<_, i64>(8)?).unwrap_or(1),
        uses: u32::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
        expires_at: row.get::<_, Option<String>>(10)?.map(|s| parse_dt_col(&s)),
        note: row.get(11)?,
        created_at: parse_dt_col(&row.get::<_, String>(12)?),
    })
}

fn map_redemption_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<UserInviteRedemptionRecord> {
    Ok(UserInviteRedemptionRecord {
        id: row.get(0)?,
        invite_id: row.get(1)?,
        user_id: row.get(2)?,
        redeemed_at: parse_dt_col(&row.get::<_, String>(3)?),
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn argon2id_hasher_hashes_and_verifies_argon2id_and_legacy_pbkdf2() {
        let argon = Argon2idPasswordHasher::for_tests();
        let pbkdf2 = Pbkdf2PasswordHasher::for_tests();

        let h_argon = argon
            .hash_password("CorrectHorseBatteryStaple!")
            .await
            .unwrap();
        assert!(h_argon.starts_with("$argon2id$"));
        assert!(argon
            .verify_password("CorrectHorseBatteryStaple!", &h_argon)
            .await
            .unwrap());
        assert!(!argon
            .verify_password("wrong-password", &h_argon)
            .await
            .unwrap());

        let h_pbkdf2 = pbkdf2
            .hash_password("LegacyAccountPassword!1")
            .await
            .unwrap();
        assert!(h_pbkdf2.starts_with("$pbkdf2-sha256$"));
        assert!(argon
            .verify_password("LegacyAccountPassword!1", &h_pbkdf2)
            .await
            .unwrap());
        assert!(!argon
            .verify_password("wrong-password", &h_pbkdf2)
            .await
            .unwrap());
    }
}
