//! NZBGet 26.3 HistoryProcess calls HistoryRetry(false, true), which can
//! unpark incomplete files. Never substitute HistoryReturn, HistoryRetryFailed,
//! HistoryRedownload or SABnzbd retry. Those can start another download.
use super::operations::{refused, unconfirmed};
use super::{files, Job, Observation, TransferState, UsenetQueueBackend, UsenetQueueDriver};
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub(super) struct Processing {
    files: u64,
    articles: u64,
    failure: Option<Proof>,
    claimed: bool,
}

impl Processing {
    pub fn new(doc: &monarr_usenet::NzbDocument) -> Self {
        Self {
            files: doc.files.len() as u64,
            articles: doc.files.iter().map(|f| f.segments.len() as u64).sum(),
            failure: None,
            claimed: false,
        }
    }

    pub(super) fn failure(&self) -> Option<&Proof> {
        self.failure.as_ref()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Proof {
    files: u64,
    articles: u64,
    bytes: u64,
    directory: String,
    history_time: Option<i64>,
}

impl Proof {
    pub fn parse(row: &Value, history: bool) -> Option<Self> {
        let name = row["NZBName"].as_str()?;
        let directory = row["DestDir"].as_str()?;
        // QueueCoordinator.cpp assigns cfSuccess when all articles succeeded.
        // RetryData alone just means completed-file records were retained.
        if row["Kind"] != "NZB"
            || row["URL"] != ""
            || row["DupeKey"] != name
            || row["NZBFilename"].as_str()?.strip_suffix(".nzb")? != name
            || row["RemainingFileCount"] != 0
            || row["FailedArticles"] != 0
            || row["SuccessArticles"] != row["TotalArticles"]
            || row["Health"] != 1000
            || row["Deleted"] != false
            || row["DeleteStatus"] != "NONE"
            || row["MarkStatus"] != "NONE"
            || row["ExParStatus"] != "NONE"
            || !matches!(row["ParStatus"].as_str()?, "NONE" | "SUCCESS")
            || row["MoveStatus"] != "NONE"
            || row["ScriptStatus"] != "NONE"
            || !row["ScriptStatuses"].as_array()?.is_empty()
            || row["Parameters"] != json!([{"Name":"*Unpack:","Value":"yes"}])
            || (row["FinalDir"] != "" && row["FinalDir"] != directory)
            || Path::new(directory).file_name()?.to_str()? != name
        {
            return None;
        }
        let history_time = if history {
            if row["ID"] != row["NZBID"] || row["Name"] != name {
                return None;
            }
            match row["Status"].as_str()? {
                "FAILURE/UNPACK" if row["UnpackStatus"] == "FAILURE" => {}
                "SUCCESS/UNPACK" if row["UnpackStatus"] == "SUCCESS" => {}
                _ => return None,
            }
            Some(row["HistoryTime"].as_i64().filter(|t| *t > 0)?)
        } else {
            if row["ActiveDownloads"] != 0
                || row["RemainingSizeHi"] != 0
                || row["RemainingSizeLo"] != 0
                || !matches!(
                    row["Status"].as_str()?,
                    "PP_QUEUED"
                        | "LOADING_PARS"
                        | "VERIFYING_SOURCES"
                        | "REPAIRING"
                        | "VERIFYING_REPAIRED"
                        | "RENAMING"
                        | "UNPACKING"
                        | "MOVING"
                        | "POST_UNPACK_RENAMING"
                        | "PP_FINISHED"
                )
            {
                return None;
            }
            None
        };
        let high = u32::try_from(row["FileSizeHi"].as_u64()?).ok()?;
        let low = u32::try_from(row["FileSizeLo"].as_u64()?).ok()?;
        Some(Self {
            files: row["FileCount"].as_u64()?,
            articles: row["TotalArticles"].as_u64()?,
            bytes: (u64::from(high) << 32) | u64::from(low),
            directory: hex::encode(Sha256::digest(directory.as_bytes())),
            history_time,
        })
    }
}

impl Job {
    pub(super) fn processing_claimed(&self) -> bool {
        self.processing.as_ref().is_some_and(|p| p.claimed)
    }

    // Never let an ordinary poll bypass the strict readback after restart.
    pub(super) fn check_processing(&mut self, row: &Observation) -> bool {
        let Some(p) = &mut self.processing else {
            return true;
        };
        let proof = row.processing.as_ref().filter(|proof| {
            proof.files == p.files
                && proof.articles == p.articles
                && proof.bytes == self.info.total_bytes
        });
        if !p.claimed {
            if row.state == TransferState::Error {
                p.failure = proof.cloned();
            }
            return true;
        }
        let (Some(old), Some(new)) = (&p.failure, proof) else {
            return false;
        };
        old.directory == new.directory
            && match row.state {
                TransferState::Checking => !row.in_history,
                TransferState::Completed => new.history_time >= old.history_time,
                TransferState::Error => new.history_time > old.history_time,
                _ => false,
            }
    }
}

impl UsenetQueueBackend {
    // Compare and claim in one transaction across backend instances. A crash
    // after this point consumes the attempt, even if the wire reply is lost.
    async fn claim_processing(&self, job: &mut Job, send: bool) -> Result<()> {
        let previous = job.checkpoint()?.to_string();
        let hash = job.info.info_hash.clone();
        let instance = self.cfg.id.clone();
        let generation = job.info.added_at.to_rfc3339();
        let next = if send {
            job.processing.as_mut().ok_or_else(refused)?.claimed = true;
            job.hold("processing retry unconfirmed, inspect the original job");
            Some(job.checkpoint()?.to_string())
        } else {
            None
        };
        self.db.with_conn(move |conn| {
            let err = |_: rusqlite::Error| MonarrError::Database("check processing retry owner".into());
            let tx = conn.transaction().map_err(err)?;
            let owned: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM usenet_jobs j
                 JOIN external_usenet_submissions s USING(instance_id,info_hash,generation)
                 WHERE j.instance_id=?1 AND j.info_hash=?2 AND j.generation=?3 AND j.checkpoint=?4
                   AND j.removed=0 AND j.manifest IS NULL AND s.binding_id IS NULL AND s.state='accepted'
                   AND s.driver=json_extract(j.checkpoint,'$.driver')
                   AND s.marker=json_extract(j.checkpoint,'$.marker')
                   AND s.remote_id=json_extract(j.checkpoint,'$.remote_id')
                   AND s.nzb_sha256=json_extract(j.checkpoint,'$.nzb_sha256')
                   AND s.category IS json_extract(j.checkpoint,'$.info.category')
                   AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?2)
                   AND NOT EXISTS(SELECT 1 FROM external_usenet_submissions other
                     WHERE other.instance_id=?1 AND (other.info_hash=?2 OR other.remote_id=s.remote_id)
                       AND (other.info_hash<>?2 OR other.generation<>?3)))",
                [&instance,&hash,&generation,&previous], |row| row.get(0)
            ).map_err(err)?;
            if !owned {
                return Err(refused());
            }
            if let Some(next) = next {
                let changed = tx.execute(
                    "UPDATE usenet_jobs SET checkpoint=?1, updated_at=?2
                     WHERE info_hash=?3 AND checkpoint=?4",
                    [next,chrono::Utc::now().to_rfc3339(),hash,previous],
                ).map_err(err)?;
                if changed != 1 { return Err(refused()); }
            }
            tx.commit().map_err(err)
        }).await
    }

    pub(super) async fn failed_job(&self, mut job: Job, send: bool) -> Result<Value> {
        if job.pending_category.is_some()
            || job.route_digest.as_ref() != Some(&self.route_digest())
            || job.info.client_state.as_deref() != Some("failed")
        {
            return Err(refused());
        }
        if self.cfg.driver == UsenetQueueDriver::Sabnzbd {
            // SAB's retry flag only reports a present path or URL. retry_job
            // can reparse an NZB, fetch articles and discard the old record.
            if send || self.version().await? != "5.1.3" {
                return Err(refused());
            }
            let rows = self.observations(&[]).await?;
            Observation::unique(&rows, &job)
                .filter(|r| r.in_history && r.state == TransferState::Error && r.status == "Failed")
                .ok_or_else(refused)?;
            // Recheck the exact unbound receipt after the network reads.
            self.claim_processing(&mut job, false).await?;
            return Ok(self.processing_view(&job, "5.1.3", &[]));
        }
        let old = job
            .processing
            .as_ref()
            .and_then(|p| p.failure.as_ref())
            .ok_or_else(refused)?;
        if self.cfg.driver != UsenetQueueDriver::Nzbget || self.version().await? != "26.3" {
            return Err(refused());
        }
        let rows = self.observations(&[]).await?;
        let row = Observation::unique(&rows, &job)
            .filter(|r| r.state == TransferState::Error && r.processing.as_ref() == Some(old))
            .ok_or_else(refused)?;
        let id = row.id.parse::<i32>().map_err(|_| refused())?;
        let dir = files::mapped(
            Path::new(row.destination.as_deref().ok_or_else(refused)?),
            &self.cfg.remote_root,
            &self.cfg.local_root,
        )?;
        let mount = job.mount.clone().ok_or_else(refused)?;
        let file_count = old.files;
        tokio::task::spawn_blocking(move || -> Result<()> {
            mount.verify(&dir)?;
            let mut count = 0;
            for item in std::fs::read_dir(&dir)? {
                let meta = item?.metadata()?;
                count += 1;
                if count > file_count || !meta.is_file() || meta.len() == 0 {
                    return Err(refused());
                }
                #[cfg(unix)]
                if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                    return Err(refused());
                }
            }
            if count != file_count {
                return Err(refused());
            }
            mount.verify(&dir)
        })
        .await
        .map_err(|_| refused())??;
        self.claim_processing(&mut job, send).await?;
        if send {
            self.require_write()?;
            let result = self
                .rpc("editqueue", json!(["HistoryProcess", "", [id]]))
                .await;
            let fresh = self.observations(&[]).await?;
            let after = Observation::unique(&fresh, &job).ok_or_else(unconfirmed)?;
            self.observe(&mut job, after).await;
            self.save(&job).await?;
            if job.info.state != TransferState::Checking || job.info.error_message.is_some() {
                result?;
                return Err(unconfirmed());
            }
        }
        let mut actions = Vec::new();
        if !send && self.require_write().is_ok() {
            actions.push("retry_processing");
        }
        Ok(self.processing_view(&job, "26.3", &actions))
    }

    fn processing_view(&self, job: &Job, version: &str, actions: &[&str]) -> Value {
        // Only fresh, matching terminal history reaches this path. On a
        // retry return the newly observed phase instead of the old failure.
        let (status, reason) = match (self.cfg.driver, job.info.state) {
            (UsenetQueueDriver::Sabnzbd, TransferState::Error) => (Some("Failed"), None),
            (UsenetQueueDriver::Nzbget, TransferState::Error) => (
                Some("FAILURE/UNPACK"),
                Some("external client failed to unpack the archive"),
            ),
            _ => (job.info.client_state.as_deref(), None),
        };
        json!({"instance_id":self.cfg.id,"driver":self.cfg.driver,"version":version,
            "client_state":status,"state_reason":reason,
            "info_hash":job.info.info_hash,"generation":job.info.added_at,"remote_id":job.remote_id,
            "category":job.info.category,"pending_category":null,"state":job.info.state,
            "priority":null,"position":null,"files":null,"actions":actions})
    }
}
