//! Private v1 readers and separately authorized local follows. No administrative
//! commands, paths, payloads or arbitrary JSON.
//! Sign the compact encoding of these ordered structs with the type's domain prefix.
#![forbid(unsafe_code)]

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod follow;

#[cfg(test)]
mod tests;

pub const VERSION: u16 = 1;
/// v1 requires an installation proof, a one-use session and scoped reads.
pub const READER_POLICY: u16 = 1;
/// The storage health semantics understood by v1 readers. Deliberately
/// independent of the broker crate so a change there cannot opt clients in.
pub const STORAGE_PROTOCOL: u32 = 1;
pub const DEFAULT_LIMIT: u8 = 25;
pub const PATH: &str = "/control/v1/read";
pub const MAX_REQUEST: usize = 8 * 1024;
pub const MAX_REPLY: usize = 96 * 1024;
pub const MAX_LIMIT: u8 = 50;
pub const PAIR_SECONDS: u64 = 120;
pub const SESSION_SECONDS: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    #[error("invalid_request")]
    InvalidRequest,
    #[error("incompatible_reader")]
    IncompatibleReader,
    #[error("reader_denied")]
    ReaderDenied,
    #[error("scope_required")]
    ScopeRequired,
    #[error("stale_session")]
    StaleSession,
    #[error("storage_pool_changed")]
    StoragePoolChanged,
    #[error("catalog_unavailable")]
    CatalogUnavailable,
    #[error("stale_cursor")]
    StaleCursor,
    #[error("owner_unavailable")]
    OwnerUnavailable,
    #[error("invalid_owner_reply")]
    InvalidOwnerReply,
    #[error("unsafe_reader_state")]
    UnsafeReaderState,
    #[error("invalid_invitation")]
    InvalidInvitation,
    #[error("operator_denied")]
    OperatorDenied,
    #[error("follow_disabled")]
    FollowDisabled,
    #[error("refresh_catalog")]
    RefreshCatalog,
    #[error("stale_preview")]
    StalePreview,
    #[error("confirmation_used")]
    ConfirmationUsed,
    #[error("request_conflict")]
    RequestConflict,
    #[error("operation_not_found")]
    OperationNotFound,
    #[error("snapshot_required")]
    SnapshotRequired,
    #[error("follow_limit")]
    FollowLimit,
    #[error("follow_unchanged")]
    FollowUnchanged,
    #[error("storage_unavailable")]
    StorageUnavailable,
    #[error("follow_journal_unavailable")]
    FollowJournalUnavailable,
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn now() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_secs())
        .map_err(|_| Error::StaleSession)
}

pub fn nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn is_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn public_key(s: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD.decode(s).ok()?.try_into().ok()
}

pub fn digest(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

pub trait Message: Serialize {
    const DOMAIN: &'static str;
    fn bytes(&self) -> Vec<u8> {
        let mut buf = format!("mycelium.reader.v1.{}\0", Self::DOMAIN).into_bytes();
        // Protocol messages contain only JSON scalars, structs, enums and vectors.
        serde_json::to_writer(&mut buf, self).expect("serializable reader message");
        buf
    }
    fn fingerprint(&self) -> String {
        digest(&self.bytes())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed<T> {
    pub body: T,
    pub signature: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Product {
    Mycelium,
    Monarr,
    /// A separate read-only installation for one authenticated admin.
    /// The actor in each signed Hello is its approved opaque subject.
    #[serde(rename = "monarr-web")]
    MonarrWeb,
}

impl std::str::FromStr for Product {
    type Err = &'static str;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "mycelium" => Ok(Self::Mycelium),
            "monarr" => Ok(Self::Monarr),
            "monarr-web" => Ok(Self::MonarrWeb),
            _ => Err("expected mycelium, monarr or monarr-web"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    #[serde(rename = "status.read")]
    Status,
    #[serde(rename = "catalog.read")]
    Catalog,
    #[serde(rename = "follows.manage")]
    Follows,
}

/// Issued only via the operator socket. The deadline applies to *activation*.
/// Only a separately confirmed operator key can authorize follow commands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: String,
    pub actor: String,
    pub product: Product,
    pub client: String,
    pub profile: String,
    pub pool: Option<String>,
    pub catalog: bool,
    pub confirm_by: u64,
    // Absent on original v1 readers. Do not change their signed encoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_operator: Option<String>,
}

impl Message for Grant {
    const DOMAIN: &'static str = "grant";
}

impl Grant {
    fn required_storage_protocol(&self) -> Option<u32> {
        self.pool.as_ref().map(|_| STORAGE_PROTOCOL)
    }
    pub fn challenge(&self) -> String {
        self.fingerprint()[..24].to_owned()
    }
    pub fn acceptance(&self) -> Vec<u8> {
        format!("mycelium.reader.v1.accept\0{}", self.fingerprint()).into_bytes()
    }
    pub fn operator_acceptance(&self) -> Vec<u8> {
        format!("mycelium.reader.v1.follow.operator\0{}", self.fingerprint()).into_bytes()
    }
    pub fn scopes(&self) -> Vec<Scope> {
        let mut scopes = vec![Scope::Status];
        if self.catalog {
            scopes.push(Scope::Catalog);
        }
        if self.follow_operator.is_some() {
            scopes.push(Scope::Follows);
        }
        scopes
    }
    pub fn valid(&self) -> bool {
        is_id(&self.id)
            && is_id(&self.actor)
            && public_key(&self.client).is_some()
            && public_key(&self.profile).is_some()
            && self.pool.as_deref().is_none_or(is_id)
            && (self.product != Product::MonarrWeb
                || (self.follow_operator.is_none() && self.client != self.profile))
            && self.follow_operator.as_ref().is_none_or(|operator| {
                self.catalog
                    && self.client != self.profile
                    && operator != &self.client
                    && operator != &self.profile
                    && public_key(operator).is_some()
            })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invitation {
    pub ok: bool,
    pub challenge: String,
    pub invitation: Signed<Grant>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub min_version: u16,
    pub max_version: u16,
    pub required_policy: u16,
    pub required_storage_protocol: Option<u32>,
    pub required: Scope,
    pub grant_id: String,
    pub actor: String,
    pub product: Product,
    pub nonce: String,
}

impl Message for Hello {
    const DOMAIN: &'static str = "hello";
}

impl Hello {
    pub fn new(grant: &Grant, required: Scope) -> Self {
        Self {
            min_version: VERSION,
            max_version: VERSION,
            required_policy: READER_POLICY,
            required_storage_protocol: grant.required_storage_protocol(),
            required,
            grant_id: grant.id.clone(),
            actor: grant.actor.clone(),
            product: grant.product,
            nonce: nonce(),
        }
    }
    pub fn negotiate(&self, grant: &Grant) -> Result<u16> {
        if self.grant_id != grant.id
            || self.actor != grant.actor
            || self.product != grant.product
            || !is_id(&self.nonce)
        {
            return Err(Error::ReaderDenied);
        }
        if !(self.min_version..=self.max_version).contains(&VERSION)
            || self.required_policy != READER_POLICY
            || self.required_storage_protocol != grant.required_storage_protocol()
        {
            return Err(Error::IncompatibleReader);
        }
        if !grant.scopes().contains(&self.required) {
            return Err(Error::ScopeRequired);
        }
        Ok(VERSION)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Service {
    #[serde(rename = "myceliumd")]
    Myceliumd,
}

/// The grant digest pins the complete profile, product, client, actor, pool and scopes.
/// Each welcome is usable exactly once on the connection that issued it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Welcome {
    pub service: Service,
    pub version: u16,
    pub reader_policy: u16,
    pub storage_protocol: Option<u32>,
    pub scopes: Vec<Scope>,
    pub hello_digest: String,
    pub grant_digest: String,
    pub generation: String,
    pub nonce: String,
    pub expires_at: u64,
}

impl Message for Welcome {
    const DOMAIN: &'static str = "welcome";
}

impl Welcome {
    pub fn validate(&self, hello: &Hello, grant: &Grant, now: u64) -> Result<()> {
        if self.version != hello.negotiate(grant)?
            || self.scopes != grant.scopes()
            || self.reader_policy != hello.required_policy
            || self.storage_protocol != hello.required_storage_protocol
            || self.hello_digest != hello.fingerprint()
            || self.grant_digest != grant.fingerprint()
            || !is_id(&self.generation)
            || !is_id(&self.nonce)
        {
            return Err(Error::InvalidOwnerReply);
        }
        if self.expires_at <= now || self.expires_at > now.saturating_add(SESSION_SECONDS) {
            return Err(Error::StaleSession);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Query {
    GetReadiness {},
    ListReleases {
        query: String,
        limit: u8,
        after: Option<String>,
    },
}

impl Query {
    pub fn scope(&self) -> Scope {
        match self {
            Self::GetReadiness {} => Scope::Status,
            Self::ListReleases { .. } => Scope::Catalog,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if let Self::ListReleases {
            query,
            limit,
            after,
        } = self
        {
            if query.len() > 256
                || query.chars().any(char::is_control)
                || !(1..=MAX_LIMIT).contains(limit)
                || after.as_deref().is_some_and(|s| !valid_cursor(s))
            {
                return Err(Error::InvalidRequest);
            }
        }
        Ok(())
    }
}

fn valid_cursor(value: &str) -> bool {
    (1..=512).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub session: String,
    pub query: Query,
}

impl Message for Call {
    const DOMAIN: &'static str = "call";
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Hello(Signed<Hello>),
    Read(Signed<Call>),
    Follow(Box<Signed<follow::Call>>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Freshness {
    pub sequence: u64,
    pub last_synced_unix: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Storage {
    NotConfigured {},
    Offline {},
    Online { protocol: u32, writes_allowed: bool },
}

/// Unknown is distinct from a negative observation. No probe starts a transport,
/// reads a payload, renews membership or consults a settlement service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    pub catalog: Option<Freshness>,
    pub membership_active: Option<bool>,
    pub mailbox_configured: bool,
    pub mailbox_reachable: Option<bool>,
    pub transport_live: bool,
    pub storage: Storage,
    pub payload_reads_verified: Option<bool>,
    pub settlement_ready: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub id: String,
    pub revision: String,
    pub title: String,
    pub media_kind: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub total_bytes: u64,
}

impl Release {
    pub fn valid(&self) -> bool {
        is_id(&self.id)
            && is_id(&self.revision)
            && self.total_bytes > 0
            && !self.title.trim().is_empty()
            && self.title.len() <= 512
            && !self.title.chars().any(char::is_control)
            && matches!(
                self.media_kind.as_str(),
                "movie" | "tv" | "music" | "book" | "other"
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub catalog: Freshness,
    pub releases: Vec<Release>,
    pub count: u64,
    pub next: Option<String>,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum View {
    Readiness(Readiness),
    Releases(Page),
}

impl View {
    pub fn validate(&self, query: &Query, welcome: &Welcome) -> Result<()> {
        match (self, query) {
            (Self::Readiness(r), Query::GetReadiness {})
                if r.settlement_ready.is_none()
                    && r.mailbox_reachable.is_none()
                    && r.payload_reads_verified.is_none()
                    && r.membership_active.is_some() == r.mailbox_configured
                    && match r.storage {
                        Storage::NotConfigured {} => welcome.storage_protocol.is_none(),
                        Storage::Offline {} => welcome.storage_protocol.is_some(),
                        Storage::Online { protocol, .. } => {
                            welcome.storage_protocol == Some(protocol)
                        }
                    } =>
            {
                Ok(())
            }
            (Self::Releases(p), Query::ListReleases { limit, after, .. })
                if p.read_only
                    && p.releases.len() <= usize::from(*limit)
                    && p.count >= p.releases.len() as u64
                    && p.releases.iter().enumerate().all(|(i, r)| {
                        r.valid() && p.releases[..i].iter().all(|other| other.id != r.id)
                    })
                    && (if after.is_none() {
                        p.releases.len() as u64 == p.count.min(u64::from(*limit))
                            && p.next.is_some() == (p.count > u64::from(*limit))
                    } else {
                        !p.releases.is_empty() && (p.releases.len() as u64) < p.count
                    })
                    && p.next.as_ref().is_none_or(|s| {
                        valid_cursor(s)
                            && Some(s) != after.as_ref()
                            && p.releases.len() == usize::from(*limit)
                    }) =>
            {
                Ok(())
            }
            _ => Err(Error::InvalidOwnerReply),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub call_digest: String,
    pub view: View,
}

impl Message for Receipt {
    const DOMAIN: &'static str = "receipt";
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Welcome(Signed<Welcome>),
    View(Signed<Receipt>),
    Follow(Box<Signed<follow::Receipt>>),
    Error(Error),
}
