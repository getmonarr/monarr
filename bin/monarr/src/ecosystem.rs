//! Optional, operator-local connections. The running Monarr daemon owns the
//! catalog. It never opens a Mycelium profile or a MonarrBT session database.
use crate::MonarrRuntime;
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use clap::{Subcommand, ValueEnum};
use monarr_core::{CatalogItem, MediaKind};
use monarr_db::MediaFileEntry;
use monarr_storage::payload::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

mod pack;

const MYC: &str = "MONARR_MYCELIUM_SOCKET";
const READ_SOCKET: &str = "MONARR_MYCELIUM_READ_SOCKET";
const FOLLOW_SOCKET: &str = "MONARR_MYCELIUM_FOLLOW_SOCKET";
const READER: &str = "MONARR_MYCELIUM_READER";
const BT: &str = "MONARR_BT_SOCKET";
const STORE: &str = "MONARR_STORAGE_SOCKET";
const LIBRARY: &str = "MONARR_ECOSYSTEM_LIBRARY";

#[derive(Clone, Debug, Serialize, Deserialize, ValueEnum)]
pub enum Kind {
    Movie,
    Tv,
}

#[derive(Clone, Debug, Serialize, Deserialize, Subcommand)]
#[serde(deny_unknown_fields)]
pub enum Action {
    /// Check local readiness without starting or pairing any services.
    Status,
    /// Read independent readiness signals using a scoped Mycelium grant.
    Readiness,
    /// Manage private follows. Operator keys stay with the invoking CLI.
    #[serde(skip)]
    Follow(mycelium_client::follow::cli::Options),
    #[command(skip)]
    SignedFollow(Box<mycelium_api::Signed<mycelium_api::follow::Authorization>>),
    /// Browse active releases using catalog.read. No local file receipts.
    Releases {
        #[arg(default_value = "")]
        query: String,
        #[arg(long, default_value_t = mycelium_api::DEFAULT_LIMIT)]
        limit: u8,
        #[arg(long)]
        after: Option<String>,
    },
    /// Search the paired Mycelium catalog.
    Catalog {
        #[arg(default_value = "")]
        query: String,
    },
    /// List this member's signed rescue offers. No consent, transfers or payments.
    RescueOffers {
        #[arg(long)]
        after: Option<String>,
    },
    /// List file receipts on the paired Mycelium instance.
    Bindings {
        #[arg(long)]
        after: Option<String>,
    },
    /// Inspect Mycelium transfers including interrupted receives.
    Transfers {
        #[arg(long)]
        after: Option<String>,
    },
    /// Inspect separate verified MonarrBT jobs.
    Jobs,
    /// Preview or resume an ordered set of verified files on the paired peer.
    Season {
        /// Repeat in episode order. Each value is ID:SHA256.
        #[arg(long = "file", required = true)]
        files: Vec<String>,
        #[arg(long)]
        max_blocks: Option<u32>,
        #[arg(long)]
        execute: bool,
    },
    /// Check an ordered Mycelium season against a local torrent, then optionally fetch and verify it.
    SeasonPack(pack::Options),
    /// Request or resume a proof-checked transfer from Mycelium's configured peer.
    Receive {
        id: String,
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        max_blocks: Option<u32>,
        #[arg(long)]
        execute: bool,
    },
    /// Preview or import one verified local binding using a hard link.
    Import {
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        title: String,
        #[arg(long, value_enum, default_value = "movie")]
        kind: Kind,
        #[arg(long)]
        execute: bool,
    },
    /// Verify a committed library record even if the other apps are offline.
    Library { file_id: String },
    /// Authorize a verified library file for local Mycelium use. No publication.
    Offer {
        file_id: String,
        #[arg(long)]
        execute: bool,
    },
}

impl Action {
    /// Resolve the operator pin before serialization. The relay cannot ask
    /// the daemon to open a caller-selected file or sign as an operator.
    pub fn for_relay(self) -> Result<Self> {
        match self {
            Self::Follow(options) => Ok(Self::SignedFollow(Box::new(
                options.sign(mycelium_api::Product::Monarr)?,
            ))),
            other => Ok(other),
        }
    }

    pub fn timeout_secs(&self) -> u64 {
        match self {
            Self::Receive { .. } | Self::Season { .. } | Self::SeasonPack(_) => 3600,
            Self::Import { .. } | Self::Offer { .. } | Self::Library { .. } => 900,
            _ => 30,
        }
    }
}

fn configured(key: &str) -> Result<PathBuf> {
    let path = std::env::var_os(key)
        .map(PathBuf::from)
        .with_context(|| format!("{key} unset"))?;
    ensure!(path.is_absolute(), "{key} must be absolute");
    Ok(path)
}

// Only the running daemon selects the installation and endpoint. The local
// caller cannot supply the installation, override its pin or fall back to MYC.
fn installation() -> Result<mycelium_client::Client> {
    let client =
        mycelium_client::Client::open(&configured(READER)?, mycelium_api::Product::Monarr)?;
    if let Some(expected) = std::env::var_os("MONARR_MYCELIUM_PROFILE_ID") {
        ensure!(expected == client.profile(), "profile_changed");
    }
    Ok(client)
}

async fn reader(query: mycelium_api::Query) -> Result<Value> {
    let socket = configured(READ_SOCKET)?;
    Ok(serde_json::to_value(
        installation()?.read(&socket, query).await?,
    )?)
}

/// The CLI and Web grants have different installation keys. Never consult the
/// administrative socket, the CLI installation or the follow listener here.
#[cfg(feature = "web")]
pub(crate) async fn web_read(
    user_id: &str,
    request: monarr_kernel::control::MyceliumWebRead,
) -> std::result::Result<Value, monarr_kernel::control::MyceliumWebError> {
    use monarr_kernel::control::{MyceliumWebError as Error, MyceliumWebRead as Read};
    use mycelium_api::{Error as OwnerError, Query};
    let state = configured("MONARR_MYCELIUM_WEB_READER").map_err(|_| Error::Unavailable)?;
    let endpoint = configured(READ_SOCKET).map_err(|_| Error::Unavailable)?;
    let query = match request {
        Read::Pairing {} => {
            let (client, subject) =
                mycelium_client::web_identity(&state, user_id).map_err(|_| Error::Unavailable)?;
            return Ok(
                json!({"product": mycelium_api::Product::MonarrWeb, "client":client, "web_subject":subject}),
            );
        }
        Read::GetReadiness {} => Query::GetReadiness {},
        Read::ListReleases {
            query,
            limit,
            after,
        } => Query::ListReleases {
            query,
            limit: limit.unwrap_or(mycelium_api::DEFAULT_LIMIT),
            after,
        },
    };
    query.validate().map_err(|_| Error::InvalidRequest)?;
    let client = mycelium_client::Client::open_web(&state, user_id).map_err(|_| Error::Denied)?;
    if std::env::var_os("MONARR_MYCELIUM_PROFILE_ID").is_some_and(|id| id != client.profile()) {
        return Err(Error::Denied);
    }
    let view = client.read(&endpoint, query).await.map_err(|e| match e {
        OwnerError::ReaderDenied | OwnerError::ScopeRequired | OwnerError::StoragePoolChanged => {
            Error::Denied
        }
        OwnerError::StaleCursor => Error::StaleCursor,
        OwnerError::InvalidRequest => Error::InvalidRequest,
        _ => Error::Unavailable,
    })?;
    serde_json::to_value(view).map_err(|_| Error::Unavailable)
}

async fn exchange(socket: &Path, req: &Value) -> Result<Value> {
    let uid = rustix::process::geteuid().as_raw();
    let dir = std::fs::symlink_metadata(socket.parent().context("missing service directory")?)?;
    let node = std::fs::symlink_metadata(socket)?;
    ensure!(
        dir.is_dir()
            && dir.mode() & 0o077 == 0
            && dir.uid() == uid
            && node.file_type().is_socket()
            && node.uid() == uid
            && node.mode() & 0o077 == 0,
        "expected private same-user socket"
    );
    let mut conn = UnixStream::connect(socket)
        .await
        .context("paired service unavailable")?;
    ensure!(conn.peer_cred()?.uid() == uid, "service owner mismatch");
    let mut bytes = serde_json::to_vec(req)?;
    bytes.push(b'\n');
    conn.write_all(&bytes).await?;
    let mut line = Vec::new();
    BufReader::new(conn.take(2 * 1024 * 1024))
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(line.last() == Some(&b'\n'), "truncated service response");
    let reply: Value = serde_json::from_slice(&line)?;
    if reply["ok"] != true {
        // Never echo arbitrary peer text, tokens or paths to the CLI.
        let reason = match reply["error"].as_str() {
            Some("mutation_in_progress" | "reservation_held") => {
                "transfer in progress, check ecosystem transfers before retrying"
            }
            Some("adoption_required") => {
                "matching file already present, verify and adopt it in place"
            }
            Some("storage_content_conflict") => {
                "transfer held to prevent a duplicate. Keep the existing seeds and review the file in shared storage"
            }
            Some("storage_protection_failed" | "season_protection_failed") => {
                "transfer held before writing. Check the original storage service, its version and journal. Keep existing seeds in place"
            }
            Some("storage_read_only") => "the paired pool only permits existing files",
            Some("storage_unavailable" | "storage_pool_changed" | "wrong_storage_pool") => {
                "check the original storage service and pool identity"
            }
            Some("peer_unavailable" | "no_configured_peer" | "peer_refused") => {
                "no authorized source available from the paired peer"
            }
            Some("unapproved_manifest" | "invalid_peer_request" | "manifest_changed") => {
                "verify the sender, binding ID and expected SHA-256"
            }
            Some("torrent_digest_mismatch") => "torrent changed, verify the tracker and preview again",
            Some("job_conflict") => "MonarrBT job name already belongs to a different registration",
            Some("job_held") => "MonarrBT job needs review before reuse",
            Some("single_private_tracker_required") => "expected a private torrent with one tracker and no web seeds",
            Some("invalid_torrent" | "torrent_unavailable") => "check the original private torrent on the MonarrBT host",
            Some("season_layout_changed") => "season files changed, preview the original season again",
            Some("v1_piece_mismatch" | "v2_piece_mismatch" | "file_digest_mismatch") =>
                "pack verification failed. Keep your original files and check the torrent edition",
            Some("binding_released") => "this local binding has been retired",
            _ => "paired service declined the operation",
        };
        anyhow::bail!("{reason}");
    }
    Ok(reply)
}

async fn probe(key: &str) -> Result<Value> {
    let socket = configured(key)?;
    let v = tokio::time::timeout(
        Duration::from_secs(3),
        exchange(&socket, &json!({"action":"status"})),
    )
    .await??;
    let service = if key == MYC { "myceliumd" } else { "monarrbt" };
    ensure!(
        v["version"] == 1 && v["service"] == service,
        "incompatible paired service"
    );
    if key == MYC {
        validate_mycelium(
            &v,
            std::env::var_os("MONARR_MYCELIUM_PROFILE_ID").as_deref(),
            std::env::var_os("MONARR_MYCELIUM_TLS_PEER_SHA256").as_deref(),
            std::env::var("MONARR_MYCELIUM_ISOLATED_PAIR").as_deref() == Ok("1"),
        )?;
    }
    Ok(v)
}

fn responder_only(v: &Value) -> bool {
    v["rescue_responder_configured"] == true && v["paired_ready"] == false
}

fn validate_mycelium(
    v: &Value,
    profile: Option<&OsStr>,
    peer: Option<&OsStr>,
    isolated: bool,
) -> Result<()> {
    if let Some(expected) = profile {
        ensure!(
            v["profile_id"].as_str().is_some_and(|id| expected == id),
            "Mycelium profile changed"
        );
    }
    if responder_only(v) {
        // A witness listener can answer rescue challenges without being a
        // file-transfer peer. Never downgrade a configured pair to this mode.
        ensure!(
            profile.is_some_and(|id| !id.is_empty())
                && peer.is_none()
                && !isolated
                && v["local_only"] == false
                && v["control_local_only"] == true
                && v["isolated_pair"] == false
                && v["paired_peer"] == false
                && v["peer_configured"] == false
                && v["local_receive_authorized"] == false
                && v["local_export_authorized"] == false
                && ["paired_listen", "tls_certificate_sha256", "tls_peer_sha256"]
                    .iter()
                    .all(|key| v.get(*key).is_some_and(Value::is_null)),
            "unexpected Mycelium responder or transfer peer"
        );
        ensure!(
            v["storage_ready"] == true && !pool_of(v)?.is_empty(),
            "Mycelium responder needs shared storage"
        );
        let auth = &v["capmail"];
        ensure!(
            auth["configured"] == true
                && auth["authenticated"] == true
                && auth["scopes"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|a| a == "reward")),
            "Mycelium responder needs active reward permission"
        );
    } else if v["local_only"] != true {
        let peer = peer
            .and_then(OsStr::to_str)
            .context("paired Mycelium needs an explicit peer pin")?;
        monarr_swarm_crypto::validate_hex32(peer, "peer pin")?;
        ensure!(
            profile.is_some()
                && v["control_local_only"] == true
                && v["paired_ready"] == true
                && v["tls_peer_sha256"] == peer,
            "Mycelium network peer changed"
        );
        if v["isolated_pair"] == true {
            ensure!(isolated, "isolated pair not enabled for this installation");
        } else {
            ensure!(
                v["capmail"]["authenticated"] == true,
                "Mycelium authentication expired"
            );
        }
    } else {
        ensure!(
            peer.is_none() && v["rescue_responder_configured"] != true,
            "expected a paired Mycelium profile"
        );
    }
    Ok(())
}

fn pool_of(status: &Value) -> Result<&str> {
    status["storage_pool_id"]
        .as_str()
        .context("missing paired storage identity")
}

async fn checked_storage(status: &Value) -> Result<Client> {
    let client = Client::new(configured(STORE)?);
    client.pin_pool(pool_of(status)?)?;
    client
        .health()
        .await
        .context("paired storage pool unavailable or changed")?;
    Ok(client)
}

// A paired tracker may be temporarily offline while its readers still
// serve. If it reports a persisted pool it must agree with the recipient.
async fn check_tracker_pool(expected: &str) -> Result<()> {
    if std::env::var_os(BT).is_none() {
        return Ok(());
    }
    let status = match probe(BT).await {
        Ok(status) => status,
        Err(err)
            if err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                )
            }) =>
        {
            return Ok(())
        }
        Err(err) => return Err(err.context("cannot verify MonarrBT identity")),
    };
    // A freshly installed, unbound tracker can have no pool while offline.
    // Missing fields in a response from an older service are not that case.
    let ready = status["storage_ready"]
        .as_bool()
        .context("missing MonarrBT storage status")?;
    let id = status
        .get("storage_pool_id")
        .context("missing MonarrBT storage identity")?;
    ensure!(
        id.as_str() == Some(expected)
            || (!ready && id.is_null() && status["jobs"].as_array().is_some_and(Vec::is_empty)),
        "MonarrBT storage pool changed"
    );
    Ok(())
}

async fn private(req: Value) -> Result<Value> {
    private_for(probe(MYC).await?, req).await
}

fn expected_transport(status: &Value, action: &str) -> Result<Option<Value>> {
    ensure!(action != "rewards", "use the dedicated rescue offer reader");
    if responder_only(status) {
        ensure!(
            matches!(action, "inspect" | "bind"),
            "Mycelium responder only supports local file bindings"
        );
        return Ok(Some(json!({"mode":"responder"})));
    }
    if !matches!(action, "season" | "receive" | "inspect" | "bind") {
        return Ok(None);
    }
    if matches!(action, "season" | "receive")
        && status["local_only"] != true
        && status["isolated_pair"] != true
    {
        ensure!(
            status["member_transport_version"] == 2 && status["local_receive_authorized"] == true,
            "Mycelium needs a current two-party transport approval"
        );
    }
    Ok(Some(bound_transport(status)))
}

fn bound_transport(status: &Value) -> Value {
    if responder_only(status) {
        json!({"mode":"responder"})
    } else if status["local_only"] == true {
        json!({"mode":"local"})
    } else {
        json!({"mode":"paired", "isolated":status["isolated_pair"],
            "local":status["tls_certificate_sha256"],"peer":status["tls_peer_sha256"]})
    }
}

async fn private_for(status: Value, req: Value) -> Result<Value> {
    ensure!(
        status["ready"] == true,
        "local Mycelium profile unavailable"
    );
    let signer = status["profile_id"]
        .as_str()
        .context("missing Mycelium identity")?;
    let action = req["action"].as_str().context("missing Mycelium action")?;
    let request = if let Some(transport) = expected_transport(&status, action)? {
        let pool = pool_of(&status)?;
        if responder_only(&status) || std::env::var_os(STORE).is_some() {
            checked_storage(&status).await?;
        }
        check_tracker_pool(pool).await?;
        json!({"expected_profile":signer, "expected_pool":pool, "expected_transport":transport, "request":req})
    } else {
        req
    };
    let reply = exchange(&configured(MYC)?, &request).await?;
    let verify = |b: &Value| {
        monarr_swarm_crypto::local_binding::verify(b, signer).context("invalid Mycelium receipt")
    };
    if let Some(b) = reply.get("binding") {
        verify(b)?;
    }
    for key in ["bindings", "local_matches"] {
        if let Some(rows) = reply.get(key) {
            for b in rows.as_array().context("invalid receipt list")? {
                verify(b)?;
            }
        }
    }
    Ok(reply)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// probe() has already validated the configured peer and profile pins. In
// particular, the otherwise optional local profile pin is mandatory here.
fn rescue_offer_request(
    status: &Value,
    profile: Option<&OsStr>,
    after: Option<&str>,
) -> Result<Value> {
    let signer = status["profile_id"]
        .as_str()
        .context("missing Mycelium identity")?;
    let auth = &status["capmail"];
    ensure!(
        !signer.is_empty()
            && profile == Some(OsStr::new(signer))
            && status["ready"] == true
            && status["control_local_only"] == true
            && status["storage_ready"] == true
            && status["isolated_pair"] == false
            && (responder_only(status)
                || status["local_only"] == true
                || status["paired_ready"] == true)
            && auth["configured"] == true
            && auth["authenticated"] == true
            && auth["scopes"]
                .as_array()
                .is_some_and(|s| s.iter().any(|a| a == "reward")),
        "rescue offers require a pinned Mycelium profile with active reward permission"
    );
    ensure!(
        after.is_none_or(|id| lower_hex(id, 32)),
        "invalid rescue offer cursor"
    );
    Ok(json!({
        "expected_profile":signer, "expected_pool":pool_of(status)?,
        "expected_transport":bound_transport(status),
        "request":{"action":"rewards", "command":{"operation":"offers", "after":after}}
    }))
}

// This projection deliberately has no signatures, account keys, confirmation
// tokens or file paths. Never forward a raw reward reply or serde diagnostics.
#[derive(Deserialize, Serialize)]
struct OfferTerms {
    id: String,
    edition_id: String,
    info_hash_v1: String,
    size_bytes: u64,
    files: u32,
    file_index: Option<u32>,
    verified_at_acceptance: u32,
    qualified_at: i64,
    latest_qualification: i64,
    valid_until: i64,
    term_end: i64,
    rate_mbp_per_hour: i64,
    maximum_mbp: i64,
    limited: bool,
    batch: bool,
}

fn rescue_offer_page(reply: &Value, after: Option<&str>, now: i64) -> Result<Value> {
    const INVALID: &str = "invalid Mycelium rescue offer page";
    let read_only =
        |v: &Value| v["ok"] == true && v["posted"] == false && v["transfer_started"] == false;
    let rows = reply["offers"].as_array().context(INVALID)?;
    ensure!(read_only(reply) && rows.len() <= 20, INVALID);
    let mut last = after.unwrap_or_default().to_owned();
    let mut offers = Vec::with_capacity(rows.len());
    for row in rows {
        ensure!(
            read_only(row)
                && row["replayed"] == false
                && row["expired"] == false
                && row["committed"] == false
                && row.get("committed_at").is_some_and(Value::is_null)
                && row["term_ended"] == false
                && row["offer"].get("file_index").is_some(),
            INVALID
        );
        let accepted = row["accepted"].as_bool().context(INVALID)?;
        let q: OfferTerms = serde_json::from_value(row["offer"].clone())
            .ok()
            .context(INVALID)?;
        ensure!(
            lower_hex(&q.id, 32)
                && q.id > last
                && lower_hex(&q.edition_id, 64)
                && lower_hex(&q.info_hash_v1, 40)
                && q.files > 0
                && q.file_index.is_none_or(|i| i < q.files)
                && q.size_bytes > 0
                && q.verified_at_acceptance < 5
                && q.qualified_at > 0
                && q.qualified_at <= q.latest_qualification
                && q.latest_qualification < q.term_end
                && now < q.valid_until.min(q.term_end)
                && q.rate_mbp_per_hour > 0
                && q.maximum_mbp > 0,
            INVALID
        );
        last.clone_from(&q.id);
        offers.push(
            json!({"ok":true,"offer":q,"accepted":accepted,"expired":false,
            "committed":false,"committed_at":null,"replayed":false,"term_ended":false,
            "posted":false,"transfer_started":false}),
        );
    }
    let next = reply.get("next").context(INVALID)?;
    ensure!(
        next.is_null() || (!offers.is_empty() && next.as_str() == Some(last.as_str())),
        INVALID
    );
    Ok(json!({"ok":true,"offers":offers,"next":next,"posted":false,"transfer_started":false}))
}

async fn rescue_offers(after: Option<&str>) -> Result<Value> {
    let status = probe(MYC).await?;
    let request = rescue_offer_request(
        &status,
        std::env::var_os("MONARR_MYCELIUM_PROFILE_ID").as_deref(),
        after,
    )?;
    checked_storage(&status).await?;
    check_tracker_pool(pool_of(&status)?).await?;
    let reply = exchange(&configured(MYC)?, &request).await?;
    rescue_offer_page(&reply, after, Utc::now().timestamp())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 240
        && !name.starts_with('.')
        && name.trim() == name
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

fn slot(path: &Path) -> String {
    hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        path.as_os_str().as_encoded_bytes(),
    ))
}

impl MonarrRuntime {
    // Temporarily fencing the legacy backend does not opt this process
    // into an independent profile. Changing owners requires a restart.
    pub(crate) fn embedded_owner(&self, cfg: &monarr_core::MonarrConfig) -> bool {
        #[cfg(feature = "swarm")]
        if self.swarm.config().enabled {
            return true;
        }
        cfg.modules.swarm
    }
}

pub async fn handle(rt: &MonarrRuntime, action: Action) -> Result<Value> {
    // Do not select an owner halfway through cutover or rollback, or let a
    // transition start after checking which owner was selected.
    let _transition = matches!(
        action,
        Action::Readiness | Action::Releases { .. } | Action::SignedFollow(_)
    )
    .then(|| rt.try_acquire_transition_read_gate("mycelium_client"))
    .transpose()?;
    let cfg = rt.config.read().await;
    let embedded = rt.embedded_owner(&cfg);
    let locked = cfg.general.lock_runtime_mutations;
    drop(cfg);
    if matches!(action, Action::Status) {
        let (bt, myc, storage) = tokio::join!(
            probe(BT),
            async {
                if embedded {
                    None
                } else {
                    probe(MYC).await.ok()
                }
            },
            async { Client::new(configured(STORE).ok()?).health().await.ok() },
        );
        // Report service availability separately from whether the configured
        // peers can safely operate on one storage pool. Unknown stays null.
        let shared_pool = storage.as_ref().and_then(|store| {
            let peers = [(MYC, myc.as_ref()), (BT, bt.as_ref().ok())];
            let mut agreed = None;
            let mut missing = false;
            for (key, status) in peers {
                if std::env::var_os(key).is_none() {
                    continue;
                }
                match status.and_then(|s| s["storage_pool_id"].as_str()) {
                    Some(id) if id != store.pool_id => return Some(false),
                    Some(_) => agreed = Some(true),
                    None => missing = true,
                }
            }
            if missing {
                None
            } else {
                agreed
            }
        });
        return Ok(
            json!({"ok":true,"service":"monarr","version":1,"ready":true,"shared_pool":shared_pool,
            "storage_ready":storage.is_some(),"monarrbt_ready":bt.is_ok(),
            "mycelium_ready":myc.is_some_and(|s|s["ready"] == true),
            "embedded_swarm":embedded,"mutations_locked":locked}),
        );
    }
    if matches!(action, Action::Jobs) {
        return probe(BT).await;
    }
    if !matches!(action, Action::Library { .. }) {
        ensure!(
            !embedded,
            "disable the embedded swarm before connecting an independent profile"
        );
    }
    match action {
        Action::Status | Action::Jobs => unreachable!(),
        Action::Readiness => reader(mycelium_api::Query::GetReadiness {}).await,
        Action::Follow(_) => anyhow::bail!("operator proof required"),
        Action::SignedFollow(proof) => {
            let socket = configured(FOLLOW_SOCKET)?;
            let _settings = if matches!(
                proof.body.command,
                mycelium_api::follow::Command::CommitAction { .. }
            ) {
                let settings = rt.config_patch_lock.lock().await;
                rt.ensure_mutations_allowed("mycelium_follow").await?;
                Some(settings)
            } else {
                None
            };
            Ok(serde_json::to_value(
                installation()?.follow(&socket, *proof).await?,
            )?)
        }
        Action::Releases {
            query,
            limit,
            after,
        } => {
            reader(mycelium_api::Query::ListReleases {
                query,
                limit,
                after,
            })
            .await
        }
        Action::Bindings { after } => private(json!({"action":"bindings","after":after})).await,
        Action::Transfers { after } => private(json!({"action":"transfers","after":after})).await,
        Action::Catalog { query } => private(json!({"action":"catalog","query":query})).await,
        Action::RescueOffers { after } => rescue_offers(after.as_deref()).await,
        Action::Season {
            files,
            max_blocks,
            execute,
        } => {
            ensure!(!execute || !locked, "runtime mutations locked");
            let files = pack::season_files(&files)?;
            private(
                json!({"action":"season","files":files,"max_blocks":max_blocks,"execute":execute}),
            )
            .await
        }
        Action::SeasonPack(options) => options.run(locked).await,
        Action::Receive {
            id,
            sha256,
            max_blocks,
            execute,
        } => {
            ensure!(
                sha256.len() == 64
                    && sha256
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "invalid SHA-256"
            );
            if !execute {
                let mut preview = private(json!({"action":"season",
                    "files":[{"id":id,"sha256":sha256}],"execute":false}))
                .await?;
                preview["mutations_locked"] = json!(locked);
                return Ok(preview);
            }
            ensure!(!locked, "runtime mutations locked");
            private(json!({"action":"receive","id":id,"sha256":sha256,"max_blocks":max_blocks}))
                .await
        }
        Action::Library { ref file_id } | Action::Offer { ref file_id, .. } => {
            let (file, rev) = rt
                .db
                .verified_media_file_revision(file_id)
                .await?
                .context("no verified library file")?;
            rt.storage.ensure_public_paths(&[&file.path]).await?;
            let digest = rev.sha256();
            if let Action::Offer { execute, .. } = action {
                let root = configured(LIBRARY)?.canonicalize()?;
                ensure!(file.path.starts_with(&root), "file outside paired library");
                let s = probe(MYC).await?;
                ensure!(
                    s["ready"] == true && s["storage_ready"] == true,
                    "paired profile cannot accept files"
                );
                let storage = checked_storage(&s).await?;
                check_tracker_pool(pool_of(&s)?).await?;
                if !execute {
                    return Ok(json!({"ok":true,"file_id":file_id,"size":file.size_bytes,
                        "sha256":digest,"preview":true,"mutations_locked":locked}));
                }
                ensure!(!locked, "runtime mutations locked");
                let owner = format!("monarr:library:{}", slot(&file.path));
                let obj = storage.adopt(&owner, &file.path).await?;
                ensure!(
                    obj.sha256 == digest && obj.device == file.dev && obj.inode == file.ino,
                    "library identity changed"
                );
                // Keep the identity approved before adoption even if the
                // service at the configured socket changed during the read.
                return private_for(
                    s,
                    json!({"action":"bind","object_id":obj.object_id,"sha256":digest}),
                )
                .await;
            }
            Ok(
                json!({"ok":true,"file_id":file_id,"size":file.size_bytes,"sha256":digest,
                "device":file.dev,"inode":file.ino,"verified":true,"preview":false}),
            )
        }
        Action::Import {
            id,
            name,
            title,
            kind,
            execute,
        } => {
            ensure!(
                valid_name(&name)
                    && !title.trim().is_empty()
                    && title.len() <= 512
                    && !title.chars().any(char::is_control),
                "invalid library name or title"
            );
            let root = configured(LIBRARY)?;
            ensure!(
                std::fs::symlink_metadata(&root)?.is_dir(),
                "expected a library directory"
            );
            let root = root.canonicalize()?;
            let path = root.join(name);
            rt.storage.ensure_public_paths(&[&path]).await?;
            let reply = private(json!({"action":"inspect","id":id})).await?;
            let b = &reply["binding"];
            ensure!(
                b["id"] == id && b["verified"] == true && b["local_only"] == true,
                "unverified binding"
            );
            let object_id = b["object_id"]
                .as_str()
                .context("missing storage identity")?;
            let digest = b["sha256"].as_str().context("missing digest")?;
            let storage = checked_storage(&reply).await?;
            let key = slot(&path);
            let obj = storage
                .lookup_content(
                    b["size"].as_u64().context("missing size")?,
                    b["pieces_root"].as_str().context("missing content root")?,
                    digest,
                )
                .await?;
            ensure!(
                obj.object_id == object_id,
                "different storage pool or content identity"
            );
            rt.storage
                .ensure_public_mapping(&[&path], Some((obj.device, obj.inode)))
                .await?;
            let exists = match std::fs::symlink_metadata(&path) {
                Ok(m) => {
                    ensure!(
                        m.is_file()
                            && m.dev() == obj.device
                            && m.ino() == obj.inode
                            && m.len() == obj.size,
                        "destination occupied"
                    );
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            let now = Utc::now();
            let item = CatalogItem {
                id: format!("item-{key}"),
                title,
                kind: match kind {
                    Kind::Movie => MediaKind::Movie,
                    Kind::Tv => MediaKind::Tv,
                },
                monitored: false,
                year: None,
                external_id: None,
                quality_profile: "default".into(),
                root_path: root,
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            };
            let file = MediaFileEntry {
                id: format!("linked-{key}"),
                catalog_item_id: item.id.clone(),
                path: path.clone(),
                size_bytes: obj.size,
                dev: obj.device,
                ino: obj.inode,
                quality_label: "Unknown".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            };
            let replay = rt.db.preflight_verified_link(&item, &file, digest).await?;
            if !execute {
                return Ok(
                    json!({"ok":true,"preview":true,"method":"hardlink","file_id":file.id,
                    "destination_exists":exists,"registered":replay,"size":obj.size,"mutations_locked":locked}),
                );
            }
            ensure!(!locked, "runtime mutations locked");
            // Interrupted operations keep the same broker slot and immutable source.
            let linked = storage
                .link_if(&format!("monarr:library:{key}"), object_id, digest, &path)
                .await?;
            let meta = std::fs::symlink_metadata(&path)?;
            ensure!(
                meta.is_file()
                    && meta.dev() == obj.device
                    && meta.ino() == obj.inode
                    && meta.len() == obj.size
                    && linked.object_id == obj.object_id
                    && linked.sha256 == digest,
                "storage link changed"
            );
            rt.storage.ensure_public_paths(&[&path]).await?;
            let created = rt.db.register_verified_link(&item, &file, digest).await?;
            Ok(
                json!({"ok":true,"file_id":file.id,"created":created,"method":"hardlink",
                "device":obj.device,"inode":obj.inode,"size":obj.size,"sha256":obj.sha256}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "swarm")]
    #[tokio::test]
    async fn embedded_owner_routes_privately_and_refuses_a_second_profile() {
        use monarr_core::{ModuleId, TransferBackendKind};

        let dir = tempfile::tempdir().unwrap();
        let mut config = monarr_core::MonarrConfig::default();
        config.general.data_dir = dir.path().to_owned();
        config.general.db_path = Some(dir.path().join("monarr.db"));
        config.modules.swarm = true;
        config.modules.bt_external = false;
        let runtime = MonarrRuntime::build(config).await.unwrap();
        let owners = || {
            runtime
                .transfers
                .backends_for_kind(TransferBackendKind::MonarrSwarm)
        };
        let follow = || {
            Action::SignedFollow(Box::new(mycelium_api::Signed {
                body: mycelium_api::follow::Authorization {
                    grant_digest: String::new(),
                    nonce: mycelium_api::nonce(),
                    expires_at: 0,
                    command: mycelium_api::follow::Command::GetSnapshot {},
                },
                signature: String::new(),
            }))
        };
        assert_eq!(owners().await.len(), 1);
        for action in [
            Action::Readiness,
            follow(),
            Action::Releases {
                query: String::new(),
                limit: 1,
                after: None,
            },
        ] {
            let error = handle(&runtime, action).await.unwrap_err();
            assert!(error.to_string().contains("disable the embedded swarm"));
        }
        runtime
            .apply_module_toggle(ModuleId::Swarm, false)
            .await
            .unwrap();
        assert!(owners().await.is_empty());
        let denied = handle(&runtime, follow()).await.unwrap_err();
        assert!(denied.to_string().contains("disable the embedded swarm"));
        {
            let _cutover = runtime.try_acquire_transition_write_gate("test").unwrap();
            for action in [Action::Readiness, follow()] {
                let denied = handle(&runtime, action).await.unwrap_err();
                assert!(denied.to_string().contains("transition cutover"));
            }
        }
        runtime
            .apply_module_toggle(ModuleId::Swarm, true)
            .await
            .unwrap();
        assert_eq!(owners().await.len(), 1);
        runtime.shutdown(Duration::from_secs(5)).await;
    }

    #[test]
    fn responder_requires_profile_storage_and_reward_access_without_a_peer() {
        let profile = Some(OsStr::new("signer"));
        let peer = "12".repeat(32);
        let pin = Some(OsStr::new(&peer));
        let responder = json!({
            "profile_id":"signer", "rescue_responder_configured":true, "ready":true,
            "control_local_only":true, "local_only":false,
            "storage_ready":true, "storage_pool_id":"ab".repeat(16),
            "peer_configured":false, "paired_ready":false, "isolated_pair":false,
            "paired_peer":false, "paired_listen":null, "tls_certificate_sha256":null,
            "tls_peer_sha256":null, "local_receive_authorized":false,
            "local_export_authorized":false,
            "capmail":{"configured":true,"authenticated":true,"scopes":["reward"]}
        });
        validate_mycelium(&responder, profile, None, false).unwrap();
        let request = rescue_offer_request(&responder, profile, None).unwrap();
        assert_eq!(request["expected_transport"], json!({"mode":"responder"}));
        assert_eq!(request["expected_profile"], "signer");
        assert_eq!(request["expected_pool"], responder["storage_pool_id"]);
        assert_eq!(
            request["request"],
            json!({"action":"rewards",
            "command":{"operation":"offers","after":null}})
        );
        assert!(rescue_offer_request(&responder, None, None).is_err());
        assert!(rescue_offer_request(&responder, profile, Some("bad")).is_err());
        assert!(rescue_offer_request(&responder, pin, None).is_err());
        assert!(validate_mycelium(&responder, None, None, false).is_err());
        assert!(validate_mycelium(&responder, profile, pin, false).is_err());
        assert!(validate_mycelium(&responder, profile, None, true).is_err());
        for (path, value) in [
            ("/profile_id", json!("changed")),
            ("/storage_pool_id", Value::Null),
            ("/storage_ready", json!(false)),
            ("/capmail/authenticated", json!(false)),
            ("/capmail/scopes", json!(["receive", "export"])),
            ("/control_local_only", json!(false)),
            ("/local_only", json!(true)),
            ("/rescue_responder_configured", json!(false)),
            ("/paired_ready", json!(true)),
            ("/peer_configured", json!(true)),
            ("/tls_peer_sha256", json!(peer)),
            ("/paired_listen", json!("127.0.0.1:1234")),
            ("/local_receive_authorized", json!(true)),
        ] {
            let mut changed = responder.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(
                validate_mycelium(&changed, profile, None, false).is_err(),
                "{path}"
            );
        }
        for action in ["bind", "inspect"] {
            assert_eq!(
                expected_transport(&responder, action).unwrap(),
                Some(json!({"mode":"responder"}))
            );
        }
        for action in [
            "receive",
            "season",
            "bindings",
            "transfers",
            "catalog",
            "rewards",
        ] {
            assert!(expected_transport(&responder, action).is_err());
        }
        // A responder with a real transfer pair still uses the two TLS pins.
        let mut paired = responder;
        paired["paired_ready"] = json!(true);
        paired["tls_peer_sha256"] = json!(peer);
        paired["tls_certificate_sha256"] = json!("34".repeat(32));
        validate_mycelium(&paired, profile, pin, false).unwrap();
        assert!(validate_mycelium(&paired, profile, None, false).is_err());
        assert_eq!(
            expected_transport(&paired, "inspect").unwrap().unwrap()["mode"],
            "paired"
        );
        assert!(expected_transport(&paired, "receive").is_err());
        let after = "1".repeat(32);
        let list = rescue_offer_request(&paired, profile, Some(&after)).unwrap();
        assert_eq!(list["expected_transport"]["mode"], "paired");
        assert_eq!(list["expected_transport"]["peer"], peer);
        assert_eq!(list["request"]["command"]["after"], after);
        for (path, value) in [
            ("/storage_ready", json!(false)),
            ("/isolated_pair", json!(true)),
            ("/capmail/authenticated", json!(false)),
            ("/capmail/scopes", json!(["receive", "export"])),
        ] {
            let mut changed = paired.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(rescue_offer_request(&changed, profile, None).is_err());
        }
    }

    #[test]
    fn rescue_offers_project_current_sorted_terms_without_private_fields() {
        let id = "a".repeat(32);
        let row = json!({
            "ok":true,"accepted":false,"expired":false,"committed":false,"replayed":false,
            "committed_at":null,"term_ended":false,"posted":false,"transfer_started":false,
            "offer":{"id":id,"edition_id":"b".repeat(64),"info_hash_v1":"2".repeat(40),
                "size_bytes":87000,"files":3,"file_index":1,"verified_at_acceptance":2,
                "qualified_at":120,"latest_qualification":200,"valid_until":150,"term_end":300,
                "rate_mbp_per_hour":24,"maximum_mbp":1,"limited":true,"batch":true}
        });
        let page =
            json!({"ok":true,"offers":[row],"next":id,"posted":false,"transfer_started":false});
        let mut extra = page.clone();
        extra["private_token"] = json!("secret");
        extra["offers"][0]["member_id"] = json!("private");
        extra["offers"][0]["offer"]["confirmation_sha256"] = json!("f".repeat(64));
        assert_eq!(rescue_offer_page(&extra, None, 100).unwrap(), page);
        assert!(rescue_offer_page(&page, Some(&id), 100).is_err());
        assert!(rescue_offer_page(&page, None, 150).is_err());
        let mut duplicate = page.clone();
        duplicate["offers"].as_array_mut().unwrap().push(row);
        assert!(rescue_offer_page(&duplicate, None, 100).is_err());
        for (path, value) in [
            ("/next", json!("b".repeat(32))),
            ("/posted", json!(true)),
            ("/offers/0/transfer_started", json!(true)),
            ("/offers/0/expired", json!(true)),
            ("/offers/0/committed", json!(true)),
            ("/offers/0/committed_at", json!(10)),
            ("/offers/0/offer/file_index", json!(3)),
            ("/offers/0/offer/verified_at_acceptance", json!(5)),
            (
                "/offers/0/offer/edition_id",
                json!("unexpected private data"),
            ),
            ("/offers/0/offer/id", json!("unexpected private data")),
            ("/offers/0/offer/maximum_mbp", json!(0)),
            ("/offers/0/offer/batch", json!("unexpected private data")),
        ] {
            let mut invalid = page.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            let error = rescue_offer_page(&invalid, None, 100).unwrap_err();
            assert_eq!(
                error.to_string(),
                "invalid Mycelium rescue offer page",
                "{path}"
            );
        }
    }

    #[test]
    fn one_library_filename_only() {
        assert!(valid_name("Winter Survey (2026).mkv"));
        for bad in [
            "",
            ".",
            "..",
            ".env",
            "a/b",
            "/b",
            "a\\b",
            "name:stream",
            "x\ny",
            "a ",
            "../a",
        ] {
            assert!(!valid_name(bad));
        }
    }
}
