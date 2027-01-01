//! Private loopback CAPMail provider for the synthetic member-pair rehearsal.
//! Keep only counters. Never echo mailbox selectors or credentials.
#[cfg(not(test))]
compile_error!("the synthetic mailbox provider belongs in the test binary only");

mod standalone;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;

const DOMAIN: &str = "mail.example.test";
const BOXES: [&str; 3] = [
    "member0@mail.example.test",
    "member1@mail.example.test",
    "member2@mail.example.test",
];
const TOKENS: [&str; 3] = [
    "Bearer mbx_lab_only_member_0_private_synthetic_00000000001",
    "Bearer mbx_lab_only_member_1_private_synthetic_00000000001",
    "Bearer mbx_lab_only_member_2_private_synthetic_00000000001",
];
const DOMAIN_TOKEN: &str = "Bearer mbx_lab_only_domain_private_synthetic_00000000001";

pub(crate) fn matches_member(index: usize, server: &str, mailbox: &str, bearer: &str) -> bool {
    server == "https://mail.example.test"
        && BOXES.get(index).copied() == Some(mailbox)
        && TOKENS
            .get(index)
            .and_then(|token| token.strip_prefix("Bearer "))
            == Some(bearer)
}

pub(crate) fn synthetic_member(index: usize) -> (&'static str, &'static str) {
    (BOXES[index], TOKENS[index].strip_prefix("Bearer ").unwrap())
}

#[derive(Default, Serialize)]
struct Counts {
    discovered: u32,
    successful: u32,
    implicit: Vec<u32>,
    explicit: Vec<u32>,
    denied: u32,
    revoked: u32,
    wrong_selector: u32,
    domain_denied: u32,
    unexpected: u32,
}

struct Provider {
    key: String,
    revoked: Vec<bool>,
    counts: Counts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rpc {
    jsonrpc: String,
    method: String,
    id: Uuid,
    params: Tool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    name: String,
    arguments: BTreeMap<String, String>,
}

impl Provider {
    fn unexpected(&mut self) -> Response {
        self.counts.unexpected += 1;
        StatusCode::BAD_REQUEST.into_response()
    }

    fn deny(&mut self, id: Uuid, code: i32) -> Response {
        self.counts.denied += 1;
        Json(json!({"jsonrpc":"2.0","id":id,
            "error":{"code":code,"message":"invalid mailbox selection"}}))
        .into_response()
    }

    fn request(&mut self, method: Method, uri: Uri, headers: HeaderMap, bytes: Bytes) -> Response {
        if headers.get(header::HOST).is_none_or(|v| v != DOMAIN)
            || uri.query().is_some()
            || headers.contains_key(header::COOKIE)
        {
            return self.unexpected();
        }
        if method == Method::GET && uri.path() == "/.well-known/capmail.json" {
            if headers.contains_key(header::AUTHORIZATION) || !bytes.is_empty() {
                return self.unexpected();
            }
            self.counts.discovered += 1;
            return (
                [("x-capmail-epoch", "1")],
                Json(json!({
                    "protocol":"capmail","protocol_epoch":1,
                    "domain":DOMAIN,"identity_public_key":self.key
                })),
            )
                .into_response();
        }
        if method != Method::POST
            || uri.path() != "/mcp"
            || headers.get_all(header::AUTHORIZATION).iter().count() != 1
            || headers
                .get(header::CONTENT_TYPE)
                .is_none_or(|v| v != "application/json")
            || headers
                .get(header::ACCEPT)
                .is_none_or(|v| v != "application/json")
        {
            return self.unexpected();
        }
        let Ok(call) = serde_json::from_slice::<Rpc>(&bytes) else {
            return self.unexpected();
        };
        let args = call.params.arguments;
        if call.jsonrpc != "2.0"
            || call.method != "tools/call"
            || call.params.name != "list_folders"
            || args.keys().any(|key| key != "mailbox")
        {
            return self.unexpected();
        }
        let selected = match args.get("mailbox") {
            None => None,
            Some(address) => match BOXES[..self.revoked.len()]
                .iter()
                .position(|v| *v == address)
            {
                Some(i) => Some(i),
                None => return self.unexpected(),
            },
        };
        let token = &headers[header::AUTHORIZATION];
        let index = if token == DOMAIN_TOKEN {
            let Some(i) = selected else {
                self.counts.domain_denied += 1;
                return self.deny(call.id, -32602);
            };
            i
        } else if let Some(i) = TOKENS[..self.revoked.len()]
            .iter()
            .position(|value| token == *value)
        {
            if self.revoked[i] {
                self.counts.revoked += 1;
                return self.deny(call.id, -32003);
            }
            if selected.is_some_and(|target| target != i) {
                self.counts.wrong_selector += 1;
                return self.deny(call.id, -32003);
            }
            i
        } else {
            return self.unexpected();
        };
        self.counts.successful += 1;
        if selected.is_some() {
            self.counts.explicit[index] += 1;
        } else {
            self.counts.implicit[index] += 1;
        }
        let payload = json!({"folders":[{
            "name":"INBOX","role":"inbox","uidvalidity":123,"uidnext":1,
            "highest_modseq":1,"total_messages":0,"unread_messages":0
        }]});
        Json(json!({"jsonrpc":"2.0","id":call.id,"result":{
            "content":[{"type":"text","text":payload.to_string()}],
            "structuredContent":payload
        }}))
        .into_response()
    }
}

type Shared = Arc<Mutex<Provider>>;

async fn handle(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.lock().unwrap().request(method, uri, headers, body)
}

struct Listener(TcpListener, TlsAcceptor);

impl axum::serve::Listener for Listener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = SocketAddr;

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (socket, addr) = self.0.accept().await.unwrap();
            if let Ok(Ok(stream)) = timeout(Duration::from_secs(2), self.1.accept(socket)).await {
                if addr.ip().is_loopback() && stream.get_ref().1.server_name() == Some(DOMAIN) {
                    return (stream, addr);
                }
            }
        }
    }
}

pub struct MailLab {
    state: Shared,
    addr: SocketAddr,
    root_der: Vec<u8>,
    task: JoinHandle<()>,
}

impl MailLab {
    pub async fn start(server_key: String) -> Self {
        Self::with_members(server_key, 2).await
    }

    pub async fn start_handoff(server_key: String) -> Self {
        Self::with_members(server_key, BOXES.len()).await
    }

    async fn with_members(server_key: String, members: usize) -> Self {
        assert!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref() == Ok("1"));
        assert!(monarr_swarm_crypto::decode_ed25519_pubkey_b64(&server_key).is_ok());
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![DOMAIN.to_owned()]).unwrap();
        let root_der = cert.der().to_vec();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der());
        #[allow(deprecated)]
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key.into())
        .unwrap();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let state = Arc::new(Mutex::new(Provider {
            key: server_key,
            revoked: vec![false; members],
            counts: Counts {
                implicit: vec![0; members],
                explicit: vec![0; members],
                ..Default::default()
            },
        }));
        let router = Router::new()
            .fallback(handle)
            .layer(DefaultBodyLimit::max(4096))
            .with_state(state.clone());
        let listener = Listener(tcp, TlsAcceptor::from(Arc::new(tls)));
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            state,
            addr,
            root_der,
            task,
        }
    }

    pub fn builder(&self) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            // The caller asserts this exact origin before invoking the verifier.
            // No other hostname or redirect is used by the verifier.
            .resolve(DOMAIN, self.addr)
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_der(&self.root_der).unwrap())
    }

    pub fn revoke(&self, index: usize, denied: bool) {
        self.state.lock().unwrap().revoked[index] = denied;
    }

    pub fn report(&self) -> Value {
        serde_json::to_value(&self.state.lock().unwrap().counts).unwrap()
    }
}

impl Drop for MailLab {
    fn drop(&mut self) {
        self.task.abort();
    }
}
