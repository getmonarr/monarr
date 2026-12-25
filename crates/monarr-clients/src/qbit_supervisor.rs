//! Safe (`#![forbid(unsafe_code)]`) bare-metal supervisor & pinned release manifest for
//! unmodified `qbittorrent-nox` `v5.3.1` (`WebAPI 2.16.2`).
//!
//! Key safety invariants:
//! - **Zero `unsafe` blocks**: uses `setsid` executable wrapper (when available) or direct
//!   `std::process::Command` with detached stdio + PID/cmdline adoption lockfile so active
//!   seeding survives `monarr` restarts cleanly.
//! - **Single-`SIGTERM`-only shutdown**: `qbittorrent`'s `src/app/signalhandler.cpp:95-129`
//!   resets `SIGTERM` to `SIG_DFL` immediately after the first signal; sending a second `SIGTERM`
//!   abruptly terminates the process mid-`torrents.db` flush! [`SingleSigtermTracker`] guarantees
//!   at most ONE `SIGTERM` is ever sent to a given PID.
//! - **Whitelist-Gated Upgrade Guard**: blocks prereleases (`alpha|beta|rc|dev|git`) and any
//!   unpinned/unapproved version (such as `v5.4.0`), verifies every active strict-whitelist
//!   tracker (BTN/PTP), verifies SHA-256 digest before atomic swap, and preserves `<bin>.prev`
//!   for instant rollback.

use crate::{
    validate_btn_external_client, validate_ptp_external_client,
    validate_strict_whitelist_client_for_tracker,
};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use monarr_core::{MonarrError, Result};
use monarr_kernel::http::{validate_http_url_with_policy, IpScopePolicy};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_BINARY_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const BINARY_INSTALL_FS_TIMEOUT: Duration = Duration::from_secs(60);
const BINARY_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub const SIGTERM_DRAIN_MARKER_TTL_SECS: u64 = 45 * 60;

pub const PINNED_QBIT_VERSION: &str = "5.3.1";
pub const PINNED_QBIT_WEBAPI_VERSION: &str = "2.16.2";
pub const PINNED_QBIT_PEER_ID_PREFIX: &str = "-qB5310-";
pub const PINNED_QBIT_USER_AGENT: &str = "qBittorrent/5.3.1";
pub const PINNED_QBIT_SOURCE_SHA256: &str =
    "426da2ff89f4e9642e5ed1f2ce2d3c6e14f85a663fa9ffbe79692aca0a5e978f";
pub const PINNED_QBIT_SOURCE_BYTES: u64 = 5_746_456;
pub const PINNED_GLUETUN_IMAGE: &str =
    "qmcgaw/gluetun:v3.41.3@sha256:fa19cc76b2af13d57a8d3dc3066f2ada061b1c761b8aecf989b3877c0486e027";
pub const PINNED_APPROVED_VERSIONS: &[&str] = &["5.3.1"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QbitBinaryArtifact {
    pub qbit_version: String,
    pub release_tag: String,
    pub lt_series: String,
    pub arch: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub prerelease_channel: bool,
    pub qbit_patches: u32,
    pub libtorrent_patches: u32,
    pub btn_approved: bool,
    pub ptp_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QbitDockerArtifact {
    pub image: String,
    pub tag: String,
    pub digest: String,
    pub lt_series: String,
    pub btn_approved: bool,
    pub ptp_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QbitReleaseManifest {
    pub qbit_version: String,
    pub webapi_version: String,
    pub peer_id_prefix: String,
    pub user_agent: String,
    pub license: String,
    pub source_tarball_url: String,
    pub source_tarball_bytes: u64,
    pub source_tarball_sha256: String,
    pub gluetun_image: String,
    pub static_binaries: Vec<QbitBinaryArtifact>,
    pub docker_images: Vec<QbitDockerArtifact>,
}

/// Exact verified `release-5.3.1` (`2026-11-24`) SHA-256 manifest.
pub fn pinned_v531_manifest() -> QbitReleaseManifest {
    let base = "https://github.com/userdocs/qbittorrent-nox-static/releases/download";
    QbitReleaseManifest {
        qbit_version: PINNED_QBIT_VERSION.into(),
        webapi_version: PINNED_QBIT_WEBAPI_VERSION.into(),
        peer_id_prefix: PINNED_QBIT_PEER_ID_PREFIX.into(),
        user_agent: PINNED_QBIT_USER_AGENT.into(),
        license: "GPL-3.0-or-later (binary) / GPL-2.0-or-later (source) with OpenSSL exception"
            .into(),
        source_tarball_url: "https://github.com/qbittorrent/qBittorrent/releases/download/release-5.3.1/qbittorrent-5.3.1.tar.xz".into(),
        source_tarball_bytes: PINNED_QBIT_SOURCE_BYTES,
        source_tarball_sha256: PINNED_QBIT_SOURCE_SHA256.into(),
        gluetun_image: PINNED_GLUETUN_IMAGE.into(),
        static_binaries: vec![
            QbitBinaryArtifact {
                qbit_version: "5.3.1".into(),
                release_tag: "release-5.3.1_v2.1.3".into(),
                lt_series: "2.1.3".into(),
                arch: "x86_64".into(),
                url: format!("{base}/release-5.3.1_v2.1.3/x86_64-qbittorrent-nox"),
                size_bytes: 72_780_672,
                sha256: "afbea1e33bf91e32492a63ed2b193c9c9354b8a96f2a43292b15822ab3c6ee46".into(),
                prerelease_channel: false,
                qbit_patches: 0,
                libtorrent_patches: 0,
                btn_approved: true,
                ptp_approved: true,
            },
            QbitBinaryArtifact {
                qbit_version: "5.3.1".into(),
                release_tag: "release-5.3.1_v2.1.3".into(),
                lt_series: "2.1.3".into(),
                arch: "aarch64".into(),
                url: format!("{base}/release-5.3.1_v2.1.3/aarch64-qbittorrent-nox"),
                size_bytes: 70_058_584,
                sha256: "35ffb504f6a9de7ad16e44b6d808dbb9756cf812f8093d03f6fe4e64a1c0bef8".into(),
                prerelease_channel: false,
                qbit_patches: 0,
                libtorrent_patches: 0,
                btn_approved: true,
                ptp_approved: true,
            },
            QbitBinaryArtifact {
                qbit_version: "5.3.1".into(),
                release_tag: "release-5.3.1_v2.0.16".into(),
                lt_series: "2.0.16".into(),
                arch: "x86_64".into(),
                url: format!("{base}/release-5.3.1_v2.0.16/x86_64-qbittorrent-nox"),
                size_bytes: 69_281_216,
                sha256: "94635ccc2833bf94d456b5ab592c0a70772a66e1a2520d31e66bdbda11c4a92b".into(),
                prerelease_channel: true,
                qbit_patches: 0,
                libtorrent_patches: 0,
                btn_approved: true,
                ptp_approved: true,
            },
            QbitBinaryArtifact {
                qbit_version: "5.3.1".into(),
                release_tag: "release-5.3.1_v2.0.16".into(),
                lt_series: "2.0.16".into(),
                arch: "aarch64".into(),
                url: format!("{base}/release-5.3.1_v2.0.16/aarch64-qbittorrent-nox"),
                size_bytes: 66_956_856,
                sha256: "ef56b381c58cec6962c2c4fcb9e95921e4dfdbd37a931d16e1c5b212873a7fea".into(),
                prerelease_channel: true,
                qbit_patches: 0,
                libtorrent_patches: 0,
                btn_approved: true,
                ptp_approved: true,
            },
            QbitBinaryArtifact {
                qbit_version: "5.3.1".into(),
                release_tag: "release-5.3.1_v1.2.20".into(),
                lt_series: "1.2.20".into(),
                arch: "x86_64".into(),
                url: format!("{base}/release-5.3.1_v1.2.20/x86_64-qbittorrent-nox"),
                size_bytes: 69_362_648,
                sha256: "fcb61b796e59b1a4a590d2d07218e379f22e80ea8d1bfe9113316ea46cb6b9f6".into(),
                prerelease_channel: true,
                qbit_patches: 0,
                libtorrent_patches: 1,
                btn_approved: true,
                ptp_approved: true,
            },
            QbitBinaryArtifact {
                qbit_version: "5.3.1".into(),
                release_tag: "release-5.3.1_v1.2.20".into(),
                lt_series: "1.2.20".into(),
                arch: "aarch64".into(),
                url: format!("{base}/release-5.3.1_v1.2.20/aarch64-qbittorrent-nox"),
                size_bytes: 67_181_096,
                sha256: "38046537b08959438900d04adc7071cf60bd389a62ed567cf3c8016a282706d8".into(),
                prerelease_channel: true,
                qbit_patches: 0,
                libtorrent_patches: 1,
                btn_approved: true,
                ptp_approved: true,
            },
        ],
        docker_images: vec![
            QbitDockerArtifact {
                image: "qbittorrentofficial/qbittorrent-nox".into(),
                tag: "5.3.1-1".into(),
                digest: "sha256:e1f616788e97894585e831da5a104aa09c6d91526fd00d5d931fff047dc3d8bf"
                    .into(),
                lt_series: "2.1".into(),
                btn_approved: true,
                ptp_approved: true,
            },
            QbitDockerArtifact {
                image: "qbittorrentofficial/qbittorrent-nox".into(),
                tag: "5.3.1-lt1-1".into(),
                digest: "sha256:ffef2b46308856f7badc5956755114646a33e2ce1d2137cbc4f6fe54a3cc2be5"
                    .into(),
                lt_series: "1.2".into(),
                btn_approved: true,
                ptp_approved: true,
            },
        ],
    }
}

/// Normalize target arch aliases (`amd64` -> `x86_64`, `arm64` -> `aarch64`) and look up a pinned binary.
pub fn lookup_pinned_artifact(arch: &str, lt_series: Option<&str>) -> Option<QbitBinaryArtifact> {
    let arch_low = arch.trim().to_ascii_lowercase();
    let norm_arch = match arch_low.as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => other,
    };
    let want_lt = match lt_series.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("2.1") | Some("2.1.3") | Some("v2") | Some("lt2") => "2.1.3",
        Some("2.0") | Some("2.0.16") => "2.0.16",
        Some("1.2") | Some("1.2.20") | Some("v1") | Some("lt1") => "1.2.20",
        Some(other) => other,
    };
    pinned_v531_manifest()
        .static_binaries
        .into_iter()
        .find(|a| a.arch == norm_arch && a.lt_series == want_lt)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QbitUpgradeDecision {
    pub allowed: bool,
    pub target_version: String,
    pub active_strict_trackers: Vec<String>,
    pub blocking_reasons: Vec<String>,
    pub rollback_binary: Option<PathBuf>,
}

/// Fail-closed Whitelist-Gated Upgrade Guard:
/// 1. Hard-rejects prereleases (`alpha|beta|rc|dev|git|...`).
/// 2. Requires exact version match against `manifest_approved_versions` (blocks e.g. `v5.4.0`).
/// 3. Requires approval on EVERY active strict-whitelist tracker (or both BTN & PTP by default).
pub fn evaluate_upgrade_guard(
    target_version: &str,
    active_strict_trackers: &[String],
    manifest_approved_versions: &[&str],
    binary_path: Option<&Path>,
) -> QbitUpgradeDecision {
    let trimmed = target_version.trim();
    let normalized = trimmed
        .strip_prefix(['v', 'V'])
        .unwrap_or(trimmed)
        .to_string();
    let mut blocking_reasons = Vec::new();

    if normalized.is_empty() {
        blocking_reasons.push("target qBittorrent version cannot be empty".into());
    } else if crate::is_strict_prerelease_version(trimmed) {
        blocking_reasons.push(format!(
            "prerelease/development or malformed version '{target_version}' is strictly blocked by upgrade guard"
        ));
    }

    let in_manifest = manifest_approved_versions.iter().any(|v| {
        v.trim()
            .trim_start_matches(['v', 'V'])
            .eq_ignore_ascii_case(&normalized)
    });
    if !in_manifest {
        blocking_reasons.push(format!(
            "version '{target_version}' is not in the pinned approved release manifest ({})",
            manifest_approved_versions.join(", ")
        ));
    }

    let has_strict_tracker = active_strict_trackers.iter().any(|t| {
        crate::extract_tracker_host(t)
            .is_some_and(|h| crate::is_strict_whitelist_tracker_domain(&h))
    });
    if !has_strict_tracker {
        if let Err(e) = validate_btn_external_client("qBittorrent", target_version) {
            blocking_reasons.push(format!("BTN whitelist check failed: {e}"));
        }
        if let Err(e) = validate_ptp_external_client("qBittorrent", target_version) {
            blocking_reasons.push(format!("PTP whitelist check failed: {e}"));
        }
    } else {
        for tracker in active_strict_trackers {
            if let Err(e) =
                validate_strict_whitelist_client_for_tracker(tracker, "qBittorrent", target_version)
            {
                blocking_reasons.push(format!("tracker '{tracker}' rejected target: {e}"));
            }
        }
    }

    let rollback_binary = binary_path.map(rollback_path_for).filter(|p| p.exists());
    QbitUpgradeDecision {
        allowed: blocking_reasons.is_empty(),
        target_version: target_version.trim().to_string(),
        active_strict_trackers: active_strict_trackers.to_vec(),
        blocking_reasons,
        rollback_binary,
    }
}

pub fn rollback_path_for(binary_path: &Path) -> PathBuf {
    let mut os = binary_path.as_os_str().to_os_string();
    os.push(".prev");
    PathBuf::from(os)
}

fn validate_path_clean(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(MonarrError::Policy(format!(
            "{label} is empty or contains NUL byte"
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "{label} '{}' contains forbidden '..' traversal segment",
                path.display()
            )));
        }
    }
    Ok(())
}

fn digests_equal_ct(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_expected_sha256_hex(expected_hex: &str) -> Result<(String, Vec<u8>)> {
    let trimmed = expected_hex.trim();
    let expected_clean = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    let expected_bytes = hex::decode(expected_clean).map_err(|_| {
        MonarrError::Config(format!("invalid expected sha256 hex '{expected_hex}'"))
    })?;
    if expected_bytes.len() != 32 {
        return Err(MonarrError::Config(
            "expected sha256 digest must be 32 bytes (64 hex chars)".into(),
        ));
    }
    Ok((expected_clean.to_ascii_lowercase(), expected_bytes))
}

/// Stream a file in 64 KiB chunks and verify its SHA-256 digest in constant time.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<String> {
    validate_path_clean(path, "file_path")?;
    let (expected_clean, expected_bytes) = parse_expected_sha256_hex(expected_hex)?;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hasher.finalize();
    if !digests_equal_ct(actual.as_slice(), &expected_bytes) {
        return Err(MonarrError::Policy(format!(
            "SHA-256 mismatch for '{}': expected {expected_clean}, got {}",
            path.display(),
            hex::encode(actual)
        )));
    }
    Ok(hex::encode(actual))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitInstallResult {
    pub binary_path: PathBuf,
    pub rollback_path: Option<PathBuf>,
    pub size_bytes: u64,
    pub sha256: String,
    pub reported_version: Option<String>,
}

/// Stream-download a pinned `qbittorrent-nox` binary over `https://`, verify exact SHA-256
/// (+ optional size, capped at [`DEFAULT_MAX_BINARY_DOWNLOAD_BYTES`]), preserve any existing
/// binary at `<dest_path>.prev`, and atomically swap into place.
pub async fn download_and_verify_binary(
    client: &reqwest::Client,
    url: &str,
    dest_path: &Path,
    expected_sha256: &str,
    expected_size: Option<u64>,
) -> Result<QbitInstallResult> {
    download_and_verify_binary_inner(
        client,
        url,
        dest_path,
        expected_sha256,
        expected_size,
        false,
    )
    .await
}

/// Integration-test helper permitting plain `http://` ONLY to loopback (`127.0.0.1` / `::1`).
#[doc(hidden)]
pub async fn download_and_verify_binary_loopback_http_for_test(
    client: &reqwest::Client,
    url: &str,
    dest_path: &Path,
    expected_sha256: &str,
    expected_size: Option<u64>,
) -> Result<QbitInstallResult> {
    download_and_verify_binary_inner(client, url, dest_path, expected_sha256, expected_size, true)
        .await
}

async fn download_and_verify_binary_inner(
    client: &reqwest::Client,
    url: &str,
    dest_path: &Path,
    expected_sha256: &str,
    expected_size: Option<u64>,
    allow_loopback_http: bool,
) -> Result<QbitInstallResult> {
    use tokio::io::AsyncWriteExt as _;

    validate_path_clean(dest_path, "binary_path")?;
    let (expected_clean, expected_bytes) = parse_expected_sha256_hex(expected_sha256)?;
    let validate_download_url = |raw: &str| -> Result<reqwest::Url> {
        let parsed =
            validate_http_url_with_policy(raw, IpScopePolicy::AllowPrivateButBlockMetadata)?;
        let is_loopback_http = allow_loopback_http
            && parsed.scheme() == "http"
            && parsed
                .host_str()
                .map(|h| h.trim_matches(['[', ']']))
                .and_then(|h| h.parse::<std::net::IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback());
        if parsed.scheme() != "https" && !is_loopback_http {
            return Err(MonarrError::Policy(format!(
                "refusing binary download with unsupported scheme '{}'; https:// is required",
                parsed.scheme()
            )));
        }
        Ok(parsed)
    };
    let mut current_url = validate_download_url(url)?;

    let max_download_bytes = expected_size.unwrap_or(DEFAULT_MAX_BINARY_DOWNLOAD_BYTES);

    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }

    let mut rand_bytes = [0u8; 8];
    SystemRandom::new().fill(&mut rand_bytes).map_err(|_| {
        MonarrError::Internal("CSPRNG failure generating binary download temp name".into())
    })?;
    let mut part_os = dest_path.as_os_str().to_os_string();
    part_os.push(format!(
        ".part-{}-{}",
        std::process::id(),
        hex::encode(rand_bytes)
    ));
    let part_path = PathBuf::from(part_os);

    struct CleanupPart(PathBuf, bool);
    impl Drop for CleanupPart {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_file(&self.0);
            }
        }
    }
    let mut guard = CleanupPart(part_path.clone(), true);

    let resp = {
        const MAX_REDIRECTS: usize = 5;
        let mut hops = 0usize;
        loop {
            let r =
                client.get(current_url.clone()).send().await.map_err(|e| {
                    MonarrError::Network(format!("qbit binary download failed: {e}"))
                })?;
            // Re-validate final URL even if caller passed a redirect-following client.
            let _ = validate_download_url(r.url().as_str())?;
            if r.status().is_redirection() {
                if hops >= MAX_REDIRECTS {
                    return Err(MonarrError::Policy(
                        "qbit binary download exceeded maximum redirect hops".into(),
                    ));
                }
                let loc = r
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        MonarrError::Policy(
                            "qbit binary download redirect missing Location header".into(),
                        )
                    })?;
                let next = current_url.join(loc).map_err(|_| {
                    MonarrError::Policy("qbit binary download invalid redirect URL".into())
                })?;
                current_url = validate_download_url(next.as_str())?;
                hops += 1;
                continue;
            }
            break r;
        }
    };
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "qbit binary download HTTP {}",
            resp.status()
        )));
    }
    if let Some(content_len) = resp.content_length() {
        if content_len > max_download_bytes {
            return Err(MonarrError::Policy(format!(
                "qbit binary Content-Length ({content_len} bytes) exceeds maximum allowed size ({max_download_bytes} bytes)"
            )));
        }
    }

    let mut out_file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&part_path)
        .await?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let data =
            chunk.map_err(|e| MonarrError::Network(format!("qbit binary stream error: {e}")))?;
        total = total.saturating_add(data.len() as u64);
        if total > max_download_bytes {
            return Err(MonarrError::Policy(format!(
                "qbit binary download exceeded maximum allowed size ({total} > {max_download_bytes} bytes)"
            )));
        }
        hasher.update(&data);
        out_file.write_all(&data).await?;
    }
    out_file.sync_all().await?;
    drop(out_file);

    if let Some(exp) = expected_size {
        if total != exp {
            return Err(MonarrError::Policy(format!(
                "qbit binary download size mismatch: expected {exp} bytes, got {total}"
            )));
        }
    }

    let actual = hasher.finalize();
    if !digests_equal_ct(actual.as_slice(), &expected_bytes) {
        return Err(MonarrError::Policy(format!(
            "downloaded qbit binary SHA-256 mismatch: expected {expected_clean}, got {}",
            hex::encode(actual)
        )));
    }

    let part_for_install = part_path.clone();
    let dest_for_install = dest_path.to_path_buf();
    let rollback_path = tokio::time::timeout(
        BINARY_INSTALL_FS_TIMEOUT,
        tokio::task::spawn_blocking(move || -> Result<Option<PathBuf>> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&part_for_install, fs::Permissions::from_mode(0o755))?;
            }

            let mut rollback = None;
            if let Ok(meta) = fs::symlink_metadata(&dest_for_install) {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Policy(format!(
                        "refusing to overwrite symlink binary '{}'",
                        dest_for_install.display()
                    )));
                }
                let prev = rollback_path_for(&dest_for_install);
                if let Ok(pmeta) = fs::symlink_metadata(&prev) {
                    if pmeta.file_type().is_symlink() {
                        return Err(MonarrError::Policy(format!(
                            "refusing symlink rollback target '{}'",
                            prev.display()
                        )));
                    }
                }
                let mut rbytes = [0u8; 8];
                SystemRandom::new().fill(&mut rbytes).map_err(|_| {
                    MonarrError::Internal("CSPRNG failure generating rollback temp name".into())
                })?;
                let mut prev_tmp_os = prev.as_os_str().to_os_string();
                prev_tmp_os.push(format!(
                    ".tmp-{}-{}",
                    std::process::id(),
                    hex::encode(rbytes)
                ));
                let prev_tmp = PathBuf::from(prev_tmp_os);
                let copy_res: Result<()> = (|| {
                    let mut src = fs::File::open(&dest_for_install)?;
                    let mut opts = OpenOptions::new();
                    opts.create_new(true).write(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o755);
                    }
                    let mut dst = opts.open(&prev_tmp)?;
                    std::io::copy(&mut src, &mut dst)?;
                    dst.sync_all()?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&prev_tmp, fs::Permissions::from_mode(0o755))?;
                    }
                    fs::rename(&prev_tmp, &prev)?;
                    Ok(())
                })();
                if copy_res.is_err() {
                    let _ = fs::remove_file(&prev_tmp);
                }
                copy_res?;
                rollback = Some(prev);
            }

            fs::rename(&part_for_install, &dest_for_install)?;
            Ok(rollback)
        }),
    )
    .await
    .map_err(|_| {
        MonarrError::Internal(format!(
            "timed out installing qbit binary after {}s",
            BINARY_INSTALL_FS_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|e| MonarrError::Internal(format!("qbit binary install task failed: {e}")))??;
    guard.1 = false;

    let probe_path = dest_path.to_path_buf();
    let reported_version = match tokio::time::timeout(
        BINARY_VERSION_PROBE_TIMEOUT,
        tokio::task::spawn_blocking(move || probe_binary_version(&probe_path)),
    )
    .await
    {
        Ok(Ok(Ok(v))) => Some(v),
        _ => None,
    };

    Ok(QbitInstallResult {
        binary_path: dest_path.to_path_buf(),
        rollback_path,
        size_bytes: total,
        sha256: hex::encode(actual),
        reported_version,
    })
}

/// Restore `<binary_path>.prev` over `<binary_path>` atomically.
pub fn rollback_to_previous_binary(binary_path: &Path) -> Result<PathBuf> {
    validate_path_clean(binary_path, "binary_path")?;
    let prev = rollback_path_for(binary_path);
    if !prev.exists() {
        return Err(MonarrError::NotFound(format!(
            "rollback binary '{}' does not exist",
            prev.display()
        )));
    }
    fs::rename(&prev, binary_path)?;
    Ok(binary_path.to_path_buf())
}

/// Execute `<binary_path> --version` safely and return trimmed stdout.
pub fn probe_binary_version(binary_path: &Path) -> Result<String> {
    validate_path_clean(binary_path, "binary_path")?;
    let out = Command::new(binary_path)
        .arg("--version")
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(MonarrError::Internal(format!(
            "'{}' --version exited with {}",
            binary_path.display(),
            out.status
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Build exact `qbittorrent-nox` `release-5.3.1` CLI arguments (`cmdoptions.cpp:246` requires `=` for values).
pub fn build_launch_args(
    profile_dir: &Path,
    webui_port: u16,
    torrenting_port: Option<u16>,
    confirm_legal_notice: bool,
) -> Vec<String> {
    let mut args = Vec::with_capacity(4);
    if confirm_legal_notice {
        args.push("--confirm-legal-notice".to_string());
    }
    args.push(format!("--profile={}", profile_dir.display()));
    args.push(format!("--webui-port={webui_port}"));
    if let Some(tp) = torrenting_port.filter(|&p| p > 0) {
        args.push(format!("--torrenting-port={tp}"));
    }
    args
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QbitPidRecord {
    pub pid: u32,
    pub binary_path: PathBuf,
    pub profile_dir: PathBuf,
    pub webui_port: u16,
    pub adopted: bool,
    pub started_at: DateTime<Utc>,
    pub cmdline_marker: String,
}

pub fn pid_file_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join("monarr-qbit.pid")
}

pub fn read_pid_record(profile_dir: &Path) -> Option<QbitPidRecord> {
    let raw = fs::read_to_string(pid_file_path(profile_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn write_pid_record(profile_dir: &Path, record: &QbitPidRecord) -> Result<()> {
    validate_path_clean(profile_dir, "profile_dir")?;
    if let Ok(meta) = fs::symlink_metadata(profile_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink or non-directory profile_dir '{}'",
                profile_dir.display()
            )));
        }
    }
    fs::create_dir_all(profile_dir)?;
    let path = pid_file_path(profile_dir);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink pid file '{}'",
                path.display()
            )));
        }
    }
    let data =
        serde_json::to_vec_pretty(record).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let mut rbytes = [0u8; 8];
    SystemRandom::new().fill(&mut rbytes).map_err(|_| {
        MonarrError::Internal("CSPRNG failure generating pid file temp name".into())
    })?;
    let tmp = profile_dir.join(format!(
        ".monarr-qbit.pid.{}.{}.tmp",
        std::process::id(),
        hex::encode(rbytes)
    ));
    let write_res: Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res?;
    Ok(())
}

fn cmdline_bytes_matches_marker(bytes: &[u8], marker: &str) -> bool {
    if bytes.is_empty() || marker.is_empty() {
        return false;
    }
    bytes
        .split(|&b| b == 0)
        .filter(|tok| !tok.is_empty())
        .any(|tok| String::from_utf8_lossy(tok) == marker)
}

fn ps_command_line_matches_marker(cmdline: &str, marker: &str) -> bool {
    if marker.is_empty() || cmdline.trim().is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = cmdline[offset..].find(marker) {
        let start = offset + rel;
        let end = start + marker.len();
        let left_ok = start == 0
            || cmdline[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_whitespace());
        let right_ok = end == cmdline.len()
            || cmdline[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_whitespace());
        if left_ok && right_ok {
            return true;
        }
        offset = start.saturating_add(1);
    }
    false
}

fn find_system_binary(candidates: &[&str]) -> Option<PathBuf> {
    for candidate in candidates {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn is_setsid_wrapper_cmdline(cmdline: &str) -> bool {
    let first = cmdline.split_whitespace().next().unwrap_or("");
    Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == "setsid")
}

/// Safe (`#![forbid(unsafe_code)]`) check whether `pid` is alive and its cmdline contains `marker`
/// as an exact token (never prefix-matching `--profile=/a/foo` against `--profile=/a/foobar`).
pub fn is_pid_matching_process(pid: u32, marker: &str) -> bool {
    if pid == 0 || marker.is_empty() {
        return false;
    }
    let proc_cmdline = PathBuf::from(format!("/proc/{pid}/cmdline"));
    if let Ok(bytes) = fs::read(&proc_cmdline) {
        return cmdline_bytes_matches_marker(&bytes, marker);
    }
    #[cfg(unix)]
    {
        if let Some(ps_bin) = find_system_binary(&["/bin/ps", "/usr/bin/ps"]) {
            if let Ok(out) = Command::new(ps_bin)
                .env_clear()
                .args(["-p", &pid.to_string(), "-o", "command="])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    return ps_command_line_matches_marker(text.trim(), marker);
                }
            }
        }
    }
    false
}

fn find_pid_by_cmdline_marker(marker: &str) -> Option<u32> {
    if marker.is_empty() {
        return None;
    }
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            if let Ok(bytes) = fs::read(entry.path().join("cmdline")) {
                if !cmdline_bytes_matches_marker(&bytes, marker) {
                    continue;
                }
                let joined = bytes
                    .split(|&b| b == 0)
                    .map(|t| String::from_utf8_lossy(t))
                    .collect::<Vec<_>>()
                    .join(" ");
                if !is_setsid_wrapper_cmdline(&joined) {
                    return Some(pid);
                }
            }
        }
        return None;
    }
    #[cfg(unix)]
    {
        if let Some(ps_bin) = find_system_binary(&["/bin/ps", "/usr/bin/ps"]) {
            if let Ok(out) = Command::new(ps_bin)
                .env_clear()
                .args(["-ax", "-o", "pid=,command="])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    for line in text.lines() {
                        let trimmed = line.trim();
                        let Some((pid_s, cmd)) = trimmed.split_once(char::is_whitespace) else {
                            continue;
                        };
                        let Ok(pid) = pid_s.trim().parse::<u32>() else {
                            continue;
                        };
                        let cmd = cmd.trim();
                        if pid > 0
                            && !is_setsid_wrapper_cmdline(cmd)
                            && ps_command_line_matches_marker(cmd, marker)
                        {
                            return Some(pid);
                        }
                    }
                }
            }
        }
    }
    None
}

fn find_setsid_binary() -> Option<PathBuf> {
    find_system_binary(&["/usr/bin/setsid", "/bin/setsid", "/usr/local/bin/setsid"])
}

/// Adopt an already-running `qbittorrent-nox` for `profile_dir` if its PID file (or live process
/// cmdline scan) matches an alive process, otherwise launch a detached instance using the safe
/// `setsid` executable wrapper (when available) or direct `std::process::Command` with null stdio.
pub fn start_or_adopt_managed(
    binary_path: &Path,
    profile_dir: &Path,
    webui_port: u16,
    torrenting_port: Option<u16>,
) -> Result<QbitPidRecord> {
    validate_path_clean(binary_path, "binary_path")?;
    validate_path_clean(profile_dir, "profile_dir")?;
    if !binary_path.is_file() {
        return Err(MonarrError::NotFound(format!(
            "managed qBittorrent binary '{}' not found",
            binary_path.display()
        )));
    }
    fs::create_dir_all(profile_dir)?;

    let marker = format!("--profile={}", profile_dir.display());
    if let Some(mut existing) = read_pid_record(profile_dir) {
        if is_pid_matching_process(existing.pid, &existing.cmdline_marker) {
            existing.adopted = true;
            return Ok(existing);
        }
    }
    if let Some(live_pid) = find_pid_by_cmdline_marker(&marker) {
        let adopted = QbitPidRecord {
            pid: live_pid,
            binary_path: binary_path.to_path_buf(),
            profile_dir: profile_dir.to_path_buf(),
            webui_port,
            adopted: true,
            started_at: Utc::now(),
            cmdline_marker: marker,
        };
        write_pid_record(profile_dir, &adopted)?;
        return Ok(adopted);
    }
    // Previous process is not alive; remove any stale drain marker before launching a new PID.
    let _ = fs::remove_file(sigterm_marker_path(profile_dir));

    let args = build_launch_args(profile_dir, webui_port, torrenting_port, true);
    let used_setsid = find_setsid_binary();
    let mut cmd = if let Some(ref setsid_bin) = used_setsid {
        let mut c = Command::new(setsid_bin);
        c.arg(binary_path);
        c.args(&args);
        c
    } else {
        let mut c = Command::new(binary_path);
        c.args(&args);
        c
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let tracked_pid = if used_setsid.is_some() {
        // `setsid` forks and exits immediately when the parent is a process group leader.
        // Reap the wrapper if exited and resolve the actual child PID matching `--profile=`.
        let mut resolved = None;
        for _ in 0..30 {
            let _ = child.try_wait();
            if let Some(real_pid) = find_pid_by_cmdline_marker(&marker) {
                resolved = Some(real_pid);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        resolved.unwrap_or_else(|| child.id())
    } else {
        child.id()
    };

    let record = QbitPidRecord {
        pid: tracked_pid,
        binary_path: binary_path.to_path_buf(),
        profile_dir: profile_dir.to_path_buf(),
        webui_port,
        adopted: false,
        started_at: Utc::now(),
        cmdline_marker: marker,
    };
    write_pid_record(profile_dir, &record)?;
    // Deliberately drop `Child` without killing so seeding survives `monarr` restarts.
    Ok(record)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum QbitStopOutcome {
    SentSigterm { pid: u32 },
    AlreadyDraining { pid: u32, elapsed_secs: u64 },
    NotRunning { pid: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SigtermDrainMarker {
    pid: u32,
    cmdline_marker: String,
    sent_at_unix_secs: i64,
}

pub fn sigterm_marker_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join("monarr-qbit.draining")
}

fn extract_profile_dir_from_marker(cmdline_marker: &str) -> Option<PathBuf> {
    let raw = cmdline_marker.trim().strip_prefix("--profile=")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    validate_path_clean(&path, "profile_dir").ok()?;
    Some(path)
}

fn read_valid_drain_marker(path: &Path, pid: u32, cmdline_marker: &str) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    let parsed: SigtermDrainMarker = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(_) => {
            let _ = fs::remove_file(path);
            return None;
        }
    };
    if parsed.pid != pid || parsed.cmdline_marker != cmdline_marker {
        let _ = fs::remove_file(path);
        return None;
    }
    let elapsed = Utc::now()
        .timestamp()
        .saturating_sub(parsed.sent_at_unix_secs)
        .max(0) as u64;
    if elapsed > SIGTERM_DRAIN_MARKER_TTL_SECS {
        let _ = fs::remove_file(path);
        return None;
    }
    Some(elapsed)
}

fn write_drain_marker_atomic(path: &Path, pid: u32, cmdline_marker: &str) -> Result<()> {
    validate_path_clean(path, "sigterm_marker_path")?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(format!(
                "refusing symlink at SIGTERM drain marker '{}'",
                path.display()
            )));
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let record = SigtermDrainMarker {
        pid,
        cmdline_marker: cmdline_marker.to_string(),
        sent_at_unix_secs: Utc::now().timestamp(),
    };
    let data =
        serde_json::to_vec_pretty(&record).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let mut rand_bytes = [0u8; 8];
    SystemRandom::new().fill(&mut rand_bytes).map_err(|_| {
        MonarrError::Internal("CSPRNG failure generating drain marker temp suffix".into())
    })?;
    let tmp_path = parent.join(format!(
        ".monarr-qbit.draining.tmp-{}-{}",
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
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(&data)?;
        f.sync_all()?;
        drop(f);
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(&data)?;
        f.sync_all()?;
        drop(f);
    }
    fs::rename(&tmp_path, path)?;
    guard.1 = false;
    Ok(())
}

/// Enforces qBittorrent's single-`SIGTERM`-only rule (`signalhandler.cpp` resets `SIGTERM` to
/// `SIG_DFL` on receipt, so a 2nd `SIGTERM` hard-kills the process before `torrents.db` closes).
/// Drain state is persisted to a `0o600` marker file on disk so a `monarr` restart during a
/// 5–30 minute drain returns `AlreadyDraining` instead of sending a lethal second `SIGTERM`.
#[derive(Debug, Clone, Default)]
pub struct SingleSigtermTracker {
    sent: Arc<Mutex<HashMap<u32, Instant>>>,
    state_dir: Option<PathBuf>,
}

impl SingleSigtermTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_state_dir(state_dir: PathBuf) -> Self {
        Self {
            sent: Arc::new(Mutex::new(HashMap::new())),
            state_dir: Some(state_dir),
        }
    }

    fn resolve_marker_path(&self, pid: u32, cmdline_marker: &str) -> Option<PathBuf> {
        if let Some(ref dir) = self.state_dir {
            let digest = hex::encode(Sha256::digest(cmdline_marker.as_bytes()));
            return Some(dir.join(format!(
                "monarr-qbit-draining-{pid}-{}.marker",
                &digest[..12]
            )));
        }
        extract_profile_dir_from_marker(cmdline_marker).map(|pd| sigterm_marker_path(&pd))
    }

    /// Reserve the one-shot `SIGTERM` slot for `pid`. Returns `Ok(())` only on the FIRST call
    /// for `pid`, or `Err(elapsed_secs)` if a `SIGTERM` was already sent to that PID.
    pub fn try_claim_sigterm(&self, pid: u32) -> std::result::Result<(), u64> {
        let mut guard = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.get(&pid) {
            return Err(prev.elapsed().as_secs());
        }
        guard.insert(pid, Instant::now());
        Ok(())
    }

    /// Reserve the one-shot `SIGTERM` slot for `(pid, cmdline_marker)` with persistent `0o600`
    /// disk marker support across `monarr` restarts.
    pub fn try_claim_sigterm_for_marker(
        &self,
        pid: u32,
        cmdline_marker: &str,
    ) -> Result<std::result::Result<(), u64>> {
        let mut guard = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.get(&pid) {
            return Ok(Err(prev.elapsed().as_secs()));
        }
        let marker_path = self.resolve_marker_path(pid, cmdline_marker);
        if let Some(ref mp) = marker_path {
            if let Some(elapsed) = read_valid_drain_marker(mp, pid, cmdline_marker) {
                let synthetic_start = Instant::now()
                    .checked_sub(Duration::from_secs(elapsed))
                    .unwrap_or_else(Instant::now);
                guard.insert(pid, synthetic_start);
                return Ok(Err(elapsed));
            }
            write_drain_marker_atomic(mp, pid, cmdline_marker)?;
        }
        guard.insert(pid, Instant::now());
        Ok(Ok(()))
    }

    pub fn draining_elapsed_secs(&self, pid: u32) -> Option<u64> {
        let guard = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&pid).map(|t| t.elapsed().as_secs())
    }

    pub fn draining_elapsed_secs_for_marker(&self, pid: u32, cmdline_marker: &str) -> Option<u64> {
        if let Some(elapsed) = self.draining_elapsed_secs(pid) {
            return Some(elapsed);
        }
        let mp = self.resolve_marker_path(pid, cmdline_marker)?;
        read_valid_drain_marker(&mp, pid, cmdline_marker)
    }

    pub fn clear_pid(&self, pid: u32) {
        self.sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&pid);
    }

    pub fn clear_pid_for_marker(&self, pid: u32, cmdline_marker: &str) {
        self.clear_pid(pid);
        if let Some(mp) = self.resolve_marker_path(pid, cmdline_marker) {
            let _ = fs::remove_file(mp);
        }
    }

    /// Send at most ONE `SIGTERM` to a running managed qBittorrent PID via safe `kill -TERM`.
    pub fn send_graceful_sigterm(&self, pid: u32, cmdline_marker: &str) -> Result<QbitStopOutcome> {
        if !is_pid_matching_process(pid, cmdline_marker) {
            self.clear_pid_for_marker(pid, cmdline_marker);
            return Ok(QbitStopOutcome::NotRunning { pid });
        }
        if let Err(elapsed_secs) = self.try_claim_sigterm_for_marker(pid, cmdline_marker)? {
            return Ok(QbitStopOutcome::AlreadyDraining { pid, elapsed_secs });
        }
        #[cfg(unix)]
        {
            let Some(kill_bin) = find_system_binary(&["/bin/kill", "/usr/bin/kill"]) else {
                self.clear_pid_for_marker(pid, cmdline_marker);
                return Err(MonarrError::Internal(
                    "system kill binary not found at /bin/kill or /usr/bin/kill".into(),
                ));
            };
            let status = Command::new(kill_bin)
                .env_clear()
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if !status.success() {
                self.clear_pid_for_marker(pid, cmdline_marker);
                return Err(MonarrError::Internal(format!(
                    "failed to deliver SIGTERM to qBittorrent pid {pid} (kill exit {status})"
                )));
            }
            Ok(QbitStopOutcome::SentSigterm { pid })
        }
        #[cfg(not(unix))]
        {
            self.clear_pid_for_marker(pid, cmdline_marker);
            Err(MonarrError::Internal(
                "POSIX SIGTERM graceful stop is only supported on Unix targets".into(),
            ))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitManagedStatus {
    pub instance_id: String,
    pub binary_path: Option<PathBuf>,
    pub binary_exists: bool,
    pub rollback_available: bool,
    pub profile_dir: Option<PathBuf>,
    pub running: bool,
    pub pid: Option<u32>,
    pub adopted: bool,
    pub sigterm_sent: bool,
    pub draining_elapsed_secs: Option<u64>,
    pub rss_bytes: Option<u64>,
    pub pinned_version: String,
}

/// Inspect status of a managed bare-metal `qbittorrent-nox` instance (non-mutating).
pub fn inspect_managed_status(
    instance_id: &str,
    binary_path: Option<&Path>,
    profile_dir: Option<&Path>,
    tracker: Option<&SingleSigtermTracker>,
) -> QbitManagedStatus {
    let binary_exists = binary_path.is_some_and(Path::is_file);
    let rollback_available = binary_path.is_some_and(|p| rollback_path_for(p).is_file());
    let rec = profile_dir.and_then(read_pid_record);
    let (running, pid, adopted, cmdline_marker) = match rec {
        Some(r) if is_pid_matching_process(r.pid, &r.cmdline_marker) => {
            (true, Some(r.pid), r.adopted, Some(r.cmdline_marker))
        }
        Some(_) => {
            if let Some(pd) = profile_dir {
                let _ = fs::remove_file(sigterm_marker_path(pd));
            }
            (false, None, false, None)
        }
        None => (false, None, false, None),
    };
    let draining_elapsed_secs = pid.and_then(|p| {
        let marker = cmdline_marker.as_deref().unwrap_or("");
        tracker
            .and_then(|t| t.draining_elapsed_secs_for_marker(p, marker))
            .or_else(|| {
                profile_dir
                    .and_then(|pd| read_valid_drain_marker(&sigterm_marker_path(pd), p, marker))
            })
    });
    let rss_bytes = pid.and_then(crate::qbit_tuner::read_process_rss_bytes);
    QbitManagedStatus {
        instance_id: instance_id.to_string(),
        binary_path: binary_path.map(Path::to_path_buf),
        binary_exists,
        rollback_available,
        profile_dir: profile_dir.map(Path::to_path_buf),
        running,
        pid,
        adopted,
        sigterm_sent: draining_elapsed_secs.is_some(),
        draining_elapsed_secs,
        rss_bytes,
        pinned_version: PINNED_QBIT_VERSION.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn pinned_manifest_contains_verified_v531_digests() {
        let m = pinned_v531_manifest();
        assert_eq!(m.qbit_version, "5.3.1");
        assert_eq!(m.webapi_version, "2.16.2");
        assert_eq!(m.static_binaries.len(), 6);
        assert_eq!(m.docker_images.len(), 2);

        let x86 = lookup_pinned_artifact("amd64", None).unwrap();
        assert_eq!(x86.lt_series, "2.1.3");
        assert_eq!(
            x86.sha256,
            "afbea1e33bf91e32492a63ed2b193c9c9354b8a96f2a43292b15822ab3c6ee46"
        );
        let arm_lt1 = lookup_pinned_artifact("arm64", Some("lt1")).unwrap();
        assert_eq!(arm_lt1.lt_series, "1.2.20");
        assert_eq!(
            arm_lt1.sha256,
            "38046537b08959438900d04adc7071cf60bd389a62ed567cf3c8016a282706d8"
        );
    }

    #[test]
    fn upgrade_guard_allows_pinned_531_and_blocks_540_and_prereleases() {
        let trackers = vec!["landof.tv".into(), "passthepopcorn.me".into()];

        let ok = evaluate_upgrade_guard("v5.3.1", &trackers, PINNED_APPROVED_VERSIONS, None);
        assert!(ok.allowed, "reasons: {:?}", ok.blocking_reasons);

        // v5.4.0 must be blocked even if stable!
        let v540 = evaluate_upgrade_guard("v5.4.0", &trackers, PINNED_APPROVED_VERSIONS, None);
        assert!(!v540.allowed);
        assert!(!v540.blocking_reasons.is_empty());

        // Prereleases must ALWAYS be blocked even if version prefix matches!
        for pre in ["v5.3.1rc1", "v5.3.0beta1", "v5.4.0alpha1", "5.3.1-dev"] {
            let dec = evaluate_upgrade_guard(pre, &trackers, PINNED_APPROVED_VERSIONS, None);
            assert!(!dec.allowed, "expected prerelease {pre} to be blocked");
        }

        // Unpinned stable 5.2.4 blocked by manifest even though trackers approve it.
        let unpinned = evaluate_upgrade_guard("5.2.4", &trackers, PINNED_APPROVED_VERSIONS, None);
        assert!(!unpinned.allowed);
    }

    #[test]
    fn single_sigterm_tracker_blocks_second_signal() {
        let tracker = SingleSigtermTracker::new();
        assert!(tracker.try_claim_sigterm(42424).is_ok());
        assert!(
            tracker.try_claim_sigterm(42424).is_err(),
            "second SIGTERM to same PID must be blocked"
        );
        assert!(tracker.draining_elapsed_secs(42424).is_some());
        tracker.clear_pid(42424);
        assert!(tracker.try_claim_sigterm(42424).is_ok());
    }

    #[test]
    fn verify_sha256_and_rollback_work_and_launch_args_use_equals() {
        let dir = tempdir().unwrap();
        let bin = dir.path().join("qbittorrent-nox");
        fs::write(&bin, b"binary-v2").unwrap();
        let prev = rollback_path_for(&bin);
        fs::write(&prev, b"binary-v1").unwrap();

        let digest = hex::encode(Sha256::digest(b"binary-v2"));
        assert_eq!(verify_file_sha256(&bin, &digest).unwrap(), digest);
        assert!(verify_file_sha256(&bin, &"0".repeat(64)).is_err());

        rollback_to_previous_binary(&bin).unwrap();
        assert_eq!(fs::read(&bin).unwrap(), b"binary-v1");
        assert!(!prev.exists());

        let args = build_launch_args(Path::new("/data/qbit"), 8080, Some(51413), true);
        assert_eq!(
            args,
            vec![
                "--confirm-legal-notice",
                "--profile=/data/qbit",
                "--webui-port=8080",
                "--torrenting-port=51413",
            ]
        );
    }

    #[test]
    fn pid_cmdline_matching_enforces_token_boundaries() {
        // /proc/<pid>/cmdline NUL-delimited argv matching
        let proc_bytes = b"qbittorrent-nox\0--profile=/a/foobar\0--webui-port=8080\0";
        assert!(!cmdline_bytes_matches_marker(
            proc_bytes,
            "--profile=/a/foo"
        ));
        assert!(cmdline_bytes_matches_marker(
            proc_bytes,
            "--profile=/a/foobar"
        ));

        // ps -o command= space-delimited token boundary matching
        let ps_line = "qbittorrent-nox --profile=/a/foobar --webui-port=8080";
        assert!(!ps_command_line_matches_marker(ps_line, "--profile=/a/foo"));
        assert!(ps_command_line_matches_marker(
            ps_line,
            "--profile=/a/foobar"
        ));
        assert!(ps_command_line_matches_marker(
            "qbittorrent-nox --profile=/a/foo",
            "--profile=/a/foo"
        ));
        assert!(!ps_command_line_matches_marker(
            "qbittorrent-nox x--profile=/a/foo",
            "--profile=/a/foo"
        ));
        assert!(ps_command_line_matches_marker(
            "qbittorrent-nox --profile=/a/my dir --webui-port=8080",
            "--profile=/a/my dir"
        ));
        assert!(!ps_command_line_matches_marker(
            "qbittorrent-nox --profile=/a/my dir2 --webui-port=8080",
            "--profile=/a/my dir"
        ));
    }

    #[test]
    fn single_sigterm_tracker_persists_0600_drain_marker_across_restarts() {
        let dir = tempdir().unwrap();
        let marker = format!("--profile={}", dir.path().display());
        let marker_file = sigterm_marker_path(dir.path());

        let t1 = SingleSigtermTracker::new();
        assert!(t1
            .try_claim_sigterm_for_marker(54321, &marker)
            .unwrap()
            .is_ok());
        assert!(marker_file.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&marker_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Simulate a monarr process restart with a brand-new SingleSigtermTracker instance.
        drop(t1);
        let t2 = SingleSigtermTracker::new();
        assert!(
            t2.try_claim_sigterm_for_marker(54321, &marker)
                .unwrap()
                .is_err(),
            "fresh tracker after restart must see AlreadyDraining from disk marker"
        );
        assert!(t2
            .draining_elapsed_secs_for_marker(54321, &marker)
            .is_some());

        // Expired marker is cleaned up automatically and allows claiming.
        let expired = SigtermDrainMarker {
            pid: 54321,
            cmdline_marker: marker.clone(),
            sent_at_unix_secs: Utc::now().timestamp() - (SIGTERM_DRAIN_MARKER_TTL_SECS as i64) - 60,
        };
        fs::write(&marker_file, serde_json::to_vec(&expired).unwrap()).unwrap();
        let t3 = SingleSigtermTracker::new();
        assert!(t3
            .draining_elapsed_secs_for_marker(54321, &marker)
            .is_none());
        assert!(!marker_file.exists());

        // Different PID cleans stale marker and succeeds.
        assert!(t3
            .try_claim_sigterm_for_marker(54321, &marker)
            .unwrap()
            .is_ok());
        let t4 = SingleSigtermTracker::new();
        assert!(t4
            .try_claim_sigterm_for_marker(54322, &marker)
            .unwrap()
            .is_ok());
    }

    #[tokio::test]
    async fn download_and_verify_binary_requires_https_and_validates_sha256_before_network() {
        let dir = tempdir().unwrap();
        let dest = dir.path().join("qbittorrent-nox");
        let client = reqwest::Client::new();
        let valid_sha = "a".repeat(64);

        // Plain HTTP must be rejected fail-closed.
        let http_err = download_and_verify_binary(
            &client,
            "http://example.com/qbittorrent-nox",
            &dest,
            &valid_sha,
            Some(1024),
        )
        .await
        .unwrap_err();
        assert!(matches!(http_err, MonarrError::Policy(_)));

        // Invalid expected_sha256 must fail BEFORE making any network request.
        let bad_hex_err = download_and_verify_binary(
            &client,
            "https://127.0.0.1:1/never-reached",
            &dest,
            "not-valid-hex",
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(bad_hex_err, MonarrError::Config(_)));
    }
}
