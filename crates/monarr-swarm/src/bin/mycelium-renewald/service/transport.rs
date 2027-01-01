//! The swarm authority runs on a separate listener and only accepts this
//! host's dedicated publisher token. It never routes member requests.
use super::{response, serve_tls, tls, Delivery};
use crate::{files::Directory, rollover::Signer, EPOCH_LIMIT};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, Uri},
    response::Response,
    routing::post,
    Router,
};
use std::io;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

pub(super) fn authorized(headers: &HeaderMap, length: usize, expected: blake3::Hash) -> bool {
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    let token = auth
        .next()
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    auth.next().is_none()
        && token.is_some_and(|t| blake3::hash(t) == expected)
        && !headers.contains_key(header::TRANSFER_ENCODING)
        && !headers.contains_key(header::CONTENT_ENCODING)
        && headers.get_all(header::CONTENT_TYPE).iter().count() == 1
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
        && headers.get_all(header::CONTENT_LENGTH).iter().count() == 1
        && headers[header::CONTENT_LENGTH].as_bytes() == length.to_string().as_bytes()
}

struct Witness {
    signer: Mutex<Signer>,
    files: Directory,
    expected: blake3::Hash,
}

pub(super) async fn serve_epoch(tcp: TcpListener, dir: Directory) -> io::Result<()> {
    let tls = tls(&dir)?;
    let (signer, expected) =
        Signer::open(&dir).ok_or_else(|| io::Error::other("epoch authority unavailable"))?;
    let state = Arc::new(Witness {
        signer: Mutex::new(signer),
        files: dir,
        expected,
    });
    let router = Router::new()
        .route("/epoch", post(epoch))
        .layer(DefaultBodyLimit::max(EPOCH_LIMIT))
        .with_state(state);
    serve_tls(tcp, tls, router).await
}

async fn epoch(
    State(state): State<Arc<Witness>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.query().is_some()
        || !(1..=EPOCH_LIMIT).contains(&body.len())
        || !authorized(&headers, body.len(), state.expected)
    {
        return response(None);
    }
    // Hold the single-writer mutex until the blocking operation is complete,
    // even if the request times out while the journal is being synced.
    let reply = tokio::task::spawn_blocking(move || {
        let mut signer = state.signer.try_lock().ok()?;
        let mut bytes = Zeroizing::new(signer.respond(&state.files, &body)?);
        if !(1..=EPOCH_LIMIT).contains(&bytes.len()) {
            return None;
        }
        Some(Delivery {
            bytes: std::mem::take(&mut *bytes),
            epoch: None,
        })
    })
    .await
    .ok()
    .flatten();
    response(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        authority::Role,
        service::{Args, Command},
    };
    use clap::Parser;

    #[test]
    fn epoch_and_member_credentials_are_separate_commands() {
        let publish = ["epoch-publish", "--credentials", "keys", "--once"];
        let witness = [
            "epoch-witness",
            "--credentials",
            "keys",
            "--listen",
            "127.0.0.1:0",
        ];
        let parse = |args: &[&str]| {
            Args::try_parse_from(std::iter::once("mycelium-renewald").chain(args.iter().copied()))
        };
        assert!(matches!(
            parse(&publish).unwrap().command,
            Some(Command::EpochPublish { once: true, .. })
        ));
        assert!(matches!(
            parse(&witness).unwrap().command,
            Some(Command::EpochWitness { .. })
        ));
        let member = parse(&witness[1..]).unwrap();
        assert!(matches!(member.role, Role::Relay) && member.command.is_none());
        let observer = parse(&[
            "--role",
            "witness",
            "--credentials",
            "member",
            "--listen",
            "127.0.0.1:0",
            "--daily-directory",
            "keys",
        ])
        .unwrap();
        assert!(matches!(observer.role, Role::Witness));
        assert_eq!(
            observer.daily_directory.as_deref(),
            Some(std::path::Path::new("keys"))
        );
        assert!(parse(&["--credentials", "member"]).is_err());
        assert!(parse(&["epoch-witness", "--credentials", "keys"]).is_err());
        assert!(parse(&[
            "--role",
            "coordinator",
            "epoch-publish",
            "--credentials",
            "keys"
        ])
        .is_err());
        assert!(parse(&[
            "epoch-publish",
            "--credentials",
            "keys",
            "--daily-directory",
            "keys"
        ])
        .is_err());
    }

    #[test]
    fn reject_ambiguous_bearer_body_type_and_length() {
        let expected = blake3::hash(b"dedicated-token");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "Bearer dedicated-token".parse().unwrap(),
        );
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert(header::CONTENT_LENGTH, "2".parse().unwrap());
        assert!(authorized(&headers, 2, expected));
        assert!(!authorized(&headers, 3, expected));
        assert!(!authorized(&headers, 2, blake3::hash(b"different")));
        for name in [
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::CONTENT_LENGTH,
        ] {
            let mut repeated = headers.clone();
            repeated.append(name.clone(), headers[&name].clone());
            assert!(!authorized(&repeated, 2, expected));
        }
        for name in [header::CONTENT_ENCODING, header::TRANSFER_ENCODING] {
            let mut encoded = headers.clone();
            encoded.insert(name, "chunked".parse().unwrap());
            assert!(!authorized(&encoded, 2, expected));
        }
    }
}
