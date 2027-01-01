//! Offline operator command. It accepts no input from a socket and never
//! generates, replaces or downloads a signing key. The authority directory
//! contains the independently approved policy. The applicant cannot change it.

use crate::local;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::profile_issue::{issue_offline, POLICY_LIMIT};
use monarr_swarm_crypto::SwarmSigningKey;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use zeroize::Zeroizing;

fn held() -> io::Error {
    io::Error::other("private approval could not be verified")
}

pub(super) fn read(directory: &Path, name: &str, limit: u64) -> io::Result<Zeroizing<Vec<u8>>> {
    let path = directory.join(name);
    guard_legacy_path(&path)?;
    let handle = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as _)
        .open(&path)?;
    let meta = handle.metadata()?;
    if !meta.is_file()
        || meta.uid() != local::uid()?
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(held());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    handle.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        return Err(held());
    }
    Ok(bytes)
}

pub fn issue(authority: &Path, bundle: &Path, execute: bool) -> io::Result<Value> {
    for dir in [authority, bundle] {
        guard_legacy_path(dir)?;
        local::check_dir(dir, local::uid()?, false)?;
    }
    let authority = authority.canonicalize()?;
    let bundle = bundle.canonicalize()?;
    if bundle.starts_with(&authority) || authority.starts_with(&bundle) {
        return Err(held());
    }
    let path = bundle.join("capmail.json");
    guard_legacy_path(&path)?;
    if path.try_exists()? {
        return Err(held());
    }
    let operator_policy = read(&authority, "policy.json", POLICY_LIMIT as u64)?;
    let signer = || {
        SwarmSigningKey::from_pkcs8_der(read(&authority, "issuer.pk8", 1024)?).map_err(|_| held())
    };
    let issuer = signer()?;
    let approval = issue_offline(
        &operator_policy,
        &issuer,
        &read(&bundle, "request.json", 120 * 1024)?,
        std::str::from_utf8(&read(&bundle, "standing.scap", 32768)?)
            .map_err(|_| held())?
            .trim(),
        chrono::Utc::now(),
        execute,
    )
    .ok_or_else(held)?;
    if execute {
        let config = approval.config.ok_or_else(held)?;
        // A withdrawn or replaced policy during verification requires a new
        // approval. Never publish from the earlier snapshot in that case.
        if read(&authority, "policy.json", POLICY_LIMIT as u64)? != operator_policy
            || signer()?.public_key_bytes() != issuer.public_key_bytes()
        {
            return Err(held());
        }
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(&config)?;
        file.sync_all()?;
        File::open(&bundle)?.sync_all()?;
    }
    Ok(json!({"ok":true,"preview":!execute,"signed":execute,
        "scopes":approval.scopes,"peer_pinned":approval.peer_pinned}))
}
