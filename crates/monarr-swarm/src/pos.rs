//! 2-Phase Wake-then-Tight-Burst BEP-52 Proof-of-Seeding, bilateral `SwapReceipt`
//! tit-for-tat verifier, and indistinguishable Mystery-Shopper selective-service defense.
//!
//! # Zero Witness File Storage
//! Witnesses store only [`PosFileManifest`] metadata (`info_hash`, `file_index`, `file_length`,
//! `piece_length`, BEP-52 `pieces_root`). Phase 1 (`PosWake`) discloses **zero block indices** and
//! allows a `15s` HDD spin-up budget; Phase 2 (`PosBurstChallenge`) requests `K = 8` random 16 KiB
//! blocks across distinct pieces verified directly via
//! [`monarr_metainfo::merkle::verify_merkle_proof_for_file`].

use chrono::{DateTime, Duration, Utc};
use monarr_bt::swarm_noise::{MyceliumMessage, PosBlockProof};
use monarr_metainfo::merkle::{
    verify_merkle_proof_for_file, zero_hash_at_layer, MERKLE_BLOCK_SIZE,
};
use monarr_swarm_crypto::certs::{
    adaptive_witness_quorum, StandingState, SwarmStandingLease, SwarmSupernodeCert,
};
use monarr_swarm_crypto::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, validate_hex32, verify_ed25519_b64, AlgId,
    SwarmCryptoError, SwarmSigningKey, PROTO_EPOCH_V1,
};
use monarr_swarm_econ::{SubnetPrefix, ViolationKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use uuid::Uuid;

use crate::quorum::{QuorumError, SupernodeSigner};

/// Phase-1 cold-HDD spin-up wake budget (`15_000 ms`).
pub const POS_WAKE_BUDGET_MS: u64 = 15_000;
/// Number of random 16 KiB blocks requested per Phase-2 PoS burst (`K = 8` distinct pieces).
pub const POS_BURST_BLOCK_COUNT: usize = 8;
/// Lower clamp bound on the Phase-2 burst processing + jitter budget (`500 ms`).
pub const POS_BURST_CLAMP_MIN_MS: u64 = 500;
/// Upper clamp bound on the Phase-2 burst processing + jitter budget (`1_200 ms`).
pub const POS_BURST_CLAMP_MAX_MS: u64 = 1_200;
/// Fixed disk/proof processing allowance added inside the clamped Phase-2 window (`350 ms`).
pub const POS_BURST_OVERHEAD_MS: u64 = 350;
/// Consecutive PoS burst/wake failures required before raising a Tier-1C strike.
pub const POS_CONSECUTIVE_FAILURES_FOR_TIER1C: u32 = 3;

/// Cadence for bilateral signed `SwapReceipt` messages (`16 MiB`).
pub const SWAP_RECEIPT_CADENCE_BYTES: u64 = 16 * 1024 * 1024;
/// Numerator for the `1.05x` total-bytes upload credit cap across ALL uploaders.
pub const SWAP_CREDIT_CAP_NUM: u128 = 105;
/// Denominator for the `1.05x` total-bytes upload credit cap across ALL uploaders.
pub const SWAP_CREDIT_CAP_DEN: u128 = 100;
/// Percentage threshold (`10%` of `total_bytes`) activating a leecher HnR obligation.
pub const HNR_ACTIVATION_PCT_NUM: u128 = 10;
/// Percentage denominator (`100`).
pub const HNR_ACTIVATION_PCT_DEN: u128 = 100;

/// Minimum observed `0`-block stall duration (`120s`) for a valid `ChokeTimeoutReport`.
pub const MIN_CHOKE_TIMEOUT_SECS: u64 = 120;
/// Minimum disjoint cross-sponsor AND cross-subnet choke reports to trigger a Mystery-Shopper probe.
pub const MIN_CHOKE_REPORTS_FOR_PROBE: usize = 2;
/// Minimum independent failed Mystery-Shopper probes (while passing PoS) for Tier-2 fraud ruling.
pub const MIN_MYSTERY_PROBE_FAILURES: usize = 2;

/// Canonical domain tag for signed bilateral `SwapReceipt` transcripts.
pub const DOMAIN_SWAP_RECEIPT: &str = "monarr.swarm.swap_receipt.v1";
/// Canonical domain tag for signed `ChokeTimeoutReport` transcripts.
pub const DOMAIN_CHOKE_REPORT: &str = "monarr.swarm.choke_report.v1";

/// Errors produced by PoS verification, SwapReceipt accounting, or selective-service defense.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PosError {
    #[error("invalid PoS manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid RTT sample set")]
    EmptyRttSamples,
    #[error("unexpected challenge_id in PoS response")]
    ChallengeIdMismatch,
    #[error("PoS response block indices mismatch challenge")]
    BlockIndexMismatch,
    #[error("invalid SwapReceipt: {0}")]
    InvalidSwapReceipt(String),
    #[error("invalid ChokeTimeoutReport: {0}")]
    InvalidChokeReport(String),
    #[error("unknown peer signing key: {0}")]
    UnknownPeer(String),
    #[error("cryptographic error: {0}")]
    Crypto(#[from] SwarmCryptoError),
    #[error("quorum error: {0}")]
    Quorum(#[from] QuorumError),
}

/// Exported PoS wake & burst timing margins surfaced to operators and `swarm_obligations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PosWakeMargin {
    pub last_wake_ms: u64,
    pub wake_budget_ms: u64,
    pub last_burst_ms: u64,
    pub burst_budget_ms: u64,
}

impl PosWakeMargin {
    pub const fn new(last_wake_ms: u64, last_burst_ms: u64, burst_budget_ms: u64) -> Self {
        Self {
            last_wake_ms,
            wake_budget_ms: POS_WAKE_BUDGET_MS,
            last_burst_ms,
            burst_budget_ms,
        }
    }

    pub const fn wake_headroom_ms(&self) -> u64 {
        self.wake_budget_ms.saturating_sub(self.last_wake_ms)
    }

    pub const fn burst_headroom_ms(&self) -> u64 {
        self.burst_budget_ms.saturating_sub(self.last_burst_ms)
    }

    pub const fn within_budget(&self) -> bool {
        self.last_wake_ms <= self.wake_budget_ms && self.last_burst_ms <= self.burst_budget_ms
    }
}

/// Compute the 20th-percentile RTT baseline (`rtt_p20_baseline`) resistant to handshake-RTT padding.
pub fn compute_rtt_p20_baseline_ms(samples_ms: &[u64]) -> Result<u64, PosError> {
    if samples_ms.is_empty() {
        return Err(PosError::EmptyRttSamples);
    }
    let mut sorted = samples_ms.to_vec();
    sorted.sort_unstable();
    // Nearest-rank lower quintile (`floor(0.20 * (n - 1))`).
    let idx = (sorted.len() - 1) / 5;
    Ok(sorted[idx])
}

/// Compute the non-manipulable Phase-2 burst deadline:
/// `D_burst = rtt_p20_baseline + clamp(2.0 * rtt_p20_baseline + 350ms, 500ms, 1200ms)`.
pub fn compute_burst_deadline_ms(rtt_p20_baseline_ms: u64) -> u64 {
    let inner = rtt_p20_baseline_ms
        .saturating_mul(2)
        .saturating_add(POS_BURST_OVERHEAD_MS)
        .clamp(POS_BURST_CLAMP_MIN_MS, POS_BURST_CLAMP_MAX_MS);
    rtt_p20_baseline_ms.saturating_add(inner)
}

/// Lightweight manifest metadata retained by Witnesses (zero media bytes stored!).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PosFileManifest {
    pub info_hash: [u8; 32],
    pub file_index: u32,
    pub file_length: u64,
    pub piece_length: u32,
    pub pieces_root: [u8; 32],
}

impl PosFileManifest {
    /// Validate BEP-52 sizing constraints and return `(total_blocks, blocks_per_piece, total_pieces)`.
    pub fn validate(&self) -> Result<(u64, u64, u64), PosError> {
        let block_size = u64::from(MERKLE_BLOCK_SIZE);
        if self.file_length == 0 {
            return Err(PosError::InvalidManifest("file_length must be > 0".into()));
        }
        let pl = u64::from(self.piece_length);
        if pl < block_size || !self.piece_length.is_power_of_two() {
            return Err(PosError::InvalidManifest(
                "piece_length must be a power of two >= 16384".into(),
            ));
        }
        let total_blocks = self.file_length.div_ceil(block_size);
        let blocks_per_piece = pl / block_size;
        let total_pieces = self.file_length.div_ceil(pl);
        Ok((total_blocks, blocks_per_piece, total_pieces))
    }

    /// Exact expected byte length of 16 KiB block `block_index` inside this file.
    pub fn expected_block_len(&self, block_index: u32) -> Result<usize, PosError> {
        let block_size = u64::from(MERKLE_BLOCK_SIZE);
        let offset = u64::from(block_index)
            .checked_mul(block_size)
            .ok_or_else(|| PosError::InvalidManifest("block offset overflow".into()))?;
        if offset >= self.file_length {
            return Err(PosError::InvalidManifest(format!(
                "block_index {block_index} out of range for file_length {}",
                self.file_length
            )));
        }
        Ok((self.file_length - offset).min(block_size) as usize)
    }
}

/// Active 2-phase PoS challenge state held in Witness memory (zero file bytes stored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPosChallenge {
    pub challenge_id: [u8; 32],
    pub seeder_id: Uuid,
    pub manifest: PosFileManifest,
    pub rtt_p20_baseline_ms: u64,
    pub burst_budget_ms: u64,
    pub wake_elapsed_ms: Option<u64>,
    pub block_indices: Option<Vec<u32>>,
    pub burst_nonce: Option<[u8; 32]>,
}

/// Final outcome of verifying a 2-phase Wake-then-Tight-Burst PoS exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PosOutcome {
    Passed,
    WakeTimeout,
    BurstDeadlineExceeded,
    InvalidBlockLength { block_index: u32 },
    InvalidMerkleProof { block_index: u32 },
}

/// Complete Witness verification result including [`PosWakeMargin`] and strike signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PosVerificationResult {
    pub challenge_id: [u8; 32],
    pub seeder_id: Uuid,
    pub outcome: PosOutcome,
    pub margin: PosWakeMargin,
    pub consecutive_failures: u32,
    pub tier1c_strike: bool,
}

/// Witness coordinator for 2-phase Wake-then-Tight-Burst BEP-52 PoS challenges.
#[derive(Debug, Default)]
pub struct PosCoordinator {
    consecutive_failures: BTreeMap<Uuid, u32>,
}

impl PosCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current consecutive PoS failure count for `seeder_id`.
    pub fn consecutive_failures(&self, seeder_id: Uuid) -> u32 {
        self.consecutive_failures
            .get(&seeder_id)
            .copied()
            .unwrap_or(0)
    }

    /// Phase 1: emit `MyceliumMessage::PosWake` containing **zero block indices**.
    pub fn start_phase1_wake(
        &self,
        seeder_id: Uuid,
        manifest: PosFileManifest,
        rtt_samples_ms: &[u64],
        challenge_id: [u8; 32],
    ) -> Result<(PendingPosChallenge, MyceliumMessage), PosError> {
        let (_total_blocks, _bpp, total_pieces) = manifest.validate()?;
        if total_pieces < POS_BURST_BLOCK_COUNT as u64 {
            return Err(PosError::InvalidManifest(format!(
                "file has {total_pieces} pieces; PoS burst requires >= {POS_BURST_BLOCK_COUNT} distinct pieces"
            )));
        }
        let rtt_p20 = compute_rtt_p20_baseline_ms(rtt_samples_ms)?;
        let burst_budget_ms = compute_burst_deadline_ms(rtt_p20);
        let wake_msg = MyceliumMessage::PosWake {
            challenge_id,
            info_hash: manifest.info_hash,
            file_index: manifest.file_index,
        };
        let state = PendingPosChallenge {
            challenge_id,
            seeder_id,
            manifest,
            rtt_p20_baseline_ms: rtt_p20,
            burst_budget_ms,
            wake_elapsed_ms: None,
            block_indices: None,
            burst_nonce: None,
        };
        Ok((state, wake_msg))
    }

    /// Handle Phase-1 `PosReady` and, if within `15s`, emit Phase-2 `PosBurstChallenge` selecting
    /// `K = 8` random 16 KiB blocks across **distinct pieces**.
    pub fn handle_phase1_ready_and_issue_burst(
        &mut self,
        pending: &mut PendingPosChallenge,
        ready_msg: &MyceliumMessage,
        wake_elapsed_ms: u64,
        epoch_beacon: &[u8; 32],
        burst_nonce: [u8; 32],
    ) -> Result<Result<MyceliumMessage, PosVerificationResult>, PosError> {
        let MyceliumMessage::PosReady { challenge_id } = ready_msg else {
            return Err(PosError::ChallengeIdMismatch);
        };
        if *challenge_id != pending.challenge_id {
            return Err(PosError::ChallengeIdMismatch);
        }
        pending.wake_elapsed_ms = Some(wake_elapsed_ms);

        if wake_elapsed_ms > POS_WAKE_BUDGET_MS {
            let failures = self.bump_failure(pending.seeder_id);
            let res = PosVerificationResult {
                challenge_id: pending.challenge_id,
                seeder_id: pending.seeder_id,
                outcome: PosOutcome::WakeTimeout,
                margin: PosWakeMargin::new(wake_elapsed_ms, 0, pending.burst_budget_ms),
                consecutive_failures: failures,
                tier1c_strike: failures >= POS_CONSECUTIVE_FAILURES_FOR_TIER1C,
            };
            return Ok(Err(res));
        }

        let block_indices = select_distinct_piece_blocks(
            &pending.manifest,
            epoch_beacon,
            &pending.challenge_id,
            &burst_nonce,
        )?;
        pending.block_indices = Some(block_indices.clone());
        pending.burst_nonce = Some(burst_nonce);
        Ok(Ok(MyceliumMessage::PosBurstChallenge {
            challenge_id: pending.challenge_id,
            block_indices,
            nonce: burst_nonce,
        }))
    }

    /// Phase 2: verify `PosBurstProof` timing against `D_burst` and validate every block proof
    /// via [`monarr_metainfo::merkle::verify_merkle_proof_for_file`].
    pub fn verify_phase2_burst_proof(
        &mut self,
        pending: &PendingPosChallenge,
        proof_msg: &MyceliumMessage,
        burst_elapsed_ms: u64,
    ) -> Result<PosVerificationResult, PosError> {
        let wake_ms = pending
            .wake_elapsed_ms
            .ok_or_else(|| PosError::InvalidManifest("Phase 1 PosReady not recorded".into()))?;
        let expected_indices = pending
            .block_indices
            .as_ref()
            .ok_or_else(|| PosError::InvalidManifest("Phase 2 challenge not issued".into()))?;
        let MyceliumMessage::PosBurstProof {
            challenge_id,
            blocks,
        } = proof_msg
        else {
            return Err(PosError::ChallengeIdMismatch);
        };
        if *challenge_id != pending.challenge_id {
            return Err(PosError::ChallengeIdMismatch);
        }
        if blocks.len() != expected_indices.len()
            || blocks
                .iter()
                .zip(expected_indices.iter())
                .any(|(b, &idx)| b.block_index != idx)
        {
            return Err(PosError::BlockIndexMismatch);
        }

        let margin = PosWakeMargin::new(wake_ms, burst_elapsed_ms, pending.burst_budget_ms);
        if burst_elapsed_ms > pending.burst_budget_ms {
            let failures = self.bump_failure(pending.seeder_id);
            return Ok(PosVerificationResult {
                challenge_id: pending.challenge_id,
                seeder_id: pending.seeder_id,
                outcome: PosOutcome::BurstDeadlineExceeded,
                margin,
                consecutive_failures: failures,
                tier1c_strike: failures >= POS_CONSECUTIVE_FAILURES_FOR_TIER1C,
            });
        }

        for block in blocks {
            let expected_len = pending.manifest.expected_block_len(block.block_index)?;
            if block.data.len() != expected_len {
                let failures = self.bump_failure(pending.seeder_id);
                return Ok(PosVerificationResult {
                    challenge_id: pending.challenge_id,
                    seeder_id: pending.seeder_id,
                    outcome: PosOutcome::InvalidBlockLength {
                        block_index: block.block_index,
                    },
                    margin,
                    consecutive_failures: failures,
                    tier1c_strike: failures >= POS_CONSECUTIVE_FAILURES_FOR_TIER1C,
                });
            }
            let leaf_hash: [u8; 32] = Sha256::digest(&block.data).into();
            let valid = verify_merkle_proof_for_file(
                &pending.manifest.pieces_root,
                pending.manifest.file_length,
                0,
                block.block_index,
                &[leaf_hash],
                &block.merkle_proof,
            );
            if !valid {
                let failures = self.bump_failure(pending.seeder_id);
                return Ok(PosVerificationResult {
                    challenge_id: pending.challenge_id,
                    seeder_id: pending.seeder_id,
                    outcome: PosOutcome::InvalidMerkleProof {
                        block_index: block.block_index,
                    },
                    margin,
                    consecutive_failures: failures,
                    tier1c_strike: failures >= POS_CONSECUTIVE_FAILURES_FOR_TIER1C,
                });
            }
        }

        self.consecutive_failures.insert(pending.seeder_id, 0);
        Ok(PosVerificationResult {
            challenge_id: pending.challenge_id,
            seeder_id: pending.seeder_id,
            outcome: PosOutcome::Passed,
            margin,
            consecutive_failures: 0,
            tier1c_strike: false,
        })
    }

    fn bump_failure(&mut self, seeder_id: Uuid) -> u32 {
        let entry = self.consecutive_failures.entry(seeder_id).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }
}

/// Deterministically select `K = 8` distinct pieces and one random 16 KiB block inside each piece.
fn select_distinct_piece_blocks(
    manifest: &PosFileManifest,
    epoch_beacon: &[u8; 32],
    challenge_id: &[u8; 32],
    burst_nonce: &[u8; 32],
) -> Result<Vec<u32>, PosError> {
    let (total_blocks, blocks_per_piece, total_pieces) = manifest.validate()?;
    if total_pieces < POS_BURST_BLOCK_COUNT as u64 {
        return Err(PosError::InvalidManifest(
            "insufficient pieces for distinct PoS burst".into(),
        ));
    }
    let mut selected_pieces = BTreeSet::new();
    let mut selected_blocks = Vec::with_capacity(POS_BURST_BLOCK_COUNT);
    let mut counter: u64 = 0;

    while selected_blocks.len() < POS_BURST_BLOCK_COUNT {
        let mut h = blake3::Hasher::new();
        h.update(b"monarr.swarm.pos_select.v1");
        h.update(epoch_beacon);
        h.update(challenge_id);
        h.update(burst_nonce);
        h.update(&counter.to_le_bytes());
        counter = counter.wrapping_add(1);
        let out = h.finalize();
        let bytes = out.as_bytes();
        let p_draw = u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes"));
        let b_draw = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
        let piece_idx = p_draw % total_pieces;
        if !selected_pieces.insert(piece_idx) {
            continue;
        }
        let piece_start_block = piece_idx * blocks_per_piece;
        let blocks_in_piece = (total_blocks - piece_start_block).min(blocks_per_piece);
        let block_idx = piece_start_block + (b_draw % blocks_in_piece);
        let block_u32 = u32::try_from(block_idx)
            .map_err(|_| PosError::InvalidManifest("block_index exceeds u32".into()))?;
        selected_blocks.push(block_u32);
    }
    Ok(selected_blocks)
}

/// Prebuilt BEP-52 layer-0 Merkle tree supporting O(log N) inclusion proofs for multiple blocks.
pub struct Bep52MerkleTree {
    levels: Vec<Vec<[u8; 32]>>,
    total_blocks: usize,
}

impl Bep52MerkleTree {
    /// Build a BEP-52 layer-0 Merkle tree once from `file_bytes`.
    pub fn from_bytes(file_bytes: &[u8], piece_length: u32) -> Result<Self, PosError> {
        let block_size = MERKLE_BLOCK_SIZE as usize;
        let pl = piece_length as usize;
        if file_bytes.is_empty() || pl < block_size || !piece_length.is_power_of_two() {
            return Err(PosError::InvalidManifest(
                "invalid file_bytes or piece_length".into(),
            ));
        }
        let total_blocks = file_bytes.len().div_ceil(block_size);
        let target_leaves = total_blocks.next_power_of_two();
        let mut layer: Vec<[u8; 32]> = Vec::with_capacity(target_leaves);
        for chunk in file_bytes.chunks(block_size) {
            layer.push(Sha256::digest(chunk).into());
        }
        while layer.len() < target_leaves {
            layer.push(zero_hash_at_layer(0));
        }

        let mut levels = Vec::new();
        while layer.len() > 1 {
            let pairs = layer.len() / 2;
            let mut next = Vec::with_capacity(pairs);
            for i in 0..pairs {
                let mut hasher = Sha256::new();
                hasher.update(layer[i * 2]);
                hasher.update(layer[i * 2 + 1]);
                next.push(hasher.finalize().into());
            }
            levels.push(layer);
            layer = next;
        }
        Ok(Self {
            levels,
            total_blocks,
        })
    }

    /// Extract a `PosBlockProof` for `block_index` in O(log N) without recomputing leaves.
    pub fn proof(&self, file_bytes: &[u8], block_index: u32) -> Result<PosBlockProof, PosError> {
        let idx = block_index as usize;
        if idx >= self.total_blocks {
            return Err(PosError::InvalidManifest("block_index out of range".into()));
        }
        let block_size = MERKLE_BLOCK_SIZE as usize;
        let mut uncles = Vec::with_capacity(self.levels.len());
        let mut pos = idx;
        for level in &self.levels {
            uncles.push(level[pos ^ 1]);
            pos >>= 1;
        }
        let start = idx * block_size;
        let end = (start + block_size).min(file_bytes.len());
        Ok(PosBlockProof {
            block_index,
            data: file_bytes[start..end].to_vec(),
            merkle_proof: uncles,
        })
    }
}

/// Build a BEP-52 layer-0 `PosBlockProof` for a file byte slice (used by seeders & tests).
pub fn build_bep52_block_proof(
    file_bytes: &[u8],
    piece_length: u32,
    block_index: u32,
) -> Result<PosBlockProof, PosError> {
    Bep52MerkleTree::from_bytes(file_bytes, piece_length)?.proof(file_bytes, block_index)
}

/// Signed bilateral `SwapReceipt` matching wire opcode `0x84`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwapReceiptRecord {
    pub swarm_id_hex: String,
    pub info_hash: [u8; 32],
    pub epoch_day: u64,
    pub uploader_id: String,
    pub downloader_id: String,
    pub cumulative_bytes: u64,
    pub piece_acc_hex: String,
    pub session_nonce: [u8; 32],
    pub downloader_sig_b64: String,
}

impl SwapReceiptRecord {
    /// Canonical signing bytes covered by `downloader_sig_b64`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, PosError> {
        let _ = validate_hex32(&self.swarm_id_hex, "swarm_id_hex")?;
        let _ = validate_hex32(&self.piece_acc_hex, "piece_acc_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_SWAP_RECEIPT,
            &self.swarm_id_hex,
            hex::encode(self.info_hash),
            self.epoch_day,
            &self.uploader_id,
            &self.downloader_id,
            self.cumulative_bytes,
            &self.piece_acc_hex,
            hex::encode(self.session_nonce),
        ))
        .map_err(|e| PosError::InvalidSwapReceipt(e.to_string()))
    }

    /// Sign a `SwapReceiptRecord` as `downloader_key`.
    #[allow(clippy::too_many_arguments)]
    pub fn sign(
        swarm_id_hex: impl Into<String>,
        info_hash: [u8; 32],
        epoch_day: u64,
        uploader_id: impl Into<String>,
        downloader_id: impl Into<String>,
        cumulative_bytes: u64,
        piece_acc_hex: impl Into<String>,
        session_nonce: [u8; 32],
        downloader_key: &SwarmSigningKey,
    ) -> Result<Self, PosError> {
        let mut rec = Self {
            swarm_id_hex: swarm_id_hex.into(),
            info_hash,
            epoch_day,
            uploader_id: uploader_id.into(),
            downloader_id: downloader_id.into(),
            cumulative_bytes,
            piece_acc_hex: piece_acc_hex.into(),
            session_nonce,
            downloader_sig_b64: String::new(),
        };
        let msg = rec.signing_bytes()?;
        rec.downloader_sig_b64 = downloader_key.sign_b64(&msg);
        Ok(rec)
    }

    /// Convert to wire [`MyceliumMessage::SwapReceipt`].
    pub fn to_wire_message(&self) -> MyceliumMessage {
        MyceliumMessage::SwapReceipt {
            info_hash: self.info_hash,
            epoch_day: self.epoch_day,
            uploader_id: self.uploader_id.clone(),
            downloader_id: self.downloader_id.clone(),
            cumulative_bytes: self.cumulative_bytes,
            piece_acc_hex: self.piece_acc_hex.clone(),
            session_nonce: self.session_nonce,
            downloader_sig_b64: self.downloader_sig_b64.clone(),
        }
    }
}

/// Accounting result of verifying a bilateral `SwapReceipt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapReceiptOutcome {
    pub delta_received_bytes: u64,
    pub credited_bytes: u64,
    pub total_received_for_downloader: u64,
    pub total_credited_for_downloader: u64,
    pub credit_cap_bytes: u64,
    pub hnr_obligation_opened: bool,
    pub hnr_newly_opened: bool,
}

type SwapSessionKey = ([u8; 32], String, String, [u8; 32]);
type DownloaderInfoHashKey = ([u8; 32], String);

/// Bilateral `SwapReceipt` tit-for-tat verifier enforcing:
/// - Ed25519 downloader signature verification and anti-self-dealing (`uploader != downloader`)
/// - Monotonic per-session byte progression
/// - Hard cap across ALL uploaders per `(downloader_id, info_hash)` at **`1.05x total_bytes`**
/// - Automatic HnR obligation opening at **`>= 10% total_bytes`** even with zero tracker announces
#[derive(Debug)]
pub struct SwapReceiptVerifier {
    swarm_id_hex: String,
    member_pubkeys: BTreeMap<String, [u8; 32]>,
    session_high_water: BTreeMap<SwapSessionKey, u64>,
    downloader_received: BTreeMap<DownloaderInfoHashKey, u64>,
    downloader_credited: BTreeMap<DownloaderInfoHashKey, u64>,
    hnr_opened: BTreeSet<DownloaderInfoHashKey>,
}

impl SwapReceiptVerifier {
    pub fn new(swarm_id_hex: impl Into<String>) -> Result<Self, PosError> {
        let swarm_id_hex = swarm_id_hex.into();
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        Ok(Self {
            swarm_id_hex,
            member_pubkeys: BTreeMap::new(),
            session_high_water: BTreeMap::new(),
            downloader_received: BTreeMap::new(),
            downloader_credited: BTreeMap::new(),
            hnr_opened: BTreeSet::new(),
        })
    }

    pub fn register_member_pubkey(&mut self, member_id: impl Into<String>, pubkey: [u8; 32]) {
        self.member_pubkeys.insert(member_id.into(), pubkey);
    }

    pub fn is_hnr_obligation_open(&self, info_hash: &[u8; 32], downloader_id: &str) -> bool {
        self.hnr_opened
            .contains(&(*info_hash, downloader_id.to_string()))
    }

    /// Compute the exact hard upload credit cap (`1.05x total_bytes`) using overflow-safe integer math.
    pub fn credit_cap_bytes(total_bytes: u64) -> u64 {
        let cap = (u128::from(total_bytes) * SWAP_CREDIT_CAP_NUM) / SWAP_CREDIT_CAP_DEN;
        cap.min(u128::from(u64::MAX)) as u64
    }

    /// Returns `true` when `received_bytes >= 10%` of `total_bytes`.
    pub fn meets_hnr_activation(received_bytes: u64, total_bytes: u64) -> bool {
        total_bytes > 0
            && u128::from(received_bytes) * HNR_ACTIVATION_PCT_DEN
                >= u128::from(total_bytes) * HNR_ACTIVATION_PCT_NUM
    }

    /// Verify and apply a signed [`SwapReceiptRecord`].
    pub fn verify_and_record(
        &mut self,
        receipt: &SwapReceiptRecord,
        total_bytes: u64,
    ) -> Result<SwapReceiptOutcome, PosError> {
        if total_bytes == 0 {
            return Err(PosError::InvalidSwapReceipt(
                "total_bytes must be > 0".into(),
            ));
        }
        if receipt.swarm_id_hex != self.swarm_id_hex {
            return Err(PosError::InvalidSwapReceipt("swarm_id_hex mismatch".into()));
        }
        if receipt.uploader_id.trim().is_empty() || receipt.downloader_id.trim().is_empty() {
            return Err(PosError::InvalidSwapReceipt(
                "uploader_id and downloader_id must be non-empty".into(),
            ));
        }
        if receipt.uploader_id == receipt.downloader_id {
            return Err(PosError::InvalidSwapReceipt(
                "self-dealing SwapReceipt rejected".into(),
            ));
        }
        if receipt.cumulative_bytes == 0 {
            return Err(PosError::InvalidSwapReceipt(
                "cumulative_bytes must be > 0".into(),
            ));
        }
        let pk = self
            .member_pubkeys
            .get(&receipt.downloader_id)
            .ok_or_else(|| PosError::UnknownPeer(receipt.downloader_id.clone()))?;
        let msg = receipt.signing_bytes()?;
        verify_ed25519_b64(pk, &msg, &receipt.downloader_sig_b64)?;

        let sess_key = (
            receipt.info_hash,
            receipt.uploader_id.clone(),
            receipt.downloader_id.clone(),
            receipt.session_nonce,
        );
        let prev = self.session_high_water.get(&sess_key).copied().unwrap_or(0);
        if receipt.cumulative_bytes <= prev {
            return Err(PosError::InvalidSwapReceipt(
                "non-monotonic or replayed SwapReceipt cumulative_bytes".into(),
            ));
        }
        let delta = receipt.cumulative_bytes - prev;
        self.session_high_water
            .insert(sess_key, receipt.cumulative_bytes);

        let cap = Self::credit_cap_bytes(total_bytes);
        let dl_key = (receipt.info_hash, receipt.downloader_id.clone());
        let prev_credited = self.downloader_credited.get(&dl_key).copied().unwrap_or(0);
        let remaining_cap = cap.saturating_sub(prev_credited);
        let credited_bytes = delta.min(remaining_cap);
        let total_credited = prev_credited.saturating_add(credited_bytes);
        self.downloader_credited
            .insert(dl_key.clone(), total_credited);

        let prev_received = self.downloader_received.get(&dl_key).copied().unwrap_or(0);
        let total_received = prev_received.saturating_add(delta);
        self.downloader_received
            .insert(dl_key.clone(), total_received);

        let meets_threshold = Self::meets_hnr_activation(total_received, total_bytes);
        let hnr_newly_opened = meets_threshold && self.hnr_opened.insert(dl_key);

        Ok(SwapReceiptOutcome {
            delta_received_bytes: delta,
            credited_bytes,
            total_received_for_downloader: total_received,
            total_credited_for_downloader: total_credited,
            credit_cap_bytes: cap,
            hnr_obligation_opened: meets_threshold,
            hnr_newly_opened,
        })
    }
}

/// Signed report accusing a `HaveAll` peer of selective-service choking (`0` blocks over `>= 120s`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChokeTimeoutReport {
    pub report_id: Uuid,
    pub swarm_id_hex: String,
    pub target_seeder_id: Uuid,
    pub reporter_id: Uuid,
    pub reporter_sponsor_cert_id: Uuid,
    pub reporter_subnet: SubnetPrefix,
    pub info_hash: [u8; 32],
    pub epoch_day: u64,
    pub seeder_had_all: bool,
    pub blocks_received: u64,
    pub elapsed_secs: u64,
    pub transcript_hash_hex: String,
    pub reporter_sig_b64: String,
}

impl ChokeTimeoutReport {
    /// Canonical signing bytes excluding `reporter_sig_b64`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, PosError> {
        let _ = validate_hex32(&self.swarm_id_hex, "swarm_id_hex")?;
        let _ = validate_hex32(&self.transcript_hash_hex, "transcript_hash_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_CHOKE_REPORT,
            &self.swarm_id_hex,
            self.report_id,
            self.target_seeder_id,
            self.reporter_id,
            self.reporter_sponsor_cert_id,
            &self.reporter_subnet,
            hex::encode(self.info_hash),
            self.epoch_day,
            self.seeder_had_all,
            self.blocks_received,
            self.elapsed_secs,
            &self.transcript_hash_hex,
        ))
        .map_err(|e| PosError::InvalidChokeReport(e.to_string()))
    }

    /// Sign a `ChokeTimeoutReport`, collapsing `reporter_ip` strictly to its `/24` v4 or `/48` v6 subnet.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_from_ip(
        swarm_id_hex: impl Into<String>,
        target_seeder_id: Uuid,
        reporter_id: Uuid,
        reporter_sponsor_cert_id: Uuid,
        reporter_ip: IpAddr,
        info_hash: [u8; 32],
        epoch_day: u64,
        seeder_had_all: bool,
        blocks_received: u64,
        elapsed_secs: u64,
        transcript_hash_hex: impl Into<String>,
        reporter_key: &SwarmSigningKey,
    ) -> Result<Self, PosError> {
        let mut rep = Self {
            report_id: Uuid::new_v4(),
            swarm_id_hex: swarm_id_hex.into(),
            target_seeder_id,
            reporter_id,
            reporter_sponsor_cert_id,
            reporter_subnet: SubnetPrefix::from_ip(reporter_ip),
            info_hash,
            epoch_day,
            seeder_had_all,
            blocks_received,
            elapsed_secs,
            transcript_hash_hex: transcript_hash_hex.into(),
            reporter_sig_b64: String::new(),
        };
        let msg = rep.signing_bytes()?;
        rep.reporter_sig_b64 = reporter_key.sign_b64(&msg);
        Ok(rep)
    }
}

/// Indistinguishable Quorum-signed ephemeral `Active` `SwarmStandingLease` probe descriptor.
///
/// Security invariant: carries **zero Witness flags**, **zero probe tags**, an ordinary `6h`
/// `Active` lease TTL, and requests only standard BitTorrent piece messages (never `0x80..=0x83`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MysteryShopperProbe {
    pub probe_id: Uuid,
    pub target_seeder_id: Uuid,
    pub info_hash: [u8; 32],
    pub epoch_day: u64,
    pub lease: SwarmStandingLease,
    pub lease_token: String,
    pub ephemeral_node_key_pubkey_b64: String,
}

impl MysteryShopperProbe {
    /// Returns the ordinary `scap1.<b64url>` lease token presented to the target peer.
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Always `false`: Mystery-Shopper probes never emit Mycelium PoS/extended opcodes (`0x80..=0x83`).
    pub const fn uses_mycelium_pos_opcodes(&self) -> bool {
        false
    }
}

/// Observed outcome of one independent Mystery-Shopper piece-download probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MysteryProbeObservation {
    pub probe_id: Uuid,
    pub target_seeder_id: Uuid,
    pub info_hash: [u8; 32],
    pub epoch_day: u64,
    pub probe_subnet: SubnetPrefix,
    pub blocks_received: u64,
    pub elapsed_secs: u64,
    pub target_passed_pos_in_epoch: bool,
}

/// Outcome of submitting a `ChokeTimeoutReport` to [`SelectiveServiceDefense`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChokeReportDecision {
    NeedsMoreIndependentReports {
        total_reports: usize,
        disjoint_pair_found: bool,
    },
    TriggerMysteryShopper,
}

/// Verdict produced after evaluating Mystery-Shopper probe observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectiveServiceVerdict {
    ProbePassed,
    AwaitingSecondProbe {
        failed_probes: usize,
    },
    InconclusiveTargetFailedPos,
    Tier2SelectiveServiceFraud {
        target_seeder_id: Uuid,
        epoch_day: u64,
        void_epoch_pos_and_bp: bool,
        strike_delta: u8,
        failed_probe_count: usize,
    },
}

type ChokeBucketKey = (Uuid, [u8; 32], u64);

/// Selective-service anti-choke defense requiring disjoint cross-sponsor AND cross-`/24`/`/48`
/// reports before dispatching indistinguishable Mystery-Shopper probes.
#[derive(Debug)]
pub struct SelectiveServiceDefense {
    swarm_id_hex: String,
    reporter_pubkeys: BTreeMap<Uuid, [u8; 32]>,
    reports: BTreeMap<ChokeBucketKey, Vec<ChokeTimeoutReport>>,
    failed_probes: BTreeMap<ChokeBucketKey, BTreeMap<Uuid, SubnetPrefix>>,
}

impl SelectiveServiceDefense {
    pub fn new(swarm_id_hex: impl Into<String>) -> Result<Self, PosError> {
        let swarm_id_hex = swarm_id_hex.into();
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        Ok(Self {
            swarm_id_hex,
            reporter_pubkeys: BTreeMap::new(),
            reports: BTreeMap::new(),
            failed_probes: BTreeMap::new(),
        })
    }

    pub fn register_reporter(&mut self, reporter_id: Uuid, pubkey: [u8; 32]) {
        self.reporter_pubkeys.insert(reporter_id, pubkey);
    }

    /// Validate and ingest a signed [`ChokeTimeoutReport`], triggering Mystery-Shopper ONLY when
    /// at least `2` reports come from **distinct `sponsor_cert_id`s AND distinct `/24` v4 / `/48` v6 subnets**.
    pub fn submit_choke_report(
        &mut self,
        report: ChokeTimeoutReport,
    ) -> Result<ChokeReportDecision, PosError> {
        if report.swarm_id_hex != self.swarm_id_hex {
            return Err(PosError::InvalidChokeReport("swarm_id_hex mismatch".into()));
        }
        if !report.seeder_had_all {
            return Err(PosError::InvalidChokeReport(
                "seeder must have HaveAll to report selective choke".into(),
            ));
        }
        if report.blocks_received != 0 {
            return Err(PosError::InvalidChokeReport(
                "choke timeout requires blocks_received == 0".into(),
            ));
        }
        if report.elapsed_secs < MIN_CHOKE_TIMEOUT_SECS {
            return Err(PosError::InvalidChokeReport(format!(
                "elapsed_secs ({}) must be >= {MIN_CHOKE_TIMEOUT_SECS}",
                report.elapsed_secs
            )));
        }
        if report.reporter_id == report.target_seeder_id {
            return Err(PosError::InvalidChokeReport(
                "reporter cannot report itself".into(),
            ));
        }
        let pk = self
            .reporter_pubkeys
            .get(&report.reporter_id)
            .ok_or_else(|| PosError::UnknownPeer(report.reporter_id.to_string()))?;
        let msg = report.signing_bytes()?;
        verify_ed25519_b64(pk, &msg, &report.reporter_sig_b64)?;

        let key = (report.target_seeder_id, report.info_hash, report.epoch_day);
        let bucket = self.reports.entry(key).or_default();
        if !bucket.iter().any(|r| r.report_id == report.report_id) {
            bucket.push(report);
        }

        let disjoint_pair_found = has_disjoint_report_pair(bucket);
        if disjoint_pair_found && bucket.len() >= MIN_CHOKE_REPORTS_FOR_PROBE {
            Ok(ChokeReportDecision::TriggerMysteryShopper)
        } else {
            Ok(ChokeReportDecision::NeedsMoreIndependentReports {
                total_reports: bucket.len(),
                disjoint_pair_found,
            })
        }
    }

    /// Mint an indistinguishable Quorum-signed ephemeral `Active` `SwarmStandingLease` probe
    /// descriptor carrying zero Witness flags and zero `0x80..=0x83` opcodes.
    #[allow(clippy::too_many_arguments)]
    pub fn mint_mystery_shopper_probe(
        &self,
        target_seeder_id: Uuid,
        info_hash: [u8; 32],
        epoch_day: u64,
        epoch_rev: u32,
        cluster_anchor_cert_id: Uuid,
        active_supernodes: &[SwarmSupernodeCert],
        witness_signers: &[&SupernodeSigner],
        now: DateTime<Utc>,
    ) -> Result<MysteryShopperProbe, PosError> {
        let mut seen_active = BTreeSet::new();
        let valid_active: Vec<SwarmSupernodeCert> = active_supernodes
            .iter()
            .filter(|c| {
                c.tree_depth == 0 && c.validate(now).is_ok() && seen_active.insert(c.cert_id)
            })
            .cloned()
            .collect();
        let policy = adaptive_witness_quorum(valid_active.len()).map_err(|_| {
            PosError::Quorum(QuorumError::InsufficientSupernodes {
                got: valid_active.len(),
                need: 3,
            })
        })?;
        let active_ids = seen_active;
        let mut chosen = Vec::new();
        let mut seen = BTreeSet::new();
        for w in witness_signers {
            let cid = w.cert.cert_id;
            if cid == cluster_anchor_cert_id || !active_ids.contains(&cid) || !seen.insert(cid) {
                continue;
            }
            chosen.push((w.key.clone(), w.cert.clone()));
            if chosen.len() == policy.panel_size {
                break;
            }
        }
        if chosen.len() < policy.threshold {
            return Err(PosError::Quorum(
                QuorumError::InsufficientNonSponsorWitnesses {
                    got: chosen.len(),
                    need: policy.threshold,
                },
            ));
        }

        // Fresh ephemeral member cert ID and Ed25519 node key (never reuses any Witness cert ID).
        let ephem_member_id = Uuid::new_v4();
        let ephem_key = SwarmSigningKey::generate()?;
        let mut lease = SwarmStandingLease {
            proto_epoch: PROTO_EPOCH_V1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: self.swarm_id_hex.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id: ephem_member_id,
            cluster_anchor_cert_id,
            sponsor_cert_id: None,
            standing_state: StandingState::Active,
            issued_at: now,
            expires_at: now + Duration::seconds(policy.lease_ttl_secs),
            operational_epoch_day: epoch_day,
            operational_epoch_rev: epoch_rev,
            sealed_epoch_psk_b64: None,
            witness_sigs: Vec::new(),
        };
        let refs: Vec<&(SwarmSigningKey, SwarmSupernodeCert)> = chosen.iter().collect();
        lease.sign_witnesses(&refs)?;
        let lease_token = lease.encode()?;

        Ok(MysteryShopperProbe {
            probe_id: lease.lease_id,
            target_seeder_id,
            info_hash,
            epoch_day,
            lease,
            lease_token,
            ephemeral_node_key_pubkey_b64: ephem_key.public_key_b64(),
        })
    }

    /// Record an observed Mystery-Shopper probe outcome and return Tier-2 fraud verdict
    /// (`+2` strikes, voids epoch PoS/BP) once `>= 2` independent probes fail while target passes PoS.
    pub fn record_probe_observation(
        &mut self,
        obs: &MysteryProbeObservation,
    ) -> SelectiveServiceVerdict {
        if obs.blocks_received > 0 || obs.elapsed_secs < MIN_CHOKE_TIMEOUT_SECS {
            return SelectiveServiceVerdict::ProbePassed;
        }
        if !obs.target_passed_pos_in_epoch {
            return SelectiveServiceVerdict::InconclusiveTargetFailedPos;
        }
        let key = (obs.target_seeder_id, obs.info_hash, obs.epoch_day);
        let failed = self.failed_probes.entry(key).or_default();
        // Count only independent probes from distinct probe IDs AND distinct subnets.
        let subnet_taken = failed
            .iter()
            .any(|(pid, subnet)| *pid != obs.probe_id && *subnet == obs.probe_subnet);
        if !subnet_taken {
            failed.insert(obs.probe_id, obs.probe_subnet.clone());
        }
        let count = failed.len();
        if count >= MIN_MYSTERY_PROBE_FAILURES {
            SelectiveServiceVerdict::Tier2SelectiveServiceFraud {
                target_seeder_id: obs.target_seeder_id,
                epoch_day: obs.epoch_day,
                void_epoch_pos_and_bp: true,
                strike_delta: ViolationKind::SelectiveServiceTampering
                    .tier()
                    .strike_delta(),
                failed_probe_count: count,
            }
        } else {
            SelectiveServiceVerdict::AwaitingSecondProbe {
                failed_probes: count,
            }
        }
    }
}

/// Exact pairwise disjointness check: exists `(i, j)` with distinct `reporter_id`,
/// distinct `reporter_sponsor_cert_id`, AND distinct `/24` v4 / `/48` v6 `reporter_subnet`.
fn has_disjoint_report_pair(reports: &[ChokeTimeoutReport]) -> bool {
    for (i, a) in reports.iter().enumerate() {
        for b in &reports[i + 1..] {
            if a.reporter_id != b.reporter_id
                && a.reporter_sponsor_cert_id != b.reporter_sponsor_cert_id
                && a.reporter_subnet != b.reporter_subnet
            {
                return true;
            }
        }
    }
    false
}

/// Helper validating a reporter's Ed25519 key string format when ingesting from wire JSON.
pub fn parse_reporter_pubkey(b64: &str) -> Result<[u8; 32], PosError> {
    decode_ed25519_pubkey_b64(b64).map_err(PosError::Crypto)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use monarr_metainfo::merkle::{compute_file_merkle_root, compute_piece_merkle_root};
    use monarr_swarm_crypto::certs::LeaseValidity;
    use monarr_swarm_crypto::generate_x25519_pubkey_b64;

    fn make_supernodes(count: usize, now: DateTime<Utc>) -> Vec<SupernodeSigner> {
        (0..count)
            .map(|i| {
                let key = SwarmSigningKey::generate().unwrap();
                let x_pk = generate_x25519_pubkey_b64().unwrap();
                let cert = SwarmSupernodeCert::new_uniform(
                    Uuid::new_v4(),
                    key.public_key_b64(),
                    x_pk,
                    hex::encode([(i as u8).wrapping_add(1); 32]),
                    10,
                    now - Duration::hours(1),
                );
                SupernodeSigner { cert, key }
            })
            .collect()
    }

    fn make_8piece_file_and_manifest() -> (Vec<u8>, PosFileManifest) {
        let piece_len = 32 * 1024usize; // 2 blocks per piece
        let pieces_count = 8usize;
        let mut file = Vec::with_capacity(piece_len * pieces_count);
        let mut piece_roots = Vec::with_capacity(pieces_count);
        for p in 0..pieces_count {
            let mut piece = vec![0u8; piece_len];
            for (i, b) in piece.iter_mut().enumerate() {
                *b = ((p * 37 + i * 13) & 0xFF) as u8;
            }
            piece_roots.push(compute_piece_merkle_root(&piece, piece_len));
            file.extend_from_slice(&piece);
        }
        let pieces_root = compute_file_merkle_root(&piece_roots, piece_len);
        let manifest = PosFileManifest {
            info_hash: [0x11; 32],
            file_index: 0,
            file_length: file.len() as u64,
            piece_length: piece_len as u32,
            pieces_root,
        };
        (file, manifest)
    }

    #[test]
    fn cold_10s_hdd_wake_passes_and_rtt_700ms_padded_cheater_fails_phase2() {
        let (file, manifest) = make_8piece_file_and_manifest();
        let seeder_id = Uuid::new_v4();
        let beacon = [0x99; 32];
        let nonce = [0x77; 32];
        let challenge_id = [0x55; 32];

        // Normal p20 baseline = 25ms (even if 1 handshake sample was padded to 700ms!).
        let samples = [20, 25, 28, 30, 35, 700];
        let rtt_p20 = compute_rtt_p20_baseline_ms(&samples).unwrap();
        assert_eq!(rtt_p20, 25);
        // D_burst = 25 + clamp(50 + 350 = 400, 500, 1200) = 525ms.
        assert_eq!(compute_burst_deadline_ms(rtt_p20), 525);

        let mut coord = PosCoordinator::new();
        let (mut pending, wake_msg) = coord
            .start_phase1_wake(seeder_id, manifest.clone(), &samples, challenge_id)
            .unwrap();
        // Phase 1 discloses zero block indices!
        assert!(matches!(
            wake_msg,
            MyceliumMessage::PosWake {
                challenge_id: cid,
                info_hash: ih,
                file_index: 0
            } if cid == challenge_id && ih == manifest.info_hash
        ));

        // 10s cold NAS HDD wake succeeds within 15s budget!
        let burst_msg = coord
            .handle_phase1_ready_and_issue_burst(
                &mut pending,
                &MyceliumMessage::PosReady { challenge_id },
                10_000,
                &beacon,
                nonce,
            )
            .unwrap()
            .expect("10s cold wake must pass 15s Phase 1 budget");

        let MyceliumMessage::PosBurstChallenge { block_indices, .. } = burst_msg else {
            panic!("expected PosBurstChallenge");
        };
        assert_eq!(block_indices.len(), POS_BURST_BLOCK_COUNT);
        // Verify all 8 challenged blocks belong to distinct pieces.
        let distinct_pieces: BTreeSet<u32> = block_indices.iter().map(|b| b / 2).collect();
        assert_eq!(distinct_pieces.len(), POS_BURST_BLOCK_COUNT);

        let valid_blocks: Vec<PosBlockProof> = block_indices
            .iter()
            .map(|&idx| build_bep52_block_proof(&file, manifest.piece_length, idx).unwrap())
            .collect();
        let pass = coord
            .verify_phase2_burst_proof(
                &pending,
                &MyceliumMessage::PosBurstProof {
                    challenge_id,
                    blocks: valid_blocks.clone(),
                },
                180,
            )
            .unwrap();
        assert_eq!(pass.outcome, PosOutcome::Passed);
        assert!(!pass.tier1c_strike);
        assert_eq!(pass.margin.last_wake_ms, 10_000);
        assert_eq!(pass.margin.wake_budget_ms, 15_000);
        assert_eq!(pass.margin.last_burst_ms, 180);
        assert_eq!(pass.margin.burst_budget_ms, 525);
        assert!(pass.margin.within_budget());

        // 700ms RTT-padded proxy cheater fails Phase 2 deadline (700ms > 525ms).
        let slow = coord
            .verify_phase2_burst_proof(
                &pending,
                &MyceliumMessage::PosBurstProof {
                    challenge_id,
                    blocks: valid_blocks.clone(),
                },
                700,
            )
            .unwrap();
        assert_eq!(slow.outcome, PosOutcome::BurstDeadlineExceeded);
        assert!(!slow.margin.within_budget());
        assert_eq!(slow.consecutive_failures, 1);

        // Tampered block byte fails BEP-52 Merkle proof via verify_merkle_proof_for_file.
        let mut tampered_blocks = valid_blocks.clone();
        tampered_blocks[0].data[0] ^= 0xFF;
        let bad_proof = coord
            .verify_phase2_burst_proof(
                &pending,
                &MyceliumMessage::PosBurstProof {
                    challenge_id,
                    blocks: tampered_blocks,
                },
                120,
            )
            .unwrap();
        assert_eq!(
            bad_proof.outcome,
            PosOutcome::InvalidMerkleProof {
                block_index: block_indices[0]
            }
        );
        assert_eq!(bad_proof.consecutive_failures, 2);
        assert!(!bad_proof.tier1c_strike);

        // 3rd consecutive failure (wake timeout > 15s) escalates to Tier-1C; valid pass resets.
        let mut pending2 = pending.clone();
        let wake_timeout = coord
            .handle_phase1_ready_and_issue_burst(
                &mut pending2,
                &MyceliumMessage::PosReady { challenge_id },
                POS_WAKE_BUDGET_MS + 1,
                &beacon,
                nonce,
            )
            .unwrap()
            .expect_err("wake > 15s must time out");
        assert_eq!(wake_timeout.outcome, PosOutcome::WakeTimeout);
        assert_eq!(wake_timeout.consecutive_failures, 3);
        assert!(wake_timeout.tier1c_strike);

        let recovered = coord
            .verify_phase2_burst_proof(
                &pending,
                &MyceliumMessage::PosBurstProof {
                    challenge_id,
                    blocks: valid_blocks,
                },
                150,
            )
            .unwrap();
        assert_eq!(recovered.outcome, PosOutcome::Passed);
        assert_eq!(recovered.consecutive_failures, 0);
        assert!(!recovered.tier1c_strike);
    }

    #[test]
    fn swap_receipt_enforces_105x_cap_and_10pct_silent_leech_hnr_activation() {
        let swarm_id = hex::encode([0x3C; 32]);
        let info_hash = [0x44; 32];
        let total_bytes: u64 = 100 * 1024 * 1024; // 100 MiB -> cap 105 MiB, HnR at 10 MiB

        let dl_key = SwarmSigningKey::generate().unwrap();
        let mut verifier = SwapReceiptVerifier::new(&swarm_id).unwrap();
        verifier.register_member_pubkey("leecher-1", dl_key.public_key_bytes());
        let acc = hex::encode([0xAB; 32]);

        // Uploader A sends 10 MiB -> crosses 10% threshold and opens HnR silently (no announce!).
        let r1 = SwapReceiptRecord::sign(
            &swarm_id,
            info_hash,
            20_813,
            "uploader-a",
            "leecher-1",
            10 * 1024 * 1024,
            &acc,
            [0x01; 32],
            &dl_key,
        )
        .unwrap();
        let o1 = verifier.verify_and_record(&r1, total_bytes).unwrap();
        assert_eq!(o1.credited_bytes, 10 * 1024 * 1024);
        assert!(o1.hnr_obligation_opened);
        assert!(o1.hnr_newly_opened);
        assert!(verifier.is_hnr_obligation_open(&info_hash, "leecher-1"));

        // Uploader A sends up to 96 MiB cumulative (+86 MiB delta).
        let r2 = SwapReceiptRecord::sign(
            &swarm_id,
            info_hash,
            20_813,
            "uploader-a",
            "leecher-1",
            96 * 1024 * 1024,
            &acc,
            [0x01; 32],
            &dl_key,
        )
        .unwrap();
        let o2 = verifier.verify_and_record(&r2, total_bytes).unwrap();
        assert_eq!(o2.credited_bytes, 86 * 1024 * 1024);
        assert!(!o2.hnr_newly_opened);

        // Uploader B sends 20 MiB to same (downloader, info_hash) -> only 9 MiB credited (105 MiB hard cap!).
        let r3 = SwapReceiptRecord::sign(
            &swarm_id,
            info_hash,
            20_813,
            "uploader-b",
            "leecher-1",
            20 * 1024 * 1024,
            &acc,
            [0x02; 32],
            &dl_key,
        )
        .unwrap();
        let o3 = verifier.verify_and_record(&r3, total_bytes).unwrap();
        assert_eq!(o3.credit_cap_bytes, 105 * 1024 * 1024);
        assert_eq!(o3.credited_bytes, 9 * 1024 * 1024);
        assert_eq!(o3.total_credited_for_downloader, 105 * 1024 * 1024);

        // Replay of old r2 rejected; self-dealing rejected.
        assert!(verifier.verify_and_record(&r2, total_bytes).is_err());
        let self_deal = SwapReceiptRecord::sign(
            &swarm_id,
            info_hash,
            20_813,
            "leecher-1",
            "leecher-1",
            1024,
            &acc,
            [0x03; 32],
            &dl_key,
        )
        .unwrap();
        assert!(verifier.verify_and_record(&self_deal, total_bytes).is_err());

        // Wire conversion matches MyceliumMessage::SwapReceipt.
        assert!(matches!(
            r1.to_wire_message(),
            MyceliumMessage::SwapReceipt { .. }
        ));
    }

    #[test]
    fn selective_service_anti_brigading_and_indistinguishable_mystery_shopper_probe() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let swarm_id = hex::encode([0x6D; 32]);
        let sns = make_supernodes(5, now);
        let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();
        let seeder_id = Uuid::new_v4();
        let info_hash = [0x88; 32];
        let epoch_day = 20_813;

        let rep1_id = Uuid::new_v4();
        let rep1_key = SwarmSigningKey::generate().unwrap();
        let rep2_id = Uuid::new_v4();
        let rep2_key = SwarmSigningKey::generate().unwrap();
        let rep3_id = Uuid::new_v4();
        let rep3_key = SwarmSigningKey::generate().unwrap();

        let mut defense = SelectiveServiceDefense::new(&swarm_id).unwrap();
        defense.register_reporter(rep1_id, rep1_key.public_key_bytes());
        defense.register_reporter(rep2_id, rep2_key.public_key_bytes());
        defense.register_reporter(rep3_id, rep3_key.public_key_bytes());

        let sponsor_a = sns[0].cert.cert_id;
        let sponsor_b = sns[1].cert.cert_id;
        let tx_hash = hex::encode([0xEE; 32]);

        // Two reports from the SAME sponsor subtree (even on distinct /24 subnets) MUST NOT trigger!
        let r1 = ChokeTimeoutReport::sign_from_ip(
            &swarm_id,
            seeder_id,
            rep1_id,
            sponsor_a,
            "198.51.100.10".parse().unwrap(),
            info_hash,
            epoch_day,
            true,
            0,
            130,
            &tx_hash,
            &rep1_key,
        )
        .unwrap();
        let r2_same_sponsor = ChokeTimeoutReport::sign_from_ip(
            &swarm_id,
            seeder_id,
            rep2_id,
            sponsor_a,
            "203.0.113.20".parse().unwrap(),
            info_hash,
            epoch_day,
            true,
            0,
            140,
            &tx_hash,
            &rep2_key,
        )
        .unwrap();
        assert!(matches!(
            defense.submit_choke_report(r1).unwrap(),
            ChokeReportDecision::NeedsMoreIndependentReports {
                disjoint_pair_found: false,
                ..
            }
        ));
        assert!(matches!(
            defense.submit_choke_report(r2_same_sponsor).unwrap(),
            ChokeReportDecision::NeedsMoreIndependentReports {
                disjoint_pair_found: false,
                ..
            }
        ));

        // Report from distinct sponsor AND same /24 subnet as r1 still lacks disjointness vs r1,
        // wait: vs r2_same_sponsor (203.0.113.0/24), a 198.51.100.99 report IS disjoint -> test isolated bucket first!
        let mut isolated = SelectiveServiceDefense::new(&swarm_id).unwrap();
        isolated.register_reporter(rep1_id, rep1_key.public_key_bytes());
        isolated.register_reporter(rep3_id, rep3_key.public_key_bytes());
        let r1_iso = ChokeTimeoutReport::sign_from_ip(
            &swarm_id,
            seeder_id,
            rep1_id,
            sponsor_a,
            "198.51.100.10".parse().unwrap(),
            info_hash,
            epoch_day,
            true,
            0,
            130,
            &tx_hash,
            &rep1_key,
        )
        .unwrap();
        let r3_same_subnet = ChokeTimeoutReport::sign_from_ip(
            &swarm_id,
            seeder_id,
            rep3_id,
            sponsor_b,
            "198.51.100.99".parse().unwrap(),
            info_hash,
            epoch_day,
            true,
            0,
            135,
            &tx_hash,
            &rep3_key,
        )
        .unwrap();
        assert!(matches!(
            isolated.submit_choke_report(r1_iso).unwrap(),
            ChokeReportDecision::NeedsMoreIndependentReports { .. }
        ));
        assert!(matches!(
            isolated.submit_choke_report(r3_same_subnet).unwrap(),
            ChokeReportDecision::NeedsMoreIndependentReports {
                disjoint_pair_found: false,
                ..
            }
        ));

        // Distinct sponsor AND distinct /24 (or /48 IPv6) triggers Mystery-Shopper!
        let r3_disjoint = ChokeTimeoutReport::sign_from_ip(
            &swarm_id,
            seeder_id,
            rep3_id,
            sponsor_b,
            "2001:db8:abcd::42".parse().unwrap(),
            info_hash,
            epoch_day,
            true,
            0,
            150,
            &tx_hash,
            &rep3_key,
        )
        .unwrap();
        assert_eq!(
            defense.submit_choke_report(r3_disjoint).unwrap(),
            ChokeReportDecision::TriggerMysteryShopper
        );

        // Mint indistinguishable ephemeral Active lease probe!
        let witness_refs: Vec<&SupernodeSigner> = sns[1..].iter().collect();
        let probe = defense
            .mint_mystery_shopper_probe(
                seeder_id,
                info_hash,
                epoch_day,
                0,
                sns[0].cert.cert_id,
                &active_certs,
                &witness_refs,
                now,
            )
            .unwrap();
        assert!(!probe.uses_mycelium_pos_opcodes());
        assert_eq!(probe.lease.standing_state, StandingState::Active);
        assert_eq!(probe.lease.sponsor_cert_id, None);
        assert_eq!(
            (probe.lease.expires_at - probe.lease.issued_at).num_seconds(),
            6 * 3600
        );
        assert!(sns
            .iter()
            .all(|s| s.cert.cert_id != probe.lease.member_cert_id));
        let decoded = SwarmStandingLease::decode(probe.lease_token()).unwrap();
        assert_eq!(
            decoded.verify(&swarm_id, &active_certs, now).unwrap(),
            LeaseValidity::Active
        );
        // Zero probe/witness keys anywhere in the serialized lease JSON.
        let json_val = serde_json::to_value(&decoded).unwrap();
        let keys: BTreeSet<String> = json_val.as_object().unwrap().keys().cloned().collect();
        assert!(
            !keys.contains("probe") && !keys.contains("is_witness") && !keys.contains("mystery")
        );

        // Failing 1 probe waits for 2nd; failing 2 independent probes while passing PoS -> Tier-2 (+2 strikes).
        let obs1 = MysteryProbeObservation {
            probe_id: probe.probe_id,
            target_seeder_id: seeder_id,
            info_hash,
            epoch_day,
            probe_subnet: SubnetPrefix::from_ip("192.0.2.10".parse().unwrap()),
            blocks_received: 0,
            elapsed_secs: 125,
            target_passed_pos_in_epoch: true,
        };
        assert_eq!(
            defense.record_probe_observation(&obs1),
            SelectiveServiceVerdict::AwaitingSecondProbe { failed_probes: 1 }
        );
        // Second probe from same subnet does NOT count as independent.
        let obs_same_subnet = MysteryProbeObservation {
            probe_id: Uuid::new_v4(),
            probe_subnet: SubnetPrefix::from_ip("192.0.2.99".parse().unwrap()),
            ..obs1.clone()
        };
        assert_eq!(
            defense.record_probe_observation(&obs_same_subnet),
            SelectiveServiceVerdict::AwaitingSecondProbe { failed_probes: 1 }
        );
        // Second independent probe while target passes PoS triggers Tier-2 +2 strikes!
        let obs2 = MysteryProbeObservation {
            probe_id: Uuid::new_v4(),
            probe_subnet: SubnetPrefix::from_ip("2001:db8:9999::1".parse().unwrap()),
            ..obs1
        };
        assert_eq!(
            defense.record_probe_observation(&obs2),
            SelectiveServiceVerdict::Tier2SelectiveServiceFraud {
                target_seeder_id: seeder_id,
                epoch_day,
                void_epoch_pos_and_bp: true,
                strike_delta: 2,
                failed_probe_count: 2,
            }
        );
    }

    #[test]
    fn mint_mystery_shopper_probe_filters_expired_and_non_depth0_certs() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let swarm_id = hex::encode([0x6E; 32]);
        let defense = SelectiveServiceDefense::new(&swarm_id).unwrap();
        let sns = make_supernodes(5, now);

        // Mark 2 certs expired and 1 cert tree_depth = 1 -> only 2 valid depth-0 remain (< 3).
        let mut mixed_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();
        mixed_certs[1].expires_at = now - Duration::seconds(1);
        mixed_certs[2].expires_at = now - Duration::hours(1);
        mixed_certs[3].tree_depth = 1;
        let witness_refs: Vec<&SupernodeSigner> = sns[1..].iter().collect();

        let err = defense
            .mint_mystery_shopper_probe(
                Uuid::new_v4(),
                [0x42; 32],
                20_813,
                0,
                sns[0].cert.cert_id,
                &mixed_certs,
                &witness_refs,
                now,
            )
            .expect_err("must reject when < 3 valid depth-0 supernodes remain");
        assert!(matches!(
            err,
            PosError::Quorum(QuorumError::InsufficientSupernodes { got: 2, need: 3 })
        ));

        // With 4 valid depth-0 certs plus 1 expired + 1 depth-1 cert, invalid ones are never chosen.
        let extra = make_supernodes(2, now);
        let mut pool_certs: Vec<SwarmSupernodeCert> = vec![
            sns[0].cert.clone(),
            sns[1].cert.clone(), // expired
            sns[3].cert.clone(), // tree_depth = 1
            sns[4].cert.clone(),
            extra[0].cert.clone(),
            extra[1].cert.clone(),
        ];
        pool_certs[1].expires_at = now - Duration::seconds(10);
        pool_certs[2].tree_depth = 1;
        let invalid_ids: BTreeSet<Uuid> = [pool_certs[1].cert_id, pool_certs[2].cert_id]
            .into_iter()
            .collect();
        let all_signers: Vec<&SupernodeSigner> =
            vec![&sns[1], &sns[3], &sns[4], &extra[0], &extra[1]];

        let probe = defense
            .mint_mystery_shopper_probe(
                Uuid::new_v4(),
                [0x42; 32],
                20_813,
                0,
                sns[0].cert.cert_id,
                &pool_certs,
                &all_signers,
                now,
            )
            .expect("must succeed using the 4 valid depth-0 certs");
        assert!(probe
            .lease
            .witness_sigs
            .iter()
            .all(|ws| !invalid_ids.contains(&ws.signer_cert_id)));
    }

    #[test]
    fn bep52_merkle_tree_reuses_tree_with_bit_identical_proofs() {
        let piece_len = 32_768u32;
        // 5 full 16 KiB blocks + 1 partial tail block (6 blocks -> 8 leaves).
        let file_bytes: Vec<u8> = (0..(5 * MERKLE_BLOCK_SIZE as usize + 1234))
            .map(|i| ((i * 13) % 251) as u8)
            .collect();
        let tree = Bep52MerkleTree::from_bytes(&file_bytes, piece_len).unwrap();
        for block_idx in 0u32..6 {
            let from_tree = tree.proof(&file_bytes, block_idx).unwrap();
            let standalone = build_bep52_block_proof(&file_bytes, piece_len, block_idx).unwrap();
            assert_eq!(from_tree.block_index, standalone.block_index);
            assert_eq!(from_tree.data, standalone.data);
            assert_eq!(from_tree.merkle_proof, standalone.merkle_proof);
        }
        assert!(tree.proof(&file_bytes, 6).is_err());
    }
}
