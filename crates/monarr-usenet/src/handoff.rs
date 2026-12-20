//! A native peer may ask for one published job's media. It cannot supply
//! the mount or the job directory. Both are reconstructed by the receiver.
use monarr_core::{is_media_path, MonarrError, Result, TransferInfo, TransferState};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

const MAX_FILES: usize = 1024;
const MAX_PATH: usize = 4096;
const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedMedia {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedOutput {
    pub version: u8,
    pub info_hash: String,
    pub generation: u64,
    pub files: Vec<VerifiedMedia>,
}

fn invalid_output() -> MonarrError {
    MonarrError::Storage("invalid or unavailable verified Usenet output".into())
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Returns `true` when `path` contains a standalone `"sample"` directory component
/// or a delimiter-bounded `"sample"` token in its filename (ignoring words like
/// `Sample.People` or `Unsampled`).
pub(crate) fn is_sample_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut parts = lower.split(['/', '\\']).peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            if part == "sample" || part == "samples" {
                return true;
            }
            continue;
        }
        let stem = Path::new(part)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(part);
        if stem == "sample"
            || stem.ends_with("-sample")
            || stem.ends_with(".sample")
            || stem.ends_with("_sample")
            || stem.ends_with(" sample")
            || stem.starts_with("sample-")
            || stem.starts_with("sample_")
        {
            return true;
        }
    }
    false
}

fn media_path(path: &str) -> bool {
    is_media_path(Path::new(path)) && !is_sample_path(path)
}

fn safe_path(path: &str) -> bool {
    if path.len() > MAX_PATH
        || path.contains(['\\', ':'])
        || path.chars().any(char::is_control)
        || !media_path(path)
    {
        return false;
    }
    // Direct yEnc output is flat. Promoted sets are rooted in a verified
    // directory or in the checkpointed stage on filesystems that lack
    // exclusive directory rename. Check the raw spelling before Path normalization.
    let relative = if let Some((first, rest)) = path.split_once('/') {
        if !first
            .strip_prefix("verified-")
            .is_some_and(|s| lower_hex(s, 16))
            && !first.strip_prefix(".stage-").is_some_and(|s| {
                !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            return false;
        }
        rest
    } else {
        path
    };
    relative.split('/').enumerate().all(|(depth, part)| {
        depth < 24 && !part.is_empty() && !part.starts_with('.') && part.len() <= 255
    })
}

impl VerifiedOutput {
    /// Validate wire data on both sides and derive the single permitted job directory.
    pub fn directory(&self, expected_hash: &str) -> Result<String> {
        if self.version != 1
            || self.generation == 0
            || !lower_hex(expected_hash, 40)
            || self.info_hash != expected_hash
            || !(1..=MAX_FILES).contains(&self.files.len())
        {
            return Err(invalid_output());
        }
        let mut seen = BTreeSet::new();
        let mut total = 0u64;
        for file in &self.files {
            total = total.checked_add(file.size).ok_or_else(invalid_output)?;
            if file.size == 0
                || total > MAX_BYTES
                || !lower_hex(&file.sha256, 64)
                || !safe_path(&file.path)
                || !seen.insert(file.path.to_lowercase())
            {
                return Err(invalid_output());
            }
        }
        Ok(super::job_directory(expected_hash, self.generation))
    }
}

pub(super) fn verified_output(
    rec: &super::JobRecord,
    durable: &TransferInfo,
) -> Result<VerifiedOutput> {
    if rec.info.state != TransferState::Completed
        || rec.info.client_state.as_deref() != Some("verified")
        || rec.info.added_at != durable.added_at
        || rec.info.save_path != durable.save_path
        || rec.info.files.len() != durable.files.len()
    {
        return Err(invalid_output());
    }
    for (index, file) in durable.files.iter().enumerate() {
        let current = &rec.info.files[index];
        if file.index != index || file.path != current.path || file.size_bytes != current.size_bytes
        {
            return Err(invalid_output());
        }
    }
    media_manifest(rec, &durable.files)
}

/// Both output routes use the same evidence for the exact set of media files.
pub(super) fn media_manifest(
    rec: &super::JobRecord,
    outputs: &[monarr_core::TransferFile],
) -> Result<VerifiedOutput> {
    let mut files = Vec::new();
    for (index, file) in outputs.iter().enumerate() {
        if file.index != index {
            return Err(invalid_output());
        }
        let path = file
            .path
            .strip_prefix(&rec.info.save_path)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(invalid_output)?;
        if !media_path(path) {
            continue;
        }
        let digest = match &rec.promotion {
            Some(promotion) => promotion.output_digest(index, path, file.size_bytes),
            None => rec
                .file_states
                .get(index)
                .filter(|s| {
                    s.finalized
                        && !s.corrupt
                        && s.expected_size == file.size_bytes
                        && s.sanitized_name.as_deref() == Some(path)
                })
                .and_then(|s| s.digest.as_deref()),
        }
        .ok_or_else(invalid_output)?;
        if files.len() >= MAX_FILES || path.len() > MAX_PATH {
            return Err(invalid_output());
        }
        files.push(VerifiedMedia {
            path: path.into(),
            size: file.size_bytes,
            sha256: digest.into(),
        });
    }
    let output = VerifiedOutput {
        version: 1,
        info_hash: rec.info.info_hash.clone(),
        generation: rec.generation,
        files,
    };
    let dir = output.directory(&rec.info.id)?;
    if rec.info.save_path.file_name().and_then(|s| s.to_str()) != Some(dir.as_str()) {
        return Err(invalid_output());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{processing, UsenetEngine};
    use monarr_core::{
        config::{UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Nzbget},
        usenet_job_id, UsenetQueueCommand,
    };
    use serde_json::json;

    #[test]
    fn handoff_rejects_other_jobs_non_media_unsafe_names_and_excess() {
        let id = "a".repeat(40);
        let mut output = VerifiedOutput {
            version: 1,
            info_hash: id.clone(),
            generation: 1,
            files: vec![VerifiedMedia {
                path: "clip.mkv".into(),
                size: 1,
                sha256: "f".repeat(64),
            }],
        };
        assert!(output.directory(&id).is_ok());
        assert!(output.directory(&"b".repeat(40)).is_err());
        output.generation = 0;
        assert!(output.directory(&id).is_err());
        output.generation = 1;
        for path in [
            "/outside.mkv",
            "../clip.mkv",
            "a/b.mkv",
            "clip.zip",
            "sample.mkv",
            "clip.mkv.part",
            ".stage-X/../clip.mkv",
            ".stage-X/./clip.mkv",
            ".stage-X//clip.mkv",
            ".stage-X/nested/.hidden.mkv",
            "verified-123/clip.mkv",
            "a\\b.mkv",
            "a:b.mkv",
        ] {
            output.files[0].path = path.into();
            assert!(output.directory(&id).is_err(), "{path}");
        }
        output.files[0].path = ".stage-X/clip.mkv".into();
        assert!(output.directory(&id).is_ok());
        output.files.push(output.files[0].clone());
        output.files[1].path = ".stage-X/CLIP.mkv".into();
        assert!(output.directory(&id).is_err());
        output.files[1].path = ".stage-X/other.mkv".into();
        output.files[1].size = MAX_BYTES;
        assert!(output.directory(&id).is_err());
    }

    #[tokio::test]
    async fn handoff_binds_published_archive_to_submission_and_live_scope() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = UsenetConfig {
            download_dir: temp.path().into(),
            ..Default::default()
        };
        let db = monarr_db::Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let mut scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            verified_handoff: true,
            categories: vec!["tv".into()],
            ..Default::default()
        };
        let bytes = br#"<nzb><file subject="private"><segments><segment bytes="10" number="1">clip@test.invalid</segment></segments></file></nzb>"#;
        let hash = usenet_job_id("usenet", bytes);
        let marker = "c".repeat(32);
        let upload = || UsenetQueueCommand::Append {
            bytes: bytes.to_vec(),
            category: "tv".into(),
            paused: true,
            marker: Some(marker.clone()),
            verified_handoff: true,
            duplicate: None,
        };
        scope.verified_handoff = false;
        assert_eq!(
            engine
                .queue_command(Nzbget, upload(), &scope)
                .await
                .unwrap()["result"],
            0
        );
        scope.verified_handoff = true;
        let added = engine
            .queue_command(Nzbget, upload(), &scope)
            .await
            .unwrap();
        let id = added["result"].as_i64().unwrap() as i32;
        assert!(id > 0);
        let request = |marker: &str, hash: &str| UsenetQueueCommand::Output {
            id,
            marker: marker.into(),
            info_hash: hash.into(),
        };
        assert!(engine
            .queue_command(Nzbget, request(&marker, &hash), &scope)
            .await
            .is_err());
        // Simulate an interrupted publication with a subtitle and a video.
        let (digest, published) = {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&hash).unwrap();
            let stage = rec.info.save_path.join(".stage-fixture");
            std::fs::create_dir(&stage).unwrap();
            let mut files = Vec::new();
            for name in ["private.srt", "movie.mkv"] {
                let path = stage.join(name);
                std::fs::write(&path, name).unwrap();
                let (sha, _) = processing::hashes(&path, &rec.job_cancel).await.unwrap();
                files.push((name, name.len(), sha));
            }
            let promotion: processing::Promotion = serde_json::from_value(json!({
                "staging": ".stage-fixture", "output": "verified-0123456789abcdef", "files": files
            }))
            .unwrap();
            rec.info.files = promotion
                .finish(&rec.info.save_path, &rec.job_cancel)
                .await
                .unwrap();
            rec.promotion = Some(promotion);
            rec.info.state = TransferState::Completed;
            rec.info.progress = 1.0;
            rec.info.client_state = Some("verified".into());
            super::super::checkpoint(&engine.inner, rec).await.unwrap();
            (files[1].2.clone(), rec.info.files[1].path.clone())
        };
        drop(engine);
        let engine = UsenetEngine::new_with_db(cfg, db);
        scope.writable = false;
        let response = engine
            .queue_command(Nzbget, request(&marker, &hash), &scope)
            .await
            .unwrap();
        let files = response["result"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["sha256"], digest);
        assert!(files[0]["path"].as_str().unwrap().ends_with("/movie.mkv"));
        assert!(!response.to_string().contains("private"));
        for invalid in [
            request(&"f".repeat(32), &hash),
            request(&marker, &"f".repeat(40)),
        ] {
            assert!(engine.queue_command(Nzbget, invalid, &scope).await.is_err());
        }
        scope.categories.clear();
        assert!(engine
            .queue_command(Nzbget, request(&marker, &hash), &scope)
            .await
            .is_err());
        scope.categories.push("tv".into());
        std::fs::write(published, b"changed").unwrap();
        assert!(engine
            .queue_command(Nzbget, request(&marker, &hash), &scope)
            .await
            .is_err());
    }
}
