//! A content hash is insufficient to acknowledge an earlier submission.
//! The original receipt and current catalog binding must agree in one read.
use super::{db_err, Database, Result, TransferInfo, Value};
use rusqlite::params;

impl Database {
    pub async fn owns_native_usenet_replay(
        &self,
        info: &TransferInfo,
        binding_id: Option<String>,
    ) -> Result<bool> {
        self.owns_usenet_replay(info, binding_id, None).await
    }

    pub async fn owns_external_usenet_replay(
        &self,
        info: &TransferInfo,
        binding_id: Option<String>,
        checkpoint: &Value,
    ) -> Result<bool> {
        self.owns_usenet_replay(info, binding_id, Some(checkpoint.to_string()))
            .await
    }

    async fn owns_usenet_replay(
        &self,
        info: &TransferInfo,
        binding: Option<String>,
        external: Option<String>,
    ) -> Result<bool> {
        let hash = info.info_hash.trim().to_ascii_lowercase();
        let generation = info.added_at.to_rfc3339();
        let instance = info.instance_id.clone();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM usenet_jobs j
                 WHERE lower(j.info_hash)=?1 AND j.generation=?2 AND j.instance_id=?4
                   AND j.removed=0 AND j.checkpoint IS NOT NULL
                   AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE lower(info_hash)=?1 AND id IS NOT ?3)
                   AND (?3 IS NULL OR EXISTS(SELECT 1 FROM transfer_bindings
                     WHERE lower(info_hash)=?1 AND id=?3 AND attempt_id='' AND blocklisted=0
                       AND state IN ('snatched','downloading','pending_unpack','ready_to_import','imported','seeding')))
                   AND CASE WHEN ?5 IS NULL THEN
                     j.instance_id='usenet'
                     AND json_extract(j.checkpoint,'$.catalog_binding_id') IS ?3
                     AND EXISTS(SELECT 1 FROM usenet_queue_ids q
                       WHERE lower(q.info_hash)=lower(j.info_hash) AND q.generation=j.generation)
                   ELSE
                     j.instance_id!='usenet' AND j.checkpoint=?5
                     AND EXISTS(SELECT 1 FROM external_usenet_submissions s
                       WHERE s.instance_id=j.instance_id AND lower(s.info_hash)=lower(j.info_hash) AND s.generation=j.generation
                         AND s.state='accepted' AND s.binding_id IS ?3
                         AND s.marker=json_extract(j.checkpoint,'$.marker')
                         AND s.driver=json_extract(j.checkpoint,'$.driver')
                         AND s.remote_id=json_extract(j.checkpoint,'$.remote_id')
                         AND s.nzb_sha256 IS json_extract(j.checkpoint,'$.nzb_sha256'))
                   END)",
                params![hash, generation, binding, instance, external],
                |row| row.get(0),
            ).map_err(db_err)
        }).await
    }
}
