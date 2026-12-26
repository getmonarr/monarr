use crate::mse::{MseReadHalf, MseStream, MseWriteHalf, SplitStream};
use crate::swarm_noise::{SwarmNoiseReadHalf, SwarmNoiseStream, SwarmNoiseWriteHalf};
use crate::utp::{UtpReadHalf, UtpStream, UtpWriteHalf};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::tcp::{OwnedReadHalf as TcpOwnedReadHalf, OwnedWriteHalf as TcpOwnedWriteHalf};
use tokio::net::TcpStream;

pub enum RawPeerStream {
    Tcp(TcpStream),
    Utp(UtpStream),
}

pub enum RawPeerReadHalf {
    Tcp(TcpOwnedReadHalf),
    Utp(UtpReadHalf),
}

pub enum RawPeerWriteHalf {
    Tcp(TcpOwnedWriteHalf),
    Utp(UtpWriteHalf),
}

impl RawPeerStream {
    pub fn set_nodelay(&self, nodelay: bool) {
        if let Self::Tcp(s) = self {
            let _ = s.set_nodelay(nodelay);
        }
    }

    pub fn is_utp(&self) -> bool {
        matches!(self, Self::Utp(_))
    }

    /// Split into owned disjoint read/write halves without `BiLock`.
    pub fn into_split(self) -> (RawPeerReadHalf, RawPeerWriteHalf) {
        match self {
            Self::Tcp(s) => {
                let (r, w) = s.into_split();
                (RawPeerReadHalf::Tcp(r), RawPeerWriteHalf::Tcp(w))
            }
            Self::Utp(s) => {
                let (r, w) = s.into_split();
                (RawPeerReadHalf::Utp(r), RawPeerWriteHalf::Utp(w))
            }
        }
    }
}

impl SplitStream for RawPeerStream {
    type ReadHalf = RawPeerReadHalf;
    type WriteHalf = RawPeerWriteHalf;

    fn split_stream(self) -> (Self::ReadHalf, Self::WriteHalf) {
        self.into_split()
    }
}

impl AsyncRead for RawPeerReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Utp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RawPeerWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Utp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Utp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Utp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

impl AsyncRead for RawPeerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Utp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RawPeerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Utp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Utp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Utp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub enum PeerReadHalf {
    Plain(RawPeerReadHalf),
    Mse(Box<MseReadHalf<RawPeerReadHalf>>),
    SwarmNoise(Box<SwarmNoiseReadHalf<RawPeerReadHalf>>),
}

pub enum PeerWriteHalf {
    Plain(RawPeerWriteHalf),
    Mse(Box<MseWriteHalf<RawPeerWriteHalf>>),
    SwarmNoise(Box<SwarmNoiseWriteHalf<RawPeerWriteHalf>>),
}

impl AsyncRead for PeerReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Mse(s) => Pin::new(s).poll_read(cx, buf),
            Self::SwarmNoise(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PeerWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Mse(s) => Pin::new(s).poll_write(cx, buf),
            Self::SwarmNoise(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Mse(s) => Pin::new(s).poll_flush(cx),
            Self::SwarmNoise(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Mse(s) => Pin::new(s).poll_shutdown(cx),
            Self::SwarmNoise(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub enum PeerStream {
    Plain(RawPeerStream),
    Mse(Box<MseStream<RawPeerStream>>),
    SwarmNoise(Box<SwarmNoiseStream<RawPeerStream>>),
}

impl PeerStream {
    pub fn from_tcp(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        Self::Plain(RawPeerStream::Tcp(stream))
    }

    pub fn from_utp(stream: UtpStream) -> Self {
        Self::Plain(RawPeerStream::Utp(stream))
    }

    pub fn is_utp(&self) -> bool {
        match self {
            Self::Plain(raw) => raw.is_utp(),
            Self::Mse(mse) => mse.inner_ref().is_utp(),
            Self::SwarmNoise(sn) => sn.is_utp(),
        }
    }

    pub fn is_encrypted(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Mse(m) => m.is_encrypted(),
            Self::SwarmNoise(_) => true,
        }
    }

    /// Returns `true` iff this peer stream completed an authenticated `SwarmNoise` handshake.
    /// Extended Mycelium opcodes `0x80..=0x85` are allowed ONLY when this returns `true`.
    pub fn is_swarm_noise(&self) -> bool {
        matches!(self, Self::SwarmNoise(_))
    }

    /// Derive the connection label directly from `self`
    /// (`"BT"`, `"uTP"`, `"BT/PE"`, `"uTP/PE"`, `"SwarmNoise/TCP"`, `"SwarmNoise/uTP"`).
    pub fn transport_label(&self) -> &'static str {
        if self.is_swarm_noise() {
            if self.is_utp() {
                "SwarmNoise/uTP"
            } else {
                "SwarmNoise/TCP"
            }
        } else {
            match (self.is_utp(), self.is_encrypted()) {
                (false, false) => "BT",
                (true, false) => "uTP",
                (false, true) => "BT/PE",
                (true, true) => "uTP/PE",
            }
        }
    }

    pub fn connection_label(&self, is_utp: bool, is_encrypted: bool) -> &'static str {
        match (is_utp, is_encrypted) {
            (false, false) => "BT",
            (true, false) => "uTP",
            (false, true) => "BT/PE",
            (true, true) => "uTP/PE",
        }
    }

    /// Split into native disjoint `PeerReadHalf` and `PeerWriteHalf` (zero `BiLock` contention).
    pub fn into_split(self) -> (PeerReadHalf, PeerWriteHalf) {
        match self {
            Self::Plain(raw) => {
                let (r, w) = raw.into_split();
                (PeerReadHalf::Plain(r), PeerWriteHalf::Plain(w))
            }
            Self::Mse(mse) => {
                let (r, w) = (*mse).into_split();
                (
                    PeerReadHalf::Mse(Box::new(r)),
                    PeerWriteHalf::Mse(Box::new(w)),
                )
            }
            Self::SwarmNoise(sn) => {
                let (r, w) = (*sn).into_split();
                (
                    PeerReadHalf::SwarmNoise(Box::new(r)),
                    PeerWriteHalf::SwarmNoise(Box::new(w)),
                )
            }
        }
    }
}

impl AsyncRead for PeerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Mse(s) => Pin::new(s).poll_read(cx, buf),
            Self::SwarmNoise(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PeerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Mse(s) => Pin::new(s).poll_write(cx, buf),
            Self::SwarmNoise(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Mse(s) => Pin::new(s).poll_flush(cx),
            Self::SwarmNoise(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Mse(s) => Pin::new(s).poll_shutdown(cx),
            Self::SwarmNoise(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EncryptionMode;
    use crate::mse::{accept_inbound, compute_req2, connect_outbound};
    use crate::utp::UtpMux;
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    async fn assert_bidirectional_split(a: PeerStream, b: PeerStream) {
        let (mut ar, mut aw) = a.into_split();
        let (mut br, mut bw) = b.into_split();

        let p_ab: Vec<u8> = (0..16_384).map(|i| ((i * 5) % 251) as u8).collect();
        let p_ba: Vec<u8> = (0..16_384).map(|i| ((i * 11) % 251) as u8).collect();
        let exp_ab = p_ab.clone();
        let exp_ba = p_ba.clone();

        let t1 = tokio::spawn(async move {
            aw.write_all(&p_ab).await.unwrap();
            aw.flush().await.unwrap();
        });
        let t2 = tokio::spawn(async move {
            bw.write_all(&p_ba).await.unwrap();
            bw.flush().await.unwrap();
        });
        let t3 = tokio::spawn(async move {
            let mut buf = vec![0u8; exp_ba.len()];
            ar.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, exp_ba);
        });
        let t4 = tokio::spawn(async move {
            let mut buf = vec![0u8; exp_ab.len()];
            br.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, exp_ab);
        });

        t1.await.unwrap();
        t2.await.unwrap();
        t3.await.unwrap();
        t4.await.unwrap();
    }

    #[tokio::test]
    async fn peer_stream_native_split_and_transport_labels_across_all_four_variants() {
        let info_hash = [0x55u8; 20];
        let mut map = HashMap::new();
        map.insert(compute_req2(&info_hash), info_hash);

        // 1. Plain TCP ("BT")
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (c, s) = tokio::join!(TcpStream::connect(addr), l.accept());
        let a = PeerStream::from_tcp(c.unwrap());
        let b = PeerStream::from_tcp(s.unwrap().0);
        assert_eq!(a.transport_label(), "BT");
        assert_eq!(b.transport_label(), "BT");
        assert_bidirectional_split(a, b).await;

        // 2. MSE over TCP ("BT/PE")
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = l2.local_addr().unwrap();
        let map_c = map.clone();
        let srv_task = tokio::spawn(async move {
            let (mut sock, _) = l2.accept().await.unwrap();
            let mut prefix = [0u8; 20];
            sock.read_exact(&mut prefix).await.unwrap();
            let (mse, _) = accept_inbound(
                RawPeerStream::Tcp(sock),
                &prefix,
                &map_c,
                EncryptionMode::Require,
            )
            .await
            .unwrap();
            PeerStream::Mse(Box::new(mse))
        });
        let cli_sock = TcpStream::connect(addr2).await.unwrap();
        let cli_mse = connect_outbound(
            RawPeerStream::Tcp(cli_sock),
            info_hash,
            EncryptionMode::Require,
        )
        .await
        .unwrap();
        let a_mse = PeerStream::Mse(Box::new(cli_mse));
        let b_mse = srv_task.await.unwrap();
        assert_eq!(a_mse.transport_label(), "BT/PE");
        assert_eq!(b_mse.transport_label(), "BT/PE");
        assert_bidirectional_split(a_mse, b_mse).await;

        // 3. Plain uTP ("uTP") & 4. MSE over uTP ("uTP/PE")
        let cancel = CancellationToken::new();
        let (_srv_mux, mut accept_rx, srv_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 32, cancel.clone())
                .await
                .unwrap();
        let (cli_mux, _, _) = UtpMux::bind("127.0.0.1:0".parse().unwrap(), 32, cancel.clone())
            .await
            .unwrap();

        let cli_utp = cli_mux
            .connect(srv_addr, Duration::from_secs(2))
            .await
            .unwrap();
        let srv_utp = accept_rx.recv().await.unwrap();
        let a_utp = PeerStream::from_utp(cli_utp);
        let b_utp = PeerStream::from_utp(srv_utp);
        assert_eq!(a_utp.transport_label(), "uTP");
        assert_eq!(b_utp.transport_label(), "uTP");
        assert_bidirectional_split(a_utp, b_utp).await;

        let cli_utp2 = cli_mux
            .connect(srv_addr, Duration::from_secs(2))
            .await
            .unwrap();
        let mut srv_utp2 = accept_rx.recv().await.unwrap();
        let srv_utp_task = tokio::spawn(async move {
            let mut prefix = [0u8; 20];
            srv_utp2.read_exact(&mut prefix).await.unwrap();
            let (mse, _) = accept_inbound(
                RawPeerStream::Utp(srv_utp2),
                &prefix,
                &map,
                EncryptionMode::Require,
            )
            .await
            .unwrap();
            PeerStream::Mse(Box::new(mse))
        });
        let cli_utp_mse = connect_outbound(
            RawPeerStream::Utp(cli_utp2),
            info_hash,
            EncryptionMode::Require,
        )
        .await
        .unwrap();
        let a_utp_pe = PeerStream::Mse(Box::new(cli_utp_mse));
        let b_utp_pe = srv_utp_task.await.unwrap();
        assert_eq!(a_utp_pe.transport_label(), "uTP/PE");
        assert_eq!(b_utp_pe.transport_label(), "uTP/PE");
        assert_bidirectional_split(a_utp_pe, b_utp_pe).await;

        // 5. SwarmNoise over TCP ("SwarmNoise/TCP") & 6. SwarmNoise over uTP ("SwarmNoise/uTP")
        {
            use crate::swarm_noise::{
                accept_swarm_noise, connect_swarm_noise, StaticSwarmTrustVerifier,
                SwarmEpochPskSchedule, SwarmNoiseConfig, SWARM_NOISE_PROTOCOL_VERSION,
            };
            use chrono::{Duration as ChronoDuration, Utc};
            use monarr_swarm_crypto::certs::{
                StandingState, SwarmStandingLease, SwarmSupernodeCert,
            };
            use monarr_swarm_crypto::{generate_x25519_pubkey_b64, AlgId, SwarmSigningKey};

            fn test_uuid_v4<T: serde::de::DeserializeOwned>() -> T {
                use std::sync::atomic::{AtomicU64, Ordering};
                static SEQ: AtomicU64 = AtomicU64::new(100);
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let s = format!("\"00000000-0000-4000-8000-{n:012x}\"");
                serde_json::from_str(&s).expect("valid synthetic UUIDv4")
            }

            let now = Utc::now();
            let swarm_id = [0x31u8; 32];
            let day = now.timestamp().div_euclid(86_400) as u64;
            let mut sns = Vec::new();
            for i in 0..5u8 {
                let sk = SwarmSigningKey::generate().unwrap();
                let cert = SwarmSupernodeCert::new_uniform(
                    test_uuid_v4(),
                    sk.public_key_b64(),
                    generate_x25519_pubkey_b64().unwrap(),
                    hex::encode([i + 1; 32]),
                    10,
                    now - ChronoDuration::hours(1),
                );
                sns.push((sk, cert));
            }
            let mut trust =
                StaticSwarmTrustVerifier::new(sns.iter().map(|(_, c)| c.clone()).collect());
            let mk_cfg = |trust: &mut StaticSwarmTrustVerifier| {
                let id_str: String = test_uuid_v4();
                let key = SwarmSigningKey::generate().unwrap();
                let mut lease = SwarmStandingLease {
                    proto_epoch: 1,
                    alg: AlgId::Ed25519V1,
                    swarm_id_hex: hex::encode(swarm_id),
                    lease_id: test_uuid_v4(),
                    member_cert_id: serde_json::from_str(&format!("\"{id_str}\"")).unwrap(),
                    cluster_anchor_cert_id: sns[0].1.cert_id,
                    sponsor_cert_id: None,
                    standing_state: StandingState::Active,
                    issued_at: now - ChronoDuration::minutes(5),
                    expires_at: now + ChronoDuration::hours(5),
                    operational_epoch_day: day,
                    operational_epoch_rev: 0,
                    sealed_epoch_psk_b64: None,
                    witness_sigs: Vec::new(),
                };
                lease.sign_witnesses(&[&sns[1], &sns[2], &sns[3]]).unwrap();
                trust.bind_member(id_str.clone(), key.public_key_bytes());
                SwarmNoiseConfig {
                    swarm_id,
                    protocol_version: SWARM_NOISE_PROTOCOL_VERSION,
                    member_id: id_str,
                    node_key: key,
                    lease_token: lease.encode().unwrap(),
                    revocation_delta_seq: 1,
                    psk_schedule: SwarmEpochPskSchedule::new(day, [0x9Au8; 32], None),
                    sunset_policy: None,
                    handshake_timeout: Duration::from_secs(2),
                }
            };
            let cli_cfg = mk_cfg(&mut trust);
            let srv_cfg = mk_cfg(&mut trust);

            let l_sn = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a_sn = l_sn.local_addr().unwrap();
            let t_srv = trust.clone();
            let srv_c = srv_cfg.clone();
            let srv_task_sn = tokio::spawn(async move {
                let (sock, _) = l_sn.accept().await.unwrap();
                PeerStream::SwarmNoise(Box::new(
                    accept_swarm_noise(RawPeerStream::Tcp(sock), false, &srv_c, &t_srv, now)
                        .await
                        .unwrap(),
                ))
            });
            let c_sock = TcpStream::connect(a_sn).await.unwrap();
            let cli_sn = PeerStream::SwarmNoise(Box::new(
                connect_swarm_noise(RawPeerStream::Tcp(c_sock), false, &cli_cfg, &trust, now)
                    .await
                    .unwrap(),
            ));
            let srv_sn = srv_task_sn.await.unwrap();
            assert!(cli_sn.is_swarm_noise() && cli_sn.is_encrypted() && !cli_sn.is_utp());
            assert_eq!(cli_sn.transport_label(), "SwarmNoise/TCP");
            assert_eq!(srv_sn.transport_label(), "SwarmNoise/TCP");
            assert_bidirectional_split(cli_sn, srv_sn).await;

            let cli_utp3 = cli_mux
                .connect(srv_addr, Duration::from_secs(2))
                .await
                .unwrap();
            let srv_utp3 = accept_rx.recv().await.unwrap();
            let t_srv2 = trust.clone();
            let srv_utp_sn_task = tokio::spawn(async move {
                PeerStream::SwarmNoise(Box::new(
                    accept_swarm_noise(RawPeerStream::Utp(srv_utp3), true, &srv_cfg, &t_srv2, now)
                        .await
                        .unwrap(),
                ))
            });
            let cli_utp_sn = PeerStream::SwarmNoise(Box::new(
                connect_swarm_noise(RawPeerStream::Utp(cli_utp3), true, &cli_cfg, &trust, now)
                    .await
                    .unwrap(),
            ));
            let srv_utp_sn = srv_utp_sn_task.await.unwrap();
            assert!(
                cli_utp_sn.is_swarm_noise() && cli_utp_sn.is_encrypted() && cli_utp_sn.is_utp()
            );
            assert_eq!(cli_utp_sn.transport_label(), "SwarmNoise/uTP");
            assert_eq!(srv_utp_sn.transport_label(), "SwarmNoise/uTP");
            assert_bidirectional_split(cli_utp_sn, srv_utp_sn).await;
        }

        cancel.cancel();
    }
}
