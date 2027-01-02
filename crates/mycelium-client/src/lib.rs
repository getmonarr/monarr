//! Paired Unix client shared by the standalone CLI and Monarr. One fresh
//! challenge per command. Never reconnect to an operator or network endpoint.
#![forbid(unsafe_code)]
#![cfg(unix)]

pub mod follow;
mod state;
#[cfg(test)]
mod tests;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use mycelium_api::{
    Call, Error, Grant, Hello, Message, Product, Query, Request, Response, Result, Scope, Signed,
    View, Welcome, MAX_REPLY, MAX_REQUEST, PATH, SESSION_SECONDS,
};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;
use tokio::net::UnixStream;

pub use state::{authorize_operator, init, init_operator, pair, web_identity};

type Sender = http1::SendRequest<Full<Bytes>>;

fn key_id(key: &Ed25519KeyPair) -> String {
    URL_SAFE_NO_PAD.encode(key.public_key().as_ref())
}

fn sign(key: &Ed25519KeyPair, bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(key.sign(bytes).as_ref())
}

fn verify<T: Message>(profile: &str, message: &Signed<T>) -> bool {
    let (Some(key), Ok(signature)) = (
        mycelium_api::public_key(profile),
        URL_SAFE_NO_PAD.decode(&message.signature),
    ) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&message.body.bytes(), &signature)
        .is_ok()
}

pub struct Client {
    key: Ed25519KeyPair,
    grant: Grant,
}

impl Client {
    pub fn open(state: &Path, product: Product) -> Result<Self> {
        if product == Product::MonarrWeb {
            return Err(Error::ReaderDenied);
        }
        let (key, grant) = state::load(state, product)?;
        Ok(Self { key, grant })
    }

    /// Open for exactly one signed-in administrator. The host rechecks
    /// the session on every request and never caches this client.
    pub fn open_web(state: &Path, user_id: &str) -> Result<Self> {
        let (key, grant) = state::load(state, Product::MonarrWeb)?;
        if state::web_subject(&key, user_id)? != grant.actor {
            return Err(Error::ReaderDenied);
        }
        Ok(Self { key, grant })
    }

    pub fn profile(&self) -> &str {
        &self.grant.profile
    }

    fn signed<T: Message>(&self, body: T) -> Signed<T> {
        Signed {
            signature: sign(&self.key, &body.bytes()),
            body,
        }
    }

    pub async fn read(&self, socket: &Path, query: Query) -> Result<View> {
        query.validate()?;
        self.exchange(socket, query.scope(), |mut sender, welcome| async move {
            let call = Call {
                session: welcome.fingerprint(),
                query: query.clone(),
            };
            let expected = call.fingerprint();
            let Response::View(receipt) =
                post(&mut sender, Request::Read(self.signed(call))).await?
            else {
                return Err(Error::InvalidOwnerReply);
            };
            if !verify(self.profile(), &receipt) || receipt.body.call_digest != expected {
                return Err(Error::InvalidOwnerReply);
            }
            receipt.body.view.validate(&query, &welcome)?;
            Ok(receipt.body.view)
        })
        .await
    }

    async fn exchange<T, F>(
        &self,
        socket: &Path,
        scope: Scope,
        send: impl FnOnce(Sender, Welcome) -> F,
    ) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        tokio::time::timeout(
            Duration::from_secs(SESSION_SECONDS),
            self.connect(socket, scope, send),
        )
        .await
        .map_err(|_| Error::OwnerUnavailable)?
    }

    async fn connect<T, F>(
        &self,
        socket: &Path,
        scope: Scope,
        send: impl FnOnce(Sender, Welcome) -> F,
    ) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        state::directory(socket.parent().ok_or(Error::UnsafeReaderState)?)?;
        let meta = socket
            .symlink_metadata()
            .map_err(|_| Error::OwnerUnavailable)?;
        if !meta.file_type().is_socket() || !state::private(&meta) || meta.nlink() != 1 {
            return Err(Error::UnsafeReaderState);
        }
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|_| Error::OwnerUnavailable)?;
        if !stream
            .peer_cred()
            .is_ok_and(|p| p.uid() == rustix::process::geteuid().as_raw())
        {
            return Err(Error::ReaderDenied);
        }
        let (mut sender, connection) = http1::Builder::new()
            .max_buf_size(16 * 1024)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|_| Error::OwnerUnavailable)?;
        // Drive the connection in this future. Cancellation never leaves a
        // detached task, a still-authorized session or a pending auto-retry.
        let exchange = async move {
            let hello = Hello::new(&self.grant, scope);
            let Response::Welcome(welcome) =
                post(&mut sender, Request::Hello(self.signed(hello.clone()))).await?
            else {
                return Err(Error::InvalidOwnerReply);
            };
            if !verify(self.profile(), &welcome) {
                return Err(Error::InvalidOwnerReply);
            }
            let check = || {
                welcome
                    .body
                    .validate(&hello, &self.grant, mycelium_api::now()?)
            };
            check()?;
            // Only disclose the command after authenticating the pinned owner.
            let value = send(sender, welcome.body.clone()).await?;
            check()?;
            Ok(value)
        };
        tokio::pin!(exchange);
        tokio::select! {
            reply = &mut exchange => reply,
            _ = connection => exchange.await,
        }
    }
}

async fn post(sender: &mut Sender, request: Request) -> Result<Response> {
    let path = match &request {
        Request::Hello(hello) if hello.body.required == Scope::Follows => {
            mycelium_api::follow::PATH
        }
        Request::Follow(_) => mycelium_api::follow::PATH,
        _ => PATH,
    };
    let bytes = serde_json::to_vec(&request).map_err(|_| Error::InvalidRequest)?;
    if bytes.len() > MAX_REQUEST {
        return Err(Error::InvalidRequest);
    }
    let req = hyper::Request::post(path)
        .header("host", "mycelium.local")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .map_err(|_| Error::InvalidRequest)?;
    let response = sender
        .send_request(req)
        .await
        .map_err(|_| Error::OwnerUnavailable)?;
    if response.status() != hyper::StatusCode::OK
        || response
            .headers()
            .get("content-type")
            .is_none_or(|value| value != "application/json")
    {
        return Err(Error::InvalidOwnerReply);
    }
    let bytes = Limited::new(response.into_body(), MAX_REPLY)
        .collect()
        .await
        .map_err(|_| Error::InvalidOwnerReply)?
        .to_bytes();
    match serde_json::from_slice(&bytes).map_err(|_| Error::InvalidOwnerReply)? {
        Response::Error(error) => Err(error),
        response => Ok(response),
    }
}
