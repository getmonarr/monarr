use anyhow::{bail, Result};
use monarr_core::{EdgeConfig, MonarrConfig};
use serde_json::json;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use tracing_subscriber::EnvFilter;

pub struct EdgeCliArgs {
    pub bind: Option<String>,
    pub upstream: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub http_redirect_bind: Option<String>,
    pub check: bool,
}

fn config_path_was_explicit(config_path: &Path) -> bool {
    if config_path != Path::new("monarr.toml") {
        return true;
    }
    if std::env::var_os("MONARR_CONFIG").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "-c" || arg == "--config" {
            return true;
        }
        if let Some(s) = arg.to_str() {
            if s.starts_with("--config=") || (s.starts_with("-c") && s.len() > 2) {
                return true;
            }
        }
    }
    false
}

/// Load `[edge]` config strictly without silently swallowing `EACCES`, broken symlinks,
/// or missing explicitly-configured files.
fn load_edge_config(config_path: &Path, explicit: bool) -> Result<(EdgeConfig, &'static str)> {
    match std::fs::File::open(config_path) {
        Ok(_) => {
            let cfg = MonarrConfig::load_from_path(config_path)?;
            Ok((cfg.edge, "file"))
        }
        Err(err)
            if err.kind() == ErrorKind::NotFound
                && !explicit
                && std::fs::symlink_metadata(config_path).is_err() =>
        {
            Ok((EdgeConfig::default(), "defaults"))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            bail!(
                "edge config file '{}' does not exist or is a broken symlink: {err}",
                config_path.display()
            );
        }
        Err(err) => {
            bail!(
                "failed to read edge config file '{}': {err}",
                config_path.display()
            );
        }
    }
}

pub fn run(config_path: &Path, args: EdgeCliArgs) -> Result<()> {
    let explicit = config_path_was_explicit(config_path);
    let (mut cfg, config_source) = load_edge_config(config_path, explicit)?;

    if let Some(bind) = args.bind {
        cfg.bind_addr = bind;
    }
    if let Some(upstream) = args.upstream {
        cfg.upstream_url = upstream;
    }
    if let Some(cert) = args.tls_cert {
        cfg.tls.cert_path = Some(cert);
    }
    if let Some(key) = args.tls_key {
        cfg.tls.key_path = Some(key);
    }
    if let Some(redir) = args.http_redirect_bind {
        cfg.http_redirect_bind = Some(redir);
    }

    if args.check {
        monarr_edge::check_edge_config(&cfg)?;
        let summary = json!({
            "ok": true,
            "service": "monarr-edge",
            "config_source": config_source,
            "bind_addr": cfg.bind_addr,
            "http_redirect_bind": cfg.http_redirect_bind,
            "upstream_url": cfg.upstream_url,
            "tls_enabled": cfg.tls.cert_path.is_some() || cfg.tls.acme.enabled,
            "acme_enabled": cfg.tls.acme.enabled,
            "cache_enabled": cfg.cache.enabled,
            "rate_limit_enabled": cfg.rate_limit.enabled,
            "capmail_auth_enabled": cfg.capmail_auth.enabled,
            "extra_upstreams": cfg.upstreams.len(),
        });
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(());
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    if config_source == "defaults" {
        warn!(
            path = %config_path.display(),
            "default config file not found; starting monarr-edge with built-in defaults (TLS and CAPMail auth disabled)"
        );
    }

    let worker_threads = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let shutdown = crate::shutdown_signal()?;
        let cancel = CancellationToken::new();
        let signal_cancel = cancel.clone();
        let signal_task = tokio::spawn(async move {
            shutdown.await;
            signal_cancel.cancel();
        });
        let res = monarr_edge::run_edge_server(cfg, cancel).await;
        signal_task.abort();
        res
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_edge_config_errors_on_explicit_missing_file() {
        let missing = Path::new("/nonexistent/monarr-edge-missing.toml");
        let err = load_edge_config(missing, true).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
    }

    #[test]
    fn load_edge_config_uses_defaults_only_when_implicit_default_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing_default = dir.path().join("monarr.toml");
        let (cfg, source) = load_edge_config(&missing_default, false).unwrap();
        assert_eq!(source, "defaults");
        assert_eq!(cfg.bind_addr, EdgeConfig::default().bind_addr);
    }

    #[cfg(unix)]
    #[test]
    fn load_edge_config_errors_on_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let unreadable = dir.path().join("monarr.toml");
        std::fs::write(&unreadable, "[edge]\nbind_addr = \"127.0.0.1:9090\"\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();

        let res = load_edge_config(&unreadable, false);
        // Restore permissions so tempdir cleanup succeeds even when running non-root.
        let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600));

        // Root bypasses mode 0000; only assert failure for non-root test runs.
        if std::env::var_os("USER").is_none_or(|u| u != "root") {
            assert!(res.is_err());
        }
    }
}
