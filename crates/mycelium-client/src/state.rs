//! One installation key and one owner pin per private directory. No discovery,
//! replacement of an existing identity, profile access or writes on a read.
use super::{key_id, verify};
use mycelium_api::{Error, Grant, Invitation, Product, Result, Signed, MAX_REQUEST};
use ring::signature::Ed25519KeyPair;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};
use zeroize::Zeroizing;

const UNSAFE: Error = Error::UnsafeReaderState;

fn outside_pool(dir: &Path) -> Result<()> {
    // Keep the reader independent of the payload writer. Check both the
    // presented path and every resolved ancestor, including symlink targets.
    const MARKER: &str = ".monarr-storage-pool";
    if !dir.is_absolute() || dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(UNSAFE);
    }
    for parent in dir.ancestors() {
        if parent
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case(MARKER))
        {
            return Err(UNSAFE);
        }
        let resolved = parent.canonicalize().map_err(|_| UNSAFE)?;
        for path in resolved.ancestors() {
            match path.join(MARKER).symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                _ => return Err(UNSAFE),
            }
        }
    }
    Ok(())
}

pub(super) fn private(meta: &fs::Metadata) -> bool {
    meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o077 == 0
}

pub(super) fn directory(dir: &Path) -> Result<()> {
    let meta = dir.symlink_metadata().map_err(|_| UNSAFE)?;
    if !meta.is_dir() || !private(&meta) {
        return Err(UNSAFE);
    }
    outside_pool(dir)
}

fn read(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let file = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as _)
        .open(path)
        .map_err(|_| UNSAFE)?;
    let meta = file.metadata().map_err(|_| UNSAFE)?;
    if !meta.is_file() || !private(&meta) || meta.nlink() != 1 || meta.len() > MAX_REQUEST as u64 {
        return Err(UNSAFE);
    }
    let mut data = Zeroizing::new(Vec::with_capacity(MAX_REQUEST + 1));
    file.take((MAX_REQUEST + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| UNSAFE)?;
    if data.len() > MAX_REQUEST {
        return Err(UNSAFE);
    }
    Ok(data)
}

fn create(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    directory(dir)?;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))
        .map_err(|_| UNSAFE)?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(|_| UNSAFE)?;
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| UNSAFE)
}

fn key_name(product: Product) -> &'static str {
    match product {
        Product::Monarr => "monarr.pk8",
        Product::MonarrWeb => "monarr-web.pk8",
        Product::Mycelium => "mycelium.pk8",
    }
}

const OPERATOR_KEY: &str = "operator.pk8";

fn key(dir: &Path, name: &str) -> Result<Ed25519KeyPair> {
    directory(dir)?;
    Ed25519KeyPair::from_pkcs8(&read(&dir.join(name))?).map_err(|_| UNSAFE)
}

/// Only the local Web host sees the authenticated user ID. A dedicated
/// installation produces a stable subject that changes with its key.
pub(super) fn web_subject(key: &Ed25519KeyPair, user_id: &str) -> Result<String> {
    if user_id.is_empty()
        || user_id.len() > 256
        || user_id.trim() != user_id
        || user_id.chars().any(char::is_control)
    {
        return Err(Error::ReaderDenied);
    }
    let message = format!("mycelium.reader.v1.web.subject\0{user_id}");
    Ok(mycelium_api::digest(key.sign(message.as_bytes()).as_ref())[..32].to_owned())
}

/// Display only the installation and subject to be checked on the owner.
/// This neither contacts the owner nor creates a grant.
pub fn web_identity(dir: &Path, user_id: &str) -> Result<(String, String)> {
    let key = key(dir, key_name(Product::MonarrWeb))?;
    Ok((key_id(&key), web_subject(&key, user_id)?))
}

/// Create an installation in a new directory. Only the public key leaves it.
pub fn init(dir: &Path, product: Product) -> Result<String> {
    init_key(dir, key_name(product))
}

/// Create the operator's independent signing key outside both host installations.
pub fn init_operator(dir: &Path) -> Result<String> {
    init_key(dir, OPERATOR_KEY)
}

fn init_key(dir: &Path, name: &str) -> Result<String> {
    if !dir.is_absolute()
        || dir
            .file_name()
            .is_none_or(|s| s.eq_ignore_ascii_case(".monarr-storage-pool"))
    {
        return Err(UNSAFE);
    }
    outside_pool(dir.parent().ok_or(UNSAFE)?)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|_| UNSAFE)?;
    let doc =
        Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).map_err(|_| UNSAFE)?;
    create(dir, name, doc.as_ref())?;
    Ok(key_id(&key(dir, name)?))
}

/// Inspect before confirming. The administrator must independently compare
/// the displayed challenge and activate this acceptance on the owner socket.
pub fn pair(dir: &Path, offer: &Invitation, confirm: Option<&str>) -> Result<Option<String>> {
    let grant = &offer.invitation.body;
    let key = key(dir, key_name(grant.product))?;
    if grant.client != key_id(&key) {
        return Err(Error::InvalidInvitation);
    }
    Ok(confirm_pin(dir, "grant.json", offer, confirm)?
        .then(|| super::sign(&key, &grant.acceptance())))
}

/// Each pin is the exact signed delegation that this operator confirmed.
/// Keep separate pins across installations, even for the same product.
pub fn authorize_operator(
    dir: &Path,
    offer: &Invitation,
    confirm: Option<&str>,
) -> Result<Option<String>> {
    let grant = &offer.invitation.body;
    let key = key(dir, OPERATOR_KEY)?;
    if grant.follow_operator.as_deref() != Some(key_id(&key).as_str()) {
        return Err(Error::OperatorDenied);
    }
    Ok(
        confirm_pin(dir, &format!("{}.json", grant.id), offer, confirm)?
            .then(|| super::sign(&key, &grant.operator_acceptance())),
    )
}

fn confirm_pin(dir: &Path, name: &str, offer: &Invitation, confirm: Option<&str>) -> Result<bool> {
    let grant = &offer.invitation.body;
    let now = mycelium_api::now()?;
    if !offer.ok
        || !grant.valid()
        || !verify(&grant.profile, &offer.invitation)
        || grant.challenge() != offer.challenge
        || grant.confirm_by <= now
        || grant.confirm_by > now.saturating_add(mycelium_api::PAIR_SECONDS)
    {
        return Err(Error::InvalidInvitation);
    }
    let Some(code) = confirm else {
        return Ok(false);
    };
    if code != offer.challenge {
        return Err(Error::InvalidInvitation);
    }
    let bytes = serde_json::to_vec(&offer.invitation).map_err(|_| UNSAFE)?;
    let path = dir.join(name);
    if path.try_exists().map_err(|_| UNSAFE)? {
        if *read(&path)? != bytes {
            return Err(UNSAFE);
        }
    } else {
        create(dir, name, &bytes)?;
    }
    Ok(true)
}

fn pin(path: &Path, product: Product) -> Result<Grant> {
    let signed: Signed<Grant> = serde_json::from_slice(&read(path)?).map_err(|_| UNSAFE)?;
    if !signed.body.valid()
        || signed.body.product != product
        || !verify(&signed.body.profile, &signed)
    {
        return Err(UNSAFE);
    }
    Ok(signed.body)
}

pub(super) fn load(dir: &Path, product: Product) -> Result<(Ed25519KeyPair, Grant)> {
    let key = key(dir, key_name(product))?;
    let grant = pin(&dir.join("grant.json"), product)?;
    if grant.client != key_id(&key) {
        return Err(UNSAFE);
    }
    Ok((key, grant))
}

pub(super) fn operator(path: &Path, product: Product) -> Result<(Ed25519KeyPair, Grant)> {
    let key = key(path.parent().ok_or(UNSAFE)?, OPERATOR_KEY)?;
    let grant = pin(path, product)?;
    if grant.follow_operator.as_deref() != Some(key_id(&key).as_str())
        || path
            .file_name()
            .is_none_or(|name| name != std::ffi::OsStr::new(&format!("{}.json", grant.id)))
    {
        return Err(Error::OperatorDenied);
    }
    Ok((key, grant))
}
