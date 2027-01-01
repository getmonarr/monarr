//! A single authorized witness exchange on a managed seed. Never dispatch a
//! general transport frame, even for an otherwise trusted swarm member.
use super::timing::GuardedWriter;
use super::*;
use crate::rewards::assignment::{verify_job, Job};
use monarr_swarm_crypto::certs::SwarmStandingLease;
use std::future::Future;
use std::io;

// Restrict the Noise handshake itself. Another registered member must not
// receive the responder's identity or lease on this one-use connection.
struct Observer<'a> {
    trust: &'a DynamicTrustVerifier,
    member: &'a str,
    lease: &'a str,
    seq: u64,
    key: [u8; 32],
}

impl SwarmTrustVerifier for Observer<'_> {
    fn required_operational_epoch(&self) -> Option<(u64, u32)> {
        self.trust.required_operational_epoch()
    }

    fn required_lease_start(&self) -> Option<chrono::DateTime<Utc>> {
        self.trust.required_lease_start()
    }

    fn active_supernodes(&self) -> &[SwarmSupernodeCert] {
        self.trust.active_supernodes()
    }

    fn expected_node_pubkey(&self, member: &str) -> Option<[u8; 32]> {
        self.trust
            .expected_node_pubkey(member)
            .filter(|key| member == self.member && key == &self.key)
    }

    fn check_revocation(&self, member: &str, lease: &str, seq: u64) -> PeerRevocationState {
        if member != self.member || lease != self.lease || seq != self.seq {
            return PeerRevocationState::Revoked;
        }
        self.trust.check_revocation(member, lease, seq)
    }
}

// Limit input before allocation. Neither of these frames carries payloads.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    PosWake {
        challenge_id: String,
        info_hash_v1: String,
        witness_id: String,
    },
    PosChallenge {
        challenge_id: String,
        info_hash_v1: String,
        witness_id: String,
        piece_indices: Vec<u32>,
        nonce_hex: String,
        deadline_ms: u64,
    },
}

impl Request {
    async fn read(
        reader: &mut (impl AsyncRead + Unpin),
        wait: Duration,
    ) -> Result<(Self, Instant)> {
        tokio::time::timeout(wait, async {
            let len = reader.read_u32().await? as usize;
            if !(2..=1024).contains(&len) || reader.read_u8().await? != FRAME_TAG_JSON {
                return Err(held());
            }
            let mut body = vec![0; len - 1];
            reader.read_exact(&mut body).await?;
            let received = Instant::now();
            let request = serde_json::from_slice(&body).map_err(|_| held())?;
            Ok((request, received))
        })
        .await
        .map_err(|_| held())?
    }

    fn wake(self, hash: &str, witness: &str) -> Result<String> {
        let Self::PosWake {
            challenge_id,
            info_hash_v1,
            witness_id,
        } = self
        else {
            return Err(held());
        };
        if info_hash_v1 != hash
            || witness_id != witness
            || !Uuid::parse_str(&challenge_id).is_ok_and(|u| {
                u.get_version() == Some(uuid::Version::Random) && u.to_string() == challenge_id
            })
        {
            return Err(held());
        }
        Ok(challenge_id)
    }

    fn challenge(
        self,
        id: &str,
        hash: &str,
        witness: &str,
        deadline: u64,
        span: layout::Span,
    ) -> Result<(Vec<u32>, String)> {
        let Self::PosChallenge {
            challenge_id,
            info_hash_v1,
            witness_id,
            piece_indices,
            nonce_hex,
            deadline_ms,
        } = self
        else {
            return Err(held());
        };
        if challenge_id != id
            || info_hash_v1 != hash
            || witness_id != witness
            || deadline_ms != deadline
            || validate_hex64(&nonce_hex, "nonce")? != nonce_hex
            || piece_indices.len() != POS_BURST_BLOCK_COUNT
            || piece_indices.iter().collect::<BTreeSet<_>>().len() != POS_BURST_BLOCK_COUNT
            || piece_indices
                .iter()
                .any(|i| !(span.first..span.end).contains(i))
        {
            return Err(held());
        }
        Ok((piece_indices, nonce_hex))
    }
}

// Never restart a phase timer after a peer, authority or storage wait. The
// monotonic deadline cannot be extended by a wall clock correction.
#[derive(Clone, Copy)]
struct Deadline<'a> {
    at: Instant,
    expires: chrono::DateTime<Utc>,
    retired: &'a CancellationToken,
}

impl Deadline<'_> {
    fn phase(self, start: Instant, budget_ms: u64) -> Self {
        Self {
            at: self.at.min(start + Duration::from_millis(budget_ms)),
            ..self
        }
    }

    fn check(self) -> io::Result<()> {
        self.check_at(Instant::now())
    }

    fn check_at(self, now: Instant) -> io::Result<()> {
        if now >= self.at || self.retired.is_cancelled() || Utc::now() >= self.expires {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    async fn run<T>(self, work: impl Future<Output = Result<T>>) -> Result<T> {
        // A ready future may win a timeout poll even after the timer expired.
        // Check before resuming and after synchronous work such as signing.
        let mut work = std::pin::pin!(work);
        let guarded = std::future::poll_fn(|cx| {
            self.check()?;
            let result = work.as_mut().poll(cx);
            self.check()?;
            result
        });
        tokio::time::timeout_at(self.at.into(), guarded)
            .await
            .map_err(|_| held())?
    }
}

pub(super) async fn answer<F: std::future::Future<Output = bool> + Send>(
    transport: &SwarmPeerTransport,
    tcp: TcpStream,
    metainfo: &[u8],
    job: &Job,
    authorized: &(impl Fn() -> F + Send + Sync),
) -> Result<()> {
    let a = &job.payload;
    let m = &a.target;
    if transport.broker.is_none() || !authorized().await {
        return Err(held());
    }
    let _slot = transport.conn_slots.try_acquire().map_err(|_| held())?;
    transport.refresh_revocations().await?;
    let creds = transport.for_handshake()?;
    let identity = &creds.identity;
    verify_job(
        job,
        &identity.swarm_id_hex(),
        &m.issuer_key,
        Utc::now().timestamp(),
    )
    .map_err(|_| held())?;
    let lease = SwarmStandingLease::decode(&identity.standing_lease_b64).map_err(|_| held())?;
    let anchor = lease.cluster_anchor_cert_id.to_string();
    let sponsor = lease.sponsor_cert_id.map(|id| id.to_string());
    if creds.trust.required_operational_epoch().is_none()
        || identity.member_id != m.member_id
        || identity.local_signer.public_key_b64() != m.member_key
        || lease.lease_id.to_string() != m.lease_id
        || identity.revocation_delta_seq != a.revocation_delta_seq
        || !creds.independent_witness(&a.observer_id, &a.observer_lease_id)
        || a.metainfo_sha256 != hex::encode(Sha256::digest(metainfo))
    {
        return Err(held());
    }
    let meta = validate_swarm_metainfo(metainfo, &transport.bt_cfg)?;
    let span = a.probe().validate(&meta)?;
    let hash = &meta.info_hash_v1_hex;
    let witness_key = decode_ed25519_pubkey_b64(&a.witness_key).map_err(|_| held())?;
    let witness_id = hex::encode(&Sha256::digest(witness_key)[..16]);
    let observer = Observer {
        trust: &creds.trust,
        member: &a.observer_id,
        lease: &a.observer_lease_id,
        seq: a.revocation_delta_seq,
        key: decode_ed25519_pubkey_b64(&a.observer_key).map_err(|_| held())?,
    };
    let (state, generation, managed) = transport.transfer_gate(hash).await?;
    let binding = managed.ok_or_else(held)?;
    if state != "seeding" {
        return Err(held());
    }
    let dir = transport.paths.torrents_dir();
    let ih = hash.clone();
    let stored =
        tokio::task::spawn_blocking(move || crate::backend::files::read_torrent(&dir, &ih))
            .await
            .map_err(|_| held())??;
    if stored != metainfo {
        return Err(held());
    }
    drop(stored);

    // A compatible lease refresh may keep general sessions alive. This job
    // names one exact grant, so even a successful renewal ends its session.
    let current = async |peer: Option<&VerifiedSwarmPeer>| -> Result<()> {
        transport.refresh_revocations().await?;
        let (state, active, stored) = transport.transfer_gate(hash).await?;
        if state != "seeding"
            || active != generation
            || stored.as_ref() != Some(&binding)
            || observer.expected_node_pubkey(&a.observer_id).is_none()
            || observer.check_revocation(
                &a.observer_id,
                &a.observer_lease_id,
                a.revocation_delta_seq,
            ) != PeerRevocationState::NotRevoked
            || !authorized().await
            || !(a.issued_at..a.expires_at).contains(&Utc::now().timestamp())
            || !Arc::ptr_eq(&creds, &transport.for_handshake()?)
        {
            return Err(held());
        }
        creds.check_reward_roles(
            &a.probe(),
            &a.observer_id,
            &a.observer_key,
            Some((&anchor, sponsor.as_deref())),
        )?;
        if let Some(peer) = peer {
            creds.check_peer(peer)?;
            if peer.standing != PeerStandingAccess::Full
                || peer.used_prev_psk
                || peer.lease_expires_at <= Utc::now()
                || peer.protocol_version != SWARM_NOISE_PROTOCOL_VERSION
                || peer.member_id != a.observer_id
                || peer.lease_id != a.observer_lease_id
                || peer.node_pubkey != observer.key
                || peer.revocation_delta_seq != a.revocation_delta_seq
                || peer.cluster_anchor_cert_id == m.member_id
                || peer.sponsor_cert_id.as_ref() == Some(&m.member_id)
                || !identity
                    .witness_roster
                    .iter()
                    .any(|sn| sn.cert_id.to_string() == peer.cluster_anchor_cert_id)
            {
                return Err(held());
            }
        }
        Ok(())
    };
    current(None).await?;
    let mut cfg = identity.to_noise_config();
    cfg.psk_schedule = SwarmEpochPskSchedule::new(identity.epoch_day, identity.epoch_psk, None);
    let expires = chrono::DateTime::from_timestamp(a.expires_at, 0).ok_or_else(held)?;
    let start = Instant::now();
    let remaining = (expires - Utc::now()).to_std().map_err(|_| held())?;
    let job_end = Deadline {
        at: start.checked_add(remaining).ok_or_else(held)?,
        expires,
        retired: &creds.retired,
    };
    let exchange = async {
        let mut stream = accept_swarm_noise(tcp, false, &cfg, &observer, Utc::now()).await?;
        let _guard = transport.track_peer();
        let peer = stream.peer_info().clone();
        current(Some(&peer)).await?;
        let can_send = |phase: Deadline<'_>| {
            transport
                .check_rescue_access(&creds, &peer)
                .map_err(|_| io::ErrorKind::PermissionDenied)?;
            phase.check()
        };
        let session = Deadline {
            expires: expires.min(peer.lease_expires_at),
            ..job_end
        };
        let (request, wake) = Request::read(&mut stream, transport.frame_io_timeout).await?;
        let wake_end = session.phase(wake, POS_WAKE_BUDGET_MS);
        let (id, wake_ms, challenge, burst) = wake_end
            .run(async {
                let id = request.wake(hash, &witness_id)?;
                current(Some(&peer)).await?;
                transport
                    .check_managed(&binding, &meta, &generation)
                    .await?;
                current(Some(&peer)).await?;
                let wake_ms = wake.elapsed().as_millis() as u64;
                write_transport_frame_bounded(
                    &mut GuardedWriter {
                        inner: &mut stream,
                        check: || can_send(wake_end),
                    },
                    &TransportFrame::PosReady {
                        challenge_id: id.clone(),
                        wake_ms,
                    },
                    transport.frame_io_timeout,
                    Some(&creds.retired),
                )
                .await?;
                // The original wake also bounds the wait for the challenge.
                let (challenge, burst) =
                    Request::read(&mut stream, transport.frame_io_timeout).await?;
                Ok((id, wake_ms, challenge, burst))
            })
            .await?;
        let burst_end = session.phase(burst, a.deadline_ms);
        burst_end
            .run(async {
                let (indices, nonce) =
                    challenge.challenge(&id, hash, &witness_id, a.deadline_ms, span)?;
                current(Some(&peer)).await?;
                let (digests, proofs) = transport
                    .managed_proof(&binding, &meta, &generation, &indices)
                    .await?;
                current(Some(&peer)).await?;
                burst_end.check()?;
                let burst_ms = burst.elapsed().as_millis() as u64;
                let bytes = pos_response_signing_bytes(
                    &m.swarm_id,
                    &id,
                    hash,
                    &indices,
                    &nonce,
                    &digests,
                    wake_ms,
                    burst_ms,
                    &proofs,
                )?;
                let response = TransportFrame::PosResponse {
                    challenge_id: id,
                    block_digests_hex: digests,
                    wake_ms,
                    burst_ms,
                    seeder_sig_b64: identity.local_signer.sign_b64(&bytes),
                    block_proofs: proofs,
                };
                write_transport_frame_bounded(
                    &mut GuardedWriter {
                        inner: &mut stream,
                        check: || can_send(burst_end),
                    },
                    &response,
                    transport.frame_io_timeout,
                    Some(&creds.retired),
                )
                .await
            })
            .await
    };
    tokio::select! {
        biased;
        _ = creds.retired.cancelled() => Err(held()),
        answer = job_end.run(exchange) => answer,
    }
}

#[cfg(test)]
mod deadline_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_observer_preserves_epoch_and_refuses_other_enrolled_members_and_leases() {
        let mut trust = DynamicTrustVerifier::new(vec![], None);
        trust.epoch = Some((1000, 3));
        trust.lease_start = Some(Utc::now());
        trust.bind_member("observer", [1; 32]);
        trust.bind_member("other", [2; 32]);
        let observer = Observer {
            trust: &trust,
            member: "observer",
            lease: "standing",
            seq: 10,
            key: [1; 32],
        };
        assert_eq!(observer.required_operational_epoch(), trust.epoch);
        assert_eq!(observer.required_lease_start(), trust.lease_start);
        assert_eq!(observer.expected_node_pubkey("observer"), Some([1; 32]));
        assert_eq!(observer.expected_node_pubkey("other"), None);
        let allowed = |m: &str, l: &str, s| {
            observer.check_revocation(m, l, s) == PeerRevocationState::NotRevoked
        };
        assert!(allowed("observer", "standing", 10));
        assert!(!allowed("other", "standing", 10));
        assert!(!allowed("observer", "old", 10));
        assert!(!allowed("observer", "standing", 9));
        assert!(!allowed("observer", "standing", 11));
        trust
            .merge_revoked(BTreeSet::from(["standing".to_string()]))
            .unwrap();
        assert!(!allowed("observer", "standing", 10));
        trust.bind_member("observer", [2; 32]);
        assert_eq!(observer.expected_node_pubkey("observer"), None);
    }

    async fn decode(frame: &TransportFrame) -> Result<Request> {
        let mut bytes = vec![];
        write_transport_frame(&mut bytes, frame).await.unwrap();
        Ok(Request::read(&mut bytes.as_slice(), Duration::from_secs(1))
            .await?
            .0)
    }

    #[tokio::test]
    async fn responder_accepts_only_the_exact_wake_and_eight_approved_global_indices() {
        let id = Uuid::new_v4().to_string();
        let hash = "cd".repeat(20);
        let witness = "89".repeat(16);
        let span = layout::Span {
            catalog: 1,
            entry: 2,
            first: 2,
            end: 10,
        };
        let wake = TransportFrame::PosWake {
            challenge_id: id.clone(),
            info_hash_v1: hash.clone(),
            witness_id: witness.clone(),
        };
        assert_eq!(
            decode(&wake).await.unwrap().wake(&hash, &witness).unwrap(),
            id
        );
        assert!(decode(&wake).await.unwrap().wake(&hash, "other").is_err());
        assert!(decode(&wake)
            .await
            .unwrap()
            .wake("other", &witness)
            .is_err());
        let burst = |pieces| TransportFrame::PosChallenge {
            challenge_id: id.clone(),
            info_hash_v1: hash.clone(),
            witness_id: witness.clone(),
            nonce_hex: "ab".repeat(32),
            deadline_ms: 1200,
            piece_indices: pieces,
        };
        let answer = |r: Request| r.challenge(&id, &hash, &witness, 1200, span);
        let indices = vec![9, 2, 7, 8, 4, 5, 6, 3];
        let valid = burst(indices.clone());
        assert_eq!(answer(decode(&valid).await.unwrap()).unwrap().0, indices);
        assert!(answer(decode(&wake).await.unwrap()).is_err());
        assert!(decode(&valid).await.unwrap().wake(&hash, &witness).is_err());
        for invalid in [
            vec![2, 3, 4, 5, 6, 7, 8],
            vec![2, 3, 4, 5, 6, 7, 8, 8],
            vec![1, 3, 4, 5, 6, 7, 8, 9],
            vec![2, 3, 4, 5, 6, 7, 8, 10],
        ] {
            assert!(answer(decode(&burst(invalid)).await.unwrap()).is_err());
        }
        for (cid, ih, who, ms) in [
            ("other", hash.as_str(), witness.as_str(), 1200),
            (&id, "other", &witness, 1200),
            (&id, &hash, "other", 1200),
            (&id, &hash, &witness, 1199),
        ] {
            assert!(decode(&valid)
                .await
                .unwrap()
                .challenge(cid, ih, who, ms, span)
                .is_err());
        }
        assert!(answer(decode(&burst(vec![2; 8])).await.unwrap()).is_err());
    }

    #[tokio::test]
    async fn responder_rejects_general_frames_and_oversized_or_extended_requests() {
        let hash = "ab".repeat(20);
        for frame in [
            TransportFrame::RequestMetainfo {
                info_hash_v1: hash.clone(),
                raw_info_sha256: "cd".repeat(32),
            },
            TransportFrame::RequestBitfield {
                info_hash_v1: hash.clone(),
            },
            TransportFrame::PieceData {
                info_hash_v1: hash,
                piece_index: 0,
                data: vec![7; 42],
            },
            TransportFrame::PosWake {
                challenge_id: "x".repeat(1024),
                info_hash_v1: "ab".repeat(20),
                witness_id: "x".into(),
            },
        ] {
            assert!(decode(&frame).await.is_err());
        }
        let extra = br#"{"type":"pos_wake","challenge_id":"a","info_hash_v1":"b","witness_id":"c","extra":true}"#;
        assert!(serde_json::from_slice::<Request>(extra).is_err());
    }
}
