use super::*;
use monarr_core::config::ExternalClientsConfig;
use monarr_core::reader_proof::{ComicInfoIdentity, ReaderValidationProof, VerifiedReaderPage};
use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind, TransferState};
use std::sync::Mutex;
use tempfile::tempdir;

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

fn synthetic_proof(file_sha: &str, comic_info: Option<ComicInfoIdentity>) -> ReaderValidationProof {
    let page_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    ReaderValidationProof {
        source_sha256: file_sha.to_string(),
        pages: Some(vec![VerifiedReaderPage {
            page_index: 1,
            width: 800,
            height: 1200,
            encoded_sha256: page_sha.to_string(),
            rgba_sha256: page_sha.to_string(),
        }]),
        comic_info,
    }
}

struct PlannedPackTransfer {
    name: String,
    save_root: PathBuf,
    files: Vec<PathBuf>,
}

struct MockIllustratedPackBackend {
    planned: Mutex<HashMap<String, PlannedPackTransfer>>,
    transfers: Mutex<Vec<TransferInfo>>,
}

impl MockIllustratedPackBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            planned: Mutex::new(HashMap::new()),
            transfers: Mutex::new(Vec::new()),
        })
    }

    fn plan(&self, info_hash: &str, name: &str, save_root: PathBuf, files: Vec<PathBuf>) {
        self.planned.lock().unwrap().insert(
            info_hash.to_ascii_lowercase(),
            PlannedPackTransfer {
                name: name.to_string(),
                save_root,
                files,
            },
        );
    }
}

#[async_trait]
impl TransferBackend for MockIllustratedPackBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        "mock-illustrated-pack"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.transfers.lock().unwrap().clone())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .transfers
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            .cloned())
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let hash = match &req.source {
            TransferSource::Magnet(uri) => uri
                .split("btih:")
                .nth(1)
                .and_then(|rest| rest.split('&').next())
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
            _ => String::new(),
        };
        let plan = self
            .planned
            .lock()
            .unwrap()
            .remove(&hash)
            .ok_or_else(|| MonarrError::NotFound(format!("missing planned transfer {hash}")))?;

        let mut total_bytes = 0u64;
        let mut transfer_files = Vec::with_capacity(plan.files.len());
        for (idx, path) in plan.files.into_iter().enumerate() {
            let sz = path.metadata()?.len();
            total_bytes += sz;
            transfer_files.push(TransferFile {
                index: idx,
                path,
                size_bytes: sz,
                verified_bytes: sz,
                progress: 1.0,
                priority: TransferFilePriority::Normal,
            });
        }

        let info = TransferInfo {
            id: format!("tr-{hash}"),
            info_hash: hash,
            name: plan.name,
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-illustrated-pack".into(),
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: req.tracker_hint,
            category: req.category,
            tags: req.tags,
            save_path: plan.save_root,
            total_bytes,
            downloaded_bytes: total_bytes,
            progress: 1.0,
            has_metadata: Some(true),
            amount_left: Some(0),
            added_at: Utc::now(),
            files: transfer_files,
            ..TransferInfo::default()
        };
        self.transfers.lock().unwrap().push(info.clone());
        Ok(info)
    }

    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

async fn seed_manga_with_two_languages(
    mgr: &MediaManager,
    manga_root: PathBuf,
) -> Result<(CatalogItem, Vec<CatalogNode>)> {
    let item = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Manga,
            title: "Example Manga".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(manga_root),
        })
        .await?;

    let now = Utc::now();
    let nodes = vec![
        CatalogNode {
            id: "ed-en".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "English".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en" }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "manga-ch1-en".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: Some("ed-en".into()),
            node_kind: CatalogNodeKind::Chapter,
            index_number: Some(1),
            secondary_index: None,
            title: "Chapter 1 (EN)".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en" }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "manga-ch2-en".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: Some("ed-en".into()),
            node_kind: CatalogNodeKind::Chapter,
            index_number: Some(2),
            secondary_index: None,
            title: "Chapter 2 (EN)".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en" }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "ed-es".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(2),
            secondary_index: None,
            title: "Spanish".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "es", "edition_id": "ed-es" }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "manga-ch1-es".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: Some("ed-es".into()),
            node_kind: CatalogNodeKind::Chapter,
            index_number: Some(1),
            secondary_index: None,
            title: "Capitulo 1 (ES)".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "es", "edition_id": "ed-es" }),
            created_at: now,
            updated_at: now,
        },
    ];
    for node in &nodes {
        mgr.add_node(node.clone()).await?;
    }
    Ok((item, nodes))
}

fn make_candidate(id: &str, title: &str, info_hash: &str) -> ReleaseCandidate {
    ReleaseCandidate {
        id: id.into(),
        indexer_id: "idx-manga".into(),
        indexer_name: "MangaIdx".into(),
        title: title.into(),
        download_url: format!("magnet:?xt=urn:btih:{info_hash}"),
        info_hash: Some(info_hash.into()),
        size_bytes: 1024,
        seeders: Some(5),
        leechers: Some(0),
        is_freeleech: true,
        download_volume_factor: 0.0,
        upload_volume_factor: 1.0,
        published_at: None,
        categories: vec![7030],
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        protocol: "torrent".into(),
        extra: BTreeMap::new(),
    }
}

fn write_file_with_proof(
    path: &Path,
    bytes: &[u8],
    comic_info: Option<ComicInfoIdentity>,
    proofs: &Mutex<HashMap<String, ReaderValidationProof>>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    let sha = sha256_hex(bytes);
    let proof = synthetic_proof(&sha, comic_info);
    proof.validate()?;
    proofs.lock().unwrap().insert(sha, proof);
    Ok(())
}

fn install_sha_proof_validator(
    mgr: &MediaManager,
    proofs: Arc<Mutex<HashMap<String, ReaderValidationProof>>>,
) {
    mgr.set_reader_proof_validator(Arc::new(move |path: &Path| {
        let bytes = std::fs::read(path)?;
        let sha = sha256_hex(&bytes);
        proofs
            .lock()
            .unwrap()
            .get(&sha)
            .cloned()
            .ok_or_else(|| MonarrError::Policy(format!("no synthetic proof for sha256 {sha}")))
    }));
}

#[tokio::test]
async fn illustrated_pack_process_completed_transfer_publishes_two_file_pack_replays_cleanly_and_separates_languages(
) -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(&dir.path().join("library.db"))?;
    let events = EventBus::default();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let backend = MockIllustratedPackBackend::new();
    router.register_backend(backend.clone()).await;

    let manga_root = dir.path().join("media/manga");
    std::fs::create_dir_all(&manga_root)?;

    let mgr = MediaManager::new(
        MediaConfig {
            book_root: dir.path().join("media/books"),
            discovery_roots: vec![dir.path().join("media")],
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db.clone(), events.clone())?,
        router,
        events,
    );

    let proofs = Arc::new(Mutex::new(HashMap::new()));
    install_sha_proof_validator(&mgr, Arc::clone(&proofs));

    let (item, _) = seed_manga_with_two_languages(&mgr, manga_root).await?;

    // Non-inferable filenames (swapped/opaque) ensure slot resolution uses SHA-tied ComicInfoIdentity.
    let en_pack_dir = dir.path().join("downloads/en_pack");
    let f_en_ch2 = en_pack_dir.join("part_a/001_opaque.cbz");
    let f_en_ch1 = en_pack_dir.join("part_b/002_opaque.cbz");
    write_file_with_proof(
        &f_en_ch1,
        b"cbz-payload-en-ch1",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(
        &f_en_ch2,
        b"cbz-payload-en-ch2",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("2".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;

    let en_hash = "c101c101c101c101c101c101c101c101c101c101";
    backend.plan(
        en_hash,
        "Example.Manga.Ch01-02.EN.CBZ-GRP",
        en_pack_dir.clone(),
        vec![f_en_ch2.clone(), f_en_ch1.clone()],
    );
    let en_cand = make_candidate("cand-en-pack", "Example.Manga.Ch01-02.EN.CBZ-GRP", en_hash);
    let (_, en_eval) =
        evaluate_candidate_canonical(&db, &item, &en_cand.title, en_cand.size_bytes).await?;
    let en_binding = mgr
        .grab_candidate_for_item(
            &item.id,
            vec!["manga-ch1-en".into(), "manga-ch2-en".into()],
            &en_cand,
            &en_eval,
            Some("manga".into()),
        )
        .await?;

    let imported = mgr
        .process_completed_transfer(&en_binding.info_hash, &en_pack_dir)
        .await?;
    assert_eq!(imported.len(), 2);

    let slots = db
        .target_slots(&en_binding.info_hash, Some(&en_binding.id))
        .await?;
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0].catalog_node_id.as_deref(), Some("manga-ch2-en"));
    assert!(slots[0].media_file_id.is_some() && slots[0].imported_at.is_some());
    assert_eq!(slots[1].catalog_node_id.as_deref(), Some("manga-ch1-en"));
    assert!(slots[1].media_file_id.is_some() && slots[1].imported_at.is_some());

    let stored_en = db
        .bindings_for_attempt(&en_binding.info_hash, Some(&en_binding.id))
        .await?;
    assert_eq!(stored_en[0].state, TransferBindingState::Seeding);

    // Replay must not duplicate media files or alter immutable slots.
    let replayed = mgr
        .process_completed_transfer(&en_binding.info_hash, &en_pack_dir)
        .await?;
    assert!(replayed.is_empty());
    assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);

    // Same chapter number (1) in Spanish maps to its own distinct node & immutable slot.
    let es_dir = dir.path().join("downloads/es_ch1");
    let f_es_ch1 = es_dir.join("capitulo_uno.cbz");
    write_file_with_proof(
        &f_es_ch1,
        b"cbz-payload-es-ch1",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("es".into()),
        }),
        &proofs,
    )?;
    let es_hash = "c102c102c102c102c102c102c102c102c102c102";
    backend.plan(
        es_hash,
        "Example.Manga.Ch01.ES.CBZ-GRP",
        es_dir.clone(),
        vec![f_es_ch1],
    );
    let es_cand = make_candidate("cand-es-ch1", "Example.Manga.Ch01.ES.CBZ-GRP", es_hash);
    let (_, es_eval) =
        evaluate_candidate_canonical(&db, &item, &es_cand.title, es_cand.size_bytes).await?;
    let es_binding = mgr
        .grab_candidate_for_item(
            &item.id,
            vec!["manga-ch1-es".into()],
            &es_cand,
            &es_eval,
            Some("manga".into()),
        )
        .await?;

    let es_imported = mgr
        .process_completed_transfer(&es_binding.info_hash, &es_dir)
        .await?;
    assert_eq!(es_imported.len(), 1);
    let es_slots = db
        .target_slots(&es_binding.info_hash, Some(&es_binding.id))
        .await?;
    assert_eq!(es_slots.len(), 1);
    assert_eq!(es_slots[0].catalog_node_id.as_deref(), Some("manga-ch1-es"));
    assert!(es_slots[0].media_file_id.is_some());

    assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 3);
    assert!(db.catalog_coverage(&item.id).await?.complete());
    Ok(())
}

#[tokio::test]
async fn illustrated_pack_holds_mismatch_missing_and_duplicate_before_publication() -> Result<()> {
    type PackMismatchCase<'a> = (
        &'a str,
        &'a str,
        (&'a [u8], Option<ComicInfoIdentity>),
        (&'a [u8], Option<ComicInfoIdentity>),
    );
    let cases: [PackMismatchCase<'_>; 3] = [
        (
            "mismatch",
            "d101d101d101d101d101d101d101d101d101d101",
            (
                b"mismatch-ch1",
                Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: Some("1".into()),
                    volume: None,
                    language_iso: Some("en".into()),
                }),
            ),
            (
                b"mismatch-ch2-wrong-lang",
                Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: Some("2".into()),
                    volume: None,
                    language_iso: Some("es".into()),
                }),
            ),
        ),
        (
            "missing",
            "d102d102d102d102d102d102d102d102d102d102",
            (
                b"missing-ch1",
                Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: Some("1".into()),
                    volume: None,
                    language_iso: Some("en".into()),
                }),
            ),
            (b"missing-ch2-no-comicinfo", None),
        ),
        (
            "duplicate",
            "d103d103d103d103d103d103d103d103d103d103",
            (
                b"dup-a-ch1",
                Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: Some("1".into()),
                    volume: None,
                    language_iso: Some("en".into()),
                }),
            ),
            (
                b"dup-b-ch1",
                Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: Some("1".into()),
                    volume: None,
                    language_iso: Some("en".into()),
                }),
            ),
        ),
    ];

    for (label, hash, (bytes_a, info_a), (bytes_b, info_b)) in cases {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::default();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = MockIllustratedPackBackend::new();
        router.register_backend(backend.clone()).await;

        let manga_root = dir.path().join("media/manga");
        std::fs::create_dir_all(&manga_root)?;

        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        let proofs = Arc::new(Mutex::new(HashMap::new()));
        install_sha_proof_validator(&mgr, Arc::clone(&proofs));
        let (item, _) = seed_manga_with_two_languages(&mgr, manga_root).await?;

        let pack_dir = dir.path().join(format!("downloads/{label}"));
        let fa = pack_dir.join("a.cbz");
        let fb = pack_dir.join("b.cbz");
        write_file_with_proof(&fa, bytes_a, info_a, &proofs)?;
        write_file_with_proof(&fb, bytes_b, info_b, &proofs)?;

        let title = format!("Example.Manga.{label}.CBZ-GRP");
        backend.plan(hash, &title, pack_dir.clone(), vec![fa, fb]);
        let cand = make_candidate(&format!("cand-{label}"), &title, hash);
        let (_, eval) =
            evaluate_candidate_canonical(&db, &item, &cand.title, cand.size_bytes).await?;
        let binding = mgr
            .grab_candidate_for_item(
                &item.id,
                vec!["manga-ch1-en".into(), "manga-ch2-en".into()],
                &cand,
                &eval,
                Some("manga".into()),
            )
            .await?;

        let imported = mgr
            .process_completed_transfer(&binding.info_hash, &pack_dir)
            .await?;
        assert!(
            imported.is_empty(),
            "{label} pack must hold before publication"
        );
        let stored = db
            .bindings_for_attempt(&binding.info_hash, Some(&binding.id))
            .await?;
        assert_eq!(stored[0].state, TransferBindingState::ReadyToImport);
        assert!(
            db.list_media_files(Some(item.id.clone())).await?.is_empty(),
            "{label} pack must publish zero media files"
        );
    }

    Ok(())
}

#[tokio::test]
async fn illustrated_pack_held_transfer_retains_occurrence_reservation() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(&dir.path().join("library.db"))?;
    let events = EventBus::default();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let backend = MockIllustratedPackBackend::new();
    router.register_backend(backend.clone()).await;

    let manga_root = dir.path().join("media/manga");
    std::fs::create_dir_all(&manga_root)?;

    let mgr = MediaManager::new(
        MediaConfig {
            book_root: dir.path().join("media/books"),
            discovery_roots: vec![dir.path().join("media")],
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db.clone(), events.clone())?,
        router,
        events,
    );

    let proofs = Arc::new(Mutex::new(HashMap::new()));
    install_sha_proof_validator(&mgr, Arc::clone(&proofs));
    let (item, _) = seed_manga_with_two_languages(&mgr, manga_root).await?;

    let pack_dir = dir.path().join("downloads/held");
    let fa = pack_dir.join("a.cbz");
    let fb = pack_dir.join("b.cbz");
    write_file_with_proof(
        &fa,
        b"held-ch1",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(&fb, b"held-ch2-no-comicinfo", None, &proofs)?;

    let held_hash = "d201d201d201d201d201d201d201d201d201d201";
    backend.plan(
        held_hash,
        "Example.Manga.held.CBZ-GRP",
        pack_dir.clone(),
        vec![fa, fb],
    );
    let held_cand = make_candidate("cand-held", "Example.Manga.held.CBZ-GRP", held_hash);
    let (_, held_eval) =
        evaluate_candidate_canonical(&db, &item, &held_cand.title, held_cand.size_bytes).await?;
    let held_binding = mgr
        .grab_candidate_for_item(
            &item.id,
            vec!["manga-ch1-en".into(), "manga-ch2-en".into()],
            &held_cand,
            &held_eval,
            Some("manga".into()),
        )
        .await?;

    let imported = mgr
        .process_completed_transfer(&held_binding.info_hash, &pack_dir)
        .await?;
    assert!(imported.is_empty());

    let second_hash = "d202d202d202d202d202d202d202d202d202d202";
    let second_cand = make_candidate("cand-second", "Example.Manga.second.CBZ-GRP", second_hash);
    let (_, second_eval) =
        evaluate_candidate_canonical(&db, &item, &second_cand.title, second_cand.size_bytes)
            .await?;
    let err = mgr
        .grab_candidate_for_item(
            &item.id,
            vec!["manga-ch1-en".into(), "manga-ch2-en".into()],
            &second_cand,
            &second_eval,
            Some("manga".into()),
        )
        .await
        .expect_err("held transfer must keep active reservation on catalog occurrences");
    assert!(
        matches!(err, MonarrError::Policy(ref msg) if msg.contains("conflicting active or pending reservation")),
        "unexpected error: {err:?}"
    );

    Ok(())
}

#[tokio::test]
async fn illustrated_pack_slots_and_identity_enforce_bijective_cbz_metadata() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(&dir.path().join("library.db"))?;
    let events = EventBus::default();
    let manga_root = dir.path().join("media/manga");
    std::fs::create_dir_all(&manga_root)?;

    let mgr = MediaManager::new(
        MediaConfig {
            book_root: dir.path().join("media/books"),
            discovery_roots: vec![dir.path().join("media")],
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db.clone(), events.clone())?,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let proofs = Arc::new(Mutex::new(HashMap::new()));
    install_sha_proof_validator(&mgr, Arc::clone(&proofs));
    let (item, nodes) = seed_manga_with_two_languages(&mgr, manga_root).await?;
    let ids = vec!["manga-ch1-en".to_string(), "manga-ch2-en".to_string()];

    let f1 = dir.path().join("z_first.cbz");
    let f2 = dir.path().join("a_second.cbz");
    let f_dup = dir.path().join("dup.cbz");
    let f_missing = dir.path().join("missing_meta.cbz");
    let f_wrong_series = dir.path().join("wrong_series.cbz");

    write_file_with_proof(
        &f1,
        b"slot-ch1",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(
        &f2,
        b"slot-ch2",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("2".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(
        &f_dup,
        b"slot-dup",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(&f_missing, b"slot-missing", None, &proofs)?;
    write_file_with_proof(
        &f_wrong_series,
        b"slot-wrong-series",
        Some(ComicInfoIdentity {
            series: Some("Other Manga".into()),
            number: Some("2".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;

    let resolved = catalog_coverage::illustrated_pack::resolve_illustrated_pack_slots(
        &mgr,
        &item,
        &nodes,
        &ids,
        &[f2.clone(), f1.clone()],
        "pack-hash-valid",
    )
    .await?;
    assert_eq!(resolved.get(&f1).map(String::as_str), Some("manga-ch1-en"));
    assert_eq!(resolved.get(&f2).map(String::as_str), Some("manga-ch2-en"));

    for bad_candidates in [
        vec![f1.clone()],
        vec![f1.clone(), f2.clone(), f_dup.clone()],
        vec![f1.clone(), f1.clone()],
        vec![f1.clone(), f_dup],
        vec![f1.clone(), f_missing],
        vec![f1.clone(), f_wrong_series],
    ] {
        assert!(
            catalog_coverage::illustrated_pack::resolve_illustrated_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &bad_candidates,
                "pack-hash-bad",
            )
            .await
            .is_err()
        );
    }

    let missing_proof = synthetic_proof(&sha256_hex(b"slot-missing"), None);
    assert!(
        catalog_coverage::illustrated_pack::verify_illustrated_identity(
            &item,
            &nodes,
            &ids[..1],
            &missing_proof,
            true,
        )
        .is_err()
    );
    assert!(
        catalog_coverage::illustrated_pack::verify_illustrated_identity(
            &item,
            &nodes,
            &ids[..1],
            &missing_proof,
            false,
        )
        .is_ok()
    );

    let wrong_lang_proof = synthetic_proof(
        &sha256_hex(b"slot-wrong-lang"),
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("es".into()),
        }),
    );
    assert!(
        catalog_coverage::illustrated_pack::verify_illustrated_identity(
            &item,
            &nodes,
            &ids[..1],
            &wrong_lang_proof,
            true,
        )
        .is_err()
    );

    Ok(())
}

#[tokio::test]
async fn comic_issue_and_special_edition_upgrade_preserves_seed_bytes_and_sibling_coverage(
) -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(&dir.path().join("comic-seeds.db"))?;
    let events = EventBus::default();
    let comic_root = dir.path().join("media/comics");
    let seed_dir = dir.path().join("downloads/seeds");
    std::fs::create_dir_all(&comic_root)?;
    std::fs::create_dir_all(&seed_dir)?;

    let mgr = MediaManager::new(
        MediaConfig {
            book_root: dir.path().join("media/books"),
            discovery_roots: vec![dir.path().join("media")],
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db.clone(), events.clone())?,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let proofs = Arc::new(Mutex::new(HashMap::new()));
    install_sha_proof_validator(&mgr, Arc::clone(&proofs));

    let item = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Comic,
            title: "Starlight Chronicles".into(),
            year: Some(2025),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(comic_root),
        })
        .await?;

    let now = Utc::now();
    let edition = CatalogNode {
        id: "ed-v1".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Edition,
        index_number: Some(1),
        secondary_index: None,
        title: "Main Run".into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-v1", "volume": "1" }),
        created_at: now,
        updated_at: now,
    };
    let issue_1 = CatalogNode {
        id: "comic-iss-1".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: Some("ed-v1".into()),
        node_kind: CatalogNodeKind::Issue,
        index_number: Some(1),
        secondary_index: None,
        title: "Issue 1".into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-v1", "raw_label": "1" }),
        created_at: now,
        updated_at: now,
    };
    let issue_1a = CatalogNode {
        id: "comic-iss-1a".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: Some("ed-v1".into()),
        node_kind: CatalogNodeKind::Issue,
        index_number: Some(1),
        secondary_index: None,
        title: "Issue 1A Variant".into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-v1", "raw_label": "1A" }),
        created_at: now,
        updated_at: now,
    };
    let annual_1 = CatalogNode {
        id: "comic-ann-1".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: Some("ed-v1".into()),
        node_kind: CatalogNodeKind::Issue,
        index_number: Some(901),
        secondary_index: None,
        title: "Annual 1".into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-v1", "raw_label": "Annual 1" }),
        created_at: now,
        updated_at: now,
    };
    for node in [&edition, &issue_1, &issue_1a, &annual_1] {
        mgr.add_node(node.clone()).await?;
    }

    // Seed original files for Issue 1, Issue 1A, and Annual 1.
    let seed_1 = seed_dir.join("starlight-1.cbz");
    let seed_1a = seed_dir.join("starlight-1a.cbz");
    let seed_ann = seed_dir.join("starlight-annual-1.cbz");
    let seed_1_bytes = b"PK\x03\x04seed-issue-1-original-bytes";
    let seed_1a_bytes = b"PK\x03\x04seed-issue-1a-original-bytes";
    let seed_ann_bytes = b"PK\x03\x04seed-annual-1-original-bytes";

    write_file_with_proof(
        &seed_1,
        seed_1_bytes,
        Some(ComicInfoIdentity {
            series: Some("Starlight Chronicles".into()),
            number: Some("1".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(
        &seed_1a,
        seed_1a_bytes,
        Some(ComicInfoIdentity {
            series: Some("Starlight Chronicles".into()),
            number: Some("1A".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    write_file_with_proof(
        &seed_ann,
        seed_ann_bytes,
        Some(ComicInfoIdentity {
            series: Some("Starlight Chronicles".into()),
            number: Some("Annual 1".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;

    let res_1 = mgr
        .import_catalog_occurrences(
            &item.id,
            &seed_1,
            "cbz-v1",
            None,
            std::slice::from_ref(&issue_1.id),
        )
        .await?;
    let res_1a = mgr
        .import_catalog_occurrences(
            &item.id,
            &seed_1a,
            "cbz-v1",
            None,
            std::slice::from_ref(&issue_1a.id),
        )
        .await?;
    let res_ann = mgr
        .import_catalog_occurrences(
            &item.id,
            &seed_ann,
            "cbz-v1",
            None,
            std::slice::from_ref(&annual_1.id),
        )
        .await?;
    assert_ne!(res_1.dest_path, res_1a.dest_path);
    assert_ne!(res_1.dest_path, res_ann.dest_path);
    assert!(db.catalog_coverage(&item.id).await?.complete());

    // Upgrade ONLY Annual 1 with a newer verified CBZ; original seed bytes and sibling
    // Issue 1 / Issue 1A coverage must remain untouched.
    let upgrade_ann = seed_dir.join("starlight-annual-1-remaster.cbz");
    let upgrade_ann_bytes = b"PK\x03\x04upgraded-annual-1-remastered-bytes";
    write_file_with_proof(
        &upgrade_ann,
        upgrade_ann_bytes,
        Some(ComicInfoIdentity {
            series: Some("Starlight Chronicles".into()),
            number: Some("Annual 1".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    let res_ann_v2 = mgr
        .import_catalog_occurrences(
            &item.id,
            &upgrade_ann,
            "cbz-v2",
            None,
            std::slice::from_ref(&annual_1.id),
        )
        .await?;

    // Original seed files on disk are completely untouched (zero seed overwrite).
    assert_eq!(std::fs::read(&seed_1)?, seed_1_bytes);
    assert_eq!(std::fs::read(&seed_1a)?, seed_1a_bytes);
    assert_eq!(std::fs::read(&seed_ann)?, seed_ann_bytes);
    assert_eq!(std::fs::read(&upgrade_ann)?, upgrade_ann_bytes);

    // Sibling Issue 1 and Issue 1A retain their exact original imported files; Annual 1 points to v2.
    assert_eq!(std::fs::read(&res_1.dest_path)?, seed_1_bytes);
    assert_eq!(std::fs::read(&res_1a.dest_path)?, seed_1a_bytes);
    assert_eq!(std::fs::read(&res_ann_v2.dest_path)?, upgrade_ann_bytes);
    let cov = db.catalog_coverage(&item.id).await?;
    assert!(cov.complete());
    assert_eq!(cov.covered.len(), 3);

    Ok(())
}

/// P12-D (`suwayomi.archive` / `kaizoku.chapter`): a failed translation or missing-page
/// upgrade must never replace or corrupt the prior verified chapter revision across reopen.
#[tokio::test]
async fn kaizoku_failed_translation_upgrade_retains_prior_revision_across_reopen() -> Result<()> {
    let dir = tempdir()?;
    let db_path = dir.path().join("kaizoku-revisions.db");
    let manga_root = dir.path().join("media/manga");
    let seed_dir = dir.path().join("downloads/seeds");
    std::fs::create_dir_all(&manga_root)?;
    std::fs::create_dir_all(&seed_dir)?;

    let proofs = Arc::new(Mutex::new(HashMap::new()));
    let open = || -> Result<(Database, MediaManager)> {
        let db = Database::open(&db_path)?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                book_root: dir.path().join("media/books"),
                discovery_roots: vec![dir.path().join("media")],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        install_sha_proof_validator(&mgr, Arc::clone(&proofs));
        Ok((db, mgr))
    };

    let (db, mgr) = open()?;
    let (item, _) = seed_manga_with_two_languages(&mgr, manga_root).await?;

    // Publish verified rev 1 of Chapter 1 (EN).
    let rev1_src = seed_dir.join("ch1-en-rev1.cbz");
    let rev1_bytes = b"PK\x03\x04example-manga-ch1-en-rev1-verified";
    write_file_with_proof(
        &rev1_src,
        rev1_bytes,
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    let rev1_res = mgr
        .import_catalog_occurrences(
            &item.id,
            &rev1_src,
            "cbz-en-r1",
            None,
            &["manga-ch1-en".to_string()],
        )
        .await?;
    assert_eq!(std::fs::read(&rev1_res.dest_path)?, rev1_bytes);

    // 1. Failed translation upgrade: wrong language (`es` targeting `en` slot).
    let wrong_lang_src = seed_dir.join("ch1-wrong-lang-rev2.cbz");
    write_file_with_proof(
        &wrong_lang_src,
        b"PK\x03\x04example-manga-ch1-es-misrouted",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1".into()),
            volume: None,
            language_iso: Some("es".into()),
        }),
        &proofs,
    )?;
    assert!(mgr
        .import_catalog_occurrences(
            &item.id,
            &wrong_lang_src,
            "cbz-en-r2-wrong-lang",
            None,
            &["manga-ch1-en".to_string()],
        )
        .await
        .is_err());

    // 2. Failed page-proof upgrade (missing page / unverified archive never registered in proofs).
    let missing_page_src = seed_dir.join("ch1-en-rev2-missing-page.cbz");
    std::fs::write(&missing_page_src, b"PK\x03\x04corrupt-missing-page-cbz")?;
    assert!(mgr
        .import_catalog_occurrences(
            &item.id,
            &missing_page_src,
            "cbz-en-r2-missing-page",
            None,
            &["manga-ch1-en".to_string()],
        )
        .await
        .is_err());

    // 3. Failed chapter mismatch upgrade (`number: "2"` targeting `manga-ch1-en`).
    let wrong_num_src = seed_dir.join("ch1-en-rev2-wrong-num.cbz");
    write_file_with_proof(
        &wrong_num_src,
        b"PK\x03\x04example-manga-ch2-en-misrouted",
        Some(ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("2".into()),
            volume: None,
            language_iso: Some("en".into()),
        }),
        &proofs,
    )?;
    assert!(mgr
        .import_catalog_occurrences(
            &item.id,
            &wrong_num_src,
            "cbz-en-r2-wrong-num",
            None,
            &["manga-ch1-en".to_string()],
        )
        .await
        .is_err());

    // Drop handles and reopen SQLite to confirm rev 1 survived every failed upgrade intact.
    drop((mgr, db));
    let (db2, _mgr2) = open()?;
    let files = db2.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].id, rev1_res.media_file_id);
    assert_eq!(files[0].path, rev1_res.dest_path);
    assert_eq!(std::fs::read(&rev1_res.dest_path)?, rev1_bytes);
    let cov = db2.catalog_coverage(&item.id).await?;
    assert!(cov.covered.contains("manga-ch1-en"));
    assert!(!cov.covered.contains("manga-ch2-en"));
    assert!(!cov.covered.contains("manga-ch1-es"));

    Ok(())
}
