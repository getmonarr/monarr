//! Explicitly approved local peers only. Payload is bounded to one in-memory
//! block per worker. Only the broker persists data or creates a destination.

use crate::control::{valid_id, Daemon, Request};
use crate::journal::{Entry, Manifest, Phase, Result};
use crate::local;
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_storage::payload::{Client, Object, Writer, BLOCK};
use monarr_swarm_crypto::validate_hex32;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;

pub(crate) enum Coverage {
    Direct,
    Season,
}

impl Daemon {
    async fn sender(&self, request: Request) -> Result<Value> {
        let endpoint = self.peer.as_ref().ok_or("no_configured_peer")?;
        let reply = local::call(endpoint, &request)
            .await
            .map_err(|_| "peer_unavailable")?;
        if reply["ok"] != true {
            return Err("peer_refused");
        }
        Ok(reply)
    }

    pub(crate) async fn source(&self, id: &str, digest: &str) -> Result<Manifest> {
        if !valid_id(id) || validate_hex32(digest, "sha256").is_err() {
            return Err("invalid_peer_request");
        }
        if self.pair.is_some() {
            return self.remote_source(id, digest).await;
        }
        let status = self.sender(Request::Status {}).await?;
        if status["service"] != "myceliumd"
            || status["version"] != 1
            || status["local_only"] != true
            || status["profile_id"] == self.journal()?.profile()
        {
            return Err("invalid_peer");
        }
        let mut reply = self.sender(Request::Inspect { id: id.to_owned() }).await?;
        if reply["binding"]["verified"] != true || reply["binding"]["local_only"] != true {
            return Err("unapproved_manifest");
        }
        let manifest: Manifest =
            serde_json::from_value(reply["binding"].take()).map_err(|_| "invalid_manifest")?;
        manifest.verify()?;
        if manifest.id != id
            || manifest.public_key != status["profile_id"]
            || manifest.sha256 != digest
            || !valid_id(&manifest.object_id)
            || manifest.size == 0
            || manifest.size.div_ceil(BLOCK as u64) > u32::MAX as u64
            || validate_hex32(&manifest.pieces_root, "pieces_root").is_err()
        {
            return Err("unapproved_manifest");
        }
        self.journal()?.check_pin("peer", &manifest.public_key)?;
        Ok(manifest)
    }

    pub async fn receive(
        &self,
        id: String,
        digest: String,
        max_blocks: Option<u32>,
    ) -> Result<Value> {
        if max_blocks == Some(0) {
            return Err("invalid_block_limit");
        }
        let source = self.source(&id, &digest).await?;
        self.receive_verified(source, max_blocks, Coverage::Direct)
            .await
    }

    pub(crate) async fn receive_verified(
        &self,
        source: Manifest,
        max_blocks: Option<u32>,
        coverage: Coverage,
    ) -> Result<Value> {
        let (client, health) = self.broker().await?;
        // The authority that fetched the manifest must still own the
        // receive after broker I/O, including a resume with a new grant.
        self.check_recipient(&source)?;
        if matches!(coverage, Coverage::Direct) {
            let saved = self.journal()?.check_receive(&health.pool_id, &source)?;
            if !health.allow_writes && saved.is_none() {
                // A read-only pool may reuse a registered object. It cannot
                // protect a new identity, so leave no pending writer intent.
                client
                    .lookup_content(source.size, &source.pieces_root, &source.sha256)
                    .await
                    .map_err(|error| match error.kind() {
                        ErrorKind::NotFound | ErrorKind::AlreadyExists | ErrorKind::WouldBlock => {
                            "storage_read_only"
                        }
                        _ => "content_match_held",
                    })?;
                self.check_recipient(&source)?;
            } else if health.allow_writes
                && saved
                    .is_none_or(|entry| matches!(entry.phase, Phase::Reserving | Phase::Receiving))
            {
                // A failed reserve can leave a signed intent but no broker
                // claim. A pre-upgrade partial can also still be on a v2
                // broker. Require protection before both start and resume.
                // Season execution already protects its entire plan.
                client
                    .protect_files(&[(source.size, source.pieces_root.clone())])
                    .await
                    .map_err(|_| "storage_protection_failed")?;
                self.check_recipient(&source)?;
            }
        }
        let mut entry = self.journal()?.begin_receive(health.pool_id, &source)?;
        let owner = entry.owner();
        if entry.phase == Phase::Verified {
            let (obj, binding) = self.check(&entry).await?;
            self.check_recipient(&source)?;
            if obj.pieces_root != source.pieces_root
                || obj.size != source.size
                || obj.sha256 != source.sha256
            {
                return Err("manifest_changed");
            }
            // Only an executed, approved member receive may add a receipt.
            // Preview, a local bind, and an isolated peer confer no rights.
            if self.pair.as_ref().is_some_and(|pair| !pair.isolated) {
                self.journal()?.record_reuse(&entry, &source, &obj)?;
            }
            return Ok(
                json!({"ok":true,"binding":binding,"complete":true,"received_bytes":0,"reused":true}),
            );
        }
        // Recover a lost finish response, or reuse the same authorized object
        // when both installations are readers of one shared broker.
        match client.inspect(&owner).await {
            Ok(obj) => return self.accept(&mut entry, &source, obj, 0),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err("binding_unavailable"),
        }
        if entry.phase == Phase::Reserving {
            // Object IDs are broker-local. Check the content identity BEFORE
            // opening any writer, including when a different product owns it.
            self.check_recipient(&source)?;
            match client
                .bind_content(&owner, source.size, &source.pieces_root, &source.sha256)
                .await
            {
                Ok(obj) => return self.accept(&mut entry, &source, obj, 0),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err("content_match_held"),
            }
        }
        if !health.allow_writes {
            return Err("storage_read_only");
        }
        if max_blocks == Some(0) {
            return Ok(
                json!({"ok":true,"complete":false,"id":entry.id,"offset":entry.offset,
                "size":entry.size,"received_bytes":0}),
            );
        }
        let name = format!("mycelium-{}.bin", entry.id);
        self.check_recipient(&source)?;
        let writer = client
            .reserve(&owner, name, entry.size, &source.pieces_root)
            .await
            .map_err(|_| "reservation_held")?;
        let epoch = writer.epoch.clone();
        let result = self
            .download(client, &mut entry, &source, writer, max_blocks)
            .await;
        if result.is_err() {
            // A late pause on an obsolete epoch must never fence a replacement.
            let _ = client.pause(&owner, &epoch).await;
        }
        result
    }

    fn accept(
        &self,
        entry: &mut Entry,
        source: &Manifest,
        obj: Object,
        received: u64,
    ) -> Result<Value> {
        self.check_recipient(source)?;
        if obj.pieces_root != source.pieces_root
            || obj.size != source.size
            || obj.sha256 != source.sha256
        {
            return Err("final_verification_failed");
        }
        self.journal()?.complete(entry, &obj)?;
        Ok(
            json!({"ok":true,"binding":entry.active()?.projection(&obj)?,"complete":true,
            "received_bytes":received,"reused":received==0}),
        )
    }

    async fn download(
        &self,
        client: &Client,
        entry: &mut Entry,
        source: &Manifest,
        mut w: Writer,
        max_blocks: Option<u32>,
    ) -> Result<Value> {
        self.check_recipient(source)?;
        if w.size != source.size || w.offset > w.size || w.offset < entry.offset {
            return Err("checkpoint_conflict");
        }
        let owner = entry.owner();
        let start = w.offset;
        let root = validate_hex32(&source.pieces_root, "root").map_err(|_| "invalid_root")?;
        entry.phase = Phase::Receiving;
        entry.offset = start;
        self.journal()?.save(entry)?;
        let mut blocks = 0;
        while w.offset < w.size {
            if max_blocks == Some(blocks) {
                client
                    .pause(&owner, &w.epoch)
                    .await
                    .map_err(|_| "pause_unknown")?;
                return Ok(
                    json!({"ok":true,"complete":false,"id":entry.id,"offset":w.offset,
                    "size":w.size,"received_bytes":w.offset-start}),
                );
            }
            let mut chunk = if self.pair.is_some() {
                self.remote_block(&source.id, w.offset).await?
            } else {
                self.sender(Request::Block {
                    id: source.id.clone(),
                    offset: w.offset,
                })
                .await?
            };
            if chunk["id"] != source.id || chunk["offset"] != w.offset {
                return Err("peer_range_mismatch");
            }
            let bytes = STANDARD
                .decode(chunk["data_base64"].as_str().ok_or("missing_bytes")?)
                .map_err(|_| "invalid_block")?;
            let proof: Vec<[u8; 32]> =
                serde_json::from_value(chunk["proof"].take()).map_err(|_| "invalid_proof")?;
            let expected = (w.size - w.offset).min(BLOCK as u64);
            if bytes.len() as u64 != expected
                || proof.len() > 32
                || !monarr_metainfo::merkle::verify_merkle_proof_for_file(
                    &root,
                    w.size,
                    0,
                    (w.offset / BLOCK as u64) as u32,
                    &[Sha256::digest(&bytes).into()],
                    &proof,
                )
            {
                return Err("invalid_peer_proof");
            }
            self.check_recipient(source)?;
            let next = client
                .write(&owner, &w.epoch, w.offset, &bytes, &proof)
                .await
                .map_err(|err| match err.kind() {
                    ErrorKind::AlreadyExists => "storage_content_conflict",
                    _ => "storage_write_held",
                })?;
            if next.offset != w.offset + expected
                || next.epoch != w.epoch
                || next.object_id != w.object_id
                || next.size != w.size
            {
                return Err("writer_changed");
            }
            w = next;
            entry.offset = w.offset;
            self.journal()?.save(entry)?;
            blocks += 1;
        }
        self.check_recipient(source)?;
        let obj = client
            .finish(&owner, &w.epoch)
            .await
            .map_err(|_| "storage_finish_pending")?;
        self.accept(entry, source, obj, w.offset - start)
    }
}
