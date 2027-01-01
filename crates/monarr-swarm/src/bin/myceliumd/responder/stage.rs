//! One read-only broker job. The active catalog remains authoritative, but
//! the transfer journal, approval snapshot and torrent metadata are private
//! to this assignment. Nothing here starts a listener or a download.
use crate::{allocation::write_document, issuer::read, journal::Result, local};
use chrono::{DateTime, Utc};
use monarr_core::{DeletePolicy, EventBus, TransferAction, TransferBackend, TransferState};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::{
    peer_transport::ApprovedSeed,
    rewards::assignment::{verify_job, Job},
    strict_swarm_bt_config, validate_swarm_metainfo, MonarrSwarmBackend, SwarmCatalogDb,
    SwarmConfig, SwarmDb, SwarmModule, SwarmPaths, SwarmPeerTransport, SwarmTransportIdentity,
};
use monarr_swarm_crypto::{certs::SwarmStandingLease, decode_ed25519_pubkey_b64};
use sha2::{Digest, Sha256};
use std::{fs::Permissions, os::unix::fs::PermissionsExt, path::Path, sync::Arc};
use zeroize::Zeroizing;

const HELD: &str = "responder_staging_held";

pub(super) struct Staged {
    pub(super) transport: Arc<SwarmPeerTransport>,
    // Drop both transport owners before removing the private journal.
    _backend: MonarrSwarmBackend,
    _scratch: tempfile::TempDir,
}

fn private_directory(path: &Path) -> Result<()> {
    guard_legacy_path(path).map_err(|_| HELD)?;
    local::check_dir(path, local::uid().map_err(|_| HELD)?, false).map_err(|_| HELD)?;
    if !path.is_absolute() || path.canonicalize().map_err(|_| HELD)?.as_os_str() != path.as_os_str()
    {
        return Err(HELD);
    }
    Ok(())
}

// Preview checks scope without contacting the broker. The production
// loader below validates every binding against the live pool and catalog.
pub(super) fn snapshot(
    approved: &Path,
    metainfo: &[u8],
    job: &Job,
    approvals_sha256: &str,
) -> Result<(Zeroizing<Vec<u8>>, ApprovedSeed)> {
    private_directory(approved)?;
    let bytes = read(approved, "approvals.json", 1024 * 1024).map_err(|_| HELD)?;
    let a = &job.payload;
    if hex::encode(Sha256::digest(bytes.as_slice())) != approvals_sha256
        || hex::encode(Sha256::digest(metainfo)) != a.metainfo_sha256
    {
        return Err(HELD);
    }
    // The caller authenticates issuer and swarm against its independent
    // pins. Recheck the signed job and select exactly one real file.
    let target = &a.target;
    verify_job(
        job,
        &target.swarm_id,
        &target.issuer_key,
        Utc::now().timestamp(),
    )
    .map_err(|_| HELD)?;
    let cfg = strict_swarm_bt_config(
        &SwarmPaths::new(approved.to_owned()),
        &SwarmConfig::default(),
    );
    let meta = validate_swarm_metainfo(metainfo, &cfg).map_err(|_| HELD)?;
    a.probe().validate_metainfo(&meta).map_err(|_| HELD)?;
    let seed = ApprovedSeed::from_approval(&bytes, &meta, &target.swarm_id, &target.member_id)
        .map_err(|_| HELD)?;
    Ok((bytes, seed))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stage(
    root: &Path,
    socket: &Path,
    approved: &Path,
    metainfo: &[u8],
    job: &Job,
    identity: SwarmTransportIdentity,
    floor: DateTime<Utc>,
    revoked: &[String],
    approvals: &[u8],
    catalog: SwarmCatalogDb,
) -> Result<Staged> {
    private_directory(root)?;
    let a = &job.payload;
    let lease = SwarmStandingLease::decode(&identity.standing_lease_b64).map_err(|_| HELD)?;
    if identity.swarm_id_hex() != a.target.swarm_id
        || identity.member_id != a.target.member_id
        || identity.local_signer.public_key_b64() != a.target.member_key
        || lease.lease_id.to_string() != a.target.lease_id
        || identity.revocation_delta_seq != a.revocation_delta_seq
    {
        return Err(HELD);
    }
    let hash = &a.approval.payload.info_hash_v1;
    let scratch = tempfile::Builder::new()
        .prefix(".responder-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(root)
        .map_err(|_| HELD)?;
    private_directory(scratch.path())?;
    // Reopen only the two checked metadata buffers, never mutable operator
    // inputs in between validation and the broker's admission transaction.
    let inputs = scratch.path().join("approved");
    local::check_dir(&inputs, local::uid().map_err(|_| HELD)?, true).map_err(|_| HELD)?;
    write_document(&inputs, "approvals.json", approvals, false).map_err(|_| HELD)?;
    write_document(&inputs, &format!("{hash}.torrent"), metainfo, false).map_err(|_| HELD)?;

    let module = SwarmModule::new(
        SwarmConfig {
            data_dir: scratch.path().to_owned(),
            auto_ingest: false,
            ..Default::default()
        },
        EventBus::new(8),
    );
    let paths = module.paths();
    let db = SwarmDb::open(&paths.swarm_db_path()).map_err(|_| HELD)?;
    let backend =
        MonarrSwarmBackend::new(paths.clone(), module.config(), db.clone(), catalog.clone())
            .map_err(|_| HELD)?;
    let mut transport = SwarmPeerTransport::new(
        identity.clone(),
        paths.clone(),
        module.config(),
        db,
        catalog,
    )
    .map_err(|_| HELD)?;
    transport
        .activate_witness_membership(identity, floor, revoked)
        .map_err(|_| HELD)?;
    let observer = decode_ed25519_pubkey_b64(&a.observer_key).map_err(|_| HELD)?;
    transport
        .register_peer_pubkey(&a.observer_id, observer)
        .await
        .map_err(|_| HELD)?;
    if module
        .stage_broker_seeds(&mut transport, socket, &inputs)
        .await
        .map_err(|_| HELD)?
        != 1
    {
        return Err(HELD);
    }
    let transport = Arc::new(transport);
    backend.attach_live_transport(Arc::clone(&transport)).await;
    backend
        .control_transfer(hash, TransferAction::Recheck, DeletePolicy::TorrentOnly)
        .await
        .map_err(|_| HELD)?;
    let info = backend
        .get_transfer(hash)
        .await
        .map_err(|_| HELD)?
        .ok_or(HELD)?;
    if info.state != TransferState::Seeding
        || info.pieces_num.is_none_or(|n| n == 0)
        || info.pieces_have != info.pieces_num
        || Utc::now().timestamp() >= a.expires_at
        || read(approved, "approvals.json", 1024 * 1024)
            .map_err(|_| HELD)?
            .as_slice()
            != approvals
    {
        return Err(HELD);
    }
    Ok(Staged {
        transport,
        _backend: backend,
        _scratch: scratch,
    })
}
