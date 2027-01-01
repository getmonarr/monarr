//! Explicit private, complete-file TCP sessions. Never route on infohash alone.
//! Each job owns a dedicated socket, tracker connection, allowlist and counters.
use crate::{
    registry::{Registry, Restart},
    service::{peer, Identity},
    verified::Job,
    Result,
};
use monarr_bt::{
    config::{BtNativeConfig, EncryptionMode},
    net_guard::{validate_peer_addr, validate_resolved_tracker_addrs, validate_tracker_url},
    policy::{check_tracker_url_policy, compiled_wire_user_agent},
    tracker::{
        announce_seed_with_policy, generate_session_key, AnnounceEvent, AnnounceOutcome,
        AnnounceParams, AnnounceResponse, TrackerRetryDirective,
    },
};
use reqwest::{redirect, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::{lookup_host, TcpListener, TcpSocket, TcpStream},
    sync::{watch, Mutex, OnceCell, Semaphore},
    task::{JoinHandle, JoinSet},
    time::{sleep_until, timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

const MAX_JOBS: usize = 32;
const MAX_PEERS: usize = 16;
const DEADLINE: Duration = Duration::from_secs(6);
// A started or periodic GET may still be outstanding when shutdown begins.
// Its result can require one final stopped GET and a journal update.
pub(super) const SHUTDOWN_GRACE: Duration = Duration::from_secs(2 * DEADLINE.as_secs() + 3);
const POLICY: &str = "tracker_not_authorized";
const UNAVAILABLE: &str = "tracker_unavailable";
const BACKOFF: &str = "tracker_backoff";
const INVALID_LISTENER: &str = "invalid_listener";

fn approved_url(raw: &str, fixture: bool) -> Result<Url> {
    if raw.len() > 4096
        || raw.trim() != raw
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(POLICY);
    }
    let url = validate_tracker_url(raw, !fixture).map_err(|_| POLICY)?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(POLICY);
    }
    if fixture {
        if url.scheme() != "http"
            || url.port().unwrap_or(0) < 1024
            || !matches!(url.host(),Some(Host::Ipv4(ip)) if ip==std::net::Ipv4Addr::LOCALHOST)
        {
            return Err(POLICY);
        }
    } else if url.scheme() != "https" {
        return Err(POLICY);
    }
    check_tracker_url_policy(url.as_str(), &BtNativeConfig::default()).map_err(|_| POLICY)?;
    Ok(url)
}

fn origin(raw: &str, fixture: bool) -> Result<String> {
    let url = approved_url(raw, fixture)?;
    if url.path() != "/" || url.query().is_some() {
        return Err(POLICY);
    }
    Ok(url.origin().ascii_serialization())
}

fn tracker_url(job: &Job, approved: &str, fixture: bool) -> Result<Url> {
    if monarr_bt::PUBLIC_DISCOVERY_COMPILED || !job.meta.is_private {
        return Err(POLICY);
    }
    let urls = job.meta.all_announce_urls();
    let [raw] = urls.as_slice() else {
        return Err(POLICY);
    };
    let url = approved_url(raw, fixture)?;
    if url.origin().ascii_serialization() != approved {
        return Err(POLICY);
    }
    // Preserve passkeys, while preventing metainfo from supplying counters,
    // a second routing identity, or an alternate IP on the member's behalf.
    for (name, _) in url.query_pairs() {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "info_hash"
                | "peer_id"
                | "port"
                | "uploaded"
                | "downloaded"
                | "left"
                | "corrupt"
                | "compact"
                | "no_peer_id"
                | "numwant"
                | "key"
                | "trackerid"
                | "event"
                | "ip"
                | "ipv4"
                | "ipv6"
                | "supportcrypto"
                | "requirecrypto"
        ) {
            return Err(POLICY);
        }
    }
    Ok(url)
}

fn announce_client_builder(bind: IpAddr) -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .local_address(bind)
        .user_agent(compiled_wire_user_agent())
        .timeout(DEADLINE)
}

async fn client(url: &Url, bind: IpAddr, fixture: bool) -> Result<Client> {
    // Resolve once, validate the transport destinations and pin this session to
    // them. No secondary DNS lookup, redirects or ambient proxy credentials.
    let mut builder = announce_client_builder(bind);
    if let Some(Host::Domain(host)) = url.host() {
        let port = url.port_or_known_default().ok_or(POLICY)?;
        let addrs: Vec<_> = timeout(DEADLINE, lookup_host((host, port)))
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?
            .filter(|addr| addr.is_ipv4() == bind.is_ipv4())
            .collect();
        let checked = validate_resolved_tracker_addrs(&addrs, !fixture).map_err(|_| POLICY)?;
        if checked.is_empty() || checked.len() != addrs.len() {
            return Err(POLICY);
        }
        builder = builder.resolve_to_addrs(host, &checked);
    }
    builder.build().map_err(|_| UNAVAILABLE)
}

struct Tracker {
    client: Client,
    route: [u8; 32],
    params: AnnounceParams,
    fixture: bool,
    state: Arc<State>,
    pause: Option<u64>,
}

impl Tracker {
    // Same equivalence as in the live route reservation. Neither a renamed
    // job nor a new credential for the same route shortens a requested wait.
    fn route(url: &Url, info: [u8; 20]) -> [u8; 32] {
        Sha256::new()
            .chain_update(url.origin().ascii_serialization())
            .chain_update(info)
            .finalize()
            .into()
    }

    fn new(
        client: Client,
        url: &Url,
        info: [u8; 20],
        port: u16,
        fixture: bool,
        cache: Arc<Semaphore>,
    ) -> Result<Self> {
        let state = Arc::new(State {
            identity: Identity::new(Some(cache))?,
            port,
            announces: AtomicU64::new(0),
            allowed: AtomicUsize::new(0),
            serving: AtomicBool::new(false),
        });
        let params = AnnounceParams {
            announce_url: url.to_string(),
            info_hash: info,
            peer_id: state.identity.id,
            port,
            key: Some(generate_session_key()),
            is_private: true,
            left: 0,
            downloaded: 0,
            encryption_mode: EncryptionMode::Disabled,
            ..Default::default()
        };
        Ok(Self {
            client,
            route: Self::route(url, info),
            params,
            fixture,
            state,
            pause: None,
        })
    }

    async fn stop(&mut self, registry: &Registry, name: &str) -> bool {
        let result = self.announce(AnnounceEvent::Stopped).await;
        if matches!(result, Err("tracker_declined")) && registry.forget(name).await.is_err() {
            eprintln!("monarrbt: restart_revocation_failed");
        }
        if let Some(wait) = self.pause {
            if registry
                .defer_tracker(name, &self.route, wait)
                .await
                .is_err()
            {
                eprintln!("monarrbt: tracker_wait_unavailable");
            }
        }
        result.is_ok()
    }

    async fn announce(&mut self, event: AnnounceEvent) -> Result<AnnounceResponse> {
        self.pause = None;
        self.params.event = event;
        self.params.numwant = if event == AnnounceEvent::Stopped {
            0
        } else {
            50
        };
        self.params.uploaded = self.state.identity.uploaded.load(Ordering::Relaxed);
        let outcome = timeout(
            DEADLINE,
            announce_seed_with_policy(
                &self.client,
                &self.params,
                &BtNativeConfig::default(),
                DEADLINE,
                !self.fixture,
                None,
                None,
                compiled_wire_user_agent(),
            ),
        )
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)?;
        let reply = match outcome {
            AnnounceOutcome::Ok(reply) => reply,
            AnnounceOutcome::Failure(failure) => {
                // Only a rate limit, service outage or explicit BEP 31
                // instruction permits retry. Never reinterpret a refusal,
                // redirect or authorization error as a temporary outage.
                let retry = match (failure.http_status, failure.retry) {
                    (Some(429 | 503 | 200..=299), TrackerRetryDirective::AfterSecs(sec)) => {
                        Some(sec)
                    }
                    (Some(429 | 503), TrackerRetryDirective::Backoff) => {
                        Some(if self.fixture { 1 } else { 60 })
                    }
                    _ => None,
                };
                // The strict parser classified the original reason before redaction.
                if retry.is_some() {
                    self.pause = retry;
                    return Err(BACKOFF);
                }
                return Err("tracker_declined");
            }
        };
        if let Some(id) = &reply.tracker_id {
            if id.len() > 512 {
                return Err("invalid_tracker_reply");
            }
            self.params.tracker_id = Some(id.clone());
        }
        self.state.announces.fetch_add(1, Ordering::Relaxed);
        Ok(reply)
    }
}

struct State {
    identity: Identity,
    port: u16,
    announces: AtomicU64,
    allowed: AtomicUsize,
    serving: AtomicBool,
}

impl State {
    fn summary(&self, name: &str, resume_on_restart: bool) -> Value {
        json!({"job":name,"port":self.port,"announces":self.announces.load(Ordering::Relaxed),
            "serving":self.serving.load(Ordering::Acquire),
            "resume_on_restart":resume_on_restart,
            "authorized_endpoints":self.allowed.load(Ordering::Relaxed),
            "uploaded":self.identity.uploaded.load(Ordering::Relaxed)})
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seed {
    pub job: String,
    pub tracker: String,
    pub listen: SocketAddr,
    #[serde(default)]
    pub resume_on_restart: bool,
}

struct Session {
    origin: String,
    info: [u8; 20],
    listen: SocketAddr,
    state: Arc<State>,
    cancel: CancellationToken,
    // Keep the route reserved until the stopped event finishes.
    worker: Option<JoinHandle<bool>>,
}

struct Pending {
    origin: String,
    info: [u8; 20],
    remember: bool,
    cancel: CancellationToken,
}

// A tracker wait can last hours. Check the live pins again before claiming
// completeness, one reader permit at a time so other seeds can still serve.
async fn verify_pieces(job: &Job, readers: &Semaphore) -> Result<()> {
    for i in 0..job.meta.total_piece_count() {
        let live = job.active.read().await;
        if !*live {
            return Err("detached");
        }
        let _slot = readers.acquire().await.map_err(|_| "unavailable")?;
        job.piece(i as u32).await?;
    }
    Ok(())
}

pub struct Network {
    origins: BTreeSet<String>,
    fixture: bool,
    sessions: Mutex<BTreeMap<String, Session>>,
    // Keep cancellation independent from piece verification, which can run
    // for minutes on large packs. Unseed must also withdraw a pending start.
    pending: Mutex<BTreeMap<String, Pending>>,
    waiting_for_storage: Mutex<BTreeMap<String, CancellationToken>>,
    // Reserve a name under the session gate, then release the gate before
    // waiting on registry topology, existing readers or the storage broker.
    detaching: Mutex<BTreeSet<String>>,
    resume_failures: Mutex<BTreeMap<String, &'static str>>,
    shutdown: CancellationToken,
    cache: Arc<Semaphore>,
}

impl Network {
    pub fn new(origins: Vec<String>, fixture: bool) -> Result<Self> {
        let origins = origins
            .iter()
            .map(|s| origin(s, fixture))
            .collect::<Result<_>>()?;
        Ok(Self {
            origins,
            fixture,
            sessions: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            waiting_for_storage: Mutex::default(),
            detaching: Mutex::new(BTreeSet::new()),
            resume_failures: Mutex::new(BTreeMap::new()),
            shutdown: CancellationToken::new(),
            cache: Arc::new(Semaphore::new(64 * 1024 * 1024)),
        })
    }

    pub async fn status(&self, registry: &Registry, resume_seeding: bool) -> Result<Value> {
        let mut value = registry.status().await;
        let sessions = self.sessions.lock().await;
        value["resume_seeding"] = json!(resume_seeding);
        let grants = registry
            .restarts()
            .await?
            .into_iter()
            .map(|g| g.job)
            .collect::<BTreeSet<_>>();
        value["resume_jobs"] = json!(grants);
        value["tracker_retry_at"] = json!(registry.tracker_waits().await?);
        value["resume_failures"] = json!(*self.resume_failures.lock().await);
        value["waiting_for_storage"] = json!(self
            .waiting_for_storage
            .lock()
            .await
            .keys()
            .collect::<Vec<_>>());
        let active = sessions
            .iter()
            .map(|(name, s)| s.state.summary(name, grants.contains(name)))
            .collect::<Vec<_>>();
        value["network_announces"] = json!(sessions
            .values()
            .any(|s| s.worker.as_ref().is_none_or(|w| !w.is_finished())));
        value["pending_jobs"] = json!(self.pending.lock().await.keys().collect::<Vec<_>>());
        value["detaching_jobs"] = json!(*self.detaching.lock().await);
        value["sessions"] = Value::Array(active);
        Ok(value)
    }

    // Only a missing socket on the very first probe gets a deferred start.
    // A single shared probe serves the entire boot cohort. Do not retry
    // protocol errors, receipt failures, tracker refusals or a changed pool.
    async fn recover_storage(
        &self,
        registry: &Registry,
        grant: &Restart,
        ready: &OnceCell<Result<()>>,
    ) -> Result<()> {
        let Some(error) = registry.boot_error else {
            return Ok(());
        };
        if !self.origins.contains(&origin(&grant.origin, self.fixture)?) {
            return Err(POLICY);
        }
        registry.check_saved(grant).await?;
        if error != "storage_unavailable" {
            return Err(error);
        }
        let cancel = self.shutdown.child_token();
        {
            let sessions = self.sessions.lock().await;
            if sessions.contains_key(&grant.job)
                || self.pending.lock().await.contains_key(&grant.job)
            {
                return Err("session_pending");
            }
            if !registry.restarts().await?.contains(grant) || cancel.is_cancelled() {
                return Err("activation_cancelled");
            }
            self.waiting_for_storage
                .lock()
                .await
                .insert(grant.job.clone(), cancel.clone());
            self.resume_failures
                .lock()
                .await
                .insert(grant.job.clone(), error);
        }
        let recover = async {
            (*ready
                .get_or_init(|| async {
                    let mut delay = Duration::from_millis(250);
                    loop {
                        tokio::time::sleep(delay).await;
                        match registry.probe_pool().await {
                            Ok(_) => return Ok(()),
                            Err("storage_unavailable") => {
                                delay = (delay * 2).min(Duration::from_secs(5))
                            }
                            Err(other) => return Err(other),
                        }
                    }
                })
                .await)?;
            registry.restore_saved(grant).await
        };
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("activation_cancelled"),
            result = recover => result,
        };
        let _gate = self.sessions.lock().await;
        self.waiting_for_storage.lock().await.remove(&grant.job);
        self.resume_failures.lock().await.remove(&grant.job);
        if cancel.is_cancelled() {
            return Err("activation_cancelled");
        }
        outcome
    }

    pub async fn restore(
        self: &Arc<Self>,
        registry: Arc<Registry>,
        readers: Arc<Semaphore>,
        restarts: Vec<Restart>,
    ) {
        // A saved wait can last for hours. Never serialize other jobs behind
        // it or spend one local control connection per sleeping route.
        if restarts.len() > MAX_JOBS {
            eprintln!("monarrbt: restart_capacity");
            return;
        }
        let mut tasks = JoinSet::new();
        let ready = Arc::new(OnceCell::new());
        for grant in restarts {
            let ready = ready.clone();
            let network = self.clone();
            let registry = registry.clone();
            let readers = readers.clone();
            tasks.spawn(async move {
                let result = async {
                    if grant.fixture != network.fixture {
                        return Err(POLICY);
                    }
                    let request = Seed {
                        job: grant.job.clone(),
                        tracker: grant.origin.clone(),
                        listen: grant.listen.parse().map_err(|_| INVALID_LISTENER)?,
                        resume_on_restart: true,
                    };
                    network.recover_storage(&registry, &grant, &ready).await?;
                    network
                        .activate(registry.clone(), readers, request, Some(&grant))
                        .await
                }
                .await;
                if let Err(code) = result {
                    let sessions = network.sessions.lock().await;
                    if !matches!(code, "activation_cancelled" | "session_pending")
                        && !sessions.contains_key(&grant.job)
                        && (code == "tracker_declined"
                            || crate::verified::content_failure(code)
                            || registry
                                .restarts()
                                .await
                                .is_ok_and(|saved| saved.contains(&grant)))
                    {
                        network.resume_failures.lock().await.insert(grant.job, code);
                    }
                }
            });
        }
        while let Some(task) = tasks.join_next().await {
            if task.is_err() {
                eprintln!("monarrbt: restart_worker_failed");
            }
        }
    }

    pub async fn detach(&self, registry: &Registry, name: &str) -> Result<Value> {
        let sessions = self.sessions.lock().await;
        if sessions.contains_key(name)
            || self.pending.lock().await.contains_key(name)
            || registry.restarts().await?.iter().any(|g| g.job == name)
        {
            return Err("unseed_required");
        }
        if !self.detaching.lock().await.insert(name.to_owned()) {
            return Err("detach_pending");
        }
        drop(sessions);
        let result = registry.detach(name).await;
        self.detaching.lock().await.remove(name);
        result
    }

    pub async fn activate(
        &self,
        registry: Arc<Registry>,
        readers: Arc<Semaphore>,
        request: Seed,
        automatic: Option<&Restart>,
    ) -> Result<Value> {
        let Seed {
            job: name,
            tracker,
            listen,
            resume_on_restart,
        } = request;
        let checking = registry.wait_for_initial_check(&name).await?;
        let job = registry.get(&name).await?;
        let approved = origin(&tracker, self.fixture)?;
        if !self.origins.contains(&approved) {
            return Err(POLICY);
        }
        let url = tracker_url(&job, &approved, self.fixture)?;
        if listen.ip().is_unspecified()
            || listen.ip().is_multicast()
            || listen.ip().is_loopback() != self.fixture
            || (self.fixture && listen.ip() != IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
            || (listen.port() != 0 && listen.port() < 1024)
        {
            return Err(INVALID_LISTENER);
        }
        let cancel = self.shutdown.child_token();
        let grant = Restart {
            job: name.clone(),
            registration: job.registration,
            origin: approved.clone(),
            listen: listen.to_string(),
            fixture: self.fixture,
        };
        let info = job.meta.info_hash_v1;
        let remember;
        {
            let sessions = self.sessions.lock().await;
            if checking.is_some_and(|stop| stop.is_cancelled()) {
                return Err("activation_cancelled");
            }
            if self.detaching.lock().await.contains(&name) {
                return Err("detach_pending");
            }
            let saved = registry
                .restarts()
                .await?
                .into_iter()
                .find(|g| g.job == name);
            if automatic.is_some() && saved.as_ref() != automatic {
                return Err("activation_cancelled");
            }
            if saved
                .as_ref()
                .is_some_and(|existing| existing != &grant || !resume_on_restart)
            {
                return Err("unseed_required");
            }
            remember = resume_on_restart && saved.is_none();
            if let Some(s) = sessions.get(&name) {
                if s.origin != approved
                    || s.listen != listen
                    || s.worker.as_ref().is_none_or(JoinHandle::is_finished)
                    || !s.state.serving.load(Ordering::Acquire)
                    || remember
                {
                    return Err("session_conflict");
                }
                return Ok(
                    json!({"ok":true,"session":s.state.summary(&name,resume_on_restart),"replayed":true}),
                );
            }
            let mut pending = self.pending.lock().await;
            if pending.contains_key(&name)
                || self.waiting_for_storage.lock().await.contains_key(&name)
            {
                return Err("session_pending");
            }
            if sessions.len() + pending.len() >= MAX_JOBS
                || sessions
                    .values()
                    .any(|s| s.origin == approved && s.info == info)
                || pending
                    .values()
                    .any(|p| p.origin == approved && p.info == info)
            {
                return Err("session_conflict");
            }
            if remember
                && registry.restarts().await?.len()
                    + pending.values().filter(|p| p.remember).count()
                    >= MAX_JOBS
            {
                return Err("restart_capacity");
            }
            pending.insert(
                name.clone(),
                Pending {
                    origin: approved.clone(),
                    info,
                    remember,
                    cancel: cancel.clone(),
                },
            );
        }
        let route = Tracker::route(&url, info);
        let verification = || async {
            let wait = registry.tracker_delay(&route).await?;
            if wait != 0 {
                // A manual activation never creates delayed network work.
                // Only an already granted boot attempt may sleep here.
                if automatic.is_none() {
                    return Err(BACKOFF);
                }
                {
                    let _gate = self.sessions.lock().await;
                    if cancel.is_cancelled() {
                        return Err("activation_cancelled");
                    }
                    self.resume_failures
                        .lock()
                        .await
                        .insert(name.clone(), BACKOFF);
                }
                registry.wait_for_tracker(&route, wait).await?;
            }
            if automatic.is_some() {
                let _gate = self.sessions.lock().await;
                if cancel.is_cancelled() || !registry.restarts().await?.contains(&grant) {
                    return Err("activation_cancelled");
                }
                if !Arc::ptr_eq(&job, &registry.get(&name).await?) {
                    return Err("job_held");
                }
                self.resume_failures.lock().await.remove(&name);
            }
            verify_pieces(&job, &readers).await?;
            if resume_on_restart {
                registry.pool_id().await?;
            }
            let tcp = TcpListener::bind(listen)
                .await
                .map_err(|_| "listener_busy")?;
            let local = tcp.local_addr().map_err(|_| INVALID_LISTENER)?;
            let client = client(&url, local.ip(), self.fixture).await?;
            let tracker = Tracker::new(
                client,
                &url,
                info,
                local.port(),
                self.fixture,
                self.cache.clone(),
            )?;
            // DNS and storage may have taken time since the first piece.
            job.ensure_current(&readers).await?;
            Ok((tcp, local, tracker))
        };
        // A slow tracker cannot hold the session lock and stall another
        // job's opt-out. Drain a started request that is already on the wire
        // so we can compensate a late success without ever serving peers.
        let started = async {
            loop {
                let (tcp, local, mut tracker) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("activation_cancelled"),
                    result = verification() => result?,
                };
                if !*job.active.read().await || job.corrupt() {
                    return Err("job_held");
                }
                if cancel.is_cancelled() {
                    return Err("activation_cancelled");
                }
                let first = tracker.announce(AnnounceEvent::Started).await;
                if let Some(seconds) = tracker.pause {
                    registry.defer_tracker(&name, &route, seconds).await?;
                    if automatic.is_some() && matches!(first, Err(BACKOFF)) {
                        // Keep the pending route reserved, but drop the socket
                        // and recheck consent and every piece after the wait.
                        continue;
                    }
                }
                return Ok((tcp, local, tracker, first?));
            }
        }
        .await;
        // Check the pins after a slow tracker responds, before committing
        // any peer permissions. Never hold the session lock for disk I/O.
        let refreshed = if started.is_ok() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err("activation_cancelled"),
                result = job.ensure_current(&readers) => result,
            }
        } else {
            Ok(())
        };
        let mut sessions = self.sessions.lock().await;
        let (tcp, local, mut tracker, first) = match started {
            Ok(started) => started,
            Err(error) => {
                self.pending.lock().await.remove(&name);
                if (error == "tracker_declined" || job.corrupt()) && resume_on_restart {
                    registry.forget(&name).await?;
                }
                if cancel.is_cancelled() {
                    return Err("activation_cancelled");
                }
                return Err(error);
            }
        };
        let commit = if cancel.is_cancelled() {
            Err("activation_cancelled")
        } else if let Err(code) = refreshed {
            Err(code)
        } else if job.corrupt() || !*job.active.read().await {
            Err("job_held")
        } else if remember {
            registry.remember(&grant, &job).await
        } else {
            Ok(())
        };
        if let Err(error) = commit {
            let revoke = if job.corrupt() && resume_on_restart {
                registry.forget(&name).await.map(drop)
            } else {
                Ok(())
            };
            drop(sessions);
            let _ = tracker.stop(&registry, &name).await;
            self.pending.lock().await.remove(&name);
            revoke?;
            return Err(error);
        }
        self.pending.lock().await.remove(&name);
        let state = tracker.state.clone();
        self.resume_failures.lock().await.remove(&name);
        let peers = Peers {
            job,
            readers,
            local,
            state: state.clone(),
            fixture: self.fixture,
        };
        state
            .allowed
            .store(peers.allowed(&first).len(), Ordering::Relaxed);
        state.serving.store(true, Ordering::Release);
        let worker = tokio::spawn(run(
            tracker,
            first,
            tcp,
            peers,
            cancel.clone(),
            registry,
            name.clone(),
        ));
        let summary = state.summary(&name, resume_on_restart);
        sessions.insert(
            name,
            Session {
                origin: approved,
                info,
                listen,
                state,
                cancel,
                worker: Some(worker),
            },
        );
        Ok(json!({"ok":true,"session":summary,"replayed":false}))
    }

    pub async fn stop(&self, registry: &Registry, name: &str) -> Result<Value> {
        let mut sessions = self.sessions.lock().await;
        // A stopped acknowledgment must survive SIGKILL even if the tracker
        // never accepts the best-effort stopped event.
        registry.withdraw_initial(name);
        let revoked = registry.forget(name).await;
        self.resume_failures.lock().await.remove(name);
        if let Some(waiter) = self.waiting_for_storage.lock().await.remove(name) {
            waiter.cancel();
            return Ok(
                json!({"ok":true,"job":name,"stopped":true,"cancelled_pending":true,"resume_revoked":revoked?}),
            );
        }
        if let Some(start) = self.pending.lock().await.get(name) {
            start.cancel.cancel();
            return Ok(
                json!({"ok":true,"job":name,"stopped":true,"cancelled_pending":true,"resume_revoked":revoked?}),
            );
        }
        let Some(s) = sessions.get_mut(name) else {
            let revoked = revoked?;
            return Ok(
                json!({"ok":true,"job":name,"stopped":true,"replayed":!revoked,"resume_revoked":revoked}),
            );
        };
        s.cancel.cancel();
        let worker = s.worker.take().ok_or("unseed_pending")?;
        drop(sessions);
        let acknowledged = worker.await.unwrap_or(false);
        let s = self
            .sessions
            .lock()
            .await
            .remove(name)
            .ok_or("unknown_session")?;
        Ok(
            json!({"ok":true,"job":name,"stopped":true,"tracker_acknowledged":acknowledged,
            "resume_revoked":revoked?,"uploaded":s.state.identity.uploaded.load(Ordering::Relaxed)}),
        )
    }

    pub fn cancel(&self) {
        self.shutdown.cancel();
    }

    pub async fn shutdown(&self) {
        let mut sessions = self.sessions.lock().await;
        for s in sessions.values() {
            s.cancel.cancel();
        }
        for (_, s) in std::mem::take(&mut *sessions) {
            if let Some(worker) = s.worker {
                let _ = worker.await;
            }
        }
    }
}

struct Peers {
    job: Arc<Job>,
    readers: Arc<Semaphore>,
    local: SocketAddr,
    state: Arc<State>,
    fixture: bool,
}

impl Peers {
    fn allowed(&self, reply: &AnnounceResponse) -> BTreeSet<SocketAddr> {
        reply
            .peers
            .iter()
            .copied()
            .filter(|a| {
                a != &self.local
                    && a.port() >= 1024
                    && a.is_ipv4() == self.local.is_ipv4()
                    && (!self.fixture || a.ip() == self.local.ip())
                    && validate_peer_addr(*a, !self.fixture).is_ok()
            })
            .take(MAX_PEERS)
            .collect()
    }

    async fn withdraw(
        &self,
        permit: &watch::Sender<Allowlist>,
        connections: &mut JoinSet<(SocketAddr, bool)>,
    ) {
        self.state.serving.store(false, Ordering::Release);
        self.state.allowed.store(0, Ordering::Relaxed);
        permit.send_replace(Allowlist::new());
        connections.shutdown().await;
    }

    // A request already in flight can revoke access or impose a wait.
    // Close peers immediately on withdrawal, but drain the bounded reply
    // before considering any further contact, including stopped.
    async fn refresh(
        &self,
        tracker: &mut Tracker,
        permit: &watch::Sender<Allowlist>,
        connections: &mut JoinSet<(SocketAddr, bool)>,
        cancel: &CancellationToken,
    ) -> Option<Result<AnnounceResponse>> {
        let mut refresh = std::pin::pin!(async {
            // The cancellation arm can win before this future's first poll.
            // Drain only a request we actually started.
            if cancel.is_cancelled() || self.job.retired.is_cancelled() {
                return None;
            }
            Some(tracker.announce(AnnounceEvent::None).await)
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {},
            _ = self.job.retired.cancelled() => {},
            result = &mut refresh => return result,
        }
        self.withdraw(permit, connections).await;
        refresh.await
    }

    async fn serve(&self, addr: SocketAddr, socket: Option<TcpStream>) -> Result<()> {
        let outbound = socket.is_none();
        let mut stream = if let Some(stream) = socket {
            stream
        } else {
            let tcp = if self.local.is_ipv4() {
                TcpSocket::new_v4()
            } else {
                TcpSocket::new_v6()
            }
            .map_err(|_| "peer_socket")?;
            tcp.bind(SocketAddr::new(self.local.ip(), 0))
                .map_err(|_| "peer_socket")?;
            timeout(DEADLINE, tcp.connect(addr))
                .await
                .map_err(|_| "peer_timeout")?
                .map_err(|_| "peer_connect")?
        };
        if stream.peer_addr().ok() != Some(addr) {
            return Err("wrong_peer");
        }
        peer(
            &mut stream,
            self.job.clone(),
            &self.readers,
            &self.state.identity,
            outbound,
        )
        .await
    }
}

type Allowlist = BTreeSet<SocketAddr>;

fn launch(
    peers: Arc<Peers>,
    connections: &mut JoinSet<(SocketAddr, bool)>,
    addr: SocketAddr,
    mut allowed: watch::Receiver<Allowlist>,
    stream: Option<TcpStream>,
) {
    connections.spawn(async move {
        let inbound = stream.is_some();
        tokio::select! {
            biased;
            _=allowed.wait_for(|set|!set.contains(&addr))=>{},
            _=peers.serve(addr,stream)=>{},
        }
        (addr, inbound)
    });
}

async fn run(
    mut tracker: Tracker,
    mut reply: AnnounceResponse,
    listener: TcpListener,
    peers: Peers,
    cancel: CancellationToken,
    registry: Arc<Registry>,
    name: String,
) -> bool {
    let peers = Arc::new(peers);
    let mut connections = JoinSet::new();
    let (permit, _watch) = watch::channel(Allowlist::new());
    // Simultaneous open is common. A pending outbound SYN must not discard
    // a valid inbound connection from the same authorized endpoint.
    let mut busy = BTreeSet::new();
    let mut declined = false;
    let mut unknown = false;
    'session: loop {
        if cancel.is_cancelled() || peers.job.retired.is_cancelled() {
            break;
        }
        let allowed = peers.allowed(&reply);
        let interval = reply
            .interval
            .max(reply.min_interval.unwrap_or(0))
            .max(if tracker.fixture { 1 } else { 60 });
        if interval > 7 * 86400 {
            break;
        }
        let due = Instant::now() + Duration::from_secs(interval);
        peers.state.serving.store(true, Ordering::Release);
        peers.state.allowed.store(allowed.len(), Ordering::Relaxed);
        permit.send_replace(allowed.clone());
        // A normal incoming source port is ephemeral. Never weaken the
        // authorization to a whole IP. Dial exact listed endpoints as well.
        for &addr in &allowed {
            if !busy.contains(&(addr, true)) && busy.insert((addr, false)) {
                launch(
                    peers.clone(),
                    &mut connections,
                    addr,
                    permit.subscribe(),
                    None,
                );
            }
        }
        loop {
            tokio::select! {
                biased;
                _=cancel.cancelled()=>break 'session,
                _=peers.job.retired.cancelled()=>break 'session,
                _=sleep_until(due)=>{
                    loop {
                        if cancel.is_cancelled() || peers.job.retired.is_cancelled() {
                            break 'session;
                        }
                        // Allow opt-out to cancel file checks before refresh
                        // starts an HTTP request that we must drain.
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break 'session,
                            result = peers.job.ensure_current(&peers.readers) => {
                                if result.is_err() {
                                    break 'session;
                                }
                            }
                        }
                        let Some(response) = peers.refresh(&mut tracker, &permit, &mut connections, &cancel).await else {
                            break 'session;
                        };
                        match response {
                            Ok(update)=>{
                                if cancel.is_cancelled() || peers.job.retired.is_cancelled() {
                                    break 'session;
                                }
                                reply=update;
                                break;
                            }
                            Err(BACKOFF)=>{
                                // Withdraw the stale peer list immediately. Keep
                                // only the approved listener and wire identity.
                                peers.withdraw(&permit, &mut connections).await;
                                busy.clear();
                                let wait = tracker.pause.unwrap_or(interval).max(interval);
                                if registry.defer_tracker(&name,&tracker.route,wait).await.is_err() {
                                    eprintln!("monarrbt: tracker_wait_unavailable");
                                    break 'session;
                                }
                                tokio::select! {
                                    biased;
                                    _=cancel.cancelled()=>break 'session,
                                    _=peers.job.retired.cancelled()=>break 'session,
                                    result=registry.wait_for_tracker(&tracker.route,wait)=>{
                                        if result.is_err() {
                                            eprintln!("monarrbt: tracker_wait_unavailable");
                                            break 'session;
                                        }
                                    }
                                }
                                // Keep the pause in force until the next GET.
                                // A cancellation or failed check must not even
                                // send stopped for a withdrawn session.
                                tokio::select! {
                                    biased;
                                    _=cancel.cancelled()=>break 'session,
                                    _=peers.job.retired.cancelled()=>break 'session,
                                    result=verify_pieces(&peers.job, &peers.readers)=>{
                                        if result.is_err() {
                                            break 'session;
                                        }
                                    }
                                }
                            }
                            Err(e)=>{
                                declined = e == "tracker_declined";
                                unknown = !declined;
                                break 'session;
                            }
                        }
                    }
                    break;
                }
                Some(Ok(addr))=connections.join_next(),if !connections.is_empty()=>{busy.remove(&addr);}
                stream=listener.accept()=>{
                    let Ok((stream,addr))=stream else{break 'session};
                    if allowed.contains(&addr) && busy.insert((addr,true)) {
                        launch(peers.clone(),&mut connections,addr,permit.subscribe(),Some(stream));
                    }
                }
            }
        }
    }
    drop(listener);
    peers.withdraw(&permit, &mut connections).await;
    // A definitive decline revokes the session. Do not retry its credentials.
    if (declined || peers.job.retired.is_cancelled()) && registry.forget(&name).await.is_err() {
        eprintln!("monarrbt: restart_revocation_failed");
    }
    // A lost refresh reply is not permission to send another request.
    if declined || unknown || tracker.pause.is_some() {
        return false;
    }
    tracker.stop(&registry, &name).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_fixture_modes_cannot_overlap() {
        let local = "http://127.0.0.1:8080";
        assert!(Network::new(vec![local.into()], true).is_ok());
        for invalid in [
            local,
            "https://127.0.0.1:8443",
            "https://192.168.0.1",
            "https://localhost",
            "https://landof.tv",
            "http://tracker.example",
            "https://tracker.example/announce",
            "https://tracker.example?passkey=test",
            "https://login:password@tracker.example",
        ] {
            assert!(Network::new(vec![invalid.into()], false).is_err());
        }
        for invalid in [
            "http://localhost:9000",
            "http://127.0.0.1:80",
            "https://tracker.example",
            "http://169.254.169.254:8080",
            "http://192.168.0.1:8000",
        ] {
            assert!(Network::new(vec![invalid.into()], true).is_err());
        }
    }
}

#[cfg(all(test, not(feature = "bt-public-discovery")))]
mod https_tests {
    use super::*;
    use rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio_rustls::TlsAcceptor;

    const HOST: &str = "tracker.example";
    const REPLY: &str = "d8:intervali120e5:peers0:10:tracker id6:tag/1=e";

    // Only this test client knows the ephemeral certificate and loopback route.
    // The production address policy must still reject this resolved endpoint.
    async fn tls_fixture(cert_name: &str, trust: bool) -> (Tracker, TcpListener, TlsAcceptor) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(validate_resolved_tracker_addrs(&[addr], true).is_err());
        let url = approved_url(
            &format!("https://{HOST}:{}/announce?passkey=fixture", addr.port()),
            false,
        )
        .unwrap();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![cert_name.to_owned()]).unwrap();
        // Match the workspace's ring-only Rustls build, keeping the choice
        // local to this fixture rather than installing a global provider.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        let mut builder = announce_client_builder(addr.ip()).resolve_to_addrs(HOST, &[addr]);
        if trust {
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(reqwest::Certificate::from_der(cert.der()).unwrap());
        }
        let tracker = Tracker::new(
            builder.build().unwrap(),
            &url,
            [0x51; 20],
            51413,
            false,
            Arc::new(Semaphore::new(1)),
        )
        .unwrap();
        assert!(!tracker.params.announce_dual_stack_ip);
        (tracker, listener, TlsAcceptor::from(Arc::new(tls)))
    }

    async fn exchange(
        tracker: &mut Tracker,
        event: AnnounceEvent,
        listener: &TcpListener,
        acceptor: &TlsAcceptor,
        response: &str,
    ) -> (Result<AnnounceResponse>, Option<String>) {
        let receive = async {
            let (socket, addr) = listener.accept().await.unwrap();
            assert!(addr.ip().is_loopback());
            let mut socket = acceptor.accept(socket).await.ok()?;
            assert_eq!(socket.get_ref().1.server_name(), Some(HOST));
            let mut reader = BufReader::new((&mut socket).take(8192));
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).await.unwrap() > 0);
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
            Some(headers)
        };
        timeout(DEADLINE + Duration::from_secs(1), async {
            tokio::join!(tracker.announce(event), receive)
        })
        .await
        .expect("local HTTPS tracker exchange stalled")
    }

    #[tokio::test]
    async fn https_started_periodic_and_stopped_share_identity_and_report_session_counters() {
        let (mut tracker, listener, acceptor) = tls_fixture(HOST, true).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{REPLY}",
            REPLY.len()
        );
        for (event, name, uploaded) in [
            (AnnounceEvent::Started, Some("started"), 0),
            (AnnounceEvent::None, None, 16384),
            (AnnounceEvent::Stopped, Some("stopped"), 24576),
        ] {
            tracker
                .state
                .identity
                .uploaded
                .store(uploaded, Ordering::Relaxed);
            let (reply, request) =
                exchange(&mut tracker, event, &listener, &acceptor, &response).await;
            assert_eq!(reply.unwrap().interval, 120);
            let request = request.unwrap();
            assert!(request.contains(compiled_wire_user_agent()));
            let target = request.split_ascii_whitespace().nth(1).unwrap();
            assert!(target.starts_with("/announce?passkey=fixture&"));
            let query = target.split_once('?').unwrap().1;
            let fields: BTreeMap<_, _> = query
                .split('&')
                .map(|p| p.split_once('=').unwrap())
                .collect();
            assert_eq!(fields.get("event").copied(), name);
            assert_eq!(fields["port"], "51413");
            assert_eq!(fields["key"], tracker.params.key.as_deref().unwrap());
            assert_eq!(fields["uploaded"], uploaded.to_string());
            assert_eq!((fields["left"], fields["downloaded"]), ("0", "0"));
            assert_eq!(
                fields["numwant"],
                if event == AnnounceEvent::Stopped {
                    "0"
                } else {
                    "50"
                }
            );
            assert_eq!(
                fields.get("trackerid").copied(),
                (event != AnnounceEvent::Started).then_some("tag%2F1%3D")
            );
            assert_eq!(
                percent_encoding::percent_decode_str(fields["peer_id"]).collect::<Vec<_>>(),
                tracker.state.identity.id
            );
            assert_eq!(
                percent_encoding::percent_decode_str(fields["info_hash"]).collect::<Vec<_>>(),
                [0x51; 20]
            );
        }
        assert_eq!(tracker.state.announces.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn https_untrusted_or_wrong_name_fails_before_credentials() {
        for (name, trust) in [(HOST, false), ("wrong.example", true)] {
            let (mut tracker, listener, acceptor) = tls_fixture(name, trust).await;
            let (result, request) = exchange(
                &mut tracker,
                AnnounceEvent::Started,
                &listener,
                &acceptor,
                "",
            )
            .await;
            assert_eq!(result.unwrap_err(), UNAVAILABLE);
            assert!(request.is_none());
            assert_eq!(tracker.state.announces.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn https_cross_origin_redirect_never_forwards_credentials() {
        let (mut tracker, listener, acceptor) = tls_fixture(HOST, true).await;
        // Same hostname, distinct port makes a second origin, entirely on the
        // pinned loopback address even if the no-redirect policy regresses.
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = other.local_addr().unwrap().port();
        let response = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://{HOST}:{port}/other\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let (result, request) = tokio::select! {
            biased;
            _ = other.accept() => panic!("contacted a second origin"),
            r = exchange(&mut tracker, AnnounceEvent::Started, &listener, &acceptor, &response) => r,
        };
        assert!(request.unwrap().contains("/announce?passkey=fixture&"));
        assert_eq!(result.unwrap_err(), "tracker_declined");
        assert_eq!(tracker.state.announces.load(Ordering::Relaxed), 0);
    }
}
