use super::{
    constant_time_eq, generate_session_token, hash_session_token_hex, insert_user_row,
    map_user_row, normalize_optional_email, normalize_username, validate_password_bounds,
    AuthService, IssuedSession, Permission, PermissionFlags, SeerrUserRecord, UserRole,
    USER_SELECT_SQL,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const EXT_ID_KV_PREFIX: &str = "seerr.ext_id.v1.";
const USER_EXT_IDS_KV_PREFIX: &str = "seerr.user_ext_ids.v1.";
const PW_RESET_KV_PREFIX: &str = "seerr.pw_reset.v1.";
const USER_PW_RESET_INDEX_PREFIX: &str = "seerr.user_pw_reset.v1.";
const MIN_RESET_TTL_SECS: i64 = 60;
const MAX_RESET_TTL_SECS: i64 = 86_400;

/// Supported external media-server authentication providers for server-scoped identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAuthProvider {
    Plex,
    Jellyfin,
    Emby,
}

impl ExternalAuthProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plex => "plex",
            Self::Jellyfin => "jellyfin",
            Self::Emby => "emby",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "plex" => Ok(Self::Plex),
            "jellyfin" => Ok(Self::Jellyfin),
            "emby" => Ok(Self::Emby),
            other => Err(MonarrError::Parse(format!(
                "unsupported external auth provider '{other}' (expected plex|jellyfin|emby)"
            ))),
        }
    }
}

/// Verified external identity claim scoped to `(provider, server_instance, remote_user_id)`.
#[derive(Debug, Clone)]
pub struct ExternalIdentityInput {
    pub provider: ExternalAuthProvider,
    pub server_instance: String,
    pub remote_user_id: String,
    pub remote_username: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub thumb_url: Option<String>,
    pub access_token: Option<SecretString>,
}

/// Durable binding between a local Monarr user and a server-instance-scoped external account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalIdentityBinding {
    pub user_id: String,
    pub provider: ExternalAuthProvider,
    pub server_instance: String,
    pub remote_user_id: String,
    pub remote_username: String,
    pub linked_at: DateTime<Utc>,
}

/// Single-use password reset token returned once to the caller; only its SHA-256 hash is persisted.
#[derive(Debug, Clone)]
pub struct IssuedPasswordReset {
    pub user_id: String,
    pub recipient_email: Option<String>,
    pub raw_token: SecretString,
    pub token_hash: String,
    pub attempt_seq: u64,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPasswordReset {
    user_id: String,
    token_hash: String,
    #[serde(default)]
    bound_email_hash: Option<String>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    consumed_at: Option<DateTime<Utc>>,
}

fn canonical_email_digest(email: Option<&str>) -> Option<String> {
    email
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| hash_session_token_hex(&s.to_ascii_lowercase()))
}

fn issue_password_reset_token_tx(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    user_id: &str,
    email: Option<&str>,
    hash_tx: &str,
    now: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> Result<u64> {
    let now_s = now.to_rfc3339();
    let seq_key = format!("seerr.user_pw_reset_seq.v1.{user_id}");
    let prev_seq = load_kv_json_tx(tx, &seq_key)?
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let attempt_seq = prev_seq.saturating_add(1);
    upsert_kv_tx(tx, &seq_key, &json!(attempt_seq), &now_s)?;

    // Invalidate any previous outstanding reset token for this user.
    let idx_key = user_password_reset_index_key(user_id);
    if let Some(prev) = load_kv_json_tx(tx, &idx_key)? {
        if let Some(prev_hash) = prev.get("token_hash").and_then(Value::as_str) {
            let prev_key = password_reset_kv_key(prev_hash);
            tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![prev_key])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
    }

    let bound_email_hash = canonical_email_digest(email);
    let stored = StoredPasswordReset {
        user_id: user_id.to_string(),
        token_hash: hash_tx.to_string(),
        bound_email_hash,
        created_at: now,
        expires_at,
        consumed_at: None,
    };
    let stored_val =
        serde_json::to_value(&stored).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let tok_key = password_reset_kv_key(hash_tx);
    upsert_kv_tx(tx, &tok_key, &stored_val, &now_s)?;
    upsert_kv_tx(
        tx,
        &idx_key,
        &json!({ "token_hash": hash_tx, "attempt_seq": attempt_seq }),
        &now_s,
    )?;
    Ok(attempt_seq)
}

pub(super) fn validate_scoped_component(raw: &str, field: &str, max_len: usize) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Parse(format!(
            "{field} must be 1..={max_len} printable characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn external_identity_digest(
    provider: ExternalAuthProvider,
    server_instance: &str,
    remote_user_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"seerr-ext-id-v1\0");
    hasher.update(provider.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(server_instance.as_bytes());
    hasher.update(b"\0");
    hasher.update(remote_user_id.as_bytes());
    hex::encode(hasher.finalize())
}

pub(super) fn external_identity_kv_key(
    provider: ExternalAuthProvider,
    server_instance: &str,
    remote_user_id: &str,
) -> String {
    format!(
        "{EXT_ID_KV_PREFIX}{}.{}",
        provider.as_str(),
        external_identity_digest(provider, server_instance, remote_user_id)
    )
}

pub(super) fn user_external_ids_kv_key(user_id: &str) -> String {
    format!("{USER_EXT_IDS_KV_PREFIX}{user_id}")
}

fn external_token_vault_key(
    user_id: &str,
    provider: ExternalAuthProvider,
    server_instance: &str,
    remote_user_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"seerr-ext-tok-v1\0");
    hasher.update(user_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(provider.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(server_instance.as_bytes());
    hasher.update(b"\0");
    hasher.update(remote_user_id.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("seerr.ext.{}.{}", provider.as_str(), &digest[..32])
}

fn password_reset_kv_key(token_hash: &str) -> String {
    format!("{PW_RESET_KV_PREFIX}{token_hash}")
}

fn user_password_reset_index_key(user_id: &str) -> String {
    format!("{USER_PW_RESET_INDEX_PREFIX}{user_id}")
}

pub(super) fn upsert_kv_tx(conn: &Connection, key: &str, value: &Value, now_s: &str) -> Result<()> {
    let serialized =
        serde_json::to_string(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![key, serialized, now_s],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub(super) fn load_kv_json_tx(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    match raw {
        None => Ok(None),
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| MonarrError::Database(format!("corrupt kv_settings '{key}': {e}"))),
    }
}

pub(super) fn load_user_bindings_tx(
    conn: &Connection,
    user_id: &str,
) -> Result<Vec<ExternalIdentityBinding>> {
    let key = user_external_ids_kv_key(user_id);
    let Some(val) = load_kv_json_tx(conn, &key)? else {
        return Ok(Vec::new());
    };
    serde_json::from_value(val)
        .map_err(|e| MonarrError::Database(format!("corrupt external identity list: {e}")))
}

pub(super) fn clear_user_password_reset_tokens_tx(conn: &Connection, user_id: &str) -> Result<()> {
    let reset_idx_key = user_password_reset_index_key(user_id);
    if let Some(val) = load_kv_json_tx(conn, &reset_idx_key)? {
        if let Some(hash) = val.get("token_hash").and_then(Value::as_str) {
            let tok_key = password_reset_kv_key(hash);
            conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![tok_key])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
    }
    conn.execute(
        "DELETE FROM kv_settings WHERE key = ?1",
        params![reset_idx_key],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub(super) fn cleanup_user_external_state_tx(conn: &Connection, user_id: &str) -> Result<()> {
    let bindings = load_user_bindings_tx(conn, user_id)?;
    for b in &bindings {
        let fwd_key = external_identity_kv_key(b.provider, &b.server_instance, &b.remote_user_id);
        conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![fwd_key])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let vault_key =
            external_token_vault_key(user_id, b.provider, &b.server_instance, &b.remote_user_id);
        conn.execute(
            "DELETE FROM secrets_vault WHERE key = ?1",
            params![vault_key],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    let rev_key = user_external_ids_kv_key(user_id);
    conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![rev_key])
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    clear_user_password_reset_tokens_tx(conn, user_id)?;
    Ok(())
}

/// Bind `(provider, server_instance, remote_user_id) -> user_id` inside an open SQLite
/// transaction, failing with `Conflict` if that external identity belongs to another user.
pub(super) fn bind_external_identity_kv_tx(
    conn: &Connection,
    user_id: &str,
    provider: ExternalAuthProvider,
    server_instance: &str,
    remote_user_id: &str,
    remote_username: &str,
    now: DateTime<Utc>,
) -> Result<ExternalIdentityBinding> {
    let srv = validate_scoped_component(server_instance, "server_instance", 128)?;
    let rid = validate_scoped_component(remote_user_id, "remote_user_id", 128)?;
    let rname = validate_scoped_component(remote_username, "remote_username", 128)?;
    let key = external_identity_kv_key(provider, &srv, &rid);
    if let Some(existing) = load_kv_json_tx(conn, &key)? {
        if existing.get("user_id").and_then(Value::as_str) != Some(user_id) {
            return Err(MonarrError::Policy(format!(
                "external identity '{}:{}:{}' is already linked to another account",
                provider.as_str(),
                srv,
                rid
            )));
        }
    }
    let binding = ExternalIdentityBinding {
        user_id: user_id.to_string(),
        provider,
        server_instance: srv.clone(),
        remote_user_id: rid.clone(),
        remote_username: rname,
        linked_at: now,
    };
    let mut bindings = load_user_bindings_tx(conn, user_id)?;
    bindings.retain(|b| {
        !(b.provider == provider && b.server_instance == srv && b.remote_user_id == rid)
    });
    bindings.push(binding.clone());
    let now_s = now.to_rfc3339();
    upsert_kv_tx(
        conn,
        &key,
        &serde_json::to_value(&binding)
            .map_err(|e| MonarrError::Parse(format!("serialize external binding: {e}")))?,
        &now_s,
    )?;
    upsert_kv_tx(
        conn,
        &user_external_ids_kv_key(user_id),
        &serde_json::to_value(&bindings)
            .map_err(|e| MonarrError::Parse(format!("serialize external bindings list: {e}")))?,
        &now_s,
    )?;
    Ok(binding)
}

impl AuthService {
    /// Return the KV key storing the single active password reset digest index for `user_id`.
    pub fn password_reset_user_index_kv_key(user_id: &str) -> String {
        user_password_reset_index_key(user_id)
    }

    /// Bind a server-instance-scoped external identity (`Plex`, `Jellyfin`, or `Emby`) to an
    /// existing local user. Rejects hijacking an identity already owned by another account.
    pub async fn link_external_identity(
        &self,
        user_id: &str,
        input: ExternalIdentityInput,
    ) -> Result<(SeerrUserRecord, ExternalIdentityBinding)> {
        let uid = validate_scoped_component(user_id, "user_id", 128)?;
        let server_instance =
            validate_scoped_component(&input.server_instance, "server_instance", 128)?;
        let remote_user_id =
            validate_scoped_component(&input.remote_user_id, "remote_user_id", 128)?;
        let remote_username =
            validate_scoped_component(&input.remote_username, "remote_username", 128)?;

        let sealed_token = match input.access_token.as_ref() {
            Some(tok) if !tok.expose_secret().trim().is_empty() => {
                let raw_key = external_token_vault_key(
                    &uid,
                    input.provider,
                    &server_instance,
                    &remote_user_id,
                );
                let key = monarr_core::validate_secret_key(&raw_key)?;
                let (ct, nonce) = self.vault.seal(&key, tok.expose_secret())?;
                let hint = monarr_core::mask_secret_hint(tok.expose_secret());
                Some((key, ct, nonce, hint))
            }
            _ => None,
        };

        let provider = input.provider;
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let user_exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1)",
                        params![uid],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if !user_exists {
                    return Err(MonarrError::NotFound(format!("user '{uid}' not found")));
                }

                let fwd_key = external_identity_kv_key(provider, &server_instance, &remote_user_id);
                if let Some(existing_val) = load_kv_json_tx(&tx, &fwd_key)? {
                    let existing: ExternalIdentityBinding = serde_json::from_value(existing_val)
                        .map_err(|e| {
                            MonarrError::Database(format!("corrupt external identity row: {e}"))
                        })?;
                    if existing.user_id != uid {
                        return Err(MonarrError::Policy(
                            "external identity is already linked to another user".into(),
                        ));
                    }
                }

                let binding = ExternalIdentityBinding {
                    user_id: uid.clone(),
                    provider,
                    server_instance: server_instance.clone(),
                    remote_user_id: remote_user_id.clone(),
                    remote_username: remote_username.clone(),
                    linked_at: now,
                };
                let binding_val = serde_json::to_value(&binding)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &fwd_key, &binding_val, &now_s)?;

                let mut bindings = load_user_bindings_tx(&tx, &uid)?;
                bindings.retain(|b| {
                    !(b.provider == provider
                        && b.server_instance == server_instance
                        && b.remote_user_id == remote_user_id)
                });
                bindings.push(binding.clone());
                let rev_key = user_external_ids_kv_key(&uid);
                let rev_val = serde_json::to_value(&bindings)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &rev_key, &rev_val, &now_s)?;

                tx.execute(
                    "UPDATE users SET
                        auth_provider = CASE
                            WHEN password_hash IS NOT NULL THEN 'both'
                            WHEN auth_provider = 'local' THEN ?2
                            ELSE auth_provider
                        END,
                        updated_at = ?3
                     WHERE id = ?1",
                    params![uid, provider.as_str(), now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                if let Some((key, ct, nonce, hint)) = sealed_token {
                    Database::upsert_vault_secret_on_conn(
                        &tx,
                        &key,
                        &ct,
                        &nonce,
                        &format!("Seerr User {} Token", provider.as_str()),
                        &hint,
                    )?;
                }

                let updated_user = tx
                    .query_row(
                        &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                        params![uid],
                        map_user_row,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((updated_user, binding))
            })
            .await
    }

    /// Resolve a user strictly by `(provider, server_instance, remote_user_id)`.
    pub async fn get_user_by_external_identity(
        &self,
        provider: ExternalAuthProvider,
        server_instance: &str,
        remote_user_id: &str,
    ) -> Result<Option<SeerrUserRecord>> {
        let server_instance = server_instance.trim().to_string();
        let remote_user_id = remote_user_id.trim().to_string();
        if server_instance.is_empty() || remote_user_id.is_empty() {
            return Ok(None);
        }
        let fwd_key = external_identity_kv_key(provider, &server_instance, &remote_user_id);
        self.db
            .with_conn(move |conn| {
                let Some(val) = load_kv_json_tx(conn, &fwd_key)? else {
                    return Ok(None);
                };
                let binding: ExternalIdentityBinding = serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt external binding: {e}")))?;
                if binding.provider != provider
                    || binding.server_instance != server_instance
                    || binding.remote_user_id != remote_user_id
                {
                    return Ok(None);
                }
                conn.query_row(
                    &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                    params![binding.user_id],
                    map_user_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    /// List all server-scoped external identities linked to a user.
    pub async fn list_user_external_identities(
        &self,
        user_id: &str,
    ) -> Result<Vec<ExternalIdentityBinding>> {
        let uid = user_id.trim().to_string();
        if uid.is_empty() {
            return Ok(Vec::new());
        }
        self.db
            .with_conn(move |conn| load_user_bindings_tx(conn, &uid))
            .await
    }

    /// Unlink a specific server-scoped external identity and delete its sealed Vault token.
    pub async fn unlink_external_identity(
        &self,
        user_id: &str,
        provider: ExternalAuthProvider,
        server_instance: &str,
        remote_user_id: &str,
    ) -> Result<bool> {
        let uid = validate_scoped_component(user_id, "user_id", 128)?;
        let server_instance = validate_scoped_component(server_instance, "server_instance", 128)?;
        let remote_user_id = validate_scoped_component(remote_user_id, "remote_user_id", 128)?;
        let now_s = Utc::now().to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let fwd_key = external_identity_kv_key(provider, &server_instance, &remote_user_id);
                let Some(val) = load_kv_json_tx(&tx, &fwd_key)? else {
                    return Ok(false);
                };
                let existing: ExternalIdentityBinding = serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt external binding: {e}")))?;
                if existing.user_id != uid {
                    return Err(MonarrError::Policy(
                        "external identity belongs to a different user".into(),
                    ));
                }

                tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![fwd_key])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let vault_key =
                    external_token_vault_key(&uid, provider, &server_instance, &remote_user_id);
                tx.execute(
                    "DELETE FROM secrets_vault WHERE key = ?1",
                    params![vault_key],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut bindings = load_user_bindings_tx(&tx, &uid)?;
                bindings.retain(|b| {
                    !(b.provider == provider
                        && b.server_instance == server_instance
                        && b.remote_user_id == remote_user_id)
                });
                let rev_key = user_external_ids_kv_key(&uid);
                if bindings.is_empty() {
                    tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![rev_key])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else {
                    let rev_val = serde_json::to_value(&bindings)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, &rev_key, &rev_val, &now_s)?;
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(true)
            })
            .await
    }

    /// Retrieve a sealed external provider token scoped to `(user_id, provider, server_instance, remote_user_id)`.
    pub async fn get_user_external_token(
        &self,
        user_id: &str,
        provider: ExternalAuthProvider,
        server_instance: &str,
        remote_user_id: &str,
    ) -> Result<Option<SecretString>> {
        let key = external_token_vault_key(
            user_id.trim(),
            provider,
            server_instance.trim(),
            remote_user_id.trim(),
        );
        let Some(blob) = self.db.get_vault_secret_blob(&key).await? else {
            return Ok(None);
        };
        let secret = self.vault.open(&key, &blob.ciphertext, &blob.nonce)?;
        Ok(Some(secret))
    }

    /// Sign in (or optionally auto-provision) a verified external user scoped by
    /// `(provider, server_instance, remote_user_id)`. Equal display names or remote IDs
    /// on distinct server instances never collide or share sessions/permissions.
    pub async fn authenticate_external(
        &self,
        input: ExternalIdentityInput,
        allow_auto_create: bool,
        default_role: UserRole,
        user_agent: Option<&str>,
        ip_hint: Option<&str>,
    ) -> Result<(SeerrUserRecord, IssuedSession)> {
        let server_instance =
            validate_scoped_component(&input.server_instance, "server_instance", 128)?;
        let remote_user_id =
            validate_scoped_component(&input.remote_user_id, "remote_user_id", 128)?;
        let remote_username =
            validate_scoped_component(&input.remote_username, "remote_username", 128)?;

        let user = if let Some(existing) = self
            .get_user_by_external_identity(input.provider, &server_instance, &remote_user_id)
            .await?
        {
            if !existing.enabled {
                return Err(MonarrError::Policy("user account is disabled".into()));
            }
            let (updated, _) = self.link_external_identity(&existing.id, input).await?;
            updated
        } else {
            if !allow_auto_create {
                return Err(MonarrError::Policy(format!(
                    "invite required before {} account can sign in",
                    input.provider.as_str()
                )));
            }
            let base_name = normalize_username(&remote_username)?;
            let candidate_email = normalize_optional_email(input.email.as_deref())?;
            let perms = PermissionFlags::default_for_role(default_role);
            let now = Utc::now();
            let now_s = now.to_rfc3339();
            let new_uid = Uuid::new_v4().to_string();
            let sealed_token = match input.access_token.as_ref() {
                Some(token) if !token.expose_secret().trim().is_empty() => {
                    let key = monarr_core::validate_secret_key(&external_token_vault_key(
                        &new_uid,
                        input.provider,
                        &server_instance,
                        &remote_user_id,
                    ))?;
                    let (ct, nonce) = self.vault.seal(&key, token.expose_secret())?;
                    Some((
                        key,
                        ct,
                        nonce,
                        monarr_core::mask_secret_hint(token.expose_secret()),
                    ))
                }
                _ => None,
            };
            let display_name = Some(
                input
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&remote_username)
                    .to_string(),
            );
            let thumb_url = input.thumb_url.clone();
            let provider = input.provider;
            let srv_inst = server_instance.clone();
            let rem_uid = remote_user_id.clone();
            let rem_uname = remote_username.clone();
            // AS-105: Create user row and bind external identity atomically in one IMMEDIATE TX
            // so concurrent first logins never leave orphaned unlinked user rows.
            self.db
                .with_conn(move |conn| {
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;

                    let fwd_key = external_identity_kv_key(provider, &srv_inst, &rem_uid);
                    if let Some(existing_val) = load_kv_json_tx(&tx, &fwd_key)? {
                        let existing_b: ExternalIdentityBinding =
                            serde_json::from_value(existing_val).map_err(|e| {
                                MonarrError::Database(format!("corrupt external binding: {e}"))
                            })?;
                        let existing_user = tx
                            .query_row(
                                &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                                params![existing_b.user_id],
                                map_user_row,
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if let Some(u) = existing_user {
                            if !u.enabled {
                                return Err(MonarrError::Policy("user account is disabled".into()));
                            }
                            tx.commit()
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            return Ok(u);
                        }
                    }

                    let mut username = base_name.clone();
                    let mut suffix = 1u32;
                    loop {
                        let taken: bool = tx
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
                                params![username],
                                |r| r.get(0),
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if !taken {
                            break;
                        }
                        let tag = format!("_{suffix}");
                        let max_stem = 64usize.saturating_sub(tag.len());
                        let stem: String = base_name.chars().take(max_stem).collect();
                        username = format!("{stem}{tag}");
                        suffix = suffix.saturating_add(1);
                    }

                    let email = match candidate_email {
                        Some(ref em) => {
                            let taken: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM users WHERE email = ?1)",
                                    params![em],
                                    |r| r.get(0),
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            if taken {
                                None
                            } else {
                                candidate_email
                            }
                        }
                        None => None,
                    };

                    let rec = SeerrUserRecord {
                        id: new_uid.clone(),
                        username,
                        email,
                        display_name,
                        role: default_role,
                        permissions: perms,
                        auth_provider: provider.as_str().to_string(),
                        plex_user_id: None,
                        plex_username: None,
                        plex_thumb_url: thumb_url,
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
                    insert_user_row(&tx, &rec, None)?;

                    let binding = ExternalIdentityBinding {
                        user_id: new_uid.clone(),
                        provider,
                        server_instance: srv_inst,
                        remote_user_id: rem_uid,
                        remote_username: rem_uname,
                        linked_at: now,
                    };
                    let binding_val = serde_json::to_value(&binding)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, &fwd_key, &binding_val, &now_s)?;
                    let rev_key = user_external_ids_kv_key(&new_uid);
                    let rev_val = serde_json::to_value(vec![binding])
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, &rev_key, &rev_val, &now_s)?;

                    if let Some((key, ct, nonce, hint)) = sealed_token {
                        Database::upsert_vault_secret_on_conn(
                            &tx,
                            &key,
                            &ct,
                            &nonce,
                            &format!("Seerr User {} Token", provider.as_str()),
                            &hint,
                        )?;
                    }

                    let linked = tx
                        .query_row(
                            &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                            params![new_uid],
                            map_user_row,
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(linked)
                })
                .await?
        };

        let session = self.create_session(&user.id, user_agent, ip_hint).await?;
        let updated = self.touch_user_last_login(&user.id).await.unwrap_or(user);
        Ok((updated, session))
    }

    /// Issue a cryptographically random, single-use, expiring password-reset token for an
    /// enabled user. Only the SHA-256 digest is stored in SQLite; any prior active reset
    /// token for the same user is invalidated immediately.
    pub async fn issue_password_reset_token(
        &self,
        user_id: &str,
        ttl_secs: i64,
    ) -> Result<IssuedPasswordReset> {
        let uid = validate_scoped_component(user_id, "user_id", 128)?;
        let raw_token = generate_session_token(&self.rng)?;
        let token_hash = hash_session_token_hex(raw_token.expose_secret());
        let now = Utc::now();
        let clamped_ttl = ttl_secs.clamp(MIN_RESET_TTL_SECS, MAX_RESET_TTL_SECS);
        let expires_at = now + ChronoDuration::seconds(clamped_ttl);

        let uid_tx = uid.clone();
        let hash_tx = token_hash.clone();
        let recipient_email = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let row: Option<(i64, Option<String>)> = tx
                    .query_row(
                        "SELECT enabled, email FROM users WHERE id = ?1",
                        params![uid_tx],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let email = match row {
                    None => {
                        return Err(MonarrError::NotFound(format!("user '{uid_tx}' not found")));
                    }
                    Some((0, _)) => {
                        return Err(MonarrError::Policy("user account is disabled".into()));
                    }
                    Some((_, em)) => em.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
                };

                let attempt_seq = issue_password_reset_token_tx(
                    &tx,
                    &uid_tx,
                    email.as_deref(),
                    &hash_tx,
                    now,
                    expires_at,
                )?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((email, attempt_seq))
            })
            .await?;

        let (recipient_email, attempt_seq) = recipient_email;
        Ok(IssuedPasswordReset {
            user_id: uid,
            recipient_email,
            raw_token,
            token_hash,
            attempt_seq,
            created_at: now,
            expires_at,
        })
    }

    /// Atomically look up an enabled user by canonical email and issue a bound, single-use
    /// password-reset token inside one `IMMEDIATE` transaction (preventing TOCTOU between
    /// email lookup, ambiguity checks, disabled status, and recipient binding).
    pub async fn issue_password_reset_token_for_email(
        &self,
        email: &str,
        ttl_secs: i64,
    ) -> Result<Option<IssuedPasswordReset>> {
        let trimmed = email.trim();
        let Some((local, domain)) = trimmed.split_once('@') else {
            return Err(MonarrError::Parse("valid email address is required".into()));
        };
        if trimmed.is_empty()
            || trimmed.len() > 254
            || local.is_empty()
            || domain.is_empty()
            || domain.contains('@')
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(MonarrError::Parse("valid email address is required".into()));
        }

        let canonical = trimmed.to_ascii_lowercase();
        let raw_token = generate_session_token(&self.rng)?;
        let token_hash = hash_session_token_hex(raw_token.expose_secret());
        let now = Utc::now();
        let clamped_ttl = ttl_secs.clamp(MIN_RESET_TTL_SECS, MAX_RESET_TTL_SECS);
        let expires_at = now + ChronoDuration::seconds(clamped_ttl);
        let hash_tx = token_hash.clone();

        let issued = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut stmt = tx
                    .prepare(
                        "SELECT id, email FROM users
                         WHERE enabled = 1 AND LOWER(TRIM(COALESCE(email, ''))) = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let matches = stmt
                    .query_map(params![canonical], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                drop(stmt);

                if matches.is_empty() {
                    return Ok(None);
                }
                if matches.len() > 1 {
                    return Err(MonarrError::Policy(
                        "ambiguous email address for password reset".into(),
                    ));
                }
                let (uid, raw_bound_email) = &matches[0];
                let dest_email = raw_bound_email
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 254
                            && s.contains('@')
                            && !s.chars().any(|c| c.is_whitespace() || c.is_control())
                    })
                    .ok_or_else(|| {
                        MonarrError::Parse("user has invalid bound email for password reset".into())
                    })?
                    .to_string();

                let attempt_seq = issue_password_reset_token_tx(
                    &tx,
                    uid,
                    Some(&dest_email),
                    &hash_tx,
                    now,
                    expires_at,
                )?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(Some((uid.clone(), dest_email, attempt_seq)))
            })
            .await?;

        Ok(issued.map(
            |(user_id, recipient_email, attempt_seq)| IssuedPasswordReset {
                user_id,
                recipient_email: Some(recipient_email),
                raw_token,
                token_hash,
                attempt_seq,
                created_at: now,
                expires_at,
            },
        ))
    }

    /// Revoke only the specific password-reset token matching `(user_id, token_hash)`.
    ///
    /// Returns `Ok(true)` if that token was still indexed/active for `user_id` and was cleared,
    /// or `Ok(false)` if a newer reset token had already superseded it (leaving the newer token
    /// and index untouched).
    pub async fn revoke_password_reset_token_by_digest(
        &self,
        user_id: &str,
        token_hash: &str,
    ) -> Result<bool> {
        let uid = validate_scoped_component(user_id, "user_id", 128)?;
        let hash = validate_scoped_component(token_hash, "token_hash", 128)?;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let tok_key = password_reset_kv_key(&hash);
                let mut deleted_tok = false;
                if let Some(val) = load_kv_json_tx(&tx, &tok_key)? {
                    if val.get("user_id").and_then(Value::as_str) == Some(uid.as_str()) {
                        let n = tx
                            .execute("DELETE FROM kv_settings WHERE key = ?1", params![tok_key])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        deleted_tok = n > 0;
                    }
                }

                let idx_key = user_password_reset_index_key(&uid);
                let mut cleared_idx = false;
                if let Some(idx_val) = load_kv_json_tx(&tx, &idx_key)? {
                    if idx_val.get("token_hash").and_then(Value::as_str) == Some(hash.as_str()) {
                        let n = tx
                            .execute("DELETE FROM kv_settings WHERE key = ?1", params![idx_key])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        cleared_idx = n > 0;
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(deleted_tok && cleared_idx)
            })
            .await
    }

    /// Consume a single-use password-reset token, set the user's new password hash,
    /// mark the token consumed, and revoke all active sessions for that user atomically.
    pub async fn consume_password_reset_token(
        &self,
        raw_token: &str,
        new_password: &SecretString,
    ) -> Result<SeerrUserRecord> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Policy(
                "password reset token is invalid, expired, or already used".into(),
            ));
        }
        validate_password_bounds(new_password.expose_secret())?;
        let new_pw_hash = self
            .hasher
            .hash_password(new_password.expose_secret())
            .await?;

        let digest = Sha256::digest(trimmed.as_bytes());
        let hash_hex = hex::encode(digest);
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let tok_key = password_reset_kv_key(&hash_hex);
                let invalid = || {
                    MonarrError::Policy(
                        "password reset token is invalid, expired, or already used".into(),
                    )
                };
                let Some(val) = load_kv_json_tx(&tx, &tok_key)? else {
                    return Err(invalid());
                };
                let mut stored: StoredPasswordReset =
                    serde_json::from_value(val).map_err(|_| invalid())?;
                let Ok(stored_bytes) = hex::decode(stored.token_hash.trim()) else {
                    return Err(invalid());
                };
                if !constant_time_eq(digest.as_slice(), &stored_bytes) {
                    return Err(invalid());
                }
                if stored.consumed_at.is_some() || stored.expires_at <= now {
                    return Err(invalid());
                }

                let idx_key = user_password_reset_index_key(&stored.user_id);
                let active_hash = load_kv_json_tx(&tx, &idx_key)?
                    .and_then(|v| v.get("token_hash").and_then(Value::as_str).map(ToOwned::to_owned));
                if active_hash.as_deref() != Some(hash_hex.as_str()) {
                    return Err(invalid());
                }

                let user_row: Option<(i64, Option<String>)> = tx
                    .query_row(
                        "SELECT enabled, email FROM users WHERE id = ?1",
                        params![stored.user_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (enabled, current_email) = match user_row {
                    Some(r) => r,
                    None => return Err(invalid()),
                };
                if enabled != 1 {
                    return Err(MonarrError::Policy("user account is disabled".into()));
                }
                let current_email_digest = canonical_email_digest(current_email.as_deref());
                match (&stored.bound_email_hash, &current_email_digest) {
                    (Some(expected_hex), Some(actual_hex)) => {
                        let Ok(exp_b) = hex::decode(expected_hex) else {
                            return Err(invalid());
                        };
                        let Ok(act_b) = hex::decode(actual_hex) else {
                            return Err(invalid());
                        };
                        if !constant_time_eq(&exp_b, &act_b) {
                            return Err(invalid());
                        }
                    }
                    (Some(_), None) => return Err(invalid()),
                    (None, Some(_)) => return Err(invalid()),
                    (None, None) => {}
                }

                stored.consumed_at = Some(now);
                let consumed_val = serde_json::to_value(&stored)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &tok_key, &consumed_val, &now_s)?;

                tx.execute(
                    "UPDATE users SET
                        password_hash = ?2,
                        auth_provider = CASE
                            WHEN plex_user_id IS NOT NULL OR auth_provider IN ('plex', 'jellyfin', 'emby', 'both')
                                THEN 'both'
                            ELSE 'local'
                        END,
                        updated_at = ?3
                     WHERE id = ?1",
                    params![stored.user_id, new_pw_hash, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                // Revoke all existing sessions so credentials compromised prior to reset cannot persist.
                tx.execute(
                    "UPDATE user_sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL",
                    params![stored.user_id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                let user = tx
                    .query_row(
                        &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                        params![stored.user_id],
                        map_user_row,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(user)
            })
            .await
    }

    /// Update per-user notification preferences while preserving authoritative reserved
    /// RBAC/policy keys (`permissions`, `invite_scope`, `media_playback`) so callers cannot
    /// erase or escalate privileges through notification settings.
    pub async fn update_user_notification_prefs(
        &self,
        user_id: &str,
        prefs: Value,
    ) -> Result<SeerrUserRecord> {
        const RESERVED_KEYS: &[&str] = &["permissions", "invite_scope", "media_playback"];
        let Some(mut incoming) = prefs.as_object().cloned() else {
            return Err(MonarrError::Parse(
                "notification preferences must be a JSON object".into(),
            ));
        };
        let uid = validate_scoped_component(user_id, "user_id", 128)?;
        let now_s = Utc::now().to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing = tx
                    .query_row(
                        &format!("{USER_SELECT_SQL} WHERE id = ?1"),
                        params![uid],
                        map_user_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .ok_or_else(|| MonarrError::NotFound(format!("user '{uid}' not found")))?;

                // Reject direct injection of invite_scope / media_playback if absent or altered.
                for key in ["invite_scope", "media_playback"] {
                    if let Some(val) = incoming.get(key) {
                        let existing_val = existing.notify_prefs_json.get(key);
                        if existing_val != Some(val) {
                            return Err(MonarrError::Policy(format!(
                                "reserved notification preference key '{key}' cannot be modified directly"
                            )));
                        }
                    }
                }
                for key in RESERVED_KEYS {
                    incoming.remove(*key);
                }
                incoming.insert(
                    "permissions".to_string(),
                    json!(existing.permissions.bits()),
                );
                for key in ["invite_scope", "media_playback"] {
                    if let Some(val) = existing.notify_prefs_json.get(key) {
                        incoming.insert(key.to_string(), val.clone());
                    }
                }
                let serialized = serde_json::to_string(&Value::Object(incoming))
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                tx.execute(
                    "UPDATE users SET notify_prefs_json = ?2, updated_at = ?3 WHERE id = ?1",
                    params![uid, serialized, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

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
}

/// Strip reserved internal keys (`permissions`, `invite_scope`, `media_playback`) and mask
/// push/webhook secret tokens before exposing notification preferences to external callers.
pub fn sanitize_public_notify_prefs(prefs: &Value) -> Value {
    let Some(obj) = prefs.as_object() else {
        return json!({});
    };
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "permissions" | "invite_scope" | "media_playback"
        ) {
            continue;
        }
        let kl = k.to_ascii_lowercase();
        let is_secret = kl.contains("token")
            || kl.contains("secret")
            || kl.contains("vapid")
            || kl.contains("authkey")
            || kl.contains("auth_key")
            || kl.contains("pushbullet");
        if is_secret {
            if v.as_str().is_some_and(|s| !s.is_empty()) {
                out.insert(k.clone(), json!("[REDACTED]"));
            }
            continue;
        }
        out.insert(k.clone(), sanitize_public_notify_prefs_value(v));
    }
    Value::Object(out)
}

fn sanitize_public_notify_prefs_value(v: &Value) -> Value {
    match v {
        Value::Object(_) => sanitize_public_notify_prefs(v),
        Value::Array(arr) => {
            Value::Array(arr.iter().map(sanitize_public_notify_prefs_value).collect())
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::seerr::auth::{CreateUserInput, Pbkdf2PasswordHasher, SessionConfig};
    use monarr_core::SecretVault;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn test_auth(db: Database) -> AuthService {
        AuthService::new(db, SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
            .with_session_config(SessionConfig {
                absolute_ttl_secs: 3600,
                idle_ttl_secs: 1800,
                touch_throttle_secs: 0,
            })
    }

    #[tokio::test]
    async fn p08a_external_identity_separates_equal_names_and_ids_across_servers_and_providers() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("ext_auth.db")).unwrap();
        let auth = test_auth(db.clone());

        // Same display name ("Alice") and same remote_user_id ("42") across two Jellyfin
        // servers, an Emby server, and a Plex server must produce 4 isolated accounts.
        let (jf_a, sess_a) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Jellyfin,
                    server_instance: "jf-living-room".into(),
                    remote_user_id: "42".into(),
                    remote_username: "Alice".into(),
                    email: Some("alice@example.test".into()),
                    display_name: Some("Alice".into()),
                    thumb_url: None,
                    access_token: Some(SecretString::new("jf-token-alpha-secret")),
                },
                true,
                UserRole::Requester,
                None,
                None,
            )
            .await
            .unwrap();

        let (jf_b, sess_b) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Jellyfin,
                    server_instance: "jf-cabin".into(),
                    remote_user_id: "42".into(),
                    remote_username: "Alice".into(),
                    email: Some("alice@example.test".into()),
                    display_name: Some("Alice".into()),
                    thumb_url: None,
                    access_token: Some(SecretString::new("jf-token-beta-secret")),
                },
                true,
                UserRole::Viewer,
                None,
                None,
            )
            .await
            .unwrap();

        let (emby_a, _) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Emby,
                    server_instance: "jf-living-room".into(),
                    remote_user_id: "42".into(),
                    remote_username: "Alice".into(),
                    email: None,
                    display_name: Some("Alice".into()),
                    thumb_url: None,
                    access_token: Some(SecretString::new("emby-token-gamma-secret")),
                },
                true,
                UserRole::Manager,
                None,
                None,
            )
            .await
            .unwrap();

        let (plex_a, _) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Plex,
                    server_instance: "plex-srv-01".into(),
                    remote_user_id: "42".into(),
                    remote_username: "Alice".into(),
                    email: None,
                    display_name: Some("Alice".into()),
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

        assert_ne!(jf_a.id, jf_b.id);
        assert_ne!(jf_a.id, emby_a.id);
        assert_ne!(jf_a.id, plex_a.id);
        assert_ne!(jf_b.id, emby_a.id);
        assert_eq!(jf_a.role, UserRole::Requester);
        assert_eq!(jf_b.role, UserRole::Viewer);
        assert_eq!(emby_a.role, UserRole::Manager);

        // Sessions stay strictly bound to their own server-scoped account.
        let (val_a, _) = auth
            .validate_session(sess_a.raw_token.expose_secret())
            .await
            .unwrap()
            .unwrap();
        let (val_b, _) = auth
            .validate_session(sess_b.raw_token.expose_secret())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(val_a.id, jf_a.id);
        assert_eq!(val_b.id, jf_b.id);

        // Vault tokens stay isolated per (user_id, provider, server_instance, remote_user_id).
        assert_eq!(
            auth.get_user_external_token(
                &jf_a.id,
                ExternalAuthProvider::Jellyfin,
                "jf-living-room",
                "42"
            )
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
            "jf-token-alpha-secret"
        );
        assert_eq!(
            auth.get_user_external_token(
                &jf_b.id,
                ExternalAuthProvider::Jellyfin,
                "jf-cabin",
                "42"
            )
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
            "jf-token-beta-secret"
        );
        assert!(auth
            .get_user_external_token(&jf_a.id, ExternalAuthProvider::Jellyfin, "jf-cabin", "42")
            .await
            .unwrap()
            .is_none());

        // Anti-hijack: another account cannot claim jf_a's external binding.
        let hijack_err = auth
            .link_external_identity(
                &jf_b.id,
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Jellyfin,
                    server_instance: "jf-living-room".into(),
                    remote_user_id: "42".into(),
                    remote_username: "Alice".into(),
                    email: None,
                    display_name: None,
                    thumb_url: None,
                    access_token: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(hijack_err, MonarrError::Policy(_)));

        // Re-authenticating jf_a resolves to the same user without creating a duplicate.
        let (jf_a_again, _) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Jellyfin,
                    server_instance: "jf-living-room".into(),
                    remote_user_id: "42".into(),
                    remote_username: "Alice".into(),
                    email: None,
                    display_name: None,
                    thumb_url: None,
                    access_token: None,
                },
                false,
                UserRole::Viewer,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(jf_a_again.id, jf_a.id);

        // Deleting user cleans up external identity lookup and vault secret.
        assert!(auth.delete_user(&jf_a.id).await.unwrap());
        assert!(auth
            .get_user_by_external_identity(ExternalAuthProvider::Jellyfin, "jf-living-room", "42")
            .await
            .unwrap()
            .is_none());
        assert!(auth
            .get_user_external_token(
                &jf_a.id,
                ExternalAuthProvider::Jellyfin,
                "jf-living-room",
                "42"
            )
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn p08a_external_auth_fails_closed_when_auto_create_disabled_or_user_disabled() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("ext_closed.db")).unwrap();
        let auth = test_auth(db);

        let err = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Emby,
                    server_instance: "emby-prod".into(),
                    remote_user_id: "u-99".into(),
                    remote_username: "uninvited".into(),
                    email: None,
                    display_name: None,
                    thumb_url: None,
                    access_token: None,
                },
                false,
                UserRole::Requester,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let (created, _) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Emby,
                    server_instance: "emby-prod".into(),
                    remote_user_id: "u-99".into(),
                    remote_username: "invited".into(),
                    email: None,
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

        auth.update_user(
            &created.id,
            crate::ops::seerr::auth::UpdateUserInput {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let disabled_err = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Emby,
                    server_instance: "emby-prod".into(),
                    remote_user_id: "u-99".into(),
                    remote_username: "invited".into(),
                    email: None,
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
            .unwrap_err();
        assert!(matches!(disabled_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn p08a_password_reset_token_is_hashed_single_use_expiring_and_revokes_sessions() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("pw_reset.db")).unwrap();
        let auth = test_auth(db.clone());

        let user = auth
            .create_user(CreateUserInput {
                username: "reset_user".into(),
                email: Some("reset@example.test".into()),
                display_name: None,
                password: Some(SecretString::new("OldPassword123!")),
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

        let (_, active_session) = auth
            .authenticate_local("reset_user", "OldPassword123!", None, None)
            .await
            .unwrap();

        // Issuing a second token supersedes the first token immediately.
        let first_reset = auth
            .issue_password_reset_token(&user.id, 600)
            .await
            .unwrap();
        let second_reset = auth
            .issue_password_reset_token(&user.id, 600)
            .await
            .unwrap();

        // Raw reset token must never be stored in plaintext in SQLite kv_settings.
        let raw_second = second_reset.raw_token.expose_secret().to_string();
        let leaked: i64 = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM kv_settings WHERE key LIKE ?1 OR value_json LIKE ?1",
                    params![format!("%{raw_second}%")],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(
            leaked, 0,
            "raw password reset token must never be persisted"
        );

        // Superseded first token must fail closed.
        let superseded = auth
            .consume_password_reset_token(
                first_reset.raw_token.expose_secret(),
                &SecretString::new("NewPassword456!"),
            )
            .await
            .unwrap_err();
        assert!(matches!(superseded, MonarrError::Policy(_)));

        // Valid second token resets password and revokes pre-existing sessions.
        let updated = auth
            .consume_password_reset_token(
                second_reset.raw_token.expose_secret(),
                &SecretString::new("NewPassword456!"),
            )
            .await
            .unwrap();
        assert_eq!(updated.id, user.id);

        assert!(auth
            .validate_session(active_session.raw_token.expose_secret())
            .await
            .unwrap()
            .is_none());
        assert!(auth
            .authenticate_local("reset_user", "OldPassword123!", None, None)
            .await
            .is_err());
        assert!(auth
            .authenticate_local("reset_user", "NewPassword456!", None, None)
            .await
            .is_ok());

        // Single-use: replaying second token fails closed.
        let replay = auth
            .consume_password_reset_token(
                second_reset.raw_token.expose_secret(),
                &SecretString::new("AnotherPassword789!"),
            )
            .await
            .unwrap_err();
        assert!(matches!(replay, MonarrError::Policy(_)));

        // Expired token fails closed.
        let exp_reset = auth
            .issue_password_reset_token(&user.id, 600)
            .await
            .unwrap();
        let exp_hash = hash_session_token_hex(exp_reset.raw_token.expose_secret());
        let exp_key = password_reset_kv_key(&exp_hash);
        let past = (Utc::now() - ChronoDuration::seconds(10)).to_rfc3339();
        db.with_conn(move |conn| {
            let raw: String = conn
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![exp_key],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut obj: Value = serde_json::from_str(&raw).unwrap();
            obj["expires_at"] = json!(past);
            conn.execute(
                "UPDATE kv_settings SET value_json = ?2 WHERE key = ?1",
                params![exp_key, obj.to_string()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let expired_err = auth
            .consume_password_reset_token(
                exp_reset.raw_token.expose_secret(),
                &SecretString::new("ExpiredAttempt999!"),
            )
            .await
            .unwrap_err();
        assert!(matches!(expired_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn p08a_user_notification_prefs_preserve_rbac_permissions_without_escalation() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("prefs.db")).unwrap();
        let auth = test_auth(db);

        let user = auth
            .create_user(CreateUserInput {
                username: "pref_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword123!")),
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
        let original_bits = user.permissions.bits();

        // Caller attempts to inject admin permission bit via notification preferences.
        let updated = auth
            .update_user_notification_prefs(
                &user.id,
                json!({
                    "discord_enabled": true,
                    "notify_on_available": true,
                    "permissions": PermissionFlags::ADMIN.bits(),
                }),
            )
            .await
            .unwrap();

        assert_eq!(updated.permissions.bits(), original_bits);
        assert!(!updated.is_admin());
        assert_eq!(updated.notify_prefs_json["discord_enabled"], json!(true));
        assert_eq!(
            updated.notify_prefs_json["permissions"],
            json!(original_bits)
        );
    }

    #[tokio::test]
    async fn as55_preserves_reserved_keys_blocks_injection_and_sanitizes_public_prefs() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("as55.db")).unwrap();
        let auth = test_auth(db.clone());
        let user = auth
            .create_user(CreateUserInput {
                username: "as55_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("ValidPassword123!")),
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
        let uid = user.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE users SET notify_prefs_json = ?2 WHERE id = ?1",
                params![
                    uid,
                    json!({
                        "permissions": user.permissions.bits(),
                        "invite_scope": {"server_id": "srv1"},
                        "media_playback": false
                    })
                    .to_string()
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let err = auth
            .update_user_notification_prefs(&user.id, json!({"media_playback": true}))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let saved = auth
            .update_user_notification_prefs(
                &user.id,
                json!({"emailEnabled": true, "push_token": "secret-tok"}),
            )
            .await
            .unwrap();
        assert_eq!(saved.notify_prefs_json["invite_scope"]["server_id"], "srv1");
        assert_eq!(saved.notify_prefs_json["media_playback"], false);
        assert_eq!(saved.notify_prefs_json["emailEnabled"], true);

        let public = sanitize_public_notify_prefs(&saved.notify_prefs_json);
        assert!(public.get("permissions").is_none());
        assert!(public.get("invite_scope").is_none());
        assert!(public.get("media_playback").is_none());
        assert_eq!(public["push_token"], "[REDACTED]");
    }
}
