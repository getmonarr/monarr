//! A trusted origin can compare a verified byte layout across tracker wrappers.
//! The digest is not an authorization. Admission always verifies the actual files.
use crate::{verified::Job, Result};
use monarr_bt::metainfo::{TorrentMetainfo, TorrentVersion};
use monarr_swarm_crypto::validate_hex32;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[cfg(test)]
mod tests;

pub(super) const MAX_FILES: usize = 100;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Check {
    pub job: String,
    pub metainfo: PathBuf,
    pub expected_pool: String,
    pub torrent_sha256: Option<String>,
    pub sha256s: Vec<String>,
    pub source_proof: Option<String>,
}

pub(super) fn torrent_digest(raw: &[u8], expected: Option<&str>) -> Result<String> {
    let digest = hex::encode(Sha256::digest(raw));
    if expected.is_some_and(|s| s != digest) {
        return Err("torrent_digest_mismatch");
    }
    Ok(digest)
}

fn file_digest(s: &str) -> Result<[u8; 32]> {
    validate_hex32(s, "sha256").map_err(|_| "invalid_file_digest")
}

// Fixed-width big-endian lengths delimit each vector. Include every file
// boundary and virtual zero span, even if all v1 pieces happen to match.
// Paths, tracker credentials and info hashes are deliberately absent.
fn digest(meta: &TorrentMetainfo, hashes: &[[u8; 32]]) -> Result<[u8; 32]> {
    if meta.pieces_v1.is_empty() || meta.protocol_version == TorrentVersion::V2 {
        return Err("v1_pieces_required");
    }
    let mut h = Sha256::new();
    h.update(b"monarrbt.pack-proof.v1\0");
    h.update(meta.piece_length.to_be_bytes());
    h.update((meta.pieces_v1.len() as u64).to_be_bytes());
    for piece in &meta.pieces_v1 {
        h.update(piece);
    }
    h.update((meta.files.len() as u64).to_be_bytes());
    let mut real = hashes.iter();
    for file in &meta.files {
        h.update([u8::from(file.is_padding)]);
        h.update(file.length.to_be_bytes());
        if !file.is_padding {
            h.update(real.next().ok_or("complete_file_map_required")?);
        }
    }
    if real.next().is_some() {
        return Err("complete_file_map_required");
    }
    Ok(h.finalize().into())
}

impl Check {
    pub(super) fn preview(&self, meta: &TorrentMetainfo, torrent_sha256: &str) -> Result<Value> {
        let format = match meta.protocol_version {
            TorrentVersion::V1 => "v1",
            TorrentVersion::V2 => "v2",
            TorrentVersion::Hybrid => "hybrid",
        };
        if self.sha256s.len() > MAX_FILES {
            return Err("pack_file_limit");
        }
        let hashes = self
            .sha256s
            .iter()
            .map(|s| file_digest(s))
            .collect::<Result<Vec<_>>>()?;
        let files = meta
            .files
            .iter()
            .filter(|f| !f.is_padding)
            .map(|f| json!({"size":f.length,"pieces_root":f.pieces_root.map(hex::encode)}))
            .collect::<Vec<_>>();
        if files.len() > MAX_FILES {
            return Err("pack_file_limit");
        }
        let expected = self
            .source_proof
            .as_deref()
            .map(|s| validate_hex32(s, "source_proof").map_err(|_| "invalid_source_proof"))
            .transpose()?;
        let proof_match = match expected {
            Some(proof) if meta.protocol_version != TorrentVersion::V2 => {
                Some(hashes.len() == files.len() && digest(meta, &hashes)? == proof)
            }
            _ => None,
        };
        Ok(
            json!({"ok":true,"pool_id":self.expected_pool,"torrent_sha256":torrent_sha256,
            "format":format,"files":files,"proof_match":proof_match}),
        )
    }
}

pub(super) fn proof(job: &Job) -> Result<Value> {
    let hashes = job
        .receipts
        .iter()
        .map(|r| file_digest(&r.sha256))
        .collect::<Result<Vec<_>>>()?;
    Ok(
        json!({"ok":true,"source_proof":hex::encode(digest(&job.meta, &hashes)?),
        "file_count":hashes.len()}),
    )
}
