//! Single-threaded container startup. Drop root before reading secrets or writing configuration.
use anyhow::{ensure, Context, Result};
use nix::unistd::{self, Gid, Uid};
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    env,
    ffi::OsString,
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};

fn setting(key: &str, fallback: &str) -> String {
    env::var(key)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.into())
}

const DOCKER_SOCKET_CANDIDATES: &[&str] = &["/var/run/docker.sock", "/run/docker.sock"];

/// Inspect candidate Docker socket paths quietly (`debug`-only when absent or non-socket)
/// and return a supplementary group GID only when a real Unix socket with a distinct
/// non-root group is mounted.
fn supplementary_docker_socket_gid(candidates: &[&Path], target_gid: u32) -> Option<u32> {
    use std::os::unix::fs::FileTypeExt;

    for sock in candidates {
        match fs::metadata(sock) {
            Ok(m) if m.file_type().is_socket() => {
                let sock_gid = m.gid();
                if sock_gid != 0 && sock_gid != target_gid {
                    return Some(sock_gid);
                }
                return None;
            }
            Ok(_) => {
                tracing::debug!(
                    path = %sock.display(),
                    "ignoring non-socket path at Docker socket candidate"
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    path = %sock.display(),
                    "Docker socket not mounted; running in standard non-Docker-socket mode"
                );
            }
            Err(e) => {
                tracing::debug!(
                    path = %sock.display(),
                    error = %e,
                    "skipping inaccessible Docker socket candidate"
                );
            }
        }
    }
    None
}

fn normalize_container_args(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.first().is_some_and(|v| {
        v == "monarr"
            || Path::new(v)
                .file_name()
                .is_some_and(|name| name == "monarr")
    }) {
        args.remove(0);
        if args.first().is_some_and(|v| v == "container-init") {
            args.remove(0);
        }
    }
    if args.is_empty() {
        args.push("serve".into());
    }
    args
}
fn reject_link(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(m) => ensure!(!m.is_symlink(), "refusing symlink at {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
fn directory(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "expected absolute container path"
    );
    for p in path.ancestors() {
        reject_link(p)?;
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}
fn secret() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("random generation failed"))?;
    Ok(hex::encode(bytes))
}
fn create(path: &Path, data: &str) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(data.as_bytes())?;
    f.sync_all()?;
    Ok(())
}
fn bootstrap(data: &Path, cfg: &mut PathBuf, bind: &str, explicit: bool) -> Result<()> {
    if let Some(key) = env::var_os("MONARR_VAULT_KEY_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        if key.starts_with(data) || key.starts_with("/config") {
            directory(key.parent().context("invalid vault key path")?)?;
            reject_link(&key)?;
            if !key.try_exists()? {
                create(&key, &secret()?)?;
            }
        }
        ensure!(key.is_file(), "mount a regular vault key file");
    }
    if explicit || cfg.try_exists()? {
        return Ok(());
    }
    let mut token = data.join("bootstrap.token");
    if rustix::fs::access(
        cfg.parent().context("config parent")?,
        rustix::fs::Access::WRITE_OK,
    )
    .is_err()
    {
        let scratch = tempfile::Builder::new()
            .prefix("monarr-bootstrap.")
            .tempdir()?
            .keep();
        *cfg = scratch.join("monarr.toml");
        token = scratch.join("bootstrap.token");
    }
    let root = setting("MONARR_MEDIA_ROOT", "/data");
    let mut doc = serde_json::json!({
        "general":{"data_dir":data,"shutdown_timeout_secs":15},
        "web":{"bind_addr":bind,"enable_ui":true,"enable_mcp_http":matches!(setting("MONARR_ENABLE_MCP_HTTP","").to_ascii_lowercase().as_str(),"1"|"true"|"yes"),"auth_bypass_local_lan":false},
        "storage":{"download_roots":[format!("{root}/downloads")],"media_roots":[format!("{root}/media")],"staging_dir":data.join("staging")},
        "clients":{"default_backend":"qbittorrent"},
        "usenet":{"download_dir":format!("{root}/downloads/usenet"),"processing":{"enabled":false,"repair":false}},
        "crossseed":{"link_dir":format!("{root}/cross-seeds")},
        "media":{"tv_root":format!("{root}/media/tv"),"movie_root":format!("{root}/media/movies"),"music_root":format!("{root}/media/music"),"book_root":format!("{root}/media/books")},
        "arr":{"feeds":{"root_path":format!("{root}/media/feeds")}}
    });
    let auth = setting("MONARR_AUTH_TOKEN", "");
    if !auth.is_empty() {
        doc["web"]["auth_token"] = auth.into();
    } else if matches!(
        setting("MONARR_ALLOW_UNAUTH_NON_LOOPBACK", "").as_str(),
        "1" | "true"
    ) {
        eprintln!("WARNING: unauthenticated network access explicitly enabled");
        doc["web"]["allow_unauthenticated_non_loopback"] = true.into();
    } else {
        reject_link(&token)?;
        if !token.try_exists()? {
            create(&token, &format!("{}\n", secret()?))?;
            eprintln!("First sign-in token saved in {}", token.display());
        }
        let meta = token.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 65536 && meta.mode() & 0o077 == 0,
            "invalid or exposed bootstrap token"
        );
        let value = fs::read_to_string(&token)?;
        ensure!(!value.trim().is_empty(), "empty bootstrap token");
        doc["web"]["auth_token"] = value.trim_end_matches(['\r', '\n']).into();
    }
    create(cfg, &toml::to_string_pretty(&doc)?)
}

pub fn run(mut args: Vec<OsString>) -> Result<()> {
    use rustix::{fs::Mode, process::umask};
    umask(Mode::from_raw_mode(0o077));
    let data = PathBuf::from(setting("MONARR_DATA_DIR", "/config"));
    let mut cfg = PathBuf::from(setting("MONARR_CONFIG", "/config/monarr.toml"));
    let bind = setting("MONARR_BIND", "0.0.0.0:8787");
    let mask = u32::from_str_radix(&setting("UMASK", "077"), 8)?;
    ensure!(mask <= 0o777, "invalid UMASK");
    let staging = data.join("staging");
    let parent = cfg.parent().context("invalid config path")?;
    ensure!(
        data.parent().is_some() && parent.parent().is_some(),
        "refusing root as storage directory"
    );
    for p in [&data, &staging, parent] {
        directory(p)?;
    }
    reject_link(&cfg)?;
    reject_link(&data.join("bootstrap.token"))?;
    let mut owned = vec![data.clone(), staging.clone(), parent.to_owned()];
    for entry in fs::read_dir(&data)? {
        let e = entry?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("monarr.db") || name.starts_with("telemetry.db") {
            let m = e.path().symlink_metadata()?;
            ensure!(
                m.is_file() && m.nlink() == 1,
                "refusing linked or irregular database file"
            );
            owned.push(e.path());
        }
    }
    if unistd::geteuid().is_root() {
        let uid = Uid::from_raw(setting("PUID", "1000").parse()?);
        let gid = Gid::from_raw(setting("PGID", "1000").parse()?);
        ensure!(
            uid.as_raw() != u32::MAX && gid.as_raw() != u32::MAX,
            "invalid container identity"
        );
        let media = Path::new("/data");
        reject_link(media)?;
        if media.metadata().is_ok_and(|m| m.uid() == 0 && m.gid() == 0) {
            owned.push(media.into());
        }
        for p in [&data, &staging] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
        }
        for p in owned {
            std::os::unix::fs::lchown(p, Some(uid.as_raw()), Some(gid.as_raw()))?;
        }
        if !uid.is_root() || gid.as_raw() != 0 {
            #[cfg(target_os = "linux")]
            {
                let sock_paths: Vec<&Path> =
                    DOCKER_SOCKET_CANDIDATES.iter().map(Path::new).collect();
                let mut groups = Vec::new();
                if let Some(sock_gid) = supplementary_docker_socket_gid(&sock_paths, gid.as_raw()) {
                    groups.push(Gid::from_raw(sock_gid));
                }
                unistd::setgroups(&groups)?;
                unistd::setgid(gid)?;
                unistd::setuid(uid)?;
                ensure!(
                    unistd::geteuid() == uid && unistd::getegid() == gid,
                    "privilege drop failed"
                );
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = supplementary_docker_socket_gid;
                let _ = DOCKER_SOCKET_CANDIDATES;
                anyhow::bail!("container identity changes require Linux");
            }
        }
    }
    args = normalize_container_args(args);
    let first = args[0].to_string_lossy();
    use clap::CommandFactory;
    let monarr = first.starts_with('-')
        || first == "help"
        || super::Cli::command()
            .find_subcommand(first.as_ref())
            .is_some();
    if monarr
        && !matches!(
            first.as_ref(),
            "-h" | "--help"
                | "-V"
                | "--version"
                | "init-config"
                | "explain-release"
                | "help"
                | "healthcheck"
                | "usenet-compat"
                | "usenet-worker"
                | "usenet-archive"
                | "usenet-par2"
                | "mcp-remote"
                | "review-video"
                | "transfer-check"
                | "helper-check"
                | "music-preview"
                | "readarr-preview"
                | "reader-check"
                | "reader-worker"
                | "worker-render-overlay"
                | "remux"
                | "media-export"
                | "media-verify"
                | "media-evidence"
                | "archive-sandbox-probe"
                | "media-transcode"
                | "calibre-inspect"
        )
    {
        let explicit = args
            .iter()
            .any(|a| a == "-c" || a == "--config" || a.to_string_lossy().starts_with("--config="));
        bootstrap(&data, &mut cfg, &bind, explicit)?;
        if first == "serve"
            && !args
                .iter()
                .any(|a| a == "--bind" || a.to_string_lossy().starts_with("--bind="))
        {
            args.extend(["--bind".into(), bind.clone().into()]);
        }
    }
    let mut cmd = if monarr {
        Command::new(env::current_exe()?)
    } else {
        Command::new(args.remove(0))
    };
    if monarr {
        umask(Mode::from_raw_mode(mask as _));
    }
    Err(cmd
        .args(args)
        .env("HOME", &data)
        .env("MONARR_DATA_DIR", data)
        .env("MONARR_CONFIG", cfg)
        .env("MONARR_BIND", bind)
        .exec()
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn absent_or_non_socket_docker_sock_returns_none_quietly_and_real_socket_detects_gid() {
        let dir = tempfile::tempdir().unwrap();
        let missing_var = dir.path().join("var_run_docker.sock");
        let missing_run = dir.path().join("run_docker.sock");
        assert_eq!(
            supplementary_docker_socket_gid(&[&missing_var, &missing_run], 1000),
            None
        );

        // Regular file or directory at candidate path must be ignored quietly.
        let fake_file = dir.path().join("regular.sock");
        fs::write(&fake_file, b"not a socket").unwrap();
        assert_eq!(supplementary_docker_socket_gid(&[&fake_file], 1000), None);

        // Real Unix domain socket: returns None when target_gid matches socket gid,
        // and Some(gid) when socket gid is non-zero and distinct from target_gid.
        let sock_path = dir.path().join("docker.sock");
        let _listener = UnixListener::bind(&sock_path).unwrap();
        let sock_gid = fs::metadata(&sock_path).unwrap().gid();
        assert_eq!(
            supplementary_docker_socket_gid(&[&missing_var, &sock_path], sock_gid),
            None
        );
        if sock_gid != 0 {
            assert_eq!(
                supplementary_docker_socket_gid(&[&missing_var, &sock_path], sock_gid + 1),
                Some(sock_gid)
            );
        }
    }

    #[test]
    fn normalize_container_args_handles_default_serve_and_binary_prefixes() {
        let to_os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(normalize_container_args(to_os(&[])), to_os(&["serve"]));
        assert_eq!(
            normalize_container_args(to_os(&["serve"])),
            to_os(&["serve"])
        );
        assert_eq!(
            normalize_container_args(to_os(&["/monarr", "serve"])),
            to_os(&["serve"])
        );
        assert_eq!(
            normalize_container_args(to_os(&["/monarr", "container-init", "serve"])),
            to_os(&["serve"])
        );
        assert_eq!(
            normalize_container_args(to_os(&["healthcheck"])),
            to_os(&["healthcheck"])
        );
    }
}
