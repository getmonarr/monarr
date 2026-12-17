use anyhow::{anyhow, bail, Result};
use monarr_core::{MonarrConfig, SecretString, Zeroizing};
use std::fs;
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::path::{Component, Path};

const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOKEN_STDIN_BYTES: usize = 4096;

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

pub(crate) fn ensure_existing_db_file(db_path: &Path) -> Result<()> {
    validate_clean_path(db_path, "database")?;
    let meta = fs::symlink_metadata(db_path)
        .map_err(|_| anyhow!("database file does not exist or is inaccessible"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("database path must be an existing regular non-symlink file");
    }
    Ok(())
}

pub(crate) fn load_existing_config(config_path: &Path) -> Result<MonarrConfig> {
    validate_clean_path(config_path, "configuration")?;

    let link_meta = fs::symlink_metadata(config_path)
        .map_err(|_| anyhow!("configuration file does not exist or is inaccessible"))?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        bail!("configuration path must be a regular non-symlink file");
    }

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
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

fn is_unresolved_secret(raw: &str) -> bool {
    let t = raw.trim();
    t.starts_with("${")
        || t.starts_with("vault:")
        || t.starts_with("VAULT:")
        || t.starts_with("__MONARR_SECRET_REF_")
        || t == "[REDACTED]"
}

fn parse_bounded_token_bytes(raw: &[u8]) -> Result<SecretString> {
    if raw.len() > MAX_TOKEN_STDIN_BYTES {
        bail!("token from stdin exceeds maximum allowed length");
    }
    let text =
        std::str::from_utf8(raw).map_err(|_| anyhow!("token from stdin is not valid UTF-8"))?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        bail!("token from stdin cannot be empty");
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\r' | '\n' | '\0'))
    {
        bail!("token from stdin contains disallowed characters");
    }
    if is_unresolved_secret(trimmed) {
        bail!("token from stdin cannot be an unresolved vault or secret reference");
    }
    Ok(SecretString::new(trimmed.to_string()))
}

fn read_bounded_token_line<R: std::io::BufRead>(mut reader: R) -> Result<SecretString> {
    let mut buf = Zeroizing::new(Vec::with_capacity(128));
    reader
        .by_ref()
        .take((MAX_TOKEN_STDIN_BYTES as u64) + 2)
        .read_until(b'\n', &mut buf)
        .map_err(|_| anyhow!("failed reading token from stdin"))?;
    parse_bounded_token_bytes(&buf)
}

pub(crate) fn read_token_from_stdin_bounded() -> Result<SecretString> {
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
            bail!("hidden TTY echo is unavailable; pipe token to stdin instead");
        }
        let _guard = EchoGuard(true);
        eprint!("Enter external media server token (input hidden): ");
        let _ = std::io::stderr().flush();

        return read_bounded_token_line(std::io::stdin().lock());
    }

    let mut buf = Zeroizing::new(Vec::with_capacity(128));
    std::io::stdin()
        .lock()
        .take((MAX_TOKEN_STDIN_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| anyhow!("failed reading token from stdin"))?;
    parse_bounded_token_bytes(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(prefix: &str) -> CleanupDir {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        CleanupDir(dir)
    }

    #[test]
    fn bounded_token_stdin_validates_and_does_not_leak() {
        let tok = parse_bounded_token_bytes(b"my-api-token\n").expect("valid token");
        assert_eq!(tok.expose_secret(), "my-api-token");

        assert!(parse_bounded_token_bytes(b"   \n").is_err());
        let oversized = vec![b'a'; MAX_TOKEN_STDIN_BYTES + 1];
        assert!(parse_bounded_token_bytes(&oversized).is_err());

        let bad_quote = b"secret\"token-value";
        let err = parse_bounded_token_bytes(bad_quote).expect_err("quote must fail");
        assert!(!err.to_string().contains("token-value"));

        let vault_ref = b"vault:external.token";
        let err = parse_bounded_token_bytes(vault_ref).expect_err("vault ref must fail");
        assert!(!err.to_string().contains("external.token"));
    }

    #[test]
    fn load_existing_config_and_ensure_existing_db_file_validate_paths() {
        let dir = temp_dir("monarr-offline-input");
        let cfg_path = dir.0.join("monarr.toml");
        let db_path = dir.0.join("monarr.db");

        assert!(load_existing_config(&cfg_path).is_err());
        assert!(ensure_existing_db_file(&db_path).is_err());

        let traversal_cfg = dir.0.join("..").join("monarr.toml");
        assert!(load_existing_config(&traversal_cfg).is_err());
        let traversal_db = dir.0.join("..").join("monarr.db");
        assert!(ensure_existing_db_file(&traversal_db).is_err());

        fs::write(&cfg_path, format!("[general]\ndb_path = {:?}\n", db_path)).unwrap();
        fs::write(&db_path, b"").unwrap();

        let loaded = load_existing_config(&cfg_path).expect("valid regular config should load");
        assert_eq!(loaded.resolved_db_path(), db_path);
        ensure_existing_db_file(&db_path).expect("valid regular db file should pass");

        #[cfg(unix)]
        {
            let link_cfg = dir.0.join("link.toml");
            let link_db = dir.0.join("link.db");
            std::os::unix::fs::symlink(&cfg_path, &link_cfg).unwrap();
            std::os::unix::fs::symlink(&db_path, &link_db).unwrap();
            assert!(load_existing_config(&link_cfg).is_err());
            assert!(ensure_existing_db_file(&link_db).is_err());
        }
    }
}
