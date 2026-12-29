use crate::yenc::dot_unstuff_line;
use monarr_core::config::NntpServerConfig;
use monarr_core::MonarrError;
use rustls::pki_types::ServerName;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{timeout, timeout_at, Instant};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::debug;

/// Maximum per-segment NNTP `BODY` payload size (8 MiB) to bound memory usage.
pub const MAX_SEGMENT_BYTES: usize = 8 * 1024 * 1024;

/// Includes CRLF, dot stuffing and the terminating dot. Even a stream of
/// empty lines or single dots uses at most two octets per normalized byte.
pub const MAX_BODY_WIRE_BYTES: u64 = (MAX_SEGMENT_BYTES * 2) as u64;

/// Maximum length of a single NNTP status/greeting line (8 KiB).
const MAX_STATUS_LINE_BYTES: usize = 8 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
// A trickle of bytes can keep resetting the idle timeout. Limit the
// complete response as well. Waiting for pacing and quota happens earlier.
const BODY_TIMEOUT: Duration = Duration::from_secs(300);

/// Typed error returned by the async NNTP client.
#[derive(Debug)]
pub enum NntpError {
    /// NNTP `430`: article not found on this server (eligible for fill-server failover).
    ArticleNotFound(String),
    /// Authentication failed or credentials rejected (`AUTHINFO` failure).
    AuthFailed(String),
    CredentialsUnavailable,
    QuotaExhausted,
    ProviderQuotaExhausted,
    QuotaUnavailable,
    Tls,
    /// Unexpected NNTP status code, malformed response, or TLS configuration/handshake error.
    Protocol(String),
    /// Server response exceeded [`MAX_SEGMENT_BYTES`].
    SegmentTooLarge {
        max_bytes: usize,
    },
    /// Underlying TCP/TLS I/O or timeout failure.
    Io(io::Error),
}

impl fmt::Display for NntpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArticleNotFound(id) => write!(f, "NNTP article not found (430): <{id}>"),
            Self::AuthFailed(msg) => write!(f, "NNTP authentication failed: {msg}"),
            Self::CredentialsUnavailable => {
                f.write_str("NNTP credentials are unresolved or invalid")
            }
            Self::QuotaExhausted => f.write_str("daily NNTP allowance exhausted"),
            Self::ProviderQuotaExhausted => f.write_str("provider NNTP allowance exhausted"),
            Self::QuotaUnavailable => f.write_str("NNTP quota ledger unavailable"),
            Self::Tls => f.write_str("NNTP TLS negotiation failed"),
            Self::Protocol(msg) => write!(f, "NNTP protocol error: {msg}"),
            Self::SegmentTooLarge { max_bytes } => {
                write!(f, "NNTP segment exceeded {max_bytes} byte cap")
            }
            Self::Io(err) => write!(f, "NNTP I/O error: {err}"),
        }
    }
}

impl std::error::Error for NntpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for NntpError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<NntpError> for MonarrError {
    fn from(err: NntpError) -> Self {
        match err {
            NntpError::ArticleNotFound(id) => {
                MonarrError::NotFound(format!("NNTP article not found: <{id}>"))
            }
            NntpError::Io(e) => MonarrError::Io(e),
            other => MonarrError::Transfer {
                backend: "usenet".into(),
                message: other.to_string(),
            },
        }
    }
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

// A loopback test can trust its ephemeral issuer only while polling the
// scoped future. Never install test roots into the process-wide cache.
#[cfg(test)]
tokio::task_local! {
    pub(super) static TEST_TLS_CONFIG: Arc<rustls::ClientConfig>;
}

fn shared_tls_config() -> std::result::Result<Arc<rustls::ClientConfig>, NntpError> {
    #[cfg(test)]
    if let Ok(cfg) = TEST_TLS_CONFIG.try_with(Arc::clone) {
        return Ok(cfg);
    }
    static TLS_CONFIG: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> =
        OnceLock::new();
    let res = TLS_CONFIG.get_or_init(|| {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
        #[allow(deprecated)]
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol config failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Arc::new(cfg))
    });
    res.clone().map_err(NntpError::Protocol)
}

/// Async NNTP client supporting plain TCP and rustls TLS, `AUTHINFO`, and bounded `BODY` streaming.
pub struct NntpClient {
    reader: BufReader<Transport>,
    server_name: String,
    poisoned: bool,
}

impl NntpClient {
    /// Connect to an NNTP server, verify the `200`/`201` greeting, and authenticate if configured.
    pub async fn connect(server: &NntpServerConfig) -> std::result::Result<Self, NntpError> {
        let invalid = |value: &str| {
            value.trim().is_empty()
                || value.trim().starts_with("${")
                || value.trim() == "[REDACTED]"
                || value.contains(['\r', '\n', '\0'])
        };
        if server
            .password
            .as_ref()
            .is_some_and(|pass| server.username.is_none() || invalid(pass.expose_secret()))
            || server.username.as_deref().is_some_and(invalid)
        {
            return Err(NntpError::CredentialsUnavailable);
        }
        let tcp = timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((server.host.as_str(), server.port)),
        )
        .await
        .map_err(|_| {
            NntpError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("NNTP connect timed out ({}:{})", server.host, server.port),
            ))
        })??;

        let transport = if server.use_tls {
            let tls_cfg = shared_tls_config()?;
            let connector = TlsConnector::from(tls_cfg);
            let sni = ServerName::try_from(server.host.clone()).map_err(|_| NntpError::Tls)?;
            let tls_stream = timeout(CONNECT_TIMEOUT, connector.connect(sni, tcp))
                .await
                .map_err(|_| {
                    NntpError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "NNTP TLS handshake timed out",
                    ))
                })?
                .map_err(|_| NntpError::Tls)?;
            Transport::Tls(Box::new(tls_stream))
        } else {
            Transport::Plain(tcp)
        };

        let mut client = Self {
            reader: BufReader::new(transport),
            server_name: server.name.clone(),
            poisoned: false,
        };

        let (code, _) = client.read_status_line().await?;
        if code != 200 && code != 201 {
            return Err(NntpError::Protocol(format!(
                "unexpected NNTP greeting ({code})"
            )));
        }

        client.authenticate(server).await?;
        debug!(
            server = %client.server_name,
            tls = server.use_tls,
            "NNTP session established"
        );
        Ok(client)
    }

    async fn authenticate(
        &mut self,
        server: &NntpServerConfig,
    ) -> std::result::Result<(), NntpError> {
        let Some(ref user) = server.username else {
            return Ok(());
        };
        if user.is_empty() {
            return Ok(());
        }
        if user.contains('\r') || user.contains('\n') {
            return Err(NntpError::AuthFailed(
                "username contains invalid control characters".into(),
            ));
        }

        self.write_command(&format!("AUTHINFO USER {user}\r\n"))
            .await?;
        let (code, _) = self.read_status_line().await?;
        match code {
            281 => Ok(()),
            381 => {
                let pass = server
                    .password
                    .as_ref()
                    .map(|p| p.expose_secret())
                    .ok_or_else(|| {
                        NntpError::AuthFailed(
                            "server requested password (381) but none is configured".into(),
                        )
                    })?;
                if pass.contains('\r') || pass.contains('\n') {
                    return Err(NntpError::AuthFailed(
                        "password contains invalid control characters".into(),
                    ));
                }
                self.write_command(&format!("AUTHINFO PASS {pass}\r\n"))
                    .await?;
                let (pass_code, _) = self.read_status_line().await?;
                if pass_code == 281 {
                    Ok(())
                } else {
                    Err(Self::auth_error(pass_code))
                }
            }
            _ => Err(Self::auth_error(code)),
        }
    }

    fn auth_error(code: u16) -> NntpError {
        // RFC 3977 §3.2.1 & RFC 4643 §2.3: only 481 indicates definitively
        // rejected credentials. Temporary/capacity/server codes (400, 403,
        // 482, 483, 502, 503, etc.) must NOT permanently latch auth_rejected.
        // Never include provider reply text.
        match code {
            481 => NntpError::AuthFailed("AUTHINFO rejected (481)".into()),
            _ => NntpError::Protocol(format!(
                "NNTP service temporarily unavailable or rejected authentication ({code})"
            )),
        }
    }

    /// Fetch the raw article body for `message_id` via `BODY <message-id>`, performing
    /// NNTP dot-unstuffing and enforcing [`MAX_SEGMENT_BYTES`].
    pub async fn fetch_body(
        &mut self,
        message_id: &str,
    ) -> std::result::Result<Vec<u8>, NntpError> {
        self.fetch_body_counted(message_id, &mut 0).await
    }

    pub(super) async fn fetch_body_counted(
        &mut self,
        message_id: &str,
        wire_bytes: &mut u64,
    ) -> std::result::Result<Vec<u8>, NntpError> {
        self.fetch_limited(message_id, wire_bytes, MAX_BODY_WIRE_BYTES)
            .await
    }

    /// Fetch exactly one article and close this connection. The limit counts
    /// NNTP body octets including CRLF, dot stuffing and the final terminator.
    /// Consuming the connection prevents reuse after an incomplete response.
    pub async fn fetch_one(
        mut self,
        message_id: &str,
        max_wire_bytes: u64,
    ) -> std::result::Result<(Vec<u8>, u64), NntpError> {
        let mut wire_bytes = 0;
        let article = self
            .fetch_limited(message_id, &mut wire_bytes, max_wire_bytes)
            .await?;
        self.quit().await;
        Ok((article, wire_bytes))
    }

    async fn fetch_limited(
        &mut self,
        message_id: &str,
        wire_bytes: &mut u64,
        max_wire_bytes: u64,
    ) -> std::result::Result<Vec<u8>, NntpError> {
        if self.poisoned {
            return Err(NntpError::Protocol("NNTP session poisoned".into()));
        }
        if !(3..=MAX_BODY_WIRE_BYTES).contains(&max_wire_bytes) {
            return Err(NntpError::Protocol("invalid NNTP body limit".into()));
        }
        let clean_id = normalize_message_id(message_id)?;
        // Mark poisoned before touching the wire so any cancelled, timed-out,
        // or malformed exchange can never desynchronize a reused socket.
        self.poisoned = true;
        self.write_command(&format!("BODY <{clean_id}>\r\n"))
            .await?;

        let (code, args) = self.read_status_line().await?;
        match code {
            222 => {
                // RFC 3977 §§3.2, 6 and 6.2.3. A number (possibly zero)
                // and the exact opaque ID precede any optional commentary.
                let mut parts = args.split(' ');
                let number = parts.next().unwrap_or_default();
                let id = parts
                    .next()
                    .and_then(|id| id.strip_prefix('<')?.strip_suffix('>'));
                if !(1..=16).contains(&number.len())
                    || !number.bytes().all(|c| c.is_ascii_digit())
                    || number.parse::<i32>().is_err()
                    || id != Some(clean_id)
                {
                    // Leave session poisoned: a 222 multiline body may still be queued.
                    return Err(NntpError::Protocol("invalid NNTP BODY identity".into()));
                }
                let body = self
                    .read_dot_terminated_body(
                        wire_bytes,
                        max_wire_bytes,
                        Instant::now() + BODY_TIMEOUT,
                    )
                    .await?;
                self.poisoned = false;
                Ok(body)
            }
            430 => {
                self.poisoned = false;
                Err(NntpError::ArticleNotFound(clean_id.to_string()))
            }
            481 => Err(NntpError::AuthFailed("BODY access denied (481)".into())),
            480 | 482 | 483 => Err(NntpError::Protocol(format!(
                "NNTP BODY auth/session status from '{}': ({code})",
                self.server_name
            ))),
            _ => Err(NntpError::Protocol(format!(
                "unexpected BODY response from '{}': ({code})",
                self.server_name
            ))),
        }
    }

    /// Gracefully close the NNTP session with `QUIT`.
    pub async fn quit(mut self) {
        let _ = self.write_command("QUIT\r\n").await;
    }

    async fn write_command(&mut self, cmd: &str) -> std::result::Result<(), NntpError> {
        timeout(IO_TIMEOUT, async {
            self.reader.get_mut().write_all(cmd.as_bytes()).await?;
            self.reader.get_mut().flush().await
        })
        .await
        .map_err(|_| {
            NntpError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "NNTP write timed out",
            ))
        })??;
        Ok(())
    }

    async fn read_status_line(&mut self) -> std::result::Result<(u16, String), NntpError> {
        let mut line = Vec::with_capacity(128);
        timeout(IO_TIMEOUT, async {
            loop {
                let buf = self.reader.fill_buf().await?;
                if buf.is_empty() {
                    return Err(NntpError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NNTP connection closed while reading status line",
                    )));
                }
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    if line.len() + pos + 1 > MAX_STATUS_LINE_BYTES {
                        return Err(NntpError::Protocol(
                            "NNTP status line exceeded 8 KiB limit".into(),
                        ));
                    }
                    line.extend_from_slice(&buf[..pos]);
                    self.reader.consume(pos + 1);
                    break;
                }
                if line.len() + buf.len() > MAX_STATUS_LINE_BYTES {
                    return Err(NntpError::Protocol(
                        "NNTP status line exceeded 8 KiB limit".into(),
                    ));
                }
                line.extend_from_slice(buf);
                let len = buf.len();
                self.reader.consume(len);
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            NntpError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "NNTP status read timed out",
            ))
        })??;

        let trimmed = line
            .strip_suffix(b"\r")
            .ok_or_else(|| NntpError::Protocol("missing CRLF on NNTP status".into()))?;
        if trimmed.contains(&b'\r') || trimmed.contains(&0) {
            return Err(NntpError::Protocol("invalid NNTP status framing".into()));
        }
        let text = String::from_utf8_lossy(trimmed);
        let (code_str, msg) = match text.split_once(' ') {
            Some((c, m)) => (c, m.to_string()),
            None => (text.as_ref(), String::new()),
        };
        if code_str.len() != 3 || !code_str.bytes().all(|c| c.is_ascii_digit()) {
            return Err(NntpError::Protocol("malformed NNTP status code".into()));
        }
        let code = code_str
            .parse::<u16>()
            .map_err(|_| NntpError::Protocol("malformed NNTP status code".into()))?;
        Ok((code, msg))
    }

    async fn read_dot_terminated_body(
        &mut self,
        wire_bytes: &mut u64,
        max_wire_bytes: u64,
        deadline: Instant,
    ) -> std::result::Result<Vec<u8>, NntpError> {
        // Pre-allocate for typical Usenet article sizes (~256-750 KiB) to avoid
        // repeated doublings from 0 on every fetched segment.
        let mut out = Vec::with_capacity(256 * 1024);
        let mut line_buf = Vec::with_capacity(256);

        let timed_out = || {
            NntpError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "NNTP body read timed out",
            ))
        };
        loop {
            let now = Instant::now();
            // A buffered line may be immediately ready even after expiry.
            if now >= deadline {
                return Err(timed_out());
            }
            let buf = timeout_at(deadline.min(now + IO_TIMEOUT), self.reader.fill_buf())
                .await
                .map_err(|_| timed_out())??;
            if buf.is_empty() {
                return Err(NntpError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "NNTP connection closed before '.' terminator",
                )));
            }
            let newline = buf.iter().position(|&b| b == b'\n');
            *wire_bytes += newline.map_or(buf.len(), |pos| pos + 1) as u64;
            if *wire_bytes > max_wire_bytes {
                return Err(NntpError::SegmentTooLarge {
                    max_bytes: MAX_SEGMENT_BYTES.min(max_wire_bytes as usize),
                });
            }
            if let Some(pos) = newline {
                line_buf.extend_from_slice(&buf[..pos]);
                self.reader.consume(pos + 1);

                let line = line_buf
                    .strip_suffix(b"\r")
                    .ok_or_else(|| NntpError::Protocol("missing CRLF on NNTP BODY line".into()))?;
                if line == b"." {
                    break;
                }
                if line.contains(&b'\r')
                    || line.contains(&0)
                    || (line.starts_with(b".") && !line.starts_with(b".."))
                {
                    return Err(NntpError::Protocol("invalid NNTP BODY framing".into()));
                }
                let unstuffed = dot_unstuff_line(line);
                if out.len() + unstuffed.len() + 1 > MAX_SEGMENT_BYTES {
                    return Err(NntpError::SegmentTooLarge {
                        max_bytes: MAX_SEGMENT_BYTES,
                    });
                }
                out.extend_from_slice(unstuffed);
                out.push(b'\n');
                line_buf.clear();
            } else {
                // Allow a single line up to MAX_SEGMENT_BYTES + 1 octets before CRLF
                // and dot-unstuffing (normalized line + '\n' <= MAX_SEGMENT_BYTES).
                if line_buf.len() + buf.len() > MAX_SEGMENT_BYTES + 1 {
                    return Err(NntpError::SegmentTooLarge {
                        max_bytes: MAX_SEGMENT_BYTES,
                    });
                }
                line_buf.extend_from_slice(buf);
                let len = buf.len();
                self.reader.consume(len);
            }
        }

        Ok(out)
    }
}

pub(crate) fn normalize_message_id(raw: &str) -> std::result::Result<&str, NntpError> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed);
    if !(1..=248).contains(&stripped.len())
        || !stripped.bytes().all(|b| b.is_ascii_graphic())
        || stripped.contains(['<', '>'])
    {
        return Err(NntpError::Protocol("invalid NNTP message-id".into()));
    }
    Ok(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::SecretString;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn plain_server(port: u16, user: Option<&str>, pass: Option<&str>) -> NntpServerConfig {
        NntpServerConfig {
            name: "test-nntp".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: user.map(ToString::to_string),
            password: pass.map(|p| SecretString::new(p.to_string())),
            connections: 2,
            priority: 0,
        }
    }

    #[tokio::test]
    async fn authenticates_and_streams_dot_unstuffed_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();

            w.write_all(b"200 Mock NNTP ready\r\n").await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "AUTHINFO USER alice"
            );
            w.write_all(b"381 Password required\r\n").await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "AUTHINFO PASS s3cr3t"
            );
            w.write_all(b"281 Authentication accepted\r\n")
                .await
                .unwrap();

            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "BODY <seg1@example.com>"
            );
            w.write_all(b"222 0 <seg1@example.com> body follows\r\n")
                .await
                .unwrap();
            w.write_all(b"=ybegin line=128 size=3 name=dot.bin\r\n")
                .await
                .unwrap();
            // Send stuffed '..' at start of line -> client unstuffs to '.'
            w.write_all(b"..ab\r\n").await.unwrap();
            w.write_all(b"=yend size=3\r\n").await.unwrap();
            w.write_all(b".\r\n").await.unwrap();

            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "BODY <missing@example.com>"
            );
            w.write_all(b"430 No such article\r\n").await.unwrap();

            let _ = lines.next_line().await;
        });

        let cfg = plain_server(port, Some("alice"), Some("s3cr3t"));
        let mut client = NntpClient::connect(&cfg).await.unwrap();
        let body = client.fetch_body("seg1@example.com").await.unwrap();
        assert_eq!(
            body,
            b"=ybegin line=128 size=3 name=dot.bin\n.ab\n=yend size=3\n"
        );

        let err = client
            .fetch_body("<missing@example.com>")
            .await
            .unwrap_err();
        assert!(matches!(err, NntpError::ArticleNotFound(ref id) if id == "missing@example.com"));

        client.quit().await;
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn provider_body_requires_matching_opaque_identity_framing_and_terminator() {
        async fn exchange(response: &'static [u8]) -> std::result::Result<Vec<u8>, NntpError> {
            bounded(response, MAX_BODY_WIRE_BYTES)
                .await
                .map(|(bytes, _)| bytes)
        }
        async fn bounded(
            response: &'static [u8],
            limit: u64,
        ) -> std::result::Result<(Vec<u8>, u64), NntpError> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let provider = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                assert_eq!(
                    BufReader::new(read)
                        .lines()
                        .next_line()
                        .await
                        .unwrap()
                        .as_deref(),
                    Some("BODY <A@test>")
                );
                write.write_all(response).await.unwrap();
            });
            let client = NntpClient::connect(&plain_server(port, None, None))
                .await
                .unwrap();
            let result = client.fetch_one("<A@test>", limit).await;
            provider.await.unwrap();
            result
        }
        let wire = b"222 0 <A@test>\r\n..abc\r\n.\r\n";
        assert_eq!(bounded(wire, 10).await.unwrap(), (b".abc\n".to_vec(), 10));
        assert!(matches!(
            bounded(wire, 9).await,
            Err(NntpError::SegmentTooLarge { max_bytes: 9 })
        ));
        assert_eq!(
            exchange(b"222 00027 <A@test> optional text\r\n..stuffed\r\n.\r\n")
                .await
                .unwrap(),
            b".stuffed\n"
        );
        for bad in [
            b"222 0 <a@test>\r\nwrong\r\n.\r\n".as_slice(),
            b"0222 0 <A@test>\r\n.\r\n",
            b"222 +1 <A@test>\r\n.\r\n",
            b"222 2147483648 <A@test>\r\n.\r\n",
            b"222 0 A@test\r\n.\r\n",
            b"222 0 <A@test>\n.\r\n",
            b"222 0 <A@test>\r\n.unstuffed\r\n.\r\n",
            b"222 0 <A@test>\r\n.\n",
        ] {
            assert!(matches!(exchange(bad).await, Err(NntpError::Protocol(_))));
        }
        assert!(
            matches!(exchange(b"222 0 <A@test>\r\npartial\r\n").await, Err(NntpError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof)
        );
        assert!(normalize_message_id(&"a".repeat(248)).is_ok());
        for bad in ["a\0b", "a\rb", "a\tb", "a b", "Café", &"a".repeat(249)] {
            assert!(normalize_message_id(bad).is_err());
        }
    }

    #[tokio::test]
    async fn provider_body_deadline_expires_with_a_partial_response_and_keeps_wire_count() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let provider = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read).lines();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "BODY <a@test>");
            write
                .write_all(b"222 0 <a@test>\r\npartial\r\n")
                .await
                .unwrap();
            // Stay connected but never finish this body.
            assert!(lines.next_line().await.unwrap().is_none());
        });
        let mut client = NntpClient::connect(&plain_server(port, None, None))
            .await
            .unwrap();
        client.write_command("BODY <a@test>\r\n").await.unwrap();
        assert_eq!(client.read_status_line().await.unwrap().0, 222);
        assert!(!client.reader.fill_buf().await.unwrap().is_empty());
        let mut wire = 0;
        let result = timeout(
            Duration::from_secs(2),
            client.read_dot_terminated_body(
                &mut wire,
                MAX_BODY_WIRE_BYTES,
                Instant::now() + Duration::from_millis(100),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result,Err(NntpError::Io(e)) if e.kind()==io::ErrorKind::TimedOut));
        assert_eq!(wire, 9);
        drop(client);
        provider.await.unwrap();
    }

    #[tokio::test]
    async fn enforces_8mib_segment_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();

            w.write_all(b"201 Ready no posting\r\n").await.unwrap();
            let _ = lines.next_line().await.unwrap();
            w.write_all(b"222 0 <huge@example.com> body\r\n")
                .await
                .unwrap();
            let chunk = vec![b'A'; 64 * 1024];
            for _ in 0..140 {
                if w.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });

        let cfg = plain_server(port, None, None);
        let mut client = NntpClient::connect(&cfg).await.unwrap();
        let err = client.fetch_body("huge@example.com").await.unwrap_err();
        assert!(
            matches!(err, NntpError::SegmentTooLarge { max_bytes } if max_bytes == MAX_SEGMENT_BYTES)
        );
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn observed_health_is_passive_and_auth_failures_latch_until_reload() {
        use crate::UsenetEngine;
        use monarr_core::{config::UsenetConfig, TransferBackend};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let engine = |pass: &str| {
            UsenetEngine::new(UsenetConfig {
                servers: vec![plain_server(port, Some("fixture-user"), Some(pass))],
                ..Default::default()
            })
        };
        for pass in ["", "${secret:nntp.password}", "[REDACTED]"] {
            let invalid = engine(pass);
            invalid.health_check().await.unwrap_err();
            let observation = &invalid.status().await.servers[0];
            assert_eq!(
                observation.last_failure_class.as_deref(),
                Some("configuration")
            );
            assert!(observation.last_success_at.is_none());
        }
        let engine = engine("test-password");
        assert!(engine.status().await.servers[0].last_success_at.is_none());
        assert!(timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err());
        let provider = tokio::spawn(async move {
            for accept in [true, false] {
                let (socket, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = socket.into_split();
                let mut lines = BufReader::new(reader).lines();
                writer.write_all(b"200 ready\r\n").await.unwrap();
                assert_eq!(
                    lines.next_line().await.unwrap().unwrap(),
                    "AUTHINFO USER fixture-user"
                );
                writer.write_all(b"381 pass\r\n").await.unwrap();
                assert_eq!(
                    lines.next_line().await.unwrap().unwrap(),
                    "AUTHINFO PASS test-password"
                );
                if accept {
                    writer.write_all(b"281 accepted\r\n").await.unwrap();
                    assert_eq!(lines.next_line().await.unwrap().unwrap(), "QUIT");
                } else {
                    writer
                        .write_all(b"481 rejected test-password\r\n")
                        .await
                        .unwrap();
                }
            }
            listener
        });
        engine.health_check().await.unwrap();
        let good = engine.status().await.servers.remove(0);
        assert!(good.last_success_at.is_some() && good.last_success_age_secs.is_some());
        assert!(!good.auth_rejected);
        engine.health_check().await.unwrap_err();
        let listener = provider.await.unwrap();
        engine.health_check().await.unwrap_err();
        let rejected = engine.status().await.servers.remove(0);
        assert_eq!(rejected.last_success_at, good.last_success_at);
        assert_eq!(
            rejected.last_failure_class.as_deref(),
            Some("authentication")
        );
        assert!(rejected.last_failure_at.is_some() && rejected.auth_rejected);
        let json = serde_json::to_string(&rejected).unwrap();
        assert!(!json.contains("test-password") && !json.contains("fixture-user"));
        assert!(timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn auth_failure_never_leaks_password() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"200 Ready\r\n").await.unwrap();
            let _ = lines.next_line().await;
            w.write_all(b"381 Pass\r\n").await.unwrap();
            let _ = lines.next_line().await;
            w.write_all(b"481 Authentication rejected: super-secret-password-do-not-leak\r\n")
                .await
                .unwrap();
        });

        let secret = "super-secret-password-do-not-leak";
        let cfg = plain_server(port, Some("user"), Some(secret));
        let err = match NntpClient::connect(&cfg).await {
            Ok(_) => panic!("expected auth failure"),
            Err(e) => e,
        };
        assert!(matches!(err, NntpError::AuthFailed(_)));
        assert!(!err.to_string().contains(secret));
    }

    #[test]
    fn tls_client_config_initializes_with_webpki_roots() {
        assert!(shared_tls_config().is_ok());
    }

    #[tokio::test]
    async fn usn04_transient_502_auth_and_480_body_do_not_latch_auth_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (s1, _) = listener.accept().await.unwrap();
            let (r1, mut w1) = s1.into_split();
            let mut l1 = BufReader::new(r1).lines();
            w1.write_all(b"200 Ready\r\n").await.unwrap();
            let _ = l1.next_line().await.unwrap();
            w1.write_all(b"381 Pass\r\n").await.unwrap();
            let _ = l1.next_line().await.unwrap();
            w1.write_all(b"502 Too many connections\r\n").await.unwrap();

            let (s2, _) = listener.accept().await.unwrap();
            let (r2, mut w2) = s2.into_split();
            let mut l2 = BufReader::new(r2).lines();
            w2.write_all(b"200 Ready\r\n").await.unwrap();
            let _ = l2.next_line().await.unwrap();
            w2.write_all(b"381 Pass\r\n").await.unwrap();
            let _ = l2.next_line().await.unwrap();
            w2.write_all(b"281 Accepted\r\n").await.unwrap();
            let _ = l2.next_line().await.unwrap();
            w2.write_all(b"480 Auth required for BODY\r\n")
                .await
                .unwrap();
        });
        let cfg = plain_server(port, Some("u"), Some("p"));
        let err1 = match NntpClient::connect(&cfg).await {
            Ok(_) => panic!("expected 502 error"),
            Err(e) => e,
        };
        assert!(matches!(err1, NntpError::Protocol(_)), "got {err1:?}");

        let mut client = NntpClient::connect(&cfg).await.unwrap();
        let err2 = client.fetch_body("a@test").await.unwrap_err();
        assert!(matches!(err2, NntpError::Protocol(_)), "got {err2:?}");
    }

    #[tokio::test]
    async fn usn16_allows_normalized_body_at_max_segment_bytes_with_framing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Each line: ".a\r\n" stuffed as "..a\r\n" (5 wire bytes -> 3 normalized bytes).
        // 2_796_202 lines * 3 = 8_388_606 bytes, plus "x\r\n" -> "x\n" = 8_388_608 bytes (== MAX_SEGMENT_BYTES).
        // Wire bytes = 2_796_202 * 5 + 3 + 3 = 13_981_016 bytes (> MAX_SEGMENT_BYTES, < MAX_BODY_WIRE_BYTES).
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"200 Ready\r\n").await.unwrap();
            let _ = lines.next_line().await.unwrap();
            w.write_all(b"222 0 <exact@test>\r\n").await.unwrap();
            let chunk = b"..a\r\n".repeat(1024);
            let mut remaining = 2_796_202usize;
            while remaining >= 1024 {
                w.write_all(&chunk).await.unwrap();
                remaining -= 1024;
            }
            for _ in 0..remaining {
                w.write_all(b"..a\r\n").await.unwrap();
            }
            w.write_all(b"x\r\n.\r\n").await.unwrap();
        });
        let mut client = NntpClient::connect(&plain_server(port, None, None))
            .await
            .unwrap();
        let body = client.fetch_body("exact@test").await.unwrap();
        assert_eq!(body.len(), MAX_SEGMENT_BYTES);
    }

    #[tokio::test]
    async fn usn17_poisons_client_after_body_identity_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"200 Ready\r\n").await.unwrap();
            let _ = lines.next_line().await.unwrap();
            w.write_all(b"222 0 <wrong@test>\r\nbody\r\n.\r\n")
                .await
                .unwrap();
        });
        let mut client = NntpClient::connect(&plain_server(port, None, None))
            .await
            .unwrap();
        assert!(matches!(
            client.fetch_body("want@test").await,
            Err(NntpError::Protocol(_))
        ));
        let err = client.fetch_body("want@test").await.unwrap_err();
        assert!(
            matches!(err, NntpError::Protocol(ref m) if m.contains("poisoned")),
            "expected poisoned error, got {err:?}"
        );
    }
}
