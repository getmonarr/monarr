use super::*;

// Never enumerate the original directory. Its names and sidecars may identify the tracker.
pub(super) fn prepare(
    paths: &SwarmPaths,
    policy: &SwarmIngestPolicy,
    candidate: &IngestCandidate,
) -> Result<(tempfile::TempDir, IngestCandidate)> {
    let invalid = || MonarrError::Policy("Incomplete or ineligible Mycelium season".into());
    let season = candidate.season.filter(|s| *s > 0).ok_or_else(invalid)?;
    if candidate.source_backend != "qbittorrent"
        || candidate.media_kind != MediaKind::Tv
        || candidate.episode.is_some()
        || candidate.season_files.len() < 2
    {
        return Err(invalid());
    }
    monarr_storage::payload::guard_legacy_path(paths.seeds_dir())?;
    for file in &candidate.season_files {
        monarr_storage::payload::guard_legacy_path(&file.path)?;
    }
    let temp = tempfile::tempdir_in(paths.seeds_dir())?;
    let dir = ensure_subdir_no_symlink(temp.path(), &format!("Season-{season:02}"))?;
    let mut pack = candidate.clone();
    let mut member = candidate.clone();
    member.season_files.clear();
    pack.library_path = dir.clone();
    pack.length_bytes = 0;
    let mut seen = BTreeSet::new();
    for (index, file) in candidate.season_files.iter().enumerate() {
        if file.episode as usize != index + 1 || file.length == 0 || !seen.insert(&file.path) {
            return Err(invalid());
        }
        member.library_path = file.path.clone();
        member.length_bytes = file.length;
        if check_step_a_guardrails(&member, true).is_some() {
            return Err(invalid());
        }
        let probed = probe_qbit(&member);
        if probed.probe_passed != Some(true) || check_policy_filters(policy, &probed).is_some() {
            return Err(invalid());
        }
        let ext = file
            .path
            .extension()
            .and_then(|e| e.to_str())
            .ok_or_else(invalid)?
            .to_ascii_lowercase();
        let name = format!("S{season:02}E{:02}.{ext}", file.episode);
        // Hash and seed this same snapshot even if the library is upgraded mid-scan.
        pack.season_files[index].path = link_seed(dir.clone(), &file.path, Path::new(&name))?;
        pack.length_bytes = pack
            .length_bytes
            .checked_add(file.length)
            .ok_or_else(invalid)?;
    }
    Ok((temp, pack))
}

// Match every file by content, including multiplicity. Never join on size or title alone.
pub(super) async fn match_pack(
    svc: &SwarmIngestService,
    policy: &SwarmIngestPolicy,
    candidate: &IngestCandidate,
    now: DateTime<Utc>,
) -> Result<Option<IngestOutcome>> {
    let (season, count, total) = (
        candidate.season,
        candidate.season_files.len(),
        candidate.length_bytes,
    );
    let releases = svc
        .catalog_db
        .call_conn(move |c| {
            let err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let mut stmt = c
                .prepare(
                    "SELECT r.info_hash_v1, f.pieces_root_hex, f.length_bytes, f.rel_path, r.info_hash_v2
             FROM catalog_releases r JOIN catalog_release_files f USING(info_hash_v1)
             WHERE r.quarantined_state='active' AND r.media_kind='tv' AND r.season=?1
               AND r.episode IS NULL AND r.file_count=?2 AND r.total_bytes=?3
             ORDER BY r.info_hash_v1,f.file_index",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(params![season, count, total], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, u64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .map_err(err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(err)
        })
        .await?;
    if releases.is_empty() {
        return Ok(None);
    }
    let mut by_root = std::collections::BTreeMap::new();
    for file in &candidate.season_files {
        let key = compute_file_pieces_root_hex(&file.path, candidate.piece_length)?;
        by_root.entry(key).or_insert_with(Vec::new).push(&file.path);
    }
    for pack in releases.chunk_by(|a, b| a.0 == b.0) {
        if pack.len() != count {
            continue;
        }
        let mut remaining = by_root.clone();
        let mut links = Vec::new();
        for (_, root, len, path, _) in pack {
            let Some(src) = remaining.get_mut(&(root.clone(), *len)).and_then(Vec::pop) else {
                break;
            };
            validate_safe_seed_rel_path(Path::new(path))?;
            links.push((src, path));
        }
        if links.len() != count {
            continue;
        }
        let hash = &pack[0].0;
        let mut seed_paths = Vec::new();
        let disposition = if policy.auto_cross_seed_enabled {
            require_legacy_seed(&svc.swarm_db, hash, &pack[0].4).await?;
            for (src, path) in links {
                seed_paths.push(hardlink_into_seeds(
                    &svc.paths.seeds_dir(),
                    hash,
                    src,
                    Path::new(path),
                )?);
            }
            record_ingest_decision(
                &svc.swarm_db,
                candidate,
                None,
                IngestDisposition::CrossSeed,
                "matched complete season",
                Some(hash),
                now,
                None,
            )
            .await?;
            IngestDisposition::CrossSeed
        } else {
            IngestDisposition::SkippedDisabled
        };
        return Ok(Some(IngestOutcome {
            media_file_id: candidate.media_file_id.clone(),
            disposition,
            decision: disposition.as_str().into(),
            reason: "matched complete season".into(),
            pieces_root_hex: None,
            matched_info_hash: Some(hash.clone()),
            seed_paths,
            torrent_path: None,
            manifest: None,
        }));
    }
    Ok(None)
}
