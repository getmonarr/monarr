//! The parent accepts a bounded salt list, never archive paths or a choice
//! of credential. Only derived member keys cross the decoder boundary.
use super::confined;
use async_trait::async_trait;
use monarr_archive::stream;
use monarr_core::{MonarrError, Result, SecretString};
use ring::pbkdf2;
use std::{collections::BTreeSet, num::NonZeroU32, path::Path};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[async_trait]
pub trait ArchivePasswords: Send + Sync {
    async fn for_native_job(&self, id: &str) -> Result<Option<SecretString>>;
}

pub(super) struct Job<'a> {
    id: &'a str,
    passwords: Option<&'a dyn ArchivePasswords>,
    salts: BTreeSet<Vec<u8>>,
}

struct Entry {
    salt: Vec<u8>,
    verifier: [u8; 2],
}

fn invalid() -> MonarrError {
    MonarrError::Policy("invalid or excessive ZIP encryption metadata".into())
}

fn missing() -> MonarrError {
    MonarrError::Policy("encrypted ZIP requires a password in the job's vault entry".into())
}

fn incorrect() -> MonarrError {
    MonarrError::Policy("ZIP password verification failed, check the job's vault entry".into())
}

impl super::UsenetEngine {
    /// A display hint for the vault. Only read existing native checkpoints,
    /// without scheduling work or polling external clients. A password is
    /// always looked up by the real job ID during processing.
    pub async fn pending_archive_password_ids(&self) -> Vec<String> {
        if !self.cfg.processing.encrypted_zip {
            return Vec::new();
        }
        let reasons = [missing().to_string(), incorrect().to_string()];
        self.inner
            .jobs
            .read()
            .await
            .iter()
            .filter(|(_, job)| {
                job.info.state == monarr_core::TransferState::Error
                    && job.info.client_state.as_deref() == Some("needs_attention")
                    && job
                        .info
                        .tracker_status
                        .as_ref()
                        .is_some_and(|reason| reasons.contains(reason))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}

fn plan(input: &[u8], seen: &mut BTreeSet<Vec<u8>>) -> Result<Vec<Entry>> {
    let data = input.strip_prefix(stream::AES_MAGIC).ok_or_else(invalid)?;
    let [hi, lo, rest @ ..] = data else {
        return Err(invalid());
    };
    let mut rest = rest;
    let n = usize::from(u16::from_be_bytes([*hi, *lo]));
    if n > stream::AES_MAX_ENTRIES.saturating_sub(seen.len()) {
        return Err(invalid());
    }
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        let (&strength, data) = rest.split_first().ok_or_else(invalid)?;
        let len = match strength {
            1 => 8,
            2 => 12,
            3 => 16,
            _ => return Err(invalid()),
        };
        let (salt, data) = data.split_at_checked(len).ok_or_else(invalid)?;
        let (verifier, tail) = data.split_first_chunk::<2>().ok_or_else(invalid)?;
        // Reusing a salt with one password would repeat an AES counter stream.
        if !seen.insert(salt.to_vec()) {
            return Err(invalid());
        }
        entries.push(Entry {
            salt: salt.to_vec(),
            verifier: *verifier,
        });
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(invalid());
    }
    Ok(entries)
}

fn derive(
    entries: Vec<Entry>,
    password: SecretString,
    cancel: CancellationToken,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut keys = Zeroizing::new(Vec::with_capacity(stream::AES_MAX_KEY_BYTES));
    let mut valid = subtle::Choice::from(1);
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(MonarrError::Policy("Usenet processing cancelled".into()));
        }
        // WinZip AES prescribes PBKDF2-HMAC-SHA1/1000, two equal-length
        // keys (each twice the salt length), then a two-byte password check.
        let n = entry.salt.len() * 4;
        let mut material = Zeroizing::new([0u8; 66]);
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA1,
            NonZeroU32::new(1000).unwrap(),
            &entry.salt,
            password.expose_secret().as_bytes(),
            &mut material[..n + 2],
        );
        valid &= material[n..n + 2].ct_eq(&entry.verifier);
        keys.extend_from_slice(&material[..n]);
    }
    if !bool::from(valid) {
        return Err(incorrect());
    }
    Ok(keys)
}

impl<'a> Job<'a> {
    pub(super) fn new(id: &'a str, passwords: Option<&'a dyn ArchivePasswords>) -> Self {
        Self {
            id,
            passwords,
            salts: BTreeSet::new(),
        }
    }

    pub(super) async fn keys(
        &mut self,
        worker: Option<&Path>,
        dir: &Path,
        args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let inspect = [&[stream::AES_PLAN][..], args].concat();
        let mut metadata = Vec::new();
        let (status, _) = confined::run(
            worker,
            "monarr-archive",
            dir,
            false,
            &inspect,
            &mut metadata,
            stream::AES_MAX_PLAN_BYTES as u64,
            cancel,
        )
        .await?;
        if !status.success() {
            return Err(invalid());
        }
        let entries = plan(&metadata, &mut self.salts)?;
        if entries.is_empty() {
            return Ok(None);
        }
        let secret = self
            .passwords
            .ok_or_else(missing)?
            .for_native_job(self.id)
            .await
            .map_err(|_| {
                MonarrError::Policy(
                    "ZIP password vault lookup failed; check database and vault configuration"
                        .into(),
                )
            })?
            .filter(|s| (1..=1024).contains(&s.expose_secret().len()))
            .ok_or_else(missing)?;
        let token = cancel.child_token();
        let _guard = token.clone().drop_guard();
        let keys = tokio::task::spawn_blocking(move || derive(entries, secret, token))
            .await
            .map_err(|_| invalid())??;
        Ok(Some(keys))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn bounded_plan_rejects_truncation_repeated_salts_and_unclaimed_bytes() {
        let mut data = stream::AES_MAGIC.to_vec();
        data.extend([0, 1, 1, 0, 1, 2, 3, 4, 5, 6, 7, 0xd1, 0x2b]);
        for end in 0..data.len() {
            assert!(plan(&data[..end], &mut BTreeSet::new()).is_err());
        }
        let mut seen = BTreeSet::new();
        assert!(plan(&data, &mut seen).is_ok());
        assert!(plan(&data, &mut seen).is_err());
        data.push(0);
        assert!(plan(&data, &mut BTreeSet::new()).is_err());
        data.pop();
        data[10] = 4;
        assert!(plan(&data, &mut BTreeSet::new()).is_err());
        data[10] = 1;
        data[9] = stream::AES_MAX_ENTRIES as u8 + 1;
        assert!(plan(&data, &mut BTreeSet::new()).is_err());
    }

    #[test]
    fn derives_member_keys_without_trimming_or_forwarding_the_verifier() {
        // Independent PBKDF2 vectors generated with hashlib.pbkdf2_hmac.
        for (strength, verifier, digest) in [
            (
                1,
                [0xd1, 0x2b],
                "e20936ed1c6a9a6842c6b3af1e512ee4fa24a66f6e73e2b236557986697cc16a",
            ),
            (
                2,
                [0x80, 0xd1],
                "12ec1722dfb47bc1c049874127bfdb034f390ae98afe473829764380381e7d83",
            ),
            (
                3,
                [0x3a, 0x04],
                "45a8b6dbcccb4b7a1ce58eda7bb4f046e8c2ce4de1355fcb072326c726de2154",
            ),
        ] {
            let mut data = stream::AES_MAGIC.to_vec();
            data.extend([0, 1, strength]);
            data.extend(0..(strength + 1) * 4);
            data.extend(verifier);
            let read = || plan(&data, &mut BTreeSet::new()).unwrap();
            let token = CancellationToken::new();
            let keys = derive(read(), " spaced ".into(), token.clone()).unwrap();
            assert_eq!(hex::encode(Sha256::digest(&*keys)), digest);
            assert!(derive(read(), "spaced".into(), token.clone()).is_err());
            token.cancel();
            assert!(derive(read(), " spaced ".into(), token).is_err());
        }
    }
}
