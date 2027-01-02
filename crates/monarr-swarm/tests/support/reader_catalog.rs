//! Synthetic releases shared by owner tests and the socket comparison.
use monarr_swarm::catalog::{ReleaseManifest, ReleaseManifestPayload};
use monarr_swarm_crypto::SwarmSigningKey;
use serde_json::json;

pub fn manifests() -> Vec<ReleaseManifest> {
    let key = SwarmSigningKey::generate().unwrap();
    (1..=5).map(|seq| {
        let title = format!("Orbit Survey {seq}");
        let payload: ReleaseManifestPayload = serde_json::from_value(json!({
            "log_seq":seq, "info_hash_v1":format!("{seq:040x}"), "info_hash_v2":format!("{seq:064x}"),
            "raw_info_sha256":format!("{seq:064x}"), "title":title, "clean_title":title,
            "category":2040, "media_kind":"tv", "season":1, "episode":seq,
            "total_bytes":1024, "piece_length":16384, "private":1,
            "info_source":"MONARR-SWARM:fixture",
            "files":[{"rel_path":"private-fixture-file.mkv", "length":1024, "pieces_root":"aa".repeat(32)}],
            "uploader_id":"private-fixture-uploader", "published_at":"2026-01-01T00:00:00Z"
        })).unwrap();
        ReleaseManifest::sign(&key, &"42".repeat(32), payload).unwrap()
    }).collect()
}
