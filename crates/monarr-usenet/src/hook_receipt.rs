//! Durable per-generation receipt for the opt-in Usenet completion hook.
//! Stores only the ownership generation, an opaque normalized config digest,
//! and anonymous output totals (never paths, IDs, or secrets).

use super::completion_hook;
use monarr_core::{config::UsenetCompletionHookConfig, MonarrError, Result, TransferState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Claimed,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) generation: u64,
    pub(super) config_digest: String,
    pub(super) files: usize,
    pub(super) bytes: u64,
    pub(super) state: State,
}

impl Receipt {
    pub(super) fn claimed(
        generation: u64,
        config_digest: String,
        files: usize,
        bytes: u64,
    ) -> Self {
        Self {
            generation,
            config_digest,
            files,
            bytes,
            state: State::Claimed,
        }
    }

    pub(super) fn is_claimed(&self) -> bool {
        self.state == State::Claimed
    }

    pub(super) fn mark_completed(&mut self) {
        self.state = State::Completed;
    }

    pub(super) fn matches_claimed(
        &self,
        generation: u64,
        config_digest: &str,
        files: usize,
        bytes: u64,
    ) -> bool {
        self.state == State::Claimed
            && self.generation == generation
            && self.config_digest == config_digest
            && self.files == files
            && self.bytes == bytes
    }

    pub(super) fn matches_completed(
        &self,
        generation: u64,
        config_digest: &str,
        files: usize,
        bytes: u64,
    ) -> bool {
        self.state == State::Completed
            && self.generation == generation
            && self.config_digest == config_digest
            && self.files == files
            && self.bytes == bytes
    }
}

/// Computes an opaque SHA-256 digest of the normalized completion hook config.
pub(super) fn config_digest(cfg: &UsenetCompletionHookConfig) -> String {
    let mut hash = Sha256::new();
    hash.update(b"monarr.usenet.completion_hook.v1\0");
    hash.update(cfg.executable.as_os_str().as_encoded_bytes());
    hash.update(b"\0");
    hash.update(cfg.sha256.as_bytes());
    hash.update(b"\0");
    hash.update(cfg.timeout_ms.to_le_bytes());
    hex::encode(hash.finalize())
}

/// Validates a persisted completion hook receipt on startup/reload.
/// Uncertain (`Claimed`) or changed/revoked non-terminal claims fail closed so
/// they never auto-run on restart.
pub(super) fn validate_on_load(
    receipt: Option<&Receipt>,
    generation: u64,
    state: TransferState,
    cfg: Option<&UsenetCompletionHookConfig>,
) -> Result<()> {
    let Some(receipt) = receipt else {
        return Ok(());
    };
    if receipt.generation != generation {
        return Err(MonarrError::Policy(
            "Usenet completion hook generation mismatch".into(),
        ));
    }
    if receipt.is_claimed() {
        return Err(MonarrError::Policy(
            "uncertain Usenet completion hook claim requires manual review".into(),
        ));
    }
    if state == TransferState::Completed {
        return Ok(());
    }
    let Some(hook_cfg) = cfg else {
        return Err(MonarrError::Policy(
            "Usenet completion hook configuration revoked".into(),
        ));
    };
    if !completion_hook::valid_config(hook_cfg) {
        return Err(MonarrError::Policy(
            "invalid Usenet completion hook configuration".into(),
        ));
    }
    if config_digest(hook_cfg) != receipt.config_digest {
        return Err(MonarrError::Policy(
            "Usenet completion hook configuration changed".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_cfg() -> UsenetCompletionHookConfig {
        UsenetCompletionHookConfig {
            executable: PathBuf::from("/usr/local/bin/monarr-hook"),
            sha256: "a".repeat(64),
            timeout_ms: 500,
        }
    }

    #[test]
    fn receipt_roundtrips_and_rejects_unknown_fields() {
        let cfg = sample_cfg();
        let digest = config_digest(&cfg);
        assert_eq!(digest.len(), 64);
        assert!(digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        let mut receipt = Receipt::claimed(42, digest.clone(), 3, 4096);
        let json = serde_json::to_string(&receipt).unwrap();
        assert!(!json.contains("/usr/local/bin/monarr-hook"));
        assert!(!json.contains(&cfg.sha256));
        let decoded: Receipt = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, receipt);

        receipt.mark_completed();
        let completed_json = serde_json::to_value(&receipt).unwrap();
        assert_eq!(completed_json["state"], "completed");
        let decoded_completed: Receipt = serde_json::from_value(completed_json).unwrap();
        assert_eq!(decoded_completed, receipt);

        let mut with_extra = serde_json::to_value(&receipt).unwrap();
        with_extra
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<Receipt>(with_extra).is_err());
    }

    #[test]
    fn validate_on_load_rejects_uncertain_changed_revoked_and_generation_mismatch() {
        let cfg = sample_cfg();
        let digest = config_digest(&cfg);

        assert!(validate_on_load(None, 7, TransferState::Checking, None).is_ok());

        let claimed = Receipt::claimed(7, digest.clone(), 2, 1024);
        assert!(validate_on_load(Some(&claimed), 7, TransferState::Checking, Some(&cfg)).is_err());
        assert!(validate_on_load(Some(&claimed), 7, TransferState::Completed, Some(&cfg)).is_err());

        let mut completed = claimed;
        completed.mark_completed();

        // Terminal Completed jobs remain valid even if the global hook config changes or is removed.
        assert!(validate_on_load(Some(&completed), 7, TransferState::Completed, None).is_ok());

        // Non-terminal jobs fail closed on revocation, config change, invalid config, or generation mismatch.
        assert!(validate_on_load(Some(&completed), 7, TransferState::Checking, None).is_err());
        assert!(
            validate_on_load(Some(&completed), 8, TransferState::Checking, Some(&cfg)).is_err()
        );

        let mut changed = cfg.clone();
        changed.timeout_ms = 600;
        assert!(
            validate_on_load(Some(&completed), 7, TransferState::Checking, Some(&changed)).is_err()
        );

        let mut invalid = cfg.clone();
        invalid.executable = PathBuf::from("relative/hook");
        assert!(
            validate_on_load(Some(&completed), 7, TransferState::Checking, Some(&invalid)).is_err()
        );

        assert!(validate_on_load(Some(&completed), 7, TransferState::Checking, Some(&cfg)).is_ok());
    }

    #[test]
    fn receipt_matching_helpers_check_generation_digest_and_totals() {
        let digest = config_digest(&sample_cfg());
        let mut receipt = Receipt::claimed(11, digest.clone(), 4, 2048);

        assert!(receipt.matches_claimed(11, &digest, 4, 2048));
        assert!(!receipt.matches_claimed(12, &digest, 4, 2048));
        assert!(!receipt.matches_claimed(11, &"b".repeat(64), 4, 2048));
        assert!(!receipt.matches_claimed(11, &digest, 5, 2048));
        assert!(!receipt.matches_claimed(11, &digest, 4, 2049));
        assert!(!receipt.matches_completed(11, &digest, 4, 2048));

        receipt.mark_completed();
        assert!(!receipt.matches_claimed(11, &digest, 4, 2048));
        assert!(receipt.matches_completed(11, &digest, 4, 2048));
        assert!(!receipt.matches_completed(12, &digest, 4, 2048));
        assert!(!receipt.matches_completed(11, &"b".repeat(64), 4, 2048));
        assert!(!receipt.matches_completed(11, &digest, 5, 2048));
        assert!(!receipt.matches_completed(11, &digest, 4, 2049));
    }
}
