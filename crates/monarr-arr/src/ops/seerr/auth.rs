use argon2::password_hash::{phc::PasswordHash, PasswordHasher as _, PasswordVerifier as _};
use argon2::{Algorithm, Argon2, Params, Version};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{MonarrError, Result, SecretString, SecretVault, UserRole as CoreUserRole};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use monarr_kernel::admission::{AdmissionKind, OperationLease, OperationResources};
use monarr_kernel::{SharedAdmissionController, MIB};
use rand::RngExt;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::{Arc, RwLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

pub mod external_identity;
pub mod grants;

pub use external_identity::{
    ExternalAuthProvider, ExternalIdentityBinding, ExternalIdentityInput, IssuedPasswordReset,
};

const PBKDF2_ITERATIONS: u32 = 600_000;
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;
const SESSION_TOKEN_BYTES: usize = 32;
const MAX_PASSWORD_LEN: usize = 1024;
const MIN_PASSWORD_CHARS: usize = 8;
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
    Playback,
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
            Self::Playback => 1 << 8,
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
    pub const PLAYBACK: Self = Self(Permission::Playback.bit());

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
                    | Permission::AutoApprove4k.bit()
                    | Permission::Playback.bit(),
            ),
            UserRole::Manager => Self(
                Permission::ManageRequests.bit()
                    | Permission::ManageIssues.bit()
                    | Permission::Request.bit()
                    | Permission::Request4k.bit()
                    | Permission::AutoApprove.bit()
                    | Permission::AutoApprove4k.bit()
                    | Permission::Playback.bit(),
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
            (Permission::Playback, "playback"),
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
    fn set_admission(&self, _admission: SharedAdmissionController) {}
    fn set_admission_if_unset(&self, _admission: SharedAdmissionController) {}
    async fn hash_password(&self, password: &str) -> Result<String>;
    async fn verify_password(&self, password: &str, encoded_hash: &str) -> Result<bool>;
}

#[derive(Clone, Default)]
struct AdmissionSlot(Arc<RwLock<Option<SharedAdmissionController>>>);

impl AdmissionSlot {
    fn get(&self) -> SharedAdmissionController {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(SharedAdmissionController::shared)
    }

    fn set(&self, admission: SharedAdmissionController) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(admission);
    }

    fn set_if_unset(&self, admission: SharedAdmissionController) {
        let mut guard = self.0.write().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(admission);
        }
    }
}

/// Single RAII permit owner for one KDF operation.
/// Drops the local serializer semaphore first, then releases the shared admission & memory lease.
struct KdfPermitGuard {
    _local_permit: OwnedSemaphorePermit,
    _operation_lease: OperationLease,
}

async fn acquire_kdf_guard(
    admission: &SharedAdmissionController,
    local_sem: &Arc<Semaphore>,
    mem_bytes: u64,
    busy_msg: &'static str,
) -> Result<KdfPermitGuard> {
    tokio::time::timeout(
        std::time::Duration::from_secs(KDF_ACQUIRE_TIMEOUT_SECS),
        async {
            let _operation_lease = admission
                .acquire_operation(
                    OperationResources::new(AdmissionKind::Argon2Kdf).with_memory_bytes(mem_bytes),
                )
                .await?;
            let _local_permit = Arc::clone(local_sem)
                .acquire_owned()
                .await
                .map_err(|_| MonarrError::Internal("password semaphore closed".into()))?;
            Ok::<KdfPermitGuard, MonarrError>(KdfPermitGuard {
                _local_permit,
                _operation_lease,
            })
        },
    )
    .await
    .map_err(|_| MonarrError::Policy(busy_msg.into()))?
}

fn verify_kdf_memory_bytes(encoded_hash: &str, default_mem_kib: u32) -> u64 {
    if encoded_hash.starts_with("$pbkdf2-sha256$") {
        return MIB;
    }
    if let Ok(parsed) = PasswordHash::new(encoded_hash) {
        if let Some(m) = parsed.params.get("m").and_then(|v| v.decimal().ok()) {
            return u64::from(m).saturating_mul(1024).max(1024);
        }
    }
    u64::from(default_mem_kib).saturating_mul(1024).max(MIB)
}

/// Serialized Argon2id PHC password hasher backed by `argon2`, governed by shared
/// `SharedAdmissionController` (`AdmissionKind::Argon2Kdf`) plus local `Semaphore(1)` serialization.
#[derive(Clone)]
pub struct Argon2idPasswordHasher {
    mem_kib: u32,
    iterations: u32,
    parallelism: u32,
    sem: Arc<Semaphore>,
    admission: AdmissionSlot,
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
            admission: AdmissionSlot::default(),
            rng: SystemRandom::new(),
        }
    }

    pub fn with_admission(self, admission: SharedAdmissionController) -> Self {
        self.admission.set(admission);
        self
    }

    /// Lightweight Argon2id preset strictly for fast unit tests.
    pub fn for_tests() -> Self {
        Self {
            mem_kib: 256,
            iterations: 1,
            parallelism: 1,
            sem: Arc::new(Semaphore::new(1)),
            admission: AdmissionSlot::default(),
            rng: SystemRandom::new(),
        }
    }
}

#[async_trait]
impl PasswordHasher for Argon2idPasswordHasher {
    fn algorithm_id(&self) -> &'static str {
        "argon2id"
    }

    fn set_admission(&self, admission: SharedAdmissionController) {
        self.admission.set(admission);
    }

    fn set_admission_if_unset(&self, admission: SharedAdmissionController) {
        self.admission.set_if_unset(admission);
    }

    async fn hash_password(&self, password: &str) -> Result<String> {
        validate_password_bounds(password)?;
        let adm = self.admission.get();
        let mem_bytes = u64::from(self.mem_kib).saturating_mul(1024);
        let guard = acquire_kdf_guard(
            &adm,
            &self.sem,
            mem_bytes,
            "password hashing busy; retry shortly",
        )
        .await?;

        let pw = password.as_bytes().to_vec();
        let mem_kib = self.mem_kib;
        let iterations = self.iterations;
        let parallelism = self.parallelism;
        let rng = self.rng.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let mut salt_bytes = [0u8; SALT_LEN];
            rng.fill(&mut salt_bytes)
                .map_err(|_| MonarrError::Internal("CSPRNG failure generating salt".into()))?;
            let params = Params::new(mem_kib, iterations, parallelism, None)
                .map_err(|e| MonarrError::Internal(format!("argon2 params: {e}")))?;
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            argon2
                .hash_password_with_salt(&pw, &salt_bytes)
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
        let adm = self.admission.get();
        let mem_bytes = verify_kdf_memory_bytes(encoded_hash, self.mem_kib);
        let guard = acquire_kdf_guard(
            &adm,
            &self.sem,
            mem_bytes,
            "password verification busy; retry shortly",
        )
        .await?;

        let pw = password.as_bytes().to_vec();
        let encoded = encoded_hash.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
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

/// Serialized PBKDF2-HMAC-SHA256 PHC password hasher backed by `ring`, governed by shared
/// `SharedAdmissionController` (`AdmissionKind::Argon2Kdf`) plus local `Semaphore(1)` serialization.
#[derive(Clone)]
pub struct Pbkdf2PasswordHasher {
    iterations: u32,
    sem: Arc<Semaphore>,
    admission: AdmissionSlot,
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
            admission: AdmissionSlot::default(),
            rng: SystemRandom::new(),
        }
    }

    pub fn with_admission(self, admission: SharedAdmissionController) -> Self {
        self.admission.set(admission);
        self
    }

    /// Lightweight hasher preset strictly for fast unit tests.
    pub fn for_tests() -> Self {
        Self {
            iterations: 1_000,
            sem: Arc::new(Semaphore::new(1)),
            admission: AdmissionSlot::default(),
            rng: SystemRandom::new(),
        }
    }
}

#[async_trait]
impl PasswordHasher for Pbkdf2PasswordHasher {
    fn algorithm_id(&self) -> &'static str {
        "pbkdf2-sha256"
    }

    fn set_admission(&self, admission: SharedAdmissionController) {
        self.admission.set(admission);
    }

    fn set_admission_if_unset(&self, admission: SharedAdmissionController) {
        self.admission.set_if_unset(admission);
    }

    async fn hash_password(&self, password: &str) -> Result<String> {
        validate_password_bounds(password)?;
        let adm = self.admission.get();
        let guard =
            acquire_kdf_guard(&adm, &self.sem, MIB, "password hashing busy; retry shortly").await?;

        let pw = password.as_bytes().to_vec();
        let iters = NonZeroU32::new(self.iterations.max(1)).expect("non-zero iterations");
        let rng = self.rng.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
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
        let adm = self.admission.get();
        let guard = acquire_kdf_guard(
            &adm,
            &self.sem,
            MIB,
            "password verification busy; retry shortly",
        )
        .await?;

        let pw = password.as_bytes().to_vec();
        let encoded = encoded_hash.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            verify_pbkdf2_phc(&pw, &encoded)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("password verify task panicked: {e}")))?
    }
}

// Enforce the character minimum only when creating a password. Existing
// passwords made under the old byte minimum must still verify unchanged.
fn validate_password_bounds(password: &str) -> Result<()> {
    if password.len() > MAX_PASSWORD_LEN {
        return Err(MonarrError::Parse(format!(
            "password exceeds the maximum of {MAX_PASSWORD_LEN} bytes"
        )));
    }
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(MonarrError::Parse(format!(
            "password must be at least {MIN_PASSWORD_CHARS} characters"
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

    pub fn can_playback(&self) -> bool {
        self.enabled && (self.is_admin() || self.permissions.contains(Permission::Playback))
    }

    pub fn can_request(&self, is_4k: bool) -> bool {
        if !self.enabled {
            return false;
        }
        if self.is_admin() {
            return true;
        }
        if self.role == UserRole::Viewer {
            return false;
        }
        if is_4k {
            self.allow_4k_requests || self.permissions.contains(Permission::Request4k)
        } else {
            self.permissions.contains(Permission::Request)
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
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub email: Option<Option<String>>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub display_name: Option<Option<String>>,
    pub role: Option<UserRole>,
    pub permissions: Option<PermissionFlags>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
    pub movie_quota_limit: Option<Option<u32>>,
    pub movie_quota_days: Option<u32>,
    #[serde(default, deserialize_with = "monarr_core::deserialize_double_option")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<InviteScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInviteRedemptionRecord {
    pub id: String,
    pub invite_id: String,
    pub user_id: String,
    pub redeemed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// Optional server, provider, library, and playback constraints bound to an invite.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InviteScope {
    #[serde(
        default,
        alias = "serverInstance",
        alias = "serverId",
        skip_serializing_if = "Option::is_none"
    )]
    pub server_instance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ExternalAuthProvider>,
    #[serde(
        default,
        alias = "libraryScopes",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub library_scopes: Vec<String>,
    #[serde(default, alias = "allowPlayback")]
    pub allow_playback: bool,
}

fn invite_scope_kv_key(invite_id: &str) -> String {
    format!("seerr:invite_scope:{}", invite_id.trim())
}

fn normalize_invite_scope(scope: InviteScope) -> Result<InviteScope> {
    let server_instance = match scope.server_instance {
        Some(raw) => Some(external_identity::validate_scoped_component(
            &raw,
            "server_instance",
            128,
        )?),
        None => None,
    };
    if scope.library_scopes.len() > 64 {
        return Err(MonarrError::Parse(
            "library_scopes exceeds maximum of 64 entries".into(),
        ));
    }
    let mut library_scopes = Vec::with_capacity(scope.library_scopes.len());
    for raw in scope.library_scopes {
        let norm = external_identity::validate_scoped_component(&raw, "library_scope", 64)?;
        if !library_scopes.contains(&norm) {
            library_scopes.push(norm);
        }
    }
    Ok(InviteScope {
        server_instance,
        provider: scope.provider,
        library_scopes,
        allow_playback: scope.allow_playback,
    })
}

/// Multi-user authentication, RBAC permissions, session tokens, Plex OAuth linking,
/// and transactional invite redemption backed by Migration `0022`.
#[derive(Clone)]
pub struct AuthService {
    db: Database,
    vault: SecretVault,
    hasher: Arc<dyn PasswordHasher>,
    admission: SharedAdmissionController,
    session_cfg: SessionConfig,
    rng: SystemRandom,
}

impl AuthService {
    pub fn new(db: Database, vault: SecretVault) -> Self {
        let admission = SharedAdmissionController::shared();
        Self {
            db,
            vault,
            hasher: Arc::new(Argon2idPasswordHasher::new().with_admission(admission.clone())),
            admission,
            session_cfg: SessionConfig::default(),
            rng: SystemRandom::new(),
        }
    }

    pub fn with_admission(mut self, admission: SharedAdmissionController) -> Self {
        self.hasher.set_admission(admission.clone());
        self.admission = admission;
        self
    }

    pub fn set_admission(&mut self, admission: SharedAdmissionController) {
        self.hasher.set_admission(admission.clone());
        self.admission = admission;
    }

    pub fn admission(&self) -> &SharedAdmissionController {
        &self.admission
    }

    pub fn with_password_hasher(mut self, hasher: Arc<dyn PasswordHasher>) -> Self {
        hasher.set_admission_if_unset(self.admission.clone());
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
                let mut stmt = conn
                    .prepare("SELECT role, notify_prefs_json FROM users WHERE enabled = 1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut count = 0usize;
                for row in rows {
                    let (role_s, prefs_s) =
                        row.map_err(|e| MonarrError::Database(e.to_string()))?;
                    let role = UserRole::parse(&role_s);
                    let bits = prefs_s
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| v.get("permissions").and_then(Value::as_u64))
                        .and_then(|n| u32::try_from(n).ok())
                        .map(PermissionFlags::from_bits);
                    if role == UserRole::Admin
                        || bits.is_some_and(|p| p.has_raw_bit(Permission::Admin))
                    {
                        count += 1;
                    }
                }
                Ok(count)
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
                validate_new_local_login(&username, email.as_deref())?;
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

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                check_new_identifiers_tx(&tx, Some(&rec.username), rec.email.as_deref(), None)?;
                insert_user_row(&tx, &rec, password_hash.as_deref())?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(rec)
            })
            .await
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

        let email_supplied = patch.email.is_some();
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
        let prev_role = user.role;
        let mut revoke_sessions = false;
        if let Some(role) = patch.role {
            user.role = role;
            if role != prev_role {
                let role_defaults = PermissionFlags::default_for_role(role);
                if patch.permissions.is_none() {
                    user.permissions = role_defaults;
                }
                if patch.auto_approve_movies.is_none() {
                    user.auto_approve_movies = role_defaults.contains(Permission::AutoApprove);
                }
                if patch.auto_approve_tv.is_none() {
                    user.auto_approve_tv = role_defaults.contains(Permission::AutoApprove);
                }
                if patch.auto_approve_4k.is_none() {
                    user.auto_approve_4k = role_defaults.contains(Permission::AutoApprove4k);
                }
                if patch.allow_4k_requests.is_none() {
                    user.allow_4k_requests = role_defaults.contains(Permission::Request4k);
                }
                if role != UserRole::Admin && prev_role != role {
                    revoke_sessions = true;
                }
            }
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
        if let Some(p) = patch.permissions {
            user.permissions = p;
        }
        // Explicit denials override overlapping grants in either a replacement mask
        // or the stored mask. Preserve all unrelated permissions.
        if (patch.auto_approve_movies == Some(false) || patch.auto_approve_tv == Some(false))
            && user.permissions.has_raw_bit(Permission::AutoApprove)
        {
            // A mask-only grant covered both kinds. Keep the unedited kind enabled.
            user.auto_approve_movies = patch.auto_approve_movies.unwrap_or(true);
            user.auto_approve_tv = patch.auto_approve_tv.unwrap_or(true);
            user.permissions.revoke(Permission::AutoApprove);
        }
        if patch.allow_4k_requests == Some(false) {
            // 4K automatic approval itself grants 4K requests.
            user.auto_approve_4k = false;
            user.permissions.revoke(Permission::Request4k);
            user.permissions.revoke(Permission::AutoApprove4k);
        } else if patch.auto_approve_4k == Some(false) {
            user.permissions.revoke(Permission::AutoApprove4k);
        }
        if let Some(v) = patch.enabled {
            user.enabled = v;
        }
        if !user.enabled || new_pw_hash.is_some() {
            revoke_sessions = true;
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

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if (user.role != UserRole::Admin || !user.enabled)
                    && is_enabled_admin_tx(&tx, &user.id)?
                    && count_other_enabled_admins_tx(&tx, &user.id)? == 0
                {
                    return Err(MonarrError::Policy(
                        "cannot demote or disable the last enabled admin".into(),
                    ));
                }
                // Another edit may have committed while a password was being hashed.
                // Compare with the stored email under this write lock. Existing legacy
                // overlaps must not stop unrelated edits or case-only corrections.
                let (username, stored_email, same_email, has_password): (String, Option<String>, bool, bool) = tx
                    .query_row(
                        "SELECT username, email, email IS ?2, coalesce(trim(password_hash), '') != ''
                         FROM users WHERE id = ?1",
                        params![user.id, user.email],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .ok_or_else(|| MonarrError::NotFound("user not found".into()))?;
                user.username = username;
                // Password login checks both columns regardless of auth_provider.
                let usable = |candidate: Option<&str>| -> Result<bool> {
                    let Some(value) = candidate.filter(|v| valid_login_identifier(v)) else {
                        return Ok(false);
                    };
                    Ok(!login_identifier_taken_tx(&tx, value, Some(&user.id))?)
                };
                let replacing_login = email_supplied
                    && !same_email
                    && has_password
                    && usable(stored_email.as_deref())?;
                if !email_supplied {
                    user.email = stored_email;
                } else if !same_email {
                    check_new_identifiers_tx(&tx, None, user.email.as_deref(), Some(&user.id))?;
                }
                if (new_pw_hash.is_some() || replacing_login)
                    && !usable(Some(&user.username))?
                    && !usable(user.email.as_deref())?
                {
                    return Err(MonarrError::Policy(
                        "Keep or add a unique email address that doesn’t start with __ so this account can sign in with a password.".into(),
                    ));
                }
                let notify_s = serde_json::to_string(&user.notify_prefs_json)
                    .unwrap_or_else(|_| "{}".to_string());
                tx.execute(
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
                        user.id,
                        user.email,
                        user.display_name,
                        user.role.as_str(),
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
                        user.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(map_user_write_error)?;
                if let Some(ref pw_hash) = new_pw_hash {
                    tx.execute(
                        "UPDATE users SET password_hash = ?2,
                            auth_provider = CASE
                                WHEN lower(auth_provider) IN ('jellyfin', 'emby', 'both') THEN auth_provider
                                WHEN plex_user_id IS NOT NULL THEN 'both'
                                ELSE 'local'
                            END
                         WHERE id = ?1",
                        params![user.id, pw_hash],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                if revoke_sessions {
                    tx.execute(
                        "UPDATE user_sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL",
                        params![user.id, user.updated_at.to_rfc3339()],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(user)
            })
            .await
    }

    /// Self-service password change requiring verification of `current_password`, updating
    /// the hash in a single `IMMEDIATE` transaction while preserving external `auth_provider`
    /// and revoking all active sessions for the user.
    pub async fn change_user_password(
        &self,
        user_id: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<()> {
        if current_password.is_empty() {
            return Err(MonarrError::Policy("currentPassword is required".into()));
        }
        if new_password.is_empty() {
            return Err(MonarrError::Parse("newPassword cannot be empty".into()));
        }
        let id = user_id.to_string();
        let existing_hash: Option<String> = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT password_hash FROM users WHERE id = ?1",
                    params![&id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .ok_or_else(|| MonarrError::NotFound(format!("user '{id}' not found")))
            })
            .await?;
        let Some(ref hash) = existing_hash else {
            return Err(MonarrError::Policy(
                "current account has no local password configured".into(),
            ));
        };
        if !self.hasher.verify_password(current_password, hash).await? {
            return Err(MonarrError::Policy("currentPassword is incorrect".into()));
        }
        let new_hash = self.hasher.hash_password(new_password).await?;
        let uid = user_id.to_string();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "UPDATE users SET password_hash = ?2,
                        auth_provider = CASE
                            WHEN lower(auth_provider) IN ('jellyfin', 'emby', 'both') THEN auth_provider
                            WHEN plex_user_id IS NOT NULL THEN 'both'
                            ELSE 'local'
                        END,
                        updated_at = ?3
                     WHERE id = ?1",
                    params![uid, new_hash, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "UPDATE user_sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL",
                    params![uid, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn delete_user(&self, user_id: &str) -> Result<bool> {
        let id = user_id.to_string();
        let deleted = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if is_enabled_admin_tx(&tx, &id)? && count_other_enabled_admins_tx(&tx, &id)? == 0 {
                    return Err(MonarrError::Policy(
                        "cannot delete the last enabled admin".into(),
                    ));
                }
                external_identity::cleanup_user_external_state_tx(&tx, &id)?;
                let n = tx
                    .execute("DELETE FROM users WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await?;
        if deleted {
            let vault_key = plex_token_vault_key(user_id);
            let _ = self.db.delete_vault_secret(&vault_key).await;
        }
        Ok(deleted)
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
                let mut stmt = conn
                    .prepare(&format!(
                        "{USER_SELECT_WITH_PW_SQL} WHERE username = ?1 OR email = ?1"
                    ))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![ident], |row| {
                        let user = map_user_row(row)?;
                        let pw_hash: Option<String> = row.get(22)?;
                        Ok((user, pw_hash))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut matches = Vec::new();
                for row in rows {
                    matches.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                    if matches.len() > 1 {
                        return Err(MonarrError::Policy("ambiguous login identifier".into()));
                    }
                }
                Ok(matches.into_iter().next())
            })
            .await?;

        let Some((user, Some(pw_hash))) = found else {
            return Err(MonarrError::Policy("invalid username or password".into()));
        };
        let ok = self.hasher.verify_password(password, &pw_hash).await?;
        if !ok || !user.enabled {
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

        let sealed_token = match plex.plex_token.as_ref() {
            Some(token) if !token.expose_secret().trim().is_empty() => {
                let key = monarr_core::validate_secret_key(&plex_token_vault_key(user_id))?;
                let (ct, nonce) = self.vault.seal(&key, token.expose_secret())?;
                let hint = monarr_core::mask_secret_hint(token.expose_secret());
                Some((key, ct, nonce, hint))
            }
            _ => None,
        };

        let uid = user_id.to_string();
        let thumb = plex.thumb_url.clone();
        let now = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let prev_plex_user_id: Option<String> = tx
                    .query_row(
                        "SELECT plex_user_id FROM users WHERE id = ?1",
                        params![uid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .ok_or_else(|| MonarrError::NotFound(format!("user '{uid}' not found")))?;

                tx.execute(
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

                if let Some((key, ct, nonce, hint)) = sealed_token {
                    Database::upsert_vault_secret_on_conn(
                        &tx,
                        &key,
                        &ct,
                        &nonce,
                        "Seerr User Plex Token",
                        &hint,
                    )?;
                } else if prev_plex_user_id.as_deref() != Some(pid.as_str()) {
                    let vault_key = plex_token_vault_key(&uid);
                    tx.execute(
                        "DELETE FROM secrets_vault WHERE key = ?1",
                        params![vault_key],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                let updated = tx
                    .query_row(
                        &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                        params![uid],
                        map_user_row,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(updated)
            })
            .await
    }

    /// Preview only. Snapshot the four identity columns once; the actual import
    /// rechecks each selected friend under the write lock.
    pub async fn eligible_plex_friends(
        &self,
        candidates: Vec<PlexUserLinkInput>,
    ) -> Result<Vec<PlexUserLinkInput>> {
        let friends: Vec<_> = candidates
            .into_iter()
            .filter_map(|input| normalize_plex_friend(input).ok())
            .collect();
        if friends.is_empty() {
            return Ok(friends);
        }
        let (mut ids, names, mut logins) = self
            .db
            .with_conn(|conn| {
                let mut ids = HashSet::new();
                let mut names = HashSet::new();
                let mut logins = HashSet::new();
                let mut stmt = conn
                    .prepare("SELECT plex_user_id, plex_username, username, email FROM users")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for row in rows {
                    let (id, name, username, email) =
                        row.map_err(|e| MonarrError::Database(e.to_string()))?;
                    // SQLite NOCASE folds ASCII only. Provider IDs remain case-sensitive.
                    ids.extend(id);
                    names.extend(name.map(|v| v.to_ascii_lowercase()));
                    logins.insert(username.to_ascii_lowercase());
                    logins.extend(email.map(|v| v.to_ascii_lowercase()));
                }
                Ok((ids, names, logins))
            })
            .await?;

        let mut eligible = Vec::new();
        for friend in friends {
            let name = friend.plex_username.to_ascii_lowercase();
            let known = ids.contains(&friend.plex_user_id) || names.contains(&name);
            if can_import_plex_friend(&friend, known, |value| {
                Ok(logins.contains(&value.to_ascii_lowercase()))
            })? {
                // Earlier eligible friends also claim their login identifiers.
                ids.insert(friend.plex_user_id.clone());
                logins.insert(name);
                logins.extend(friend.email.as_ref().map(|v| v.to_ascii_lowercase()));
                eligible.push(friend);
            }
        }
        Ok(eligible)
    }

    /// Import only new friends. Never sign in, store a token or link an existing account.
    pub async fn import_plex_friend(
        &self,
        input: PlexUserLinkInput,
    ) -> Result<Option<SeerrUserRecord>> {
        let friend = normalize_plex_friend(input)?;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let imported = insert_plex_friend_tx(&tx, &friend)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(imported)
            })
            .await
    }

    /// A reviewed selection is all-or-nothing. If any identity was claimed
    /// after preview, dropping the transaction also undoes earlier inserts.
    pub async fn import_selected_plex_friends(
        &self,
        friends: Vec<PlexUserLinkInput>,
    ) -> Result<usize> {
        if !(1..=500).contains(&friends.len()) {
            return Err(MonarrError::Parse(
                "Choose 1 to 500 different Plex friends.".into(),
            ));
        }
        let friends = friends
            .into_iter()
            .map(normalize_plex_friend)
            .collect::<Result<Vec<_>>>()?;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for friend in &friends {
                    if insert_plex_friend_tx(&tx, friend)?.is_none() {
                        return Err(MonarrError::Policy(
                            "Plex friends changed. Review the list again.".into(),
                        ));
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(friends.len())
            })
            .await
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
            let mut rec = new_plex_account(&plex, default_role)?;
            rec.last_login_at = Some(rec.created_at);
            let rec = self
                .db
                .with_conn(move |conn| {
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    // The provider ID is authoritative. Allocate a distinct local
                    // name and omit a conflicting optional email, as for other providers.
                    let mut rec = rec;
                    rec.username = allocate_unique_username_tx(&tx, &rec.username)?;
                    if let Some(email) = rec.email.as_deref() {
                        if login_identifier_taken_tx(&tx, email, None)? {
                            rec.email = None;
                        }
                    }
                    insert_user_row(&tx, &rec, None)?;
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(rec)
                })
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
                let enabled: Option<i64> = conn
                    .query_row(
                        "SELECT enabled FROM users WHERE id = ?1",
                        params![uid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                match enabled {
                    None => return Err(MonarrError::NotFound(format!("user '{uid}' not found"))),
                    Some(0) => {
                        return Err(MonarrError::Policy("user account is disabled".into()));
                    }
                    Some(_) => {}
                }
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
                            let created_at = parse_dt_col_opt(&r.get::<_, String>(27)?);
                            let last_seen_at = parse_dt_col_opt(&r.get::<_, String>(28)?);
                            let expires_at = parse_dt_col_opt(&r.get::<_, String>(29)?);
                            let revoked_at = r
                                .get::<_, Option<String>>(30)?
                                .map(|s| parse_dt_col(&s));
                            Ok((
                                user,
                                r.get::<_, String>(22)?,
                                r.get::<_, String>(23)?,
                                r.get::<_, Option<String>>(25)?,
                                r.get::<_, Option<String>>(26)?,
                                created_at,
                                last_seen_at,
                                expires_at,
                                revoked_at,
                                stored_hash,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let Some((
                    user,
                    sess_id,
                    sess_user_id,
                    user_agent,
                    ip_hint,
                    Some(created_at),
                    Some(last_seen_at),
                    Some(expires_at),
                    revoked_at,
                    stored_hash,
                )) = row
                else {
                    return Ok(None);
                };
                let mut sess = SessionRecord {
                    id: sess_id,
                    user_id: sess_user_id,
                    user_agent,
                    ip_hint,
                    created_at,
                    last_seen_at,
                    expires_at,
                    revoked_at,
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
        self.create_invite_inner(input, None).await
    }

    /// Create an invite bound to explicit server, provider, library, and/or playback constraints.
    pub async fn create_scoped_invite(
        &self,
        input: CreateInviteInput,
        scope: InviteScope,
    ) -> Result<UserInviteRecord> {
        let normalized = normalize_invite_scope(scope)?;
        self.create_invite_inner(input, Some(normalized)).await
    }

    async fn create_invite_inner(
        &self,
        input: CreateInviteInput,
        scope: Option<InviteScope>,
    ) -> Result<UserInviteRecord> {
        let now = Utc::now();
        let expires_at = input
            .expiry_hours
            .map(|h| {
                i64::try_from(h.max(1))
                    .ok()
                    .and_then(ChronoDuration::try_hours)
                    .and_then(|delta| now.checked_add_signed(delta))
                    .ok_or_else(|| MonarrError::Parse("invite expiry is out of range".into()))
            })
            .transpose()?;
        let max_uses = input.max_uses.unwrap_or(1);
        if !(1..=100).contains(&max_uses) {
            return Err(MonarrError::Parse(
                "invite max_uses must be between 1 and 100".into(),
            ));
        }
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
            max_uses,
            uses: 0,
            expires_at,
            note: input
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            created_at: now,
            scope,
        };
        let r = rec.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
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
                if let Some(ref sc) = r.scope {
                    let val = serde_json::to_value(sc)
                        .map_err(|e| MonarrError::Parse(format!("serialize invite scope: {e}")))?;
                    external_identity::upsert_kv_tx(
                        &tx,
                        &invite_scope_kv_key(&r.id),
                        &val,
                        &r.created_at.to_rfc3339(),
                    )?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
        Ok(rec)
    }

    /// Return any explicit `InviteScope` attached to `invite_id`.
    pub async fn get_invite_scope(&self, invite_id: &str) -> Result<Option<InviteScope>> {
        let key = invite_scope_kv_key(invite_id);
        self.db
            .with_conn(move |conn| {
                let Some(val) = external_identity::load_kv_json_tx(conn, &key)? else {
                    return Ok(None);
                };
                let scope: InviteScope = serde_json::from_value(val)
                    .map_err(|e| MonarrError::Parse(format!("corrupt invite scope: {e}")))?;
                Ok(Some(scope))
            })
            .await
    }

    pub async fn list_invites(&self) -> Result<Vec<UserInviteRecord>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, code, created_by_user_id, created_by_label, assigned_role,
                                movie_quota_limit, tv_quota_limit, allow_4k_requests,
                                max_uses, uses, expires_at, note, created_at,
                                (SELECT value_json FROM kv_settings WHERE key='seerr:invite_scope:' || user_invites.id)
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
                            max_uses, uses, expires_at, note, created_at,
                            (SELECT value_json FROM kv_settings WHERE key='seerr:invite_scope:' || user_invites.id)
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
        self.redeem_invite_inner(input, None, None, None).await
    }

    /// Atomically redeem a server/provider-scoped invite inside a SQLite `BEGIN IMMEDIATE`
    /// transaction, enforcing `InviteScope`, optional playback grant, and optional atomic
    /// `(provider, server_instance, remote_user_id)` binding without partial writes on collision.
    pub async fn redeem_scoped_invite(
        &self,
        input: RedeemInviteInput,
        server_instance: Option<&str>,
        provider: Option<ExternalAuthProvider>,
        remote_user_id: Option<&str>,
    ) -> Result<(SeerrUserRecord, UserInviteRecord, IssuedSession)> {
        self.redeem_invite_inner(input, server_instance, provider, remote_user_id)
            .await
    }

    async fn redeem_invite_inner(
        &self,
        input: RedeemInviteInput,
        server_instance: Option<&str>,
        provider: Option<ExternalAuthProvider>,
        remote_user_id: Option<&str>,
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

        let req_server = match server_instance {
            Some(raw) => Some(external_identity::validate_scoped_component(
                raw,
                "server_instance",
                128,
            )?),
            None => None,
        };
        let req_remote_uid = match remote_user_id {
            Some(raw) => Some(external_identity::validate_scoped_component(
                raw,
                "remote_user_id",
                128,
            )?),
            None => None,
        };
        if req_remote_uid.is_some() && (provider.is_none() || req_server.is_none()) {
            return Err(MonarrError::Parse(
                "external invite binding requires both provider and server_instance".into(),
            ));
        }

        if let Some(ref plex) = input.plex {
            if plex.plex_user_id.trim().is_empty() || plex.plex_username.trim().is_empty() {
                return Err(MonarrError::Parse(
                    "plex_user_id and plex_username are required".into(),
                ));
            }
        }
        let has_external_identity = input.plex.is_some()
            || (provider.is_some() && req_server.is_some() && req_remote_uid.is_some());
        let pw_hash = if let Some(ref pw) = input.password {
            if !has_external_identity {
                validate_new_local_login(&username, email.as_deref())?;
            }
            Some(self.hasher.hash_password(pw.expose_secret()).await?)
        } else if !has_external_identity {
            return Err(MonarrError::Parse(
                "invite redemption requires a password or external identity".into(),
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
        let sealed_token = match input.plex.as_ref().and_then(|p| p.plex_token.as_ref()) {
            Some(token) if !token.expose_secret().trim().is_empty() => {
                let key = monarr_core::validate_secret_key(&plex_token_vault_key(&user_id))?;
                let (ct, nonce) = self.vault.seal(&key, token.expose_secret())?;
                let hint = monarr_core::mask_secret_hint(token.expose_secret());
                Some((key, ct, nonce, hint))
            }
            _ => None,
        };
        let (created_user, updated_invite) = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let inv_row = tx
                    .query_row(
                        "SELECT id, code, created_by_user_id, created_by_label, assigned_role,
                                movie_quota_limit, tv_quota_limit, allow_4k_requests,
                                max_uses, uses, expires_at, note, created_at,
                                (SELECT value_json FROM kv_settings WHERE key='seerr:invite_scope:' || user_invites.id)
                         FROM user_invites WHERE code = ?1",
                        params![code],
                        |row| {
                            let raw_exp: Option<String> = row.get(10)?;
                            let inv = map_invite_row(row)?;
                            Ok((inv, raw_exp))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let Some((mut inv, raw_exp)) = inv_row else {
                    return Err(MonarrError::NotFound(format!(
                        "invite code '{code}' not found"
                    )));
                };
                if let Some(ref exp_str) = raw_exp {
                    match parse_dt_col_opt(exp_str) {
                        Some(exp_dt) if exp_dt > now => {}
                        _ => {
                            return Err(MonarrError::Policy("invite code has expired".into()));
                        }
                    }
                }
                if inv.uses >= inv.max_uses {
                    return Err(MonarrError::Policy("invite code max uses exhausted".into()));
                }

                let stored_scope = inv.scope.as_ref();
                if let Some(scope) = stored_scope {
                    if (scope.provider.is_some() || scope.server_instance.is_some())
                        && req_remote_uid.is_none()
                    {
                        return Err(MonarrError::Policy("scoped invite requires a verified external identity".into()));
                    }
                    if let Some(ref expected_srv) = scope.server_instance {
                        if req_server.as_deref() != Some(expected_srv.as_str()) {
                            return Err(MonarrError::Policy(
                                "invite is restricted to a different media server instance".into(),
                            ));
                        }
                    }
                    if let Some(expected_prov) = scope.provider {
                        if provider != Some(expected_prov) {
                            return Err(MonarrError::Policy(
                                "invite is restricted to a different identity provider".into(),
                            ));
                        }
                    }
                }

                check_new_identifiers_tx(&tx, Some(&username), email.as_deref(), None)?;
                let changed = tx
                    .execute(
                        "UPDATE user_invites
                         SET uses = uses + 1
                         WHERE id = ?1 AND uses = ?2 AND uses < max_uses",
                        params![inv.id, i64::from(inv.uses)],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if changed != 1 {
                    return Err(MonarrError::Policy("invite code max uses exhausted".into()));
                }
                inv.uses = inv.uses.saturating_add(1);

                let mut perms = PermissionFlags::default_for_role(inv.assigned_role);
                if inv.allow_4k_requests {
                    perms.grant(Permission::Request4k);
                }
                if stored_scope.is_some_and(|s| s.allow_playback) {
                    perms.grant(Permission::Playback);
                }
                let auth_provider = match (&pw_hash, &plex_info, provider) {
                    (Some(_), Some(_), _) => "both",
                    (Some(_), None, Some(_)) if req_remote_uid.is_some() => "both",
                    (Some(_), None, _) => "local",
                    (None, Some(_), _) => "plex",
                    (None, None, Some(ExternalAuthProvider::Plex)) => "plex",
                    (None, None, Some(ExternalAuthProvider::Jellyfin)) => "jellyfin",
                    (None, None, Some(ExternalAuthProvider::Emby)) => "emby",
                    (None, None, None) => "local",
                };
                let mut notify_prefs = json!({ "permissions": perms.bits() });
                if let Some(scope) = stored_scope {
                    if let Some(obj) = notify_prefs.as_object_mut() {
                        obj.insert(
                            "invite_scope".to_string(),
                            serde_json::to_value(scope).map_err(|e| {
                                MonarrError::Parse(format!("serialize invite scope: {e}"))
                            })?,
                        );
                        if scope.allow_playback {
                            obj.insert("media_playback".to_string(), json!(true));
                        }
                    }
                }
                let user = SeerrUserRecord {
                    id: uid_for_tx.clone(),
                    username: username.clone(),
                    email,
                    display_name,
                    role: inv.assigned_role,
                    permissions: perms,
                    auth_provider: auth_provider.to_string(),
                    plex_user_id: plex_info
                        .as_ref()
                        .map(|p| p.plex_user_id.trim().to_string()),
                    plex_username: plex_info
                        .as_ref()
                        .map(|p| p.plex_username.trim().to_string()),
                    plex_thumb_url: plex_info.as_ref().and_then(|p| p.thumb_url.clone()),
                    movie_quota_limit: inv.movie_quota_limit,
                    movie_quota_days: 7,
                    tv_quota_limit: inv.tv_quota_limit,
                    tv_quota_days: 7,
                    auto_approve_movies: perms.contains(Permission::AutoApprove),
                    auto_approve_tv: perms.contains(Permission::AutoApprove),
                    auto_approve_4k: perms.contains(Permission::AutoApprove4k),
                    allow_4k_requests: inv.allow_4k_requests
                        || perms.contains(Permission::Request4k),
                    notify_prefs_json: notify_prefs,
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    last_login_at: Some(now),
                };

                insert_user_row(&tx, &user, pw_hash.as_deref())?;

                if let (Some(prov), Some(srv), Some(rid)) =
                    (provider, req_server.as_deref(), req_remote_uid.as_deref())
                {
                    external_identity::bind_external_identity_kv_tx(
                        &tx,
                        &user.id,
                        prov,
                        srv,
                        rid,
                        &user.username,
                        now,
                    )?;
                }

                if let Some((key, ct, nonce, hint)) = sealed_token {
                    Database::upsert_vault_secret_on_conn(
                        &tx,
                        &key,
                        &ct,
                        &nonce,
                        "Seerr User Plex Token",
                        &hint,
                    )?;
                }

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
}

// Local sign-in checks both columns, even for disabled or external accounts.
// Use SQLite's column collations here too, inside the transaction that writes.
pub(super) fn login_identifier_taken_tx(
    tx: &monarr_db::rusqlite::Connection,
    value: &str,
    except: Option<&str>,
) -> Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM users
         WHERE (username = ?1 OR email = ?1) AND (?2 IS NULL OR id != ?2))",
        params![value, except],
        |row| row.get(0),
    )
    .map_err(|e| MonarrError::Database(e.to_string()))
}

fn check_new_identifiers_tx(
    tx: &monarr_db::rusqlite::Connection,
    username: Option<&str>,
    email: Option<&str>,
    except: Option<&str>,
) -> Result<()> {
    for (candidate, field) in [(username, "username"), (email, "email address")] {
        if let Some(value) = candidate {
            if login_identifier_taken_tx(tx, value, except)? {
                return Err(MonarrError::Policy(format!(
                    "That {field} is already in use. Choose another {field}."
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn allocate_unique_username_tx(
    tx: &monarr_db::rusqlite::Connection,
    base: &str,
) -> Result<String> {
    if !login_identifier_taken_tx(tx, base, None)? {
        return Ok(base.to_owned());
    }
    for i in 1..=999u32 {
        let candidate = format!("{base}_{i}");
        if !login_identifier_taken_tx(tx, &candidate, None)? {
            return Ok(candidate);
        }
    }
    let candidate = format!("{base}_{}", &Uuid::new_v4().simple().to_string()[..6]);
    check_new_identifiers_tx(tx, Some(&candidate), None, None)?;
    Ok(candidate)
}

fn normalize_plex_friend(mut input: PlexUserLinkInput) -> Result<PlexUserLinkInput> {
    input.plex_token = None;
    input.plex_user_id = input.plex_user_id.trim().to_owned();
    if input.plex_user_id.is_empty() || input.plex_user_id.chars().any(char::is_control) {
        return Err(MonarrError::Parse("Invalid Plex friend ID".into()));
    }
    input.plex_username = normalize_username(&input.plex_username)?;
    input.email = normalize_optional_email(input.email.as_deref())?;
    Ok(input)
}

fn can_import_plex_friend(
    friend: &PlexUserLinkInput,
    known: bool,
    login_taken: impl Fn(&str) -> Result<bool>,
) -> Result<bool> {
    if known || login_taken(&friend.plex_username)? {
        return Ok(false);
    }
    if let Some(email) = friend.email.as_deref() {
        return Ok(!login_taken(email)?);
    }
    Ok(true)
}

fn insert_plex_friend_tx(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    friend: &PlexUserLinkInput,
) -> Result<Option<SeerrUserRecord>> {
    let known: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE plex_user_id = ?1
                OR plex_username = ?2 COLLATE NOCASE)",
            params![friend.plex_user_id, friend.plex_username],
            |row| row.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    if !can_import_plex_friend(friend, known, |value| {
        login_identifier_taken_tx(tx, value, None)
    })? {
        return Ok(None);
    }
    let rec = new_plex_account(friend, UserRole::Requester)?;
    insert_user_row(tx, &rec, None)?;
    Ok(Some(rec))
}

fn new_plex_account(plex: &PlexUserLinkInput, default_role: UserRole) -> Result<SeerrUserRecord> {
    let pid = plex.plex_user_id.trim().to_string();
    if pid.is_empty() {
        return Err(MonarrError::Parse("plex_user_id cannot be empty".into()));
    }
    let username = normalize_username(&plex.plex_username)?;
    let email = normalize_optional_email(plex.email.as_deref())?;
    let perms = PermissionFlags::default_for_role(default_role);
    let now = Utc::now();
    Ok(SeerrUserRecord {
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
        last_login_at: None,
    })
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
    let mut rng = rand::rng();
    (0..8)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

fn valid_login_identifier(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.starts_with("__")
}

// Browser password login reserves "__" for internal identities. Check only new
// local credentials or changes to a usable alias, after normalization.
fn validate_new_local_login(username: &str, email: Option<&str>) -> Result<()> {
    if !valid_login_identifier(username) && !email.is_some_and(valid_login_identifier) {
        return Err(MonarrError::Parse(
            "Choose a username without the reserved __ prefix or add a sign-in email.".into(),
        ));
    }
    Ok(())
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

fn parse_dt_col_opt(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn parse_dt_col(raw: &str) -> DateTime<Utc> {
    parse_dt_col_opt(raw).unwrap_or_else(Utc::now)
}

fn is_enabled_admin_tx(tx: &monarr_db::rusqlite::Transaction<'_>, user_id: &str) -> Result<bool> {
    let row: Option<(String, i64)> = tx
        .query_row(
            "SELECT role, enabled FROM users WHERE id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(matches!(row, Some((role, enabled)) if role.eq_ignore_ascii_case("admin") && enabled != 0))
}

fn count_other_enabled_admins_tx(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    exclude_user_id: &str,
) -> Result<i64> {
    tx.query_row(
        "SELECT COUNT(*) FROM users WHERE role = 'admin' AND enabled = 1 AND id != ?1",
        params![exclude_user_id],
        |r| r.get(0),
    )
    .map_err(|e| MonarrError::Database(e.to_string()))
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
        scope: row
            .get::<_, Option<String>>(13)?
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|err| {
                    monarr_db::rusqlite::Error::FromSqlConversionFailure(
                        13,
                        monarr_db::rusqlite::types::Type::Text,
                        Box::new(err),
                    )
                })
            })
            .transpose()?,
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
    async fn new_password_bounds_keep_legacy_multibyte_sign_ins() {
        let old = "caféété"; // Seven characters, ten bytes.
        let stored = "$pbkdf2-sha256$i=1000$bW9uYXJyLXRlc3Qtc2FsdA$MFVNhmOZYf+htq+9VyOELmTgDdnuFHbhH8ADhHU4k6s";
        let current = Argon2idPasswordHasher::for_tests();
        let legacy = Pbkdf2PasswordHasher::for_tests();
        assert!(current.hash_password(old).await.is_err());
        assert!(legacy.hash_password(old).await.is_err());
        assert!(current.verify_password(old, stored).await.unwrap());
        assert!(legacy.verify_password(old, stored).await.unwrap());
        assert!(validate_password_bounds("caféétés").is_ok());
        assert!(validate_password_bounds(&"é".repeat(512)).is_ok());
        assert!(validate_password_bounds(&"é".repeat(513)).is_err());
    }

    #[tokio::test]
    async fn passwords_stored_by_argon2_0_5_still_verify() {
        let stored = "$argon2id$v=19$m=19456,t=2,p=1$bW9uYXJyLXRlc3Qtc2FsdA$M2j7Cx8B0qldBch3N0mE93yxbrbinuMgGiZPdi7kuN4";
        let hasher = Argon2idPasswordHasher::default();
        for (password, matches) in [
            ("CorrectHorseBatteryStaple!", true),
            ("wrong-password", false),
        ] {
            assert_eq!(
                hasher.verify_password(password, stored).await.unwrap(),
                matches
            );
        }
    }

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

    fn test_auth(db: &Database) -> AuthService {
        AuthService::new(db.clone(), SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
    }

    #[tokio::test]
    async fn importing_plex_friends_never_signs_in_or_changes_existing_accounts() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let input = |id: &str, name: &str, email: &str| PlexUserLinkInput {
            plex_user_id: id.into(),
            plex_username: name.into(),
            email: Some(email.into()),
            thumb_url: None,
            plex_token: Some(SecretString::new("ignored-import-token")),
        };
        let friend = auth
            .import_plex_friend(input(" 42 ", "friend@example.org", "alias@example.org"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(friend.role, UserRole::Requester);
        assert!(friend.enabled);
        assert!(friend.last_login_at.is_none());
        let duplicates = [
            input("42", "renamed", "other@example.org"),
            input("43", "FRIEND@example.org", "other@example.org"),
            input("44", "ALIAS@example.org", "other@example.org"),
            input("45", "reader", "FRIEND@example.org"),
            input("46", "reader", "ALIAS@example.org"),
        ];
        let mut candidates = duplicates.to_vec();
        candidates.extend([
            input("", "no-id", "skip@example.org"),
            input("47", " ", "skip@example.org"),
            input("48", "invalid", "invalid"),
            input(" 51 ", " Third ", "next@example.org"),
            input("49", "NEXT@example.org", "blocked@example.org"),
            input("50", "Second", "last@example.org"),
        ]);
        let eligible = auth.eligible_plex_friends(candidates).await.unwrap();
        assert_eq!(
            eligible
                .iter()
                .map(|f| f.plex_username.as_str())
                .collect::<Vec<_>>(),
            ["Third", "Second"]
        );
        assert_eq!(eligible[0].plex_user_id, "51");
        assert!(eligible.iter().all(|f| f.plex_token.is_none()));
        for duplicate in duplicates {
            assert!(auth.import_plex_friend(duplicate).await.unwrap().is_none());
        }
        let stored = auth.get_user_by_plex_id("42").await.unwrap().unwrap();
        assert_eq!(stored.username, friend.username);
        assert_eq!(stored.updated_at, friend.updated_at);
        assert!(stored.last_login_at.is_none());
        assert_eq!(auth.count_users().await.unwrap(), 1);
        assert!(auth
            .list_user_sessions(&stored.id)
            .await
            .unwrap()
            .is_empty());
        assert!(auth
            .get_user_plex_token(&stored.id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn selected_plex_friends_roll_back_when_the_last_account_is_taken() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let friend = |name: &str| PlexUserLinkInput {
            plex_user_id: format!("plex-{name}"),
            plex_username: name.into(),
            email: None,
            thumb_url: None,
            plex_token: None,
        };
        let selection = auth
            .eligible_plex_friends(vec![friend("first"), friend("last")])
            .await
            .unwrap();
        assert_eq!(selection.len(), 2);
        // A separate import committed after the administrator reviewed the list.
        let prior = auth
            .import_plex_friend(friend("last"))
            .await
            .unwrap()
            .unwrap();
        let result = auth.import_selected_plex_friends(selection).await;
        assert!(matches!(result, Err(MonarrError::Policy(msg))
            if msg == "Plex friends changed. Review the list again."));
        let users = auth.list_users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].id, prior.id);
    }

    #[tokio::test]
    async fn equal_display_names_and_plex_usernames_remain_isolated() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);

        let local_admin = auth
            .create_user(CreateUserInput {
                username: "alice".into(),
                email: None,
                display_name: Some("Alice".into()),
                password: Some(SecretString::new("LocalPass123!")),
                role: UserRole::Admin,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: true,
                auto_approve_tv: true,
                auto_approve_4k: true,
                allow_4k_requests: true,
                enabled: true,
            })
            .await
            .unwrap();

        let (plex_viewer, sess_viewer) = auth
            .authenticate_plex(
                PlexUserLinkInput {
                    plex_user_id: "plex-server-a-101".into(),
                    plex_username: "alice".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("plex-tok-a")),
                },
                true,
                UserRole::Viewer,
                None,
                None,
            )
            .await
            .unwrap();

        let (plex_requester, sess_requester) = auth
            .authenticate_plex(
                PlexUserLinkInput {
                    plex_user_id: "plex-server-b-202".into(),
                    plex_username: "alice".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("plex-tok-b")),
                },
                true,
                UserRole::Requester,
                None,
                None,
            )
            .await
            .unwrap();

        assert_ne!(local_admin.id, plex_viewer.id);
        assert_ne!(local_admin.id, plex_requester.id);
        assert_ne!(plex_viewer.id, plex_requester.id);
        assert_eq!(local_admin.username, "alice");
        assert_eq!(plex_viewer.username, "alice_1");
        assert_eq!(plex_requester.username, "alice_2");

        assert!(local_admin.is_admin());
        assert!(!plex_viewer.can_request(false));
        assert!(!plex_viewer.can_request(true));
        assert!(plex_requester.can_request(false));
        assert!(!plex_requester.can_request(true));

        let (v_user, v_sess) = auth
            .validate_session(sess_viewer.raw_token.expose_secret())
            .await
            .unwrap()
            .expect("viewer session valid");
        assert_eq!(v_user.id, plex_viewer.id);
        assert_eq!(v_sess.user_id, plex_viewer.id);

        let (r_user, r_sess) = auth
            .validate_session(sess_requester.raw_token.expose_secret())
            .await
            .unwrap()
            .expect("requester session valid");
        assert_eq!(r_user.id, plex_requester.id);
        assert_eq!(r_sess.user_id, plex_requester.id);

        // Display name alone must never authenticate a local account.
        let by_display = auth
            .authenticate_local("Alice", "LocalPass123!", None, None)
            .await;
        // Note: SQLite username is COLLATE NOCASE so "Alice" matches "alice" (username),
        // whereas a distinct display name like "Alice Shared" must not match.
        assert!(by_display.is_ok());

        let (shared_user, _) = auth
            .authenticate_plex(
                PlexUserLinkInput {
                    plex_user_id: "plex-server-c-303".into(),
                    plex_username: "Alice Shared".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                },
                true,
                UserRole::Viewer,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(shared_user.display_name.as_deref(), Some("Alice Shared"));
        let by_other_display = auth
            .authenticate_local("Alice Shared", "LocalPass123!", None, None)
            .await;
        assert!(matches!(by_other_display, Err(MonarrError::Policy(_))));
    }

    #[tokio::test]
    async fn disabled_user_and_stale_or_revoked_sessions_are_rejected() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db).with_session_config(SessionConfig {
            absolute_ttl_secs: 3600,
            idle_ttl_secs: 60,
            touch_throttle_secs: 1,
        });

        let user = auth
            .create_user(CreateUserInput {
                username: "stale_check".into(),
                email: Some("stale@example.com".into()),
                display_name: Some("Stale User".into()),
                password: Some(SecretString::new("ValidPassword!99")),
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
            .await
            .unwrap();

        let (_, issued) = auth
            .authenticate_local("stale_check", "ValidPassword!99", None, None)
            .await
            .unwrap();
        assert!(auth
            .validate_session(issued.raw_token.expose_secret())
            .await
            .unwrap()
            .is_some());

        // Disabling the user revokes active sessions and blocks new sessions.
        auth.update_user(
            &user.id,
            UpdateUserInput {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(auth
            .validate_session(issued.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            auth.authenticate_local("stale_check", "ValidPassword!99", None, None)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            auth.create_session(&user.id, None, None).await,
            Err(MonarrError::Policy(_))
        ));

        // Re-enabling the user must not resurrect the previously revoked session.
        auth.update_user(
            &user.id,
            UpdateUserInput {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(auth
            .validate_session(issued.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());

        // Idle-expired and malformed session timestamps are rejected.
        let fresh = auth.create_session(&user.id, None, None).await.unwrap();
        let stale_seen = (Utc::now() - ChronoDuration::seconds(120)).to_rfc3339();
        let sid = fresh.session_id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE user_sessions SET last_seen_at = ?2 WHERE id = ?1",
                params![sid, stale_seen],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(auth
            .validate_session(fresh.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());

        let corrupt = auth.create_session(&user.id, None, None).await.unwrap();
        let corrupt_sid = corrupt.session_id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE user_sessions SET last_seen_at = 'not-a-timestamp' WHERE id = ?1",
                params![corrupt_sid],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(auth
            .validate_session(corrupt.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn revoked_invite_unresolved_plex_and_legacy_auto_approve_role() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);

        let inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Requester,
                movie_quota_limit: None,
                tv_quota_limit: None,
                allow_4k_requests: false,
                max_uses: Some(1),
                expiry_hours: Some(24),
                note: None,
            })
            .await
            .unwrap();

        // A rejected sign-in name must leave this single-use invite available.
        let reserved = auth
            .redeem_invite(RedeemInviteInput {
                code: inv.code.clone(),
                username: "  __reserved".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword!99")),
                plex: None,
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(reserved, Err(MonarrError::Parse(msg)) if msg.contains("reserved")));

        // Unresolved/empty Plex identity must be refused without consuming the invite.
        let bad_redeem = auth
            .redeem_invite(RedeemInviteInput {
                code: inv.code.clone(),
                username: "bad_plex".into(),
                email: None,
                display_name: None,
                password: None,
                plex: Some(PlexUserLinkInput {
                    plex_user_id: "   ".into(),
                    plex_username: "alice".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                }),
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(bad_redeem, Err(MonarrError::Parse(_))));
        assert_eq!(
            auth.get_invite_by_code(&inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );

        // Revoking the invite prevents redemption.
        assert!(auth.delete_invite(&inv.id).await.unwrap());
        let revoked_redeem = auth
            .redeem_invite(RedeemInviteInput {
                code: inv.code.clone(),
                username: "late_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword!99")),
                plex: None,
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(revoked_redeem, Err(MonarrError::NotFound(_))));

        // Unambiguous legacy `auto_approve` role string preserves AutoApprove permission.
        let legacy_id = Uuid::new_v4().to_string();
        let now_s = Utc::now().to_rfc3339();
        let lid = legacy_id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO users (
                    id, username, email, display_name, password_hash, role, auth_provider,
                    movie_quota_days, tv_quota_days, auto_approve_movies, auto_approve_tv,
                    auto_approve_4k, allow_4k_requests, notify_prefs_json, enabled,
                    created_at, updated_at
                 ) VALUES (?1, 'legacy_aa', NULL, 'Legacy AA', NULL, 'auto_approve', 'local',
                           7, 7, 0, 0, 0, 0, '{}', 1, ?2, ?2)",
                params![lid, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let legacy = auth.get_user_by_id(&legacy_id).await.unwrap().unwrap();
        assert_eq!(legacy.role, UserRole::Requester);
        assert!(legacy.permissions.contains(Permission::AutoApprove));
        assert!(legacy.can_request(false));
        assert!(!legacy.is_admin());
    }

    // Before cross-column checks, two different accounts could share a login.
    async fn seed_legacy_email(db: &Database, username: &'static str, email: &'static str) {
        let changed = db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE users SET email = ?1 WHERE username = ?2",
                    params![email, username],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(changed, 1);
    }

    #[tokio::test]
    async fn reserved_login_requires_an_alias_only_when_setting_or_losing_local_credentials() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let account = auth
            .create_user(serde_json::from_value(json!({"username":"__local"})).unwrap())
            .await
            .unwrap();
        let edit = |value| auth.update_user(&account.id, serde_json::from_value(value).unwrap());
        edit(json!({"display_name":"Local"})).await.unwrap();
        assert!(edit(json!({"password":"ValidPassword!99"})).await.is_err());
        edit(json!({"email":"login@example.org","password":"ValidPassword!99"}))
            .await
            .unwrap();
        assert!(edit(json!({"email":null})).await.is_err());
        assert!(edit(json!({"email":"__no@example.org"})).await.is_err());
        let saved = edit(json!({"display_name":"Renamed"})).await.unwrap();
        assert_eq!(saved.email.as_deref(), Some("login@example.org"));
    }

    #[tokio::test]
    async fn login_identifier_conflicts_are_rejected_before_consuming_an_invite() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let create = |value| auth.create_user(serde_json::from_value(value).unwrap());
        create(json!({"username":"name@example.org","email":"alias@example.org","enabled":false}))
            .await
            .unwrap();
        for input in [
            json!({"username":" ALIAS@example.org "}),
            json!({"username":"reader","email":"Name@example.org"}),
        ] {
            assert!(matches!(create(input).await, Err(MonarrError::Policy(_))));
        }
        let own = create(json!({"username":"owner@example.org"}))
            .await
            .unwrap();
        let edit = |email: &str| {
            auth.update_user(
                &own.id,
                UpdateUserInput {
                    email: Some(Some(email.to_owned())),
                    ..Default::default()
                },
            )
        };
        edit("OWNER@example.org").await.unwrap();
        assert!(matches!(
            edit("name@example.org").await,
            Err(MonarrError::Policy(_))
        ));

        let invite = auth
            .create_invite(
                serde_json::from_value(json!({"created_by_label":"admin","max_uses":1})).unwrap(),
            )
            .await
            .unwrap();
        let mut signup = RedeemInviteInput {
            code: invite.code.clone(),
            username: "ALIAS@example.org".into(),
            email: None,
            display_name: None,
            password: Some(SecretString::new("ValidPassword!99")),
            plex: None,
            user_agent: None,
            ip_hint: None,
        };
        assert!(matches!(
            auth.redeem_invite(signup.clone()).await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(
            auth.get_invite_by_code(&invite.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );
        signup.username = "reader".into();
        auth.redeem_invite(signup).await.unwrap();
    }

    #[tokio::test]
    async fn new_external_accounts_cannot_claim_an_existing_local_login() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let owner = auth
            .create_user(
                serde_json::from_value(json!({
                    "username":"name@example.org","email":"alias@example.org"
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let (plex, _) = auth
            .authenticate_plex(
                PlexUserLinkInput {
                    plex_user_id: "plex-user".into(),
                    plex_username: "alias@example.org".into(),
                    email: Some("name@example.org".into()),
                    thumb_url: None,
                    plex_token: None,
                },
                true,
                UserRole::Requester,
                None,
                None,
            )
            .await
            .unwrap();
        let (jellyfin, _) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Jellyfin,
                    server_instance: "home".into(),
                    remote_user_id: "viewer".into(),
                    remote_username: "ALIAS@example.org".into(),
                    email: Some("NAME@example.org".into()),
                    display_name: None,
                    thumb_url: None,
                    access_token: None,
                },
                true,
                UserRole::Requester,
                None,
                None,
            )
            .await
            .unwrap();
        assert_ne!(plex.id, jellyfin.id);
        for external in [plex, jellyfin] {
            assert_ne!(external.id, owner.id);
            assert!(!external.username.eq_ignore_ascii_case("alias@example.org"));
            assert!(external.email.is_none());
        }
    }

    #[tokio::test]
    async fn sign_in_capable_admin_needs_an_unambiguous_login() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let admin = auth
            .create_user(
                serde_json::from_value(json!({"username":"alex@example.org", "role":"admin"}))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!db.has_sign_in_capable_admin(false).await.unwrap());
        auth.create_user(serde_json::from_value(json!({"username":"reader"})).unwrap())
            .await
            .unwrap();
        let edit = |value| auth.update_user(&admin.id, serde_json::from_value(value).unwrap());
        edit(json!({"password":"test-password"})).await.unwrap();
        seed_legacy_email(&db, "reader", "alex@example.org").await;
        assert!(!db.has_sign_in_capable_admin(false).await.unwrap());
        assert!(edit(json!({"password":"replacement-password"}))
            .await
            .is_err());
        edit(json!({"email":"owner@example.org"})).await.unwrap();
        assert!(db.has_sign_in_capable_admin(false).await.unwrap());
        assert!(edit(json!({"email":null})).await.is_err());
        let linked = auth
            .link_plex_account(
                &admin.id,
                PlexUserLinkInput {
                    plex_user_id: "owner".into(),
                    plex_username: "Owner".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(linked.auth_provider, "both");
        assert!(edit(json!({"email":null})).await.is_err());
        let (owner, _) = auth
            .authenticate_local("owner@example.org", "test-password", None, None)
            .await
            .unwrap();
        assert_eq!(owner.id, admin.id);
    }

    #[tokio::test]
    async fn ambiguous_username_and_email_login_is_rejected() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);

        auth.create_user(CreateUserInput {
            username: "shared@example.com".into(),
            email: None,
            display_name: None,
            password: Some(SecretString::new("FirstUserPass1!")),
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
        .await
        .unwrap();

        auth.create_user(CreateUserInput {
            username: "other_user".into(),
            email: None,
            display_name: None,
            password: Some(SecretString::new("SecondUserPass1!")),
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
        .await
        .unwrap();

        seed_legacy_email(&db, "other_user", "shared@example.com").await;
        let other = auth
            .get_user_by_username("other_user")
            .await
            .unwrap()
            .unwrap();
        auth.update_user(
            &other.id,
            UpdateUserInput {
                email: Some(Some("SHARED@example.com".into())),
                display_name: Some(Some("Updated".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let err1 = auth
            .authenticate_local("shared@example.com", "FirstUserPass1!", None, None)
            .await;
        assert!(matches!(err1, Err(MonarrError::Policy(_))));

        let err2 = auth
            .authenticate_local("shared@example.com", "SecondUserPass1!", None, None)
            .await;
        assert!(matches!(err2, Err(MonarrError::Policy(_))));

        let (user, _) = auth
            .authenticate_local("other_user", "SecondUserPass1!", None, None)
            .await
            .unwrap();
        assert_eq!(user.username, "other_user");
    }

    #[tokio::test]
    async fn link_plex_account_failure_does_not_mutate_link_or_other_account_token() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);

        let owner = auth
            .create_user(CreateUserInput {
                username: "plex_owner".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("OwnerPass123!")),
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
            .await
            .unwrap();

        auth.link_plex_account(
            &owner.id,
            PlexUserLinkInput {
                plex_user_id: "plex-owner-1".into(),
                plex_username: "plex_owner".into(),
                email: None,
                thumb_url: None,
                plex_token: Some(SecretString::new("owner-secret-token")),
            },
        )
        .await
        .unwrap();

        let other = auth
            .create_user(CreateUserInput {
                username: "other_local".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("OtherPass123!")),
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
            .await
            .unwrap();

        let conflict = auth
            .link_plex_account(
                &other.id,
                PlexUserLinkInput {
                    plex_user_id: "plex-owner-1".into(),
                    plex_username: "attacker".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("overwrite-attempt")),
                },
            )
            .await;
        assert!(matches!(conflict, Err(MonarrError::Policy(_))));

        let owner_token = auth
            .get_user_plex_token(&owner.id)
            .await
            .unwrap()
            .expect("owner token preserved");
        assert_eq!(owner_token.expose_secret(), "owner-secret-token");

        let other_after = auth.get_user_by_id(&other.id).await.unwrap().unwrap();
        assert_eq!(other_after.plex_user_id, None);
        assert!(auth.get_user_plex_token(&other.id).await.unwrap().is_none());

        // A vault key/sealing validation error must not leave a changed link on the user row.
        let invalid_vault_id = format!("invalid:{}", "x".repeat(80));
        let now_s = Utc::now().to_rfc3339();
        let bad_id = invalid_vault_id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO users (
                    id, username, email, display_name, password_hash, role, auth_provider,
                    movie_quota_days, tv_quota_days, auto_approve_movies, auto_approve_tv,
                    auto_approve_4k, allow_4k_requests, notify_prefs_json, enabled,
                    created_at, updated_at
                 ) VALUES (?1, 'bad_vault_key_user', NULL, NULL, NULL, 'requester', 'local',
                           7, 7, 0, 0, 0, 0, '{}', 1, ?2, ?2)",
                params![bad_id, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let key_err = auth
            .link_plex_account(
                &invalid_vault_id,
                PlexUserLinkInput {
                    plex_user_id: "plex-bad-key".into(),
                    plex_username: "bad_key".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("should-not-persist")),
                },
            )
            .await;
        assert!(matches!(key_err, Err(MonarrError::Parse(_))));

        let bad_after = auth
            .get_user_by_id(&invalid_vault_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bad_after.plex_user_id, None);
        assert_eq!(bad_after.plex_username, None);
        assert_eq!(bad_after.auth_provider, "local");
    }

    #[tokio::test]
    async fn link_plex_account_vault_trigger_abort_and_id_replacement_token_isolation() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);

        let user = auth
            .create_user(CreateUserInput {
                username: "plex_tx_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("TxUserPass123!")),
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
            .await
            .unwrap();

        let linked = auth
            .link_plex_account(
                &user.id,
                PlexUserLinkInput {
                    plex_user_id: "plex-id-1".into(),
                    plex_username: "plex_one".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("token-one")),
                },
            )
            .await
            .unwrap();
        assert_eq!(linked.plex_user_id.as_deref(), Some("plex-id-1"));
        assert_eq!(linked.plex_username.as_deref(), Some("plex_one"));
        assert_eq!(
            auth.get_user_plex_token(&user.id)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "token-one"
        );

        // Same-ID refresh without a token preserves the existing stored token.
        let refreshed = auth
            .link_plex_account(
                &user.id,
                PlexUserLinkInput {
                    plex_user_id: "plex-id-1".into(),
                    plex_username: "plex_one_renamed".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(refreshed.plex_user_id.as_deref(), Some("plex-id-1"));
        assert_eq!(refreshed.plex_username.as_deref(), Some("plex_one_renamed"));
        assert_eq!(
            auth.get_user_plex_token(&user.id)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "token-one"
        );

        // Aborting the vault insert/update via DB trigger must roll back both link and token.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER abort_vault_insert BEFORE INSERT ON secrets_vault
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated vault insert failure');
                 END;
                 CREATE TRIGGER abort_vault_update BEFORE UPDATE ON secrets_vault
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated vault update failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let err = auth
            .link_plex_account(
                &user.id,
                PlexUserLinkInput {
                    plex_user_id: "plex-id-2".into(),
                    plex_username: "plex_two".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("token-two")),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Database(_)));

        let after_abort = auth.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert_eq!(after_abort.plex_user_id.as_deref(), Some("plex-id-1"));
        assert_eq!(
            after_abort.plex_username.as_deref(),
            Some("plex_one_renamed")
        );
        assert_eq!(
            auth.get_user_plex_token(&user.id)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "token-one"
        );

        db.with_conn(|conn| {
            conn.execute_batch(
                "DROP TRIGGER abort_vault_insert;
                 DROP TRIGGER abort_vault_update;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // Replacing a different Plex ID with no token must clear the previous ID's stored token.
        let replaced = auth
            .link_plex_account(
                &user.id,
                PlexUserLinkInput {
                    plex_user_id: "plex-id-2".into(),
                    plex_username: "plex_two".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(replaced.plex_user_id.as_deref(), Some("plex-id-2"));
        assert_eq!(replaced.plex_username.as_deref(), Some("plex_two"));
        assert!(auth.get_user_plex_token(&user.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn concurrent_invite_redemption_admits_exact_max_uses_without_oversubscription() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrent_invite.db");
        let vault = SecretVault::ephemeral();
        let db = Database::open(&db_path).unwrap();
        let auth = AuthService::new(db.clone(), vault.clone())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        let inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Viewer,
                movie_quota_limit: None,
                tv_quota_limit: None,
                allow_4k_requests: false,
                max_uses: Some(2),
                expiry_hours: Some(24),
                note: Some("concurrent test".into()),
            })
            .await
            .unwrap();

        let mut handles = Vec::new();
        for idx in 0..6 {
            let auth_c = auth.clone();
            let code = inv.code.clone();
            handles.push(tokio::spawn(async move {
                auth_c
                    .redeem_invite(RedeemInviteInput {
                        code,
                        username: format!("concurrent_user_{idx}"),
                        email: None,
                        display_name: None,
                        password: Some(SecretString::new("ValidPassword!99")),
                        plex: None,
                        user_agent: None,
                        ip_hint: None,
                    })
                    .await
            }));
        }

        let mut succeeded = Vec::new();
        let mut policy_rejected = 0usize;
        for h in handles {
            match h.await.unwrap() {
                Ok(res) => succeeded.push(res),
                Err(MonarrError::Policy(_)) => policy_rejected += 1,
                Err(other) => panic!("unexpected error during concurrent redemption: {other:?}"),
            }
        }

        assert_eq!(succeeded.len(), 2);
        assert_eq!(policy_rejected, 4);

        for (user, _, _) in &succeeded {
            assert_eq!(user.role, UserRole::Viewer);
            assert!(!user.is_admin());
            assert!(!user.can_request(false));
            assert!(!user.can_request(true));
        }

        let stored_inv = auth.get_invite_by_code(&inv.code).await.unwrap().unwrap();
        assert_eq!(stored_inv.uses, 2);
        assert_eq!(stored_inv.max_uses, 2);

        let redemptions = auth.list_invite_redemptions(Some(&inv.id)).await.unwrap();
        assert_eq!(redemptions.len(), 2);

        let winner_tokens: Vec<String> = succeeded
            .iter()
            .map(|(_, _, sess)| sess.raw_token.expose_secret().to_string())
            .collect();

        drop(auth);
        drop(db);

        let db_reopened = Database::open(&db_path).unwrap();
        let auth_reopened = AuthService::new(db_reopened, vault)
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        let reopened_inv = auth_reopened
            .get_invite_by_code(&inv.code)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reopened_inv.uses, 2);
        assert_eq!(
            auth_reopened
                .list_invite_redemptions(Some(&inv.id))
                .await
                .unwrap()
                .len(),
            2
        );
        for tok in &winner_tokens {
            assert!(auth_reopened.validate_session(tok).await.unwrap().is_some());
        }
        let late = auth_reopened
            .redeem_invite(RedeemInviteInput {
                code: inv.code.clone(),
                username: "late_concurrent_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword!99")),
                plex: None,
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(late, Err(MonarrError::Policy(_))));
    }

    #[tokio::test]
    async fn interrupted_invite_redemption_rolls_back_atomically_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("interrupted_invite.db");
        let vault = SecretVault::ephemeral();
        let db = Database::open(&db_path).unwrap();
        let auth = AuthService::new(db.clone(), vault.clone())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        let inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Requester,
                movie_quota_limit: Some(3),
                tv_quota_limit: Some(2),
                allow_4k_requests: false,
                max_uses: Some(1),
                expiry_hours: Some(24),
                note: None,
            })
            .await
            .unwrap();

        // Corrupt expiry timestamp must fail closed without consuming the invite.
        let bad_exp_inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Requester,
                movie_quota_limit: None,
                tv_quota_limit: None,
                allow_4k_requests: false,
                max_uses: Some(1),
                expiry_hours: Some(24),
                note: None,
            })
            .await
            .unwrap();
        let bad_exp_id = bad_exp_inv.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE user_invites SET expires_at = 'not-a-timestamp' WHERE id = ?1",
                params![bad_exp_id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let bad_exp_res = auth
            .redeem_invite(RedeemInviteInput {
                code: bad_exp_inv.code.clone(),
                username: "bad_exp_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword!99")),
                plex: None,
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(bad_exp_res, Err(MonarrError::Policy(_))));
        assert_eq!(
            auth.get_invite_by_code(&bad_exp_inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );

        // Simulate interruption during Plex token persistence inside the redemption transaction.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER abort_invite_vault_insert BEFORE INSERT ON secrets_vault
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated interruption during vault write');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let interrupted = auth
            .redeem_invite(RedeemInviteInput {
                code: inv.code.clone(),
                username: "interrupted_user".into(),
                email: Some("interrupted@example.com".into()),
                display_name: Some("Interrupted User".into()),
                password: None,
                plex: Some(PlexUserLinkInput {
                    plex_user_id: "plex-interrupted-1".into(),
                    plex_username: "interrupted_plex".into(),
                    email: Some("interrupted@example.com".into()),
                    thumb_url: None,
                    plex_token: Some(SecretString::new("plex-invite-secret")),
                }),
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(interrupted, Err(MonarrError::Database(_))));
        assert_eq!(
            auth.get_invite_by_code(&inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );
        assert!(auth
            .list_invite_redemptions(Some(&inv.id))
            .await
            .unwrap()
            .is_empty());
        assert!(auth
            .get_user_by_username("interrupted_user")
            .await
            .unwrap()
            .is_none());
        assert!(auth
            .get_user_by_plex_id("plex-interrupted-1")
            .await
            .unwrap()
            .is_none());

        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER abort_invite_vault_insert;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        drop(auth);
        drop(db);

        // Reopen database and complete the redemption once.
        let db2 = Database::open(&db_path).unwrap();
        let auth2 = AuthService::new(db2.clone(), vault.clone())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        let (user, updated_inv, sess) = auth2
            .redeem_invite(RedeemInviteInput {
                code: inv.code.clone(),
                username: "interrupted_user".into(),
                email: Some("interrupted@example.com".into()),
                display_name: Some("Interrupted User".into()),
                password: None,
                plex: Some(PlexUserLinkInput {
                    plex_user_id: "plex-interrupted-1".into(),
                    plex_username: "interrupted_plex".into(),
                    email: Some("interrupted@example.com".into()),
                    thumb_url: None,
                    plex_token: Some(SecretString::new("plex-invite-secret")),
                }),
                user_agent: None,
                ip_hint: None,
            })
            .await
            .unwrap();

        assert_eq!(updated_inv.uses, 1);
        assert_eq!(user.role, UserRole::Requester);
        assert!(user.can_request(false));
        assert!(!user.can_request(true));
        assert_eq!(
            auth2
                .get_user_plex_token(&user.id)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "plex-invite-secret"
        );

        drop(auth2);
        drop(db2);

        // Reopen a second time and verify receipt, token, session, and replay refusal.
        let db3 = Database::open(&db_path).unwrap();
        let auth3 = AuthService::new(db3, vault)
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        assert_eq!(
            auth3
                .list_invite_redemptions(Some(&inv.id))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(auth3
            .validate_session(sess.raw_token.expose_secret())
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            auth3
                .get_user_plex_token(&user.id)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "plex-invite-secret"
        );
        let replay = auth3
            .redeem_invite(RedeemInviteInput {
                code: inv.code,
                username: "replay_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword!99")),
                plex: None,
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(replay, Err(MonarrError::Policy(_))));
    }

    #[tokio::test]
    async fn revoked_and_rotated_identity_denied_across_database_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("revoked_rotated_identity.db");
        let vault = SecretVault::ephemeral();
        let db = Database::open(&db_path).unwrap();
        let auth = AuthService::new(db.clone(), vault.clone())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        let inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Requester,
                movie_quota_limit: None,
                tv_quota_limit: None,
                allow_4k_requests: false,
                max_uses: Some(1),
                expiry_hours: Some(24),
                note: None,
            })
            .await
            .unwrap();

        let revoked_inv = auth
            .create_invite(CreateInviteInput {
                created_by_user_id: None,
                created_by_label: "admin".into(),
                assigned_role: UserRole::Requester,
                movie_quota_limit: None,
                tv_quota_limit: None,
                allow_4k_requests: false,
                max_uses: Some(1),
                expiry_hours: Some(24),
                note: None,
            })
            .await
            .unwrap();
        assert!(auth.delete_invite(&revoked_inv.id).await.unwrap());

        let (user, _, sess_1) = auth
            .redeem_invite(RedeemInviteInput {
                code: inv.code,
                username: "rotated_user".into(),
                email: None,
                display_name: None,
                password: None,
                plex: Some(PlexUserLinkInput {
                    plex_user_id: "plex-rot-1".into(),
                    plex_username: "rot_one".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: Some(SecretString::new("tok-rot-1")),
                }),
                user_agent: None,
                ip_hint: None,
            })
            .await
            .unwrap();

        // Rotate Plex identity and revoke initial session.
        auth.link_plex_account(
            &user.id,
            PlexUserLinkInput {
                plex_user_id: "plex-rot-2".into(),
                plex_username: "rot_two".into(),
                email: None,
                thumb_url: None,
                plex_token: Some(SecretString::new("tok-rot-2")),
            },
        )
        .await
        .unwrap();
        assert!(auth.revoke_session(&sess_1.session_id).await.unwrap());

        drop(auth);
        drop(db);

        let db2 = Database::open(&db_path).unwrap();
        let auth2 = AuthService::new(db2.clone(), vault.clone())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        // Revoked invite and revoked session stay denied after reopen.
        let revoked_inv_redeem = auth2
            .redeem_invite(RedeemInviteInput {
                code: revoked_inv.code,
                username: "should_not_exist".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword!99")),
                plex: None,
                user_agent: None,
                ip_hint: None,
            })
            .await;
        assert!(matches!(revoked_inv_redeem, Err(MonarrError::NotFound(_))));
        assert!(auth2
            .validate_session(sess_1.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());

        // Old Plex identity is denied; rotated identity authenticates with the rotated token.
        let old_id_login = auth2
            .authenticate_plex(
                PlexUserLinkInput {
                    plex_user_id: "plex-rot-1".into(),
                    plex_username: "rot_one".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                },
                false,
                UserRole::Viewer,
                None,
                None,
            )
            .await;
        assert!(matches!(old_id_login, Err(MonarrError::Policy(_))));

        let (rot_user, sess_2) = auth2
            .authenticate_plex(
                PlexUserLinkInput {
                    plex_user_id: "plex-rot-2".into(),
                    plex_username: "rot_two".into(),
                    email: None,
                    thumb_url: None,
                    plex_token: None,
                },
                false,
                UserRole::Viewer,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(rot_user.id, user.id);
        assert_eq!(
            auth2
                .get_user_plex_token(&user.id)
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "tok-rot-2"
        );

        // Disable user and unlink Plex identity, then verify denial persists across reopen.
        auth2
            .update_user(
                &user.id,
                UpdateUserInput {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        auth2.unlink_plex_account(&user.id).await.unwrap();

        drop(auth2);
        drop(db2);

        let db3 = Database::open(&db_path).unwrap();
        let auth3 = AuthService::new(db3, vault)
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        assert!(auth3
            .validate_session(sess_2.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());
        assert!(auth3.get_user_plex_token(&user.id).await.unwrap().is_none());
        for pid in ["plex-rot-1", "plex-rot-2"] {
            let res = auth3
                .authenticate_plex(
                    PlexUserLinkInput {
                        plex_user_id: pid.into(),
                        plex_username: "rot".into(),
                        email: None,
                        thumb_url: None,
                        plex_token: None,
                    },
                    false,
                    UserRole::Viewer,
                    None,
                    None,
                )
                .await;
            assert!(matches!(res, Err(MonarrError::Policy(_))));
        }
    }

    #[tokio::test]
    async fn w05_password_hashing_wired_to_admission_protects_interactive_and_releases_permits() {
        use monarr_kernel::{ContainerMemoryBudget, MIB};

        for limit in [256 * MIB, 2048 * MIB] {
            let budget = ContainerMemoryBudget::from_cgroup_limit(Some(limit));
            let adm = SharedAdmissionController::new(&budget);
            let max_med = budget.medium_slot_permits;

            // Default Argon2id (19 MiB) shares controller and serializes concurrent KDFs.
            let argon_prod = Argon2idPasswordHasher::new().with_admission(adm.clone());
            let hash_19m = argon_prod
                .hash_password("ProdPassword!123")
                .await
                .expect("19 MiB Argon2id hash fits budget");
            assert!(argon_prod
                .verify_password("ProdPassword!123", &hash_19m)
                .await
                .unwrap());

            let db = Database::open_in_memory().unwrap();
            let auth = AuthService::new(db, SecretVault::ephemeral())
                .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
                .with_admission(adm.clone());

            // Verify Interactive Argon2Kdf preempts queued Background maintenance on both profiles
            // when all Medium slots are occupied and one slot opens (deterministic, race-free).
            let mut hold_all = Vec::with_capacity(max_med);
            for _ in 0..max_med {
                hold_all.push(adm.acquire_medium().await.unwrap());
            }
            let mut bg_queued = Box::pin(adm.acquire(AdmissionKind::DbMaintenance));
            let mut kdf_queued = Box::pin(adm.acquire_argon2_kdf());
            tokio::select! {
                biased;
                _ = &mut bg_queued => panic!("background acquired while medium saturated"),
                _ = &mut kdf_queued => panic!("kdf acquired while medium saturated"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(adm.snapshot().medium_waiting, 2);
            // Open exactly one Medium slot; Interactive Argon2Kdf must precede Background.
            drop(hold_all.pop());
            let kdf_permit = tokio::select! {
                biased;
                _ = &mut bg_queued => panic!("background maintenance preceded Interactive Argon2Kdf"),
                p = &mut kdf_queued => p.unwrap(),
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => panic!("Argon2Kdf starved"),
            };
            drop(kdf_permit);
            drop(hold_all);
            drop(bg_queued.await.unwrap());

            // Also verify end-to-end Argon2idPasswordHasher + AuthService wiring.
            let hasher = Argon2idPasswordHasher::for_tests().with_admission(adm.clone());
            let encoded_pw = hasher.hash_password("StrongPass!123").await.unwrap();
            assert!(hasher
                .verify_password("StrongPass!123", &encoded_pw)
                .await
                .unwrap());

            // Also verify end-to-end AuthService wiring with create_user + authenticate_local.
            let _uid = auth
                .create_user(CreateUserInput {
                    username: "w05user".into(),
                    email: None,
                    display_name: None,
                    password: Some(SecretString::new("StrongPass!123")),
                    role: UserRole::Viewer,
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
                .await
                .unwrap()
                .id;
            let (_u, _sess) = auth
                .authenticate_local("w05user", "StrongPass!123", None, None)
                .await
                .unwrap();

            // Cancelled queued KDF releases queue & permits cleanly.
            let mut blockers = Vec::with_capacity(max_med);
            for _ in 0..max_med {
                blockers.push(adm.acquire_medium().await.unwrap());
            }
            let hasher = auth.clone();
            let cancelled = tokio::spawn(async move {
                hasher
                    .authenticate_local("w05user", "StrongPass!123", None, None)
                    .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while adm.snapshot().medium_waiting == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            cancelled.abort();
            let _ = cancelled.await;
            drop(blockers);

            // Hard pressure rejects new KDF work cleanly, then recovers on Normal.
            adm.set_simulated_rss_bytes(Some(budget.hard_rss_bytes + 1024));
            assert!(matches!(
                auth.authenticate_local("w05user", "StrongPass!123", None, None)
                    .await,
                Err(MonarrError::RateLimited { .. })
            ));
            adm.set_simulated_rss_bytes(Some(16 * MIB));
            assert!(auth
                .authenticate_local("w05user", "StrongPass!123", None, None)
                .await
                .is_ok());

            let snap = adm.snapshot();
            assert_eq!(snap.argon2_kdf_available, 1);
            assert_eq!(snap.medium_available, max_med);
            assert_eq!(snap.medium_waiting, 0);
            assert_eq!(snap.reserved_memory_bytes, 0);
            assert!(snap.by_class["argon2_kdf"].granted >= 4);
            assert!(snap.by_class["argon2_kdf"].cancellations >= 1);
            assert!(snap.by_class["argon2_kdf"].pressure_rejections >= 1);
            assert!(snap.by_class["argon2_kdf"].recoveries >= 1);
        }
    }

    #[tokio::test]
    async fn p08a_scoped_invite_enforces_server_provider_playback_and_external_binding_atomically()
    {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);

        // Pre-existing user claiming (jellyfin, jf-s1, ext-taken) on another account.
        let existing = auth
            .create_user(CreateUserInput {
                username: "existing-scoped".into(),
                email: Some("existing-scoped@example.test".into()),
                display_name: None,
                password: Some(SecretString::new("ExistingPass!1")),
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
            .await
            .unwrap();
        auth.link_external_identity(
            &existing.id,
            ExternalIdentityInput {
                provider: ExternalAuthProvider::Jellyfin,
                server_instance: "jf-s1".into(),
                remote_user_id: "ext-taken".into(),
                remote_username: "existing-jf".into(),
                email: None,
                display_name: None,
                thumb_url: None,
                access_token: None,
            },
        )
        .await
        .unwrap();

        let scope = InviteScope {
            server_instance: Some("jf-s1".into()),
            provider: Some(ExternalAuthProvider::Jellyfin),
            library_scopes: vec!["movies".into(), "anime".into()],
            allow_playback: true,
        };
        let inv = auth
            .create_scoped_invite(
                CreateInviteInput {
                    created_by_user_id: None,
                    created_by_label: "admin".into(),
                    assigned_role: UserRole::Requester,
                    movie_quota_limit: Some(5),
                    tv_quota_limit: Some(3),
                    allow_4k_requests: false,
                    max_uses: Some(1),
                    expiry_hours: Some(24),
                    note: Some("jf scoped".into()),
                },
                scope.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            auth.get_invite_scope(&inv.id).await.unwrap(),
            Some(scope.clone())
        );

        // Wrong server_instance fails closed without burning invite or creating user.
        assert!(auth
            .redeem_scoped_invite(
                RedeemInviteInput {
                    code: inv.code.clone(),
                    username: "wrong-srv".into(),
                    email: None,
                    display_name: None,
                    password: None,
                    plex: None,
                    user_agent: None,
                    ip_hint: None,
                },
                Some("jf-other"),
                Some(ExternalAuthProvider::Jellyfin),
                Some("ext-free"),
            )
            .await
            .is_err());
        assert_eq!(
            auth.get_invite_by_code(&inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );

        // Wrong provider fails closed without burning invite.
        assert!(auth
            .redeem_scoped_invite(
                RedeemInviteInput {
                    code: inv.code.clone(),
                    username: "wrong-prov".into(),
                    email: None,
                    display_name: None,
                    password: None,
                    plex: None,
                    user_agent: None,
                    ip_hint: None,
                },
                Some("jf-s1"),
                Some(ExternalAuthProvider::Plex),
                Some("ext-free"),
            )
            .await
            .is_err());
        assert_eq!(
            auth.get_invite_by_code(&inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );

        // External identity collision rolls back entire tx: invite remains unburned, user absent!
        assert!(auth
            .redeem_scoped_invite(
                RedeemInviteInput {
                    code: inv.code.clone(),
                    username: "collide-user".into(),
                    email: None,
                    display_name: None,
                    password: None,
                    plex: None,
                    user_agent: None,
                    ip_hint: None,
                },
                Some("jf-s1"),
                Some(ExternalAuthProvider::Jellyfin),
                Some("ext-taken"),
            )
            .await
            .is_err());
        assert_eq!(
            auth.get_invite_by_code(&inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );
        assert!(auth
            .get_user_by_username("collide-user")
            .await
            .unwrap()
            .is_none());

        // Valid scoped redemption grants explicit Permission::Playback, preserves library_scopes,
        // and binds (jellyfin, jf-s1, ext-fresh) atomically.
        let (created, updated_inv, _sess) = auth
            .redeem_scoped_invite(
                RedeemInviteInput {
                    code: inv.code.clone(),
                    username: "scoped-winner".into(),
                    email: Some("scoped-winner@example.test".into()),
                    display_name: None,
                    password: None,
                    plex: None,
                    user_agent: None,
                    ip_hint: None,
                },
                Some("jf-s1"),
                Some(ExternalAuthProvider::Jellyfin),
                Some("ext-fresh"),
            )
            .await
            .unwrap();
        assert_eq!(updated_inv.uses, 1);
        assert_eq!(created.role, UserRole::Requester);
        assert!(created.can_playback());
        assert!(created.permissions.contains(Permission::Playback));
        assert!(!created.is_admin());
        assert_eq!(
            created.notify_prefs_json["invite_scope"],
            serde_json::to_value(&scope).unwrap()
        );

        let resolved = auth
            .get_user_by_external_identity(ExternalAuthProvider::Jellyfin, "jf-s1", "ext-fresh")
            .await
            .unwrap()
            .expect("bound external identity");
        assert_eq!(resolved.id, created.id);
    }

    #[tokio::test]
    async fn p08a_scoped_invite_concurrent_single_use_redemption_grants_exactly_one_winner() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let inv = auth
            .create_scoped_invite(
                CreateInviteInput {
                    created_by_user_id: None,
                    created_by_label: "admin".into(),
                    assigned_role: UserRole::Requester,
                    movie_quota_limit: Some(2),
                    tv_quota_limit: None,
                    allow_4k_requests: false,
                    max_uses: Some(1),
                    expiry_hours: Some(24),
                    note: None,
                },
                InviteScope {
                    server_instance: Some("plex-race".into()),
                    provider: Some(ExternalAuthProvider::Plex),
                    library_scopes: vec!["4k".into()],
                    allow_playback: false,
                },
            )
            .await
            .unwrap();

        let mut futs = Vec::new();
        for i in 0..10 {
            let auth_c = auth.clone();
            let code_c = inv.code.clone();
            futs.push(tokio::spawn(async move {
                auth_c
                    .redeem_scoped_invite(
                        RedeemInviteInput {
                            code: code_c,
                            username: format!("racer-{i}"),
                            email: None,
                            display_name: None,
                            password: Some(SecretString::new("RacerPass!1")),
                            plex: None,
                            user_agent: None,
                            ip_hint: None,
                        },
                        Some("plex-race"),
                        Some(ExternalAuthProvider::Plex),
                        Some(&format!("plex-racer-{i}")),
                    )
                    .await
            }));
        }
        let mut results = Vec::with_capacity(futs.len());
        for h in futs {
            results.push(h.await);
        }
        let mut wins = 0usize;
        let mut winner_id = String::new();
        for (u, _, _) in results.into_iter().flatten().flatten() {
            wins += 1;
            winner_id = u.id;
        }
        assert_eq!(
            wins, 1,
            "single-use scoped invite must allow exactly 1 winner"
        );
        let winner = auth.get_user_by_id(&winner_id).await.unwrap().unwrap();
        assert!(
            !winner.can_playback(),
            "allow_playback=false must keep playback denied"
        );
        assert_eq!(
            auth.get_invite_by_code(&inv.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            1
        );
        let users_count: i64 = db
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(users_count, 1);
    }

    #[tokio::test]
    async fn request_permission_edits_revoke_only_selected_grants_across_reload() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let user = auth
            .create_user(
                serde_json::from_value(json!({
                    "username": "account-settings",
                    "role": "requester",
                    "auto_approve_movies": true,
                    "auto_approve_tv": true,
                    "auto_approve_4k": true,
                    "allow_4k_requests": true,
                    "permissions": PermissionFlags::REQUEST.union(PermissionFlags::PLAYBACK)
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let preserved = auth
            .update_user(
                &user.id,
                UpdateUserInput {
                    display_name: Some(Some("New name".into())),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(preserved.permissions, user.permissions);
        assert!(preserved.permissions.contains(Permission::AutoApprove));
        auth.update_user(
            &user.id,
            UpdateUserInput {
                auto_approve_movies: Some(false),
                auto_approve_4k: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let saved = auth.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert!(!saved.auto_approve_movies && saved.auto_approve_tv);
        assert!(!saved.permissions.contains(Permission::AutoApprove));
        assert!(!saved.permissions.contains(Permission::AutoApprove4k));
        assert!(saved.can_request(true) && saved.can_playback());

        auth.update_user(
            &user.id,
            UpdateUserInput {
                auto_approve_4k: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        auth.update_user(
            &user.id,
            UpdateUserInput {
                allow_4k_requests: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let saved = auth.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert!(!saved.can_request(true) && !saved.auto_approve_4k);
        assert!(saved.can_request(false) && saved.can_playback() && saved.auto_approve_tv);

        let manager = auth
            .update_user(
                &user.id,
                UpdateUserInput {
                    role: Some(UserRole::Manager),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(manager.can_manage_requests() && manager.can_request(true));
        let requester = auth
            .update_user(
                &user.id,
                UpdateUserInput {
                    role: Some(UserRole::Requester),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(requester.permissions, PermissionFlags::REQUEST);
        assert!(!requester.auto_approve_movies && !requester.auto_approve_tv);
        assert!(!requester.auto_approve_4k && !requester.allow_4k_requests);

        // An omitted, previously enabled automatic approval must not restore 4K.
        auth.update_user(
            &user.id,
            UpdateUserInput {
                auto_approve_4k: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        auth.update_user(
            &user.id,
            UpdateUserInput {
                permissions: Some(PermissionFlags::REQUEST),
                allow_4k_requests: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let saved = auth.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert_eq!(saved.permissions, PermissionFlags::REQUEST);
        assert!(!saved.can_request(true) && !saved.auto_approve_4k);

        // A contradictory broad grant must not override the explicit denials.
        auth.update_user(
            &user.id,
            UpdateUserInput {
                permissions: Some(user.permissions),
                allow_4k_requests: Some(false),
                auto_approve_movies: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let saved = auth.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert_eq!(
            saved.permissions,
            PermissionFlags::REQUEST.union(PermissionFlags::PLAYBACK)
        );
        assert!(!saved.auto_approve_movies && saved.auto_approve_tv);
    }

    #[tokio::test]
    async fn as15_demotion_resets_privileges_viewer_4k_blocked_and_password_change_atomic() {
        let db = Database::open_in_memory().unwrap();
        let auth = AuthService::new(db.clone(), SecretVault::ephemeral());
        let user = auth
            .create_user(CreateUserInput {
                username: "mgr".into(),
                email: Some("mgr@example.com".into()),
                display_name: None,
                role: UserRole::Manager,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: true,
                auto_approve_tv: true,
                auto_approve_4k: true,
                allow_4k_requests: true,
                enabled: true,
                password: Some(SecretString::new("old-pass-123")),
            })
            .await
            .unwrap();
        let (_, sess) = auth
            .authenticate_local("mgr", "old-pass-123", None, None)
            .await
            .unwrap();
        assert!(user.can_request(true));

        let demoted = auth
            .update_user(
                &user.id,
                UpdateUserInput {
                    role: Some(UserRole::Viewer),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!demoted.auto_approve_movies);
        assert!(!demoted.auto_approve_tv);
        assert!(!demoted.auto_approve_4k);
        assert!(!demoted.allow_4k_requests);
        assert!(!demoted.can_request(true));
        assert!(!demoted.can_request(false));
        assert!(auth
            .validate_session(sess.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());

        // Disabled requester must not be able to request 4K or HD.
        let mut disabled_admin = demoted.clone();
        disabled_admin.role = UserRole::Admin;
        disabled_admin.enabled = false;
        assert!(!disabled_admin.can_request(true));
        assert!(!disabled_admin.can_request(false));

        // count_admins counts Permission::Admin holders even when role != admin.
        assert_eq!(auth.count_admins().await.unwrap(), 0);
        let mut adm_perms = PermissionFlags::default_for_role(UserRole::Requester);
        adm_perms.grant(Permission::Admin);
        auth.update_user(
            &user.id,
            UpdateUserInput {
                role: Some(UserRole::Requester),
                permissions: Some(adm_perms),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(auth.count_admins().await.unwrap(), 1);

        // Mark account as jellyfin provider and verify password change requires currentPassword,
        // preserves auth_provider, and revokes sessions atomically.
        db.with_conn({
            let uid = user.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE users SET auth_provider = 'jellyfin' WHERE id = ?1",
                    params![uid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        let (_, sess2) = auth
            .authenticate_local("mgr", "old-pass-123", None, None)
            .await
            .unwrap();
        assert!(auth
            .change_user_password(&user.id, "", "new-pass-456")
            .await
            .is_err());
        assert!(auth
            .change_user_password(&user.id, "wrong", "new-pass-456")
            .await
            .is_err());
        auth.change_user_password(&user.id, "old-pass-123", "new-pass-456")
            .await
            .unwrap();
        let updated = auth.get_user_by_id(&user.id).await.unwrap().unwrap();
        assert_eq!(updated.auth_provider, "jellyfin");
        assert!(auth
            .validate_session(sess2.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn update_user_input_distinguishes_omitted_null_and_value() {
        let omitted: UpdateUserInput = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.email, None);
        assert_eq!(omitted.display_name, None);
        assert_eq!(omitted.movie_quota_limit, None);
        assert_eq!(omitted.tv_quota_limit, None);

        let cleared: UpdateUserInput = serde_json::from_str(
            r#"{"email":null,"display_name":null,"movie_quota_limit":null,"tv_quota_limit":null}"#,
        )
        .unwrap();
        assert_eq!(cleared.email, Some(None));
        assert_eq!(cleared.display_name, Some(None));
        assert_eq!(cleared.movie_quota_limit, Some(None));
        assert_eq!(cleared.tv_quota_limit, Some(None));

        let set: UpdateUserInput = serde_json::from_str(
            r#"{"email":"a@b.test","display_name":"Alice","movie_quota_limit":0,"tv_quota_limit":5}"#,
        )
        .unwrap();
        assert_eq!(set.email, Some(Some("a@b.test".to_string())));
        assert_eq!(set.display_name, Some(Some("Alice".to_string())));
        assert_eq!(set.movie_quota_limit, Some(Some(0)));
        assert_eq!(set.tv_quota_limit, Some(Some(5)));
    }

    #[tokio::test]
    async fn last_enabled_admin_cannot_be_demoted_disabled_or_deleted() {
        let db = Database::open_in_memory().unwrap();
        let auth = test_auth(&db);
        let admin1 = auth
            .create_user(CreateUserInput {
                username: "admin1".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("admin-pass-1")),
                role: UserRole::Admin,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: true,
                auto_approve_tv: true,
                auto_approve_4k: true,
                allow_4k_requests: true,
                enabled: true,
            })
            .await
            .unwrap();

        let err_demote = auth
            .update_user(
                &admin1.id,
                UpdateUserInput {
                    role: Some(UserRole::Manager),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err_demote, MonarrError::Policy(_)));

        let err_disable = auth
            .update_user(
                &admin1.id,
                UpdateUserInput {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err_disable, MonarrError::Policy(_)));

        let err_delete = auth.delete_user(&admin1.id).await.unwrap_err();
        assert!(matches!(err_delete, MonarrError::Policy(_)));

        // Adding a disabled admin must NOT unlock deleting/demoting the sole enabled admin.
        let admin2 = auth
            .create_user(CreateUserInput {
                username: "admin2".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("admin-pass-2")),
                role: UserRole::Admin,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: true,
                auto_approve_tv: true,
                auto_approve_4k: true,
                allow_4k_requests: true,
                enabled: false,
            })
            .await
            .unwrap();
        assert!(matches!(
            auth.delete_user(&admin1.id).await,
            Err(MonarrError::Policy(_))
        ));

        // Enabling admin2 allows demoting/deleting admin1, then admin2 becomes protected.
        auth.update_user(
            &admin2.id,
            UpdateUserInput {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(auth.delete_user(&admin1.id).await.unwrap());
        assert!(matches!(
            auth.delete_user(&admin2.id).await,
            Err(MonarrError::Policy(_))
        ));
    }
}

#[cfg(test)]
mod grant_tests;
