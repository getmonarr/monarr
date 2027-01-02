//! Replicated signed `ReleaseManifest` catalog, Merkle-diff delta sync,
//! local `<5ms` FTS5 + B-tree search engine, and verified `.torrent` cache.

pub mod reader;
mod rescue;

use crate::backend::{
    strict_swarm_bt_config, validate_swarm_metainfo, SwarmConfig, SwarmPaths,
    SWARM_INFO_SOURCE_PREFIX, SWARM_MANIFEST_SCHEME,
};
use crate::db::{
    CatalogFileInput, CatalogReleaseInput, SwarmCatalogDb, DEFAULT_TORRENT_CACHE_MAX_BYTES,
};
use chrono::{DateTime, Utc};
use monarr_bt::config::BtNativeConfig;
use monarr_core::{MonarrError, Result};
use monarr_metainfo::bencode::decode_with_raw_info;
use monarr_metainfo::metainfo::{
    TorrentMetainfo, MAX_PIECE_LENGTH, MAX_TORRENT_BYTES, MIN_PIECE_LENGTH,
};
use monarr_swarm_crypto::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, validate_hex32, SigEnvelope, SwarmSigningKey,
    MAX_ENVELOPE_BYTES,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path};

/// Domain tag for signed [`ReleaseManifest`] envelopes.
pub const DOMAIN_RELEASE_MANIFEST: &str = "monarr.swarm.release_manifest.v1";
/// Domain tag for signed [`ReleaseTombstone`] envelopes.
pub const DOMAIN_RELEASE_TOMBSTONE: &str = "monarr.swarm.release_tombstone.v1";
/// Maximum serialized byte size for a signed `ReleaseManifest` or `ReleaseTombstone` (`16 KiB`).
pub const MAX_MANIFEST_BYTES: usize = MAX_ENVELOPE_BYTES;
/// Maximum items per Merkle-diff delta sync page.
pub const MAX_DELTA_LIMIT: usize = 250;
/// Maximum `.torrent` payload fetched on demand from mirrors (`16 MiB`).
pub const MAX_TORRENT_FETCH_BYTES: usize = MAX_TORRENT_BYTES;

/// Domain-separated hash of an empty catalog Merkle tree.
const EMPTY_MERKLE_DOMAIN: &[u8] = b"monarr.swarm.catalog_empty.v1";
/// Leaf hash prefix preventing second-preimage ambiguity with internal nodes.
const MERKLE_LEAF_PREFIX: u8 = 0x00;
/// Internal node hash prefix preventing second-preimage ambiguity with leaves.
const MERKLE_NODE_PREFIX: u8 = 0x01;

/// Maximum tokens kept after FTS5 query sanitization.
const MAX_FTS_TOKENS: usize = 16;
/// Maximum allowed `bounty_multiplier` expressed in thousandths (`100.0x`).
const MAX_BOUNTY_MILLI: u32 = 100_000;

/// Single file entry inside a signed [`ReleaseManifestPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFileEntry {
    pub rel_path: String,
    pub length: u64,
    /// BEP-52 SHA-256 `pieces root` in 64 lowercase hex characters (`""` only for 0-byte files).
    pub pieces_root: String,
}

/// Optional normalized MediaInfo metadata embedded in a signed [`ReleaseManifestPayload`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestMediaInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_group: Option<String>,
}

/// Canonical payload inside a signed [`ReleaseManifest`] (`<= 16 KiB` total envelope).
///
/// Uses integer `bounty_milli` (`1000 == 1.0x`) rather than `f64` so canonical JSON
/// transcripts are byte-identical across platforms for Ed25519 verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifestPayload {
    pub log_seq: u64,
    pub info_hash_v1: String,
    pub info_hash_v2: String,
    pub raw_info_sha256: String,
    pub title: String,
    pub clean_title: String,
    pub category: u32,
    pub media_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tvdb_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default)]
    pub mediainfo: ManifestMediaInfo,
    #[serde(default)]
    pub tags: Vec<String>,
    pub total_bytes: u64,
    pub piece_length: u64,
    /// Must strictly equal `1` (`private=1` BEP-27).
    pub private: u8,
    /// Must start with `"MONARR-SWARM:"` with a non-empty suffix and zero BTN/PTP domains.
    pub info_source: String,
    pub files: Vec<ManifestFileEntry>,
    pub uploader_id: String,
    pub published_at: DateTime<Utc>,
    #[serde(default)]
    pub is_freeleech: bool,
    #[serde(default = "default_bounty_milli")]
    pub bounty_milli: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulfills_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
}

fn default_bounty_milli() -> u32 {
    1_000
}

impl ReleaseManifestPayload {
    pub fn bounty_multiplier(&self) -> f64 {
        f64::from(self.bounty_milli) / 1000.0
    }

    pub fn tags_text(&self) -> String {
        self.tags.join(" ")
    }

    pub fn manifest_uri(&self) -> String {
        format!(
            "{SWARM_MANIFEST_SCHEME}swarm.local/manifests/{}",
            self.raw_info_sha256
        )
    }

    /// Enforce structural, BEP-52, and BTN/PTP isolation invariants fail-closed.
    pub fn validate(&self) -> Result<()> {
        if self.log_seq == 0 {
            return Err(MonarrError::Policy(
                "ReleaseManifest log_seq must be >= 1".into(),
            ));
        }
        validate_lower_hex_len(&self.info_hash_v1, 40, "info_hash_v1")?;
        validate_lower_hex_len(&self.info_hash_v2, 64, "info_hash_v2")?;
        validate_lower_hex_len(&self.raw_info_sha256, 64, "raw_info_sha256")?;

        validate_short_text(&self.title, "title", 512)?;
        validate_short_text(&self.clean_title, "clean_title", 512)?;
        validate_short_text(&self.uploader_id, "uploader_id", 128)?;
        if !matches!(
            self.media_kind.as_str(),
            "movie" | "tv" | "music" | "book" | "other"
        ) {
            return Err(MonarrError::Policy(format!(
                "ReleaseManifest unsupported media_kind '{}'",
                self.media_kind
            )));
        }
        if self.private != 1 {
            return Err(MonarrError::Policy(
                "ReleaseManifest rejected: private=1 is mandatory".into(),
            ));
        }
        validate_info_source_isolated(&self.info_source)?;
        if !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&self.piece_length)
            || !self.piece_length.is_power_of_two()
        {
            return Err(MonarrError::Policy(format!(
                "ReleaseManifest invalid BEP-52 piece_length {}",
                self.piece_length
            )));
        }
        if self.bounty_milli > MAX_BOUNTY_MILLI {
            return Err(MonarrError::Policy(format!(
                "ReleaseManifest bounty_milli {} exceeds ceiling {MAX_BOUNTY_MILLI}",
                self.bounty_milli
            )));
        }
        if let Some(ref imdb) = self.imdb_id {
            if !imdb.starts_with("tt")
                || imdb.len() < 4
                || imdb.len() > 20
                || !imdb[2..].bytes().all(|b| b.is_ascii_digit())
            {
                return Err(MonarrError::Policy(format!(
                    "ReleaseManifest invalid imdb_id '{imdb}'"
                )));
            }
        }
        if let Some(ref sup) = self.supersedes {
            validate_lower_hex_len(sup, 40, "supersedes")?;
        }
        if self.files.is_empty() {
            return Err(MonarrError::Policy(
                "ReleaseManifest must declare at least one file".into(),
            ));
        }
        let mut sum_bytes: u64 = 0;
        let mut seen_paths = BTreeSet::new();
        for f in &self.files {
            validate_manifest_rel_path(&f.rel_path)?;
            if !seen_paths.insert(f.rel_path.as_str()) {
                return Err(MonarrError::Policy(format!(
                    "ReleaseManifest duplicate file path '{}'",
                    f.rel_path
                )));
            }
            if f.length > 0 || !f.pieces_root.is_empty() {
                validate_lower_hex_len(&f.pieces_root, 64, "pieces_root")?;
            }
            sum_bytes = sum_bytes.checked_add(f.length).ok_or_else(|| {
                MonarrError::Policy("ReleaseManifest file lengths overflow u64".into())
            })?;
        }
        if sum_bytes != self.total_bytes {
            return Err(MonarrError::Policy(format!(
                "ReleaseManifest total_bytes ({}) != sum(files.length) ({sum_bytes})",
                self.total_bytes
            )));
        }
        if self.tags.len() > 32 {
            return Err(MonarrError::Policy(
                "ReleaseManifest exceeds 32 tags ceiling".into(),
            ));
        }
        for tag in &self.tags {
            validate_short_text(tag, "tag", 64)?;
        }
        Ok(())
    }

    pub fn to_catalog_release_input(
        &self,
        manifest_json: String,
        publisher_sig_b64: String,
    ) -> Result<CatalogReleaseInput> {
        self.validate()?;
        let files = self
            .files
            .iter()
            .enumerate()
            .map(|(idx, f)| CatalogFileInput {
                pieces_root_hex: f.pieces_root.clone(),
                file_index: i64::try_from(idx).unwrap_or(i64::MAX),
                rel_path: f.rel_path.clone(),
                length_bytes: i64::try_from(f.length).unwrap_or(i64::MAX),
            })
            .collect();
        Ok(CatalogReleaseInput {
            info_hash_v1: self.info_hash_v1.clone(),
            info_hash_v2: self.info_hash_v2.clone(),
            raw_info_sha256: self.raw_info_sha256.clone(),
            log_seq: i64::try_from(self.log_seq)
                .map_err(|_| MonarrError::Policy("log_seq overflows i64".into()))?,
            title: self.title.clone(),
            clean_title: self.clean_title.clone(),
            category: i64::from(self.category),
            media_kind: self.media_kind.clone(),
            imdb_id: self.imdb_id.clone(),
            tmdb_id: self.tmdb_id.and_then(|v| i64::try_from(v).ok()),
            tvdb_id: self.tvdb_id.and_then(|v| i64::try_from(v).ok()),
            season: self.season.map(i64::from),
            episode: self.episode.map(i64::from),
            year: self.year.map(i64::from),
            resolution: self.mediainfo.resolution.clone(),
            video_codec: self.mediainfo.video_codec.clone(),
            hdr_format: self.mediainfo.hdr_format.clone(),
            audio_codec: self.mediainfo.audio_codec.clone(),
            audio_channels: self.mediainfo.audio_channels.clone(),
            edition: self.mediainfo.edition.clone(),
            release_group: self.mediainfo.release_group.clone(),
            tags_text: self.tags_text(),
            total_bytes: i64::try_from(self.total_bytes).unwrap_or(i64::MAX),
            piece_length: i64::try_from(self.piece_length).unwrap_or(i64::MAX),
            file_count: i64::try_from(self.files.len()).unwrap_or(i64::MAX),
            uploader_id: self.uploader_id.clone(),
            published_at: self.published_at.to_rfc3339(),
            manifest_json,
            publisher_sig_b64,
            files,
        })
    }
}

/// Signed `ReleaseManifest` wire object (`<= 16 KiB` canonical `SigEnvelope`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub envelope: SigEnvelope<ReleaseManifestPayload>,
}

impl ReleaseManifest {
    /// Sign and validate a new `ReleaseManifest`, failing if serialized envelope exceeds `16 KiB`.
    pub fn sign(
        key: &SwarmSigningKey,
        swarm_id_hex: &str,
        payload: ReleaseManifestPayload,
    ) -> Result<Self> {
        payload.validate()?;
        let envelope = SigEnvelope::sign(key, DOMAIN_RELEASE_MANIFEST, swarm_id_hex, payload)
            .map_err(|e| MonarrError::Policy(format!("sign ReleaseManifest failed: {e}")))?;
        let manifest = Self { envelope };
        let _ = manifest.to_bounded_json()?;
        Ok(manifest)
    }

    pub fn payload(&self) -> &ReleaseManifestPayload {
        &self.envelope.payload
    }

    pub fn publisher_pubkey_b64(&self) -> &str {
        &self.envelope.signer_pubkey_b64
    }

    pub fn publisher_sig_b64(&self) -> &str {
        &self.envelope.signature_b64
    }

    pub fn to_bounded_json(&self) -> Result<Vec<u8>> {
        let bytes = canonical_json_bytes(self)
            .map_err(|e| MonarrError::Parse(format!("serialize ReleaseManifest: {e}")))?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(MonarrError::Policy(format!(
                "ReleaseManifest exceeds {} bytes (got {})",
                MAX_MANIFEST_BYTES,
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    pub fn from_bounded_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(MonarrError::Policy(format!(
                "ReleaseManifest exceeds {} bytes (got {})",
                MAX_MANIFEST_BYTES,
                bytes.len()
            )));
        }
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|e| MonarrError::Parse(format!("invalid ReleaseManifest JSON: {e}")))?;
        manifest.payload().validate()?;
        Ok(manifest)
    }

    /// Verify signature, domain tag, `swarm_id`, `<= 16 KiB` ceiling, and all payload invariants.
    pub fn verify(&self, expected_pubkey: &[u8; 32], swarm_id_hex: &str) -> Result<()> {
        let _ = self.to_bounded_json()?;
        self.envelope
            .verify(expected_pubkey, DOMAIN_RELEASE_MANIFEST, swarm_id_hex)
            .map_err(|e| MonarrError::Policy(format!("ReleaseManifest signature rejected: {e}")))?;
        self.envelope.payload.validate()
    }

    /// Compute the domain-separated Merkle leaf hash for this signed manifest.
    pub fn merkle_leaf_hash(&self) -> Result<[u8; 32]> {
        let env_bytes = self.to_bounded_json()?;
        let mut h = Sha256::new();
        h.update([MERKLE_LEAF_PREFIX]);
        h.update(b"manifest");
        h.update(self.envelope.payload.log_seq.to_be_bytes());
        h.update(Sha256::digest(&env_bytes));
        Ok(h.finalize().into())
    }
}

/// Signed `ReleaseTombstone` payload transitioning a release to `soft_quarantined` or `tombstoned`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseTombstonePayload {
    pub log_seq: u64,
    pub info_hash_v1: String,
    /// Must be `"soft_quarantined"` or `"tombstoned"`.
    pub quarantined_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstoned_by_hash: Option<String>,
    pub reason_code: String,
    pub issued_at: DateTime<Utc>,
}

impl ReleaseTombstonePayload {
    pub fn validate(&self) -> Result<()> {
        if self.log_seq == 0 {
            return Err(MonarrError::Policy(
                "ReleaseTombstone log_seq must be >= 1".into(),
            ));
        }
        validate_lower_hex_len(&self.info_hash_v1, 40, "info_hash_v1")?;
        if !matches!(
            self.quarantined_state.as_str(),
            "soft_quarantined" | "tombstoned"
        ) {
            return Err(MonarrError::Policy(format!(
                "ReleaseTombstone invalid quarantined_state '{}'",
                self.quarantined_state
            )));
        }
        if let Some(ref by) = self.tombstoned_by_hash {
            validate_lower_hex_len(by, 40, "tombstoned_by_hash")?;
        }
        validate_short_text(&self.reason_code, "reason_code", 128)?;
        Ok(())
    }
}

/// Signed `ReleaseTombstone` wire object (`<= 16 KiB` canonical `SigEnvelope`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseTombstone {
    pub envelope: SigEnvelope<ReleaseTombstonePayload>,
}

impl ReleaseTombstone {
    pub fn sign(
        key: &SwarmSigningKey,
        swarm_id_hex: &str,
        payload: ReleaseTombstonePayload,
    ) -> Result<Self> {
        payload.validate()?;
        let envelope = SigEnvelope::sign(key, DOMAIN_RELEASE_TOMBSTONE, swarm_id_hex, payload)
            .map_err(|e| MonarrError::Policy(format!("sign ReleaseTombstone failed: {e}")))?;
        let t = Self { envelope };
        let _ = t.to_bounded_json()?;
        Ok(t)
    }

    pub fn payload(&self) -> &ReleaseTombstonePayload {
        &self.envelope.payload
    }

    pub fn publisher_pubkey_b64(&self) -> &str {
        &self.envelope.signer_pubkey_b64
    }

    pub fn to_bounded_json(&self) -> Result<Vec<u8>> {
        let bytes = canonical_json_bytes(self)
            .map_err(|e| MonarrError::Parse(format!("serialize ReleaseTombstone: {e}")))?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(MonarrError::Policy(format!(
                "ReleaseTombstone exceeds {} bytes (got {})",
                MAX_MANIFEST_BYTES,
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    pub fn verify(&self, expected_pubkey: &[u8; 32], swarm_id_hex: &str) -> Result<()> {
        let _ = self.to_bounded_json()?;
        self.envelope
            .verify(expected_pubkey, DOMAIN_RELEASE_TOMBSTONE, swarm_id_hex)
            .map_err(|e| {
                MonarrError::Policy(format!("ReleaseTombstone signature rejected: {e}"))
            })?;
        self.envelope.payload.validate()
    }

    pub fn merkle_leaf_hash(&self) -> Result<[u8; 32]> {
        let env_bytes = self.to_bounded_json()?;
        let mut h = Sha256::new();
        h.update([MERKLE_LEAF_PREFIX]);
        h.update(b"tombstone");
        h.update(self.envelope.payload.log_seq.to_be_bytes());
        h.update(Sha256::digest(&env_bytes));
        Ok(h.finalize().into())
    }
}

/// Paginated Merkle-diff delta page served by keyless mirrors and verified client-side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogDeltaPage {
    pub from_seq: u64,
    pub to_seq: u64,
    pub merkle_head_hex: String,
    pub manifests: Vec<ReleaseManifest>,
    pub tombstones: Vec<ReleaseTombstone>,
}

/// Compute a binary SHA-256 Merkle root with domain separation (`0x00` leaf / `0x01` internal).
pub fn compute_merkle_root(leaves: &[[u8; 32]]) -> [u8; 32] {
    if leaves.is_empty() {
        return Sha256::digest(EMPTY_MERKLE_DOMAIN).into();
    }
    let mut level: Vec<[u8; 32]> = leaves.to_vec();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            let left = pair[0];
            let right = if pair.len() == 2 { pair[1] } else { pair[0] };
            let mut h = Sha256::new();
            h.update([MERKLE_NODE_PREFIX]);
            h.update(left);
            h.update(right);
            next.push(h.finalize().into());
        }
        level = next;
    }
    level[0]
}

/// Compute the deterministic Merkle root over a delta page's entries ordered by `log_seq`.
pub fn compute_delta_page_merkle_hex(
    manifests: &[ReleaseManifest],
    tombstones: &[ReleaseTombstone],
) -> Result<String> {
    let mut entries: Vec<(u64, [u8; 32])> =
        Vec::with_capacity(manifests.len().saturating_add(tombstones.len()));
    for m in manifests {
        entries.push((m.payload().log_seq, m.merkle_leaf_hash()?));
    }
    for t in tombstones {
        entries.push((t.payload().log_seq, t.merkle_leaf_hash()?));
    }
    entries.sort_by_key(|(seq, _)| *seq);
    let leaves: Vec<[u8; 32]> = entries.into_iter().map(|(_, h)| h).collect();
    Ok(hex::encode(compute_merkle_root(&leaves)))
}

/// Verify an untrusted mirror's [`CatalogDeltaPage`] fail-closed:
/// - `from_seq == expected_from_seq`
/// - `manifests.len() + tombstones.len() <= MAX_DELTA_LIMIT`
/// - strict ascending `log_seq` monotonicity across merged manifests + tombstones
/// - every manifest/tombstone signed by a trusted key returned by `resolve_trusted_key`
/// - `private == 1`, `MONARR-SWARM:` `info.source`, zero BTN/PTP domains
/// - recomputed Merkle root matches `merkle_head_hex` byte-for-byte.
pub fn verify_delta_page<F>(
    page: &CatalogDeltaPage,
    expected_from_seq: u64,
    swarm_id_hex: &str,
    mut resolve_trusted_key: F,
) -> Result<()>
where
    F: FnMut(&str) -> Option<[u8; 32]>,
{
    let _ = validate_hex32(swarm_id_hex, "swarm_id_hex")
        .map_err(|e| MonarrError::Policy(format!("invalid swarm_id_hex: {e}")))?;
    validate_lower_hex_len(&page.merkle_head_hex, 64, "merkle_head_hex")?;

    if page.from_seq != expected_from_seq {
        return Err(MonarrError::Policy(format!(
            "CatalogDeltaPage from_seq mismatch: expected {expected_from_seq}, got {}",
            page.from_seq
        )));
    }
    let total_entries = page
        .manifests
        .len()
        .checked_add(page.tombstones.len())
        .ok_or_else(|| MonarrError::Policy("CatalogDeltaPage entry count overflow".into()))?;
    if total_entries > MAX_DELTA_LIMIT {
        return Err(MonarrError::Policy(format!(
            "CatalogDeltaPage exceeds limit ({total_entries} > {MAX_DELTA_LIMIT})"
        )));
    }
    if total_entries == 0 {
        if page.to_seq != page.from_seq {
            return Err(MonarrError::Policy(
                "empty CatalogDeltaPage must satisfy to_seq == from_seq".into(),
            ));
        }
        let expected_root = hex::encode(compute_merkle_root(&[]));
        if !ct_eq_str(&page.merkle_head_hex, &expected_root) {
            return Err(MonarrError::Policy(
                "empty CatalogDeltaPage merkle_head_hex mismatch".into(),
            ));
        }
        return Ok(());
    }

    enum VerifiedItem<'a> {
        Manifest(&'a ReleaseManifest),
        Tombstone(&'a ReleaseTombstone),
    }

    let mut ordered: Vec<(u64, VerifiedItem<'_>)> = Vec::with_capacity(total_entries);
    for m in &page.manifests {
        ordered.push((m.payload().log_seq, VerifiedItem::Manifest(m)));
    }
    for t in &page.tombstones {
        ordered.push((t.payload().log_seq, VerifiedItem::Tombstone(t)));
    }
    ordered.sort_by_key(|(seq, _)| *seq);

    let mut prev_seq = expected_from_seq;
    for (seq, item) in ordered {
        if seq <= prev_seq {
            return Err(MonarrError::Policy(format!(
                "CatalogDeltaPage log_seq not strictly monotonic (got {seq} after {prev_seq})"
            )));
        }
        match item {
            VerifiedItem::Manifest(m) => {
                let pk_b64 = m.publisher_pubkey_b64();
                let expected_pk = resolve_trusted_key(pk_b64).ok_or_else(|| {
                    MonarrError::Policy("ReleaseManifest signer is not trusted".into())
                })?;
                let decoded = decode_ed25519_pubkey_b64(pk_b64)
                    .map_err(|e| MonarrError::Policy(format!("invalid signer pubkey: {e}")))?;
                if decoded != expected_pk {
                    return Err(MonarrError::Policy(
                        "ReleaseManifest signer key mismatch".into(),
                    ));
                }
                m.verify(&expected_pk, swarm_id_hex)?;
            }
            VerifiedItem::Tombstone(t) => {
                let pk_b64 = t.publisher_pubkey_b64();
                let expected_pk = resolve_trusted_key(pk_b64).ok_or_else(|| {
                    MonarrError::Policy("ReleaseTombstone signer is not trusted".into())
                })?;
                t.verify(&expected_pk, swarm_id_hex)?;
            }
        }
        prev_seq = seq;
    }

    if prev_seq != page.to_seq {
        return Err(MonarrError::Policy(format!(
            "CatalogDeltaPage to_seq mismatch: expected {prev_seq}, got {}",
            page.to_seq
        )));
    }
    let computed_root = compute_delta_page_merkle_hex(&page.manifests, &page.tombstones)?;
    if !ct_eq_str(&page.merkle_head_hex, &computed_root) {
        return Err(MonarrError::Policy(
            "CatalogDeltaPage merkle_head_hex mismatch (possible mirror tampering)".into(),
        ));
    }
    Ok(())
}

/// Strictly verify `.torrent` bytes against a signed [`ReleaseManifestPayload`] before caching.
///
/// Rejects oversized blobs, non-canonical bencode, mismatched `SHA256(raw_info)`,
/// non-`private=1`, non-`MONARR-SWARM:` `info.source`, BTN/PTP tracker URLs, or
/// mismatched `info_hash_v1` / `info_hash_v2`.
pub fn verify_torrent_for_manifest(
    manifest: &ReleaseManifestPayload,
    torrent_bytes: &[u8],
) -> Result<TorrentMetainfo> {
    manifest.validate()?;
    let bt_cfg = strict_swarm_bt_config(
        &SwarmPaths::new(std::path::PathBuf::from(".")),
        &SwarmConfig::default(),
    );
    verify_torrent_for_manifest_with_cfg(manifest, torrent_bytes, &bt_cfg)
}

pub(crate) fn verify_torrent_for_manifest_with_cfg(
    manifest: &ReleaseManifestPayload,
    torrent_bytes: &[u8],
    bt_cfg: &BtNativeConfig,
) -> Result<TorrentMetainfo> {
    if torrent_bytes.len() > MAX_TORRENT_FETCH_BYTES {
        return Err(MonarrError::Policy(format!(
            "torrent payload exceeds {} bytes (got {})",
            MAX_TORRENT_FETCH_BYTES,
            torrent_bytes.len()
        )));
    }
    let (_root, raw_info_opt) = decode_with_raw_info(torrent_bytes)?;
    let raw_info = raw_info_opt
        .ok_or_else(|| MonarrError::Parse("torrent missing raw 'info' dictionary".into()))?;
    let actual_raw_sha = hex::encode(Sha256::digest(raw_info));
    if !ct_eq_str(&actual_raw_sha, &manifest.raw_info_sha256) {
        return Err(MonarrError::Policy(format!(
            "torrent raw_info SHA-256 mismatch: expected {}, got {actual_raw_sha}",
            manifest.raw_info_sha256
        )));
    }
    let meta = validate_swarm_metainfo(torrent_bytes, bt_cfg)?;
    if !ct_eq_str(
        &meta.info_hash_v1_hex.to_ascii_lowercase(),
        &manifest.info_hash_v1,
    ) {
        return Err(MonarrError::Policy(format!(
            "torrent info_hash_v1 mismatch: expected {}, got {}",
            manifest.info_hash_v1, meta.info_hash_v1_hex
        )));
    }
    if meta.info_hash_v2_hex.as_deref() != Some(manifest.info_hash_v2.as_str())
        || meta.source.as_deref() != Some(manifest.info_source.as_str())
        || meta.piece_length != manifest.piece_length
    {
        return Err(MonarrError::Policy(
            "torrent v2 identity, source or piece length disagrees with signed manifest".into(),
        ));
    }
    let mut actual = meta.files.iter().filter(|f| !f.is_padding);
    for expected in &manifest.files {
        if !actual.next().is_some_and(|f| {
            f.relative_path == Path::new(&expected.rel_path)
                && f.length == expected.length
                && f.pieces_root.map(hex::encode).unwrap_or_default() == expected.pieces_root
        }) {
            return Err(MonarrError::Policy(
                "torrent files disagree with signed manifest".into(),
            ));
        }
    }
    if actual.next().is_some() {
        return Err(MonarrError::Policy(
            "torrent contains unlisted files".into(),
        ));
    }
    Ok(meta)
}

/// Fetch a `.torrent` blob on demand and insert into [`SwarmCatalogDb`]'s `128 MiB` LRU cache
/// strictly **after** verifying `SHA256(raw_info) == manifest.raw_info_sha256` and Walls 1/3.
pub async fn fetch_and_cache_verified_torrent<F, Fut>(
    catalog_db: &SwarmCatalogDb,
    manifest: &ReleaseManifestPayload,
    fetch_fn: F,
) -> Result<(Vec<u8>, TorrentMetainfo)>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>>>,
{
    manifest.validate()?;
    if let Some(cached) = catalog_db
        .get_cached_torrent(manifest.raw_info_sha256.clone(), None)
        .await?
    {
        if let Ok(meta) = verify_torrent_for_manifest(manifest, &cached) {
            return Ok((cached, meta));
        }
        // Treat corrupted cache entry as miss and refetch cleanly.
    }
    let bytes = fetch_fn(manifest.raw_info_sha256.clone()).await?;
    let meta = verify_torrent_for_manifest(manifest, &bytes)?;
    let _evicted = catalog_db
        .put_cached_torrent(manifest.raw_info_sha256.clone(), bytes.clone(), None)
        .await?;
    Ok((bytes, meta))
}

/// Search parameters for the local `<5ms` FTS5 + B-tree catalog engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogQuery {
    #[serde(default)]
    pub fts: Option<String>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub tvdb_id: Option<u64>,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    /// Rank whole seasons before individual episodes for grouped backlog hunts.
    #[serde(default)]
    pub prefer_season_pack: bool,
    #[serde(default)]
    pub category: Option<u32>,
    #[serde(default)]
    pub media_kind: Option<String>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub hdr_format: Option<String>,
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub rescue_only: bool,
    #[serde(default)]
    pub min_bounty: Option<f64>,
    /// Defaults `false` so `soft_quarantined` and `tombstoned` releases are hidden from auto-grabs.
    #[serde(default)]
    pub include_quarantined: bool,
    #[serde(default = "default_query_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_query_limit() -> usize {
    100
}

/// Rich search result returned by [`SwarmCatalogStore::search`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogSearchHit {
    pub info_hash_v1: String,
    pub info_hash_v2: String,
    pub raw_info_sha256: String,
    pub log_seq: u64,
    pub title: String,
    pub clean_title: String,
    pub category: u32,
    pub media_kind: String,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub year: Option<u16>,
    pub resolution: Option<String>,
    pub video_codec: Option<String>,
    pub hdr_format: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_channels: Option<String>,
    pub edition: Option<String>,
    pub release_group: Option<String>,
    pub total_bytes: u64,
    pub piece_length: u64,
    pub file_count: u64,
    pub uploader_id: String,
    pub published_at: String,
    pub seeders_est: u32,
    pub leechers_est: u32,
    pub effective_seeders_subnets: u32,
    pub is_freeleech: bool,
    pub bounty_multiplier: f64,
    pub fulfills_request_id: Option<String>,
    pub quarantined_state: String,
    pub tombstoned_by_hash: Option<String>,
    pub tombstone_reason: Option<String>,
    pub manifest_uri: String,
}

/// Persisted Merkle-diff synchronization checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSyncState {
    pub merkle_head_hex: String,
    pub log_seq: u64,
    pub last_synced_at: String,
    pub last_peer_id: Option<String>,
}

/// Sanitize arbitrary user text into a safe quoted SQLite FTS5 query string.
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let cleaned: String = tok
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(format!("\"{}\"", cleaned.replace('"', "\"\"")))
            }
        })
        .take(MAX_FTS_TOKENS)
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

fn validate_lower_hex_len(raw: &str, expected_len: usize, label: &str) -> Result<()> {
    if raw.len() != expected_len
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(MonarrError::Policy(format!(
            "{label} must be {expected_len} lowercase hex characters"
        )));
    }
    Ok(())
}

fn validate_short_text(raw: &str, label: &str, max_len: usize) -> Result<()> {
    if raw.trim().is_empty() || raw.len() > max_len || raw.chars().any(char::is_control) {
        return Err(MonarrError::Policy(format!(
            "{label} must be 1..={max_len} non-control characters"
        )));
    }
    Ok(())
}

fn validate_info_source_isolated(source: &str) -> Result<()> {
    let Some(suffix) = source.strip_prefix(SWARM_INFO_SOURCE_PREFIX) else {
        return Err(MonarrError::Policy(format!(
            "ReleaseManifest info_source must start with '{SWARM_INFO_SOURCE_PREFIX}'"
        )));
    };
    monarr_maker::validate_swarm_id_short(suffix).map(|_| ())
}

fn validate_manifest_rel_path(rel_path: &str) -> Result<()> {
    if rel_path.is_empty()
        || rel_path.len() > 512
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.starts_with('/')
        || rel_path.chars().any(char::is_control)
    {
        return Err(MonarrError::Policy(format!(
            "ReleaseManifest rejected unsafe rel_path '{rel_path}'"
        )));
    }
    let p = Path::new(rel_path);
    if p.is_absolute() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(MonarrError::Policy(format!(
            "ReleaseManifest rejected traversal rel_path '{rel_path}'"
        )));
    }
    Ok(())
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// High-throughput FTS5 + B-tree catalog engine wrapping [`SwarmCatalogDb`].
///
/// Reuses the exact single-writer `EXCLUSIVE` + `WAL` + `synchronous=FULL` actor
/// owned by `SwarmCatalogDb` (zero `-shm` files, zero duplicate connections).
#[derive(Clone)]
pub struct SwarmCatalogEngine {
    db: SwarmCatalogDb,
    cache_max_bytes: usize,
}

impl SwarmCatalogEngine {
    /// Wrap an already-opened [`SwarmCatalogDb`] (e.g. from `MonarrSwarmBackend`).
    pub fn from_db(db: SwarmCatalogDb) -> Self {
        Self {
            db,
            cache_max_bytes: DEFAULT_TORRENT_CACHE_MAX_BYTES,
        }
    }

    /// Wrap an already-opened [`SwarmCatalogDb`] with an explicit LRU byte cap.
    pub fn from_db_with_cache_limit(db: SwarmCatalogDb, cache_max_bytes: usize) -> Self {
        Self {
            db,
            cache_max_bytes: cache_max_bytes.max(1),
        }
    }

    /// Open or create a file-backed `swarm_catalog.db` with `EXCLUSIVE` + `WAL` + `FULL`.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_cache_limit(path, DEFAULT_TORRENT_CACHE_MAX_BYTES)
    }

    pub fn open_with_cache_limit(path: &Path, cache_max_bytes: usize) -> Result<Self> {
        let db = SwarmCatalogDb::open_with_cache_limit(path, cache_max_bytes)?;
        Ok(Self {
            db,
            cache_max_bytes: cache_max_bytes.max(1),
        })
    }

    pub fn db(&self) -> &SwarmCatalogDb {
        &self.db
    }

    /// Ensure optional composite B-tree indexes for `<5ms` FTS5/B-tree search queries
    /// exist idempotently without modifying `db.rs`'s v1 schema.
    pub async fn ensure_search_indexes(&self) -> Result<()> {
        self.db
            .call_conn(|conn| {
                conn.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_cat_imdb_seq \
                     ON catalog_releases(imdb_id, quarantined_state, log_seq DESC);
                     CREATE INDEX IF NOT EXISTS idx_cat_tmdb_seq \
                     ON catalog_releases(tmdb_id, quarantined_state, log_seq DESC);
                     CREATE INDEX IF NOT EXISTS idx_cat_tvdb_se_seq \
                     ON catalog_releases(tvdb_id, season, episode, quarantined_state, log_seq DESC);
                     CREATE INDEX IF NOT EXISTS idx_cat_media_res \
                     ON catalog_releases(quarantined_state, resolution, hdr_format, category, log_seq DESC);
                     CREATE INDEX IF NOT EXISTS idx_cat_rescue_fast \
                     ON catalog_releases(quarantined_state, bounty_multiplier DESC, effective_seeders_subnets ASC, log_seq DESC);
                     PRAGMA temp_store = MEMORY;
                     PRAGMA cache_size = -32768;",
                )
                .map_err(|e| MonarrError::Database(format!("catalog search index init: {e}")))?;
                Ok(())
            })
            .await
    }

    async fn call<T, F>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        self.db.call_conn(op).await
    }

    /// Return current persisted sync checkpoint (`log_seq = 0` when empty).
    pub async fn sync_state(&self) -> Result<CatalogSyncState> {
        self.call(|conn| {
            let row = conn
                .query_row(
                    "SELECT merkle_head_hex, log_seq, last_synced_at, last_peer_id \
                     FROM catalog_sync_state WHERE singleton = 1",
                    [],
                    |r| {
                        Ok(CatalogSyncState {
                            merkle_head_hex: r.get(0)?,
                            log_seq: u64::try_from(r.get::<_, i64>(1)?.max(0)).unwrap_or(0),
                            last_synced_at: r.get(2)?,
                            last_peer_id: r.get(3)?,
                        })
                    },
                )
                .optional()
                .map_err(|e| MonarrError::Database(format!("sync_state read: {e}")))?;
            Ok(row.unwrap_or_else(|| CatalogSyncState {
                merkle_head_hex: hex::encode(compute_merkle_root(&[])),
                log_seq: 0,
                last_synced_at: String::new(),
                last_peer_id: None,
            }))
        })
        .await
    }

    /// Verify and atomically ingest a [`CatalogDeltaPage`] from an untrusted mirror.
    pub async fn apply_verified_delta_page<F>(
        &self,
        page: CatalogDeltaPage,
        swarm_id_hex: String,
        peer_id: Option<String>,
        resolve_trusted_key: F,
    ) -> Result<CatalogSyncState>
    where
        F: FnMut(&str) -> Option<[u8; 32]>,
    {
        let current = self.sync_state().await?;
        verify_delta_page(&page, current.log_seq, &swarm_id_hex, resolve_trusted_key)?;
        let now = Utc::now().to_rfc3339();
        let next_state = CatalogSyncState {
            merkle_head_hex: page.merkle_head_hex.clone(),
            log_seq: page.to_seq,
            last_synced_at: now.clone(),
            last_peer_id: peer_id,
        };
        let state_ret = next_state.clone();
        self.call(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(format!("delta begin: {e}")))?;
            for m in &page.manifests {
                let json = String::from_utf8(m.to_bounded_json()?)
                    .map_err(|e| MonarrError::Parse(format!("manifest utf8: {e}")))?;
                let rel = m
                    .payload()
                    .to_catalog_release_input(json, m.publisher_sig_b64().to_string())?;
                tx.execute(
                    "INSERT INTO catalog_releases (
                        info_hash_v1, info_hash_v2, raw_info_sha256, log_seq,
                        title, clean_title, category, media_kind,
                        imdb_id, tmdb_id, tvdb_id, season, episode, year,
                        resolution, video_codec, hdr_format, audio_codec, audio_channels,
                        edition, release_group, tags_text,
                        total_bytes, piece_length, file_count, uploader_id, published_at,
                        is_freeleech, bounty_multiplier, fulfills_request_id,
                        manifest_json, publisher_sig_b64
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                        ?9, ?10, ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18, ?19,
                        ?20, ?21, ?22,
                        ?23, ?24, ?25, ?26, ?27,
                        ?28, ?29, ?30, ?31, ?32
                     )
                     ON CONFLICT(info_hash_v1) DO UPDATE SET
                        log_seq = excluded.log_seq,
                        title = excluded.title,
                        clean_title = excluded.clean_title,
                        edition = excluded.edition,
                        release_group = excluded.release_group,
                        tags_text = excluded.tags_text,
                        is_freeleech = excluded.is_freeleech,
                        bounty_multiplier = excluded.bounty_multiplier,
                        manifest_json = excluded.manifest_json,
                        publisher_sig_b64 = excluded.publisher_sig_b64",
                    params![
                        rel.info_hash_v1,
                        rel.info_hash_v2,
                        rel.raw_info_sha256,
                        rel.log_seq,
                        rel.title,
                        rel.clean_title,
                        rel.category,
                        rel.media_kind,
                        rel.imdb_id,
                        rel.tmdb_id,
                        rel.tvdb_id,
                        rel.season,
                        rel.episode,
                        rel.year,
                        rel.resolution,
                        rel.video_codec,
                        rel.hdr_format,
                        rel.audio_codec,
                        rel.audio_channels,
                        rel.edition,
                        rel.release_group,
                        rel.tags_text,
                        rel.total_bytes,
                        rel.piece_length,
                        rel.file_count,
                        rel.uploader_id,
                        rel.published_at,
                        i64::from(m.payload().is_freeleech),
                        m.payload().bounty_multiplier(),
                        m.payload().fulfills_request_id,
                        rel.manifest_json,
                        rel.publisher_sig_b64,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("delta manifest upsert: {e}")))?;
                tx.execute(
                    "DELETE FROM catalog_release_files WHERE info_hash_v1 = ?1",
                    params![rel.info_hash_v1],
                )
                .map_err(|e| MonarrError::Database(format!("delta files clear: {e}")))?;
                for file in rel.files {
                    tx.execute(
                        "INSERT INTO catalog_release_files \
                         (pieces_root_hex, info_hash_v1, file_index, rel_path, length_bytes) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            file.pieces_root_hex,
                            rel.info_hash_v1,
                            file.file_index,
                            file.rel_path,
                            file.length_bytes,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(format!("delta file insert: {e}")))?;
                }
            }
            for t in &page.tombstones {
                let p = t.payload();
                tx.execute(
                    "UPDATE catalog_releases \
                     SET quarantined_state = ?2, tombstoned_by_hash = ?3, tombstone_reason = ?4 \
                     WHERE info_hash_v1 = ?1",
                    params![
                        p.info_hash_v1,
                        p.quarantined_state,
                        p.tombstoned_by_hash,
                        p.reason_code,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("delta tombstone update: {e}")))?;
            }
            tx.execute(
                "INSERT INTO catalog_sync_state (singleton, merkle_head_hex, log_seq, last_synced_at, last_peer_id) \
                 VALUES (1, ?1, ?2, ?3, ?4) \
                 ON CONFLICT(singleton) DO UPDATE SET \
                    merkle_head_hex = excluded.merkle_head_hex, \
                    log_seq = excluded.log_seq, \
                    last_synced_at = excluded.last_synced_at, \
                    last_peer_id = excluded.last_peer_id",
                params![
                    next_state.merkle_head_hex,
                    i64::try_from(next_state.log_seq).unwrap_or(i64::MAX),
                    next_state.last_synced_at,
                    next_state.last_peer_id,
                ],
            )
            .map_err(|e| MonarrError::Database(format!("sync_state upsert: {e}")))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(format!("delta commit: {e}")))?;
            Ok(state_ret)
        })
        .await
    }

    /// Execute a bounded FTS5 + B-tree catalog search.
    ///
    /// Hides `soft_quarantined` and `tombstoned` releases by default (`include_quarantined = false`).
    pub async fn search(&self, q: CatalogQuery) -> Result<Vec<CatalogSearchHit>> {
        let limit = i64::try_from(q.limit.clamp(1, MAX_DELTA_LIMIT)).unwrap_or(100);
        let offset = i64::try_from(q.offset.min(100_000)).unwrap_or(0);
        let fts_match = q.fts.as_deref().and_then(sanitize_fts5_query);
        if q.fts.as_deref().is_some_and(|s| !s.trim().is_empty()) && fts_match.is_none() {
            return Ok(Vec::new());
        }

        self.call(move |conn| {
            let mut clauses: Vec<&'static str> = Vec::new();
            let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();

            let use_fts = fts_match.is_some();
            if let Some(m) = fts_match {
                clauses.push("catalog_releases_fts MATCH ?");
                bind_vals.push(m.into());
            }
            if !q.include_quarantined {
                clauses.push("r.quarantined_state = 'active'");
            }
            if let Some(imdb) = q.imdb_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let norm = if imdb.starts_with("tt") {
                    imdb.to_string()
                } else {
                    format!("tt{imdb}")
                };
                clauses.push("r.imdb_id = ?");
                bind_vals.push(norm.into());
            }
            if let Some(tmdb) = q.tmdb_id {
                clauses.push("r.tmdb_id = ?");
                bind_vals.push(i64::try_from(tmdb).unwrap_or(i64::MAX).into());
            }
            if let Some(tvdb) = q.tvdb_id {
                clauses.push("r.tvdb_id = ?");
                bind_vals.push(i64::try_from(tvdb).unwrap_or(i64::MAX).into());
            }
            if let Some(season) = q.season {
                clauses.push("r.season = ?");
                bind_vals.push(i64::from(season).into());
            }
            if let Some(ep) = q.episode {
                clauses.push("r.episode = ?");
                bind_vals.push(i64::from(ep).into());
            }
            if let Some(cat) = q.category {
                if cat % 1000 == 0 {
                    clauses.push("r.category >= ? AND r.category < ?");
                    bind_vals.push(i64::from(cat).into());
                    bind_vals.push(i64::from(cat.saturating_add(1000)).into());
                } else {
                    clauses.push("r.category = ?");
                    bind_vals.push(i64::from(cat).into());
                }
            }
            if let Some(mk) = q.media_kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                clauses.push("r.media_kind = ?");
                bind_vals.push(mk.to_ascii_lowercase().into());
            }
            if let Some(res) = q.resolution.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                clauses.push("r.resolution = ?");
                bind_vals.push(res.to_string().into());
            }
            if let Some(hdr) = q.hdr_format.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                clauses.push("r.hdr_format = ?");
                bind_vals.push(hdr.to_string().into());
            }
            if let Some(vc) = q.video_codec.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                clauses.push("r.video_codec = ?");
                bind_vals.push(vc.to_string().into());
            }
            if let Some(ac) = q.audio_codec.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                clauses.push("r.audio_codec = ?");
                bind_vals.push(ac.to_string().into());
            }
            if q.rescue_only {
                clauses.push("r.effective_seeders_subnets <= 2");
            }
            if let Some(min_b) = q.min_bounty.filter(|b| b.is_finite() && *b > 0.0) {
                clauses.push("r.bounty_multiplier >= ?");
                bind_vals.push(min_b.into());
            }

            let from_sql = if use_fts {
                "catalog_releases_fts JOIN catalog_releases r ON r.rowid = catalog_releases_fts.rowid"
            } else {
                "catalog_releases r"
            };
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", clauses.join(" AND "))
            };
            let order_sql = if q.prefer_season_pack && q.episode.is_none() {
                // Apply before LIMIT so recent singles cannot hide an older pack.
                // Retain singles as fallback when the catalog has no pack.
                "ORDER BY (r.season IS NOT NULL AND r.episode IS NULL) DESC, r.log_seq DESC"
            } else if use_fts {
                // FTS5 natively scans rowids in DESC order with zero temp B-tree sort,
                // returning the newest 50 matching releases immediately.
                if q.rescue_only {
                    "ORDER BY r.bounty_multiplier DESC, r.log_seq DESC"
                } else {
                    "ORDER BY catalog_releases_fts.rowid DESC"
                }
            } else if q.rescue_only {
                "ORDER BY r.bounty_multiplier DESC, r.effective_seeders_subnets ASC, r.log_seq DESC"
            } else {
                "ORDER BY r.log_seq DESC"
            };
            bind_vals.push(limit.into());
            bind_vals.push(offset.into());

            let sql = format!(
                "SELECT r.info_hash_v1, r.info_hash_v2, r.raw_info_sha256, r.log_seq,
                        r.title, r.clean_title, r.category, r.media_kind,
                        r.imdb_id, r.tmdb_id, r.tvdb_id, r.season, r.episode, r.year,
                        r.resolution, r.video_codec, r.hdr_format, r.audio_codec, r.audio_channels,
                        r.edition, r.release_group, r.total_bytes, r.piece_length, r.file_count,
                        r.uploader_id, r.published_at, r.seeders_est, r.leechers_est,
                        r.effective_seeders_subnets, r.is_freeleech, r.bounty_multiplier,
                        r.fulfills_request_id, r.quarantined_state, r.tombstoned_by_hash,
                        r.tombstone_reason
                 FROM {from_sql}
                 {where_sql}
                 {order_sql}
                 LIMIT ? OFFSET ?"
            );
            let mut stmt = conn
                .prepare_cached(&sql)
                .map_err(|e| MonarrError::Database(format!("catalog search prepare: {e}")))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind_vals), |r| {
                    let raw_sha: String = r.get(2)?;
                    Ok(CatalogSearchHit {
                        info_hash_v1: r.get(0)?,
                        info_hash_v2: r.get(1)?,
                        manifest_uri: format!(
                            "{SWARM_MANIFEST_SCHEME}swarm.local/manifests/{raw_sha}"
                        ),
                        raw_info_sha256: raw_sha,
                        log_seq: u64::try_from(r.get::<_, i64>(3)?.max(0)).unwrap_or(0),
                        title: r.get(4)?,
                        clean_title: r.get(5)?,
                        category: u32::try_from(r.get::<_, i64>(6)?.max(0)).unwrap_or(0),
                        media_kind: r.get(7)?,
                        imdb_id: r.get(8)?,
                        tmdb_id: r.get::<_, Option<i64>>(9)?.map(|v| v.max(0) as u64),
                        tvdb_id: r.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u64),
                        season: r.get::<_, Option<i64>>(11)?.map(|v| v.max(0) as u32),
                        episode: r.get::<_, Option<i64>>(12)?.map(|v| v.max(0) as u32),
                        year: r.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u16),
                        resolution: r.get(14)?,
                        video_codec: r.get(15)?,
                        hdr_format: r.get(16)?,
                        audio_codec: r.get(17)?,
                        audio_channels: r.get(18)?,
                        edition: r.get(19)?,
                        release_group: r.get(20)?,
                        total_bytes: u64::try_from(r.get::<_, i64>(21)?.max(0)).unwrap_or(0),
                        piece_length: u64::try_from(r.get::<_, i64>(22)?.max(0)).unwrap_or(0),
                        file_count: u64::try_from(r.get::<_, i64>(23)?.max(0)).unwrap_or(0),
                        uploader_id: r.get(24)?,
                        published_at: r.get(25)?,
                        seeders_est: u32::try_from(r.get::<_, i64>(26)?.max(0)).unwrap_or(0),
                        leechers_est: u32::try_from(r.get::<_, i64>(27)?.max(0)).unwrap_or(0),
                        effective_seeders_subnets: u32::try_from(r.get::<_, i64>(28)?.max(0))
                            .unwrap_or(0),
                        is_freeleech: r.get::<_, i64>(29)? != 0,
                        bounty_multiplier: r.get(30)?,
                        fulfills_request_id: r.get(31)?,
                        quarantined_state: r.get(32)?,
                        tombstoned_by_hash: r.get(33)?,
                        tombstone_reason: r.get(34)?,
                    })
                })
                .map_err(|e| MonarrError::Database(format!("catalog search query: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| MonarrError::Database(format!("catalog row: {e}")))?);
            }
            Ok(out)
        })
        .await
    }

    /// Fetch and verify a `.torrent` blob on demand before inserting into the bounded LRU cache.
    pub async fn fetch_and_cache_verified_torrent<F, Fut>(
        &self,
        manifest: &ReleaseManifestPayload,
        fetch_fn: F,
    ) -> Result<(Vec<u8>, TorrentMetainfo)>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>>>,
    {
        manifest.validate()?;
        let sha_key = manifest.raw_info_sha256.clone();
        if let Some(cached) = self
            .call(move |conn| {
                let ts = Utc::now().to_rfc3339();
                let blob: Option<Vec<u8>> = conn
                    .query_row(
                        "SELECT torrent_bytes FROM catalog_torrent_cache WHERE raw_info_sha256 = ?1",
                        params![sha_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("cache read: {e}")))?;
                if blob.is_some() {
                    let _ = conn.execute(
                        "UPDATE catalog_torrent_cache SET last_accessed_at = ?2 \
                         WHERE raw_info_sha256 = ?1",
                        params![sha_key, ts],
                    );
                }
                Ok(blob)
            })
            .await?
        {
            if let Ok(meta) = verify_torrent_for_manifest(manifest, &cached) {
                return Ok((cached, meta));
            }
        }
        let bytes = fetch_fn(manifest.raw_info_sha256.clone()).await?;
        let meta = verify_torrent_for_manifest(manifest, &bytes)?;
        let max_bytes = i64::try_from(self.cache_max_bytes).unwrap_or(i64::MAX);
        let key = manifest.raw_info_sha256.clone();
        let store_bytes = bytes.clone();
        self.call(move |conn| {
            let byte_len = i64::try_from(store_bytes.len()).unwrap_or(i64::MAX);
            if byte_len > max_bytes {
                return Ok(());
            }
            let ts = Utc::now().to_rfc3339();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(format!("cache tx: {e}")))?;
            tx.execute(
                "INSERT INTO catalog_torrent_cache \
                 (raw_info_sha256, torrent_bytes, byte_len, last_accessed_at) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(raw_info_sha256) DO UPDATE SET \
                    torrent_bytes = excluded.torrent_bytes, \
                    byte_len = excluded.byte_len, \
                    last_accessed_at = excluded.last_accessed_at",
                params![key, store_bytes, byte_len, ts],
            )
            .map_err(|e| MonarrError::Database(format!("cache insert: {e}")))?;
            let mut total: i64 = tx
                .query_row(
                    "SELECT COALESCE(SUM(byte_len), 0) FROM catalog_torrent_cache",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(format!("cache sum: {e}")))?;
            while total > max_bytes {
                let victim: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT raw_info_sha256, byte_len FROM catalog_torrent_cache \
                         ORDER BY last_accessed_at ASC, rowid ASC LIMIT 1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("cache victim: {e}")))?;
                let Some((vk, vlen)) = victim else {
                    break;
                };
                tx.execute(
                    "DELETE FROM catalog_torrent_cache WHERE raw_info_sha256 = ?1",
                    params![vk],
                )
                .map_err(|e| MonarrError::Database(format!("cache evict: {e}")))?;
                total = total.saturating_sub(vlen);
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(format!("cache commit: {e}")))?;
            Ok(())
        })
        .await?;
        Ok((bytes, meta))
    }

    pub async fn cache_total_bytes(&self) -> Result<usize> {
        self.call(|conn| {
            let total: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(byte_len), 0) FROM catalog_torrent_cache",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(format!("cache total: {e}")))?;
            Ok(usize::try_from(total.max(0)).unwrap_or(0))
        })
        .await
    }

    #[cfg(test)]
    async fn bulk_seed_synthetic(&self, count: usize) -> Result<()> {
        self.call(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(format!("seed begin: {e}")))?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO catalog_releases (
                            info_hash_v1, info_hash_v2, raw_info_sha256, log_seq,
                            title, clean_title, category, media_kind,
                            imdb_id, tmdb_id, tvdb_id, season, episode, year,
                            resolution, video_codec, hdr_format, audio_codec, audio_channels,
                            edition, release_group, tags_text,
                            total_bytes, piece_length, file_count, uploader_id, published_at,
                            seeders_est, leechers_est, effective_seeders_subnets,
                            is_freeleech, bounty_multiplier, quarantined_state,
                            manifest_json, publisher_sig_b64
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                            ?9, ?10, ?11, ?12, ?13, ?14,
                            ?15, ?16, ?17, ?18, ?19,
                            ?20, ?21, ?22,
                            ?23, ?24, ?25, ?26, ?27,
                            ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35
                         )",
                    )
                    .map_err(|e| MonarrError::Database(format!("seed prep: {e}")))?;
                let words = [
                    "dune",
                    "severance",
                    "andor",
                    "blade",
                    "runner",
                    "oppenheimer",
                    "arrival",
                    "interstellar",
                    "solaris",
                    "shogun",
                    "chernobyl",
                    "silo",
                    "foundation",
                    "arcane",
                    "frieren",
                    "mononoke",
                    "parasite",
                    "memories",
                ];
                let res_list = ["2160p", "1080p", "720p"];
                let hdr_list = ["DV", "HDR10+", "HDR10", "SDR"];
                let vcodecs = ["HEVC", "AV1", "AVC"];
                let acodecs = ["TrueHD", "Atmos", "DTS-HD", "EAC3"];
                let groups = ["MYC", "FLUX", "NTb", "FraMeSToR", "CTRL"];
                for i in 0..count {
                    let seq = (i + 1) as u64;
                    let ih1 = format!("{seq:040x}");
                    let ih2 = format!("{seq:064x}");
                    let sha = format!("{:064x}", seq ^ 0xA5A5_5A5A);
                    let w1 = words[i % words.len()];
                    let w2 = words[(i / words.len()) % words.len()];
                    let res = res_list[i % res_list.len()];
                    let hdr = hdr_list[(i / 3) % hdr_list.len()];
                    let vc = vcodecs[(i / 5) % vcodecs.len()];
                    let ac = acodecs[(i / 7) % acodecs.len()];
                    let grp = groups[i % groups.len()];
                    let is_tv = i % 2 == 0;
                    let (cat, mk, imdb, tmdb, tvdb, season, ep) = if is_tv {
                        (
                            5040i64,
                            "tv",
                            Some(format!("tt{:07}", 1_000_000 + (i % 5_000))),
                            None,
                            Some(300_000i64 + (i % 5_000) as i64),
                            Some(((i / 5_000) % 5 + 1) as i64),
                            Some((i % 20 + 1) as i64),
                        )
                    } else {
                        (
                            2040i64,
                            "movie",
                            Some(format!("tt{:07}", 2_000_000 + (i % 10_000))),
                            Some(50_000i64 + (i % 10_000) as i64),
                            None,
                            None,
                            None,
                        )
                    };
                    let title = if is_tv {
                        format!(
                            "{w1}.{w2}.S{:02}E{:02}.{res}.{hdr}.{vc}.{ac}-{grp}",
                            season.unwrap(),
                            ep.unwrap()
                        )
                    } else {
                        format!("{w1}.{w2}.{}.{res}.{hdr}.{vc}.{ac}-{grp}", 1995 + (i % 32))
                    };
                    let clean = format!("{w1} {w2}");
                    let eff_subnets = ((i % 9) + 1) as i64;
                    let bounty = if eff_subnets <= 2 { 2.5 } else { 1.0 };
                    let qstate = if i % 50 == 0 {
                        "soft_quarantined"
                    } else if i % 97 == 0 {
                        "tombstoned"
                    } else {
                        "active"
                    };
                    stmt.execute(params![
                        ih1,
                        ih2,
                        sha,
                        seq as i64,
                        title,
                        clean,
                        cat,
                        mk,
                        imdb,
                        tmdb,
                        tvdb,
                        season,
                        ep,
                        (1995 + (i % 32)) as i64,
                        res,
                        vc,
                        hdr,
                        ac,
                        "7.1",
                        "REMUX",
                        grp,
                        "internal mycelium",
                        (4_000_000_000i64 + (i as i64 % 20) * 1_000_000_000i64),
                        4_194_304i64,
                        1i64,
                        "member-syn",
                        "2026-12-26T00:00:00Z",
                        eff_subnets,
                        (i % 4) as i64,
                        eff_subnets,
                        i64::from(i % 10 == 0),
                        bounty,
                        qstate,
                        "{}",
                        "sig",
                    ])
                    .map_err(|e| MonarrError::Database(format!("seed insert {i}: {e}")))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(format!("seed commit: {e}")))?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
pub(crate) fn build_test_swarm_torrent(
    name: &str,
    payload: &[u8],
    source: &str,
    private_flag: i64,
) -> (Vec<u8>, TorrentMetainfo, String) {
    use monarr_metainfo::bencode::BencodeValue;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, payload).unwrap();
    let mut torrent = monarr_maker::build_swarm_torrent(
        path,
        source.strip_prefix(SWARM_INFO_SOURCE_PREFIX).unwrap(),
        "Monarr-Swarm".into(),
    )
    .unwrap()
    .bytes;
    if private_flag != 1 {
        let (BencodeValue::Dict(mut root), _) = decode_with_raw_info(&torrent).unwrap() else {
            panic!("expected torrent dictionary");
        };
        let Some(BencodeValue::Dict(info)) = root.get_mut(b"info".as_slice()) else {
            panic!("expected info dictionary");
        };
        info.insert(b"private".to_vec(), BencodeValue::Int(private_flag));
        torrent = BencodeValue::Dict(root).encode();
    }
    let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
    let raw_sha = meta.info_hash_v2_hex.clone().unwrap();
    (torrent, meta, raw_sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tempfile::tempdir;

    pub(super) fn make_manifest(
        seq: u64,
        meta: &TorrentMetainfo,
        raw_sha: &str,
        title: &str,
        source: &str,
    ) -> ReleaseManifestPayload {
        ReleaseManifestPayload {
            log_seq: seq,
            info_hash_v1: meta.info_hash_v1_hex.clone(),
            info_hash_v2: meta.info_hash_v2_hex.clone().unwrap(),
            raw_info_sha256: raw_sha.to_string(),
            title: title.to_string(),
            clean_title: title.replace('.', " "),
            category: 2040,
            media_kind: "movie".into(),
            imdb_id: Some("tt15239678".into()),
            tmdb_id: Some(693_134),
            tvdb_id: None,
            season: None,
            episode: None,
            year: Some(2024),
            mediainfo: ManifestMediaInfo {
                resolution: Some("2160p".into()),
                video_codec: Some("HEVC".into()),
                hdr_format: Some("DV".into()),
                audio_codec: Some("TrueHD".into()),
                audio_channels: Some("7.1".into()),
                edition: Some("REMUX".into()),
                release_group: Some("MYC".into()),
            },
            tags: vec!["internal".into(), "hybrid".into()],
            total_bytes: meta.total_size,
            piece_length: meta.piece_length,
            private: 1,
            info_source: source.to_string(),
            files: vec![ManifestFileEntry {
                rel_path: meta.name.clone(),
                length: meta.total_size,
                pieces_root: hex::encode(meta.files[0].pieces_root.unwrap()),
            }],
            uploader_id: "member-alpha".into(),
            published_at: Utc::now(),
            is_freeleech: true,
            bounty_milli: 1500,
            fulfills_request_id: None,
            supersedes: None,
        }
    }

    #[test]
    fn manifest_enforces_size_private_source_btn_ptp_and_bep52_verification() {
        let swarm_id = hex::encode([0x42u8; 32]);
        let sk = SwarmSigningKey::generate().unwrap();
        let (torrent, meta, raw_sha) = build_test_swarm_torrent(
            "dune.part.two.mkv",
            b"hello-swarm-media",
            "MONARR-SWARM:abc123",
            1,
        );

        let payload = make_manifest(
            1,
            &meta,
            &raw_sha,
            "Dune.Part.Two.2024.2160p.DV-MYC",
            "MONARR-SWARM:abc123",
        );
        let signed = ReleaseManifest::sign(&sk, &swarm_id, payload.clone()).unwrap();
        signed.verify(&sk.public_key_bytes(), &swarm_id).unwrap();
        assert!(signed.to_bounded_json().unwrap().len() <= MAX_MANIFEST_BYTES);
        verify_torrent_for_manifest(&payload, &torrent).unwrap();

        let mut mismatched = payload.clone();
        mismatched.files[0].pieces_root = "c".repeat(64);
        assert!(verify_torrent_for_manifest(&mismatched, &torrent).is_err());
        mismatched = payload.clone();
        mismatched.info_source = "MONARR-SWARM:other".into();
        assert!(verify_torrent_for_manifest(&mismatched, &torrent).is_err());

        // Tampered torrent bytes rejected.
        let mut tampered_torrent = torrent.clone();
        tampered_torrent[20] ^= 0x01;
        assert!(verify_torrent_for_manifest(&payload, &tampered_torrent).is_err());

        // Non-private=1 rejected.
        let mut non_private = payload.clone();
        non_private.private = 0;
        assert!(non_private.validate().is_err());

        // BTN/PTP/non-swarm info.source rejected.
        for bad_src in [
            "BTN:123",
            "PTP:456",
            "MONARR-SWARM:broadcasthe.net",
            "MONARR-SWARM:passthepopcorn.me",
            "MONARR-SWARM:",
            "OTHER:abc",
        ] {
            let mut bad = payload.clone();
            bad.info_source = bad_src.into();
            assert!(bad.validate().is_err(), "expected reject for {bad_src}");
        }

        // Tampered manifest signature rejected.
        let mut tampered_manifest = signed.clone();
        tampered_manifest.envelope.payload.title.push_str(".FAKE");
        assert!(tampered_manifest
            .verify(&sk.public_key_bytes(), &swarm_id)
            .is_err());

        // Non-private torrent fails even if hash matches manifest.
        let (pub_t, pub_meta, pub_sha) =
            build_test_swarm_torrent("pub.mkv", b"hello", "MONARR-SWARM:xyz", 0);
        let pub_payload = make_manifest(2, &pub_meta, &pub_sha, "Pub.2024", "MONARR-SWARM:xyz");
        assert!(verify_torrent_for_manifest(&pub_payload, &pub_t).is_err());
    }

    #[tokio::test]
    async fn delta_sync_merkle_verification_rejects_tamper_and_out_of_order_and_hides_quarantined()
    {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("swarm_catalog.db");
        let engine = SwarmCatalogEngine::open(&db_path).unwrap();
        let swarm_id = hex::encode([0x55u8; 32]);
        let sk = SwarmSigningKey::generate().unwrap();
        let pk = sk.public_key_bytes();
        let pk_b64 = sk.public_key_b64();

        let (t1, meta1, sha1_raw) =
            build_test_swarm_torrent("movie1.mkv", b"payload-one", "MONARR-SWARM:id1", 1);
        let (_t2, meta2, sha2_raw) =
            build_test_swarm_torrent("movie2.mkv", b"payload-two", "MONARR-SWARM:id2", 1);
        let m1 = ReleaseManifest::sign(
            &sk,
            &swarm_id,
            make_manifest(
                1,
                &meta1,
                &sha1_raw,
                "Arrival.2016.2160p.DV-MYC",
                "MONARR-SWARM:id1",
            ),
        )
        .unwrap();
        let m2 = ReleaseManifest::sign(
            &sk,
            &swarm_id,
            make_manifest(
                2,
                &meta2,
                &sha2_raw,
                "Blade.Runner.2017.2160p.DV-MYC",
                "MONARR-SWARM:id2",
            ),
        )
        .unwrap();
        let tomb = ReleaseTombstone::sign(
            &sk,
            &swarm_id,
            ReleaseTombstonePayload {
                log_seq: 3,
                info_hash_v1: meta2.info_hash_v1_hex.clone(),
                quarantined_state: "soft_quarantined".into(),
                tombstoned_by_hash: None,
                reason_code: "manifest_mismatch".into(),
                issued_at: Utc::now(),
            },
        )
        .unwrap();

        let manifests = vec![m1.clone(), m2.clone()];
        let tombstones = vec![tomb.clone()];
        let good_root = compute_delta_page_merkle_hex(&manifests, &tombstones).unwrap();
        let good_page = CatalogDeltaPage {
            from_seq: 0,
            to_seq: 3,
            merkle_head_hex: good_root,
            manifests: manifests.clone(),
            tombstones: tombstones.clone(),
        };

        // Bad Merkle root rejected.
        let mut bad_root_page = good_page.clone();
        bad_root_page.merkle_head_hex = "0".repeat(64);
        assert!(
            verify_delta_page(&bad_root_page, 0, &swarm_id, |k| (k == pk_b64)
                .then_some(pk))
            .is_err()
        );

        // Duplicate/out-of-order seq rejected.
        let mut dup_m = m2.payload().clone();
        dup_m.log_seq = 1;
        let dup_signed = ReleaseManifest::sign(&sk, &swarm_id, dup_m).unwrap();
        let dup_page = CatalogDeltaPage {
            from_seq: 0,
            to_seq: 1,
            merkle_head_hex: compute_delta_page_merkle_hex(&[m1.clone(), dup_signed.clone()], &[])
                .unwrap(),
            manifests: vec![m1.clone(), dup_signed],
            tombstones: vec![],
        };
        assert!(
            verify_delta_page(&dup_page, 0, &swarm_id, |k| (k == pk_b64).then_some(pk)).is_err()
        );

        // Apply valid page.
        let st = engine
            .apply_verified_delta_page(good_page, swarm_id.clone(), Some("mirror-1".into()), |k| {
                (k == pk_b64).then_some(pk)
            })
            .await
            .unwrap();
        assert_eq!(st.log_seq, 3);

        // Quarantined m2 hidden by default, visible when include_quarantined = true.
        let default_hits = engine
            .search(CatalogQuery {
                fts: Some("Blade".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(default_hits.is_empty());

        let inc_hits = engine
            .search(CatalogQuery {
                fts: Some("Blade".into()),
                include_quarantined: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(inc_hits.len(), 1);
        assert_eq!(inc_hits[0].quarantined_state, "soft_quarantined");

        // On-demand torrent cache rejects tampered bytes and accepts valid bytes.
        let bad_res = engine
            .fetch_and_cache_verified_torrent(m1.payload(), |_| async { Ok(b"corrupt".to_vec()) })
            .await;
        assert!(bad_res.is_err());
        assert_eq!(engine.cache_total_bytes().await.unwrap(), 0);

        let (cached, _) = engine
            .fetch_and_cache_verified_torrent(m1.payload(), |_| async { Ok(t1.clone()) })
            .await
            .unwrap();
        assert_eq!(cached, t1);
        assert_eq!(engine.cache_total_bytes().await.unwrap(), t1.len());

        // Verify zero `-shm` file created!
        assert!(!dir.path().join("swarm_catalog.db-shm").exists());
    }

    #[tokio::test]
    async fn season_search_prioritizes_packs_before_limit_but_keeps_episode_fallback() {
        let dir = tempdir().unwrap();
        let engine = SwarmCatalogEngine::open(&dir.path().join("catalog.db")).unwrap();
        engine.ensure_search_indexes().await.unwrap();
        engine.bulk_seed_synthetic(4).await.unwrap();
        engine
            .call(|conn| {
                conn.execute_batch(
                    "UPDATE catalog_releases SET tvdb_id=1234, media_kind='tv',
                        title='River Season', clean_title='River Season', category=5040,
                        season=CASE WHEN log_seq=4 THEN 2 ELSE 1 END,
                        episode=CASE WHEN log_seq IN (1,3) THEN NULL ELSE 5 END,
                        quarantined_state=CASE WHEN log_seq=3 THEN 'soft_quarantined' ELSE 'active' END",
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        // An older pack, a newer single and a quarantined pack compete
        // for one slot. Test both a TVDB lookup and a text search.
        for fts in [None, Some("River".into())] {
            let mut query = CatalogQuery {
                tvdb_id: Some(1234),
                season: Some(1),
                prefer_season_pack: true,
                fts,
                limit: 1,
                ..Default::default()
            };
            let first = engine.search(query.clone()).await.unwrap();
            assert_eq!(first.len(), 1);
            assert_eq!((first[0].log_seq, first[0].episode), (1, None));
            query.offset = 1;
            assert_eq!(engine.search(query.clone()).await.unwrap()[0].log_seq, 2);
            query.offset = 0;
            query.episode = Some(5);
            assert_eq!(engine.search(query.clone()).await.unwrap()[0].log_seq, 2);
            query.episode = None;
            query.season = Some(2);
            assert_eq!(engine.search(query).await.unwrap()[0].log_seq, 4);
        }
    }

    #[tokio::test]
    async fn bench_100k_fts5_and_btree_search_p99_latency() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("swarm_catalog_100k.db");
        let engine = SwarmCatalogEngine::open(&db_path).unwrap();
        engine.ensure_search_indexes().await.unwrap();
        let seed_start = Instant::now();
        engine.bulk_seed_synthetic(100_000).await.unwrap();
        let seed_ms = seed_start.elapsed().as_secs_f64() * 1000.0;

        let queries = [
            CatalogQuery {
                fts: Some("dune".into()),
                limit: 50,
                ..Default::default()
            },
            CatalogQuery {
                fts: Some("severance andor".into()),
                limit: 50,
                ..Default::default()
            },
            CatalogQuery {
                imdb_id: Some("tt1000042".into()),
                limit: 50,
                ..Default::default()
            },
            CatalogQuery {
                tmdb_id: Some(50_123),
                limit: 50,
                ..Default::default()
            },
            CatalogQuery {
                tvdb_id: Some(300_042),
                season: Some(1),
                episode: Some(3),
                limit: 50,
                ..Default::default()
            },
            CatalogQuery {
                rescue_only: true,
                min_bounty: Some(2.0),
                limit: 50,
                ..Default::default()
            },
            CatalogQuery {
                category: Some(2000),
                resolution: Some("2160p".into()),
                hdr_format: Some("HDR10+".into()),
                limit: 50,
                ..Default::default()
            },
        ];

        // Warm caches once and report per-query latency.
        for (idx, q) in queries.iter().enumerate() {
            let t0 = Instant::now();
            let hits = engine.search(q.clone()).await.unwrap();
            eprintln!(
                "  warmup q{idx}: hits={} time={:.3}ms",
                hits.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }

        let mut samples_ms: Vec<f64> = Vec::with_capacity(140);
        let mut per_q_max = vec![0.0f64; queries.len()];
        for round in 0..20 {
            let qi = round % queries.len();
            let q = queries[qi].clone();
            for _ in 0..7 {
                let t0 = Instant::now();
                let hits = engine.search(q.clone()).await.unwrap();
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                assert!(hits.iter().all(|h| h.quarantined_state == "active"));
                if elapsed > per_q_max[qi] {
                    per_q_max[qi] = elapsed;
                }
                samples_ms.push(elapsed);
            }
        }
        eprintln!("  per-query max ms: {per_q_max:?}");
        samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = samples_ms[samples_ms.len() / 2];
        let p95 = samples_ms[(samples_ms.len() * 95) / 100];
        let p99 = samples_ms[(samples_ms.len() * 99) / 100];
        let rss_mib = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|kb| kb / 1024.0)
            .unwrap_or(0.0);
        eprintln!(
            "100k catalog benchmark: seed={seed_ms:.1}ms p50={p50:.3}ms p95={p95:.3}ms p99={p99:.3}ms rss={rss_mib:.1}MiB"
        );
        // Strict < 5ms p99 in release; < 15ms p99 in unoptimized debug builds.
        let threshold_ms = if cfg!(debug_assertions) { 15.0 } else { 5.0 };
        assert!(
            p99 < threshold_ms,
            "100k catalog search p99={p99:.3}ms exceeded {threshold_ms}ms"
        );
        assert!(rss_mib < 256.0, "RSS {rss_mib:.1}MiB exceeded 256 MiB");
        assert!(!dir.path().join("swarm_catalog_100k.db-shm").exists());
    }
}
