use super::*;
use rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig};
use serde_json::json;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

fn endpoint(name: &str, der: &[u8]) -> Value {
    json!({
        "id": Uuid::new_v4(),
        "url": format!("https://{name}/approve"),
        "token": Uuid::new_v4().simple().to_string(),
        "tls_root_der": STANDARD.encode(der),
    })
}

fn other() -> Value {
    let cert = rcgen::generate_simple_self_signed(vec!["other.invalid".into()]).unwrap();
    endpoint("other.invalid", cert.cert.der())
}

fn open(peers: &[Value]) -> Option<Collector> {
    Collector::open(&serde_json::to_vec(&json!({"witnesses":peers})).unwrap())
}

#[test]
fn disallow_reused_id_endpoint_tls_key_or_credential() {
    let a = other();
    let mut b = other();
    b["url"] = json!("https://second.invalid/approve");
    let collector = open(&[a.clone(), b.clone()]).unwrap();
    assert!(collector.separate_from(&"x".repeat(34)));
    assert!(!collector.separate_from(a["token"].as_str().unwrap()));
    assert!(open(std::slice::from_ref(&a)).is_none());
    for field in ["id", "url", "tls_root_der", "token"] {
        let mut duplicate = b.clone();
        duplicate[field] = a[field].clone();
        assert!(open(&[a.clone(), duplicate]).is_none(), "{field}");
    }
    b["url"] = json!("https://Other.invalid.:443/approve");
    assert!(open(&[a, b]).is_none());

    let key = rcgen::KeyPair::generate().unwrap();
    let endpoint_with_key = |name: &str| {
        let cert = rcgen::CertificateParams::new(vec![name.to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        endpoint(name, cert.der())
    };
    assert!(open(&[
        endpoint_with_key("a.invalid"),
        endpoint_with_key("b.invalid")
    ])
    .is_none());
}

#[test]
fn fail_closed_on_ambiguous_routes_tokens_and_missing_pins() {
    let a = other();
    let mut b = other();
    for url in [
        "http://b.invalid/approve",
        "https://a@b.invalid/approve",
        "https://@b.invalid/approve",
        "https://b.invalid/renew",
        "https://b.invalid/path/../approve",
        "https://b.invalid/approve?x",
        "https://b.invalid/approve#section",
        "https://b.invalid:0/approve",
    ] {
        b["url"] = json!(url);
        assert!(open(&[a.clone(), b.clone()]).is_none(), "{url}");
    }
    b["url"] = json!("https://second.invalid/approve");
    for prefix in ["cap1.", "svch1.", "scap1.", " "] {
        b["token"] = json!(format!("{prefix}{}", "z".repeat(40)));
        assert!(open(&[a.clone(), b.clone()]).is_none());
    }
    b["token"] = json!("t".repeat(31));
    assert!(open(&[a.clone(), b.clone()]).is_none());
    b["token"] = json!("t".repeat(32));
    b["tls_root_der"] = json!(STANDARD.encode(b"no certificate"));
    assert!(open(&[a, b]).is_none());
}

fn proposal() -> Value {
    json!({"request":{"signature":"fixture","payload":{}}, "lease_id":Uuid::new_v4(), "issued_at":0})
}

#[test]
fn reject_unexpected_fields_and_oversized_proposals() {
    let mut p = proposal();
    assert_eq!(proposal_bytes(&p).unwrap(), p.to_string());
    p["epoch_psk"] = json!("never sent");
    assert!(proposal_bytes(&p).is_none());
    let mut p = proposal();
    p["request"]["policy"] = json!({});
    assert!(proposal_bytes(&p).is_none());
    let mut p = proposal();
    p["request"]["signature"] = json!("X".repeat(LIMIT));
    assert!(proposal_bytes(&p).is_none());
}

// Real TLS over loopback. No test roots are added to the process or OS.
async fn roundtrip(response: &str, correct_pin: bool) -> Option<Value> {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let mut a = endpoint(&tcp.local_addr().unwrap().to_string(), tls.cert.der());
    if !correct_pin {
        a["tls_root_der"] = other()["tls_root_der"].clone();
    }
    let client = open(&[a.clone(), other()]).unwrap();
    #[allow(deprecated)]
    let server =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![tls.cert.der().clone()],
                PrivatePkcs8KeyDer::from(tls.signing_key.serialize_der()).into(),
            )
            .unwrap();
    let body = proposal_bytes(&proposal()).unwrap();
    let serve = async {
        let io = tcp.accept().await.unwrap().0;
        let stream = TlsAcceptor::from(Arc::new(server)).accept(io).await;
        if !correct_pin {
            assert!(stream.is_err());
            return;
        }
        let mut stream = stream.unwrap();
        let mut wire = vec![];
        while !wire.ends_with(&body) {
            let mut chunk = [0; 1024];
            let n = stream.read(&mut chunk).await.unwrap();
            assert_ne!(n, 0);
            wire.extend_from_slice(&chunk[..n]);
            assert!(wire.len() <= LIMIT);
        }
        let request = std::str::from_utf8(&wire).unwrap();
        assert!(request.starts_with("POST /approve HTTP/1.1\r\n"));
        assert!(request.contains(&format!(
            "authorization: Bearer {}\r\n",
            a["token"].as_str().unwrap()
        )));
        assert!(request.ends_with(&format!("\r\n\r\n{}", std::str::from_utf8(&body).unwrap())));
        stream.write_all(response.as_bytes()).await.unwrap();
    };
    let (_, reply) = tokio::join!(serve, reply(client.0[0].request(body.clone())));
    reply
}

#[tokio::test]
async fn pinned_tls_and_bounded_json_reply() {
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n";
    let valid = format!("{ok}Content-Length: 2\r\n\r\n{{}}");
    assert_eq!(roundtrip(&valid, true).await, Some(json!({})));
    assert!(roundtrip(&valid, false).await.is_none());
    let encoded = format!("{ok}Content-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{{}}");
    assert!(roundtrip(&encoded, true).await.is_none());
    // Valid JSON including trailing whitespace. Only the running byte cap
    // catches this response without a declared Content-Length.
    let chunked = format!(
        "{ok}Transfer-Encoding: chunked\r\n\r\n2\r\n{{}}\r\n2000\r\n{}\r\n0\r\n\r\n",
        " ".repeat(LIMIT)
    );
    assert!(roundtrip(&chunked, true).await.is_none());
}
