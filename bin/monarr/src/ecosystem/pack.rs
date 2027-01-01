//! Only MonarrBT opens tracker metainfo. Mycelium gets a list of signed
//! content identities, never a tracker route, torrent hash or source proof.
use super::{configured, exchange, lower_hex, pool_of, private_for, probe, BT, MYC};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

#[cfg(test)]
#[path = "pack_tests.rs"]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// One ID:SHA256 for each non-padding file in torrent order, including extras.
    #[arg(long = "file", required = true)]
    files: Vec<String>,
    /// Absolute path to the original .torrent on the MonarrBT host.
    #[arg(long)]
    metainfo: PathBuf,
    /// Local MonarrBT job name. Registration never starts a tracker session.
    #[arg(long)]
    job: String,
    /// For v1, obtain this digest from a trusted holder's monarrbt pack-proof.
    #[arg(long)]
    source_proof: Option<String>,
    /// Pin the exact local .torrent from preview. Required to execute.
    #[arg(long)]
    torrent_sha256: Option<String>,
    #[arg(long)]
    max_blocks: Option<u32>,
    #[arg(long)]
    execute: bool,
}

pub(super) fn season_files(files: &[String]) -> Result<Vec<Value>> {
    ensure!(
        (1..=100).contains(&files.len()),
        "expected one to 100 season files"
    );
    files
        .iter()
        .map(|value| {
            let (id, digest) = value.split_once(':').context("expected ID:SHA256")?;
            ensure!(lower_hex(id, 32), "invalid Mycelium file ID");
            monarr_swarm_crypto::validate_hex32(digest, "file")?;
            Ok(json!({"id":id,"sha256":digest}))
        })
        .collect()
}

// Send back only fields checked against signed manifests. Do not pin changing
// inventory or byte counters, which are allowed to advance across retries.
fn layout(files: &[Value], season: &Value) -> Result<Vec<Value>> {
    let rows = season["files"]
        .as_array()
        .context("missing season layout")?;
    ensure!(rows.len() == files.len(), "incomplete season layout");
    rows.iter()
        .zip(files)
        .map(|(row, wanted)| {
            ensure!(
                row["id"] == wanted["id"]
                    && row["sha256"] == wanted["sha256"]
                    && row["size"].as_u64().is_some_and(|n| n > 0)
                    && row["pieces_root"]
                        .as_str()
                        .is_some_and(|s| lower_hex(s, 64)),
                "invalid season layout"
            );
            Ok(json!({"id":row["id"],"sha256":row["sha256"],
                  "size":row["size"],"pieces_root":row["pieces_root"]}))
        })
        .collect()
}

#[derive(Deserialize)]
struct TorrentFile {
    size: u64,
    pieces_root: Option<String>,
}

#[derive(Deserialize)]
struct Check {
    pool_id: String,
    torrent_sha256: String,
    format: String,
    files: Vec<TorrentFile>,
    proof_match: Option<bool>,
}

impl Check {
    fn compare(&self, options: &Options, pool: &str, rows: &[Value]) -> Result<Value> {
        ensure!(
            self.pool_id == pool
                && lower_hex(&self.torrent_sha256, 64)
                && options
                    .torrent_sha256
                    .as_ref()
                    .is_none_or(|p| p == &self.torrent_sha256),
            "pack or pool changed, preview again"
        );
        ensure!(
            (1..=100).contains(&self.files.len())
                && matches!(self.format.as_str(), "v1" | "v2" | "hybrid"),
            "invalid torrent layout"
        );
        let roots = self.format != "v1";
        ensure!(
            options.source_proof.is_none() || self.format != "v2",
            "v2 packs use file roots, omit --source-proof"
        );
        ensure!(
            self.proof_match.is_some() == options.source_proof.is_some(),
            "unexpected source proof response"
        );
        let mut mismatches = vec![];
        for i in 0..rows.len().max(self.files.len()) {
            let (Some(row), Some(slot)) = (rows.get(i), self.files.get(i)) else {
                mismatches.push(i + 1);
                continue;
            };
            let matches_root = match &slot.pieces_root {
                Some(root) if roots && lower_hex(root, 64) => row["pieces_root"] == *root,
                None if !roots => true,
                _ => anyhow::bail!("invalid torrent file root"),
            };
            if row["size"] != slot.size || !matches_root {
                mismatches.push(i + 1);
            }
        }
        // A v1 piece can cover two episodes. Matching names or lengths never
        // suffices, and a failed aggregate proof cannot identify a bad slot.
        let (compatible, check) = match (mismatches.is_empty(), self.proof_match, roots) {
            (false, _, _) => (false, "file_map_mismatch"),
            (_, Some(false), _) => (false, "source_proof_mismatch"),
            (_, None, false) => (false, "trusted_source_proof_required"),
            (_, Some(true), false) => (true, "source_proof_matched"),
            (_, Some(true), true) => (true, "file_roots_and_source_proof_matched"),
            (_, None, true) => (true, "file_roots_matched"),
        };
        Ok(
            json!({"job":options.job,"format":self.format,"torrent_sha256":self.torrent_sha256,
            "file_count":self.files.len(),"compatible":compatible,"check":check,
            "mismatched_slots":mismatches,"verified":false,"registered":false}),
        )
    }
}

fn object_map(rows: &[Value], result: &Value) -> Result<Vec<String>> {
    // private_for has already checked the local profile signature on each
    // receipt. Local and remote binding IDs may differ, content may not.
    let bindings = result["bindings"]
        .as_array()
        .context("missing season receipts")?;
    ensure!(bindings.len() == rows.len(), "incomplete pack receipts");
    bindings
        .iter()
        .zip(rows)
        .map(|(b, row)| {
            ensure!(
                ["size", "sha256", "pieces_root"]
                    .iter()
                    .all(|k| b[*k] == row[*k]),
                "pack receipt does not match episode"
            );
            Ok(b["object_id"]
                .as_str()
                .context("missing object ID")?
                .to_owned())
        })
        .collect()
}

impl Options {
    pub(super) async fn run(self, locked: bool) -> Result<Value> {
        ensure!(!self.execute || !locked, "runtime mutations locked");
        ensure!(self.metainfo.is_absolute(), "use an absolute torrent path");
        ensure!(self.max_blocks != Some(0), "invalid block limit");
        ensure!(
            !self.execute || self.torrent_sha256.is_some(),
            "preview first, then supply --torrent-sha256"
        );
        for pin in [&self.source_proof, &self.torrent_sha256]
            .into_iter()
            .flatten()
        {
            ensure!(lower_hex(pin, 64), "expected a lowercase SHA-256 pin");
        }
        let files = season_files(&self.files)?;
        let (profile, tracker) = tokio::try_join!(probe(MYC), probe(BT))?;
        let pool = pool_of(&profile)?.to_owned();
        ensure!(
            tracker["storage_ready"] == true && pool_of(&tracker)? == pool,
            "MonarrBT must use the same available storage pool"
        );
        let socket = configured(BT)?;
        let sha256s = files.iter().map(|f| &f["sha256"]).collect::<Vec<_>>();
        let check: Check = serde_json::from_value(exchange(&socket, &json!({
            "action":"check_pack","job":self.job,"metainfo":self.metainfo,"expected_pool":pool,
            "torrent_sha256":self.torrent_sha256,"sha256s":sha256s,"source_proof":self.source_proof
        })).await?).context("invalid MonarrBT pack preview")?;
        let mut result = private_for(
            profile.clone(),
            json!({"action":"season","files":files,"execute":false}),
        )
        .await?;
        ensure!(result["preview"] == true, "expected a season preview");
        let rows = layout(&files, &result)?;
        let mut pack = check.compare(&self, &pool, &rows)?;
        if self.execute {
            ensure!(
                pack["compatible"] == true,
                "pack held before transfer, check the preview and trusted source proof"
            );
            result = private_for(
                profile,
                json!({"action":"season","files":files,
                "expected_layout":rows,"execute":true,"max_blocks":self.max_blocks}),
            )
            .await?;
            ensure!(
                result["preview"] == false && layout(&files, &result)? == rows,
                "season changed during transfer"
            );
            if result["complete"] == true {
                let objects = object_map(&rows, &result)?;
                let added = exchange(
                    &socket,
                    &json!({"action":"add_pack","job":self.job,
                    "expected_pool":pool,"metainfo":self.metainfo,
                    "torrent_sha256":check.torrent_sha256,"objects":objects}),
                )
                .await?;
                ensure!(
                    added["job"] == self.job
                        && added["verified"] == true
                        && added["objects"] == json!(objects)
                        && added["replayed"].is_boolean(),
                    "unconfirmed pack registration"
                );
                pack["registered"] = json!(true);
                pack["verified"] = json!(true);
                pack["replayed"] = added["replayed"].clone();
            }
        }
        result["pack"] = pack;
        Ok(result)
    }
}
