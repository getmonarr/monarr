//! Optional operator-provisioned CAPMail tunnel. Only the local trust file
//! may configure it. Keep the signed HTTPS origin, SNI and discovery key,
//! and use this profile's single TLS anchor without platform root fallback.
use super::*;
use monarr_swarm::capmail_bridge::verify_mailbox_access_with_builder;
use std::net::{Ipv4Addr, SocketAddr};

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Gateway {
    hostname: String,
    port: u16,
    tls_root_der: String,
}

// Absence selects normal public routing. Null, positional fields and partial
// settings must fail before any request, never switch to a different route.
pub(super) fn read<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Gateway>, D::Error> {
    struct Named;
    impl<'de> serde::de::Visitor<'de> for Named {
        type Value = Gateway;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a named CAPMail local gateway")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            map: A,
        ) -> std::result::Result<Gateway, A::Error> {
            Gateway::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Named).map(Some)
}

impl Gateway {
    pub(super) fn validate(&self, server: &str) -> Result<()> {
        let url = url::Url::parse(server).map_err(|_| INVALID)?;
        if self.port == 0
            || self.hostname.is_empty()
            || url.scheme() != "https"
            || url.domain() != Some(self.hostname.as_str())
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || server.trim() != server
            || server.contains(['@', '\\'])
            || self.tls_root_der.len() > 8192
        {
            return Err(INVALID);
        }
        let bytes = STANDARD.decode(&self.tls_root_der).map_err(|_| INVALID)?;
        rustls::RootCertStore::empty()
            .add(bytes.into())
            .map_err(|_| INVALID)?;
        Ok(())
    }

    pub(super) async fn probe(&self, trust: &Trust, bearer: &SecretString) -> Result<()> {
        self.validate(&trust.server)?;
        let der = STANDARD.decode(&self.tls_root_der).map_err(|_| INVALID)?;
        let root = reqwest::Certificate::from_der(&der).map_err(|_| INVALID)?;
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let builder = reqwest::Client::builder()
            .resolve(&self.hostname, local)
            .tls_built_in_root_certs(false)
            .add_root_certificate(root);
        verify_mailbox_access_with_builder(
            &trust.server,
            &trust.server_key,
            &trust.mailbox,
            bearer,
            builder,
        )
        .await
        .map_err(|_| "capmail_access_denied")
    }
}

impl Trust {
    // A changed login or local trust decision must break continuity even
    // when it coincides with a valid new lease on the same pair.
    pub(super) fn mail_pin(&self, bearer: &SecretString) -> Result<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        hash.update(b"monarr.mycelium.mail-trust.v1");
        hash.update(&serde_json::to_vec(self).map_err(|_| INVALID)?);
        hash.update(blake3::hash(bearer.expose_secret().as_bytes()).as_bytes());
        Ok(hash.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn trust() -> Value {
        let tls = rcgen::generate_simple_self_signed(vec!["mail.example.test".to_owned()]).unwrap();
        json!({
            "server":"https://mail.example.test", "mailbox":"member0@mail.example.test",
            "issuer_key":"issuer", "swarm_id":"swarm", "server_key":"key",
            "local_gateway":{"hostname":"mail.example.test", "port":4433,
                             "tls_root_der":STANDARD.encode(tls.cert.der())}
        })
    }

    #[test]
    fn only_a_named_local_gateway_with_a_trust_anchor_is_accepted() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("capmail-trust.json");
        let read = |raw: &str| {
            std::fs::write(&path, raw).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            Trust::read(folder.path())
        };
        let original = trust();
        let parsed = read(&original.to_string()).unwrap();
        let mut normal = original.clone();
        normal.as_object_mut().unwrap().remove("local_gateway");
        let public = read(&normal.to_string()).unwrap();
        assert_eq!(serde_json::to_value(&public).unwrap(), normal);
        let token = SecretString::new("mbx_a");
        let pin = parsed.mail_pin(&token).unwrap();
        assert_ne!(pin, public.mail_pin(&token).unwrap());
        assert_ne!(pin, parsed.mail_pin(&SecretString::new("mbx_b")).unwrap());
        let mut other = original.clone();
        other["local_gateway"]["port"] = json!(4434);
        assert_ne!(
            pin,
            read(&other.to_string()).unwrap().mail_pin(&token).unwrap()
        );
        let array = json!([
            "mail.example.test",
            4433,
            original["local_gateway"]["tls_root_der"]
        ]);
        for bad in [Value::Null, array, json!({})] {
            let mut input = original.clone();
            input["local_gateway"] = bad;
            assert!(read(&input.to_string()).is_err());
        }
        for (field, bad) in [
            ("hostname", json!("another.example.test")),
            ("port", json!(0)),
            ("port", json!(65536)),
            ("port", json!("4433")),
            ("address", json!("192.0.2.1:4433")),
            ("tls_root_der", json!("dGVzdA==")),
            ("tls_root_der", json!("%%%")),
        ] {
            let mut input = original.clone();
            input["local_gateway"][field] = bad;
            assert!(read(&input.to_string()).is_err());
        }
        let duplicate = original
            .to_string()
            .replace("\"port\":4433", "\"port\":4433,\"port\":4433");
        assert!(read(&duplicate).is_err());
        for server in [
            "http://mail.example.test",
            "https://mail.example.test:8443",
            "https://a@mail.example.test",
            "https://mail.example.test/?q",
            "https://mail.example.test/#x",
            "https://127.0.0.1",
        ] {
            let mut input = original.clone();
            input["server"] = json!(server);
            assert!(read(&input.to_string()).is_err());
        }
    }
}
