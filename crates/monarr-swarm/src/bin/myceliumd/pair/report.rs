//! Mutual TLS for delivering an observation to an independently pinned peer.
//! The caller owns endpoint policy, timeouts, framing and report validation.
use super::{certificate, invalid, local, PinnedTls, TlsIdentity};
use rustls::server::ParsedCertificate;
use sha2::{Digest, Sha256};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::{io, net::SocketAddr, path::Path, sync::Arc};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

const ALPN: &[u8] = b"mycelium-observation/1";

pub(crate) struct Identity {
    tls: Arc<TlsIdentity>,
    pin: String,
    owner: [u8; 32],
}

impl Identity {
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        let mut identity = TlsIdentity::open(dir)?;
        // A report identity can serve more than one explicit witness pin.
        // Never share its key with a payload transport, even across restarts.
        let owner: [u8; 32] = Sha256::new()
            .chain_update(ALPN)
            .chain_update([0])
            .chain_update(&identity.cert)
            .finalize()
            .into();
        identity.bind(dir, &owner)?;
        let result = Self {
            pin: hex::encode(Sha256::digest(&identity.cert)),
            tls: Arc::new(identity),
            owner,
        };
        result.check_owner(dir)?;
        Ok(result)
    }

    // The exclusive lock follows the open file descriptor. A replacement
    // with even the same binding would allow another process to take over.
    pub(crate) fn check_owner(&self, dir: &Path) -> io::Result<()> {
        let file = local::private_file(&dir.join("pair.owner"), false)?;
        let current = file.metadata()?;
        let locked = self.tls.lock.metadata()?;
        if (current.dev(), current.ino()) != (locked.dev(), locked.ino()) || current.len() != 32 {
            return Err(invalid());
        }
        let mut bytes = [0; 32];
        file.read_exact_at(&mut bytes, 0)?;
        if self.owner != bytes {
            return Err(invalid());
        }
        Ok(())
    }

    pub(crate) fn pin(&self) -> &str {
        &self.pin
    }

    pub(crate) fn peer(&self, path: &Path) -> io::Result<Peer> {
        let pinned = certificate(path)?;
        // A reissued certificate for our own key is still a self-pair.
        let local = ParsedCertificate::try_from(&self.tls.cert).map_err(|_| invalid())?;
        let remote = ParsedCertificate::try_from(&pinned).map_err(|_| invalid())?;
        if local.subject_public_key_info() == remote.subject_public_key_info() {
            return Err(invalid());
        }
        Ok(Peer {
            _identity: self.tls.clone(),
            pin: hex::encode(Sha256::digest(&pinned)),
            tls: self.tls.transport(pinned, ALPN)?,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Peer {
    // Keep the exclusive lock for every clone and borrowed connection.
    _identity: Arc<TlsIdentity>,
    pin: String,
    tls: PinnedTls,
}

impl Peer {
    pub(crate) fn pin(&self) -> &str {
        &self.pin
    }

    pub(crate) fn same_key(&self, other: &Self) -> io::Result<bool> {
        let a = ParsedCertificate::try_from(&self.tls.pinned).map_err(|_| invalid())?;
        let b = ParsedCertificate::try_from(&other.tls.pinned).map_err(|_| invalid())?;
        Ok(a.subject_public_key_info() == b.subject_public_key_info())
    }

    pub(crate) async fn connect(
        &self,
        endpoint: SocketAddr,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Unpin + '_> {
        self.tls.connect(endpoint).await
    }

    pub(crate) async fn accept(
        &self,
        socket: TcpStream,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Unpin + '_> {
        self.tls.accept(socket).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pair::{
        initialize, local, read_secret, write_new, Journal, Options, ISOLATED, MEMBER, NAME,
    };
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use std::{fs, path::PathBuf, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn fresh(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        initialize(&dir).unwrap();
        dir
    }

    fn reissued(dir: &Path) -> PathBuf {
        let bytes = read_secret(&dir.join("tls.pk8")).unwrap();
        let key = rcgen::KeyPair::try_from(&PrivatePkcs8KeyDer::from(bytes.as_slice())).unwrap();
        let cert = rcgen::CertificateParams::new(vec![NAME.to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let path = dir.join("reissued.der");
        write_new(path.clone(), cert.der()).unwrap();
        path
    }

    #[tokio::test]
    async fn report_identity_excludes_self_and_payload_ownership_even_after_restart() {
        let root = tempfile::tempdir().unwrap();
        let a = fresh(root.path(), "a");
        let b = fresh(root.path(), "b");
        let report = Identity::open(&a).unwrap();
        let pin = report.pin().to_owned();
        assert_eq!(
            pin,
            hex::encode(Sha256::digest(fs::read(a.join("cert.der")).unwrap()))
        );
        assert!(report.peer(&a.join("cert.der")).is_err());
        assert!(report.peer(&reissued(&a)).is_err());
        let peer = report.peer(&b.join("cert.der")).unwrap();
        assert!(peer.same_key(&report.peer(&reissued(&b)).unwrap()).unwrap());
        drop(report);
        assert!(Identity::open(&a).is_err());
        drop(peer);
        assert_eq!(Identity::open(&a).unwrap().pin(), pin);

        let profile = root.path().join("profile");
        local::check_dir(&profile, local::uid().unwrap(), true).unwrap();
        let journal = Journal::open(&profile).unwrap();
        let payload = |dir: &Path, peer: &Path| Options {
            handoff: false,
            isolated_pair: true,
            tls_identity: Some(dir.to_owned()),
            tls_peer_cert: Some(peer.join("cert.der")),
            tls_peer: Some("127.0.0.1:1".parse().unwrap()),
            tls_listen: None,
        };
        assert!(payload(&a, &b).open(&journal, false).await.is_err());
        let (pair, _) = payload(&b, &a).open(&journal, false).await.unwrap();
        assert!(Identity::open(&b).is_err());
        drop(pair);
        assert!(Identity::open(&b).is_err());
        assert!(payload(&b, &a).open(&journal, false).await.is_ok());
    }

    // The TLS 1.3 client can finish before the server has examined its
    // certificate. Check the result at the endpoint enforcing each pin.
    async fn round(listener: &TcpListener, client: &Peer, server: &Peer) -> (bool, bool) {
        let dial = async {
            let mut stream = client.connect(listener.local_addr().unwrap()).await?;
            stream.write_all(b"x").await?;
            stream.flush().await
        };
        let receive = async {
            let (socket, _) = listener.accept().await?;
            let mut stream = server.accept(socket).await?;
            assert_eq!(stream.read_u8().await?, b'x');
            Ok::<_, io::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (out, incoming) = tokio::join!(dial, receive);
            (out.is_ok(), incoming.is_ok())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn reports_require_mutual_exact_leaf_and_dedicated_protocol_on_each_connection() {
        let root = tempfile::tempdir().unwrap();
        let a = fresh(root.path(), "witness");
        let b = fresh(root.path(), "collector");
        let c = fresh(root.path(), "unapproved");
        let witness = Identity::open(&a).unwrap();
        let collector = Identity::open(&b).unwrap();
        let client = witness.peer(&b.join("cert.der")).unwrap();
        let server = collector.peer(&a.join("cert.der")).unwrap();
        assert_eq!(client.pin(), collector.pin());
        assert_eq!(server.pin(), witness.pin());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(round(&listener, &client, &server).await, (true, true));

        let other = Identity::open(&c)
            .unwrap()
            .peer(&b.join("cert.der"))
            .unwrap();
        assert!(!round(&listener, &other, &server).await.1);
        let wrong_server = witness.peer(&reissued(&b)).unwrap();
        assert!(!round(&listener, &wrong_server, &server).await.0);
        let wrong_client = collector.peer(&reissued(&a)).unwrap();
        assert!(!round(&listener, &client, &wrong_client).await.1);
        for protocol in [MEMBER, ISOLATED] {
            let mut incompatible = client.clone();
            incompatible.tls = witness
                .tls
                .transport(client.tls.pinned.clone(), protocol)
                .unwrap();
            assert_eq!(
                round(&listener, &incompatible, &server).await,
                (false, false)
            );
        }
        assert_eq!(round(&listener, &client, &server).await, (true, true));
    }
}
