//! A private, loopback-only rehearsal. The wallet receives evidence from
//! two SwarmNoise observers. The measurement uses only the existing seed.
pub mod external;
pub mod operator;
mod received;
use crate::journal::{Entry, Journal};
use chrono::Utc;
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, TransferAction, TransferBackend, TransferSource,
    TransferState,
};
use monarr_maker::build_swarm_torrent;
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_swarm::{
    catalog::{
        verify_torrent_for_manifest, ManifestFileEntry, ReleaseManifest, ReleaseManifestPayload,
    },
    open_seed_nofollow,
    peer_transport::{RescueProbe, SwarmPeerTransport, SwarmTransportIdentity},
    rewards::{allocation::Review, prefix_commitment, Award, Grant, Member, Policy, PolicyTerms},
    CatalogReleaseInput, SwarmCatalogDb, SwarmConfig, SwarmModule,
};
use monarr_swarm_crypto::SwarmSigningKey;
use monarr_swarm_econ::{mint::rescue_supplement_mbp_per_hour, SubnetPrefix};
use operator::ServiceIssuer;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const NAME: &str = "synthetic-service.mkv";
const SIZE: u64 = 65 * 1024 * 1024 + 73;

pub(crate) fn service_value(suffix: &str) -> Option<String> {
    let key = format!("MYCELIUM_SERVICE_{suffix}");
    if received::enabled() {
        received::value(&key)
    } else {
        std::env::var(key).ok()
    }
}

pub(crate) fn publish_received(
    input: &Path,
    swarm_id: &str,
    uploader_id: &str,
    signer: &SwarmSigningKey,
) {
    received::publish(input, swarm_id, uploader_id, signer);
}

fn batch_enabled(integrated: bool) -> bool {
    let batch = std::env::var("MYCELIUM_BATCH_REWARD").as_deref() == Ok("1");
    assert!(!batch || integrated);
    batch
}

fn generate(path: &Path) {
    let mut out = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    let mut block = [0x5a; 16 * 1024];
    for i in 0..SIZE / block.len() as u64 {
        block[..8].copy_from_slice(&i.to_le_bytes());
        out.write_all(&block).unwrap();
    }
    out.write_all(&[0x76; 73]).unwrap();
    out.sync_all().unwrap();
}

fn digest(mut file: &File) -> [u8; 32] {
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buffer).unwrap();
        if n == 0 {
            return hash.finalize().into();
        }
        hash.update(&buffer[..n]);
    }
}

// Independently enrolled responders can act only for the three synthetic
// objects bound by their own profile. Never use an environment-supplied
// owner to choose the slot that the outage exercise will detach.
async fn signed_pack(
    profile: &Path,
    actor: &Member,
    socket: &Path,
    files: &[serde_json::Value],
) -> Vec<Entry> {
    let dir = std::env::current_dir().unwrap();
    let fixture = dir.parent().unwrap().parent().unwrap().join("service");
    assert_eq!(profile, dir.join("profile"));
    assert_eq!(profile.canonicalize().unwrap(), profile);
    assert_eq!(socket, fixture.join("store/s"));
    assert_eq!(socket.canonicalize().unwrap(), socket);
    let journal = Journal::open(profile).unwrap();
    assert_eq!(journal.profile(), actor.profile_id);
    assert_eq!(service_value("PROFILE").unwrap(), actor.profile_id);
    let pool = service_value("POOL").unwrap();
    assert!(journal.check_pin("storage", &pool).unwrap());
    let client = monarr_storage::payload::Client::new(socket);
    client.pin_pool(&pool).unwrap();
    let mut entries = Vec::new();
    assert_eq!(files.len(), 3);
    let paired = received::enabled();
    for (item, name) in files.iter().zip(["first.mkv", NAME, "third.mkv"]) {
        let id = journal.binding_id(item["sha256"].as_str().unwrap());
        let path = if paired {
            fixture.join("pool").join(format!("mycelium-{id}.bin"))
        } else {
            fixture.join("pool/Synthetic.S01").join(name)
        };
        assert_eq!(item["path"], path.to_str().unwrap());
        assert_eq!(path.canonicalize().unwrap(), path);
        let meta = path.symlink_metadata().unwrap();
        assert!(meta.is_file() && meta.nlink() == 1);
        let entry = journal.load(&id).unwrap().unwrap();
        let receipt = entry.active().unwrap();
        if !paired {
            assert_eq!(entry.source, format!("bind:{}", receipt.object_id));
            assert!(entry.paired.is_none() && !entry.paired_source());
        }
        assert_eq!(entry.pool, pool);
        assert_eq!(item["owner"], entry.owner());
        assert_eq!(item["object_id"], receipt.object_id);
        assert_eq!(item["sha256"], receipt.sha256);
        assert_eq!(item["size"], receipt.size);
        assert_eq!(item["device"], meta.dev());
        assert_eq!(item["inode"], meta.ino());
        let object = client.inspect(&entry.owner()).await.unwrap();
        assert!(receipt.matches(&object));
        assert_eq!(
            (object.device, object.inode, object.size),
            (meta.dev(), meta.ino(), meta.len())
        );
        assert_eq!(object.bindings, 3);
        entries.push(entry);
    }
    if paired {
        received::verify_receipts(&journal, actor, &entries);
    }
    entries
}

// Journal::open authenticates the directory, storage pin, signed records
// and each receipt. Commit only to the stable values visible to the original
// control client, ordered by binding ID. Wallet restarts need no broker.
pub(crate) fn bindings_hash(journal: &Journal, actor: &Member, grant: &Grant) -> String {
    let profile = actor.profile_id.as_str();
    assert_eq!(actor.member_id, grant.member_id);
    assert_eq!(actor.member_key, grant.member_key);
    assert_eq!(actor.swarm_id, grant.swarm_id);
    assert_eq!(journal.profile(), profile);
    let pack = grant.pack.unwrap();
    assert_eq!((pack.file_count, pack.file_index), (3, 1));
    let entries = journal.list("", 4, None).unwrap();
    assert_eq!(entries.len(), 3);
    // The restarted wallet has no lab environment. Determine the origin
    // from signed journal records, and refuse a mixed or incomplete pack.
    let paired = entries
        .iter()
        .any(|e| e.paired_source() || e.paired.is_some());
    if paired {
        received::verify_coverage(journal, actor, grant, &entries);
    }
    let pool = &entries[0].pool;
    let mut selected = false;
    let mut rows = Vec::new();
    for entry in &entries {
        let receipt = entry.active().unwrap();
        assert_eq!(&entry.pool, pool);
        if !paired {
            assert_eq!(entry.source, format!("bind:{}", receipt.object_id));
        }
        assert_eq!(receipt.public_key, profile);
        if receipt.sha256 == grant.edition_id {
            assert_eq!(receipt.pieces_root, grant.pieces_root);
            assert_eq!(receipt.size, grant.size_bytes);
            selected = true;
        }
        rows.push(serde_json::json!([
            entry.id,
            receipt.object_id,
            receipt.sha256,
            receipt.pieces_root,
            receipt.size,
            receipt.signature
        ]));
    }
    assert!(selected);
    let evidence = serde_json::to_vec(&(profile, pool, rows)).unwrap();
    hex::encode(Sha256::digest(evidence))
}

fn release(
    meta: &TorrentMetainfo,
    swarm_id: &str,
    uploader_id: &str,
    signer: &SwarmSigningKey,
) -> ReleaseManifest {
    let files: Vec<_> = meta.files.iter().filter(|f| !f.is_padding).collect();
    let payload = ReleaseManifestPayload {
        log_seq: 1,
        info_hash_v1: meta.info_hash_v1_hex.clone(),
        info_hash_v2: meta.info_hash_v2_hex.clone().unwrap(),
        raw_info_sha256: meta.info_hash_v2_hex.clone().unwrap(),
        title: "Synthetic Service".into(),
        clean_title: "synthetic service".into(),
        category: 2040,
        media_kind: if files.len() > 1 { "tv" } else { "movie" }.into(),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season: (files.len() > 1).then_some(1),
        episode: None,
        year: None,
        mediainfo: Default::default(),
        tags: vec!["synthetic".into()],
        total_bytes: files.iter().map(|f| f.length).sum(),
        piece_length: meta.piece_length,
        private: 1,
        info_source: meta.source.clone().unwrap(),
        files: files
            .into_iter()
            .map(|file| ManifestFileEntry {
                rel_path: file.relative_path.to_str().unwrap().to_owned(),
                length: file.length,
                pieces_root: hex::encode(file.pieces_root.unwrap()),
            })
            .collect(),
        uploader_id: uploader_id.to_owned(),
        published_at: Utc::now(),
        is_freeleech: true,
        bounty_milli: 1000,
        fulfills_request_id: None,
        supersedes: None,
    };
    let signed = ReleaseManifest::sign(signer, swarm_id, payload).unwrap();
    signed.verify(&signer.public_key_bytes(), swarm_id).unwrap();
    signed
}

// Verify the signed release against the actual private metainfo before
// installing the catalog row that the wallet will check at settlement.
async fn catalog(
    db: &SwarmCatalogDb,
    raw: &[u8],
    meta: &TorrentMetainfo,
    signed: &ReleaseManifest,
) -> CatalogReleaseInput {
    verify_torrent_for_manifest(signed.payload(), raw).unwrap();
    let entry = signed
        .payload()
        .to_catalog_release_input(
            String::from_utf8(signed.to_bounded_json().unwrap()).unwrap(),
            signed.publisher_sig_b64().into(),
        )
        .unwrap();
    db.upsert_release(entry.clone()).await.unwrap();
    let hits = db.search_fts("synthetic".into(), 2).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].info_hash_v1, meta.info_hash_v1_hex);
    assert_eq!(hits[0].quarantined_state, "active");
    entry
}

async fn transport(module: &SwarmModule, id: SwarmTransportIdentity) -> SwarmPeerTransport {
    let backend = module.ensure_opened().await.unwrap();
    SwarmPeerTransport::new(
        id,
        module.paths().clone(),
        module.config(),
        backend.swarm_db().clone(),
        backend.catalog_db().clone(),
    )
    .unwrap()
}

// The Python fixture owns the disposable storage process. Both barriers
// run outside the measured interval, with the two tracker peers still live.
async fn storage_barrier(dir: &Path, event: &str) {
    crate::allocation::write_document(dir, &format!("{event}-request"), b"1", false).unwrap();
    let ack = dir.join(format!("{event}-confirmed"));
    tokio::time::timeout(Duration::from_secs(30), async {
        while !ack.try_exists().unwrap() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("storage fixture did not acknowledge barrier");
}

// Use the normal encrypted bitfield and piece protocol as well as the
// observation protocol. This peer only holds one tail piece in memory.
async fn read_tail(
    observer: &SwarmTransportIdentity,
    server: &SwarmTransportIdentity,
    address: std::net::SocketAddr,
    meta: &TorrentMetainfo,
    available: bool,
    neighbors: bool,
) {
    use monarr_bt::swarm_noise::{connect_swarm_noise, StaticSwarmTrustVerifier};
    use monarr_swarm::peer_transport::{
        read_transport_frame, verify_piece_bytes, write_transport_frame, TransportFrame::*,
    };
    let mut trusted = StaticSwarmTrustVerifier::new(observer.witness_roster.clone());
    trusted.bind_member(&server.member_id, server.local_signer.public_key_bytes());
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut wire = connect_swarm_noise(
        tcp,
        false,
        &observer.to_noise_config(),
        &trusted,
        Utc::now(),
    )
    .await
    .unwrap();
    let hash = meta.info_hash_v1_hex.clone();
    write_transport_frame(
        &mut wire,
        &RequestBitfield {
            info_hash_v1: hash.clone(),
        },
    )
    .await
    .unwrap();
    let bits = read_transport_frame(&mut wire).await.unwrap();
    if available {
        assert!(
            matches!(bits, HaveBitfield{piece_count,info_hash_v1,..} if piece_count as usize==meta.pieces_v1.len() && info_hash_v1==hash)
        );
    } else {
        assert!(matches!(bits, Error { .. }));
    }
    let last = u32::try_from(meta.pieces_v1.len() - 1).unwrap();
    let pack = meta.files.len() > 1;
    let selected = if pack { last - 1 } else { last };
    let indices = if neighbors && pack {
        vec![0, selected, last]
    } else {
        vec![selected]
    };
    for index in indices {
        write_transport_frame(
            &mut wire,
            &RequestPiece {
                info_hash_v1: hash.clone(),
                piece_index: index,
            },
        )
        .await
        .unwrap();
        let reply = read_transport_frame(&mut wire).await.unwrap();
        if !available {
            assert!(matches!(reply, Error{code,..} if code=="PIECE_REFUSED"));
            continue;
        }
        let PieceData {
            info_hash_v1,
            piece_index,
            data,
        } = reply
        else {
            panic!("missing episode piece")
        };
        assert_eq!(info_hash_v1, hash);
        assert_eq!(piece_index, index);
        verify_piece_bytes(meta, index, &data).unwrap();
        if pack && index == 0 {
            assert_eq!(data.len(), meta.piece_length as usize);
            assert_eq!(&data[..1031], &[0x11; 1031]);
            assert!(data[1031..].iter().all(|b| *b == 0));
        } else if pack && index == last {
            assert_eq!(data, [0x33; 2003]);
        } else if pack {
            let tail = (SIZE % meta.piece_length) as usize;
            assert_eq!(data.len(), meta.piece_length as usize);
            assert_eq!(&data[tail - 73..tail], &[0x76; 73]);
            assert!(data[tail..].iter().all(|b| *b == 0));
        } else {
            assert_eq!(&data[data.len() - 73..], &[0x76; 73]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn measure(
    swarm: &Arc<SwarmModule>,
    seeder: SwarmTransportIdentity,
    observers: [SwarmTransportIdentity; 2],
    actor: &Member,
    issuer: &ServiceIssuer,
    witnesses: &[external::Witness; 2],
    authority_key: String,
    scratch: &Path,
    auth: &crate::auth::Auth,
    mail: &crate::mail_lab::MailLab,
) -> (Policy, Review, CatalogReleaseInput) {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    assert!(scratch.is_absolute());
    monarr_storage::payload::guard_legacy_path(scratch).unwrap();
    crate::local::check_dir(scratch, crate::local::uid().unwrap(), true).unwrap();
    let work = scratch.join("service-probe");
    fs::DirBuilder::new().mode(0o700).create(&work).unwrap();
    assert_eq!(seeder.member_id, actor.member_id);
    assert_eq!(seeder.local_signer.public_key_b64(), actor.member_key);
    assert_eq!(issuer.public_key_b64(), actor.issuer_key);
    assert_ne!(observers[0].member_id, observers[1].member_id);
    let env = |name: &str| service_value(name).unwrap();
    let socket = service_value("SOCKET").map(std::path::PathBuf::from);
    let managed = socket.is_some();
    let pack =
        service_value("PACK").map(|j| serde_json::from_str::<Vec<serde_json::Value>>(&j).unwrap());
    let independent = witnesses.iter().all(|w| w.external.is_some());
    let paired = received::enabled();
    assert!(!paired || (independent && managed && pack.is_some()));
    assert!(witnesses
        .iter()
        .all(|w| w.external.is_some() == independent));
    let profile = swarm.paths().root();
    let signed = if independent {
        let files = pack.as_deref().unwrap();
        let entries = signed_pack(profile, actor, socket.as_deref().unwrap(), files).await;
        let selected = entries[1].active().unwrap();
        assert_eq!(files[1]["path"], env("PATH"));
        assert_eq!(selected.object_id, env("OBJECT"));
        assert_eq!(selected.sha256, env("SHA256"));
        Some(entries)
    } else {
        None
    };
    let owner = signed.as_ref().map_or_else(
        || format!("mycelium:{}", "ab".repeat(16)),
        |entries| entries[1].owner(),
    );
    let (source, pinned) = if let Some(socket) = &socket {
        assert_eq!(owner, env("OWNER"));
        let path = std::path::PathBuf::from(env("PATH"));
        let client = monarr_storage::payload::Client::new(socket);
        client.pin_pool(&env("POOL")).unwrap();
        let fd = client.pin(&owner).await.unwrap();
        let m = path.symlink_metadata().unwrap();
        let stat = fd.metadata().unwrap();
        assert_eq!((m.dev(), m.ino()), (stat.dev(), stat.ino()));
        (path, fd)
    } else {
        let path = work.join(NAME);
        generate(&path);
        let fd = File::open(&path).unwrap();
        (path, fd)
    };
    let old = pinned.metadata().unwrap();
    assert_eq!((old.len(), old.nlink()), (SIZE, 1));
    let original = digest(&pinned);
    let is_pack = pack.is_some();
    let input = if let Some(files) = &pack {
        assert!(managed);
        assert_eq!(files.len(), 3);
        assert_eq!(files[1]["path"], source.to_str().unwrap());
        source.parent().unwrap().to_owned()
    } else {
        source.clone()
    };
    // Never rebuild an incoming release from the recipient's storage paths.
    // Rebuilding would change its entropy, file names and both info hashes.
    let (torrent, published) = if paired {
        let (raw, manifest) = received::publication(actor, signed.as_ref().unwrap());
        (raw, Some(manifest))
    } else {
        let built =
            build_swarm_torrent(input, &actor.swarm_id[..16], "Monarr-Swarm/1.0".into()).unwrap();
        (built.bytes, None)
    };
    let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
    assert!(meta.is_private && meta.pieces_v1.len() >= 8);
    let real: Vec<_> = meta.files.iter().filter(|f| !f.is_padding).collect();
    let selected = if let Some(files) = &pack {
        assert_eq!(real.len(), 3);
        for (f, item) in real.iter().zip(files) {
            assert_eq!(f.length, item["size"].as_u64().unwrap());
            if !paired {
                assert_eq!(
                    f.relative_path.file_name(),
                    Path::new(item["path"].as_str().unwrap()).file_name()
                );
            }
        }
        if let Some(entries) = &signed {
            for (file, entry) in real.iter().zip(entries) {
                assert_eq!(
                    hex::encode(file.pieces_root.unwrap()),
                    entry.active().unwrap().pieces_root
                );
            }
        }
        assert_eq!(meta.files.len(), 5);
        assert_eq!(meta.files.iter().filter(|f| f.is_padding).count(), 2);
        real[1]
    } else {
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.total_size, SIZE);
        real[0]
    };
    assert_eq!(selected.length, SIZE);
    let hash = &meta.info_hash_v1_hex;
    // Keep the general transport used for outage and piece tests isolated
    // from the standalone profile. Its catalog must start entirely empty.
    let recipient = swarm;
    let auxiliary;
    let swarm = if independent {
        assert!(recipient
            .ensure_opened()
            .await
            .unwrap()
            .catalog_db()
            .search_fts("synthetic".into(), 2)
            .await
            .unwrap()
            .is_empty());
        auxiliary = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: work.join("auxiliary"),
                auto_ingest: false,
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::new(8),
        ));
        &auxiliary
    } else {
        swarm
    };
    let seeds = swarm.paths().seeds_dir().join(hash);
    let backend = swarm.ensure_opened().await.unwrap();
    if !managed {
        fs::DirBuilder::new().mode(0o700).create(&seeds).unwrap();
        fs::hard_link(&source, seeds.join(NAME)).unwrap();
    }
    let manifest = published.unwrap_or_else(|| {
        release(
            &meta,
            &actor.swarm_id,
            &actor.member_id,
            &seeder.local_signer,
        )
    });
    let entry = catalog(backend.catalog_db(), &torrent, &meta, &manifest).await;

    let peer_key = seeder.local_signer.public_key_bytes();
    let mut server = transport(swarm, seeder.clone()).await;
    if let Some(socket) = &socket {
        assert_eq!(hex::encode(original), env("SHA256"));
        let dir = work.join("approved");
        crate::local::check_dir(&dir, crate::local::uid().unwrap(), true).unwrap();
        let mut approval = serde_json::json!([{
            "swarm_id":actor.swarm_id, "member_id":actor.member_id, "pool_id":env("POOL"),
            "owner":owner, "object_id":env("OBJECT"), "device":old.dev(), "inode":old.ino(),
            "sha256":env("SHA256"), "info_hash_v1":hash, "info_hash_v2":meta.info_hash_v2_hex,
        }]);
        if let Some(files) = &pack {
            let map = approval[0].as_object_mut().unwrap();
            let fields = ["owner", "object_id", "device", "inode", "sha256"];
            for key in fields {
                map.remove(key);
            }
            let pins: Vec<_> = files
                .iter()
                .map(|f| {
                    let mut pin = serde_json::json!({});
                    for key in fields {
                        pin[key] = f[key].clone();
                    }
                    pin
                })
                .collect();
            map.insert("files".into(), pins.into());
        }
        if is_pack {
            // A valid broker handle for the wrong episode must not be enough.
            let bad = work.join("swapped");
            crate::local::check_dir(&bad, crate::local::uid().unwrap(), true).unwrap();
            let mut swapped = approval.clone();
            swapped[0]["files"].as_array_mut().unwrap().swap(0, 2);
            crate::allocation::write_document(
                &bad,
                "approvals.json",
                &serde_json::to_vec(&swapped).unwrap(),
                false,
            )
            .unwrap();
            crate::allocation::write_document(&bad, &format!("{hash}.torrent"), &torrent, false)
                .unwrap();
            assert!(swarm
                .stage_broker_seeds(&mut server, socket, &bad)
                .await
                .is_err());
            assert!(backend.get_transfer(hash).await.unwrap().is_none());
        }
        crate::allocation::write_document(
            &dir,
            "approvals.json",
            &serde_json::to_vec(&approval).unwrap(),
            false,
        )
        .unwrap();
        crate::allocation::write_document(&dir, &format!("{hash}.torrent"), &torrent, false)
            .unwrap();
        assert_eq!(
            swarm
                .stage_broker_seeds(&mut server, socket, &dir)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            backend.get_transfer(hash).await.unwrap().unwrap().state,
            TransferState::Paused
        );
    }
    let server = Arc::new(server);
    let address = server.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    backend.attach_live_transport(Arc::clone(&server)).await;
    let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent.clone()));
    req.paused = true;
    if managed {
        assert!(backend.add_transfer(req).await.is_err());
    } else {
        backend.add_transfer(req).await.unwrap();
    }
    backend
        .control_transfer(hash, TransferAction::Recheck, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    let info = backend.get_transfer(hash).await.unwrap().unwrap();
    assert_eq!(info.state, TransferState::Seeding);
    assert_eq!(info.pieces_have, info.pieces_num);

    let now = Utc::now().timestamp();
    let integrated = std::env::var("MYCELIUM_INTEGRATED_REWARD").as_deref() == Ok("1");
    let batch = batch_enabled(integrated);
    if integrated {
        assert!(independent && is_pack);
        assert_eq!(std::env::var("LAB_SCHEDULED_REWARD").as_deref(), Ok("1"));
    }
    let terms = PolicyTerms {
        swarm_id: actor.swarm_id.clone(),
        issuer_key: actor.issuer_key.clone(),
        authority_key: authority_key.clone(),
        witness_keys: witnesses
            .iter()
            .map(external::Witness::public_key)
            .collect(),
        valid_from: now - 5,
        // Leave room for review without extending the actual service term.
        expires_at: now + 300 + if integrated { 2 * 86400 } else { 0 },
        posting_allowed: true,
        require_coverage: independent,
        member_daily_mbp: 5000,
        subnet_daily_mbp: 10000,
        swarm_daily_mbp: 20000,
    };
    let policy = issuer.policy(terms).await;
    let grant = Grant {
        reservation_id: Uuid::new_v4().simple().to_string(),
        policy_digest: policy.terms.commitment().unwrap(),
        member_id: actor.member_id.clone(),
        member_key: actor.member_key.clone(),
        swarm_id: actor.swarm_id.clone(),
        edition_id: hex::encode(original),
        generation: meta.info_hash_v2_hex.clone().unwrap(),
        info_hash_v1: hash.clone(),
        pieces_root: hex::encode(selected.pieces_root.unwrap()),
        size_bytes: SIZE,
        piece_bytes: meta.piece_length.try_into().unwrap(),
        pack: is_pack.then_some(monarr_swarm::rewards::PackSelection {
            file_index: 1,
            first_piece: 1,
            file_count: 3,
            total_bytes: SIZE + 1031 + 2003,
        }),
        audio_or_ebook: false,
        // The fixture accepts only this exact budget. A different planner
        // result stops the exercise before a witness can be assigned.
        bonus_limit_mbp: batch.then_some(1),
        // Only the separate issuer path has two independently assigned jobs,
        // an active catalog and signed member receipts for every file.
        coverage_v1: signed.as_ref().map(|entries| {
            use monarr_swarm::rewards::{CoverageFile, EditionCoverage};
            let files: Vec<_> = entries
                .iter()
                .map(|entry| {
                    let receipt = entry.active().unwrap();
                    CoverageFile {
                        edition_id: receipt.sha256.clone(),
                        pieces_root: receipt.pieces_root.clone(),
                        size_bytes: receipt.size,
                    }
                })
                .collect();
            let mut ordered: Vec<_> = files.iter().collect();
            ordered.sort_unstable_by_key(|file| &file.edition_id);
            let budget_id = hex::encode(Sha256::digest(
                monarr_swarm_crypto::canonical_json_bytes(&ordered).unwrap(),
            ));
            EditionCoverage { budget_id, files }
        }),
        verified_at_acceptance: 1,
        subnet_tag: prefix_commitment(&actor.swarm_id, &SubnetPrefix::v4(8, 8, 8)).unwrap(),
        accepted_at: now,
        qualified_at: now,
        term_end: now + 180,
    };
    let approval = issuer.probe(grant.clone(), false).await;
    if integrated {
        // No paid observation, assignment or auxiliary probe may precede
        // the recipient's verification of the offline authority's hold.
        let funding = issuer.fund(actor, &grant, &seeder.local_signer, &authority_key);
        if batch {
            // The daemon owns an exclusive journal only during the offer.
            // Release it before the independent binding checks below.
            Box::pin(operator::with_member_cli(recipient, auth, funding)).await;
        } else {
            funding.await;
        }
    }
    let cancel = CancellationToken::new();
    let task = tokio::spawn(Arc::clone(&server).run_accept_loop(cancel.clone()));
    let mut checks = vec![];
    for (i, observer) in observers.into_iter().enumerate() {
        server
            .register_peer_pubkey(
                &observer.member_id,
                observer.local_signer.public_key_bytes(),
            )
            .await
            .unwrap();
        if let Some(socket) = &socket {
            if i == 0 {
                // Detach only the known synthetic Mycelium owner. A descriptor
                // still held by the lab and two tracker jobs do not authorize
                // Mycelium to read through that old binding.
                let fixture = std::env::current_dir()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("service");
                assert!(socket.canonicalize().unwrap().starts_with(&fixture));
                let root = fixture.join("pool");
                let expected_path = if paired {
                    let middle = &signed.as_ref().unwrap()[1];
                    root.join(format!("mycelium-{}.bin", middle.id))
                } else if is_pack {
                    root.join("Synthetic.S01").join(NAME)
                } else {
                    root.join(NAME)
                };
                assert_eq!(source, expected_path);
                let store = monarr_storage::payload::Client::new(socket);
                store.pin_pool(&env("POOL")).unwrap();
                let expected = store.inspect(&owner).await.unwrap();
                assert_eq!(expected.bindings, 3);
                assert_eq!(expected.sha256, grant.edition_id);
                assert_eq!(expected.object_id, env("OBJECT"));
                assert_eq!((expected.device, expected.inode), (old.dev(), old.ino()));
                if let Some(entries) = &signed {
                    assert!(entries[1].active().unwrap().matches(&expected));
                }
                assert!(server
                    .download_torrent_from_peer(address, hash, &torrent)
                    .await
                    .is_err());
                read_tail(&observer, &seeder, address, &meta, true, false).await;
                storage_barrier(&fixture, "outage").await;
                assert!(store.health().await.is_err());
                read_tail(&observer, &seeder, address, &meta, false, false).await;
                assert_eq!(
                    backend.get_transfer(hash).await.unwrap().unwrap().state,
                    TransferState::Paused
                );
                assert!(server.recheck_torrent(hash).await.is_err());
                storage_barrier(&fixture, "restart").await;
                assert_eq!(store.inspect(&owner).await.unwrap(), expected);
                read_tail(&observer, &seeder, address, &meta, false, false).await;
                backend
                    .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                    .await
                    .unwrap();
                read_tail(&observer, &seeder, address, &meta, true, false).await;
                let commitment = independent.then(|| {
                    let journal = Journal::open(profile).unwrap();
                    let binding = journal
                        .load(&journal.binding_id(&grant.edition_id))
                        .unwrap()
                        .unwrap();
                    assert_eq!(binding.owner(), owner);
                    assert!(binding.active().unwrap().matches(&expected));
                    bindings_hash(&journal, actor, &grant)
                });
                store.detach(&owner).await.unwrap();
                assert_eq!(
                    store.health().await.unwrap().bindings,
                    if is_pack { 8 } else { 2 }
                );
                read_tail(&observer, &seeder, address, &meta, false, false).await;
                let held = backend.get_transfer(hash).await.unwrap().unwrap();
                assert_eq!(held.state, TransferState::Paused);
                assert_eq!(held.pieces_have, Some(0));
                assert!(server.recheck_torrent(hash).await.is_err());
                assert_eq!(
                    backend.get_transfer(hash).await.unwrap().unwrap().state,
                    TransferState::Paused
                );
                let restored = store
                    .bind_if(&owner, &expected.object_id, &expected.sha256)
                    .await
                    .unwrap();
                assert_eq!(restored, expected);
                if let Some(before) = commitment {
                    let journal = Journal::open(profile).unwrap();
                    assert_eq!(bindings_hash(&journal, actor, &grant), before);
                    crate::allocation::write_document(
                        profile.parent().unwrap(),
                        "bindings.sha256",
                        before.as_bytes(),
                        false,
                    )
                    .unwrap();
                }
                // A fresh transport with no approval must not inherit the
                // stored approval simply because the broker is healthy again.
                read_tail(&observer, &seeder, address, &meta, false, false).await;
                let cold = transport(swarm, seeder.clone()).await;
                assert!(cold.recheck_torrent(hash).await.is_err());
                backend
                    .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                    .await
                    .unwrap();
                assert_eq!(
                    backend.get_transfer(hash).await.unwrap().unwrap().state,
                    TransferState::Seeding
                );
            }
            read_tail(&observer, &seeder, address, &meta, true, i == 1).await;
        }
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: work.join(format!("observer-{i}")),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::new(8),
        );
        let client = transport(&module, observer).await;
        client
            .register_peer_pubkey(&actor.member_id, peer_key)
            .await
            .unwrap();
        if i == 1 {
            // In batch mode prove the cap actually binds by earning at
            // least two whole mBP at the unchanged 167 mBP/hour rate.
            tokio::time::sleep(Duration::from_secs(if batch { 45 } else { 24 })).await;
        }
        let probe = RescueProbe {
            member: actor,
            policy: &policy,
            approval: &approval,
            deadline_ms: 1200,
        };
        if is_pack && i == 0 {
            // An ordinary request can span all episodes. Force out-of-order
            // grouping and a padded tail explicitly, independent of sampling.
            let last = u32::try_from(meta.pieces_v1.len() - 1).unwrap();
            let challenge = client
                .issue_pos_challenge_with_metainfo(
                    address,
                    &meta,
                    vec![last, 1, 0, last - 1, 2, 3, 4, 5],
                    5000,
                    &witnesses[i].auxiliary,
                )
                .await
                .unwrap();
            assert_eq!(challenge.outcome, "pass");
            assert_eq!(challenge.seeder_id, actor.member_id);
            let mut wrong = grant.clone();
            wrong.pack.as_mut().unwrap().first_piece = 0;
            let bad = issuer.probe(wrong, true).await;
            let misdirected = RescueProbe {
                member: actor,
                policy: &policy,
                approval: &bad,
                deadline_ms: 1200,
            };
            assert!(client
                .observe_rescue_service(address, &torrent, misdirected, &witnesses[i].auxiliary)
                .await
                .is_err());
        }
        let check = if let Some(worker) = &witnesses[i].external {
            assert_ne!(
                worker.applicant.witness_key,
                witnesses[i].auxiliary.public_key_b64()
            );
            worker
                .collect(
                    i,
                    &seeder,
                    issuer,
                    &torrent,
                    probe,
                    external::Host {
                        swarm: recipient,
                        manifest: entry.manifest_json.as_bytes(),
                        auth,
                        mail,
                        approved: &work.join("approved"),
                        socket: socket.as_ref().unwrap(),
                    },
                )
                .await
        } else {
            client
                .observe_rescue_service(address, &torrent, probe, &witnesses[i].auxiliary)
                .await
                .unwrap()
        };
        check.verify(&policy.terms, &grant, actor).unwrap();
        assert_eq!(check.observation.witness_key, witnesses[i].public_key());
        assert_eq!(check.observation.samples.len(), 8);
        assert_eq!(fs::read_dir(module.paths().seeds_dir()).unwrap().count(), 0);
        checks.push(check);
    }
    cancel.cancel();
    task.await.unwrap().unwrap();
    let closing = checks.pop().unwrap();
    let opening = checks.pop().unwrap();
    assert_ne!(
        opening.observation.challenge_id,
        closing.observation.challenge_id
    );
    let end = closing.observation.at;
    let elapsed = end - opening.observation.at;
    assert!(elapsed >= 24);
    let rate = grant.supplement_mbp_per_hour().unwrap();
    assert_eq!(rate, rescue_supplement_mbp_per_hour(SIZE, false, 1));
    assert_eq!(rate, 167);
    let earned = rate * elapsed / 3600;
    let authorized_mbp = earned.min(grant.bonus_limit_mbp.unwrap_or(i64::MAX));
    if batch {
        assert!(earned >= 2);
        assert_eq!(authorized_mbp, 1);
    }
    assert!(authorized_mbp > 0);

    let seed = if let Some(socket) = &socket {
        let client = monarr_storage::payload::Client::new(socket);
        client.pin_pool(&env("POOL")).unwrap();
        client.pin(&owner).await.unwrap()
    } else {
        open_seed_nofollow(&seeds, Path::new(NAME)).unwrap()
    };
    for m in [
        source.symlink_metadata().unwrap(),
        seed.metadata().unwrap(),
        pinned.metadata().unwrap(),
    ] {
        assert_eq!(
            (m.dev(), m.ino(), m.len(), m.nlink()),
            (old.dev(), old.ino(), SIZE, if managed { 1 } else { 2 })
        );
    }
    assert_eq!(digest(&seed), original);
    if managed {
        assert!(!seeds.try_exists().unwrap());
    } else {
        assert_eq!(fs::read_dir(&seeds).unwrap().count(), 1);
    }
    let award = Award {
        // The independent lab has one payment interval per reservation.
        id: grant.reservation_id.clone(),
        lease_id: actor.lease_id.clone(),
        profile_id: actor.profile_id.clone(),
        prior_service_seconds: 0,
        authorized_mbp,
        grant,
        opening,
        closing,
        approved_at: end,
        valid_until: end + 120,
        continuously_authorized: true,
        reviewed_full_edition: true,
        service_confirmed: true,
        member_used_mbp: 0,
        subnet_used_mbp: 0,
        swarm_used_mbp: 0,
    };
    (
        policy,
        Review {
            signature: match issuer {
                ServiceIssuer::Embedded(key) => key.sign_b64(&award.review_bytes().unwrap()),
                ServiceIssuer::Separate(_) => String::new(),
            },
            award,
        },
        entry,
    )
}
