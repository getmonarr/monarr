//! Use stable content hashes. Transmission interprets an omitted torrent ID
//! and empty file selection arrays as "all", so neither is sent to a writer.
use super::*;
use serde_json::{json, Value};

fn held(reason: &str) -> MonarrError {
    MonarrError::Policy(format!("Transmission control refused: {reason}"))
}

impl TransmissionBackend {
    pub(super) fn check_writer(&self, hash: &str) -> Result<()> {
        crate::retained::check_write(hash)?;
        if self.cfg().read_only {
            return Err(held("read_only client"));
        }
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(held("expected one torrent hash"));
        }
        Ok(())
    }

    // Read through the same endpoint, independently of the mutation reply.
    // Require explicit labels even when the expected list is empty.
    async fn control_observation(&self, before: &TransferInfo, slots: bool) -> Result<Value> {
        let mut fields = vec![
            "hashString",
            "addedDate",
            "labels",
            "downloadDir",
            "totalSize",
        ];
        if slots {
            fields.extend(["files", "fileStats"]);
        }
        let mut result = self
            .rpc_call(
                "torrent-get",
                json!({"ids":[before.info_hash],"fields":fields}),
            )
            .await?;
        let rows = result["torrents"]
            .as_array_mut()
            .ok_or_else(|| held("missing confirmation"))?;
        let [row] = rows.as_mut_slice() else {
            return Err(held("ambiguous confirmation"));
        };
        if !row["hashString"]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case(&before.info_hash))
            || row["addedDate"].as_i64() != Some(before.added_at.timestamp())
            || row["totalSize"].as_u64() != Some(before.total_bytes)
            || row["downloadDir"].as_str().map(Path::new) != Some(before.save_path.as_path())
            || !row["labels"].is_array()
        {
            return Err(held("transfer changed after command"));
        }
        Ok(row.take())
    }

    pub(super) async fn update_file_selection(
        &self,
        hash: &str,
        indices: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        self.check_writer(hash)?;
        let hash = hash.to_ascii_lowercase();
        let selected: HashSet<_> = indices.iter().copied().collect();
        if indices.is_empty() || selected.len() != indices.len() {
            return Err(held("expected unique nonempty file indices"));
        }
        let mut args = json!({"ids":[&hash]});
        let expected_priority = match priority {
            TransferFilePriority::DoNotDownload => {
                args["files-unwanted"] = json!(indices);
                None
            }
            TransferFilePriority::Normal | TransferFilePriority::High => {
                let high = priority == TransferFilePriority::High;
                args["files-wanted"] = json!(indices);
                args[if high {
                    "priority-high"
                } else {
                    "priority-normal"
                }] = json!(indices);
                Some(if high { 1 } else { 0 })
            }
            _ => return Err(held("priority unsupported by Transmission")),
        };
        let before = self.inspect_transfer(&hash).await?.info;
        if before.has_metadata != Some(true)
            || indices
                .iter()
                .any(|&i| before.files.get(i).is_none_or(|file| file.index != i))
        {
            return Err(held("missing metadata or unknown file slot"));
        }
        if priority == TransferFilePriority::DoNotDownload
            && before.is_private
            && before.files.len() > 1
        {
            let total_bytes: u64 = before.files.iter().map(|f| f.size_bytes).sum();
            let selected_bytes: u64 = before
                .files
                .iter()
                .enumerate()
                .filter(|(idx, f)| {
                    !selected.contains(idx) && f.priority != TransferFilePriority::DoNotDownload
                })
                .map(|(_, f)| f.size_bytes)
                .sum();
            if total_bytes > 0 && selected_bytes > 0 && selected_bytes < total_bytes {
                let ratio = selected_bytes as f64 / total_bytes as f64;
                if (0.10..1.0).contains(&ratio) {
                    return Err(MonarrError::Policy(format!(
                        "refusing partial file deselection ({:.1}% selected) on private multi-file torrent '{hash}': BTN requires 100% seeding (>=10% and <100% accrues zero seed time)",
                        ratio * 100.0
                    )));
                }
            }
        }
        self.rpc_call("torrent-set", args).await?;
        let row = self.control_observation(&before, true).await?;
        let labels: Vec<String> =
            serde_json::from_value(row["labels"].clone()).map_err(|_| held("malformed labels"))?;
        let (category, tags) = transmission_category(labels)?;
        let stats = row["fileStats"]
            .as_array()
            .ok_or_else(|| held("missing file statistics"))?;
        let files = row["files"]
            .as_array()
            .ok_or_else(|| held("missing file list"))?;
        if tags != before.tags
            || category != before.category
            || files.len() != before.files.len()
            || stats.len() != files.len()
            || before.files.iter().zip(files).any(|(original, current)| {
                current["length"].as_u64() != Some(original.size_bytes)
                    || current["name"]
                        .as_str()
                        .map(|name| before.save_path.join(name))
                        .as_ref()
                        != Some(&original.path)
            })
            || stats.iter().enumerate().any(|(i, stat)| {
                let wanted = stat["wanted"].as_bool();
                let priority = stat["priority"].as_i64();
                if selected.contains(&i) {
                    return wanted != Some(expected_priority.is_some())
                        || expected_priority.is_some_and(|p| priority != Some(p));
                }
                match before.files[i].priority {
                    TransferFilePriority::DoNotDownload => wanted != Some(false),
                    TransferFilePriority::Normal => {
                        wanted != Some(true) || !matches!(priority, Some(-1 | 0))
                    }
                    _ => wanted != Some(true) || priority != Some(1),
                }
            })
        {
            return Err(held("file selection not confirmed"));
        }
        Ok(())
    }

    pub(super) async fn update_labels(
        &self,
        hash: &str,
        patch: &TransferTuningPatch,
    ) -> Result<()> {
        self.check_writer(hash)?;
        let hash = hash.to_ascii_lowercase();
        if patch.download_limit_bps.is_some()
            || patch.upload_limit_bps.is_some()
            || patch.ratio_limit.is_some()
            || patch.seeding_time_limit_mins.is_some()
            || patch.inactive_seeding_time_limit_mins.is_some()
            || patch.share_limit_action.is_some()
            || patch.share_limits_mode.is_some()
            || patch.force_start.is_some()
            || patch.super_seeding.is_some()
            || patch.sequential_download.is_some()
            || patch.first_last_piece_prio.is_some()
            || patch.auto_tmm.is_some()
            || (patch.add_tags.is_empty()
                && patch.remove_tags.is_empty()
                && patch.category.is_none())
        {
            return Err(held("only category and label changes are supported"));
        }
        if patch.add_tags.iter().chain(&patch.remove_tags).any(|tag| {
            monarr_core::contains_ownership_tag(tag)
                || tag.starts_with(TRANSMISSION_CATEGORY)
                || tag.contains(',')
        }) || patch
            .add_tags
            .iter()
            .any(|tag| patch.remove_tags.contains(tag))
        {
            return Err(held("conflicting or reserved label"));
        }
        let before = self
            .get_transfer(&hash)
            .await?
            .ok_or_else(|| held("unknown transfer"))?;
        let prior = self.control_observation(&before, false).await?;
        if transmission_category(
            serde_json::from_value(prior["labels"].clone())
                .map_err(|_| held("invalid label snapshot"))?,
        )? != (before.category.clone(), before.tags.clone())
        {
            return Err(held("labels changed before update"));
        }
        let category = patch.category.as_deref().or(before.category.as_deref());
        let mut tags = before.tags.clone();
        tags.retain(|tag| !patch.remove_tags.contains(tag));
        for tag in &patch.add_tags {
            if !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
        let mut expected = transmission_labels(category, &tags)?;
        self.rpc_call("torrent-set", json!({"ids":[&hash],"labels":expected}))
            .await?;
        let mut row = self.control_observation(&before, false).await?;
        let mut current: Vec<String> =
            serde_json::from_value(row["labels"].take()).map_err(|_| held("invalid labels"))?;
        current.sort();
        expected.sort();
        if current != expected {
            return Err(held("label update not confirmed"));
        }
        Ok(())
    }
}
