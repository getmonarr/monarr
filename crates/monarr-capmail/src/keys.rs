//! Persistent Ed25519 key custody and signature verification via `ring`.

use anyhow::{anyhow, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD as B64STD, URL_SAFE_NO_PAD as B64URL},
    Engine as _,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use zeroize::Zeroizing;

const MAX_KEY_FILE_BYTES: usize = 4096;
/// Canonical Ed25519 field prime `p = 2^255 - 19` in little-endian bytes.
const ED25519_P_LE: [u8; 32] = [
    0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
];
/// `p - 1 = 2^255 - 20` (order-2 point `y = -1`) in little-endian bytes.
const ED25519_P_MINUS_1_LE: [u8; 32] = [
    0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
];
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// In-memory and persistent Ed25519 signing identity backed by `ring::signature::Ed25519KeyPair`
/// and zeroized PKCS#8 v2 DER bytes.
pub struct DaemonEd25519Key {
    pair: Ed25519KeyPair,
    pkcs8_der: Zeroizing<Vec<u8>>,
}

impl Clone for DaemonEd25519Key {
    fn clone(&self) -> Self {
        let pair = Ed25519KeyPair::from_pkcs8(&self.pkcs8_der)
            .expect("DaemonEd25519Key holds validated PKCS#8 DER");
        Self {
            pair,
            pkcs8_der: self.pkcs8_der.clone(),
        }
    }
}

impl fmt::Debug for DaemonEd25519Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonEd25519Key")
            .field("public_key_b64", &self.public_key_b64())
            .field("pkcs8_der", &"[REDACTED]")
            .finish()
    }
}

impl DaemonEd25519Key {
    /// Generate a fresh Ed25519 keypair using the OS CSPRNG.
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| anyhow!("CSPRNG failure generating Ed25519 PKCS#8 keypair"))?;
        Self::from_pkcs8_der(Zeroizing::new(doc.as_ref().to_vec()))
    }

    /// Construct from PKCS#8 DER bytes (validated strictly by `ring`).
    pub fn from_pkcs8_der(pkcs8_der: Zeroizing<Vec<u8>>) -> Result<Self> {
        let pair = Ed25519KeyPair::from_pkcs8(&pkcs8_der)
            .map_err(|e| anyhow!("invalid Ed25519 PKCS#8 DER key: {e}"))?;
        if pair.public_key().as_ref().len() != 32 {
            return Err(anyhow!("unexpected Ed25519 public key length"));
        }
        Ok(Self { pair, pkcs8_der })
    }

    /// Return the raw 32-byte Ed25519 verifying key (matching `ed25519_dalek::VerifyingKey`).
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("validated 32-byte Ed25519 public key")
    }

    /// Return the URL-safe unpadded base64 encoding of the raw 32-byte verifying key.
    pub fn public_key_b64(&self) -> String {
        B64URL.encode(self.public_key_bytes())
    }

    /// Sign `msg` deterministically with Ed25519, returning the 64-byte raw signature.
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.pair
            .sign(msg)
            .as_ref()
            .try_into()
            .expect("Ed25519 signature is 64 bytes")
    }

    /// Sign `msg` and return the URL-safe unpadded base64 signature.
    pub fn sign_b64(&self, msg: &[u8]) -> String {
        B64URL.encode(self.sign(msg))
    }
}

/// Load an existing Ed25519 PKCS#8 key at `path` or atomically generate and persist one
/// with `0o700` parent directories and `0o600` file permissions.
///
/// Symlinks at `path` or any newly traversed parent directory are rejected fail-closed,
/// and temporary writes use `O_CREAT | O_EXCL | O_NOFOLLOW` with `sync_all()` + atomic
/// rename + parent-directory fsync.
pub fn load_or_create_key_0600(path: &Path) -> Result<DaemonEd25519Key> {
    if path.as_os_str().is_empty() {
        return Err(anyhow!("Ed25519 key path must not be empty"));
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Ed25519 key path missing valid file name"))?;

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    ensure_parent_dir_0700(parent)?;

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(anyhow!(
                    "refusing symlinked Ed25519 key path '{}'",
                    path.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(anyhow!(
                    "Ed25519 key path '{}' is not a regular file",
                    path.display()
                ));
            }
            read_existing_key_nofollow(path)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let key = DaemonEd25519Key::generate()?;
            write_key_atomic_0600(parent, path, file_name, &key.pkcs8_der)?;
            Ok(key)
        }
        Err(err) => Err(err).with_context(|| format!("inspect key path '{}'", path.display())),
    }
}

fn ensure_parent_dir_0700(parent: &Path) -> Result<()> {
    // Walk up only as far as needed to find the first existing directory, rejecting any
    // symlink along the created/checked suffix without rejecting OS root symlinks like `/var` on macOS.
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cursor = parent.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(anyhow!(
                        "refusing symlinked key parent directory '{}'",
                        cursor.display()
                    ));
                }
                if !meta.file_type().is_dir() {
                    return Err(anyhow!(
                        "key parent path '{}' is not a directory",
                        cursor.display()
                    ));
                }
                break;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                missing.push(cursor.clone());
                let Some(next) = cursor.parent() else {
                    return Err(anyhow!(
                        "cannot resolve existing ancestor for '{}'",
                        parent.display()
                    ));
                };
                if next.as_os_str().is_empty() {
                    break;
                }
                cursor = next.to_path_buf();
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("inspect directory '{}'", cursor.display()));
            }
        }
    }

    for dir in missing.into_iter().rev() {
        create_dir_0700(&dir)?;
    }
    Ok(())
}

fn create_dir_0700(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("set 0700 permissions on '{}'", dir.display()))?;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(dir)?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(anyhow!(
                        "refusing non-directory or symlink at '{}'",
                        dir.display()
                    ));
                }
            }
            Err(err) => {
                return Err(err).with_context(|| format!("create dir '{}'", dir.display()));
            }
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn read_existing_key_nofollow(path: &Path) -> Result<DaemonEd25519Key> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("open Ed25519 key '{}'", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("stat opened Ed25519 key '{}'", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(anyhow!(
            "opened Ed25519 key '{}' is not a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| format!("tighten permissions on '{}'", path.display()))?;
        }
    }
    if meta.len() > MAX_KEY_FILE_BYTES as u64 {
        return Err(anyhow!(
            "Ed25519 key '{}' exceeds maximum expected size",
            path.display()
        ));
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(meta.len() as usize));
    let mut limited = file.take((MAX_KEY_FILE_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .with_context(|| format!("read Ed25519 key '{}'", path.display()))?;
    if buf.len() > MAX_KEY_FILE_BYTES {
        return Err(anyhow!(
            "Ed25519 key '{}' exceeds maximum expected size",
            path.display()
        ));
    }
    DaemonEd25519Key::from_pkcs8_der(buf)
}

fn write_key_atomic_0600(
    parent: &Path,
    target: &Path,
    file_name: &str,
    pkcs8_der: &[u8],
) -> Result<()> {
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }

    let mut file = opts
        .open(&tmp_path)
        .with_context(|| format!("create temp key file '{}'", tmp_path.display()))?;

    let write_res: Result<()> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(pkcs8_der)?;
        file.sync_all()?;
        Ok(())
    })();

    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("write temp key '{}'", tmp_path.display()));
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("atomically rename key '{}'", target.display()));
    }

    sync_parent_dir(parent)?;
    Ok(())
}

fn sync_parent_dir(parent: &Path) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let dir = opts
        .open(parent)
        .with_context(|| format!("open parent dir '{}' for fsync", parent.display()))?;
    match dir.sync_all() {
        Ok(()) => Ok(()),
        // Some virtual filesystems (e.g. tmpfs/proc/fuse mounts) reject fsync on dir fds with EINVAL.
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) => Ok(()),
        Err(err) => Err(err).with_context(|| format!("fsync parent dir '{}'", parent.display())),
    }
}

/// Reject non-canonical (`y >= p`) and small-order/degenerate Ed25519 compressed public keys
/// (`[0; 32]`, `[0, ..., 0x80]`, `[1, 0, ...]`, `[1, 0, ..., 0x80]`, `y = p - 1`).
pub fn validate_ed25519_pubkey_bytes(key: &[u8; 32]) -> Result<()> {
    let mut y = *key;
    y[31] &= 0x7f;
    // Compare little-endian 255-bit integer `y` against `p = 2^255 - 19`.
    let y_ge_p = (0..32)
        .rev()
        .find_map(|i| match y[i].cmp(&ED25519_P_LE[i]) {
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(true),
            std::cmp::Ordering::Less => Some(false),
        })
        .unwrap_or(true);
    if y_ge_p {
        return Err(anyhow!(
            "non-canonical Ed25519 verifying key (y >= p) rejected"
        ));
    }
    let is_y_zero = y.iter().all(|&b| b == 0);
    let is_y_one = y[0] == 1 && y[1..].iter().all(|&b| b == 0);
    let is_y_neg_one = y == ED25519_P_MINUS_1_LE;
    if is_y_zero || is_y_one || is_y_neg_one {
        return Err(anyhow!(
            "degenerate or small-order Ed25519 verifying key rejected"
        ));
    }
    Ok(())
}

/// Decode a base64url (or standard base64) 32-byte Ed25519 verifying key.
pub fn decode_ed25519_pubkey_b64(b64: &str) -> Result<[u8; 32]> {
    let trimmed = b64.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty Ed25519 verifying key"));
    }
    let bytes = B64URL
        .decode(trimmed.as_bytes())
        .or_else(|_| B64STD.decode(trimmed.as_bytes()))
        .context("invalid base64 Ed25519 verifying key")?;
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("Ed25519 verifying key must be 32 bytes"))?;
    validate_ed25519_pubkey_bytes(&key)?;
    Ok(key)
}

/// Verify an unpadded base64url Ed25519 signature over `message` using a raw 32-byte public key.
pub fn verify_ed25519_bytes(pubkey: &[u8; 32], message: &[u8], signature_b64: &str) -> Result<()> {
    validate_ed25519_pubkey_bytes(pubkey)?;
    let sig_bytes = B64URL
        .decode(signature_b64.trim().as_bytes())
        .map_err(|e| anyhow!("invalid base64url Ed25519 signature: {e}"))?;
    if sig_bytes.len() != 64 {
        return Err(anyhow!("Ed25519 signature must be 64 bytes"));
    }
    UnparsedPublicKey::new(&ED25519, pubkey)
        .verify(message, &sig_bytes)
        .map_err(|_| anyhow!("Ed25519 signature verification failed"))
}

/// Verify an unpadded base64url Ed25519 signature over `message` using a base64url/base64 public key.
pub fn verify_ed25519_b64(public_key_b64: &str, message: &[u8], signature_b64: &str) -> Result<()> {
    let pubkey = decode_ed25519_pubkey_b64(public_key_b64)?;
    verify_ed25519_bytes(&pubkey, message, signature_b64)
}
