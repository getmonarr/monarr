//! Durable SQLite `kv_settings`-backed storage for Seerr v1 compatibility
//! entities: override rules, blocklist entries, per-user watchlists, and
//! extended request edit metadata (`server_id`, `tags`).

use super::{validate_request_override_scope, RequestsEngine};
use chrono::{DateTime, Utc};
use monarr_core::{MediaKind, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

const OVERRIDE_RULES_KV_KEY: &str = "seerr.override_rules.v1";
const BLOCKLIST_KV_KEY: &str = "seerr.blocklist.v1";
const COLLECTION_BLOCKLIST_KV_KEY: &str = "seerr.collection_blocklist.v1";
const WATCHLIST_KV_PREFIX: &str = "seerr.watchlist.v1.";
const REQ_META_KV_PREFIX: &str = "seerr.req_meta.v1.";
const USER_MAIN_SETTINGS_KV_PREFIX: &str = "seerr.user_main_settings.v1.";
const MEDIA_STATE_KV_KEY: &str = "seerr.media_state.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverrideRule {
    pub id: u64,
    pub users: Option<String>,
    pub language: Option<String>,
    pub genre: Option<String>,
    pub keywords: Option<String>,
    pub profile_id: Option<i64>,
    pub root_folder: Option<String>,
    pub tags: Option<Vec<i64>>,
    pub radarr_service_id: Option<i64>,
    pub sonarr_service_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverrideRuleInput {
    #[serde(default, alias = "expected_revision")]
    pub expected_revision: Option<DateTime<Utc>>,
    pub users: Option<String>,
    pub language: Option<String>,
    pub genre: Option<String>,
    pub keywords: Option<String>,
    pub profile_id: Option<i64>,
    pub root_folder: Option<String>,
    pub tags: Option<Vec<i64>>,
    pub radarr_service_id: Option<i64>,
    pub sonarr_service_id: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OverrideRulesState {
    next_id: u64,
    rules: Vec<OverrideRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeerrBlocklistEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub id: u64,
    pub tmdb_id: u64,
    pub media_type: String,
    pub title: Option<String>,
    pub user_id: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from_collection_ids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_added: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeerrBlocklistInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub tmdb_id: u64,
    pub kind: MediaKind,
    pub title: Option<String>,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BlocklistState {
    next_id: u64,
    items: Vec<SeerrBlocklistEntry>,
}

impl BlocklistState {
    fn release_collection_except(&mut self, id: u64, retained_sorted_ids: &[u64]) -> bool {
        let mut changed = false;
        self.items.retain_mut(|movie| {
            if movie.media_type != MediaKind::Movie.as_str()
                || !movie.from_collection_ids.contains(&id)
                || retained_sorted_ids.binary_search(&movie.tmdb_id).is_ok()
            {
                return true;
            }
            movie.from_collection_ids.retain(|cid| *cid != id);
            changed = true;
            // Older blocks lack provenance. Never assume they were automatic.
            !movie.from_collection_ids.is_empty() || movie.manual_added != Some(false)
        });
        changed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionBlocklistEntry {
    pub collection_id: u64,
    pub movie_tmdb_ids: Vec<u64>,
    pub title: Option<String>,
    pub user_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CollectionBlocklistState {
    items: Vec<CollectionBlocklistEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserWatchlistEntry {
    pub tmdb_id: u64,
    pub media_type: String,
    pub title: String,
    pub rating_key: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserWatchlistInput {
    pub tmdb_id: u64,
    pub kind: MediaKind,
    pub title: String,
    pub rating_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestEditMetadata {
    pub request_id: String,
    pub server_id: Option<i64>,
    pub tags: Option<Vec<i64>>,
    #[serde(default)]
    pub profile_id: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMainSettings {
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub original_language: String,
    #[serde(default)]
    pub discover_region: String,
    #[serde(default)]
    pub watchlist_sync_movies: bool,
    #[serde(default)]
    pub watchlist_sync_tv: bool,
}

fn default_locale() -> String {
    "en".to_string()
}

impl Default for UserMainSettings {
    fn default() -> Self {
        Self {
            locale: default_locale(),
            region: String::new(),
            original_language: String::new(),
            discover_region: String::new(),
            watchlist_sync_movies: false,
            watchlist_sync_tv: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeerrMediaState {
    #[serde(default)]
    pub status_overrides: HashMap<String, i64>,
    #[serde(default)]
    pub tmdb_status_overrides: HashMap<String, i64>,
    #[serde(default)]
    pub deleted_ids: Vec<String>,
}

pub fn parse_seerr_media_status_code(raw: &str) -> Option<(i64, Option<&'static str>)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "unknown" => Some((1, None)),
        "pending" => Some((2, Some("pending"))),
        "processing" => Some((3, Some("processing"))),
        "partially_available" | "partial" => Some((4, Some("partially_available"))),
        "available" => Some((5, Some("available"))),
        "deleted" => Some((6, None)),
        _ => None,
    }
}

fn csv_tokens_match(rule_csv: &str, candidates: &[String]) -> bool {
    let rule_tokens: Vec<String> = rule_csv
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if rule_tokens.is_empty() {
        return true;
    }
    candidates.iter().any(|cand| {
        let norm = cand.trim().to_ascii_lowercase();
        !norm.is_empty() && rule_tokens.iter().any(|t| t == &norm)
    })
}

fn db_err(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn load_kv_json_tx(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    match raw {
        None => Ok(None),
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| MonarrError::Database(format!("corrupt kv_settings '{key}': {e}"))),
    }
}

fn upsert_kv_tx(conn: &Connection, key: &str, value: &Value, now_s: &str) -> Result<()> {
    let serialized =
        serde_json::to_string(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![key, serialized, now_s],
    )
    .map_err(db_err)?;
    Ok(())
}

fn validate_optional_text(
    raw: Option<&str>,
    field: &str,
    max_len: usize,
) -> Result<Option<String>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.len() > max_len || s.chars().any(char::is_control) {
        return Err(MonarrError::Parse(format!(
            "{field} must be 1..={max_len} printable characters"
        )));
    }
    Ok(Some(s.to_string()))
}

fn validate_override_rule_input(input: &OverrideRuleInput) -> Result<OverrideRuleInput> {
    validate_request_override_scope(true, None, input.root_folder.as_deref())?;
    let users = validate_optional_text(input.users.as_deref(), "users", 512)?;
    let language = validate_optional_text(input.language.as_deref(), "language", 128)?;
    let genre = validate_optional_text(input.genre.as_deref(), "genre", 256)?;
    let keywords = validate_optional_text(input.keywords.as_deref(), "keywords", 256)?;
    let root_folder = validate_optional_text(input.root_folder.as_deref(), "rootFolder", 512)?;
    if let Some(tags) = input.tags.as_ref() {
        if tags.len() > 64 || tags.iter().any(|&t| t <= 0) {
            return Err(MonarrError::Parse(
                "tags must contain at most 64 positive integers".into(),
            ));
        }
    }
    if input.profile_id.is_some_and(|p| p <= 0) {
        return Err(MonarrError::Parse(
            "profileId must be a positive integer".into(),
        ));
    }
    if input.radarr_service_id.is_some_and(|id| id < 0)
        || input.sonarr_service_id.is_some_and(|id| id < 0)
    {
        return Err(MonarrError::Parse("service id must be non-negative".into()));
    }
    Ok(OverrideRuleInput {
        expected_revision: input.expected_revision,
        users,
        language,
        genre,
        keywords,
        profile_id: input.profile_id,
        root_folder,
        tags: input.tags.clone(),
        radarr_service_id: input.radarr_service_id,
        sonarr_service_id: input.sonarr_service_id,
    })
}

fn validate_user_scope_id(user_id: &str) -> Result<String> {
    let trimmed = user_id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "user_id must be 1..=128 printable characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

impl RequestsEngine {
    pub async fn list_override_rules(&self) -> Result<Vec<OverrideRule>> {
        self.db
            .with_conn(|conn| {
                let Some(val) = load_kv_json_tx(conn, OVERRIDE_RULES_KV_KEY)? else {
                    return Ok(Vec::new());
                };
                let state: OverrideRulesState = serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt override rules: {e}")))?;
                Ok(state.rules)
            })
            .await
    }

    pub async fn create_override_rule(&self, input: OverrideRuleInput) -> Result<OverrideRule> {
        let clean = validate_override_rule_input(&input)?;
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: OverrideRulesState =
                    match load_kv_json_tx(&tx, OVERRIDE_RULES_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt override rules: {e}"))
                        })?,
                        None => OverrideRulesState::default(),
                    };
                state.next_id = state.next_id.saturating_add(1).max(1);
                let rule = OverrideRule {
                    id: state.next_id,
                    users: clean.users,
                    language: clean.language,
                    genre: clean.genre,
                    keywords: clean.keywords,
                    profile_id: clean.profile_id,
                    root_folder: clean.root_folder,
                    tags: clean.tags,
                    radarr_service_id: clean.radarr_service_id,
                    sonarr_service_id: clean.sonarr_service_id,
                    created_at: now,
                    updated_at: now,
                };
                state.rules.push(rule.clone());
                let val = serde_json::to_value(&state)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, OVERRIDE_RULES_KV_KEY, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(rule)
            })
            .await
    }

    pub async fn update_override_rule(
        &self,
        rule_id: u64,
        input: OverrideRuleInput,
    ) -> Result<OverrideRule> {
        let clean = validate_override_rule_input(&input)?;
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: OverrideRulesState =
                    match load_kv_json_tx(&tx, OVERRIDE_RULES_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt override rules: {e}"))
                        })?,
                        None => {
                            return Err(MonarrError::NotFound(format!(
                                "override rule '{rule_id}' not found"
                            )));
                        }
                    };
                let Some(rule) = state.rules.iter_mut().find(|r| r.id == rule_id) else {
                    return Err(MonarrError::NotFound(format!(
                        "override rule '{rule_id}' not found"
                    )));
                };
                if clean
                    .expected_revision
                    .is_some_and(|rev| rev != rule.updated_at)
                {
                    return Err(MonarrError::Policy(
                        "Override rule changed since review. Reload and try again.".into(),
                    ));
                }
                rule.users = clean.users;
                rule.language = clean.language;
                rule.genre = clean.genre;
                rule.keywords = clean.keywords;
                rule.profile_id = clean.profile_id;
                rule.root_folder = clean.root_folder;
                rule.tags = clean.tags;
                rule.radarr_service_id = clean.radarr_service_id;
                rule.sonarr_service_id = clean.sonarr_service_id;
                rule.updated_at = now;
                let updated = rule.clone();
                let val = serde_json::to_value(&state)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, OVERRIDE_RULES_KV_KEY, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(updated)
            })
            .await
    }

    pub async fn delete_override_rule(&self, rule_id: u64) -> Result<bool> {
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: OverrideRulesState =
                    match load_kv_json_tx(&tx, OVERRIDE_RULES_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt override rules: {e}"))
                        })?,
                        None => return Ok(false),
                    };
                let before = state.rules.len();
                state.rules.retain(|r| r.id != rule_id);
                let deleted = state.rules.len() < before;
                if deleted {
                    let val = serde_json::to_value(&state)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, OVERRIDE_RULES_KV_KEY, &val, &now_s)?;
                }
                tx.commit().map_err(db_err)?;
                Ok(deleted)
            })
            .await
    }

    pub async fn list_blocklist(&self) -> Result<Vec<SeerrBlocklistEntry>> {
        self.db
            .with_conn(|conn| {
                let Some(val) = load_kv_json_tx(conn, BLOCKLIST_KV_KEY)? else {
                    return Ok(Vec::new());
                };
                let state: BlocklistState = serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt blocklist: {e}")))?;
                Ok(state.items)
            })
            .await
    }

    pub async fn get_blocklist_entry(&self, tmdb_id: u64) -> Result<Option<SeerrBlocklistEntry>> {
        if tmdb_id == 0 {
            return Ok(None);
        }
        let items = self.list_blocklist().await?;
        Ok(items.into_iter().find(|e| e.tmdb_id == tmdb_id))
    }

    pub async fn list_collection_blocklist(&self) -> Result<Vec<CollectionBlocklistEntry>> {
        self.db
            .with_conn(|conn| {
                let Some(val) = load_kv_json_tx(conn, COLLECTION_BLOCKLIST_KV_KEY)? else {
                    return Ok(Vec::new());
                };
                let state: CollectionBlocklistState = serde_json::from_value(val).map_err(|e| {
                    MonarrError::Database(format!("corrupt collection blocklist: {e}"))
                })?;
                Ok(state.items)
            })
            .await
    }

    pub async fn add_collection_blocklist_entry(
        &self,
        collection_id: u64,
        movie_tmdb_ids: Vec<u64>,
        title: Option<String>,
        user_id: Option<String>,
    ) -> Result<CollectionBlocklistEntry> {
        let movies = movie_tmdb_ids.into_iter().map(|id| (id, None)).collect();
        self.block_collection_movies(collection_id, movies, title, user_id)
            .await
            .map(|(entry, _)| entry)
    }

    /// A refresh replaces just this collection's membership. Manual blocks and
    /// memberships in other collections can independently keep a movie blocked.
    pub async fn block_collection_movies(
        &self,
        collection_id: u64,
        movies: Vec<(u64, Option<String>)>,
        title: Option<String>,
        user_id: Option<String>,
    ) -> Result<(CollectionBlocklistEntry, Vec<SeerrBlocklistEntry>)> {
        if collection_id == 0 || movies.is_empty() || movies.iter().any(|(id, _)| *id == 0) {
            return Err(MonarrError::Parse(
                "A collection and its movies need positive IDs".into(),
            ));
        }
        let title = validate_optional_text(title.as_deref(), "title", 256)?;
        let user_id = validate_optional_text(user_id.as_deref(), "user_id", 128)?;
        let mut members = std::collections::BTreeMap::new();
        for (id, name) in movies {
            let name = validate_optional_text(name.as_deref(), "title", 256)?;
            members.entry(id).or_insert(name);
        }
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let entry = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: CollectionBlocklistState =
                    match load_kv_json_tx(&tx, COLLECTION_BLOCKLIST_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt collection blocklist: {e}"))
                        })?,
                        None => CollectionBlocklistState::default(),
                    };
                state.items.retain(|e| e.collection_id != collection_id);
                let entry = CollectionBlocklistEntry {
                    collection_id,
                    movie_tmdb_ids: members.keys().copied().collect(),
                    title,
                    user_id,
                    created_at: now,
                };
                state.items.push(entry.clone());
                let val = serde_json::to_value(&state)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, COLLECTION_BLOCKLIST_KV_KEY, &val, &now_s)?;

                let mut blocks: BlocklistState = match load_kv_json_tx(&tx, BLOCKLIST_KV_KEY)? {
                    Some(val) => serde_json::from_value(val)
                        .map_err(|e| MonarrError::Database(format!("corrupt blocklist: {e}")))?,
                    None => BlocklistState::default(),
                };
                blocks.release_collection_except(collection_id, &entry.movie_tmdb_ids);
                let mut added = Vec::with_capacity(members.len());
                for movie in &mut blocks.items {
                    if movie.media_type != MediaKind::Movie.as_str() {
                        continue;
                    }
                    let Some(name) = members.remove(&movie.tmdb_id) else {
                        continue;
                    };
                    if !movie.from_collection_ids.contains(&collection_id) {
                        movie.from_collection_ids.push(collection_id);
                        movie.from_collection_ids.sort_unstable();
                    }
                    if movie.title.is_none() {
                        movie.title = name;
                    }
                    added.push(movie.clone());
                }
                for (tmdb_id, title) in members {
                    blocks.next_id = blocks.next_id.saturating_add(1).max(1);
                    let movie = SeerrBlocklistEntry {
                        reason: None,
                        id: blocks.next_id,
                        tmdb_id,
                        media_type: MediaKind::Movie.as_str().to_string(),
                        title,
                        user_id: entry.user_id.clone(),
                        created_at: now,
                        from_collection_ids: vec![collection_id],
                        manual_added: Some(false),
                    };
                    added.push(movie.clone());
                    blocks.items.push(movie);
                }
                let val = serde_json::to_value(&blocks)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, BLOCKLIST_KV_KEY, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok((entry, added))
            })
            .await?;
        Ok(entry)
    }

    pub async fn remove_collection_blocklist_entry(&self, collection_id: u64) -> Result<bool> {
        if collection_id == 0 {
            return Ok(false);
        }
        let now_s = Utc::now().to_rfc3339();
        let removed = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: CollectionBlocklistState =
                    match load_kv_json_tx(&tx, COLLECTION_BLOCKLIST_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt collection blocklist: {e}"))
                        })?,
                        None => return Ok(false),
                    };
                let found = state
                    .items
                    .iter()
                    .find(|e| e.collection_id == collection_id)
                    .cloned();
                state.items.retain(|e| e.collection_id != collection_id);
                if found.is_some() {
                    let val = serde_json::to_value(&state)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, COLLECTION_BLOCKLIST_KV_KEY, &val, &now_s)?;

                    if let Some(bl_val) = load_kv_json_tx(&tx, BLOCKLIST_KV_KEY)? {
                        let mut bl_state: BlocklistState =
                            serde_json::from_value(bl_val).map_err(|e| {
                                MonarrError::Database(format!("corrupt blocklist: {e}"))
                            })?;
                        if bl_state.release_collection_except(collection_id, &[]) {
                            let new_bl = serde_json::to_value(&bl_state)
                                .map_err(|e| MonarrError::Internal(e.to_string()))?;
                            upsert_kv_tx(&tx, BLOCKLIST_KV_KEY, &new_bl, &now_s)?;
                        }
                    }
                }
                tx.commit().map_err(db_err)?;
                Ok(found.is_some())
            })
            .await?;
        Ok(removed)
    }

    pub async fn add_blocklist_entry(
        &self,
        input: SeerrBlocklistInput,
    ) -> Result<SeerrBlocklistEntry> {
        input.kind.ensure_public_catalog()?;
        if !matches!(input.kind, MediaKind::Movie | MediaKind::Tv) {
            return Err(MonarrError::Parse(
                "blocklist mediaType must be 'movie' or 'tv'".into(),
            ));
        }
        if input.tmdb_id == 0 {
            return Err(MonarrError::Parse(
                "tmdbId must be a positive integer".into(),
            ));
        }
        let title = validate_optional_text(input.title.as_deref(), "title", 256)?;
        let reason = validate_optional_text(input.reason.as_deref(), "reason", 512)?;
        let user_id = validate_optional_text(input.user_id.as_deref(), "user_id", 128)?;
        let media_type = input.kind.as_str().to_string();
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: BlocklistState = match load_kv_json_tx(&tx, BLOCKLIST_KV_KEY)? {
                    Some(val) => serde_json::from_value(val)
                        .map_err(|e| MonarrError::Database(format!("corrupt blocklist: {e}")))?,
                    None => BlocklistState::default(),
                };
                if let Some(existing) = state
                    .items
                    .iter_mut()
                    .find(|e| e.tmdb_id == input.tmdb_id && e.media_type == media_type)
                {
                    if existing.manual_added != Some(true) {
                        existing.manual_added = Some(true);
                        let cloned = existing.clone();
                        let val = serde_json::to_value(&state)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?;
                        upsert_kv_tx(&tx, BLOCKLIST_KV_KEY, &val, &now_s)?;
                        tx.commit().map_err(db_err)?;
                        return Ok(cloned);
                    }
                    let cloned = existing.clone();
                    tx.commit().map_err(db_err)?;
                    return Ok(cloned);
                }
                state.next_id = state.next_id.saturating_add(1).max(1);
                let entry = SeerrBlocklistEntry {
                    reason,
                    id: state.next_id,
                    tmdb_id: input.tmdb_id,
                    media_type,
                    title,
                    user_id,
                    created_at: now,
                    from_collection_ids: Vec::new(),
                    manual_added: Some(true),
                };
                state.items.push(entry.clone());
                let val = serde_json::to_value(&state)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, BLOCKLIST_KV_KEY, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(entry)
            })
            .await
    }

    pub async fn remove_blocklist_entry(
        &self,
        tmdb_id: u64,
        kind: Option<MediaKind>,
    ) -> Result<bool> {
        let media_filter = kind.map(|k| k.as_str().to_string());
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: BlocklistState = match load_kv_json_tx(&tx, BLOCKLIST_KV_KEY)? {
                    Some(val) => serde_json::from_value(val)
                        .map_err(|e| MonarrError::Database(format!("corrupt blocklist: {e}")))?,
                    None => return Ok(false),
                };
                let before = state.items.len();
                state.items.retain(|e| {
                    !(e.tmdb_id == tmdb_id
                        && media_filter.as_deref().is_none_or(|mt| e.media_type == mt))
                });
                if before - state.items.len() > 1 {
                    return Err(MonarrError::Parse(
                        "Ambiguous TMDB ID. Specify mediaType to remove a single title.".into(),
                    ));
                }
                let removed = state.items.len() < before;
                if removed {
                    let val = serde_json::to_value(&state)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, BLOCKLIST_KV_KEY, &val, &now_s)?;
                }
                tx.commit().map_err(db_err)?;
                Ok(removed)
            })
            .await
    }

    pub async fn list_user_watchlist(&self, user_id: &str) -> Result<Vec<UserWatchlistEntry>> {
        let uid = validate_user_scope_id(user_id)?;
        let key = format!("{WATCHLIST_KV_PREFIX}{uid}");
        self.db
            .with_conn(move |conn| {
                let Some(val) = load_kv_json_tx(conn, &key)? else {
                    return Ok(Vec::new());
                };
                serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt watchlist: {e}")))
            })
            .await
    }

    pub async fn add_user_watchlist_item(
        &self,
        user_id: &str,
        input: UserWatchlistInput,
    ) -> Result<UserWatchlistEntry> {
        input.kind.ensure_public_catalog()?;
        if !matches!(input.kind, MediaKind::Movie | MediaKind::Tv) {
            return Err(MonarrError::Parse(
                "watchlist mediaType must be 'movie' or 'tv'".into(),
            ));
        }
        if input.tmdb_id == 0 {
            return Err(MonarrError::Parse(
                "tmdbId must be a positive integer".into(),
            ));
        }
        let uid = validate_user_scope_id(user_id)?;
        let title = validate_optional_text(Some(&input.title), "title", 256)?
            .ok_or_else(|| MonarrError::Parse("watchlist title cannot be empty".into()))?;
        let rating_key = validate_optional_text(input.rating_key.as_deref(), "ratingKey", 128)?;
        let media_type = input.kind.as_str().to_string();
        let key = format!("{WATCHLIST_KV_PREFIX}{uid}");
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut items: Vec<UserWatchlistEntry> = match load_kv_json_tx(&tx, &key)? {
                    Some(val) => serde_json::from_value(val)
                        .map_err(|e| MonarrError::Database(format!("corrupt watchlist: {e}")))?,
                    None => Vec::new(),
                };
                if let Some(existing) = items
                    .iter()
                    .find(|i| i.tmdb_id == input.tmdb_id && i.media_type == media_type)
                    .cloned()
                {
                    tx.commit().map_err(db_err)?;
                    return Ok(existing);
                }
                let entry = UserWatchlistEntry {
                    tmdb_id: input.tmdb_id,
                    media_type,
                    title,
                    rating_key,
                    created_at: now,
                };
                items.push(entry.clone());
                let val = serde_json::to_value(&items)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &key, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(entry)
            })
            .await
    }

    pub async fn remove_user_watchlist_item(
        &self,
        user_id: &str,
        tmdb_id: u64,
        kind: Option<MediaKind>,
    ) -> Result<bool> {
        let uid = validate_user_scope_id(user_id)?;
        let key = format!("{WATCHLIST_KV_PREFIX}{uid}");
        let media_filter = kind.map(|k| k.as_str().to_string());
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut items: Vec<UserWatchlistEntry> = match load_kv_json_tx(&tx, &key)? {
                    Some(val) => serde_json::from_value(val)
                        .map_err(|e| MonarrError::Database(format!("corrupt watchlist: {e}")))?,
                    None => return Ok(false),
                };
                let before = items.len();
                items.retain(|i| {
                    !(i.tmdb_id == tmdb_id
                        && media_filter.as_deref().is_none_or(|mt| i.media_type == mt))
                });
                if before - items.len() > 1 {
                    return Err(MonarrError::Parse(
                        "Ambiguous TMDB ID. Specify mediaType to remove a single title.".into(),
                    ));
                }
                let removed = items.len() < before;
                if removed {
                    let val = serde_json::to_value(&items)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, &key, &val, &now_s)?;
                }
                tx.commit().map_err(db_err)?;
                Ok(removed)
            })
            .await
    }

    pub async fn set_request_edit_metadata(
        &self,
        request_id: &str,
        server_id: Option<i64>,
        tags: Option<Vec<i64>>,
    ) -> Result<RequestEditMetadata> {
        self.set_request_edit_metadata_full(request_id, server_id, tags, None)
            .await
    }

    pub async fn set_request_edit_metadata_full(
        &self,
        request_id: &str,
        server_id: Option<i64>,
        tags: Option<Vec<i64>>,
        profile_id: Option<i64>,
    ) -> Result<RequestEditMetadata> {
        let rid = validate_user_scope_id(request_id)?;
        if server_id.is_some_and(|s| s < 0) {
            return Err(MonarrError::Parse("serverId must be non-negative".into()));
        }
        if profile_id.is_some_and(|p| p <= 0) {
            return Err(MonarrError::Parse("profileId must be positive".into()));
        }
        if let Some(ref t) = tags {
            if t.len() > 64 || t.iter().any(|&id| id <= 0) {
                return Err(MonarrError::Parse(
                    "tags must contain at most 64 positive integers".into(),
                ));
            }
        }
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let key = format!("{REQ_META_KV_PREFIX}{rid}");
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let prev: Option<RequestEditMetadata> =
                    load_kv_json_tx(&tx, &key)?.and_then(|v| serde_json::from_value(v).ok());
                let meta = RequestEditMetadata {
                    request_id: rid.clone(),
                    server_id: server_id.or_else(|| prev.as_ref().and_then(|p| p.server_id)),
                    tags: tags.or_else(|| prev.as_ref().and_then(|p| p.tags.clone())),
                    profile_id: profile_id.or_else(|| prev.as_ref().and_then(|p| p.profile_id)),
                    updated_at: now,
                };
                let val = serde_json::to_value(&meta)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &key, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(meta)
            })
            .await
    }

    pub async fn get_request_edit_metadata(
        &self,
        request_id: &str,
    ) -> Result<Option<RequestEditMetadata>> {
        let rid = request_id.trim().to_string();
        if rid.is_empty() {
            return Ok(None);
        }
        let key = format!("{REQ_META_KV_PREFIX}{rid}");
        self.db
            .with_conn(move |conn| {
                let Some(val) = load_kv_json_tx(conn, &key)? else {
                    return Ok(None);
                };
                serde_json::from_value(val)
                    .map(Some)
                    .map_err(|e| MonarrError::Database(format!("corrupt request metadata: {e}")))
            })
            .await
    }

    pub async fn list_all_request_edit_metadata(
        &self,
    ) -> Result<HashMap<String, RequestEditMetadata>> {
        let prefix = format!("{REQ_META_KV_PREFIX}%");
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT value_json FROM kv_settings WHERE key LIKE ?1")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![prefix], |r| r.get::<_, String>(0))
                    .map_err(db_err)?;
                let mut out = HashMap::new();
                for raw in rows {
                    let raw = raw.map_err(db_err)?;
                    if let Ok(meta) = serde_json::from_str::<RequestEditMetadata>(&raw) {
                        out.insert(meta.request_id.clone(), meta);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn is_media_blocklisted(&self, kind: MediaKind, tmdb_id: u64) -> Result<bool> {
        let media_type = kind.as_str();
        let items = self.list_blocklist().await?;
        Ok(items
            .into_iter()
            .any(|e| e.tmdb_id == tmdb_id && e.media_type.eq_ignore_ascii_case(media_type)))
    }

    pub async fn match_override_rule(
        &self,
        user_id: Option<&str>,
        kind: MediaKind,
        language: Option<&str>,
        genres: &[String],
        keywords: &[String],
    ) -> Result<Option<OverrideRule>> {
        if !matches!(kind, MediaKind::Movie | MediaKind::Tv) {
            return Ok(None);
        }
        let rules = self.list_override_rules().await?;
        let user_tokens: Vec<String> = user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default();
        let lang_tokens: Vec<String> = language
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default();

        for rule in rules {
            // Respect service-kind affinity when a rule targets only Radarr or only Sonarr.
            match kind {
                MediaKind::Movie
                    if rule.sonarr_service_id.is_some() && rule.radarr_service_id.is_none() =>
                {
                    continue;
                }
                MediaKind::Tv
                    if rule.radarr_service_id.is_some() && rule.sonarr_service_id.is_none() =>
                {
                    continue;
                }
                _ => {}
            }
            if let Some(ref users_csv) = rule.users {
                if !csv_tokens_match(users_csv, &user_tokens) {
                    continue;
                }
            }
            if let Some(ref lang_csv) = rule.language {
                if !csv_tokens_match(lang_csv, &lang_tokens) {
                    continue;
                }
            }
            if let Some(ref genre_csv) = rule.genre {
                if !csv_tokens_match(genre_csv, genres) {
                    continue;
                }
            }
            if let Some(ref kw_csv) = rule.keywords {
                if !csv_tokens_match(kw_csv, keywords) {
                    continue;
                }
            }
            return Ok(Some(rule));
        }
        Ok(None)
    }

    pub async fn get_user_main_settings(&self, user_id: &str) -> Result<UserMainSettings> {
        let uid = validate_user_scope_id(user_id)?;
        let key = format!("{USER_MAIN_SETTINGS_KV_PREFIX}{uid}");
        self.db
            .with_conn(move |conn| {
                let Some(val) = load_kv_json_tx(conn, &key)? else {
                    return Ok(UserMainSettings::default());
                };
                serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt user main settings: {e}")))
            })
            .await
    }

    pub async fn update_user_main_settings(
        &self,
        user_id: &str,
        patch: &Value,
    ) -> Result<UserMainSettings> {
        let uid = validate_user_scope_id(user_id)?;
        let Some(obj) = patch.as_object() else {
            return Err(MonarrError::Parse(
                "user settings patch must be a JSON object".into(),
            ));
        };
        let mut clean_strs: Vec<(&'static str, String)> = Vec::new();
        for key in ["locale", "region", "originalLanguage", "discoverRegion"] {
            if let Some(v) = obj.get(key) {
                if let Some(s) = v.as_str() {
                    let t = s.trim();
                    if t.len() > 64 || t.chars().any(char::is_control) {
                        return Err(MonarrError::Parse(format!("invalid '{key}' value")));
                    }
                    clean_strs.push((key, t.to_string()));
                } else if !v.is_null() {
                    return Err(MonarrError::Parse(format!("invalid '{key}' value")));
                }
            }
        }
        let wl_movies = obj.get("watchlistSyncMovies").and_then(Value::as_bool);
        let wl_tv = obj.get("watchlistSyncTv").and_then(Value::as_bool);
        let key = format!("{USER_MAIN_SETTINGS_KV_PREFIX}{uid}");
        let now_s = Utc::now().to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut cur: UserMainSettings = match load_kv_json_tx(&tx, &key)? {
                    Some(val) => serde_json::from_value(val).map_err(|e| {
                        MonarrError::Database(format!("corrupt user main settings: {e}"))
                    })?,
                    None => UserMainSettings::default(),
                };
                for (k, val) in clean_strs {
                    match k {
                        "locale" if !val.is_empty() => cur.locale = val,
                        "region" => cur.region = val,
                        "originalLanguage" => cur.original_language = val,
                        "discoverRegion" => cur.discover_region = val,
                        _ => {}
                    }
                }
                if let Some(b) = wl_movies {
                    cur.watchlist_sync_movies = b;
                }
                if let Some(b) = wl_tv {
                    cur.watchlist_sync_tv = b;
                }
                let val =
                    serde_json::to_value(&cur).map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &key, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(cur)
            })
            .await
    }

    pub async fn get_seerr_media_state(&self) -> Result<SeerrMediaState> {
        self.db
            .with_conn(|conn| {
                let Some(val) = load_kv_json_tx(conn, MEDIA_STATE_KV_KEY)? else {
                    return Ok(SeerrMediaState::default());
                };
                serde_json::from_value(val)
                    .map_err(|e| MonarrError::Database(format!("corrupt seerr media state: {e}")))
            })
            .await
    }

    pub async fn set_seerr_media_status(
        &self,
        media_id: &str,
        kind: Option<MediaKind>,
        tmdb_id: Option<u64>,
        status: &str,
    ) -> Result<i64> {
        let mid = validate_user_scope_id(media_id)?;
        let Some((code, native_status)) = parse_seerr_media_status_code(status) else {
            return Err(MonarrError::Parse(
                "invalid media status; expected unknown|pending|processing|partial|available|deleted"
                    .into(),
            ));
        };
        let tmdb_key = kind
            .zip(tmdb_id)
            .map(|(k, tid)| format!("{}:{tid}", k.as_str()));
        let kind_s = kind.map(|k| k.as_str().to_string());
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: SeerrMediaState = match load_kv_json_tx(&tx, MEDIA_STATE_KV_KEY)? {
                    Some(val) => serde_json::from_value(val).map_err(|e| {
                        MonarrError::Database(format!("corrupt seerr media state: {e}"))
                    })?,
                    None => SeerrMediaState::default(),
                };
                state.deleted_ids.retain(|d| d != &mid);
                state.status_overrides.insert(mid.clone(), code);
                if let Some(ref tk) = tmdb_key {
                    state.tmdb_status_overrides.insert(tk.clone(), code);
                }
                let val = serde_json::to_value(&state)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, MEDIA_STATE_KV_KEY, &val, &now_s)?;

                if let Some(native) = native_status {
                    tx.execute(
                        "UPDATE media_requests
                         SET media_status = ?2, updated_at = ?3
                         WHERE catalog_item_id = ?1
                           AND status NOT IN ('declined', 'failed', 'pending')
                           AND NOT monarr_restricted_kind(kind)",
                        params![mid, native, now_s],
                    )
                    .map_err(db_err)?;
                    if let (Some(ks), Some(tid)) = (kind_s.as_deref(), tmdb_id) {
                        tx.execute(
                            "UPDATE media_requests
                             SET media_status = ?3, updated_at = ?4
                             WHERE kind = ?1 AND tmdb_id = ?2
                               AND status NOT IN ('declined', 'failed', 'pending')
                               AND NOT monarr_restricted_kind(kind)",
                            params![ks, tid as i64, native, now_s],
                        )
                        .map_err(db_err)?;
                    }
                }
                tx.commit().map_err(db_err)?;
                Ok(code)
            })
            .await
    }

    pub async fn delete_seerr_media(
        &self,
        media_id: &str,
        kind: Option<MediaKind>,
        tmdb_id: Option<u64>,
    ) -> Result<bool> {
        let mid = validate_user_scope_id(media_id)?;
        let tmdb_key = kind
            .zip(tmdb_id)
            .map(|(k, tid)| format!("{}:{tid}", k.as_str()));
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut state: SeerrMediaState = match load_kv_json_tx(&tx, MEDIA_STATE_KV_KEY)? {
                    Some(val) => serde_json::from_value(val).map_err(|e| {
                        MonarrError::Database(format!("corrupt seerr media state: {e}"))
                    })?,
                    None => SeerrMediaState::default(),
                };
                if state.deleted_ids.iter().any(|d| d == &mid) {
                    tx.commit().map_err(db_err)?;
                    return Ok(false);
                }
                state.deleted_ids.push(mid.clone());
                state.status_overrides.remove(&mid);
                if let Some(ref tk) = tmdb_key {
                    state.tmdb_status_overrides.remove(tk);
                }
                let val = serde_json::to_value(&state)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, MEDIA_STATE_KV_KEY, &val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(true)
            })
            .await
    }

    /// Merge persisted `RequestEditMetadata` (`server_id`, `tags`, `profile_id`) and
    /// request overrides (`quality_profile`, `root_path`, `season_numbers`, `is_4k`)
    /// into the provisioned catalog item row in SQLite.
    pub(super) async fn sync_provisioned_catalog_metadata(
        &self,
        catalog_item_id: &str,
        rec: &monarr_core::MediaRequestRecord,
    ) -> Result<()> {
        let meta = self.get_request_edit_metadata(&rec.id).await?;
        let cid = catalog_item_id.to_string();
        let req_id = rec.id.clone();
        let is_4k = rec.is_4k;
        let seasons = rec.season_numbers.clone();
        let qp = rec.quality_profile.clone();
        let rp = rec.root_path.clone();
        let now_s = Utc::now().to_rfc3339();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let row: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT quality_profile, root_path, metadata_json FROM catalog_items WHERE id = ?1",
                        params![cid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some((cur_qp, cur_rp, raw_meta)) = row else {
                    tx.commit().map_err(db_err)?;
                    return Ok(());
                };
                let mut meta_val: Value =
                    serde_json::from_str(&raw_meta).unwrap_or_else(|_| json!({}));
                if !meta_val.is_object() {
                    meta_val = json!({});
                }
                if let Some(obj) = meta_val.as_object_mut() {
                    obj.insert("request_id".into(), json!(req_id));
                    obj.insert("is_4k".into(), json!(is_4k));
                    if let Some(ref sn) = seasons {
                        obj.insert("season_numbers".into(), json!(sn));
                    }
                    if let Some(ref root) = rp {
                        obj.insert("root_folder_path".into(), json!(root));
                    }
                    if let Some(ref em) = meta {
                        if let Some(sid) = em.server_id {
                            obj.insert("server_id".into(), json!(sid));
                        }
                        if let Some(ref tags) = em.tags {
                            obj.insert("tags".into(), json!(tags));
                        }
                        if let Some(pid) = em.profile_id {
                            obj.insert("profile_id".into(), json!(pid));
                        }
                    }
                }
                let next_qp = qp.unwrap_or(cur_qp);
                let next_rp = match rp {
                    Some(ref wanted) if !cur_rp.starts_with(wanted.as_str()) => wanted.clone(),
                    _ => cur_rp,
                };
                let meta_s = serde_json::to_string(&meta_val)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                tx.execute(
                    "UPDATE catalog_items
                     SET quality_profile = ?2, root_path = ?3, metadata_json = ?4, updated_at = ?5
                     WHERE id = ?1",
                    params![cid, next_qp, next_rp, meta_s, now_s],
                )
                .map_err(db_err)?;
                monarr_scoring::refresh_tv_series_cutoffs_conn(&tx, &cid)?;
                tx.commit().map_err(db_err)?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::EventBus;
    use monarr_db::Database;
    use tempfile::tempdir;

    #[tokio::test]
    async fn typed_removal_and_rule_revision_preserve_unrelated_records() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("typed.db")).unwrap();
        let eng = RequestsEngine::new(Default::default(), db, EventBus::default());
        for kind in [MediaKind::Tv, MediaKind::Movie] {
            eng.add_blocklist_entry(SeerrBlocklistInput {
                tmdb_id: 77,
                kind,
                reason: Some("Unavailable".into()),
                user_id: None,
                title: None,
            })
            .await
            .unwrap();
            eng.add_user_watchlist_item(
                "a",
                UserWatchlistInput {
                    tmdb_id: 77,
                    kind,
                    title: "Title".into(),
                    rating_key: None,
                },
            )
            .await
            .unwrap();
        }
        assert!(eng.remove_blocklist_entry(77, None).await.is_err());
        assert!(eng.remove_user_watchlist_item("a", 77, None).await.is_err());
        assert!(eng
            .remove_blocklist_entry(77, Some(MediaKind::Movie))
            .await
            .unwrap());
        assert!(eng
            .remove_user_watchlist_item("a", 77, Some(MediaKind::Tv))
            .await
            .unwrap());
        let remaining = eng.list_blocklist().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].media_type, "tv");
        assert_eq!(remaining[0].reason.as_deref(), Some("Unavailable"));
        let watched = eng.list_user_watchlist("a").await.unwrap();
        assert_eq!(watched.len(), 1);
        assert_eq!(watched[0].media_type, "movie");
        let rule = eng
            .create_override_rule(OverrideRuleInput {
                language: Some("pt".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let stale = OverrideRuleInput {
            expected_revision: Some(rule.updated_at - chrono::TimeDelta::seconds(1)),
            language: Some("en".into()),
            ..Default::default()
        };
        assert!(eng.update_override_rule(rule.id, stale).await.is_err());
        assert_eq!(
            eng.list_override_rules().await.unwrap()[0]
                .language
                .as_deref(),
            Some("pt")
        );
    }

    #[tokio::test]
    async fn p08_compat_state_persists_override_rules_blocklist_and_watchlists_across_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("compat_state.db");

        let rule_id = {
            let db = Database::open(&db_path).unwrap();
            let eng = RequestsEngine::new(Default::default(), db, EventBus::default());

            // Path traversal in rootFolder fails closed.
            assert!(matches!(
                eng.create_override_rule(OverrideRuleInput {
                    root_folder: Some("/movies/../../etc".into()),
                    ..Default::default()
                })
                .await,
                Err(MonarrError::Parse(_))
            ));

            let created = eng
                .create_override_rule(OverrideRuleInput {
                    expected_revision: None,
                    users: Some("u-1".into()),
                    language: Some("en".into()),
                    genre: Some("28".into()),
                    keywords: Some("anime".into()),
                    profile_id: Some(4),
                    root_folder: Some("/movies/uhd".into()),
                    tags: Some(vec![1, 2]),
                    radarr_service_id: Some(0),
                    sonarr_service_id: None,
                })
                .await
                .unwrap();
            assert_eq!(created.id, 1);

            let updated = eng
                .update_override_rule(
                    created.id,
                    OverrideRuleInput {
                        users: Some("u-1,u-2".into()),
                        profile_id: Some(7),
                        root_folder: Some("/movies/remux".into()),
                        tags: Some(vec![3]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(updated.profile_id, Some(7));

            // Blocklist add + idempotent re-add.
            let bl1 = eng
                .add_blocklist_entry(SeerrBlocklistInput {
                    reason: None,
                    tmdb_id: 550,
                    kind: MediaKind::Movie,
                    title: Some("Fight Club".into()),
                    user_id: Some("admin-1".into()),
                })
                .await
                .unwrap();
            let bl2 = eng
                .add_blocklist_entry(SeerrBlocklistInput {
                    reason: None,
                    tmdb_id: 550,
                    kind: MediaKind::Movie,
                    title: Some("Fight Club".into()),
                    user_id: Some("admin-1".into()),
                })
                .await
                .unwrap();
            assert_eq!(bl1.id, bl2.id);

            // Watchlists stay strictly isolated per user_id.
            eng.add_user_watchlist_item(
                "u-alice",
                UserWatchlistInput {
                    tmdb_id: 603,
                    kind: MediaKind::Movie,
                    title: "The Matrix".into(),
                    rating_key: Some("rk-603".into()),
                },
            )
            .await
            .unwrap();
            eng.add_user_watchlist_item(
                "u-bob",
                UserWatchlistInput {
                    tmdb_id: 95396,
                    kind: MediaKind::Tv,
                    title: "Severance".into(),
                    rating_key: None,
                },
            )
            .await
            .unwrap();

            eng.set_request_edit_metadata("req-1", Some(2), Some(vec![10, 20]))
                .await
                .unwrap();

            created.id
        };

        // Reopen SQLite DB and verify persistence + deletion.
        let db = Database::open(&db_path).unwrap();
        let eng = RequestsEngine::new(Default::default(), db, EventBus::default());

        let rules = eng.list_override_rules().await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].profile_id, Some(7));
        assert_eq!(rules[0].root_folder.as_deref(), Some("/movies/remux"));
        assert!(eng.delete_override_rule(rule_id).await.unwrap());
        assert!(eng.list_override_rules().await.unwrap().is_empty());

        let bl = eng.list_blocklist().await.unwrap();
        assert_eq!(bl.len(), 1);
        assert_eq!(bl[0].tmdb_id, 550);
        assert!(eng
            .remove_blocklist_entry(550, Some(MediaKind::Movie))
            .await
            .unwrap());
        assert!(eng.list_blocklist().await.unwrap().is_empty());

        let alice_wl = eng.list_user_watchlist("u-alice").await.unwrap();
        let bob_wl = eng.list_user_watchlist("u-bob").await.unwrap();
        assert_eq!(alice_wl.len(), 1);
        assert_eq!(alice_wl[0].tmdb_id, 603);
        assert_eq!(bob_wl.len(), 1);
        assert_eq!(bob_wl[0].tmdb_id, 95396);
        assert!(eng
            .remove_user_watchlist_item("u-alice", 603, Some(MediaKind::Movie))
            .await
            .unwrap());
        assert!(eng.list_user_watchlist("u-alice").await.unwrap().is_empty());
        assert_eq!(eng.list_user_watchlist("u-bob").await.unwrap().len(), 1);

        let meta = eng
            .get_request_edit_metadata("req-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta.server_id, Some(2));
        assert_eq!(meta.tags, Some(vec![10, 20]));
    }

    #[tokio::test]
    async fn p08_wave15_downstream_blocklist_override_rule_and_provision_metadata_survive_reopen() {
        use super::super::auth::{AuthService, CreateUserInput, Pbkdf2PasswordHasher, UserRole};
        use super::super::{EditRequestInput, SubmitRichRequestInput};
        use monarr_core::{SecretString, SecretVault};
        use std::sync::Arc;

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("downstream_effects.db");

        let (alice_id, req_id) = {
            let db = Database::open(&db_path).unwrap();
            let auth = AuthService::new(db.clone(), SecretVault::ephemeral())
                .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));
            let alice = auth
                .create_user(CreateUserInput {
                    username: "alice".into(),
                    email: Some("alice@example.test".into()),
                    display_name: Some("Alice".into()),
                    role: UserRole::Requester,
                    permissions: None,
                    password: Some(SecretString::new("StrongPass123!")),
                    movie_quota_limit: Some(5),
                    movie_quota_days: Some(7),
                    tv_quota_limit: Some(5),
                    tv_quota_days: Some(7),
                    auto_approve_movies: false,
                    auto_approve_tv: false,
                    auto_approve_4k: false,
                    allow_4k_requests: false,
                    enabled: true,
                })
                .await
                .unwrap();

            let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());

            // 1. Blocklist movie 550 -> non-admin submit_user_request rejected!
            eng.add_blocklist_entry(SeerrBlocklistInput {
                reason: None,
                tmdb_id: 550,
                kind: MediaKind::Movie,
                title: Some("Fight Club".into()),
                user_id: None,
            })
            .await
            .unwrap();

            let blocked_err = eng
                .submit_user_request(
                    &alice,
                    SubmitRichRequestInput {
                        kind: MediaKind::Movie,
                        title: "Fight Club".into(),
                        year: Some(1999),
                        tmdb_id: Some(550),
                        tvdb_id: None,
                        external_id: Some("tmdb:550".into()),
                        season_numbers: None,
                        quality_profile: None,
                        root_path: None,
                        is_4k: false,
                        note: None,
                        poster_url: None,
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(blocked_err, MonarrError::Policy(ref m) if m.contains("blocklisted")),
                "expected blocklisted policy error, got: {blocked_err:?}"
            );

            // 2. Override rule for Alice TV -> populates profile/root/serverId/tags on native request!
            eng.create_override_rule(OverrideRuleInput {
                users: Some(alice.id.clone()),
                profile_id: Some(7),
                root_folder: Some("/media/tv-special".into()),
                tags: Some(vec![11, 22]),
                sonarr_service_id: Some(3),
                ..Default::default()
            })
            .await
            .unwrap();

            let req = eng
                .submit_user_request(
                    &alice,
                    SubmitRichRequestInput {
                        kind: MediaKind::Tv,
                        title: "Severance".into(),
                        year: Some(2022),
                        tmdb_id: Some(95396),
                        tvdb_id: None,
                        external_id: Some("tmdb:95396".into()),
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
            assert_eq!(req.quality_profile.as_deref(), Some("profile:7"));
            assert_eq!(req.root_path.as_deref(), Some("/media/tv-special"));

            // 3. Edit pending request & persist extended metadata, then reopen before approving.
            eng.edit_request(
                &req.id,
                EditRequestInput {
                    expected_revision: req.updated_at,
                    editor_user_id: Some("admin".into()),
                    is_privileged_editor: true,
                    season_numbers: Some(Some(vec![1, 2])),
                    is_4k: Some(true),
                    quality_profile: Some(Some("profile:9".into())),
                    root_path: Some(Some("/media/tv-4k".into())),
                    note: None,
                },
            )
            .await
            .unwrap();
            eng.set_request_edit_metadata_full(&req.id, Some(4), Some(vec![99]), Some(9))
                .await
                .unwrap();

            (alice.id, req.id)
        };

        // Reopen fresh Database + RequestsEngine and approve!
        let db = Database::open(&db_path).unwrap();
        let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let approved = eng.approve_request(&req_id).await.unwrap();
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.season_numbers, Some(vec![1, 2]));
        assert_eq!(approved.quality_profile.as_deref(), Some("profile:9"));
        assert_eq!(approved.root_path.as_deref(), Some("/media/tv-4k"));
        assert!(approved.is_4k);
        let cat_id = approved
            .catalog_item_id
            .clone()
            .expect("catalog_item_id linked");

        let items = db.list_catalog_items(Some(MediaKind::Tv)).await.unwrap();
        let cat = items.into_iter().find(|c| c.id == cat_id).unwrap();
        assert_eq!(cat.quality_profile, "profile:9");
        assert_eq!(cat.root_path.to_string_lossy(), "/media/tv-4k");
        assert_eq!(cat.metadata_json["is_4k"], json!(true));
        assert_eq!(cat.metadata_json["season_numbers"], json!([1, 2]));
        assert_eq!(cat.metadata_json["server_id"], json!(4));
        assert_eq!(cat.metadata_json["tags"], json!([99]));
        assert_eq!(cat.metadata_json["profile_id"], json!(9));

        // Media state override updates linked media_requests.media_status durably.
        let code = eng
            .set_seerr_media_status(&cat.id, Some(MediaKind::Tv), Some(95396), "available")
            .await
            .unwrap();
        assert_eq!(code, 5);
        let reloaded = eng.get_request(&req_id).await.unwrap().unwrap();
        assert_eq!(reloaded.media_status, "available");

        // User main settings survive reopen.
        let saved_main = eng
            .update_user_main_settings(
                &alice_id,
                &json!({ "locale": "de", "watchlistSyncMovies": true }),
            )
            .await
            .unwrap();
        assert_eq!(saved_main.locale, "de");
        assert!(saved_main.watchlist_sync_movies);
    }

    #[tokio::test]
    async fn refreshing_a_collection_keeps_manual_and_shared_blocks_and_rejects_partial_updates() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("refresh.db")).unwrap();
        let eng = RequestsEngine::new(Default::default(), db, EventBus::default());
        let (_, entries) = eng
            .block_collection_movies(
                8,
                vec![(1, Some("One".into())), (2, None), (3, None), (3, None)],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].title.as_deref(), Some("One"));
        eng.add_blocklist_entry(SeerrBlocklistInput {
            reason: None,
            tmdb_id: 2,
            kind: MediaKind::Movie,
            title: None,
            user_id: None,
        })
        .await
        .unwrap();
        eng.add_collection_blocklist_entry(9, vec![3], None, None)
            .await
            .unwrap();
        let before = eng.list_blocklist().await.unwrap();
        for invalid in [vec![], vec![4, 0]] {
            assert!(eng
                .add_collection_blocklist_entry(8, invalid, None, None)
                .await
                .is_err());
        }
        assert_eq!(eng.list_blocklist().await.unwrap(), before);
        eng.add_collection_blocklist_entry(8, vec![4], None, None)
            .await
            .unwrap();
        assert!(eng.get_blocklist_entry(1).await.unwrap().is_none());
        assert_eq!(
            eng.get_blocklist_entry(3)
                .await
                .unwrap()
                .unwrap()
                .from_collection_ids,
            vec![9]
        );
        assert!(eng.remove_collection_blocklist_entry(8).await.unwrap());
        assert!(eng.get_blocklist_entry(4).await.unwrap().is_none());
        assert!(eng.remove_collection_blocklist_entry(9).await.unwrap());
        let final_rows = eng.list_blocklist().await.unwrap();
        assert_eq!(final_rows.len(), 1);
        assert_eq!(final_rows[0].tmdb_id, 2);
        assert_eq!(final_rows[0].manual_added, Some(true));
    }

    #[tokio::test]
    async fn p08_track4b1_collection_blocklist_and_single_lookup_survive_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("collection_blocklist.db");

        {
            let db = Database::open(&db_path).unwrap();
            let eng = RequestsEngine::new(Default::default(), db, EventBus::default());
            let entry = eng
                .add_collection_blocklist_entry(
                    10,
                    vec![11, 1891, 1892],
                    Some("Star Wars Collection".into()),
                    Some("admin-1".into()),
                )
                .await
                .unwrap();
            assert_eq!(entry.collection_id, 10);
            assert_eq!(entry.movie_tmdb_ids, vec![11, 1891, 1892]);
            assert!(eng.get_blocklist_entry(11).await.unwrap().is_some());
            assert!(eng
                .is_media_blocklisted(MediaKind::Movie, 1891)
                .await
                .unwrap());
        }

        // Reopen SQLite DB and verify persistence + collection removal.
        let db = Database::open(&db_path).unwrap();
        let eng = RequestsEngine::new(Default::default(), db, EventBus::default());
        let cols = eng.list_collection_blocklist().await.unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].collection_id, 10);
        assert!(eng.get_blocklist_entry(1892).await.unwrap().is_some());
        assert!(eng.remove_collection_blocklist_entry(10).await.unwrap());
        assert!(eng.list_collection_blocklist().await.unwrap().is_empty());
        assert!(eng.get_blocklist_entry(11).await.unwrap().is_none());

        // AS-61: Removing collection 10 must preserve manually blocklisted movie 10.
        eng.add_blocklist_entry(SeerrBlocklistInput {
            reason: Some("manual".into()),
            tmdb_id: 10,
            kind: MediaKind::Movie,
            title: Some("Movie 10".into()),
            user_id: Some("admin-1".into()),
        })
        .await
        .unwrap();
        eng.add_collection_blocklist_entry(
            10,
            vec![10, 99],
            Some("Col 10".into()),
            Some("admin-1".into()),
        )
        .await
        .unwrap();
        assert!(eng.remove_collection_blocklist_entry(10).await.unwrap());
        assert!(eng
            .is_media_blocklisted(MediaKind::Movie, 10)
            .await
            .unwrap());
        assert!(!eng
            .is_media_blocklisted(MediaKind::Movie, 99)
            .await
            .unwrap());
    }
}
