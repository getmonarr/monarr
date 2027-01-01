//! Private, operator-owned witness state. A claim survives an interrupted
//! measurement, so retrying the same job can never authorize a second run.
use crate::{allocation::write_document, control::valid_id, issuer::read, local};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm_crypto::{validate_hex32, SwarmSigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

const OBSERVER: &str = "observer.pk8";
const WITNESS: &str = "witness.pk8";
const PUBLIC: &str = "public.json";

fn held() -> io::Error {
    io::Error::other("witness state unavailable or inconsistent")
}

// Both the check and the complete reviewer directory are completion signals.
// Never publish a partial signal or replace a competing writer's evidence.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub(crate) fn publish_new(src: &File, from: &OsStr, dst: &File, to: &str) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags};
    renameat_with(src, from, dst, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub(crate) fn publish_new(_: &File, _: &OsStr, _: &File, _: &str) -> io::Result<()> {
    Err(held())
}

pub(super) fn commit_check(
    dir: &Path,
    scratch: &Path,
    id: &str,
    bytes: &[u8],
    authorize: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !valid_id(id) {
        return Err(held());
    }
    let output = format!("check-{id}.json");
    let dst = File::open(directory(dir)?)?;
    let src = File::open(scratch)?;
    guard_legacy_path(dir.join(&output))?;
    write_document(scratch, "result.json", bytes, false)?;
    // The receipt alone is not a result. Recheck after the potentially slow
    // stage and fsync. The rename is the point at which the pair is usable.
    authorize()?;
    publish_new(&src, OsStr::new("result.json"), &dst, &output)?;
    dst.sync_all()
}

pub(crate) fn directory(dir: &Path) -> io::Result<PathBuf> {
    if !dir.is_absolute() {
        return Err(held());
    }
    guard_legacy_path(dir)?;
    local::check_dir(dir, local::uid()?, false)?;
    let canonical = dir.canonicalize()?;
    if canonical.as_os_str() != dir.as_os_str() {
        return Err(held());
    }
    Ok(canonical)
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Public {
    observer_key: String,
    witness_key: String,
}

fn public(observer: &SwarmSigningKey, witness: &SwarmSigningKey) -> io::Result<Public> {
    if observer.public_key_bytes() == witness.public_key_bytes() {
        return Err(held());
    }
    Ok(Public {
        observer_key: observer.public_key_b64(),
        witness_key: witness.public_key_b64(),
    })
}

fn load(dir: &Path, name: &str) -> io::Result<SwarmSigningKey> {
    SwarmSigningKey::from_pkcs8_der(read(dir, name, 1024)?).map_err(|_| held())
}

pub(super) fn init(dir: &Path, execute: bool, use_existing_signer: bool) -> io::Result<Value> {
    let dir = directory(dir)?;
    // Fresh state only. An existing supernode can retain its private key
    // in place with an explicit opt-in. Never infer consent from a file.
    for entry in fs::read_dir(&dir)? {
        if !use_existing_signer || entry?.file_name() != WITNESS {
            return Err(held());
        }
    }
    let existing = use_existing_signer
        .then(|| load(&dir, WITNESS))
        .transpose()?;
    if !execute {
        return Ok(json!({"ok":true,"preview":true,"initialized":false}));
    }
    let observer = SwarmSigningKey::generate().map_err(|_| held())?;
    let witness = match existing {
        Some(key) => key,
        None => SwarmSigningKey::generate().map_err(|_| held())?,
    };
    let public = public(&observer, &witness)?;
    // create_new, mode 0600, fsync each file and its parent. Publish the
    // public pair last so an incomplete set cannot be opened for signing.
    write_document(&dir, OBSERVER, observer.pkcs8_der(), false)?;
    if use_existing_signer {
        if load(&dir, WITNESS)?.public_key_bytes() != witness.public_key_bytes() {
            return Err(held());
        }
    } else {
        write_document(&dir, WITNESS, witness.pkcs8_der(), false)?;
    }
    write_document(&dir, PUBLIC, &serde_json::to_vec(&public)?, false)?;
    Ok(json!({
        "ok": true, "preview": false, "initialized": true,
        "observer_key": public.observer_key, "witness_key": public.witness_key
    }))
}

pub(super) fn keys(dir: &Path) -> io::Result<(SwarmSigningKey, SwarmSigningKey)> {
    let dir = directory(dir)?;
    let observer = load(&dir, OBSERVER)?;
    let witness = load(&dir, WITNESS)?;
    let recorded: Public =
        serde_json::from_slice(&read(&dir, PUBLIC, 1024)?).map_err(|_| held())?;
    if recorded != public(&observer, &witness)? {
        return Err(held());
    }
    Ok((observer, witness))
}

pub(super) fn claim(dir: &Path, id: &str, digest: &str) -> io::Result<bool> {
    if !valid_id(id) || validate_hex32(digest, "job digest").is_err() {
        return Err(held());
    }
    let dir = directory(dir)?;
    let name = format!("claim-{id}.sha256");
    match write_document(&dir, &name, digest.as_bytes(), false) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if read(&dir, &name, 64)?.as_slice() != digest.as_bytes() {
                return Err(held());
            }
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn state() -> (tempfile::TempDir, PathBuf) {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().canonicalize().unwrap().join("witness");
        local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
        (parent, dir)
    }

    #[tokio::test]
    async fn staged_check_is_invisible_on_withdrawal_and_never_replaces_an_existing_result() {
        let (_temp, dir) = state();
        let id = "ab".repeat(16);
        let output = dir.join(format!("check-{id}.json"));
        let scratch = tempfile::tempdir_in(&dir).unwrap();
        let withdrawn = commit_check(&dir, scratch.path(), &id, b"report", || {
            assert!(!output.exists());
            assert_eq!(fs::read(scratch.path().join("result.json"))?, b"report");
            Err(held())
        });
        assert!(withdrawn.is_err());
        drop(scratch);
        assert!(!output.exists());
        let scratch = tempfile::tempdir_in(&dir).unwrap();
        commit_check(&dir, scratch.path(), &id, b"verified", || Ok(())).unwrap();
        assert!(!scratch.path().join("result.json").exists());
        assert!(commit_check(&dir, scratch.path(), &id, b"other", || Ok(())).is_err());
        assert_eq!(fs::read(output).unwrap(), b"verified");
    }

    #[tokio::test]
    async fn preview_writes_nothing_and_initialization_pins_two_distinct_keys() {
        let (_temp, dir) = state();
        assert_eq!(init(&dir, false, false).unwrap()["preview"], true);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let result = init(&dir, true, false).unwrap();
        let (observer, witness) = keys(&dir).unwrap();
        assert_ne!(observer.public_key_bytes(), witness.public_key_bytes());
        assert_eq!(result["observer_key"], observer.public_key_b64());
        assert_eq!(result["witness_key"], witness.public_key_b64());
        for name in [OBSERVER, WITNESS, PUBLIC] {
            let m = dir.join(name).symlink_metadata().unwrap();
            assert_eq!(m.mode() & 0o777, 0o600);
            assert_eq!(m.nlink(), 1);
        }
        assert!(init(&dir, true, false).is_err());
        let (again, second) = keys(&dir).unwrap();
        assert_eq!(again.public_key_bytes(), observer.public_key_bytes());
        assert_eq!(second.public_key_bytes(), witness.public_key_bytes());
        fs::rename(dir.join(WITNESS), dir.join("held.pk8")).unwrap();
        assert!(keys(&dir).is_err());
        assert!(init(&dir, true, false).is_err());
        assert!(!dir.join(WITNESS).exists());
        fs::hard_link(dir.join(OBSERVER), dir.join(WITNESS)).unwrap();
        assert!(keys(&dir).is_err());
    }

    #[tokio::test]
    async fn directory_rejects_aliases_enrollment_and_unsafe_permissions() {
        let (_temp, dir) = state();
        let alias = dir.with_file_name("alias");
        symlink(&dir, &alias).unwrap();
        assert!(init(&alias, true, false).is_err());
        assert!(directory(&dir.join("../witness")).is_err());
        assert!(directory(Path::new(".")).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(init(&dir, true, false).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(dir.join("missing"), dir.join(WITNESS)).unwrap();
        assert!(init(&dir, true, false).is_err());
        assert!(!dir.join(OBSERVER).exists());
        fs::write(dir.join(".monarr-storage-pool"), b"reserved").unwrap();
        assert!(directory(&dir).is_err());
        assert!(claim(&dir, &"1".repeat(32), &"2".repeat(64)).is_err());
    }

    #[tokio::test]
    async fn single_use_claim_survives_reopen_and_never_repairs_damaged_markers() {
        let (_temp, dir) = state();
        let id = "ab".repeat(16);
        let digest = "cd".repeat(32);
        for invalid in ["", "..", "../job", &"A".repeat(32)] {
            assert!(claim(&dir, invalid, &digest).is_err());
        }
        assert!(claim(&dir, &id, &"F".repeat(64)).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert!(claim(&dir, &id, &digest).unwrap());
        let marker = dir.join(format!("claim-{id}.sha256"));
        let inode = marker.metadata().unwrap().ino();
        assert_eq!(marker.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(!claim(&dir, &id, &digest).unwrap());
        assert!(claim(&dir, &id, &"ee".repeat(32)).is_err());
        assert_eq!(marker.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(&marker).unwrap(), digest);
        assert!(init(&dir, true, false).is_err());
        fs::write(&marker, b"partial").unwrap();
        assert!(claim(&dir, &id, &digest).is_err());
        assert_eq!(fs::read(&marker).unwrap(), b"partial");
    }

    #[tokio::test]
    async fn enrolled_signer_requires_opt_in_and_stays_in_place() {
        let (_temp, dir) = state();
        assert!(init(&dir, true, true).is_err());
        let signer = SwarmSigningKey::generate().unwrap();
        write_document(&dir, WITNESS, signer.pkcs8_der(), false).unwrap();
        let before = dir.join(WITNESS).metadata().unwrap();
        assert!(init(&dir, true, false).is_err());
        assert!(init(&dir, false, true).is_ok());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(
            init(&dir, true, true).unwrap()["witness_key"],
            signer.public_key_b64()
        );
        let after = dir.join(WITNESS).metadata().unwrap();
        assert_eq!(
            (before.ino(), before.len(), before.modified().unwrap()),
            (after.ino(), after.len(), after.modified().unwrap())
        );
        assert_eq!(
            keys(&dir).unwrap().1.public_key_bytes(),
            signer.public_key_bytes()
        );
        assert!(init(&dir, true, true).is_err());
    }
}
