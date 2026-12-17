//! One bounded diagnostic outside the scheduler. Credentials must arrive on a
//! private pipe, never through arguments, environment variables or a terminal.
//! The default checks TLS and login only. --one-piece also requires a test NZB.
use monarr_core::{config::NntpServerConfig, SecretString};
use monarr_usenet::{
    nntp::{NntpClient, NntpError},
    validate_nzb_bytes, yenc, NzbSegment,
};
use std::{
    io::{self, BufRead, IsTerminal, Read},
    process::ExitCode,
    time::Duration,
};

const LIMIT: u64 = 1024 * 1024;
type Check<T> = Result<T, &'static str>;

fn line(input: &mut impl BufRead) -> Check<String> {
    let mut value = String::new();
    input
        .take(1025)
        .read_line(&mut value)
        .map_err(|_| "input")?;
    if value.pop() != Some('\n') || value.is_empty() || value.contains(['\r', '\0']) {
        return Err("invalid input");
    }
    Ok(value)
}

fn select(raw: &[u8]) -> Check<NzbSegment> {
    if raw.len() as u64 > LIMIT {
        return Err("test NZB exceeds 1 MiB");
    }
    let mut files = validate_nzb_bytes(raw)
        .map_err(|_| "invalid test NZB")?
        .files;
    if files.len() != 1 {
        return Err("expected one test file");
    }
    files
        .pop()
        .ok_or("empty")?
        .segments
        .into_iter()
        .filter(|s| s.bytes > 0 && s.bytes <= LIMIT)
        .min_by_key(|s| s.bytes)
        .ok_or("no eligible piece")
}

fn read_input() -> Check<(NntpServerConfig, Option<NzbSegment>)> {
    let mut args = std::env::args().skip(1);
    let host = args.next().ok_or("provide a TLS server hostname")?;
    let mode = args.next();
    if !matches!(mode.as_deref(), None | Some("--one-piece"))
        || args.next().is_some()
        || host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return Err("usage: provider_check HOST [--one-piece]");
    }
    if io::stdin().is_terminal() {
        return Err("use a private pipe for credentials");
    }
    let mut input = io::stdin().lock();
    let server = NntpServerConfig {
        host,
        port: 563,
        name: "probe".into(),
        use_tls: true,
        connections: 1,
        priority: 0,
        username: Some(line(&mut input)?),
        password: Some(SecretString::new(line(&mut input)?)),
    };
    let segment = if mode.is_some() {
        let mut raw = Vec::new();
        input
            .take(LIMIT + 1)
            .read_to_end(&mut raw)
            .map_err(|_| "NZB read")?;
        Some(select(&raw)?)
    } else {
        None
    };
    Ok((server, segment))
}

// Decoder messages can contain a filename. Only emit fixed categories and
// allowlisted numeric fields, even if the server sends hostile article data.
fn rejection(err: monarr_core::MonarrError) -> &'static str {
    let monarr_core::MonarrError::Parse(msg) = err else {
        return "invalid payload";
    };
    if msg.contains("filename") {
        "unsafe filename"
    } else if msg.contains("crc32 mismatch") {
        "checksum mismatch"
    } else if msg.starts_with("yEnc decoded") {
        "decoded length mismatch"
    } else if msg.contains("missing =ybegin") {
        "missing begin marker"
    } else if msg.contains("missing =yend") {
        "missing end marker"
    } else if msg.contains("=ypart") {
        "invalid part range"
    } else if msg.contains("=yend") {
        "invalid end marker"
    } else if msg.contains("=ybegin") {
        "invalid begin marker"
    } else {
        "invalid encoding"
    }
}

fn report_layout(body: &[u8]) {
    let mut markers = 0;
    for line in body.split(|b| *b == b'\n') {
        let mut fields = line
            .split(|b| b.is_ascii_whitespace())
            .filter(|s| !s.is_empty());
        let kind = match fields.next() {
            Some(b"=ybegin") => "begin",
            Some(b"=ypart") => "part",
            Some(b"=yend") => "end",
            _ => continue,
        };
        markers += 1;
        if markers > 4 {
            break;
        }
        let mut summary = format!("format {kind}");
        for field in fields.take(12) {
            let Ok(field) = std::str::from_utf8(field) else {
                continue;
            };
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            match key {
                "name" => break,
                "line" | "part" | "total" | "size" | "begin" | "end" => {
                    let number = value
                        .parse::<u64>()
                        .map(|n| n.to_string())
                        .unwrap_or_else(|_| "invalid".into());
                    summary.push_str(&format!(" {key}={number}"));
                }
                "pcrc32" | "crc32" => {
                    let valid = (1..=8).contains(&value.len())
                        && value.bytes().all(|c| c.is_ascii_hexdigit());
                    summary.push_str(&format!(
                        " {key}={}",
                        if valid { "present" } else { "invalid" }
                    ));
                }
                _ => {}
            }
        }
        println!("{summary}");
    }
    println!("format markers={markers}");
}

fn transport_failure(error: NntpError) -> &'static str {
    match error {
        NntpError::AuthFailed(_) => "login rejected",
        NntpError::CredentialsUnavailable => "invalid credentials",
        NntpError::Tls => "TLS failed",
        NntpError::Io(_) => "network error",
        NntpError::Protocol(_) => "protocol error",
        NntpError::ArticleNotFound(_) => "article unavailable",
        NntpError::SegmentTooLarge { .. } => "article too large",
        NntpError::QuotaExhausted
        | NntpError::ProviderQuotaExhausted
        | NntpError::QuotaUnavailable => "quota unavailable",
    }
}

async fn run(server: NntpServerConfig, segment: Option<NzbSegment>) -> Check<()> {
    let client = NntpClient::connect(&server)
        .await
        .map_err(transport_failure)?;
    drop(server);
    println!("TLS login accepted");
    if let Some(piece) = segment {
        let (body, wire) = client
            .fetch_one(&piece.message_id, LIMIT)
            .await
            .map_err(transport_failure)?;
        println!(
            "article wire={wire} normalized={} expectedpart={} advertised={}",
            body.len(),
            piece.number,
            piece.bytes
        );
        let decoded = yenc::decode_yenc_segment(&body).map_err(|err| {
            report_layout(&body);
            rejection(err)
        })?;
        let crc = if decoded.begin.is_some() {
            if decoded.part != Some(piece.number) {
                return Err("wrong part");
            }
            decoded.pcrc32
        } else {
            decoded.crc32
        };
        if decoded.data.is_empty() || crc != Some(yenc::crc32(&decoded.data)) {
            return Err("missing or incorrect checksum");
        }
        println!(
            "one piece verified, {wire} NNTP body bytes, {} decoded bytes, CRC32 matched",
            decoded.data.len()
        );
    } else {
        client.quit().await;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let result = match read_input() {
        Ok((server, piece)) => tokio::time::timeout(Duration::from_secs(15), run(server, piece))
            .await
            .unwrap_or(Err("timeout")),
        Err(reason) => Err(reason),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("provider check stopped, {reason}");
            ExitCode::FAILURE
        }
    }
}
