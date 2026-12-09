//! Constant-time `HMAC-SHA256` signer and verifier for qBittorrent `AutoRun` completion webhooks.
//!
//! Security model:
//! - Managed `qBittorrent.conf` configures `[AutoRun] program=monarr qbit-hook --instance <id> --event finished --id %K`
//!   (no shell; qBittorrent invokes `QProcess::startDetached` directly after token splitting).
//! - The HMAC secret is ALWAYS loaded from a `0o600` file (NEVER passed via argv, because
//!   qBittorrent logs the expanded AutoRun command in `application.cpp:736`).
//! - Requests carry `X-Monarr-Timestamp` (Unix seconds) and `X-Monarr-Signature: sha256=<hex>`
//!   computed over `timestamp || "\n" || body` and checked in constant time within a `<= 30s`
//!   replay window.

use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroizing;

pub const HOOK_HEADER_TIMESTAMP: &str = "X-Monarr-Timestamp";
pub const HOOK_HEADER_SIGNATURE: &str = "X-Monarr-Signature";
pub const HOOK_SIGNATURE_PREFIX: &str = "sha256=";
pub const DEFAULT_HOOK_REPLAY_WINDOW_SECS: i64 = 30;
pub const MAX_HOOK_REPLAY_CACHE_ENTRIES: usize = 1024;
const HOOK_SECRET_BYTES: usize = 32;
const MAX_HOOK_SECRET_FILE_BYTES: u64 = 64 * 1024;

static HOOK_REPLAY_CACHE: OnceLock<Mutex<HookReplayCache>> = OnceLock::new();

/// Bounded in-memory replay cache of `(timestamp_secs, sha256_mac)` pairs consumed within
/// the 30s skew window, preventing valid captured webhooks from being replayed.
#[derive(Debug)]
pub struct HookReplayCache {
    cap: usize,
    order: VecDeque<(i64, [u8; 32])>,
    seen: HashSet<(i64, [u8; 32])>,
}

impl Default for HookReplayCache {
    fn default() -> Self {
        Self::new(MAX_HOOK_REPLAY_CACHE_ENTRIES)
    }
}

impl HookReplayCache {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            order: VecDeque::with_capacity(cap.min(256)),
            seen: HashSet::with_capacity(cap.min(256)),
        }
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    fn record_or_reject_replay(
        &mut self,
        ts: i64,
        digest: [u8; 32],
        now_secs: i64,
        window_secs: i64,
    ) -> Result<()> {
        let max_window = window_secs.clamp(0, DEFAULT_HOOK_REPLAY_WINDOW_SECS);
        // Prune expired entries outside the replay skew window.
        let mut retained = VecDeque::with_capacity(self.order.len());
        while let Some(entry) = self.order.pop_front() {
            if now_secs.saturating_sub(entry.0).abs() > max_window {
                self.seen.remove(&entry);
            } else {
                retained.push_back(entry);
            }
        }
        self.order = retained;

        let key = (ts, digest);
        if self.seen.contains(&key) {
            return Err(MonarrError::Policy(
                "qbit hook replay detected: signature already consumed within replay window".into(),
            ));
        }

        while self.seen.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            } else {
                break;
            }
        }
        self.seen.insert(key);
        self.order.push_back(key);
        Ok(())
    }
}

/// Structured event posted by `monarr qbit-hook` to `/api/v1/qbit/instances/{id}/hook`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitHookPayload {
    pub instance_id: String,
    pub event: String,
    pub torrent_id: String,
    pub info_hash_v1: Option<String>,
    pub info_hash_v2: Option<String>,
    pub category: Option<String>,
    pub emitted_at: Option<DateTime<Utc>>,
}

impl Default for QbitHookPayload {
    fn default() -> Self {
        Self {
            instance_id: String::new(),
            event: "finished".to_string(),
            torrent_id: String::new(),
            info_hash_v1: None,
            info_hash_v2: None,
            category: None,
            emitted_at: None,
        }
    }
}

fn validate_secret_path(path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Err(MonarrError::Config(
            "qbit hook secret path cannot be empty".into(),
        ));
    }
    if raw.contains('\0') {
        return Err(MonarrError::Policy(
            "qbit hook secret path contains forbidden NUL byte".into(),
        ));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "qbit hook secret path '{}' contains forbidden '..' traversal segment",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Generate a fresh 256-bit hex-encoded HMAC secret suitable for storing in a `0o600` file.
pub fn generate_hook_secret() -> Result<SecretString> {
    let rng = SystemRandom::new();
    let mut raw = [0u8; HOOK_SECRET_BYTES];
    rng.fill(&mut raw)
        .map_err(|_| MonarrError::Internal("CSPRNG failure generating qbit hook secret".into()))?;
    Ok(SecretString::new(hex::encode(raw)))
}

/// Write a hook HMAC secret atomically and strictly with `0o600` permissions on Unix
/// (never following symlinks, never group/world readable).
pub fn write_hook_secret_file(path: &Path, secret: &SecretString) -> Result<()> {
    validate_secret_path(path)?;
    let trimmed = secret.expose_secret().trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config(
            "qbit hook secret cannot be empty".into(),
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink at qbit hook secret path '{}'",
                path.display()
            )));
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut rand_bytes = [0u8; 8];
    SystemRandom::new().fill(&mut rand_bytes).map_err(|_| {
        MonarrError::Internal("CSPRNG failure generating hook secret temp name".into())
    })?;
    let tmp_path = parent.join(format!(
        ".qbit-hook.secret.tmp-{}-{}",
        std::process::id(),
        hex::encode(rand_bytes)
    ));
    struct CleanupTmp(PathBuf, bool);
    impl Drop for CleanupTmp {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_file(&self.0);
            }
        }
    }
    let mut guard = CleanupTmp(tmp_path.clone(), true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        file.write_all(trimmed.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(trimmed.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
    }
    fs::rename(&tmp_path, path)?;
    guard.1 = false;
    Ok(())
}

/// Read the hook HMAC secret from a `0o600` regular file using `O_NOFOLLOW` on Unix
/// (eliminating symlink & metadata-vs-read TOCTOU races). Fails closed on Unix if group/other
/// permission bits are set (`mode & 0o077 != 0`).
pub fn read_hook_secret_file(path: &Path) -> Result<SecretString> {
    validate_secret_path(path)?;
    let link_meta = fs::symlink_metadata(path)?;
    if link_meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(format!(
            "refusing symlink for qbit hook secret file '{}'",
            path.display()
        )));
    }

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = fs::File::open(path)?;

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "qbit hook secret path '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_HOOK_SECRET_FILE_BYTES {
        return Err(MonarrError::Policy(format!(
            "qbit hook secret file '{}' exceeds {} byte limit",
            path.display(),
            MAX_HOOK_SECRET_FILE_BYTES
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(MonarrError::Policy(format!(
                "refusing qbit hook secret file '{}' with insecure mode {:04o}; expected 0600",
                path.display(),
                mode
            )));
        }
    }
    let mut content = Zeroizing::new(String::with_capacity(128));
    file.read_to_string(&mut content)?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config(format!(
            "qbit hook secret file '{}' is empty",
            path.display()
        )));
    }
    Ok(SecretString::new(trimmed.to_string()))
}

fn build_signing_message(timestamp_secs: i64, body: &[u8]) -> Vec<u8> {
    let ts = timestamp_secs.to_string();
    let mut msg = Vec::with_capacity(ts.len() + 1 + body.len());
    msg.extend_from_slice(ts.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(body);
    msg
}

/// Sign `timestamp || "\n" || body` using `HMAC-SHA256`, returning `"sha256=<lowercase hex>"`.
pub fn sign_hook_payload(secret: &[u8], timestamp_secs: i64, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let msg = build_signing_message(timestamp_secs, body);
    let tag = hmac::sign(&key, &msg);
    format!("{HOOK_SIGNATURE_PREFIX}{}", hex::encode(tag.as_ref()))
}

/// Verify `X-Monarr-Timestamp` and `X-Monarr-Signature` in constant time with a bounded
/// replay window (`max_skew_secs`, typically [`DEFAULT_HOOK_REPLAY_WINDOW_SECS`] = `30`)
/// and reject replayed `(timestamp, signature)` pairs using a process-wide bounded cache.
pub fn verify_hook_signature(
    secret: &[u8],
    timestamp_header: &str,
    signature_header: &str,
    body: &[u8],
    now_secs: i64,
    max_skew_secs: i64,
) -> Result<()> {
    let cache = HOOK_REPLAY_CACHE.get_or_init(|| Mutex::new(HookReplayCache::default()));
    verify_hook_signature_with_cache(
        secret,
        timestamp_header,
        signature_header,
        body,
        now_secs,
        max_skew_secs,
        cache,
    )
}

/// Verify a qBittorrent hook signature against an explicit [`HookReplayCache`].
pub fn verify_hook_signature_with_cache(
    secret: &[u8],
    timestamp_header: &str,
    signature_header: &str,
    body: &[u8],
    now_secs: i64,
    max_skew_secs: i64,
    replay_cache: &Mutex<HookReplayCache>,
) -> Result<()> {
    if secret.is_empty() {
        return Err(MonarrError::Policy(
            "qbit hook secret is empty; rejecting webhook fail-closed".into(),
        ));
    }
    let ts = timestamp_header.trim().parse::<i64>().map_err(|_| {
        MonarrError::Policy("invalid X-Monarr-Timestamp header on qbit hook request".into())
    })?;
    let allowed_skew = max_skew_secs.clamp(0, DEFAULT_HOOK_REPLAY_WINDOW_SECS);
    let delta = now_secs.saturating_sub(ts).abs();
    if delta > allowed_skew {
        return Err(MonarrError::Policy(format!(
            "qbit hook timestamp outside replay window (skew={delta}s, max={allowed_skew}s)"
        )));
    }

    let sig_trimmed = signature_header.trim();
    let Some(hex_digest) = sig_trimmed.strip_prefix(HOOK_SIGNATURE_PREFIX) else {
        return Err(MonarrError::Policy(
            "invalid X-Monarr-Signature header: expected 'sha256=' prefix".into(),
        ));
    };
    let provided = hex::decode(hex_digest)
        .map_err(|_| MonarrError::Policy("invalid X-Monarr-Signature hex digest".into()))?;
    let provided_arr: [u8; 32] = provided.as_slice().try_into().map_err(|_| {
        MonarrError::Policy(
            "invalid X-Monarr-Signature length; expected 32-byte SHA-256 MAC".into(),
        )
    })?;

    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let msg = build_signing_message(ts, body);
    hmac::verify(&key, &msg, &provided_arr).map_err(|_| {
        MonarrError::Policy("qbit hook HMAC-SHA256 signature verification failed".into())
    })?;

    let mut guard = replay_cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.record_or_reject_replay(ts, provided_arr, now_secs, allowed_skew)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hook_hmac_sign_verify_and_replay_window() {
        let secret = b"super-secret-hook-key-256bit";
        let body = br#"{"instance_id":"primary","event":"finished","torrent_id":"deadbeef"}"#;
        let now = 1_796_770_000i64;
        let sig = sign_hook_payload(secret, now, body);
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), 7 + 64);

        // Exact timestamp and boundary (+/- 30s) succeed for distinct payloads/timestamps.
        let body_plus =
            br#"{"instance_id":"primary","event":"finished","torrent_id":"deadbeef02"}"#;
        let body_minus =
            br#"{"instance_id":"primary","event":"finished","torrent_id":"deadbeef03"}"#;
        let sig_plus = sign_hook_payload(secret, now, body_plus);
        let sig_minus = sign_hook_payload(secret, now, body_minus);
        verify_hook_signature(secret, &now.to_string(), &sig, body, now, 30).unwrap();
        verify_hook_signature(secret, &now.to_string(), &sig_plus, body_plus, now + 30, 30)
            .unwrap();
        verify_hook_signature(
            secret,
            &now.to_string(),
            &sig_minus,
            body_minus,
            now - 30,
            30,
        )
        .unwrap();

        // Replaying the exact same (ts, sig) within the 30s skew window is rejected!
        let replay_err = verify_hook_signature(secret, &now.to_string(), &sig, body, now + 5, 30)
            .expect_err("duplicate (ts, sig) within skew window must be rejected as replay");
        assert!(
            replay_err.to_string().contains("replay"),
            "got {replay_err}"
        );

        // Bounded replay cache evicts oldest entries at capacity without growing unboundedly.
        let bounded = Mutex::new(HookReplayCache::new(2));
        for idx in 0..3u8 {
            let b = format!(r#"{{"torrent_id":"t{idx}"}}"#);
            let s = sign_hook_payload(secret, now, b.as_bytes());
            verify_hook_signature_with_cache(
                secret,
                &now.to_string(),
                &s,
                b.as_bytes(),
                now,
                30,
                &bounded,
            )
            .unwrap();
        }
        assert_eq!(bounded.lock().unwrap().len(), 2);

        // Replay (> 30s old) and future (> 30s ahead) are rejected.
        assert!(verify_hook_signature(secret, &now.to_string(), &sig, body, now + 31, 30).is_err());
        assert!(verify_hook_signature(secret, &now.to_string(), &sig, body, now - 31, 30).is_err());

        // Caller trying to weaken window > 30s is still clamped to 30s fail-closed.
        assert!(
            verify_hook_signature(secret, &now.to_string(), &sig, body, now + 45, 300).is_err()
        );

        // Tampered body or wrong secret or missing prefix are rejected.
        assert!(
            verify_hook_signature(secret, &now.to_string(), &sig, b"tampered", now, 30).is_err()
        );
        assert!(verify_hook_signature(b"wrong", &now.to_string(), &sig, body, now, 30).is_err());
        assert!(verify_hook_signature(secret, &now.to_string(), &sig[7..], body, now, 30).is_err());
    }

    #[test]
    fn hook_secret_file_enforces_0600_and_rejects_traversal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("hook.secret");
        let secret = generate_hook_secret().unwrap();
        assert_eq!(secret.expose_secret().len(), 64);

        write_hook_secret_file(&path, &secret).unwrap();
        let loaded = read_hook_secret_file(&path).unwrap();
        assert_eq!(loaded.expose_secret(), secret.expose_secret());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                read_hook_secret_file(&path).is_err(),
                "world-readable hook secret must fail closed"
            );

            // Symlinks pointing to a 0o600 secret must fail closed via O_NOFOLLOW.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let link = dir.path().join("hook-link.secret");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(
                read_hook_secret_file(&link).is_err(),
                "symlink hook secret must fail closed"
            );
        }

        assert!(read_hook_secret_file(Path::new("/tmp/../etc/passwd")).is_err());
    }
}
