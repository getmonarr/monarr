//! Optional host-specific TLS route for private mail servers when the public
//! hostname only serves HTTPS. The file comes from the deployment, never from
//! a mailbox setting or a certificate discovered on the target connection.
use super::{CertificateDer, MonarrError, Result, B64};
use base64::Engine as _;
use monarr_core::net::{is_link_local_or_metadata_ip, is_restricted_hostname, IpScopePolicy};
use std::net::IpAddr;

pub(super) struct Route {
    pub address: IpAddr,
    pub leaf: CertificateDer<'static>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Provisioned {
    host: String,
    address: IpAddr,
    certificate_der: String,
}

impl Provisioned {
    fn select(self, proto: &str, host: &str, port: u16, tls: bool) -> Result<Option<Route>> {
        let private = match self.address {
            IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
            IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
        };
        if !private
            || is_link_local_or_metadata_ip(self.address)
            || rustls::pki_types::DnsName::try_from(self.host.as_str()).is_err()
            || self.host.ends_with('.')
            || is_restricted_hostname(&self.host, IpScopePolicy::AllowPrivateButBlockMetadata)
        {
            return Err(MonarrError::Policy("invalid private mail route".into()));
        }
        if !host
            .trim()
            .trim_end_matches('.')
            .eq_ignore_ascii_case(&self.host)
        {
            return Ok(None);
        }
        if !tls || !matches!((proto, port), ("IMAP", 993) | ("SMTP", 587)) {
            return Err(MonarrError::Policy(
                "private mail route requires IMAPS on 993 or SMTP STARTTLS on 587".into(),
            ));
        }
        let cert = B64
            .decode(self.certificate_der)
            .map_err(|_| MonarrError::Policy("invalid private mail certificate encoding".into()))?;
        Ok(Some(Route {
            address: self.address,
            leaf: CertificateDer::from(cert),
        }))
    }
}

pub(super) async fn configured(
    proto: &str,
    host: &str,
    port: u16,
    tls: bool,
) -> Result<Option<Route>> {
    let Some(path) = std::env::var_os("MONARR_MAIL_ROUTE_FILE") else {
        return Ok(None);
    };
    // Read a single snapshot per connection so address and pin rotate together.
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| MonarrError::Policy("cannot read MONARR_MAIL_ROUTE_FILE".into()))?;
    let route: Provisioned = serde_json::from_slice(&bytes)
        .map_err(|_| MonarrError::Policy("malformed MONARR_MAIL_ROUTE_FILE".into()))?;
    route.select(proto, host, port, tls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::email::connect_tls;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use std::sync::Arc;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsAcceptor;

    fn provision(address: &str) -> Provisioned {
        Provisioned {
            host: "mail.test".into(),
            address: address.parse().unwrap(),
            certificate_der: B64.encode(b"fixture"),
        }
    }

    #[test]
    fn pin_is_host_specific_and_never_allows_plaintext_or_metadata() {
        let route = || provision("172.19.0.4");
        assert!(route()
            .select("IMAP", "MAIL.TEST.", 993, true)
            .unwrap()
            .is_some());
        assert!(route()
            .select("SMTP", "mail.test", 587, true)
            .unwrap()
            .is_some());
        assert!(route()
            .select("IMAP", "other.mail.test", 993, true)
            .unwrap()
            .is_none());
        assert!(route().select("IMAP", "mail.test", 993, false).is_err());
        assert!(route().select("SMTP", "mail.test", 587, false).is_err());
        assert!(route().select("IMAP", "mail.test", 143, true).is_err());
        for address in ["169.254.169.254", "::ffff:169.254.169.254", "8.8.8.8"] {
            assert!(provision(address)
                .select("IMAP", "mail.test", 993, true)
                .is_err());
        }
        let mut blocked = route();
        blocked.host = "metadata.google.internal".into();
        assert!(blocked
            .select("IMAP", "metadata.google.internal", 993, true)
            .is_err());
    }

    // Like the Usenet loopback TLS fixture, sign a short-lived test identity in
    // memory. Use a DNS SAN so the TCP address cannot double as a TLS identity.
    fn identity(key: &Ed25519KeyPair, serial: u8) -> CertificateDer<'static> {
        fn sequence(parts: &[&[u8]]) -> Vec<u8> {
            let data = parts.concat();
            let mut out = vec![0x30];
            if data.len() >= 128 {
                out.push(0x81);
            }
            out.push(u8::try_from(data.len()).unwrap());
            out.extend(data);
            out
        }
        let algorithm = b"\x30\x05\x06\x03\x2b\x65\x70";
        let name = b"\x30\x13\x31\x11\x30\x0f\x06\x03\x55\x04\x03\x0c\x08loopback";
        let validity = b"\x30\x1e\x17\x0d200101000000Z\x17\x0d491231235959Z";
        let spki = sequence(&[algorithm, b"\x03\x21\0", key.public_key().as_ref()]);
        let san = b"\xa3\x18\x30\x16\x30\x14\x06\x03\x55\x1d\x11\x04\x0d\x30\x0b\x82\x09mail.test";
        let tbs = sequence(&[
            &[0xa0, 3, 2, 1, 2, 2, 1, serial],
            algorithm,
            name,
            validity,
            name,
            &spki,
            san,
        ]);
        CertificateDer::from(sequence(&[
            &tbs,
            algorithm,
            b"\x03\x41\0",
            key.sign(&tbs).as_ref(),
        ]))
    }

    #[tokio::test]
    async fn private_tls_requires_the_exact_leaf_and_correct_dns_identity() {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let leaf = identity(&key, 1);
        let reissued = identity(&key, 2);
        // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
        #[allow(deprecated)]
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.clone()],
            PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()).into(),
        )
        .unwrap();
        let tls = TlsAcceptor::from(Arc::new(server));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok(mut s) = tls.accept(listener.accept().await.unwrap().0).await {
                    let mut bytes = [0; 16];
                    assert!(!matches!(s.read(&mut bytes).await, Ok(n) if n > 0));
                }
            }
        });
        for (host, pin, success) in [
            ("mail.test", Some(leaf.clone()), true),
            ("other.test", Some(leaf), false),
            ("mail.test", Some(reissued), false),
            ("mail.test", None, false),
        ] {
            let tcp = TcpStream::connect(address).await.unwrap();
            let result = connect_tls(host, tcp, pin).await;
            assert_eq!(result.is_ok(), success, "{result:?}");
        }
        peer.await.unwrap();
    }
}
