//! One proof per operator-approved assignment. A reward session does not
//! itself authorize sharing bytes. Require signed issuer approval and
//! local consent to the exact job, endpoint and broker objects.
mod bindings;
mod stage;
use crate::{
    allocation::write_document,
    auth::Auth,
    control::valid_id,
    issuer::read,
    journal::{Journal, Result},
    witness::files::directory,
};
use chrono::Utc;
use monarr_metainfo::metainfo::MAX_TORRENT_BYTES;
use monarr_swarm::{
    renewal::governance::Checkpoint,
    rewards::assignment::{verify_job, Job, MAX_LIFETIME},
    SwarmCatalogDb,
};
use monarr_swarm_crypto::MAX_ENVELOPE_BYTES;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, sync::Mutex, time::timeout};

const HELD: &str = "rescue_held";
pub(crate) const LIMIT: Duration = Duration::from_secs(90);
const WAIT: Duration = Duration::from_secs(30);
const CONSENT_LIMIT: u64 = 384 * 1024;

#[derive(Copy, Clone)]
pub(crate) enum Action {
    Import,
    Answer,
}

pub(crate) struct Responder {
    root: PathBuf,
    socket: PathBuf,
    active: Mutex<()>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Consent {
    job_sha256: String,
    approvals_sha256: String,
    authority_key: String,
    listen: SocketAddr,
    governance_generation: u64,
    governance: Vec<Checkpoint>,
    revocation_delta_seq: u64,
    revoked: Vec<String>,
    epoch_revision: u32,
    epoch_sha256: String,
    checked_at: i64,
    expires_at: i64,
}

fn allowed(listen: SocketAddr, advertised: SocketAddr) -> bool {
    let private = match listen.ip() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
    };
    // An opaque local forwarder may own the advertised loopback port.
    private
        && (listen == advertised
            || (listen.ip().is_loopback() && listen.ip() == advertised.ip() && listen.port() == 0))
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn absent(dir: &Path, name: &str) -> bool {
    dir.join(name)
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

impl Responder {
    pub(crate) fn new(root: &Path, storage: Option<&Path>, capmail: bool) -> io::Result<Self> {
        let socket = storage
            .filter(|p| capmail && p.is_absolute())
            .ok_or_else(|| {
                io::Error::other("rescue requires CAPMail and an absolute storage socket")
            })?;
        monarr_storage::payload::guard_legacy_path(socket)?;
        Ok(Self {
            root: directory(root)?,
            socket: socket.to_owned(),
            active: Mutex::new(()),
        })
    }

    pub(crate) async fn handle(
        &self,
        auth: &Auth,
        journal: &std::sync::Mutex<Journal>,
        catalog: SwarmCatalogDb,
        id: &str,
        action: Action,
        execute: bool,
    ) -> Result<Value> {
        let _guard = self.active.try_lock().map_err(|_| "rescue_busy")?;
        timeout(LIMIT, self.run(auth, journal, catalog, id, action, execute))
            .await
            .map_err(|_| HELD)?
    }

    async fn run(
        &self,
        auth: &Auth,
        journal: &std::sync::Mutex<Journal>,
        catalog: SwarmCatalogDb,
        id: &str,
        action: Action,
        execute: bool,
    ) -> Result<Value> {
        if !valid_id(id) {
            return Err(HELD);
        }
        let actor = auth.authorize("reward")?;
        let root = directory(&self.root).map_err(|_| HELD)?;
        let claim = format!("answered-{id}.sha256");
        let bound = format!("bound-{id}.json");
        if !absent(&root, &claim) || !absent(&root, &bound) {
            return Err("rescue_consumed");
        }
        let dir = directory(&root.join(id)).map_err(|_| HELD)?;
        let get = |name: &str, limit| read(&dir, name, limit).map_err(|_| HELD);
        let consent = get("consent.json", CONSENT_LIMIT)?;
        let c: Consent = serde_json::from_slice(&consent).map_err(|_| HELD)?;
        let signed = get("job.json", MAX_ENVELOPE_BYTES as u64)?;
        let job = Job::from_bounded_json(&signed).map_err(|_| HELD)?;
        let now = Utc::now().timestamp();
        let job_digest =
            verify_job(&job, &actor.swarm_id, &actor.issuer_key, now).map_err(|_| HELD)?;
        let a = &job.payload;
        // A renewed profile needs no per-assignment key file. Never fall
        // back to a different file if the authenticated source changes.
        let installed = absent(&dir, "epoch.key");
        let epoch = if installed {
            auth.rescue_epoch()?.ok_or(HELD)?
        } else {
            get("epoch.key", 32)?
        };
        if a.id != id
            || a.target != monarr_swarm::rewards::Member::from(actor.clone())
            || job_digest != c.job_sha256
            || c.authority_key != a.policy.terms.authority_key
            || !allowed(c.listen, a.endpoint)
            || !(c.checked_at..c.expires_at).contains(&now)
            || c.expires_at.saturating_sub(c.checked_at) > MAX_LIFETIME
            || a.expires_at > c.expires_at
            || c.governance_generation != c.governance.len() as u64
            || c.revocation_delta_seq != a.revocation_delta_seq
            || c.epoch_sha256 != digest(&epoch)
        {
            return Err(HELD);
        }
        let hash = &a.approval.payload.info_hash_v1;
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HELD);
        }
        let meta = get(&format!("{hash}.torrent"), MAX_TORRENT_BYTES as u64)?;
        let (approvals, seed) = stage::snapshot(&dir, &meta, &job, &c.approvals_sha256)?;
        let bindings = bindings::Verified::new(journal, &actor, seed)?;
        let manifest = get(
            "manifest.json",
            monarr_swarm::catalog::MAX_MANIFEST_BYTES as u64,
        )?;
        let release = monarr_swarm::catalog::ReleaseManifest::from_bounded_json(&manifest)
            .map_err(|_| HELD)?;
        if c.revoked.iter().any(|v| {
            v.eq_ignore_ascii_case(release.publisher_pubkey_b64())
                || v.eq_ignore_ascii_case(&release.payload().uploader_id)
        }) {
            return Err(HELD);
        }
        let (identity, floor) = auth
            .rescue_identity(
                a,
                &c.governance,
                epoch.as_slice().try_into().map_err(|_| HELD)?,
                c.epoch_revision,
                &c.revoked,
            )
            .await?;
        let inputs = || {
            let at = Utc::now().timestamp();
            (a.issued_at..a.expires_at).contains(&at)
                && (c.checked_at..c.expires_at).contains(&at)
                && directory(&root).is_ok()
                && directory(&dir).is_ok()
                && get("consent.json", CONSENT_LIMIT).is_ok_and(|raw| *raw == *consent)
                && get(
                    "manifest.json",
                    monarr_swarm::catalog::MAX_MANIFEST_BYTES as u64,
                )
                .is_ok_and(|raw| *raw == *manifest)
                && get("job.json", MAX_ENVELOPE_BYTES as u64).is_ok_and(|raw| *raw == *signed)
                && (if installed {
                    absent(&dir, "epoch.key")
                } else {
                    get("epoch.key", 32).is_ok_and(|raw| digest(&raw) == c.epoch_sha256)
                })
                && get("approvals.json", 1024 * 1024)
                    .is_ok_and(|raw| digest(&raw) == c.approvals_sha256)
                && bindings.current()
        };
        auth.with_current_rescue(a, &c.governance, &c.revoked, || {
            inputs().then_some(()).ok_or(HELD)
        })
        .await?;
        let importing = matches!(action, Action::Import);
        let exists = catalog
            .admit_rescue_manifest(
                &job,
                &actor.issuer_key,
                &actor.swarm_id,
                &manifest,
                &meta,
                importing && execute,
            )
            .await
            .map_err(|_| "rescue_manifest_held")?;
        if importing {
            return Ok(
                json!({"ok":true,"preview":!execute,"present":exists||execute,"inserted":execute&&!exists}),
            );
        }
        if !exists {
            return Err("rescue_manifest_required");
        }
        if !execute {
            return Ok(json!({"ok":true,"preview":true,"answered":false}));
        }
        let staged = stage::stage(
            &root,
            &self.socket,
            &dir,
            &meta,
            &job,
            identity,
            floor,
            &c.revoked,
            &approvals,
            catalog,
        )
        .await?;
        if !inputs() {
            return Err(HELD);
        }
        let listener = TcpListener::bind(c.listen).await.map_err(|_| HELD)?;
        let address = listener.local_addr().map_err(|_| HELD)?;
        let claimed = || {
            (inputs()
                && read(&root, &claim, 64).is_ok_and(|raw| raw.as_slice() == job_digest.as_bytes()))
            .then_some(())
            .ok_or(HELD)
        };
        // A slow recheck may have spanned a CAPMail check. Revalidate
        // before consuming the job, then commit before the first handshake.
        auth.with_current_rescue(a, &c.governance, &c.revoked, || {
            if !inputs() {
                return Err(HELD);
            }
            write_document(&root, &claim, job_digest.as_bytes(), false).map_err(|_| HELD)?;
            claimed()?;
            let marker = json!({"listen":address,"job_sha256":job_digest}).to_string();
            write_document(&root, &bound, marker.as_bytes(), false).map_err(|_| HELD)?;
            Ok(())
        })
        .await?;
        let end = chrono::DateTime::from_timestamp(a.expires_at, 0).ok_or(HELD)?;
        let remaining = (end - Utc::now()).to_std().map_err(|_| HELD)?;
        let live = || async {
            auth.with_current_rescue(a, &c.governance, &c.revoked, claimed)
                .await
                .is_ok()
        };
        let serve = async {
            let (tcp, _) = listener.accept().await.map_err(|_| HELD)?;
            drop(listener);
            tcp.set_nodelay(true).map_err(|_| HELD)?;
            staged
                .transport
                .answer_rescue_service(tcp, &meta, &job, live)
                .await
                .map_err(|_| HELD)
        };
        // Also withdraw a waiting listener or stalled handshake on revocation.
        // The transport independently rechecks before releasing each response.
        let withdrawn = async {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if !live().await {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _=withdrawn=>return Err(HELD),
            result=timeout(remaining.min(WAIT), serve)=>result.map_err(|_|HELD)??,
        }
        Ok(json!({"ok":true,"preview":false,"answered":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_exact_addresses_only() {
        let addr = |v: &str| v.parse::<SocketAddr>().unwrap();
        for ip in [
            "192.168.0.3:33",
            "10.2.3.4:42",
            "[fd00::8]:9876",
            "[::1]:1234",
        ] {
            assert!(allowed(addr(ip), addr(ip)));
        }
        for ip in [
            "0.0.0.0:33",
            "[::]:1000",
            "203.0.113.1:3443",
            "[::ffff:192.168.0.3]:33",
            "224.1.1.1:9999",
        ] {
            assert!(!allowed(addr(ip), addr(ip)));
        }
        assert!(!allowed(addr("10.0.0.2:33"), addr("10.0.0.2:34")));
        assert!(!allowed(addr("127.0.0.1:0"), addr("10.0.0.2:34")));
        assert!(allowed(addr("127.0.0.1:0"), addr("127.0.0.1:3456")));
    }
    #[tokio::test]
    async fn cannot_enable_from_untrusted_state_or_without_dependencies() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = root.join("storage");
        assert!(Responder::new(&root, Some(&socket), true).is_ok());
        assert!(Responder::new(&root, None, true).is_err());
        assert!(Responder::new(&root, Some(&socket), false).is_err());
        assert!(Responder::new(&root, Some(Path::new("relative")), true).is_err());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Responder::new(&root, Some(&socket), true).is_err());
    }
}
