//! Zero-touch qBittorrent `v5.3.1` (`MigrationVersion=12`) configuration generator.
//!
//! Verified against `qbittorrent/qBittorrent` `release-5.3.1`:
//! - Filename (`src/base/profile_p.cpp:174-180`): `qBittorrent.conf` on Linux/BSD,
//!   `qBittorrent.ini` on macOS/Windows.
//! - Critical `v5.3.0` INI section break (`src/app/upgrade.cpp:579-618`): `WebUI/*` moved from
//!   `[Preferences] WebUI\...` (`<= 5.2.4`) to top-level **`[WebUI]`** (`MigrationVersion=12`).
//! - `Q_ENUM_NS` values serialize as exact string names, NOT integers.
//! - `APIKey` MUST be exact `qbt_` + 28 ASCII alphanumeric chars (= 32 total).
//! - `Password_PBKDF2` uses 100,000 iterations PBKDF2-HMAC-SHA512 formatted as
//!   `"@ByteArray(<b64salt>:<b64hash>)"` (`src/base/utils/password.cpp:50-54`).
//! - `[AutoRun]` uses lowercase `enabled`/`program` for torrent finished vs PascalCase
//!   `OnTorrentAdded\Enabled`/`OnTorrentAdded\Program` for torrent added, invoked without a shell
//!   and NEVER embedding HMAC secrets in argv (`application.cpp:736` logs expanded commands).

use base64::Engine as _;
use monarr_core::{is_valid_qbit_api_key, MonarrError, Result, SecretString};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};

pub const QBIT_MIGRATION_VERSION: u32 = 12;
pub const QBIT_PBKDF2_ITERATIONS: u32 = 100_000;
const QBIT_PBKDF2_SALT_BYTES: usize = 16;
const QBIT_PBKDF2_HASH_BYTES: usize = 64;
const QBIT_API_KEY_RANDOM_LEN: usize = 28;
/// Matches qBittorrent `Utils::Password::generate` unambiguous 56-char alphanumeric alphabet.
const QBIT_API_KEY_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitConfigPlatform {
    LinuxBsd,
    MacOsWindows,
}

impl QbitConfigPlatform {
    pub fn current() -> Self {
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            Self::MacOsWindows
        } else {
            Self::LinuxBsd
        }
    }

    pub fn config_filename(self) -> &'static str {
        match self {
            Self::LinuxBsd => "qBittorrent.conf",
            Self::MacOsWindows => "qBittorrent.ini",
        }
    }
}

/// Exact `Q_ENUM_NS` names for `Session\DiskIOType` in `release-5.3.1` (`session.h:93-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QbitDiskIoType {
    #[default]
    Default,
    MMap,
    Posix,
    SimplePreadPwrite,
    PreadPwrite,
}

impl QbitDiskIoType {
    pub fn as_ini_str(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::MMap => "MMap",
            Self::Posix => "Posix",
            Self::SimplePreadPwrite => "SimplePreadPwrite",
            Self::PreadPwrite => "PreadPwrite",
        }
    }
}

/// Exact `Q_ENUM_NS` names for `Session\DiskIOReadMode` (`session.h:86-91`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QbitDiskIoReadMode {
    DisableOSCache,
    #[default]
    EnableOSCache,
}

impl QbitDiskIoReadMode {
    pub fn as_ini_str(self) -> &'static str {
        match self {
            Self::DisableOSCache => "DisableOSCache",
            Self::EnableOSCache => "EnableOSCache",
        }
    }
}

/// Exact `Q_ENUM_NS` names for `Session\DiskIOWriteMode` (`session.h:105-112`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QbitDiskIoWriteMode {
    DisableOSCache,
    #[default]
    EnableOSCache,
    WriteThrough,
}

impl QbitDiskIoWriteMode {
    pub fn as_ini_str(self) -> &'static str {
        match self {
            Self::DisableOSCache => "DisableOSCache",
            Self::EnableOSCache => "EnableOSCache",
            Self::WriteThrough => "WriteThrough",
        }
    }
}

#[derive(Debug, Clone)]
pub struct QbitProvisionOptions {
    pub instance_id: String,
    pub webui_address: String,
    pub webui_port: u16,
    pub torrenting_port: Option<u16>,
    pub username: String,
    pub password: Option<SecretString>,
    pub api_key: Option<SecretString>,
    pub save_path: Option<String>,
    pub network_interface: Option<String>,
    pub interface_name: Option<String>,
    pub interface_address: Option<String>,
    pub sessions_count_limit: u32,
    pub async_io_threads: u32,
    pub disk_io_type: QbitDiskIoType,
    pub disk_io_read_mode: QbitDiskIoReadMode,
    pub disk_io_write_mode: QbitDiskIoWriteMode,
    pub stop_tracker_timeout_secs: u32,
    pub shutdown_timeout_secs: u32,
    /// When `true` (default), sets `DHT/PeX/LSD=false` and `AnonymousModeEnabled=false`.
    pub private_tracker_hardening: bool,
    pub hook_enabled: bool,
    pub monarr_binary_path: String,
    pub platform: QbitConfigPlatform,
}

impl Default for QbitProvisionOptions {
    fn default() -> Self {
        Self {
            instance_id: "qbittorrent".to_string(),
            webui_address: "127.0.0.1".to_string(),
            webui_port: 8080,
            torrenting_port: None,
            username: "admin".to_string(),
            password: None,
            api_key: None,
            save_path: None,
            network_interface: None,
            interface_name: None,
            interface_address: None,
            sessions_count_limit: 15,
            async_io_threads: 10,
            disk_io_type: QbitDiskIoType::Default,
            disk_io_read_mode: QbitDiskIoReadMode::EnableOSCache,
            disk_io_write_mode: QbitDiskIoWriteMode::EnableOSCache,
            stop_tracker_timeout_secs: 10,
            shutdown_timeout_secs: 120,
            private_tracker_hardening: true,
            hook_enabled: false,
            monarr_binary_path: "monarr".to_string(),
            platform: QbitConfigPlatform::current(),
        }
    }
}

#[derive(Clone)]
pub struct QbitRenderedConfig {
    pub filename: &'static str,
    pub content: String,
    pub api_key: SecretString,
    pub password_pbkdf2: Option<String>,
}

fn redact_qbit_ini_secrets(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    for chunk in content.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (chunk, ""),
        };
        let trimmed = line.trim_start();
        if trimmed.starts_with("APIKey=") || trimmed.starts_with("WebUI\\APIKey=") {
            let prefix = line.split_once('=').map(|(k, _)| k).unwrap_or("APIKey");
            out.push_str(prefix);
            out.push_str("=[REDACTED]");
            out.push_str(nl);
        } else if trimmed.starts_with("Password_PBKDF2=")
            || trimmed.starts_with("WebUI\\Password_PBKDF2=")
        {
            let prefix = line
                .split_once('=')
                .map(|(k, _)| k)
                .unwrap_or("Password_PBKDF2");
            out.push_str(prefix);
            out.push_str("=[REDACTED]");
            out.push_str(nl);
        } else {
            out.push_str(chunk);
        }
    }
    out
}

impl std::fmt::Debug for QbitRenderedConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QbitRenderedConfig")
            .field("filename", &self.filename)
            .field("content", &redact_qbit_ini_secrets(&self.content))
            .field("api_key", &self.api_key)
            .field(
                "password_pbkdf2",
                &self.password_pbkdf2.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitProvisionedProfile {
    pub profile_dir: PathBuf,
    pub config_path: PathBuf,
    pub filename: String,
    pub migration_version: u32,
    pub hook_enabled: bool,
    pub wrote_file: bool,
}

/// Generate a valid qBittorrent `v5.2+` / `v5.3.1` API key (`qbt_` + exact 28 alphanumeric chars = 32 chars)
/// using unbiased rejection sampling from `SystemRandom`.
pub fn generate_qbit_api_key() -> Result<SecretString> {
    let rng = SystemRandom::new();
    let alphabet_len = QBIT_API_KEY_ALPHABET.len() as u16; // 56
    let reject_above = (256u16 / alphabet_len) * alphabet_len; // 224
    let mut out = String::with_capacity(4 + QBIT_API_KEY_RANDOM_LEN);
    out.push_str("qbt_");
    let mut buf = [0u8; 64];
    while out.len() < 4 + QBIT_API_KEY_RANDOM_LEN {
        rng.fill(&mut buf)
            .map_err(|_| MonarrError::Internal("CSPRNG failure generating qBit API key".into()))?;
        for &b in &buf {
            if u16::from(b) < reject_above {
                let idx = (u16::from(b) % alphabet_len) as usize;
                out.push(QBIT_API_KEY_ALPHABET[idx] as char);
                if out.len() == 4 + QBIT_API_KEY_RANDOM_LEN {
                    break;
                }
            }
        }
    }
    debug_assert!(is_valid_qbit_api_key(&out));
    Ok(SecretString::new(out))
}

/// Hash a WebUI password in qBittorrent's native `PBKDF2-HMAC-SHA512` (`100,000` iterations) format:
/// `"@ByteArray(<base64_salt>:<base64_hash>)"`.
pub fn hash_qbit_password_pbkdf2(password: &str) -> Result<String> {
    if password.is_empty() {
        return Err(MonarrError::Config(
            "qBittorrent WebUI password cannot be empty when hashing PBKDF2".into(),
        ));
    }
    let rng = SystemRandom::new();
    let mut salt = [0u8; QBIT_PBKDF2_SALT_BYTES];
    rng.fill(&mut salt)
        .map_err(|_| MonarrError::Internal("CSPRNG failure generating PBKDF2 salt".into()))?;
    let mut derived = [0u8; QBIT_PBKDF2_HASH_BYTES];
    let iters = NonZeroU32::new(QBIT_PBKDF2_ITERATIONS).expect("non-zero iterations");
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        iters,
        &salt,
        password.as_bytes(),
        &mut derived,
    );
    let b64_salt = base64::engine::general_purpose::STANDARD.encode(salt);
    let b64_hash = base64::engine::general_purpose::STANDARD.encode(derived);
    Ok(format!("\"@ByteArray({b64_salt}:{b64_hash})\""))
}

/// Verify a plaintext password against a qBittorrent `Password_PBKDF2` INI entry in constant time.
pub fn verify_qbit_password_pbkdf2(password: &str, encoded: &str) -> bool {
    let trimmed = encoded.trim().trim_matches('"');
    let Some(inner) = trimmed
        .strip_prefix("@ByteArray(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    let Some((b64_salt, b64_hash)) = inner.split_once(':') else {
        return false;
    };
    let Ok(salt) = base64::engine::general_purpose::STANDARD.decode(b64_salt) else {
        return false;
    };
    let Ok(hash) = base64::engine::general_purpose::STANDARD.decode(b64_hash) else {
        return false;
    };
    let Some(iters) = NonZeroU32::new(QBIT_PBKDF2_ITERATIONS) else {
        return false;
    };
    pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA512,
        iters,
        &salt,
        password.as_bytes(),
        &hash,
    )
    .is_ok()
}

fn validate_ini_scalar(val: &str, label: &str) -> Result<()> {
    if val.chars().any(|c| c == '\0' || c == '\r' || c == '\n') {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden control/newline characters"
        )));
    }
    Ok(())
}

fn validate_instance_id(id: &str) -> Result<&str> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(MonarrError::Policy(format!(
            "invalid qBittorrent instance_id '{id}'; only ASCII alphanumeric, '-', '_', '.' (not '.'/'..') are allowed"
        )));
    }
    Ok(trimmed)
}

fn validate_clean_path_str(raw: &str, label: &str) -> Result<()> {
    validate_ini_scalar(raw, label)?;
    for comp in Path::new(raw).components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "{label} '{raw}' contains forbidden '..' traversal segment"
            )));
        }
    }
    Ok(())
}

/// Render a hardened qBittorrent `v5.3.1` (`MigrationVersion=12`) INI configuration.
pub fn render_qbit_config(opts: &QbitProvisionOptions) -> Result<QbitRenderedConfig> {
    let instance_id = validate_instance_id(&opts.instance_id)?;
    let addr = opts.webui_address.trim();
    if addr.is_empty() {
        return Err(MonarrError::Config("webui_address cannot be empty".into()));
    }
    validate_ini_scalar(addr, "webui_address")?;
    if opts.webui_port == 0 {
        return Err(MonarrError::Config("webui_port must be 1..=65535".into()));
    }
    let username = opts.username.trim();
    if username.is_empty() {
        return Err(MonarrError::Config("username cannot be empty".into()));
    }
    validate_ini_scalar(username, "username")?;

    let api_key = match &opts.api_key {
        Some(existing) if !existing.is_empty() => {
            let trimmed = existing.expose_secret().trim();
            if !is_valid_qbit_api_key(trimmed) {
                return Err(MonarrError::Config(
                    "invalid api_key: must be 'qbt_' followed by exact 28 ASCII alphanumeric chars (32 total)".into(),
                ));
            }
            SecretString::new(trimmed.to_string())
        }
        _ => generate_qbit_api_key()?,
    };

    let password_pbkdf2 = match &opts.password {
        Some(pw) if !pw.is_empty() => Some(hash_qbit_password_pbkdf2(pw.expose_secret())?),
        _ => None,
    };

    if let Some(ref sp) = opts.save_path {
        if !sp.trim().is_empty() {
            validate_clean_path_str(sp.trim(), "save_path")?;
        }
    }
    if let Some(ref iface) = opts.network_interface {
        validate_ini_scalar(iface, "network_interface")?;
    }
    if let Some(ref name) = opts.interface_name {
        validate_ini_scalar(name, "interface_name")?;
    }
    if let Some(ref ip) = opts.interface_address {
        validate_ini_scalar(ip, "interface_address")?;
    }

    let autorun_program = if opts.hook_enabled {
        let bin = opts.monarr_binary_path.trim();
        if bin.is_empty() {
            return Err(MonarrError::Config(
                "monarr_binary_path cannot be empty when hook_enabled=true".into(),
            ));
        }
        validate_clean_path_str(bin, "monarr_binary_path")?;
        if bin.chars().any(|c| {
            matches!(
                c,
                ';' | '|' | '&' | '$' | '`' | '<' | '>' | '\'' | '"' | '%' | '\t' | '\\'
            )
        }) {
            return Err(MonarrError::Policy(
                "monarr_binary_path contains forbidden shell, macro, or escape characters".into(),
            ));
        }
        // Immutable no-shell command; secret is loaded from 0o600 file by `monarr qbit-hook`, NEVER argv.
        if bin.contains(' ') {
            format!("\"{bin}\" qbit-hook --instance {instance_id} --event finished --id %K")
        } else {
            format!("{bin} qbit-hook --instance {instance_id} --event finished --id %K")
        }
    } else {
        String::new()
    };

    let dht_pex_lsd = if opts.private_tracker_hardening {
        "false"
    } else {
        "true"
    };
    let stop_timeout = opts.stop_tracker_timeout_secs.clamp(1, 60);
    let shutdown_timeout = opts.shutdown_timeout_secs.clamp(10, 1800);
    let sessions_limit = opts.sessions_count_limit.clamp(5, 100);
    let async_threads = opts.async_io_threads.clamp(1, 64);

    let mut out = String::with_capacity(1024);
    out.push_str("[AutoRun]\n");
    out.push_str("OnTorrentAdded\\Enabled=false\n");
    out.push_str("OnTorrentAdded\\Program=\n");
    out.push_str(&format!(
        "enabled={}\n",
        if opts.hook_enabled { "true" } else { "false" }
    ));
    out.push_str(&format!("program={autorun_program}\n\n"));

    out.push_str("[BitTorrent]\n");
    out.push_str("Session\\AnonymousModeEnabled=false\n");
    out.push_str(&format!("Session\\AsyncIOThreadsCount={async_threads}\n"));
    out.push_str(&format!("Session\\DHTEnabled={dht_pex_lsd}\n"));
    if let Some(sp) = opts
        .save_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("Session\\DefaultSavePath={sp}\n"));
    }
    out.push_str(&format!(
        "Session\\DiskIOReadMode={}\n",
        opts.disk_io_read_mode.as_ini_str()
    ));
    out.push_str(&format!(
        "Session\\DiskIOType={}\n",
        opts.disk_io_type.as_ini_str()
    ));
    out.push_str(&format!(
        "Session\\DiskIOWriteMode={}\n",
        opts.disk_io_write_mode.as_ini_str()
    ));
    if let Some(iface) = opts
        .network_interface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("Session\\Interface={iface}\n"));
    }
    if let Some(ip) = opts
        .interface_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("Session\\InterfaceAddress={ip}\n"));
    }
    if let Some(name) = opts
        .interface_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("Session\\InterfaceName={name}\n"));
    }
    out.push_str(&format!("Session\\LSDEnabled={dht_pex_lsd}\n"));
    out.push_str(&format!("Session\\PeXEnabled={dht_pex_lsd}\n"));
    if let Some(tp) = opts.torrenting_port.filter(|&p| p > 0) {
        out.push_str(&format!("Session\\Port={tp}\n"));
    }
    out.push_str("Session\\ResumeDataStorageType=SQLite\n");
    out.push_str(&format!("Session\\ShutdownTimeout={shutdown_timeout}\n"));
    out.push_str(&format!("Session\\StopTrackerTimeout={stop_timeout}\n\n"));

    out.push_str("[LegalNotice]\n");
    out.push_str("Accepted=true\n\n");

    out.push_str("[Meta]\n");
    out.push_str(&format!("MigrationVersion={QBIT_MIGRATION_VERSION}\n\n"));

    // CRITICAL v5.3.0+ break: top-level [WebUI] section (NOT [Preferences] WebUI\...).
    out.push_str("[WebUI]\n");
    out.push_str(&format!("APIKey={}\n", api_key.expose_secret()));
    out.push_str(&format!("Address={addr}\n"));
    out.push_str("CSRFProtection=true\n");
    out.push_str("Enabled=true\n");
    out.push_str("HostHeaderValidation=true\n");
    out.push_str("LocalHostAuth=true\n");
    if let Some(ref hash) = password_pbkdf2 {
        out.push_str(&format!("Password_PBKDF2={hash}\n"));
    }
    out.push_str(&format!("Port={}\n", opts.webui_port));
    out.push_str(&format!("SessionsCountLimit={sessions_limit}\n"));
    out.push_str(&format!("Username={username}\n"));

    Ok(QbitRenderedConfig {
        filename: opts.platform.config_filename(),
        content: out,
        api_key,
        password_pbkdf2,
    })
}

/// Write a `MigrationVersion=12` config file into `<profile_dir>/qBittorrent/config/<filename>`
/// atomically (unique temp + `0o600` + `sync_all` + `rename`) while enforcing `0o700` on
/// `profile_dir` and `cfg_dir` on Unix (protecting `APIKey` and `Password_PBKDF2`).
pub fn provision_profile_dir(
    profile_dir: &Path,
    opts: &QbitProvisionOptions,
    overwrite: bool,
) -> Result<(QbitProvisionedProfile, QbitRenderedConfig)> {
    validate_clean_path_str(&profile_dir.to_string_lossy(), "profile_dir")?;
    let rendered = render_qbit_config(opts)?;
    let qbit_dir = profile_dir.join("qBittorrent");
    let cfg_dir = qbit_dir.join("config");
    for dir in [profile_dir, qbit_dir.as_path(), cfg_dir.as_path()] {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "refusing symlink in qBittorrent profile directory '{}'",
                    dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(MonarrError::Policy(format!(
                    "expected directory at qBittorrent profile path '{}'",
                    dir.display()
                )));
            }
        }
    }
    fs::create_dir_all(&cfg_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [profile_dir, qbit_dir.as_path(), cfg_dir.as_path()] {
            let meta = fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(MonarrError::Policy(format!(
                    "refusing symlink or non-directory at '{}'",
                    dir.display()
                )));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    let cfg_path = cfg_dir.join(rendered.filename);

    let wrote_file = if cfg_path.exists() && !overwrite {
        false
    } else {
        if let Ok(meta) = fs::symlink_metadata(&cfg_path) {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "refusing symlink at qBittorrent config path '{}'",
                    cfg_path.display()
                )));
            }
        }
        let mut rand_bytes = [0u8; 8];
        SystemRandom::new().fill(&mut rand_bytes).map_err(|_| {
            MonarrError::Internal("CSPRNG failure generating qBit config temp name".into())
        })?;
        let tmp_path = cfg_dir.join(format!(
            ".{}.tmp-{}-{}",
            rendered.filename,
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
            file.write_all(rendered.content.as_bytes())?;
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
            file.write_all(rendered.content.as_bytes())?;
            file.sync_all()?;
            drop(file);
        }
        fs::rename(&tmp_path, &cfg_path)?;
        guard.1 = false;
        true
    };

    Ok((
        QbitProvisionedProfile {
            profile_dir: profile_dir.to_path_buf(),
            config_path: cfg_path,
            filename: rendered.filename.to_string(),
            migration_version: QBIT_MIGRATION_VERSION,
            hook_enabled: opts.hook_enabled,
            wrote_file,
        },
        rendered,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn generates_valid_32_char_api_key_and_verifies_pbkdf2() {
        for _ in 0..8 {
            let key = generate_qbit_api_key().unwrap();
            assert!(is_valid_qbit_api_key(key.expose_secret()));
            assert_eq!(key.expose_secret().len(), 32);
        }
        let encoded = hash_qbit_password_pbkdf2("correct-horse-battery-staple").unwrap();
        assert!(encoded.starts_with("\"@ByteArray("));
        assert!(encoded.ends_with(")\""));
        assert!(verify_qbit_password_pbkdf2(
            "correct-horse-battery-staple",
            &encoded
        ));
        assert!(!verify_qbit_password_pbkdf2("wrong-password", &encoded));
    }

    #[test]
    fn renders_migration_version_12_top_level_webui_and_hardened_defaults() {
        let opts = QbitProvisionOptions {
            instance_id: "primary".into(),
            webui_port: 8091,
            password: Some(SecretString::new("s3cr3t-pass")),
            hook_enabled: true,
            monarr_binary_path: "/usr/local/bin/monarr".into(),
            network_interface: Some("wg0".into()),
            platform: QbitConfigPlatform::LinuxBsd,
            ..Default::default()
        };
        let rendered = render_qbit_config(&opts).unwrap();
        assert_eq!(rendered.filename, "qBittorrent.conf");
        assert!(rendered.content.contains("[Meta]\nMigrationVersion=12\n"));
        assert!(rendered.content.contains("[WebUI]\n"));
        assert!(!rendered.content.contains("[Preferences]"));
        assert!(!rendered.content.contains("WebUI\\APIKey"));
        assert!(rendered
            .content
            .contains(&format!("APIKey={}\n", rendered.api_key.expose_secret())));
        assert!(rendered.content.contains("Address=127.0.0.1\n"));
        assert!(rendered.content.contains("Port=8091\n"));
        assert!(rendered.content.contains("LocalHostAuth=true\n"));
        assert!(rendered.content.contains("CSRFProtection=true\n"));
        assert!(rendered.content.contains("HostHeaderValidation=true\n"));
        assert!(rendered.content.contains("SessionsCountLimit=15\n"));
        assert!(rendered.content.contains("Password_PBKDF2=\"@ByteArray("));
        assert!(rendered
            .content
            .contains("Session\\ResumeDataStorageType=SQLite\n"));
        assert!(rendered.content.contains("Session\\DHTEnabled=false\n"));
        assert!(rendered.content.contains("Session\\PeXEnabled=false\n"));
        assert!(rendered.content.contains("Session\\LSDEnabled=false\n"));
        assert!(rendered
            .content
            .contains("Session\\AnonymousModeEnabled=false\n"));
        assert!(rendered
            .content
            .contains("Session\\StopTrackerTimeout=10\n"));
        assert!(rendered.content.contains("Session\\ShutdownTimeout=120\n"));
        assert!(rendered.content.contains("Session\\Interface=wg0\n"));
        assert!(rendered.content.contains(
            "enabled=true\nprogram=/usr/local/bin/monarr qbit-hook --instance primary --event finished --id %K\n"
        ));
        assert!(rendered.content.contains("OnTorrentAdded\\Enabled=false\n"));
        assert!(!rendered.content.contains("sh -c"));

        let mac = render_qbit_config(&QbitProvisionOptions {
            platform: QbitConfigPlatform::MacOsWindows,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mac.filename, "qBittorrent.ini");
    }

    #[test]
    fn provision_profile_dir_writes_0600_and_rejects_bad_inputs() {
        let dir = tempdir().unwrap();
        let (prof, _) =
            provision_profile_dir(dir.path(), &QbitProvisionOptions::default(), true).unwrap();
        assert!(prof.wrote_file);
        assert!(prof.config_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&prof.config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Second run without overwrite preserves existing config.
        let (prof2, _) =
            provision_profile_dir(dir.path(), &QbitProvisionOptions::default(), false).unwrap();
        assert!(!prof2.wrote_file);

        // Reject shell metacharacters & invalid instance IDs.
        assert!(render_qbit_config(&QbitProvisionOptions {
            instance_id: "bad;id".into(),
            ..Default::default()
        })
        .is_err());
        assert!(render_qbit_config(&QbitProvisionOptions {
            hook_enabled: true,
            monarr_binary_path: "/bin/sh;id".into(),
            ..Default::default()
        })
        .is_err());

        // Reject '.', '..', and '..' traversal segments in instance_id.
        for bad_id in [".", "..", "a..b", "..."] {
            assert!(
                render_qbit_config(&QbitProvisionOptions {
                    instance_id: bad_id.into(),
                    ..Default::default()
                })
                .is_err(),
                "expected instance_id '{bad_id}' to be rejected"
            );
        }

        // Custom Debug must redact APIKey= and Password_PBKDF2=.
        let rendered = render_qbit_config(&QbitProvisionOptions {
            password: Some(SecretString::new("top-secret-password")),
            ..Default::default()
        })
        .unwrap();
        let dbg = format!("{rendered:?}");
        assert!(
            !dbg.contains(rendered.api_key.expose_secret()),
            "Debug output must never leak APIKey"
        );
        assert!(dbg.contains("APIKey=[REDACTED]"));
        if let Some(ref hash) = rendered.password_pbkdf2 {
            assert!(
                !dbg.contains(hash),
                "Debug output must never leak Password_PBKDF2"
            );
        }

        // Enforce 0o700 on profile_dir and cfg_dir on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p_mode = fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
            let c_mode = fs::metadata(prof.config_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(p_mode, 0o700);
            assert_eq!(c_mode, 0o700);
        }
    }
}
