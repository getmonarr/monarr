mod vault_snapshot;

use anyhow::{anyhow, bail, Result};
use monarr_clients::QbittorrentBackend;
use monarr_core::config::{IndexerConfig, QbittorrentConfig};
use monarr_core::{
    translate_remote_to_local, validate_secret_key, ImportMode, MonarrConfig, QbittorrentMode,
    RemotePathMapping, SecretString, SecretVault, Zeroizing,
};
use monarr_db::{Database, DatabaseOpenOptions};
use monarr_storage::StorageEngine;
use std::fs::{self, OpenOptions};
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;
const MAX_PASSWORD_STDIN_BYTES: usize = 4096;
const MAX_VERSION_STRING_BYTES: usize = 64;

/// Media domain selector for read-only external qBittorrent readiness checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckMedia {
    #[cfg(feature = "media-tv")]
    Tv,
    #[cfg(feature = "media-movies")]
    Movie,
}

impl CheckMedia {
    fn label(self) -> &'static str {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => "TV",
            #[cfg(feature = "media-movies")]
            Self::Movie => "Movie",
        }
    }

    fn root(self, cfg: &MonarrConfig) -> &Path {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => &cfg.media.tv_root,
            #[cfg(feature = "media-movies")]
            Self::Movie => &cfg.media.movie_root,
        }
    }

    fn category(self, cfg: &MonarrConfig) -> &str {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => &cfg.media.tv_download_category,
            #[cfg(feature = "media-movies")]
            Self::Movie => &cfg.media.movie_download_category,
        }
    }

    fn canary_count(self, cfg: &MonarrConfig) -> usize {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => cfg.media.tv_canary_item_ids.len(),
            #[cfg(feature = "media-movies")]
            Self::Movie => cfg.media.movie_canary_item_ids.len(),
        }
    }

    fn category_write_field(self) -> &'static str {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => "tv_category_write_allowed",
            #[cfg(feature = "media-movies")]
            Self::Movie => "movie_category_write_allowed",
        }
    }

    fn canary_count_field(self) -> &'static str {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => "tv_canary_items",
            #[cfg(feature = "media-movies")]
            Self::Movie => "movie_canary_items",
        }
    }

    fn torznab_capable_field(self) -> &'static str {
        match self {
            #[cfg(feature = "media-tv")]
            Self::Tv => "torznab_tv_capable",
            #[cfg(feature = "media-movies")]
            Self::Movie => "torznab_movie_capable",
        }
    }
}

/// Execute read-only connectivity and storage readiness checks for an existing
/// external qBittorrent TV or Movie profile.
pub(crate) async fn run(
    media: CheckMedia,
    config_path: &Path,
    instance: &str,
    password_stdin: bool,
    check_sources: bool,
) -> Result<serde_json::Value> {
    let password_override = if password_stdin {
        Some(read_password_from_stdin_bounded()?)
    } else {
        None
    };
    run_with_options(
        media,
        config_path,
        instance,
        password_override,
        check_sources,
    )
    .await
}

#[cfg(all(test, feature = "media-tv"))]
async fn run_with_password_override(
    config_path: &Path,
    instance: &str,
    password_override: Option<SecretString>,
) -> Result<serde_json::Value> {
    run_with_options(
        CheckMedia::Tv,
        config_path,
        instance,
        password_override,
        false,
    )
    .await
}

async fn run_with_options(
    media: CheckMedia,
    config_path: &Path,
    instance: &str,
    password_override: Option<SecretString>,
    check_sources: bool,
) -> Result<serde_json::Value> {
    run_with_options_and_vault_env(
        media,
        config_path,
        instance,
        password_override,
        check_sources,
        None,
    )
    .await
}

#[derive(Clone, Copy, Default)]
struct VaultKeyEnvOverride<'a> {
    key_file: Option<&'a str>,
    key: Option<&'a str>,
}

async fn run_with_options_and_vault_env(
    media: CheckMedia,
    config_path: &Path,
    instance: &str,
    password_override: Option<SecretString>,
    check_sources: bool,
    vault_env_override: Option<VaultKeyEnvOverride<'_>>,
) -> Result<serde_json::Value> {
    let inst = instance.trim();
    if inst.is_empty() || inst.chars().any(char::is_control) {
        bail!("--instance must be a non-empty identifier without control characters");
    }

    let cfg = load_existing_private_config(config_path)?;
    validate_module_toggles(&cfg, media)?;

    let mut qbit = resolve_exact_external_instance(&cfg, inst)?;
    let category = media.category(&cfg).to_string();
    validate_category(&category, media.label())?;
    if password_override.is_none() {
        resolve_qbit_vault_credentials(&cfg, &mut qbit, vault_env_override).await?;
    }
    apply_and_validate_auth(&mut qbit, password_override)?;
    let canon_download_roots = validate_storage_and_client_paths(&cfg, &qbit, media)?;
    let torznabs = if check_sources {
        validate_source_check_prereqs(&cfg)?
    } else {
        Vec::new()
    };

    let hardlink_possible = compute_hardlink_possible(&cfg, media)?;
    let category_write_allowed = !qbit.read_only
        || qbit
            .allowed_write_categories
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&category));

    let mut counts = serde_json::json!({
        "download_roots": cfg.storage.download_roots.len(),
        "path_mappings": qbit.path_mappings.len(),
        "allowed_write_categories": qbit.allowed_write_categories.len(),
    });
    counts[media.canary_count_field()] = serde_json::json!(media.canary_count(&cfg));

    let read_only = qbit.read_only;
    let auto_import_on_complete = cfg.media.auto_import_on_complete;
    let qbit_mappings = qbit.path_mappings.clone();

    let backend = QbittorrentBackend::new(qbit)
        .map_err(|_| anyhow!("failed to initialize external qBittorrent client"))?;
    let caps = backend
        .ensure_capabilities()
        .await
        .map_err(|_| anyhow!("failed to connect to external qBittorrent or query capabilities"))?;

    let app_version = validate_safe_version(&caps.app_version, "app_version")?;
    let api_version = validate_safe_version(&caps.webapi_version, "api_version")?;

    let source_checks = if check_sources {
        Some(
            run_source_checks(
                media,
                &backend,
                &category,
                &qbit_mappings,
                &canon_download_roots,
                &torznabs,
            )
            .await?,
        )
    } else {
        None
    };

    let mut report = serde_json::json!({
        "ready_for_inspection_only": true,
        "app_version": app_version,
        "api_version": api_version,
        "hardlink_possible": hardlink_possible,
        "read_only": read_only,
        "write_permitted": category_write_allowed,
        "auto_import_on_complete": auto_import_on_complete,
        "counts": counts,
    });
    report[media.category_write_field()] = serde_json::json!(category_write_allowed);
    if let Some(checks) = source_checks {
        report["source_checks"] = checks;
    }
    Ok(report)
}

fn validate_clean_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        bail!("{label} path cannot be empty");
    }
    if raw.contains('\0') {
        bail!("{label} path contains forbidden NUL byte");
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            bail!("{label} path contains forbidden parent traversal segment");
        }
    }
    Ok(())
}

fn load_existing_private_config(config_path: &Path) -> Result<MonarrConfig> {
    validate_clean_path(config_path, "configuration")?;

    let link_meta = fs::symlink_metadata(config_path)
        .map_err(|_| anyhow!("configuration file does not exist or is inaccessible"))?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        bail!("configuration path must be a regular non-symlink file");
    }

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(config_path)
            .map_err(|_| anyhow!("failed opening configuration file"))?
    };
    #[cfg(not(unix))]
    let file =
        fs::File::open(config_path).map_err(|_| anyhow!("failed opening configuration file"))?;

    let meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting configuration file"))?;
    if !meta.is_file() {
        bail!("configuration path is not a regular file");
    }
    if meta.len() > MAX_CONFIG_BYTES as u64 {
        bail!("configuration file exceeds maximum allowed size");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!("configuration file must be private (no group or world permissions)");
        }
    }

    let mut raw_bytes = Zeroizing::new(Vec::with_capacity(
        (meta.len() as usize).min(MAX_CONFIG_BYTES),
    ));
    file.take((MAX_CONFIG_BYTES as u64) + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|_| anyhow!("failed reading configuration file"))?;
    if raw_bytes.len() > MAX_CONFIG_BYTES {
        bail!("configuration file exceeds maximum allowed size");
    }

    let raw_text = Zeroizing::new(
        String::from_utf8(std::mem::take(&mut *raw_bytes))
            .map_err(|_| anyhow!("configuration file is not valid UTF-8"))?,
    );
    MonarrConfig::from_toml_str(&raw_text)
        .map_err(|_| anyhow!("configuration file failed to parse"))
}

fn validate_module_toggles(cfg: &MonarrConfig, media: CheckMedia) -> Result<()> {
    if !cfg.modules.bt_external {
        bail!("bt-external module is disabled in configuration");
    }
    match media {
        #[cfg(feature = "media-tv")]
        CheckMedia::Tv => {
            if !cfg.modules.media_tv {
                bail!("media-tv module is disabled in configuration");
            }
        }
        #[cfg(feature = "media-movies")]
        CheckMedia::Movie => {
            if !cfg.modules.media_movies {
                bail!("media-movies module is disabled in configuration");
            }
        }
    }
    Ok(())
}

fn resolve_exact_external_instance(
    cfg: &MonarrConfig,
    instance: &str,
) -> Result<QbittorrentConfig> {
    let mut matches: Vec<&QbittorrentConfig> = Vec::new();
    if let Some(primary) = cfg.clients.qbittorrent.as_ref() {
        if primary.effective_instance_id() == instance {
            matches.push(primary);
        }
    }
    for inst in &cfg.clients.qbittorrent_instances {
        if inst.effective_instance_id() == instance {
            matches.push(inst);
        }
    }

    if matches.is_empty() {
        bail!("requested qBittorrent instance is not configured");
    }
    if matches.len() > 1 {
        bail!("multiple qBittorrent instances share the requested identifier");
    }

    let qbit = matches[0].clone();
    if qbit.mode != QbittorrentMode::External {
        bail!("requested qBittorrent instance is not in external mode");
    }
    if qbit.url.trim().is_empty() || monarr_core::validate_qbit_instance_url(&qbit.url).is_err() {
        bail!("external qBittorrent client URL is missing or invalid");
    }
    Ok(qbit)
}

fn validate_category(raw: &str, label: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        bail!("{label} download category is missing or invalid");
    }
    Ok(())
}

fn is_unresolved_secret(raw: &str) -> bool {
    let t = raw.trim();
    t.starts_with("${")
        || t.starts_with("vault:")
        || t.starts_with("VAULT:")
        || t.starts_with("__MONARR_SECRET_REF_")
        || t == "[REDACTED]"
}

fn parse_explicit_vault_ref(raw: &str) -> Option<&str> {
    raw.trim()
        .strip_prefix("${secret:")
        .and_then(|rest| rest.strip_suffix('}'))
}

fn extract_allowed_qbit_vault_key(
    raw: &str,
    allowed_slots: &[String],
    field_label: &str,
) -> Result<Option<String>> {
    let Some(key_raw) = parse_explicit_vault_ref(raw) else {
        return Ok(None);
    };
    let key = validate_secret_key(key_raw).map_err(|_| {
        anyhow!("configured qBittorrent {field_label} has an invalid vault secret reference")
    })?;
    if !allowed_slots.iter().any(|allowed| allowed == &key) {
        bail!(
            "configured qBittorrent {field_label} references an unsupported or unresolved vault secret"
        );
    }
    Ok(Some(key))
}

fn load_readonly_vault(
    data_dir: &Path,
    vault_env_override: Option<VaultKeyEnvOverride<'_>>,
) -> Result<SecretVault> {
    let (owned_key_file, owned_key);
    let (key_file_env, key_env) = match vault_env_override {
        Some(ov) => (ov.key_file, ov.key),
        None => {
            owned_key_file = std::env::var("MONARR_VAULT_KEY_FILE").ok();
            owned_key = std::env::var("MONARR_VAULT_KEY").ok();
            (owned_key_file.as_deref(), owned_key.as_deref())
        }
    };

    let key_file = key_file_env.map(str::trim).filter(|s| !s.is_empty());
    let key = key_env.map(str::trim).filter(|s| !s.is_empty());

    if let Some(raw_path) = key_file {
        validate_clean_path(Path::new(raw_path), "vault key")?;
    } else if key.is_none() {
        validate_clean_path(data_dir, "data directory")?;
    }

    SecretVault::load_existing_with_overrides(data_dir, key_file, key).map_err(|_| {
        if key_file.is_some() {
            anyhow!("failed loading vault key from MONARR_VAULT_KEY_FILE")
        } else if key.is_some() {
            anyhow!("MONARR_VAULT_KEY must be 64 hex chars (32 bytes) or 32-byte base64")
        } else {
            anyhow!("vault key is missing or unreadable for configured secret reference")
        }
    })
}

struct ScopedVaultDb {
    // Drop `db` (joining its actor thread) before `_snapshot` removes the temp dir.
    db: Database,
    _snapshot: vault_snapshot::VaultSnapshot,
}

fn open_readonly_vault_db(cfg: &MonarrConfig) -> Result<ScopedVaultDb> {
    let db_path = cfg.resolved_db_path();
    validate_clean_path(&db_path, "database")?;
    let snapshot = vault_snapshot::create_private_snapshot(&db_path)?;
    let db = Database::open_with_options(
        snapshot.db_path(),
        DatabaseOpenOptions {
            read_only: true,
            allow_corrupt_readonly: false,
        },
    )
    .map_err(|_| anyhow!("failed opening vault database in read-only mode"))?;
    Ok(ScopedVaultDb {
        db,
        _snapshot: snapshot,
    })
}

async fn resolve_vault_slot(
    db: &Database,
    vault: &SecretVault,
    key: &str,
    field_label: &str,
) -> Result<SecretString> {
    let blob = db
        .get_vault_secret_blob(key)
        .await
        .map_err(|_| anyhow!("failed reading vault secret for qBittorrent {field_label}"))?
        .ok_or_else(|| anyhow!("configured qBittorrent {field_label} vault secret is missing"))?;
    let secret = vault
        .open(key, &blob.ciphertext, &blob.nonce)
        .map_err(|_| anyhow!("failed decrypting vault secret for qBittorrent {field_label}"))?;
    let raw = secret.expose_secret();
    if raw.trim().is_empty() {
        bail!("configured qBittorrent {field_label} vault secret is empty");
    }
    if raw.chars().any(char::is_control) {
        bail!("configured qBittorrent {field_label} vault secret contains forbidden control characters");
    }
    if is_unresolved_secret(raw) {
        bail!("configured qBittorrent {field_label} vault secret is an unresolved reference");
    }
    Ok(secret)
}

async fn resolve_qbit_vault_credentials(
    cfg: &MonarrConfig,
    qbit: &mut QbittorrentConfig,
    vault_env_override: Option<VaultKeyEnvOverride<'_>>,
) -> Result<()> {
    let pw_slots = qbit.vault_password_keys();
    let api_slots = qbit.vault_api_key_keys();

    let pw_key =
        extract_allowed_qbit_vault_key(qbit.password.expose_secret(), &pw_slots, "password")?;
    let api_key = match qbit.api_key.as_ref() {
        Some(existing) => {
            extract_allowed_qbit_vault_key(existing.expose_secret(), &api_slots, "api_key")?
        }
        None => None,
    };

    if pw_key.is_none() && api_key.is_none() {
        return Ok(());
    }

    let scoped_db = open_readonly_vault_db(cfg)?;
    let vault = load_readonly_vault(&cfg.general.data_dir, vault_env_override)?;

    if let Some(ref key) = pw_key {
        qbit.password = resolve_vault_slot(&scoped_db.db, &vault, key, "password").await?;
    }
    if let Some(ref key) = api_key {
        qbit.api_key = Some(resolve_vault_slot(&scoped_db.db, &vault, key, "api_key").await?);
    }
    drop(scoped_db);
    Ok(())
}

fn apply_and_validate_auth(
    qbit: &mut QbittorrentConfig,
    password_override: Option<SecretString>,
) -> Result<()> {
    if let Some(pw) = password_override {
        let raw_pw = pw.expose_secret();
        if raw_pw.trim_end_matches(['\r', '\n']).is_empty()
            || raw_pw.chars().any(char::is_control)
            || is_unresolved_secret(raw_pw)
        {
            bail!("password override is empty or invalid");
        }
        if qbit.username.trim().is_empty() {
            bail!("configured qBittorrent username is required when overriding password");
        }
        // Clear any configured API key so password override cannot silently
        // authenticate via a different account's Bearer token.
        qbit.api_key = None;
        qbit.password = pw;
        return Ok(());
    }

    let mut has_valid_api_key = false;
    if let Some(ref api_key) = qbit.api_key {
        let raw = api_key.expose_secret().trim();
        if !raw.is_empty() {
            if is_unresolved_secret(raw) {
                bail!("configured qBittorrent api_key is an unresolved vault or secret reference");
            }
            has_valid_api_key = monarr_core::is_valid_qbit_api_key(raw);
        }
    }

    if !qbit.password.is_empty() && is_unresolved_secret(qbit.password.expose_secret()) {
        bail!("configured qBittorrent password is an unresolved vault or secret reference");
    }

    let has_cookie_creds =
        !qbit.username.trim().is_empty() && !qbit.password.expose_secret().is_empty();
    if !has_valid_api_key && !has_cookie_creds {
        if qbit
            .api_key
            .as_ref()
            .is_some_and(|k| !k.expose_secret().trim().is_empty())
        {
            bail!(
                "configured qBittorrent api_key is invalid and no usable username/password is configured"
            );
        }
        bail!("external qBittorrent client requires usable api_key or username/password");
    }
    Ok(())
}

fn parse_bounded_password_bytes(raw: &[u8]) -> Result<SecretString> {
    if raw.len() > MAX_PASSWORD_STDIN_BYTES {
        bail!("password from stdin exceeds maximum allowed length");
    }
    let text =
        std::str::from_utf8(raw).map_err(|_| anyhow!("password from stdin is not valid UTF-8"))?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        bail!("password from stdin cannot be empty");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("password from stdin contains forbidden control characters");
    }
    if is_unresolved_secret(trimmed) {
        bail!("password from stdin cannot be an unresolved vault or secret reference");
    }
    Ok(SecretString::new(trimmed.to_string()))
}

fn read_bounded_password_line<R: std::io::BufRead>(reader: R) -> Result<SecretString> {
    let mut buf = Zeroizing::new(Vec::with_capacity(128));
    reader
        .take((MAX_PASSWORD_STDIN_BYTES as u64) + 2)
        .read_until(b'\n', &mut buf)
        .map_err(|_| anyhow!("failed reading password from stdin"))?;
    parse_bounded_password_bytes(&buf)
}

fn read_password_from_stdin_bounded() -> Result<SecretString> {
    if std::io::stdin().is_terminal() {
        struct EchoGuard(bool);
        impl Drop for EchoGuard {
            fn drop(&mut self) {
                if self.0 {
                    let _ = std::process::Command::new("stty")
                        .arg("echo")
                        .stdin(std::process::Stdio::inherit())
                        .status();
                    eprintln!();
                }
            }
        }

        let stty_ok = std::process::Command::new("stty")
            .arg("-echo")
            .stdin(std::process::Stdio::inherit())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !stty_ok {
            bail!("hidden TTY echo is unavailable; pipe password to stdin instead");
        }
        let _guard = EchoGuard(true);
        eprint!("Enter qBittorrent password (input hidden): ");
        let _ = std::io::stderr().flush();

        return read_bounded_password_line(std::io::stdin().lock());
    }

    let mut buf = Zeroizing::new(Vec::with_capacity(128));
    std::io::stdin()
        .lock()
        .take((MAX_PASSWORD_STDIN_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| anyhow!("failed reading password from stdin"))?;
    parse_bounded_password_bytes(&buf)
}

fn validate_allowed_existing_dir(path: &Path, label: &str) -> Result<PathBuf> {
    validate_clean_path(path, label)?;
    let meta = fs::metadata(path)
        .map_err(|_| anyhow!("{label} directory does not exist or is inaccessible"))?;
    if !meta.is_dir() {
        bail!("{label} path is not a directory");
    }
    let canon =
        fs::canonicalize(path).map_err(|_| anyhow!("failed resolving {label} directory"))?;
    if canon.parent().is_none() {
        bail!("{label} cannot be filesystem root");
    }
    Ok(canon)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn validate_storage_and_client_paths(
    cfg: &MonarrConfig,
    qbit: &QbittorrentConfig,
    media: CheckMedia,
) -> Result<Vec<PathBuf>> {
    for mapping in &qbit.path_mappings {
        mapping
            .validate()
            .map_err(|_| anyhow!("external qBittorrent path mapping is invalid"))?;
    }

    if cfg.storage.download_roots.is_empty() {
        bail!("at least one download storage root must be configured");
    }

    let mut canon_downloads = Vec::with_capacity(cfg.storage.download_roots.len());
    for root in &cfg.storage.download_roots {
        canon_downloads.push(validate_allowed_existing_dir(root, "download storage")?);
    }
    let media_label = format!("{} storage", media.label());
    let canon_media = validate_allowed_existing_dir(media.root(cfg), &media_label)?;

    for (i, a) in canon_downloads.iter().enumerate() {
        for b in canon_downloads.iter().skip(i + 1) {
            if paths_overlap(a, b) {
                bail!("download storage roots must be distinct without overlapping paths");
            }
        }
        if paths_overlap(a, &canon_media) {
            bail!(
                "download storage root and {} storage root must be distinct without overlapping paths",
                media.label()
            );
        }
    }
    Ok(canon_downloads)
}

#[cfg(feature = "indexers")]
fn validate_optional_secret(secret: Option<&SecretString>, label: &str) -> Result<()> {
    if let Some(s) = secret {
        let raw = s.expose_secret();
        if raw.trim().is_empty() {
            bail!("{label} is empty");
        }
        if is_unresolved_secret(raw) {
            bail!("{label} is an unresolved vault or secret reference");
        }
    }
    Ok(())
}

fn validate_source_check_prereqs(cfg: &MonarrConfig) -> Result<Vec<&IndexerConfig>> {
    #[cfg(not(feature = "indexers"))]
    {
        let _ = cfg;
        bail!("'indexers' Cargo feature is required for --check-sources");
    }
    #[cfg(feature = "indexers")]
    {
        if !cfg.modules.indexers {
            bail!("indexers module is disabled in configuration");
        }

        let torznabs: Vec<&IndexerConfig> = cfg
            .indexers
            .iter()
            .filter(|idx| idx.enabled && idx.kind == monarr_core::config::IndexerKind::Torznab)
            .collect();
        if torznabs.is_empty() {
            bail!("at least one enabled Torznab indexer is required for --check-sources");
        }

        for idx in &torznabs {
            let url = idx.url.trim();
            if url.is_empty() || is_unresolved_secret(url) {
                bail!("enabled Torznab indexer URL is missing or unresolved");
            }
            monarr_indexers::validate_indexer_url(url, &idx.id)
                .map_err(|_| anyhow!("enabled Torznab indexer URL is missing or invalid"))?;
            validate_optional_secret(idx.api_key.as_ref(), "enabled Torznab api_key")?;
            validate_optional_secret(idx.api_user.as_ref(), "enabled Torznab api_user")?;
            validate_optional_secret(idx.passkey.as_ref(), "enabled Torznab passkey")?;
            validate_optional_secret(idx.cookie.as_ref(), "enabled Torznab cookie")?;
            if let Some(ref proxy) = idx.proxy_url {
                if proxy.trim().is_empty() || is_unresolved_secret(proxy) {
                    bail!("enabled Torznab proxy_url is empty or unresolved");
                }
            }
        }

        Ok(torznabs)
    }
}

fn verify_category_save_path(
    label: &str,
    qbit_mappings: &[RemotePathMapping],
    remote_path: &Path,
    canon_download_roots: &[PathBuf],
) -> Result<()> {
    let remote_label = format!("{label} category remote save");
    validate_clean_path(remote_path, &remote_label)?;
    if !remote_path.is_absolute() {
        bail!("{label} category remote save path must be absolute");
    }

    let clean_remote: PathBuf = remote_path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let mut best_match: Option<(usize, PathBuf)> = None;
    let mut ambiguous = false;
    for mapping in qbit_mappings {
        let (r_pref, l_pref) = mapping
            .validate()
            .map_err(|_| anyhow!("external qBittorrent path mapping is invalid"))?;
        if clean_remote.strip_prefix(&r_pref).is_ok() {
            let score = r_pref.components().count() * 1024 + r_pref.as_os_str().len();
            match &best_match {
                Some((best_score, best_local)) if score == *best_score => {
                    if *best_local != l_pref {
                        ambiguous = true;
                    }
                }
                Some((best_score, _)) if score < *best_score => {}
                _ => {
                    best_match = Some((score, l_pref));
                    ambiguous = false;
                }
            }
        }
    }
    if ambiguous {
        bail!("{label} category remote save path matches multiple ambiguous qBittorrent path mappings");
    }

    let local_path = translate_remote_to_local(qbit_mappings, remote_path)
        .map_err(|_| anyhow!("failed translating {label} category remote save path"))?;
    let local_label = format!("{label} category local save");
    validate_clean_path(&local_path, &local_label)?;
    if !local_path.is_absolute() {
        bail!("{label} category mapped local save path must be absolute");
    }

    let link_meta = fs::symlink_metadata(&local_path).map_err(|_| {
        anyhow!("{label} category save directory does not exist or is inaccessible")
    })?;
    if link_meta.file_type().is_symlink() || !link_meta.is_dir() {
        bail!("{label} category save path must be a proper directory (not a symlink or file)");
    }

    let canon_local = fs::canonicalize(&local_path)
        .map_err(|_| anyhow!("failed resolving {label} category save directory"))?;
    if canon_local.parent().is_none() {
        bail!("{label} category save directory cannot be filesystem root");
    }

    let matched_roots = canon_download_roots
        .iter()
        .filter(|root| canon_local.starts_with(root))
        .count();
    if matched_roots == 0 {
        bail!("{label} category save directory is outside configured download roots");
    }
    if matched_roots > 1 {
        bail!("{label} category save directory matches multiple download roots");
    }
    Ok(())
}

async fn run_source_checks(
    media: CheckMedia,
    backend: &QbittorrentBackend,
    category: &str,
    qbit_mappings: &[RemotePathMapping],
    canon_download_roots: &[PathBuf],
    torznabs: &[&IndexerConfig],
) -> Result<serde_json::Value> {
    let remote_save_path = backend
        .category_save_path_for_default_add(category)
        .await
        .map_err(|_| {
            anyhow!(
                "failed to query {} category save path from external qBittorrent",
                media.label()
            )
        })?;
    verify_category_save_path(
        media.label(),
        qbit_mappings,
        &remote_save_path,
        canon_download_roots,
    )?;

    #[cfg(feature = "indexers")]
    {
        for torznab in torznabs {
            match media {
                #[cfg(feature = "media-tv")]
                CheckMedia::Tv => {
                    monarr_indexers::probe_tv_capabilities(torznab)
                        .await
                        .map_err(|_| {
                            anyhow!("enabled Torznab indexer failed TV capability probe")
                        })?;
                }
                #[cfg(feature = "media-movies")]
                CheckMedia::Movie => {
                    monarr_indexers::probe_movie_capabilities(torznab)
                        .await
                        .map_err(|_| {
                            anyhow!("enabled Torznab indexer failed Movie capability probe")
                        })?;
                }
            }
        }
    }
    #[cfg(not(feature = "indexers"))]
    {
        let _ = torznabs;
        bail!("'indexers' Cargo feature is required for --check-sources");
    }

    let mut checks = serde_json::json!({
        "category_path_verified": true,
    });
    checks[media.torznab_capable_field()] = serde_json::json!(torznabs.len());
    Ok(checks)
}

fn compute_hardlink_possible(cfg: &MonarrConfig, media: CheckMedia) -> Result<bool> {
    let import_allows = matches!(
        cfg.storage.import_mode,
        ImportMode::Hardlink | ImportMode::HardlinkOrCopy
    );
    if !import_allows {
        return Ok(false);
    }
    let media_root = media.root(cfg);
    for dl in &cfg.storage.download_roots {
        let same = StorageEngine::same_filesystem(dl, media_root)
            .map_err(|_| anyhow!("failed inspecting storage root filesystems"))?;
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_safe_version(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_VERSION_STRING_BYTES {
        bail!("qBittorrent {label} is missing or exceeds safe length");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        bail!("qBittorrent {label} contains unsafe characters");
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_dir(prefix: &str) -> (TempDirGuard, PathBuf) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        (TempDirGuard(dir.clone()), dir)
    }

    fn write_private_config(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    async fn spawn_qbit_stub(
        seen_requests: Arc<Mutex<Vec<(String, String)>>>,
        hit_count: Arc<AtomicUsize>,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen_requests);
                let hits = Arc::clone(&hit_count);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    hits.fetch_add(1, Ordering::SeqCst);
                    seen.lock().unwrap().push((method.clone(), path.clone()));

                    let (status, headers, body) = match (method.as_str(), path.as_str()) {
                        ("POST", "/api/v2/auth/login") => (
                            "200 OK",
                            "Set-Cookie: SID=stubsid; Path=/; HttpOnly\r\n",
                            "Ok.",
                        ),
                        ("GET", "/api/v2/app/version") => ("200 OK", "", "v5.1.2"),
                        ("GET", "/api/v2/app/webapiVersion") => ("200 OK", "", "2.11.4"),
                        ("GET", "/api/v2/app/buildInfo") => {
                            ("200 OK", "", r#"{"libtorrent":"2.0.11"}"#)
                        }
                        _ => ("500 Internal Server Error", "", "unexpected endpoint"),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        addr
    }

    type SeenQbitRequest = (String, String, Option<String>, Option<String>);

    async fn spawn_qbit_v52_bearer_stub(
        expected_key: &'static str,
        seen_requests: Arc<Mutex<Vec<SeenQbitRequest>>>,
        hit_count: Arc<AtomicUsize>,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen_requests);
                let hits = Arc::clone(&hit_count);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let auth_header = req
                        .lines()
                        .skip(1)
                        .take_while(|line| !line.trim().is_empty())
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("authorization")
                                .then(|| value.trim().to_string())
                        });
                    let x_api_key_header = req
                        .lines()
                        .skip(1)
                        .take_while(|line| !line.trim().is_empty())
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("x-api-key")
                                .then(|| value.trim().to_string())
                        });
                    hits.fetch_add(1, Ordering::SeqCst);
                    seen.lock().unwrap().push((
                        method.clone(),
                        path.clone(),
                        auth_header.clone(),
                        x_api_key_header,
                    ));

                    let expected_auth = format!("Bearer {expected_key}");
                    let (status, body) = if auth_header.as_deref() != Some(expected_auth.as_str()) {
                        ("401 Unauthorized", "Unauthorized")
                    } else {
                        match (method.as_str(), path.as_str()) {
                            ("GET", "/api/v2/app/version") => ("200 OK", "v5.2.4"),
                            ("GET", "/api/v2/app/webapiVersion") => ("200 OK", "2.14.1"),
                            ("GET", "/api/v2/app/buildInfo") => {
                                ("200 OK", r#"{"libtorrent":"2.0.11"}"#)
                            }
                            _ => ("500 Internal Server Error", "unexpected endpoint"),
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        addr
    }

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    fn assert_v52_bearer_only_requests(requests: &[SeenQbitRequest], expected_key: Option<&str>) {
        assert!(!requests.is_empty());
        let expected_auth = expected_key.map(|k| format!("Bearer {k}"));
        if let Some(ref expected) = expected_auth {
            assert_eq!(requests[0].2.as_deref(), Some(expected.as_str()));
            assert_eq!(requests[0].3.as_deref(), None);
        }
        for (method, path, auth, x_api_key) in requests {
            assert_eq!(method, "GET", "unexpected non-GET request: {method} {path}");
            assert_ne!(
                path, "/api/v2/auth/login",
                "unexpected cookie login request"
            );
            assert!(!path.contains("/torrents/"), "unexpected path: {path}");
            assert!(!path.contains("preferences"), "unexpected path: {path}");
            if let (Some(ref expected_bearer), Some(expected_raw)) = (&expected_auth, expected_key)
            {
                let bearer_only = auth.as_deref() == Some(expected_bearer.as_str())
                    && x_api_key.as_deref().is_none();
                let x_api_key_only =
                    auth.as_deref().is_none() && x_api_key.as_deref() == Some(expected_raw);
                assert!(
                    bearer_only || x_api_key_only,
                    "unexpected auth headers on {method} {path}: auth={auth:?} x_api_key={x_api_key:?}"
                );
            }
        }
    }

    #[cfg(feature = "media-tv")]
    fn base_config_toml(url: &str, dl_dir: &Path, tv_dir: &Path, extra_qbit: &str) -> String {
        format!(
            r#"
[modules]
bt_external = true
media_tv = true

[storage]
download_roots = ["{dl}"]
import_mode = "hardlink_or_copy"

[media]
tv_root = "{tv}"
tv_download_category = "tv-sonarr"
auto_import_on_complete = true

[clients.qbittorrent]
id = "tv-qbit"
url = "{url}"
username = "admin"
password = "initial-password"
mode = "external"
{extra_qbit}
"#,
            dl = dl_dir.display(),
            tv = tv_dir.display(),
        )
    }

    #[cfg(feature = "media-movies")]
    fn base_movie_config_toml(
        url: &str,
        dl_dir: &Path,
        movie_dir: &Path,
        extra_qbit: &str,
    ) -> String {
        format!(
            r#"
[modules]
bt_external = true
media_movies = true

[storage]
download_roots = ["{dl}"]
import_mode = "hardlink_or_copy"

[media]
movie_root = "{movie}"
movie_download_category = "radarr"
movie_canary_item_ids = ["movie-1", "movie-2"]
auto_import_on_complete = true

[clients.qbittorrent]
id = "movie-qbit"
url = "{url}"
username = "admin"
password = "initial-password"
mode = "external"
{extra_qbit}
"#,
            dl = dl_dir.display(),
            movie = movie_dir.display(),
        )
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_loopback_stub_exercises_no_writes_or_torrents_or_preferences() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-ok");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(Arc::clone(&seen), Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(
            &cfg_path,
            &base_config_toml(&url, &dl_dir, &tv_dir, "read_only = true\n"),
        );

        let report = run_with_password_override(
            &cfg_path,
            "tv-qbit",
            Some(SecretString::new("override-secret")),
        )
        .await
        .expect("tv-check should succeed against loopback stub");

        assert_eq!(report["ready_for_inspection_only"], true);
        assert_eq!(report["app_version"], "v5.1.2");
        assert_eq!(report["api_version"], "2.11.4");
        assert_eq!(report["hardlink_possible"], true);
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], false);
        assert_eq!(report["tv_category_write_allowed"], false);
        assert_eq!(report["auto_import_on_complete"], true);
        assert_eq!(report["counts"]["download_roots"], 1);

        let rendered = serde_json::to_string(&report).unwrap();
        assert!(!rendered.contains("127.0.0.1"), "{rendered}");
        assert!(!rendered.contains("http://"), "{rendered}");
        assert!(
            !rendered.contains(&dl_dir.display().to_string()),
            "{rendered}"
        );
        assert!(
            !rendered.contains(&tv_dir.display().to_string()),
            "{rendered}"
        );
        assert!(!rendered.contains("override-secret"), "{rendered}");

        let requests = seen.lock().unwrap();
        assert!(!requests.is_empty());
        for (method, path) in requests.iter() {
            assert!(!path.contains("/torrents/"), "unexpected path: {path}");
            assert!(!path.contains("preferences"), "unexpected path: {path}");
            if method == "POST" {
                assert_eq!(path, "/api/v2/auth/login");
            }
        }

        assert_eq!(fs::read_dir(&dl_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&tv_dir).unwrap().count(), 0);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_rejects_missing_and_overlapping_paths_before_network() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-paths");
        let dl_dir = dir.join("downloads");
        let missing_tv = dir.join("missing-tv");
        fs::create_dir_all(&dl_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(&cfg_path, &base_config_toml(&url, &dl_dir, &missing_tv, ""));
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("TV storage"), "{err}");
        assert!(!err.contains(&missing_tv.display().to_string()), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Overlapping download root and TV root must also fail before network.
        let nested_tv = dl_dir.join("tv");
        fs::create_dir_all(&nested_tv).unwrap();
        write_private_config(&cfg_path, &base_config_toml(&url, &dl_dir, &nested_tv, ""));
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("distinct without overlapping"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_rejects_category_and_mode_and_vault_failures_before_network() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-mode-cat");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");

        // Mode failure: managed instead of external.
        let managed_toml = base_config_toml(&url, &dl_dir, &tv_dir, "")
            .replace(r#"mode = "external""#, r#"mode = "managed""#);
        write_private_config(&cfg_path, &managed_toml);
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("external mode"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Category failure: empty tv_download_category.
        let empty_cat_toml = base_config_toml(&url, &dl_dir, &tv_dir, "").replace(
            r#"tv_download_category = "tv-sonarr""#,
            r#"tv_download_category = """#,
        );
        write_private_config(&cfg_path, &empty_cat_toml);
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("TV download category"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Unresolved vault string in password must fail before network.
        let vault_toml = base_config_toml(&url, &dl_dir, &tv_dir, "").replace(
            r#"password = "initial-password""#,
            r#"password = "vault:qbit.password""#,
        );
        write_private_config(&cfg_path, &vault_toml);
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unresolved"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Duplicate instance IDs must be rejected before network.
        let dup_toml = format!(
            "{}\n[[clients.qbittorrent_instances]]\nid = \"tv-qbit\"\nurl = \"{url}\"\nmode = \"external\"\n",
            base_config_toml(&url, &dl_dir, &tv_dir, "")
        );
        write_private_config(&cfg_path, &dup_toml);
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("multiple qBittorrent instances"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn tv_check_password_stdin_parser_enforces_bounds_and_safety() {
        assert!(parse_bounded_password_bytes(b"").is_err());
        assert!(parse_bounded_password_bytes(b"\n").is_err());
        assert!(parse_bounded_password_bytes(b"bad\x00pass").is_err());
        assert!(parse_bounded_password_bytes(b"${QBIT_PASS}").is_err());
        assert!(parse_bounded_password_bytes(b"vault:qbit.password").is_err());

        let too_long = vec![b'a'; MAX_PASSWORD_STDIN_BYTES + 1];
        assert!(parse_bounded_password_bytes(&too_long).is_err());

        let ok = parse_bounded_password_bytes(b"s3cr3t-pass\r\n").unwrap();
        assert_eq!(ok.expose_secret(), "s3cr3t-pass");
    }

    #[test]
    fn tv_check_bounded_password_line_stops_at_newline_and_enforces_limit() {
        let mut cursor = std::io::Cursor::new(b"tty-secret\nremaining-data".as_slice());
        let parsed = read_bounded_password_line(&mut cursor).unwrap();
        assert_eq!(parsed.expose_secret(), "tty-secret");
        assert_eq!(cursor.position(), b"tty-secret\n".len() as u64);

        let oversized = vec![b'a'; MAX_PASSWORD_STDIN_BYTES + 1];
        assert!(read_bounded_password_line(std::io::Cursor::new(oversized)).is_err());
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_read_only_with_allowed_write_category_permits_tv_write() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-allowed-cat");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, hits).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(
            &cfg_path,
            &base_config_toml(
                &url,
                &dl_dir,
                &tv_dir,
                "read_only = true\nallowed_write_categories = [\"TV-Sonarr\"]\n",
            ),
        );

        let report = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .expect("tv-check should permit limited write for allowed TV category");
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], true);
        assert_eq!(report["tv_category_write_allowed"], true);
        assert_eq!(report["counts"]["allowed_write_categories"], 1);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_auth_override_clears_api_key_and_rejects_missing_or_malformed_inputs() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-auth");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let mut qbit = QbittorrentConfig {
            url: url.clone(),
            username: "admin".to_string(),
            password: SecretString::new("old-pw"),
            api_key: Some(SecretString::new("qbt_0123456789abcdef0123456789ab")),
            ..Default::default()
        };
        apply_and_validate_auth(&mut qbit, Some(SecretString::new("new-pw"))).unwrap();
        assert!(qbit.api_key.is_none());
        assert_eq!(qbit.password.expose_secret(), "new-pw");

        let mut missing_user = QbittorrentConfig {
            url: url.clone(),
            username: String::new(),
            api_key: Some(SecretString::new("qbt_0123456789abcdef0123456789ab")),
            ..Default::default()
        };
        assert!(apply_and_validate_auth(&mut missing_user, Some(SecretString::new("pw"))).is_err());

        let mut empty_auth = QbittorrentConfig {
            url: url.clone(),
            ..Default::default()
        };
        assert!(apply_and_validate_auth(&mut empty_auth, None).is_err());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(
            &cfg_path,
            "[clients.qbittorrent]\npassword = \"super-secret-leak-test\"\n[broken",
        );
        let err = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse"), "{err}");
        assert!(!err.contains("super-secret-leak-test"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_read_only_rejects_whitespace_padded_allowed_write_category() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-cat-ws");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, hits).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(
            &cfg_path,
            &base_config_toml(
                &url,
                &dl_dir,
                &tv_dir,
                "read_only = true\nallowed_write_categories = [\" tv-sonarr \"]\n",
            ),
        );

        let report = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .expect("tv-check should succeed and report write disallowed");
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], false);
        assert_eq!(report["tv_category_write_allowed"], false);

        // Whitespace in tv_download_category must also not match an untrimmed allowlist entry.
        let padded_cat_toml = base_config_toml(
            &url,
            &dl_dir,
            &tv_dir,
            "read_only = true\nallowed_write_categories = [\"tv-sonarr\"]\n",
        )
        .replace(
            r#"tv_download_category = "tv-sonarr""#,
            r#"tv_download_category = " tv-sonarr ""#,
        );
        write_private_config(&cfg_path, &padded_cat_toml);

        let report = run_with_password_override(&cfg_path, "tv-qbit", None)
            .await
            .expect("tv-check should succeed and report write disallowed");
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], false);
        assert_eq!(report["tv_category_write_allowed"], false);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_rejects_unexpected_redirect_without_following() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-redirect");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_clone = Arc::clone(&target_hits);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = target_listener.accept().await {
                target_hits_clone.fetch_add(1, Ordering::SeqCst);
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.",
                    )
                    .await;
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let location = format!("http://127.0.0.1:{}/steal", target_addr.port());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = redirect_listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let url = format!("http://127.0.0.1:{}", redirect_addr.port());
        let cfg_path = dir.join("monarr.toml");
        write_private_config(&cfg_path, &base_config_toml(&url, &dl_dir, &tv_dir, ""));

        let err = run_with_password_override(
            &cfg_path,
            "tv-qbit",
            Some(SecretString::new("redirect-secret-pw")),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("failed to connect to external qBittorrent"),
            "{err}"
        );
        assert!(!err.contains("redirect-secret-pw"), "{err}");
        assert!(!err.contains(&target_addr.port().to_string()), "{err}");
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(all(feature = "indexers", feature = "media-tv"))]
    #[tokio::test]
    async fn tv_check_sources_rejects_disabled_indexers_and_missing_or_unresolved_torznab_before_network(
    ) {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-sources-prereqs");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");

        // 1. Disabled indexers module must fail before network when check_sources = true.
        let disabled_toml = base_config_toml(&url, &dl_dir, &tv_dir, "")
            .replace("media_tv = true", "media_tv = true\nindexers = false");
        write_private_config(&cfg_path, &disabled_toml);
        let err = run_with_options(CheckMedia::Tv, &cfg_path, "tv-qbit", None, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("indexers module is disabled"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. No enabled Torznab indexer must fail before network.
        let no_torznab = format!(
            "{}\n[[indexers]]\nid = \"disabled-tz\"\nname = \"Disabled\"\nkind = \"torznab\"\nurl = \"http://127.0.0.1:9117/api\"\nenabled = false\n",
            base_config_toml(&url, &dl_dir, &tv_dir, "")
        );
        write_private_config(&cfg_path, &no_torznab);
        let err = run_with_options(CheckMedia::Tv, &cfg_path, "tv-qbit", None, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("enabled Torznab"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 3. Unresolved Torznab api_key must fail before network without leaking secret or URL.
        let unresolved_torznab = format!(
            "{}\n[[indexers]]\nid = \"tz-1\"\nname = \"TZ1\"\nkind = \"torznab\"\nurl = \"http://127.0.0.1:9117/secret-path\"\napi_key = \"vault:torznab.api_key\"\nenabled = true\n",
            base_config_toml(&url, &dl_dir, &tv_dir, "")
        );
        write_private_config(&cfg_path, &unresolved_torznab);
        let err = run_with_options(CheckMedia::Tv, &cfg_path, "tv-qbit", None, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unresolved"), "{err}");
        assert!(!err.contains("secret-path"), "{err}");
        assert!(!err.contains("vault:torznab.api_key"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn tv_check_sources_path_mapping_rejects_prefix_ambiguous_and_symlink_escapes() {
        let (_guard, dir) = make_temp_dir("monarr-tv-check-path-map");
        let dl_root = dir.join("downloads");
        let tv_sub = dl_root.join("tv-sonarr");
        let prefix_lookalike = dir.join("downloads_other").join("tv-sonarr");
        let outside_dir = dir.join("outside");
        fs::create_dir_all(&tv_sub).unwrap();
        fs::create_dir_all(&prefix_lookalike).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let canon_dl = fs::canonicalize(&dl_root).unwrap();
        let mappings = vec![RemotePathMapping {
            remote_prefix: "/remote/dl".to_string(),
            local_prefix: dl_root.to_string_lossy().into_owned(),
        }];

        // Valid mapped subdirectory inside download_roots succeeds.
        verify_category_save_path(
            "TV",
            &mappings,
            Path::new("/remote/dl/tv-sonarr"),
            std::slice::from_ref(&canon_dl),
        )
        .expect("valid mapped directory should succeed");

        // Relative remote path must be rejected.
        let rel_err = verify_category_save_path(
            "TV",
            &mappings,
            Path::new("tv-sonarr"),
            std::slice::from_ref(&canon_dl),
        )
        .unwrap_err()
        .to_string();
        assert!(rel_err.contains("absolute"), "{rel_err}");

        // Prefix lookalike (/downloads_other vs /downloads) must be rejected.
        let prefix_err = verify_category_save_path(
            "TV",
            &[],
            &prefix_lookalike,
            std::slice::from_ref(&canon_dl),
        )
        .unwrap_err()
        .to_string();
        assert!(
            prefix_err.contains("outside configured download roots"),
            "{prefix_err}"
        );
        assert!(
            !prefix_err.contains(&prefix_lookalike.display().to_string()),
            "{prefix_err}"
        );

        // Ambiguous mappings with identical remote_prefix and different local_prefix must be rejected.
        let ambiguous_mappings = vec![
            RemotePathMapping {
                remote_prefix: "/remote/dl".to_string(),
                local_prefix: dl_root.to_string_lossy().into_owned(),
            },
            RemotePathMapping {
                remote_prefix: "/remote/dl".to_string(),
                local_prefix: outside_dir.to_string_lossy().into_owned(),
            },
        ];
        let amb_err = verify_category_save_path(
            "TV",
            &ambiguous_mappings,
            Path::new("/remote/dl/tv-sonarr"),
            std::slice::from_ref(&canon_dl),
        )
        .unwrap_err()
        .to_string();
        assert!(amb_err.contains("ambiguous"), "{amb_err}");

        // Regular file (not a directory) must be rejected.
        let file_path = dl_root.join("not-a-dir");
        fs::write(&file_path, b"x").unwrap();
        let file_err = verify_category_save_path(
            "TV",
            &mappings,
            Path::new("/remote/dl/not-a-dir"),
            std::slice::from_ref(&canon_dl),
        )
        .unwrap_err()
        .to_string();
        assert!(file_err.contains("proper directory"), "{file_err}");

        // Symlink escaping download_roots (and symlink at leaf) must be rejected.
        #[cfg(unix)]
        {
            let escape_link = dl_root.join("escape-tv");
            std::os::unix::fs::symlink(&outside_dir, &escape_link).unwrap();
            let sym_err = verify_category_save_path(
                "TV",
                &mappings,
                Path::new("/remote/dl/escape-tv"),
                std::slice::from_ref(&canon_dl),
            )
            .unwrap_err()
            .to_string();
            assert!(sym_err.contains("proper directory"), "{sym_err}");
            assert!(
                !sym_err.contains(&outside_dir.display().to_string()),
                "{sym_err}"
            );
        }
    }

    #[cfg(feature = "media-movies")]
    #[tokio::test]
    async fn movie_check_loopback_stub_succeeds_without_tv_config_and_uses_movie_fields() {
        let (_guard, dir) = make_temp_dir("monarr-movie-check-ok");
        let dl_dir = dir.join("downloads");
        let movie_dir = dir.join("movies");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&movie_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(Arc::clone(&seen), Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(
            &cfg_path,
            &base_movie_config_toml(&url, &dl_dir, &movie_dir, "read_only = true\n"),
        );

        let report = run_with_options(
            CheckMedia::Movie,
            &cfg_path,
            "movie-qbit",
            Some(SecretString::new("override-secret")),
            false,
        )
        .await
        .expect("movie-check should succeed against loopback stub without TV config");

        assert_eq!(report["ready_for_inspection_only"], true);
        assert_eq!(report["app_version"], "v5.1.2");
        assert_eq!(report["api_version"], "2.11.4");
        assert_eq!(report["hardlink_possible"], true);
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], false);
        assert_eq!(report["movie_category_write_allowed"], false);
        assert!(report.get("tv_category_write_allowed").is_none());
        assert_eq!(report["auto_import_on_complete"], true);
        assert_eq!(report["counts"]["download_roots"], 1);
        assert_eq!(report["counts"]["movie_canary_items"], 2);
        assert!(report["counts"].get("tv_canary_items").is_none());

        let rendered = serde_json::to_string(&report).unwrap();
        assert!(!rendered.contains("127.0.0.1"), "{rendered}");
        assert!(!rendered.contains("http://"), "{rendered}");
        assert!(
            !rendered.contains(&dl_dir.display().to_string()),
            "{rendered}"
        );
        assert!(
            !rendered.contains(&movie_dir.display().to_string()),
            "{rendered}"
        );
        assert!(!rendered.contains("override-secret"), "{rendered}");

        let requests = seen.lock().unwrap();
        assert!(!requests.is_empty());
        for (method, path) in requests.iter() {
            assert!(!path.contains("/torrents/"), "unexpected path: {path}");
            assert!(!path.contains("preferences"), "unexpected path: {path}");
            if method == "POST" {
                assert_eq!(path, "/api/v2/auth/login");
            }
        }

        assert_eq!(fs::read_dir(&dl_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&movie_dir).unwrap().count(), 0);
    }

    #[cfg(feature = "media-movies")]
    #[tokio::test]
    async fn movie_check_rejects_disabled_module_missing_movie_root_and_invalid_category_before_network(
    ) {
        let (_guard, dir) = make_temp_dir("monarr-movie-check-errors");
        let dl_dir = dir.join("downloads");
        let movie_dir = dir.join("movies");
        let missing_movie = dir.join("missing-movies");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&movie_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());
        let cfg_path = dir.join("monarr.toml");

        let disabled_toml = base_movie_config_toml(&url, &dl_dir, &movie_dir, "")
            .replace("media_movies = true", "media_movies = false");
        write_private_config(&cfg_path, &disabled_toml);
        let err = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("media-movies"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        write_private_config(
            &cfg_path,
            &base_movie_config_toml(&url, &dl_dir, &missing_movie, ""),
        );
        let err = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Movie storage"), "{err}");
        assert!(!err.contains(&missing_movie.display().to_string()), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let nested_movie = dl_dir.join("movies");
        fs::create_dir_all(&nested_movie).unwrap();
        write_private_config(
            &cfg_path,
            &base_movie_config_toml(&url, &dl_dir, &nested_movie, ""),
        );
        let err = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("distinct without overlapping"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let empty_cat_toml = base_movie_config_toml(&url, &dl_dir, &movie_dir, "").replace(
            r#"movie_download_category = "radarr""#,
            r#"movie_download_category = """#,
        );
        write_private_config(&cfg_path, &empty_cat_toml);
        let err = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Movie download category"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "media-movies")]
    #[tokio::test]
    async fn movie_check_read_only_with_allowed_write_category_permits_movie_write() {
        let (_guard, dir) = make_temp_dir("monarr-movie-check-allowed-cat");
        let dl_dir = dir.join("downloads");
        let movie_dir = dir.join("movies");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&movie_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, hits).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        write_private_config(
            &cfg_path,
            &base_movie_config_toml(
                &url,
                &dl_dir,
                &movie_dir,
                "read_only = true\nallowed_write_categories = [\"Radarr\"]\n",
            ),
        );

        let report = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .expect("movie-check should permit limited write for allowed Movie category");
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], true);
        assert_eq!(report["movie_category_write_allowed"], true);
        assert_eq!(report["counts"]["allowed_write_categories"], 1);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_loopback_v52_bearer_api_key_only_succeeds_and_rejects_bad_key_without_cookie_fallback(
    ) {
        const VALID_KEY: &str = "qbt_0123456789abcdef0123456789ab";
        const REJECTED_KEY: &str = "qbt_ffffffffffffffffffffffffffff";
        assert!(monarr_core::is_valid_qbit_api_key(VALID_KEY));
        assert!(monarr_core::is_valid_qbit_api_key(REJECTED_KEY));

        let (_guard, dir) = make_temp_dir("monarr-tv-check-v52-bearer");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr =
            spawn_qbit_v52_bearer_stub(VALID_KEY, Arc::clone(&seen), Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let api_key_only_toml = base_config_toml(
            &url,
            &dl_dir,
            &tv_dir,
            &format!("read_only = true\napi_key = \"{VALID_KEY}\"\n"),
        )
        .replace(
            "username = \"admin\"\npassword = \"initial-password\"\n",
            "",
        );
        write_private_config(&cfg_path, &api_key_only_toml);

        let report = run_with_options(CheckMedia::Tv, &cfg_path, "tv-qbit", None, false)
            .await
            .expect("tv-check should succeed with v5.2+ Bearer API key only");

        assert_eq!(report["ready_for_inspection_only"], true);
        assert_eq!(report["app_version"], "v5.2.4");
        assert_eq!(report["api_version"], "2.14.1");
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], false);
        assert_eq!(report["tv_category_write_allowed"], false);

        let rendered = serde_json::to_string(&report).unwrap();
        assert!(!rendered.contains(VALID_KEY), "{rendered}");
        assert!(!rendered.contains("127.0.0.1"), "{rendered}");
        assert!(!rendered.contains("http://"), "{rendered}");
        assert!(
            !rendered.contains(&dl_dir.display().to_string()),
            "{rendered}"
        );
        assert!(
            !rendered.contains(&tv_dir.display().to_string()),
            "{rendered}"
        );

        {
            let requests = seen.lock().unwrap();
            assert_v52_bearer_only_requests(&requests, Some(VALID_KEY));
        }

        // Rejected API key with no password must fail without silent cookie login fallback.
        seen.lock().unwrap().clear();
        hits.store(0, Ordering::SeqCst);
        write_private_config(
            &cfg_path,
            &api_key_only_toml.replace(VALID_KEY, REJECTED_KEY),
        );

        let err = run_with_options(CheckMedia::Tv, &cfg_path, "tv-qbit", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed to connect to external qBittorrent"),
            "{err}"
        );
        assert!(!err.contains(REJECTED_KEY), "{err}");
        assert!(hits.load(Ordering::SeqCst) >= 1);
        {
            let requests = seen.lock().unwrap();
            assert_v52_bearer_only_requests(&requests, Some(REJECTED_KEY));
        }

        assert_eq!(fs::read_dir(&dl_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&tv_dir).unwrap().count(), 0);
    }

    #[cfg(feature = "media-movies")]
    #[tokio::test]
    async fn movie_check_loopback_v52_bearer_api_key_only_succeeds_and_rejects_bad_key_without_cookie_fallback(
    ) {
        const VALID_KEY: &str = "qbt_0123456789abcdef0123456789ab";
        const REJECTED_KEY: &str = "qbt_ffffffffffffffffffffffffffff";
        assert!(monarr_core::is_valid_qbit_api_key(VALID_KEY));
        assert!(monarr_core::is_valid_qbit_api_key(REJECTED_KEY));

        let (_guard, dir) = make_temp_dir("monarr-movie-check-v52-bearer");
        let dl_dir = dir.join("downloads");
        let movie_dir = dir.join("movies");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&movie_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr =
            spawn_qbit_v52_bearer_stub(VALID_KEY, Arc::clone(&seen), Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let api_key_only_toml = base_movie_config_toml(
            &url,
            &dl_dir,
            &movie_dir,
            &format!("read_only = true\napi_key = \"{VALID_KEY}\"\n"),
        )
        .replace(
            "username = \"admin\"\npassword = \"initial-password\"\n",
            "",
        );
        write_private_config(&cfg_path, &api_key_only_toml);

        let report = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .expect("movie-check should succeed with v5.2+ Bearer API key only");

        assert_eq!(report["ready_for_inspection_only"], true);
        assert_eq!(report["app_version"], "v5.2.4");
        assert_eq!(report["api_version"], "2.14.1");
        assert_eq!(report["read_only"], true);
        assert_eq!(report["write_permitted"], false);
        assert_eq!(report["movie_category_write_allowed"], false);
        assert!(report.get("tv_category_write_allowed").is_none());
        assert_eq!(report["counts"]["movie_canary_items"], 2);

        let rendered = serde_json::to_string(&report).unwrap();
        assert!(!rendered.contains(VALID_KEY), "{rendered}");
        assert!(!rendered.contains("127.0.0.1"), "{rendered}");
        assert!(!rendered.contains("http://"), "{rendered}");
        assert!(
            !rendered.contains(&dl_dir.display().to_string()),
            "{rendered}"
        );
        assert!(
            !rendered.contains(&movie_dir.display().to_string()),
            "{rendered}"
        );

        {
            let requests = seen.lock().unwrap();
            assert_v52_bearer_only_requests(&requests, Some(VALID_KEY));
        }

        // Rejected API key with no password must fail without silent cookie login fallback.
        seen.lock().unwrap().clear();
        hits.store(0, Ordering::SeqCst);
        write_private_config(
            &cfg_path,
            &api_key_only_toml.replace(VALID_KEY, REJECTED_KEY),
        );

        let err = run_with_options(CheckMedia::Movie, &cfg_path, "movie-qbit", None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed to connect to external qBittorrent"),
            "{err}"
        );
        assert!(!err.contains(REJECTED_KEY), "{err}");
        assert!(hits.load(Ordering::SeqCst) >= 1);
        {
            let requests = seen.lock().unwrap();
            assert_v52_bearer_only_requests(&requests, Some(REJECTED_KEY));
        }

        assert_eq!(fs::read_dir(&dl_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&movie_dir).unwrap().count(), 0);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_resolves_qbit_password_from_readonly_vault_with_env_key_and_retains_stdin_precedence(
    ) {
        const HEX_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw_key: [u8; 32] = hex::decode(HEX_KEY).unwrap().try_into().unwrap();
        let vault = SecretVault::from_raw_key(raw_key);

        let (_guard, dir) = make_temp_dir("monarr-tv-check-vault-pw");
        let data_dir = dir.join("data");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let db_path = data_dir.join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        let (ct, nonce) = vault
            .seal("clients.qbittorrent.tv-qbit.password", "vault-secret-pw")
            .unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.tv-qbit.password",
            &ct,
            &nonce,
            "qBit TV password",
            "••••t-pw",
        )
        .await
        .unwrap();
        drop(db);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(Arc::clone(&seen), Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let cfg_toml = format!(
            "[general]\ndata_dir = \"{}\"\n{}",
            data_dir.display(),
            base_config_toml(&url, &dl_dir, &tv_dir, "read_only = true\n").replace(
                r#"password = "initial-password""#,
                r#"password = "${secret:clients.qbittorrent.tv-qbit.password}""#,
            )
        );
        write_private_config(&cfg_path, &cfg_toml);

        // 1. Resolve via MONARR_VAULT_KEY without creating .vault.key in data_dir.
        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .expect("tv-check should resolve explicit qBit password vault ref via MONARR_VAULT_KEY");
        assert_eq!(report["ready_for_inspection_only"], true);
        assert!(!data_dir.join(".vault.key").exists());

        let rendered = serde_json::to_string(&report).unwrap();
        assert!(!rendered.contains("vault-secret-pw"), "{rendered}");
        assert!(!rendered.contains(HEX_KEY), "{rendered}");
        assert!(
            !rendered.contains(&db_path.display().to_string()),
            "{rendered}"
        );

        // 2. Resolve via MONARR_VAULT_KEY_FILE (0600 regular file).
        let key_file = dir.join("external-vault.key");
        write_private_config(&key_file, HEX_KEY);
        let key_file_str = key_file.to_string_lossy().into_owned();
        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: Some(&key_file_str),
                key: None,
            }),
        )
        .await
        .expect(
            "tv-check should resolve explicit qBit password vault ref via MONARR_VAULT_KEY_FILE",
        );
        assert_eq!(report["ready_for_inspection_only"], true);

        // 3. --password-stdin takes precedence even if DB/vault are missing.
        fs::remove_file(&db_path).unwrap();
        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            Some(SecretString::new("stdin-override-pw")),
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .expect("--password-stdin must take precedence over vault reference");
        assert_eq!(report["ready_for_inspection_only"], true);
        assert!(!db_path.exists());
        assert!(!data_dir.join(".vault.key").exists());
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_resolves_qbit_api_key_from_readonly_vault_v52_bearer() {
        const VALID_KEY: &str = "qbt_0123456789abcdef0123456789ab";
        const HEX_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw_key: [u8; 32] = hex::decode(HEX_KEY).unwrap().try_into().unwrap();
        let vault = SecretVault::from_raw_key(raw_key);

        let (_guard, dir) = make_temp_dir("monarr-tv-check-vault-apikey");
        let data_dir = dir.join("data");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        write_private_config(&data_dir.join(".vault.key"), HEX_KEY);
        let db = Database::open(&data_dir.join("monarr.db")).unwrap();
        let (ct, nonce) = vault
            .seal("clients.qbittorrent.tv-qbit.api_key", VALID_KEY)
            .unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.tv-qbit.api_key",
            &ct,
            &nonce,
            "qBit TV API key",
            "••••89ab",
        )
        .await
        .unwrap();
        let (legacy_ct, legacy_nonce) = vault.seal("qbit.api_key", VALID_KEY).unwrap();
        db.upsert_vault_secret(
            "qbit.api_key",
            &legacy_ct,
            &legacy_nonce,
            "qBit legacy API key",
            "••••89ab",
        )
        .await
        .unwrap();
        drop(db);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr =
            spawn_qbit_v52_bearer_stub(VALID_KEY, Arc::clone(&seen), Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let api_key_vault_toml = format!(
            "[general]\ndata_dir = \"{}\"\n{}",
            data_dir.display(),
            base_config_toml(
                &url,
                &dl_dir,
                &tv_dir,
                "read_only = true\napi_key = \"${secret:clients.qbittorrent.tv-qbit.api_key}\"\n",
            )
            .replace(
                "username = \"admin\"\npassword = \"initial-password\"\n",
                "",
            )
        );
        write_private_config(&cfg_path, &api_key_vault_toml);

        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .expect("tv-check should resolve v5.2+ Bearer API key from read-only vault");
        assert_eq!(report["ready_for_inspection_only"], true);
        assert_eq!(report["app_version"], "v5.2.4");
        {
            let requests = seen.lock().unwrap();
            assert_v52_bearer_only_requests(&requests, Some(VALID_KEY));
        }

        // CDS-03: named instance must NOT fall back to legacy qbit.api_key slot.
        seen.lock().unwrap().clear();
        let legacy_named_toml =
            api_key_vault_toml.replace("clients.qbittorrent.tv-qbit.api_key", "qbit.api_key");
        write_private_config(&cfg_path, &legacy_named_toml);
        let named_legacy_err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .expect_err("named instance must reject legacy qbit.api_key slot");
        assert!(
            named_legacy_err
                .to_string()
                .contains("unsupported or unresolved vault secret"),
            "{named_legacy_err}"
        );
        assert!(seen.lock().unwrap().is_empty());

        // Primary unnamed instance accepts legacy qbit.api_key slot for daemon parity.
        let primary_legacy_toml = legacy_named_toml.replace("id = \"tv-qbit\"\n", "");
        write_private_config(&cfg_path, &primary_legacy_toml);
        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "qbittorrent",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .expect("tv-check should resolve legacy qbit.api_key slot on primary unnamed instance");
        assert_eq!(report["ready_for_inspection_only"], true);
        {
            let requests = seen.lock().unwrap();
            assert_v52_bearer_only_requests(&requests, Some(VALID_KEY));
        }
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_vault_resolution_fails_closed_without_creating_db_or_key() {
        const HEX_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        const WRONG_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let raw_key: [u8; 32] = hex::decode(HEX_KEY).unwrap().try_into().unwrap();
        let vault = SecretVault::from_raw_key(raw_key);

        let (_guard, dir) = make_temp_dir("monarr-tv-check-vault-fail");
        let data_dir = dir.join("data");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let vault_cfg = format!(
            "[general]\ndata_dir = \"{}\"\n{}",
            data_dir.display(),
            base_config_toml(&url, &dl_dir, &tv_dir, "").replace(
                r#"password = "initial-password""#,
                r#"password = "${secret:clients.qbittorrent.tv-qbit.password}""#,
            )
        );
        write_private_config(&cfg_path, &vault_cfg);

        // 1. Missing DB must fail closed without creating DB or .vault.key.
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("database"), "{err}");
        assert!(!data_dir.join("monarr.db").exists());
        assert!(!data_dir.join(".vault.key").exists());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Create DB with one valid slot and one empty slot.
        let db = Database::open(&data_dir.join("monarr.db")).unwrap();
        let (ct, nonce) = vault
            .seal("clients.qbittorrent.tv-qbit.password", "good-pw")
            .unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.tv-qbit.password",
            &ct,
            &nonce,
            "qBit PW",
            "••••",
        )
        .await
        .unwrap();
        let (empty_ct, empty_nonce) = vault.seal("qbit.password", "   ").unwrap();
        db.upsert_vault_secret("qbit.password", &empty_ct, &empty_nonce, "Empty", "••••")
            .await
            .unwrap();
        drop(db);

        // 2. Missing vault key must fail closed without creating .vault.key.
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("vault key"), "{err}");
        assert!(!data_dir.join(".vault.key").exists());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 3. Wrong vault key must fail closed without leaking key.
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(WRONG_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("decrypting"), "{err}");
        assert!(!err.contains(WRONG_KEY), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 4. Empty secret value in vault must fail closed (using a permitted named slot).
        let (empty_ct, empty_nonce) = vault
            .seal("clients.qbittorrent.empty-qbit.password", "   ")
            .unwrap();
        let db = Database::open(&data_dir.join("monarr.db")).unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.empty-qbit.password",
            &empty_ct,
            &empty_nonce,
            "Empty named",
            "••••",
        )
        .await
        .unwrap();
        drop(db);
        write_private_config(&cfg_path, &vault_cfg.replace("tv-qbit", "empty-qbit"));
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "empty-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("empty"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 5. Missing vault slot in DB must fail closed (permitted named slot absent from DB).
        write_private_config(&cfg_path, &vault_cfg.replace("tv-qbit", "missing-qbit"));
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "missing-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("missing"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 6. Disallowed other secret (non-qBit, other alias, or primary/legacy under CDS-03) must fail closed without leaking key name.
        for disallowed in [
            "plex.token",
            "clients.qbittorrent.other-qbit.password",
            "qbit.password",
            "clients.qbittorrent.password",
        ] {
            write_private_config(
                &cfg_path,
                &vault_cfg.replace("clients.qbittorrent.tv-qbit.password", disallowed),
            );
            let err = run_with_options_and_vault_env(
                CheckMedia::Tv,
                &cfg_path,
                "tv-qbit",
                None,
                false,
                Some(VaultKeyEnvOverride {
                    key_file: None,
                    key: Some(HEX_KEY),
                }),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("unsupported"), "{err}");
            assert!(!err.contains(disallowed), "{err}");
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }

        // 7. Unresolved external env ref (${QBIT_PASS}) must remain fail-closed.
        write_private_config(
            &cfg_path,
            &vault_cfg.replace(
                "${secret:clients.qbittorrent.tv-qbit.password}",
                "${QBIT_PASS}",
            ),
        );
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("unresolved"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "media-tv")]
    #[tokio::test]
    async fn tv_check_ignores_stray_vault_key_and_uses_canonical_hidden_key() {
        const HEX_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw_key: [u8; 32] = hex::decode(HEX_KEY).unwrap().try_into().unwrap();
        let vault = SecretVault::from_raw_key(raw_key);

        let (_guard, dir) = make_temp_dir("monarr-tv-check-stray-vault-key");
        let data_dir = dir.join("data");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let db = Database::open(&data_dir.join("monarr.db")).unwrap();
        let (ct, nonce) = vault
            .seal("clients.qbittorrent.tv-qbit.password", "vault-secret-pw")
            .unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.tv-qbit.password",
            &ct,
            &nonce,
            "qBit TV password",
            "••••t-pw",
        )
        .await
        .unwrap();
        drop(db);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let cfg_toml = format!(
            "[general]\ndata_dir = \"{}\"\n{}",
            data_dir.display(),
            base_config_toml(&url, &dl_dir, &tv_dir, "read_only = true\n").replace(
                r#"password = "initial-password""#,
                r#"password = "${secret:clients.qbittorrent.tv-qbit.password}""#,
            )
        );
        write_private_config(&cfg_path, &cfg_toml);

        // Stray plaintext vault.key must be ignored when canonical .vault.key is absent.
        write_private_config(&data_dir.join("vault.key"), HEX_KEY);
        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("vault key"), "{err}");
        assert!(!data_dir.join(".vault.key").exists());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Canonical .vault.key succeeds even with stray vault.key present.
        write_private_config(&data_dir.join(".vault.key"), HEX_KEY);
        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .expect("tv-check should succeed with canonical .vault.key");
        assert_eq!(report["ready_for_inspection_only"], true);
    }

    #[cfg(all(unix, feature = "media-tv"))]
    #[tokio::test]
    async fn tv_check_vault_snapshot_retains_newest_wal_row_without_creating_source_sidecars_and_cleans_up_scratch(
    ) {
        const HEX_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw_key: [u8; 32] = hex::decode(HEX_KEY).unwrap().try_into().unwrap();
        let vault = SecretVault::from_raw_key(raw_key);

        let (_guard, dir) = make_temp_dir("monarr-tv-check-vault-wal");
        let data_dir = dir.join("data");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let db_path = data_dir.join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        let (ct_old, nonce_old) = vault
            .seal("clients.qbittorrent.tv-qbit.password", "stale-pw")
            .unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.tv-qbit.password",
            &ct_old,
            &nonce_old,
            "qBit TV password",
            "••••e-pw",
        )
        .await
        .unwrap();
        db.checkpoint_truncate().await.unwrap();

        let (ct_new, nonce_new) = vault
            .seal("clients.qbittorrent.tv-qbit.password", "newest-wal-pw")
            .unwrap();
        db.upsert_vault_secret(
            "clients.qbittorrent.tv-qbit.password",
            &ct_new,
            &nonce_new,
            "qBit TV password",
            "••••l-pw",
        )
        .await
        .unwrap();

        let wal_path = data_dir.join("monarr.db-wal");
        let shm_path = data_dir.join("monarr.db-shm");
        assert!(wal_path.exists());
        assert!(!shm_path.exists());

        // Direct snapshot check: verifies RAII cleanup on drop and newest WAL row visibility.
        let snap = vault_snapshot::create_private_snapshot(&db_path).unwrap();
        let snap_dir = snap.temp_dir_path().to_path_buf();
        assert!(snap_dir.exists());
        let snap_db = Database::open_with_options(
            snap.db_path(),
            DatabaseOpenOptions {
                read_only: true,
                allow_corrupt_readonly: false,
            },
        )
        .unwrap();
        let resolved = resolve_vault_slot(
            &snap_db,
            &vault,
            "clients.qbittorrent.tv-qbit.password",
            "password",
        )
        .await
        .unwrap();
        assert_eq!(resolved.expose_secret(), "newest-wal-pw");
        drop(snap_db);
        drop(snap);
        assert!(!snap_dir.exists());
        assert!(!shm_path.exists());

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, hits).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let cfg_toml = format!(
            "[general]\ndata_dir = \"{}\"\n{}",
            data_dir.display(),
            base_config_toml(&url, &dl_dir, &tv_dir, "read_only = true\n").replace(
                r#"password = "initial-password""#,
                r#"password = "${secret:clients.qbittorrent.tv-qbit.password}""#,
            )
        );
        write_private_config(&cfg_path, &cfg_toml);

        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .expect("tv-check should resolve newest WAL row without mutating source");
        assert_eq!(report["ready_for_inspection_only"], true);
        assert!(!shm_path.exists());

        // After checkpointing & closing DB, no -wal or -shm exists; tv-check must create neither.
        drop(db);
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());

        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .expect("tv-check should succeed on clean DB without creating sidecars");
        assert_eq!(report["ready_for_inspection_only"], true);
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());
        assert!(!data_dir.join(".vault.key").exists());

        // Non-vault opt-in paths (--password-stdin) must not touch monarr.db even if it is a symlink.
        let target = dir.join("other.db");
        fs::write(&target, b"not-a-db").unwrap();
        fs::remove_file(&db_path).unwrap();
        std::os::unix::fs::symlink(&target, &db_path).unwrap();
        let report = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            Some(SecretString::new("stdin-pw")),
            false,
            Some(VaultKeyEnvOverride::default()),
        )
        .await
        .expect("--password-stdin must bypass vault DB snapshot");
        assert_eq!(report["ready_for_inspection_only"], true);
    }

    #[cfg(all(unix, feature = "media-tv"))]
    #[tokio::test]
    async fn tv_check_vault_snapshot_rejects_symlinks_and_unsafe_journal_before_network() {
        const HEX_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let (_guard, dir) = make_temp_dir("monarr-tv-check-vault-symlink");
        let data_dir = dir.join("data");
        let dl_dir = dir.join("downloads");
        let tv_dir = dir.join("tv");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();
        fs::create_dir_all(&tv_dir).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_qbit_stub(seen, Arc::clone(&hits)).await;
        let url = format!("http://127.0.0.1:{}", addr.port());

        let cfg_path = dir.join("monarr.toml");
        let cfg_toml = format!(
            "[general]\ndata_dir = \"{}\"\n{}",
            data_dir.display(),
            base_config_toml(&url, &dl_dir, &tv_dir, "read_only = true\n").replace(
                r#"password = "initial-password""#,
                r#"password = "${secret:clients.qbittorrent.tv-qbit.password}""#,
            )
        );
        write_private_config(&cfg_path, &cfg_toml);

        // 1. Symlinked monarr.db must be rejected before network.
        let real_db = dir.join("real.db");
        let db = Database::open(&real_db).unwrap();
        drop(db);
        let db_path = data_dir.join("monarr.db");
        std::os::unix::fs::symlink(&real_db, &db_path).unwrap();

        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("regular non-symlink"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. Regular monarr.db with symlinked monarr.db-wal must be rejected before network.
        fs::remove_file(&db_path).unwrap();
        let db = Database::open(&db_path).unwrap();
        drop(db);
        let dummy_wal = dir.join("dummy.wal");
        fs::write(&dummy_wal, b"wal").unwrap();
        let wal_path = data_dir.join("monarr.db-wal");
        std::os::unix::fs::symlink(&dummy_wal, &wal_path).unwrap();

        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("regular non-symlink"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 3. Regular monarr.db with unsafe rollback -journal must be rejected before network.
        fs::remove_file(&wal_path).unwrap();
        let journal_path = data_dir.join("monarr.db-journal");
        fs::write(&journal_path, b"hot-journal").unwrap();

        let err = run_with_options_and_vault_env(
            CheckMedia::Tv,
            &cfg_path,
            "tv-qbit",
            None,
            false,
            Some(VaultKeyEnvOverride {
                key_file: None,
                key: Some(HEX_KEY),
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("rollback journal"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}
