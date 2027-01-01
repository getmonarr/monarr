//! Test-only bridge between the paired transfer and the service rehearsal.
//! A publishes once. B uses its own broker objects and proves service under
//! its own membership, retaining A's original torrent and release signature.
use super::{release, Entry, Grant, Journal, Member, ReleaseManifest, NAME, SIZE};
use crate::{allocation::write_document, issuer::read, permit::Permit};
use monarr_maker::build_swarm_torrent;
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_swarm::catalog::{verify_torrent_for_manifest, MAX_MANIFEST_BYTES};
use monarr_swarm_crypto::{
    certs::SwarmMemberCert, decode_ed25519_pubkey_b64, SigEnvelope, SwarmSigningKey,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const EPISODES: [(&str, u64); 3] = [("first.mkv", 1031), (NAME, SIZE), ("third.mkv", 2003)];
const TORRENT_LIMIT: u64 = 1024 * 1024;

pub(super) fn enabled() -> bool {
    std::env::var("MYCELIUM_SERVICE_RECEIVED").as_deref() == Ok("1")
}

fn lab() -> PathBuf {
    assert!(enabled());
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    let dir = std::env::current_dir().unwrap();
    assert!(dir.ends_with("recipient/award-lab"));
    crate::local::check_dir(&dir, crate::local::uid().unwrap(), false).unwrap();
    monarr_storage::payload::guard_legacy_path(&dir).unwrap();
    dir
}

pub(super) fn value(key: &str) -> Option<String> {
    let bytes = read(&lab(), "received.json", 96 * 1024).unwrap();
    let mut values: BTreeMap<String, String> = serde_json::from_slice(&bytes).unwrap();
    values.remove(key)
}

pub(super) fn publish(input: &Path, swarm: &str, uploader: &str, signer: &SwarmSigningKey) {
    let dir = lab();
    let incoming = dir.parent().unwrap().parent().unwrap().join("incoming");
    assert_eq!(input, incoming.join("pool/Synthetic.S01"));
    assert_eq!(input.canonicalize().unwrap(), input);
    assert_eq!(input.read_dir().unwrap().count(), EPISODES.len());
    for (name, length) in EPISODES {
        let m = input.join(name).symlink_metadata().unwrap();
        assert!(m.is_file() && m.nlink() == 1 && m.len() == length);
    }
    let raw = build_swarm_torrent(input.to_owned(), &swarm[..16], "Monarr-Swarm/1.0".into())
        .unwrap()
        .bytes;
    assert!(raw.len() as u64 <= TORRENT_LIMIT);
    let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
    let signed = release(&meta, swarm, uploader, signer);
    verify_torrent_for_manifest(signed.payload(), &raw).unwrap();
    write_document(&dir, "published.torrent", &raw, false).unwrap();
    write_document(
        &dir,
        "published.json",
        &signed.to_bounded_json().unwrap(),
        false,
    )
    .unwrap();
}

// Verify the publisher against A's independently issued access grant and
// the reciprocal transport pins actually recorded by B during the transfer.
pub(super) fn publication(actor: &Member, entries: &[Entry]) -> (Vec<u8>, ReleaseManifest) {
    let dir = lab();
    let sender = dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("incoming/sender");
    assert_eq!(sender.canonicalize().unwrap(), sender);
    let cfg: Value =
        serde_json::from_slice(&read(&sender, "capmail.json", 131072).unwrap()).unwrap();
    assert_eq!(cfg["issuer_key"], actor.issuer_key);
    assert_eq!(cfg["swarm_id"], actor.swarm_id);
    let issuer = decode_ed25519_pubkey_b64(&actor.issuer_key).unwrap();
    let access: SigEnvelope<Value> = serde_json::from_value(cfg["access"].clone()).unwrap();
    access
        .verify(
            &issuer,
            "monarr.mycelium.profile-access.v1",
            &actor.swarm_id,
        )
        .unwrap();
    let cert: SwarmMemberCert =
        serde_json::from_value(cfg["membership"]["certificate"].clone()).unwrap();
    let uploader = cert.cert_id.to_string();
    assert_eq!(access.payload["member_id"], uploader);
    assert_eq!(access.payload["member_key"], cert.member_ed25519_pubkey_b64);
    assert_ne!(uploader, actor.member_id);
    assert_ne!(cert.member_ed25519_pubkey_b64, actor.member_key);
    assert_ne!(access.payload["profile_id"], actor.profile_id);
    let scopes: Vec<String> = serde_json::from_value(access.payload["scopes"].clone()).unwrap();
    let permit: Permit = serde_json::from_value(cfg["transport_permit"].clone()).unwrap();
    permit.verify(&actor.issuer_key, &actor.swarm_id).unwrap();
    assert!(permit.export && !permit.receive);
    assert!(permit.binds(
        &access.signature_b64,
        access.payload["peer_sha256"].as_str(),
        &scopes,
        cert.expires_at
    ));
    let (context, _) = entries[0].paired_receipt().unwrap();
    let (local, remote, _, isolated): (&str, &str, &str, bool) =
        serde_json::from_str(&context.tls).unwrap();
    assert!(!isolated && permit.local_sha256 == remote && permit.peer_sha256 == local);

    let raw = read(&dir, "published.torrent", TORRENT_LIMIT)
        .unwrap()
        .to_vec();
    let bytes = read(&dir, "published.json", MAX_MANIFEST_BYTES as u64).unwrap();
    let signed = ReleaseManifest::from_bounded_json(&bytes).unwrap();
    let publisher = decode_ed25519_pubkey_b64(&cert.member_ed25519_pubkey_b64).unwrap();
    signed.verify(&publisher, &actor.swarm_id).unwrap();
    assert_eq!(signed.payload().uploader_id, uploader);
    assert_eq!(signed.to_bounded_json().unwrap(), bytes.as_slice());
    let meta = verify_torrent_for_manifest(signed.payload(), &raw).unwrap();
    let files: Vec<_> = meta.files.iter().filter(|f| !f.is_padding).collect();
    assert_eq!(files.len(), EPISODES.len());
    for (file, (name, size)) in files.into_iter().zip(EPISODES) {
        assert_eq!(file.relative_path.file_name().unwrap(), name);
        assert_eq!(file.length, size);
    }
    (raw, signed)
}

// Reuse the production transport subject. Lease renewal may replace the
// lease ID but never the swarm, issuer, membership or signing key.
pub(super) fn verify_receipts(journal: &Journal, actor: &Member, entries: &[Entry]) {
    let subject = crate::auth::Member {
        profile_id: actor.profile_id.clone(),
        member_id: actor.member_id.clone(),
        member_key: actor.member_key.clone(),
        swarm_id: actor.swarm_id.clone(),
        issuer_key: actor.issuer_key.clone(),
        lease_id: actor.lease_id.clone(),
    }
    .transport_subject();
    assert_eq!(entries.len(), 3);
    assert_eq!(journal.count().unwrap(), 3);
    assert_eq!(journal.list("", 4, None).unwrap().len(), 3);
    let mut unique = BTreeSet::new();
    let pool = &entries[0].pool;
    let (context, peer) = entries[0].paired_receipt().unwrap();
    assert_eq!(context.recipient, subject);
    decode_ed25519_pubkey_b64(peer).unwrap();
    let (local, remote, exporter, isolated): (&str, &str, &str, bool) =
        serde_json::from_str(&context.tls).unwrap();
    assert!(!isolated && local != remote && exporter != peer);
    for pin in [local, remote] {
        monarr_swarm_crypto::validate_hex32(pin, "tls").unwrap();
    }
    for (kind, value) in [
        ("recipient", subject.as_str()),
        ("peer", peer),
        ("tls", context.tls.as_str()),
        ("storage", pool.as_str()),
    ] {
        assert!(journal.check_pin(kind, value).unwrap());
    }
    for entry in entries {
        assert!(entry.source.starts_with("peer:"));
        assert_eq!(entry.paired_receipt(), Some((context, peer)));
        assert_eq!(&entry.pool, pool);
        let receipt = entry.active().unwrap();
        receipt.verify().unwrap();
        assert_eq!(receipt.public_key, actor.profile_id);
        assert!(unique.insert(&entry.id));
    }
}

pub(super) fn verify_coverage(journal: &Journal, actor: &Member, grant: &Grant, entries: &[Entry]) {
    verify_receipts(journal, actor, entries);
    let coverage = &grant.coverage_v1.as_ref().unwrap().files;
    assert_eq!(coverage.len(), entries.len());
    assert_eq!(coverage[1].edition_id, grant.edition_id);
    for (file, (_, size)) in coverage.iter().zip(EPISODES) {
        let entry = entries
            .iter()
            .find(|e| e.digest == file.edition_id)
            .unwrap();
        assert_eq!(file.size_bytes, size);
        assert_eq!(entry.size, size);
        assert_eq!(entry.active().unwrap().pieces_root, file.pieces_root);
    }
}
