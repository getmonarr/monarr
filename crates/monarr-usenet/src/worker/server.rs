//! Deliberately single-job server for the private, networkless worker image.
//! Its only host mount is /jobs. The daemon owns the scratch lease and
//! publication, and this worker only streams bounded output back to it.
use super::{CHUNK, MAX_REQUEST};
use crate::{confined, processing};
use monarr_archive::stream;
use rustix::fs::{flock, FlockOperation, Mode, OFlags};
use rustix::process::{
    geteuid, getrlimit, getuid, kill_process_group, setrlimit, umask, Pid, Resource, Rlimit, Signal,
};
use serde::Deserialize;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use zeroize::Zeroizing;

const MAX_FILE_BYTES: u64 = stream::MAX_BYTES;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
type Keys = Zeroizing<Vec<u8>>;

fn rejected() -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, "invalid Usenet worker request")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    dir: String,
    tool: String,
    args: Vec<String>,
    write: bool,
    limit: u64,
    key_len: Option<usize>,
}

impl Request {
    fn input(&self) -> io::Result<&str> {
        if self.args.len() > 4 {
            return Err(rejected());
        }
        let args = self.args.iter().map(String::as_str).collect::<Vec<_>>();
        if let Some(index) =
            confined::validate_aes(&self.tool, self.write, &args, self.key_len, self.limit)?
        {
            return Ok(&self.args[index]);
        }
        let (file, maximum) = match (self.tool.as_str(), self.args.as_slice()) {
            ("par2" | "monarr-par2", [op, quiet, memory, file])
                if matches!(op.as_str(), "verify" | "repair")
                    && quiet == "-q"
                    && memory == "-m256"
                    && self.write == (op == "repair")
                    && file.to_ascii_lowercase().ends_with(".par2") =>
            {
                (file, 1024 * 1024)
            }
            ("monarr-archive", [op, file]) if op == stream::OP && !self.write => {
                (file, MAX_FILE_BYTES + processing::STREAM_OVERHEAD)
            }
            ("monarr-archive", [op, file, count])
                if !self.write && stream::multipart_request(op, file, count).is_some() =>
            {
                (file, MAX_FILE_BYTES + processing::STREAM_OVERHEAD)
            }
            ("bsdtar" | "monarr-archive", [op, file])
                if matches!(op.as_str(), "-tf" | "-tvf") && !self.write =>
            {
                (file, 4 * 1024 * 1024)
            }
            ("bsdtar" | "monarr-archive", [op, file, separator, member])
                if op == "-xOf" && separator == "--" && !self.write =>
            {
                processing::check_relative(member).map_err(|_| rejected())?;
                (file, MAX_FILE_BYTES)
            }
            _ => return Err(rejected()),
        };
        // The daemon joins split volumes into a private, hidden input.
        let name = file.strip_prefix(".combined-").unwrap_or(file);
        if self.limit > maximum || file.len() > 255 || processing::checked_name(name).is_err() {
            return Err(rejected());
        }
        Ok(file)
    }

    fn command(&self, root: &Path) -> io::Result<Command> {
        let file = self.input()?;
        let suffix = self.dir.strip_prefix(".processing-").ok_or_else(rejected)?;
        if !(4..=64).contains(&suffix.len())
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(rejected());
        }
        let work = root.join(&self.dir);
        let info = work.symlink_metadata()?;
        if !info.is_dir() || info.uid() != geteuid().as_raw() {
            return Err(rejected());
        }
        let mut found = false;
        for entry in fs::read_dir(&work)? {
            let entry = entry?;
            let info = entry.path().symlink_metadata()?;
            if !info.is_file() || info.nlink() != 1 {
                return Err(rejected());
            }
            found |= entry.file_name() == file;
        }
        if !found {
            return Err(rejected());
        }
        let mut cmd = match self.tool.as_str() {
            "par2" => Command::new("/usr/bin/par2"),
            "bsdtar" => Command::new("/usr/bin/bsdtar"),
            tool => {
                let sub = confined::native_subcommand(tool).ok_or_else(rejected)?;
                #[cfg(test)]
                let binary = confined::executable(tool)
                    .or_else(|| std::env::current_exe().and_then(fs::canonicalize).ok())
                    .ok_or_else(rejected)?;
                #[cfg(not(test))]
                let binary = std::env::current_exe()
                    .and_then(fs::canonicalize)
                    .map_err(|_| rejected())?;
                let mut cmd = Command::new(binary);
                cmd.arg(sub);
                cmd
            }
        };
        cmd.current_dir(work).args(&self.args);
        Ok(cmd)
    }
}

async fn request(stream: &mut UnixStream) -> io::Result<(Request, Option<Keys>)> {
    // A socket read may include both the JSON line and binary keys. Keep
    // any read-ahead in zeroizing storage, including on timeout or rejection.
    timeout(IO_TIMEOUT, async {
        let mut data = Zeroizing::new(vec![0; MAX_REQUEST + 1]);
        let mut used = 0;
        let end = loop {
            let n = stream.read(&mut data[used..]).await?;
            if n == 0 {
                return Err(rejected());
            }
            let start = used;
            used += n;
            if let Some(i) = data[start..used].iter().position(|&b| b == b'\n') {
                break start + i + 1;
            }
            if used == data.len() {
                return Err(rejected());
            }
        };
        let req: Request = serde_json::from_slice(&data[..end]).map_err(|_| rejected())?;
        req.input()?;
        let received = used - end;
        if received > req.key_len.unwrap_or(0) {
            return Err(rejected());
        }
        let Some(len) = req.key_len else {
            return Ok((req, None));
        };
        let mut keys = Zeroizing::new(vec![0; len]);
        keys[..received].copy_from_slice(&data[end..used]);
        drop(data);
        stream.read_exact(&mut keys[received..]).await?;
        Ok((req, Some(keys)))
    })
    .await?
}

async fn relay(
    stream: UnixStream,
    child: &mut Child,
    mut remaining: u64,
    keys: Option<Keys>,
) -> io::Result<()> {
    let (mut receive, mut send) = stream.into_split();
    let mut stdout = child.stdout.take().ok_or_else(rejected)?;
    let mut frame = [0u8; CHUNK + 4];
    tokio::select! {
        biased;
        // This is a single request/reply protocol. EOF and additional input
        // both cancel even when a decoder is idle or the socket is blocked.
        _ = receive.read_u8() => Err(rejected()),
        result = async {
            if let Some(keys) = keys {
                timeout(IO_TIMEOUT, confined::feed_keys(child, &keys)).await??;
            }
            loop {
                let n = stdout.read(&mut frame[4..]).await?;
                if n == 0 {
                    let status = timeout(Duration::from_secs(5), child.wait()).await??;
                    let code = status.code().unwrap_or(255) as u8;
                    timeout(IO_TIMEOUT, send.write_all(&[0, 0, 0, 0, code])).await??;
                    return Ok(());
                }
                remaining = remaining.checked_sub(n as u64).ok_or_else(rejected)?;
                frame[..4].copy_from_slice(&(n as u32).to_be_bytes());
                timeout(IO_TIMEOUT, send.write_all(&frame[..4+n])).await??;
            }
        } => result,
    }
}

async fn execute(
    stream: UnixStream,
    mut command: Command,
    limit: u64,
    keys: Option<Keys>,
) -> io::Result<()> {
    let mut child = confined::helper_environment(&mut command)
        .stdin(if keys.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let result = timeout(
        confined::JOB_TIMEOUT,
        relay(stream, &mut child, limit, keys),
    )
    .await;
    // Never signal a reaped PID. Kill the entire group before reaping the
    // leader so that no helper can outlive a cancelled transfer.
    if let Some(id) = child.id() {
        if let Some(group) = Pid::from_raw(id as i32).filter(|p| *p != Pid::INIT) {
            let _ = kill_process_group(group, Signal::KILL);
        }
        let _ = child.kill().await;
        child.wait().await?;
    }
    result?
}

async fn handle(root: &Path, mut stream: UnixStream) -> io::Result<()> {
    super::private_channel(root, &stream)?;
    let (req, keys) = request(&mut stream).await?;
    execute(stream, req.command(root)?, req.limit, keys).await
}

fn cap(resource: Resource, ceiling: u64) -> io::Result<()> {
    // Never relax a lower operator-supplied limit.
    let old = getrlimit(resource);
    let value = Some(
        ceiling
            .min(old.current.unwrap_or(ceiling))
            .min(old.maximum.unwrap_or(ceiling)),
    );
    setrlimit(
        resource,
        Rlimit {
            current: value,
            maximum: value,
        },
    )?;
    Ok(())
}

fn bind(root: &Path) -> io::Result<(UnixListener, fs::File)> {
    let info = root.symlink_metadata()?;
    if !info.is_dir() || info.mode() & 0o077 != 0 || info.uid() != geteuid().as_raw() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "worker needs a private, owned /jobs (0700)",
        ));
    }
    // Separate from the client's flock on the directory. Only the lock
    // owner can replace a stale socket following a container restart.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(root.join(".worker.lock"))?;
    if !lock.metadata()?.is_file() || lock.metadata()?.nlink() != 1 {
        return Err(rejected());
    }
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let socket = root.join("worker.sock");
    if let Ok(metadata) = socket.symlink_metadata() {
        if !metadata.file_type().is_socket() || metadata.uid() != geteuid().as_raw() {
            return Err(rejected());
        }
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock))
}

/// Run only in the dedicated worker process. Resource limits and umask apply
/// to the whole process and are inherited by its isolated children.
pub async fn serve_worker() -> io::Result<()> {
    serve_worker_with_cancel(tokio_util::sync::CancellationToken::new()).await
}

/// Run the dedicated worker loop until `cancel` is triggered (e.g. on SIGTERM/SIGINT).
/// Any in-flight request completes or is aborted cleanly and the socket file is removed
/// before returning so container stops do not leave a stale `/jobs/worker.sock`.
pub async fn serve_worker_with_cancel(
    cancel: tokio_util::sync::CancellationToken,
) -> io::Result<()> {
    if getuid().is_root() || geteuid().is_root() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "worker requires a non-root UID",
        ));
    }
    umask(Mode::from_raw_mode(0o077));
    cap(Resource::Core, 0)?;
    cap(Resource::Fsize, MAX_FILE_BYTES)?;
    let root_buf = std::env::var_os("MONARR_USENET_WORKER_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/jobs"));
    let root = root_buf.as_path();
    let (listener, _lock) = bind(root)?;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let socket = root.join("worker.sock");
                if let Ok(metadata) = socket.symlink_metadata() {
                    if metadata.file_type().is_socket() && metadata.uid() == geteuid().as_raw() {
                        let _ = fs::remove_file(&socket);
                    }
                }
                return Ok(());
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let socket = root.join("worker.sock");
                        if let Ok(metadata) = socket.symlink_metadata() {
                            if metadata.file_type().is_socket() && metadata.uid() == geteuid().as_raw() {
                                let _ = fs::remove_file(&socket);
                            }
                        }
                        return Ok(());
                    }
                    res = handle(root, stream) => {
                        if res.is_err() {
                            eprintln!("Worker rejected request or helper failed");
                        }
                    }
                };
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn serve_worker_in(
    root: &Path,
    cancel: tokio_util::sync::CancellationToken,
) -> io::Result<()> {
    umask(Mode::from_raw_mode(0o077));
    let (listener, _lock) = bind(root)?;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let _ = handle(root, stream).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tokio_util::sync::CancellationToken;

    fn fixture() -> tempfile::TempDir {
        // Keep the path short enough for Darwin's sockaddr_un.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn example() -> Request {
        Request {
            dir: ".processing-x0y1".into(),
            args: vec![
                "-xOf".into(),
                "release.zip".into(),
                "--".into(),
                "a/b.mkv".into(),
            ],
            tool: "monarr-archive".into(),
            write: false,
            limit: 1024,
            key_len: None,
        }
    }

    #[test]
    fn rejects_path_redirection_links_and_option_injection() {
        let root = fixture();
        let mut req = example();
        let work = root.path().join(&req.dir);
        fs::create_dir(&work).unwrap();
        let input = work.join("release.zip");
        fs::write(&input, b"fixture").unwrap();
        assert!(req.command(root.path()).is_ok());
        req.tool = "bsdtar".into();
        assert!(req.command(root.path()).is_ok());
        req.tool = "/bin/sh".into();
        assert!(req.command(root.path()).is_err());
        req = example();
        req.dir.push_str("/..");
        assert!(req.command(root.path()).is_err());
        req = example();
        for bad in ["../b", "/b", "a//b", "a/--bad", "@file", "a\\b", "a/*"] {
            req.args[3] = bad.into();
            assert!(req.command(root.path()).is_err(), "{bad}");
        }
        let spare = work.join("spare");
        symlink(&input, &spare).unwrap();
        assert!(example().command(root.path()).is_err());
        fs::remove_file(&spare).unwrap();
        fs::hard_link(&input, &spare).unwrap();
        assert!(example().command(root.path()).is_err());
        let redirected = root.path().join(".processing-link");
        symlink(&work, redirected).unwrap();
        fs::remove_file(spare).unwrap();
        req = example();
        req.dir = ".processing-link".into();
        assert!(req.command(root.path()).is_err());
    }

    #[test]
    fn framed_archives_are_bounded_read_only_native_requests() {
        let mut req = example();
        req.args = vec![stream::OP.into(), "a.tgz".into()];
        req.limit = MAX_FILE_BYTES + processing::STREAM_OVERHEAD;
        assert_eq!(req.input().unwrap(), "a.tgz");
        req.limit += 1;
        assert!(req.input().is_err());
        req.limit = 1024;
        req.tool = "bsdtar".into();
        assert!(req.input().is_err());
        req.tool = "monarr-archive".into();
        req.write = true;
        assert!(req.input().is_err());
        req.args = vec![
            stream::RAR_OP.into(),
            stream::volume_name(42, 1),
            "2".into(),
        ];
        assert!(req.input().is_err());
        req.write = false;
        assert!(req.input().is_ok());
        req.args[1] = "neighbor.part0001.rar".into();
        assert!(req.input().is_err());
        req.args[1] = stream::volume_name(42, 1);
        req.args[2] = (stream::MAX_VOLUMES + 1).to_string();
        assert!(req.input().is_err());
        req.args[2] = "2".into();
        req.args[0] = stream::SEVEN_OP.into();
        assert!(req.input().is_err());
        req.args[1] = stream::seven_volume_name(42, 1);
        assert!(req.input().is_ok());
        req.write = true;
        assert!(req.input().is_err());
        req.write = false;
        req.args[1] = stream::seven_volume_name(42, 2);
        assert!(req.input().is_err());
    }

    #[test]
    fn keys_are_bound_to_a_bounded_read_only_native_zip_open() {
        let mut req = example();
        req.key_len = Some(32);
        assert!(req.input().is_err());
        req.args = [stream::OP, "release.zip"].map(String::from).into();
        assert!(req.input().is_err());
        req.args.insert(0, stream::AES_PLAN.into());
        assert!(req.input().is_err());
        req.key_len = None;
        req.limit = stream::AES_MAX_PLAN_BYTES as u64;
        assert_eq!(req.input().unwrap(), "release.zip");
        req.limit += 1;
        assert!(req.input().is_err());
        req.args[0] = stream::AES_OPEN.into();
        for len in [None, Some(0), Some(stream::AES_MAX_KEY_BYTES + 1)] {
            req.key_len = len;
            assert!(req.input().is_err());
        }
        req.key_len = Some(1);
        assert_eq!(req.input().unwrap(), "release.zip");
        req.tool = "bsdtar".into();
        assert!(req.input().is_err());
        req.tool = "monarr-archive".into();
        req.write = true;
        assert!(req.input().is_err());
        req.write = false;
        for name in ["../release.zip", "-option.zip", "a.7z", "*.zip"] {
            req.args[2] = name.into();
            assert!(req.input().is_err());
        }
        req.args[1] = stream::ZIP_OP.into();
        req.args[2] = stream::zip_volume_name(42, 1);
        req.args.push("2".into());
        req.limit = MAX_FILE_BYTES + processing::STREAM_OVERHEAD;
        assert!(req.input().is_ok());
        req.args[1] = stream::FLAT_ZIP_OP.into();
        assert!(req.input().is_err());
        req.args[2] = stream::flat_zip_volume_name(42, 1);
        assert!(req.input().is_ok());
        req.limit += 1;
        assert!(req.input().is_err());
    }

    #[tokio::test]
    async fn keyed_client_sends_only_binary_stdin_and_closes_the_pipe() {
        let root = fixture();
        let (listener, _lease) = bind(root.path()).unwrap();
        let dir = root.path().join(".processing-a1b2");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("release.zip"), b"fixture").unwrap();
        let args = [stream::AES_OPEN, stream::OP, "release.zip"];
        let fixture = Zeroizing::new(
            (0..stream::AES_MAX_KEY_BYTES)
                .map(|i| i as u8)
                .collect::<Vec<_>>(),
        );
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            super::super::private_channel(root.path(), &socket).unwrap();
            let (req, keys) = request(&mut socket).await.unwrap();
            assert_eq!(req.args, args);
            assert_eq!(req.key_len, Some(fixture.len()));
            let keys = keys.unwrap();
            assert!(keys.as_slice() == fixture.as_slice());
            let command = req.command(root.path()).unwrap();
            assert!(command
                .as_std()
                .get_args()
                .eq(["usenet-archive", args[0], args[1], args[2]]));
            // Count synthetic bytes to check EOF without echoing the payload.
            let mut count = Command::new("/usr/bin/wc");
            count.arg("-c");
            execute(socket, count, req.limit, Some(keys)).await.unwrap();
        };
        let mut out = Vec::new();
        let cancel = CancellationToken::new();
        let client = confined::run_keyed(
            Some(root.path()),
            &dir,
            &args,
            &fixture,
            &mut out,
            64,
            &cancel,
        );
        let ((), result) = timeout(Duration::from_secs(5), async {
            tokio::join!(serve, client)
        })
        .await
        .unwrap();
        assert!(result.unwrap().0.success());
        assert_eq!(
            std::str::from_utf8(&out).unwrap().trim(),
            fixture.len().to_string()
        );
    }

    #[tokio::test]
    async fn keyed_client_withholds_payload_if_socket_is_not_private() {
        let root = fixture();
        let (listener, _lease) = bind(root.path()).unwrap();
        let dir = root.path().join(".processing-a1b2");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(
            root.path().join("worker.sock"),
            fs::Permissions::from_mode(0o660),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let args = [stream::AES_OPEN, stream::OP, "release.zip"];
        let mut sink = tokio::io::sink();
        let result = timeout(
            Duration::from_secs(3),
            confined::run_keyed(
                Some(root.path()),
                &dir,
                &args,
                &[42; 32],
                &mut sink,
                64,
                &cancel,
            ),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(super::super::private_channel(root.path(), &socket).is_err());
        assert_eq!(socket.read(&mut [0u8; 1]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn keyed_request_accepts_read_ahead_but_rejects_truncation_and_extra_input() {
        let header = serde_json::json!({
            "tool": "monarr-archive", "dir": ".processing-a1b2",
            "args": [stream::AES_OPEN, stream::OP, "release.zip"],
            "limit": 64, "write": false, "key_len": 3,
        });
        for body in [&b"\0\n\xff"[..], b"\0\n", b"\0\n\xffX"] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let mut frame = Zeroizing::new(format!("{header}\n").into_bytes());
            frame.extend_from_slice(body);
            client.write_all(&frame).await.unwrap();
            client.shutdown().await.unwrap();
            let result = request(&mut server).await;
            if body.len() == 3 {
                assert!(result.unwrap().1.unwrap().as_slice() == body);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn framed_worker_requires_a_clean_exit_before_publication() {
        use crate::FileState;
        use monarr_core::config::UsenetConfig;
        let root = fixture();
        let (listener, _lease) = bind(root.path()).unwrap();
        let mut cfg = UsenetConfig::default();
        cfg.processing.worker_dir = Some(root.path().to_owned());
        cfg.processing.archive_bin = "monarr-archive".into();
        let tmp = tempfile::tempdir().unwrap();
        let raw = tmp.path().canonicalize().unwrap();
        let archive = raw.join("show.zip");
        let original = b"unmodified";
        fs::write(&archive, original).unwrap();
        let states = [FileState {
            sanitized_name: Some("show.zip".into()),
            expected_size: original.len() as u64,
            finalized: true,
            ..Default::default()
        }];
        // Coalesce multiple members in the same reply, split headers and
        // payloads across arbitrary socket frames, and fail after END.
        let mut body = stream::MAGIC.to_vec();
        for name in ["A.mkv", "B.mkv"] {
            body.push(stream::FILE);
            body.extend(5u16.to_be_bytes());
            body.extend(5u64.to_be_bytes());
            body.extend(name.as_bytes());
            body.extend(name.as_bytes());
        }
        body.push(stream::END);
        for code in [1, 0] {
            let cancel = CancellationToken::new();
            let serve = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (req, keys) = request(&mut socket).await.unwrap();
                assert!(keys.is_none());
                assert_eq!(req.args, [stream::OP, "show.zip"]);
                req.command(root.path()).unwrap();
                for chunk in body.chunks(7) {
                    socket.write_u32(chunk.len() as u32).await.unwrap();
                    socket.write_all(chunk).await.unwrap();
                }
                socket.write_u32(0).await.unwrap();
                socket.write_u8(code).await.unwrap();
            };
            let client = processing::prepare(&cfg, &raw, "job", &states, &cancel);
            let ((), result) = timeout(Duration::from_secs(5), async {
                tokio::join!(serve, client)
            })
            .await
            .unwrap();
            assert_eq!(fs::read(&archive).unwrap(), original);
            if code == 0 {
                let files = result.unwrap().finish(&raw, &cancel).await.unwrap();
                assert_eq!(files.len(), 2);
                assert_eq!(fs::read(&files[0].path).unwrap(), b"A.mkv");
                assert_eq!(fs::read(&files[1].path).unwrap(), b"B.mkv");
            } else {
                assert!(result.is_err());
                assert_eq!(fs::read_dir(&raw).unwrap().count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn framed_worker_rejects_corrupted_incomplete_and_dropped_streams_even_on_zero_exit() {
        use crate::FileState;
        use monarr_core::config::UsenetConfig;

        let root = fixture();
        let (listener, _lease) = bind(root.path()).unwrap();
        let mut cfg = UsenetConfig::default();
        cfg.processing.worker_dir = Some(root.path().to_owned());
        cfg.processing.archive_bin = "monarr-archive".into();
        let tmp = tempfile::tempdir().unwrap();
        let raw = tmp.path().canonicalize().unwrap();
        let archive = raw.join("show.zip");
        let original = b"unmodified";
        fs::write(&archive, original).unwrap();
        let states = [FileState {
            sanitized_name: Some("show.zip".into()),
            expected_size: original.len() as u64,
            finalized: true,
            ..Default::default()
        }];

        let mut valid_member = vec![stream::FILE];
        valid_member.extend(5u16.to_be_bytes());
        valid_member.extend(5u64.to_be_bytes());
        valid_member.extend(b"A.mkv");
        valid_member.extend(b"A.mkv");

        let mut truncated_member = stream::MAGIC.to_vec();
        truncated_member.push(stream::FILE);
        truncated_member.extend(5u16.to_be_bytes());
        truncated_member.extend(5u64.to_be_bytes());
        truncated_member.extend(b"A.mkv");
        truncated_member.extend(b"A.m");

        let missing_end = [stream::MAGIC.as_slice(), &valid_member].concat();
        let trailing_after_end =
            [stream::MAGIC.as_slice(), &valid_member, &[stream::END, 1]].concat();
        let bad_magic = [b"BADMAGIC".as_slice(), &valid_member, &[stream::END]].concat();
        let complete_no_trailer =
            [stream::MAGIC.as_slice(), &valid_member, &[stream::END]].concat();

        let cases = [
            (truncated_member, Some(0u8)),
            (missing_end, Some(0u8)),
            (trailing_after_end, Some(0u8)),
            (bad_magic, Some(0u8)),
            (complete_no_trailer, None),
        ];

        for (body, exit_code) in cases {
            let cancel = CancellationToken::new();
            let serve = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (req, keys) = request(&mut socket).await.unwrap();
                assert!(keys.is_none());
                req.command(root.path()).unwrap();
                for chunk in body.chunks(7) {
                    socket.write_u32(chunk.len() as u32).await.unwrap();
                    socket.write_all(chunk).await.unwrap();
                }
                if let Some(code) = exit_code {
                    socket.write_u32(0).await.unwrap();
                    socket.write_u8(code).await.unwrap();
                }
            };
            let client = processing::prepare(&cfg, &raw, "job", &states, &cancel);
            let ((), result) = timeout(Duration::from_secs(5), async {
                tokio::join!(serve, client)
            })
            .await
            .unwrap();
            assert!(result.is_err());
            assert_eq!(fs::read(&archive).unwrap(), original);
            assert_eq!(fs::read_dir(&raw).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn framed_worker_denies_unsupported_tools_and_formats_over_socket() {
        let root = fixture();
        let (listener, _lease) = bind(root.path()).unwrap();
        let dir = root.path().join(".processing-a1b2");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("show.zip"), b"fixture").unwrap();

        let denied: [(&str, &[&str]); 3] = [
            ("unzip", &["-p", "show.zip"]),
            ("bsdtar", &[stream::OP, "show.zip"]),
            ("monarr-archive", &["-xf", "show.zip"]),
        ];
        for (tool, args) in denied {
            let mut out = Vec::new();
            let cancel = CancellationToken::new();
            let serve = async {
                let (socket, _) = listener.accept().await.unwrap();
                handle(root.path(), socket).await
            };
            let client = crate::worker::run(
                root.path(),
                tool,
                &dir,
                false,
                args,
                &mut out,
                1024,
                &cancel,
            );
            let (server_res, client_res) = timeout(Duration::from_secs(5), async {
                tokio::join!(serve, client)
            })
            .await
            .unwrap();
            assert!(server_res.is_err(), "{tool} {args:?}");
            assert!(client_res.is_err(), "{tool} {args:?}");
            assert!(out.is_empty());
        }
    }

    #[test]
    fn only_repair_can_request_writes() {
        let mut req = example();
        req.write = true;
        assert!(req.input().is_err());
        req.args = ["verify", "-q", "-m256", "a.PAR2"].map(String::from).into();
        for tool in ["monarr-par2", "par2"] {
            req.tool = tool.into();
            assert!(req.input().is_err());
            req.write = false;
            assert!(req.input().is_ok());
            req.args[0] = "repair".into();
            assert!(req.input().is_err());
            req.write = true;
            assert!(req.input().is_ok());
            req.args[0] = "verify".into();
        }
        req.write = false;
        req.args[2] = "-m999".into();
        assert!(req.input().is_err());
    }

    #[tokio::test]
    async fn protects_a_live_listener_and_recovers_only_a_stale_socket() {
        let root = fixture();
        let socket = root.path().join("worker.sock");
        let owner = bind(root.path()).unwrap();
        assert!(bind(root.path()).is_err());
        drop(owner);
        drop(bind(root.path()).unwrap());
        fs::remove_file(&socket).unwrap();
        fs::write(&socket, b"keep").unwrap();
        assert!(bind(root.path()).is_err());
        assert_eq!(fs::read(socket).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn current_client_receives_exact_framed_bytes_and_status() {
        let root = fixture();
        let (listener, _lease) = bind(root.path()).unwrap();
        let dir = root.path().join(".processing-a1b2");
        fs::create_dir(&dir).unwrap();
        let fixture = vec![0x88; 3 * CHUNK + 1];
        fs::write(dir.join("example.zip"), &fixture).unwrap();
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (request, keys) = request(&mut socket).await.unwrap();
            assert!(keys.is_none());
            let _validated = request.command(root.path()).unwrap();
            let mut command = Command::new("/bin/cat");
            command.arg(dir.join(request.input().unwrap()));
            execute(socket, command, request.limit, None).await.unwrap();
        };
        let mut received = Vec::new();
        let cancel = CancellationToken::new();
        let read = crate::worker::run(
            root.path(),
            "monarr-archive",
            &dir,
            false,
            &["-tf", "example.zip"],
            &mut received,
            fixture.len() as u64,
            &cancel,
        );
        let ((), result) = tokio::join!(serve, read);
        let (status, count) = result.unwrap();
        assert_eq!(status.code(), Some(0));
        assert_eq!(count, fixture.len() as u64);
        assert_eq!(received, fixture);
    }

    #[tokio::test]
    async fn oversized_requests_and_outputs_fail_closed() {
        timeout(Duration::from_secs(3), async {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            // Darwin's socket send buffer can be smaller than one request.
            let bytes = vec![b' '; MAX_REQUEST + 1];
            let (sent, received) = tokio::join!(client.write_all(&bytes), request(&mut server));
            sent.unwrap();
            assert!(received.is_err());
            let mut command = Command::new("/bin/echo");
            command.arg("too long");
            assert!(execute(server, command, 1, None).await.is_err());
            assert!(client.read_u32().await.is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn disconnect_cancels_an_idle_child() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        drop(client);
        let result = timeout(Duration::from_secs(3), execute(server, command, 16, None))
            .await
            .unwrap();
        assert!(result.is_err());
    }
}
