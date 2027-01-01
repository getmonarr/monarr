//! One issuer-approved release for a rescue assignment. Its sequence number
//! identifies the release but establishes no knowledge of the intervening log.
use super::*;
use crate::rewards::assignment::{verify_job, Job};

fn held() -> MonarrError {
    MonarrError::Policy("rescue catalog admission held".into())
}

fn database(_: rusqlite::Error) -> MonarrError {
    MonarrError::Database("rescue catalog transaction failed".into())
}

impl SwarmCatalogDb {
    /// Check an assignment against the authenticated profile's issuer and
    /// swarm. The caller separately verifies membership and local consent.
    /// Returns true only for an already present, exact, active release.
    /// An acceptable new release returns false in preview and on insertion.
    /// This never advances the feed cursor, overwrites records or stores data
    /// from the torrent other than the signed catalog metadata.
    pub async fn admit_rescue_manifest(
        &self,
        job: &Job,
        issuer: &str,
        swarm: &str,
        manifest: &[u8],
        metainfo: &[u8],
        execute: bool,
    ) -> Result<bool> {
        verify_job(job, swarm, issuer, Utc::now().timestamp()).map_err(|_| held())?;
        let a = &job.payload;
        let pin = a.manifest_sha256.as_deref().ok_or_else(held)?;
        let signed = ReleaseManifest::from_bounded_json(manifest)?;
        let canonical = signed.to_bounded_json()?;
        if !ct_eq_str(pin, &hex::encode(Sha256::digest(&canonical)))
            || metainfo.len() > MAX_TORRENT_FETCH_BYTES
            || hex::encode(Sha256::digest(metainfo)) != a.metainfo_sha256
        {
            return Err(held());
        }
        // The authenticated issuer pinned the entire envelope, including the
        // publisher key. Keep the original uploader signature and attribution.
        let publisher =
            decode_ed25519_pubkey_b64(signed.publisher_pubkey_b64()).map_err(|_| held())?;
        signed.verify(&publisher, swarm)?;
        let p = signed.payload();
        let short = swarm.get(..16).ok_or_else(held)?;
        // The issuer attests to other uploaders. Both participants in this
        // job have an independently known mapping. Do not allow either
        // their name or their signing key to be attributed to someone else.
        for (id, key) in [
            (&a.target.member_id, &a.target.member_key),
            (&a.observer_id, &a.observer_key),
        ] {
            if p.uploader_id.eq_ignore_ascii_case(id) != (signed.publisher_pubkey_b64() == key) {
                return Err(held());
            }
        }
        if p.info_source != format!("{SWARM_INFO_SOURCE_PREFIX}{short}")
            || p.raw_info_sha256 != p.info_hash_v2
            || [Some(p.total_bytes), p.tmdb_id, p.tvdb_id]
                .into_iter()
                .flatten()
                .any(|n| i64::try_from(n).is_err())
        {
            return Err(held());
        }
        let meta = verify_torrent_for_manifest(p, metainfo)?;
        a.probe().validate_metainfo(&meta)?;
        // Path equality can normalize separators and "." components. Require
        // the exact spelling used by the broker's ordered, non-padding rows.
        if !meta
            .files
            .iter()
            .filter(|f| !f.is_padding)
            .map(|f| f.relative_path.to_str())
            .eq(p.files.iter().map(|f| Some(f.rel_path.as_str())))
        {
            return Err(held());
        }
        let release = p.to_catalog_release_input(
            String::from_utf8(canonical).map_err(|_| held())?,
            signed.publisher_sig_b64().to_owned(),
        )?;
        let window = a.issued_at..a.expires_at;
        self.call_conn(move |conn| {
            let mode = if execute {
                TransactionBehavior::Immediate
            } else {
                TransactionBehavior::Deferred
            };
            let tx = conn.transaction_with_behavior(mode).map_err(database)?;
            if !window.contains(&Utc::now().timestamp()) {
                return Err(held());
            }
            let existed = check_or_insert(&tx, &release, signed.payload(), execute)?;
            if !window.contains(&Utc::now().timestamp()) {
                return Err(held());
            }
            tx.commit().map_err(database)?;
            Ok(existed)
        })
        .await
    }
}

// Match the same signed projections we insert. Live peer estimates remain
// independent of the manifest. SQLite row IS handles nullable metadata.
const COLUMNS: &str = "info_hash_v1, info_hash_v2, raw_info_sha256, log_seq,
    title, clean_title, category, media_kind, imdb_id, tmdb_id, tvdb_id,
    season, episode, year, resolution, video_codec, hdr_format, audio_codec,
    audio_channels, edition, release_group, tags_text, total_bytes, piece_length,
    file_count, uploader_id, published_at, is_freeleech, bounty_multiplier,
    fulfills_request_id, manifest_json, publisher_sig_b64";
const VALUES: &str = "?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,
    ?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32";

fn check_or_insert(
    tx: &rusqlite::Transaction<'_>,
    r: &CatalogReleaseInput,
    p: &ReleaseManifestPayload,
    execute: bool,
) -> Result<bool> {
    let bounty = p.bounty_multiplier();
    let fields = params![
        r.info_hash_v1,
        r.info_hash_v2,
        r.raw_info_sha256,
        r.log_seq,
        r.title,
        r.clean_title,
        r.category,
        r.media_kind,
        r.imdb_id,
        r.tmdb_id,
        r.tvdb_id,
        r.season,
        r.episode,
        r.year,
        r.resolution,
        r.video_codec,
        r.hdr_format,
        r.audio_codec,
        r.audio_channels,
        r.edition,
        r.release_group,
        r.tags_text,
        r.total_bytes,
        r.piece_length,
        r.file_count,
        r.uploader_id,
        r.published_at,
        p.is_freeleech,
        bounty,
        p.fulfills_request_id,
        r.manifest_json,
        r.publisher_sig_b64,
    ];
    let cursor = tx
        .query_row(
            "SELECT log_seq, merkle_head_hex FROM catalog_sync_state WHERE singleton=1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(database)?;
    if cursor.as_ref().is_some_and(|(seq, head)| {
        *seq < 0 || validate_lower_hex_len(head, 64, "merkle_head_hex").is_err()
    }) {
        return Err(held());
    }
    // Each key is unique. A match on any one requires an exact match on all.
    let found = tx
        .query_row(
            &format!(
                "SELECT quarantined_state='active' AND tombstoned_by_hash IS NULL
                    AND tombstone_reason IS NULL AND ({COLUMNS}) IS ({VALUES})
                 FROM catalog_releases WHERE info_hash_v1=?1 OR info_hash_v2=?2
                    OR raw_info_sha256=?3 OR log_seq=?4"
            ),
            fields,
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(database)?;
    if found == Some(false) {
        return Err(held());
    }
    let exists = found.is_some();
    let mut files = tx
        .prepare(
            "SELECT file_index,rel_path,length_bytes,pieces_root_hex
             FROM catalog_release_files WHERE info_hash_v1=?1 ORDER BY file_index",
        )
        .map_err(database)?;
    let mut rows = files.query([&r.info_hash_v1]).map_err(database)?;
    if exists {
        for f in &r.files {
            let row = rows.next().map_err(database)?.ok_or_else(held)?;
            if row.get::<_, i64>(0).map_err(database)? != f.file_index
                || row.get::<_, String>(1).map_err(database)? != f.rel_path
                || row.get::<_, i64>(2).map_err(database)? != f.length_bytes
                || row.get::<_, String>(3).map_err(database)? != f.pieces_root_hex
            {
                return Err(held());
            }
        }
    }
    if rows.next().map_err(database)?.is_some() {
        return Err(held());
    }
    if exists {
        return Ok(true);
    }
    // A missing release behind a known cursor may have been withdrawn.
    if cursor.is_some_and(|(seq, _)| seq >= r.log_seq) {
        return Err(held());
    }
    if execute {
        let inserted = tx
            .execute(
                &format!("INSERT INTO catalog_releases ({COLUMNS}) VALUES ({VALUES})"),
                fields,
            )
            .map_err(database)?;
        if inserted != 1 {
            return Err(held());
        }
        for f in &r.files {
            let inserted = tx
                .execute(
                    "INSERT INTO catalog_release_files
                 (info_hash_v1, file_index, rel_path, length_bytes, pieces_root_hex)
                 VALUES (?1,?2,?3,?4,?5)",
                    params![
                        r.info_hash_v1,
                        f.file_index,
                        f.rel_path,
                        f.length_bytes,
                        f.pieces_root_hex
                    ],
                )
                .map_err(database)?;
            if inserted != 1 {
                return Err(held());
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::tests::make_manifest,
        peer_transport::DOMAIN_RESCUE_PROBE,
        pos::POS_BURST_BLOCK_COUNT,
        rewards::{assignment::Assignment, Grant, Member, Policy, PolicyTerms},
    };
    use uuid::Uuid;

    fn signer() -> SwarmSigningKey {
        SwarmSigningKey::generate().unwrap()
    }

    struct Fixture {
        db: SwarmCatalogDb,
        _dir: tempfile::TempDir,
        issuer: SwarmSigningKey,
        assignment: Assignment,
        manifest: Vec<u8>,
        torrent: Vec<u8>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = SwarmCatalogDb::open(&dir.path().join("catalog.db")).unwrap();
            let issuer = signer();
            let target = Member {
                swarm_id: "03".repeat(32),
                issuer_key: issuer.public_key_b64(),
                member_id: Uuid::new_v4().to_string(),
                member_key: signer().public_key_b64(),
                profile_id: signer().public_key_b64(),
                lease_id: Uuid::new_v4().to_string(),
            };
            let source = format!("{SWARM_INFO_SOURCE_PREFIX}{}", &target.swarm_id[..16]);
            let data = vec![0x72; MIN_PIECE_LENGTH as usize * POS_BURST_BLOCK_COUNT + 1];
            let (torrent, meta, raw_sha) =
                build_test_swarm_torrent("rescue.mkv", &data, &source, 1);
            let payload = make_manifest(7, &meta, &raw_sha, "Rescue", &source);
            let manifest = ReleaseManifest::sign(&signer(), &target.swarm_id, payload)
                .unwrap()
                .to_bounded_json()
                .unwrap();
            let now = Utc::now().timestamp();
            let terms = PolicyTerms {
                swarm_id: target.swarm_id.clone(),
                issuer_key: target.issuer_key.clone(),
                authority_key: signer().public_key_b64(),
                witness_keys: vec![signer().public_key_b64(), signer().public_key_b64()],
                valid_from: now - 600,
                expires_at: now + 7200,
                posting_allowed: true,
                require_coverage: false,
                member_daily_mbp: 5000,
                subnet_daily_mbp: 9000,
                swarm_daily_mbp: 10000,
            };
            let grant = Grant {
                reservation_id: "01".repeat(16),
                policy_digest: terms.commitment().unwrap(),
                swarm_id: target.swarm_id.clone(),
                member_id: target.member_id.clone(),
                member_key: target.member_key.clone(),
                edition_id: "02".repeat(32),
                generation: raw_sha,
                info_hash_v1: meta.info_hash_v1_hex,
                pieces_root: hex::encode(meta.files[0].pieces_root.unwrap()),
                size_bytes: meta.total_size,
                piece_bytes: meta.piece_length as u32,
                pack: None,
                audio_or_ebook: true,
                bonus_limit_mbp: None,
                coverage_v1: None,
                verified_at_acceptance: 1,
                subnet_tag: "07".repeat(32),
                accepted_at: now - 120,
                qualified_at: now - 60,
                term_end: now + 3600,
            };
            let assignment = Assignment {
                id: "ac".repeat(16),
                issued_at: now,
                expires_at: now + 240,
                endpoint: "127.0.0.1:1234".parse().unwrap(),
                observer_id: Uuid::new_v4().to_string(),
                observer_lease_id: Uuid::new_v4().to_string(),
                observer_key: signer().public_key_b64(),
                witness_key: terms.witness_keys[0].clone(),
                governance_digest: "08".repeat(32),
                revocation_delta_seq: 2,
                metainfo_sha256: hex::encode(Sha256::digest(&torrent)),
                manifest_sha256: Some(hex::encode(Sha256::digest(&manifest))),
                deadline_ms: 800,
                policy: Policy {
                    signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
                    terms,
                },
                approval: SigEnvelope::sign(&issuer, DOMAIN_RESCUE_PROBE, &target.swarm_id, grant)
                    .unwrap(),
                target,
            };
            Self {
                db,
                _dir: dir,
                issuer,
                assignment,
                manifest,
                torrent,
            }
        }

        async fn admit(&self, execute: bool) -> Result<bool> {
            let job = self
                .assignment
                .clone()
                .issue(&self.issuer, Utc::now().timestamp())
                .unwrap();
            let m = &self.assignment.target;
            self.db
                .admit_rescue_manifest(
                    &job,
                    &m.issuer_key,
                    &m.swarm_id,
                    &self.manifest,
                    &self.torrent,
                    execute,
                )
                .await
        }

        async fn sql(&self, sql: &'static str) {
            self.db
                .call_conn(move |c| c.execute_batch(sql).map_err(database))
                .await
                .unwrap();
        }

        async fn counts(&self) -> (u32, u32, Option<i64>) {
            self.db
                .call_conn(|c| {
                    c.query_row(
                        "SELECT (SELECT COUNT(*) FROM catalog_releases),
                            (SELECT COUNT(*) FROM catalog_release_files),
                            (SELECT log_seq FROM catalog_sync_state WHERE singleton=1)",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(database)
                })
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn preview_is_read_only_and_concurrent_admissions_insert_once() {
        let f = Fixture::new();
        assert!(!f.admit(false).await.unwrap());
        assert_eq!(f.counts().await, (0, 0, None));
        let (a, b) = tokio::join!(f.admit(true), f.admit(true));
        assert_ne!(a.unwrap(), b.unwrap());
        assert!(f.admit(false).await.unwrap());
        assert!(f.admit(true).await.unwrap());
        assert_eq!(f.counts().await, (1, 1, None));
        assert_eq!(f.db.cache_total_bytes().await.unwrap(), 0);
        assert_eq!(f.db.search_fts("rescue".into(), 2).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn authentic_assignment_requires_pinned_publisher_signature_and_exact_file() {
        let mut f = Fixture::new();
        f.assignment.manifest_sha256 = None;
        assert!(f.admit(true).await.is_err());
        f.assignment.manifest_sha256 = Some("00".repeat(32));
        assert!(f.admit(false).await.is_err());
        let mut signed = ReleaseManifest::from_bounded_json(&f.manifest).unwrap();
        signed.envelope.payload.title = "Altered".into();
        f.manifest = signed.to_bounded_json().unwrap();
        f.assignment.manifest_sha256 = Some(hex::encode(Sha256::digest(&f.manifest)));
        assert!(f.admit(true).await.is_err());
        let mut payload = signed.envelope.payload;
        payload.files[0].pieces_root = "ab".repeat(32);
        f.manifest = ReleaseManifest::sign(&signer(), &f.assignment.target.swarm_id, payload)
            .unwrap()
            .to_bounded_json()
            .unwrap();
        f.assignment.manifest_sha256 = Some(hex::encode(Sha256::digest(&f.manifest)));
        assert!(f.admit(true).await.is_err());
        assert_eq!(f.counts().await, (0, 0, None));
    }

    #[tokio::test]
    async fn unrelated_publisher_cannot_take_credit_under_a_known_participant_id() {
        let mut f = Fixture::new();
        let mut payload = ReleaseManifest::from_bounded_json(&f.manifest)
            .unwrap()
            .envelope
            .payload;
        for id in [
            f.assignment.target.member_id.clone(),
            f.assignment.observer_id.clone(),
        ] {
            payload.uploader_id = id;
            f.manifest =
                ReleaseManifest::sign(&signer(), &f.assignment.target.swarm_id, payload.clone())
                    .unwrap()
                    .to_bounded_json()
                    .unwrap();
            f.assignment.manifest_sha256 = Some(hex::encode(Sha256::digest(&f.manifest)));
            assert!(f.admit(true).await.is_err());
        }
        assert_eq!(f.counts().await, (0, 0, None));
    }

    #[tokio::test]
    async fn assignment_cannot_substitute_issuer_metainfo_or_approved_file() {
        let mut f = Fixture::new();
        let job = f
            .assignment
            .clone()
            .issue(&f.issuer, Utc::now().timestamp())
            .unwrap();
        let swarm = &f.assignment.target.swarm_id;
        assert!(f
            .db
            .admit_rescue_manifest(
                &job,
                &signer().public_key_b64(),
                swarm,
                &f.manifest,
                &f.torrent,
                true
            )
            .await
            .is_err());
        f.assignment.metainfo_sha256 = "00".repeat(32);
        assert!(f.admit(true).await.is_err());
        f.assignment.metainfo_sha256 = job.payload.metainfo_sha256;
        let mut grant = f.assignment.approval.payload.clone();
        grant.size_bytes += 1;
        f.assignment.approval =
            SigEnvelope::sign(&f.issuer, DOMAIN_RESCUE_PROBE, swarm, grant).unwrap();
        assert!(f.admit(true).await.is_err());
        assert_eq!(f.counts().await, (0, 0, None));
    }

    #[tokio::test]
    async fn issuer_cannot_repurpose_an_existing_sequence_or_overwrite_a_manifest() {
        let f = Fixture::new();
        assert!(!f.admit(true).await.unwrap());
        let mut other = Fixture::new();
        other.db = f.db.clone();
        assert_ne!(
            other.assignment.metainfo_sha256,
            f.assignment.metainfo_sha256
        );
        assert!(other.admit(false).await.is_err());
        assert!(other.admit(true).await.is_err());
        assert!(f.admit(false).await.unwrap());
        f.sql("UPDATE catalog_releases SET publisher_sig_b64='altered'")
            .await;
        assert!(f.admit(true).await.is_err());
        assert!(f.admit(false).await.is_err());
        assert_eq!(f.counts().await, (1, 1, None));
    }

    #[tokio::test]
    async fn missing_or_conflicting_release_cannot_bypass_prior_catalog_decisions() {
        let f = Fixture::new();
        f.sql("INSERT INTO catalog_sync_state VALUES (1,lower(hex(zeroblob(32))),7,'test',NULL)")
            .await;
        assert!(f.admit(false).await.is_err());
        assert!(f.admit(true).await.is_err());
        assert_eq!(f.counts().await, (0, 0, Some(7)));
        f.sql("UPDATE catalog_sync_state SET log_seq=6").await;
        assert!(!f.admit(true).await.unwrap());
        assert_eq!(f.counts().await, (1, 1, Some(6)));
        f.sql("UPDATE catalog_sync_state SET log_seq=8").await;
        assert!(f.admit(true).await.unwrap());
        f.sql("UPDATE catalog_releases SET quarantined_state='soft_quarantined'")
            .await;
        assert!(f.admit(false).await.is_err());
        assert!(f.admit(true).await.is_err());
        f.sql("UPDATE catalog_releases SET quarantined_state='tombstoned'")
            .await;
        assert!(f.admit(true).await.is_err());
        f.sql("UPDATE catalog_releases SET quarantined_state='active',log_seq=9")
            .await;
        assert!(f.admit(true).await.is_err());
        f.sql(
            "UPDATE catalog_releases SET log_seq=7;
               UPDATE catalog_release_files SET file_index=2",
        )
        .await;
        assert!(f.admit(true).await.is_err());
        assert!(f.admit(false).await.is_err());
        assert_eq!(f.counts().await, (1, 1, Some(8)));
    }

    #[tokio::test]
    async fn file_error_rolls_back_release_and_search_index() {
        let f = Fixture::new();
        f.sql(
            "CREATE TRIGGER reject_file BEFORE INSERT ON catalog_release_files
               BEGIN SELECT RAISE(ABORT, 'injected file failure'); END;",
        )
        .await;
        assert!(f.admit(true).await.is_err());
        assert_eq!(f.counts().await, (0, 0, None));
        assert!(f
            .db
            .search_fts("rescue".into(), 2)
            .await
            .unwrap()
            .is_empty());
        f.sql("DROP TRIGGER reject_file").await;
        assert!(!f.admit(true).await.unwrap());
    }
}
