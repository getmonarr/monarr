//! Atomic, preview-bound import into the same tables used for release decisions.
//! Adapters supply normalized qualities. Resolve format identities under the
//! transaction so that a concurrent format edit cannot invalidate a preview.
use super::*;

#[derive(Debug, Clone, Serialize)]
pub enum BundleFormat {
    Name(String, i32),
    TrashId(String, Option<i32>),
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleProfile {
    pub profile: ArrQualityProfile,
    pub formats: Vec<BundleFormat>,
    pub reset_unmatched: bool,
    pub preserve_increment: bool,
}

fn digest(value: &impl Serialize) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).map_err(db_error)?)
    ))
}

fn resolve(
    draft: &mut BundleProfile,
    formats: &[CanonicalCustomFormatRow],
    previous: Option<&CanonicalQualityProfileRow>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(old) = previous.filter(|_| draft.preserve_increment) {
        draft.profile.min_upgrade_format_score = old.profile.min_upgrade_format_score;
    }
    let mut assigned = HashSet::new();
    let scores = &mut draft.profile.format_scores;
    for reference in &draft.formats {
        let (name, score) = match reference {
            BundleFormat::Name(name, score) => (name, Some(*score)),
            BundleFormat::TrashId(id, score) => (id, *score),
        };
        let mut matches = formats.iter().filter(|cf| match reference {
            BundleFormat::Name(..) => cf.name.eq_ignore_ascii_case(name),
            BundleFormat::TrashId(..) => cf
                .trash_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(name)),
        });
        let Some(cf) = matches.next() else {
            problems.push(format!("missing format {name}"));
            continue;
        };
        if matches.next().is_some() || !assigned.insert(&cf.id) || cf.specifications.is_empty() {
            problems.push(format!("ambiguous, repeated or invalid format {name}"));
            continue;
        }
        if let Some(score) = score
            .or_else(|| cf.trash_scores.get("default").copied())
            .or(cf.default_score)
        {
            scores.insert(cf.id.clone(), score);
        } else {
            problems.push(format!("missing score for {name}"));
        }
    }
    // Explicit zero prevents fallback to a TRaSH default for omitted formats.
    for cf in formats {
        scores.entry(cf.id.clone()).or_insert_with(|| {
            if draft.reset_unmatched {
                0
            } else {
                previous
                    .and_then(|old| old.profile.format_scores.get(&cf.id).copied())
                    .unwrap_or(0)
            }
        });
    }
    // Any subset may match. Bound the full span and upgrade increment before activation.
    let span = scores.values().map(|v| i64::from(*v).abs()).sum::<i64>();
    if span + i64::from(draft.profile.min_upgrade_format_score) > i64::from(i32::MAX) {
        problems.push("combined format scores exceed the supported range".into());
    }
    problems
}

/// Extended bundle activation carrying inline formats, delay/release rules,
/// tags, digests, and unrepresentable field reports alongside profile drafts.
#[derive(Debug, Clone)]
pub struct BundleExtendedApply {
    pub source: &'static str,
    pub instance: String,
    pub revision: String,
    pub content_digest: String,
    pub local_preview_revision: String,
    pub drafts: Vec<BundleProfile>,
    pub custom_formats: Vec<CanonicalCustomFormatRow>,
    pub delay_profiles: Vec<monarr_db::DelayProfileRow>,
    pub release_profiles: Vec<monarr_db::ReleaseProfileRow>,
    pub target_tags: Vec<String>,
    pub unrepresentable_fields: Vec<UnrepresentableField>,
    pub expected_plan_id: Option<String>,
    pub expected_preview_revision: Option<String>,
    pub expected_review_id: Option<String>,
    pub expected_content_digest: Option<String>,
    pub dry_run: bool,
}

/// Single source, instance and media kind per import. No pruning or implicit
/// adoption. A missing or altered local receipt always requires review.
pub async fn apply_profile_bundle(
    db: &Database,
    source: &'static str,
    instance: String,
    revision: String,
    drafts: Vec<BundleProfile>,
    expected: Option<String>,
    dry_run: bool,
) -> Result<Value> {
    apply_profile_bundle_extended(
        db,
        BundleExtendedApply {
            source,
            instance,
            revision,
            content_digest: String::new(),
            local_preview_revision: String::new(),
            drafts,
            custom_formats: Vec::new(),
            delay_profiles: Vec::new(),
            release_profiles: Vec::new(),
            target_tags: Vec::new(),
            unrepresentable_fields: Vec::new(),
            expected_plan_id: expected,
            expected_preview_revision: None,
            expected_review_id: None,
            expected_content_digest: None,
            dry_run,
        },
    )
    .await
}

/// Canonical bundle import supporting Configarr, Profilarr, Dictionarry, and Recyclarr/TRaSH
/// across TV, movies, music, and reading inside one immediate SQLite transaction.
pub async fn apply_profile_bundle_extended(
    db: &Database,
    req: BundleExtendedApply,
) -> Result<Value> {
    db.with_conn(move |conn| {
        let bundle = Import {
            source: req.source,
            instance: req.instance,
            revision: req.revision,
            content_digest: req.content_digest,
            local_preview_revision: req.local_preview_revision,
            drafts: req.drafts,
            custom_formats: req.custom_formats,
            delay_profiles: req.delay_profiles,
            release_profiles: req.release_profiles,
            target_tags: req.target_tags,
            unrepresentable_fields: req.unrepresentable_fields,
            expected: req.expected_plan_id,
            expected_preview_revision: req.expected_preview_revision,
            expected_review_id: req.expected_review_id,
            expected_content_digest: req.expected_content_digest,
            dry_run: req.dry_run,
        };
        bundle.evaluate(conn)
    })
    .await
}

struct Import {
    source: &'static str,
    instance: String,
    revision: String,
    content_digest: String,
    local_preview_revision: String,
    drafts: Vec<BundleProfile>,
    custom_formats: Vec<CanonicalCustomFormatRow>,
    delay_profiles: Vec<monarr_db::DelayProfileRow>,
    release_profiles: Vec<monarr_db::ReleaseProfileRow>,
    target_tags: Vec<String>,
    unrepresentable_fields: Vec<UnrepresentableField>,
    expected: Option<String>,
    expected_preview_revision: Option<String>,
    expected_review_id: Option<String>,
    expected_content_digest: Option<String>,
    dry_run: bool,
}

// Compatibility IDs for legacy rows depend on the name-sorted position.
// A new profile must not change the resolved owner of an existing selector or
// capture a previously implicit preset. Compare on the same transaction.
fn moves_bindings(
    conn: &Connection,
    kind: MediaKind,
    current: &[CanonicalQualityProfileRow],
    writes: &[(String, CanonicalQualityProfileRow)],
) -> Result<bool> {
    if writes.is_empty() {
        return Ok(false);
    }
    let mut next = current.to_vec();
    for (_, row) in writes {
        next.retain(|p| p.id != row.id);
        next.push(row.clone());
    }
    next.sort_by(|a, b| a.name.cmp(&b.name));
    let mut stmt=conn.prepare(
        "SELECT DISTINCT quality_profile FROM catalog_items WHERE kind=?1 AND quality_profile IS NOT NULL
         UNION SELECT quality_profile FROM movie_collections WHERE ?1='movie' AND quality_profile IS NOT NULL"
    ).map_err(db_error)?;
    let selectors = stmt
        .query_map([kind.as_str()], |r| r.get::<_, String>(0))
        .map_err(db_error)?;
    for selector in selectors {
        let selector = selector.map_err(db_error)?;
        let before = resolve_profile_in_slice(current, kind, &selector).map(|p| &p.id);
        let after = resolve_profile_in_slice(&next, kind, &selector).map(|p| &p.id);
        if before != after {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Import {
    fn evaluate(self, conn: &mut Connection) -> Result<Value> {
        let Self {
            source,
            instance,
            revision,
            content_digest,
            local_preview_revision,
            drafts,
            custom_formats,
            delay_profiles,
            release_profiles,
            target_tags,
            unrepresentable_fields,
            expected,
            expected_preview_revision,
            expected_review_id,
            expected_content_digest,
            dry_run,
        } = self;
        let kind = drafts
            .first()
            .ok_or_else(|| MonarrError::Policy("empty profile bundle".into()))?
            .profile
            .kind;
        if !matches!(
            source,
            "configarr" | "profilarr" | "dictionarry" | "recyclarr" | "trash"
        ) || !matches!(
            kind,
            MediaKind::Tv
                | MediaKind::Movie
                | MediaKind::Music
                | MediaKind::Book
                | MediaKind::Audiobook
                | MediaKind::Comic
                | MediaKind::Manga
        ) || drafts.len() > 32
            || drafts.iter().any(|d| d.profile.kind != kind)
        {
            return Err(MonarrError::Policy("invalid policy scope".into()));
        }
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let before = snapshot(&tx, kind)?;
        let current = query_quality_profiles_conn(&tx, Some(kind))?;
        let mut formats = query_custom_formats_conn(&tx, Some(kind))?;
        let mut blocked_user_cf = Vec::new();
        for cf in &custom_formats {
            if let Some(existing) = formats.iter().find(|f| {
                f.managed_by == "user"
                    && (f.id == cf.id
                        || f.name.eq_ignore_ascii_case(&cf.name)
                        || (cf.trash_id.is_some() && f.trash_id == cf.trash_id))
            }) {
                blocked_user_cf.push(format!(
                    "custom format '{}' is user-owned and cannot be overwritten",
                    existing.name
                ));
                continue;
            }
            formats.retain(|f| f.id != cf.id);
            formats.push(cf.clone());
        }
        if formats.len().saturating_mul(drafts.len()) > 32768 {
            return Err(MonarrError::Policy(
                "split this bundle into smaller imports".into(),
            ));
        }
        let owner = format!("{}:{}", source, digest(&instance)?);
        let cf_digest_inputs: Vec<_> = custom_formats
            .iter()
            .map(|cf| {
                (
                    &cf.id,
                    &cf.name,
                    cf.kind,
                    cf.include_when_renaming,
                    &cf.specifications,
                    &cf.trash_id,
                    cf.default_score,
                    &cf.managed_by,
                    &cf.trash_scores,
                )
            })
            .collect();
        let dp_digest_inputs: Vec<_> = delay_profiles
            .iter()
            .map(|dp| (&dp.id, &dp.name, dp.kind, dp.order_index, &dp.profile_json))
            .collect();
        let rp_digest_inputs: Vec<_> = release_profiles
            .iter()
            .map(|rp| (&rp.id, &rp.name, rp.kind, rp.enabled, &rp.profile_json))
            .collect();
        let input = digest(&(
            source,
            &instance,
            &revision,
            &drafts,
            &cf_digest_inputs,
            &dp_digest_inputs,
            &rp_digest_inputs,
            &target_tags,
        ))?;
        let mut seen = HashSet::new();
        let mut changes = Vec::new();
        let mut writes = Vec::new();
        let mut ready = blocked_user_cf.is_empty();
        for mut draft in drafts {
            let name = draft.profile.name.clone();
            if !seen.insert(name.to_lowercase()) {
                return Err(MonarrError::Policy("duplicate profile name".into()));
            }
            let id = format!(
                "bundle:{}",
                digest(&(&owner, kind.as_str(), name.to_lowercase()))?
            );
            let receipt = format!("policy.profile.v1.{id}");
            let proof = load(&tx, &receipt)?;
            let actual = profile_hash(&tx, &id)?;
            let old = current.iter().find(|p| p.id == id);
            let collision = current
                .iter()
                .find(|p| p.id != id && p.name.to_lowercase() == name.to_lowercase());
            draft.profile.id = id.clone();
            draft.profile.source_app = Some(source.into());
            let mut problems = resolve(&mut draft, &formats, old);
            if collision.is_some() {
                problems.push("profile name already belongs to another owner".into());
            }
            if old.is_some_and(|p| p.managed_by != owner || p.source_app.as_deref() != Some(source))
                || proof != actual
                || old.is_some() != actual.is_some()
            {
                problems.push("local profile was changed or removed".into());
            }
            let status = if !problems.is_empty() {
                ready = false;
                "blocked"
            } else if let Some(row) = old {
                if digest(&row.profile)? == digest(&draft.profile)? {
                    "unchanged"
                } else {
                    "update"
                }
            } else {
                "create"
            };
            changes.push(
                json!({"id":id,"name":name,"status":status,"problems":problems,
                "before":old.or(collision).map(|p|&p.profile),"after":draft.profile}),
            );
            if matches!(status, "create" | "update") {
                writes.push((
                    receipt,
                    CanonicalQualityProfileRow {
                        id,
                        name,
                        kind,
                        source_app: Some(source.into()),
                        profile: draft.profile,
                        trash_id: None,
                        score_set: None,
                        managed_by: owner.clone(),
                        updated_at: Utc::now(),
                    },
                ));
            }
        }
        let changes_binding = moves_bindings(&tx, kind, &current, &writes)?;
        ready &= !changes_binding;
        let computed_content_digest = if content_digest.trim().is_empty() {
            input.clone()
        } else {
            content_digest.clone()
        };
        let computed_preview_revision = if local_preview_revision.trim().is_empty() {
            digest(&(
                "bundle-preview-v1",
                source,
                &instance,
                &before,
                &computed_content_digest,
            ))?
        } else {
            local_preview_revision.clone()
        };
        let plan_id = digest(&(
            "policy-bundle-v1",
            input,
            before.clone(),
            &changes,
            changes_binding,
        ))?;
        let scope_key = format!("bundle:{source}:{}:{}", kind.as_str(), instance);
        let review_id = if dry_run {
            let new_review_id = next_policy_review_id();
            if table_exists(&tx, "policy_sync_pins")? {
                let pin = json!({
                    "scope_key": scope_key,
                    "source": source,
                    "kind": kind.as_str(),
                    "upstream_revision": revision,
                    "content_digest": computed_content_digest,
                    "local_preview_revision": computed_preview_revision,
                    "snapshot_json": {
                        "review_id": new_review_id,
                        "plan_id": plan_id,
                        "base_kind_rev": before,
                        "source": source,
                        "instance": instance,
                        "revision": revision,
                        "target_tags": target_tags,
                        "unrepresentable_fields": unrepresentable_fields,
                        "profiles": changes,
                    }
                });
                Database::upsert_policy_sync_pin_tx(&tx, &pin)?;
                tx.commit().map_err(db_error)?;
            }
            new_review_id
        } else {
            if !ready || expected.as_deref() != Some(plan_id.as_str()) {
                return Err(MonarrError::Policy(
                    "blocked or stale policy plan, preview again".into(),
                ));
            }
            if let Some(ref expected_prev) = expected_preview_revision {
                if expected_prev != &computed_preview_revision {
                    return Err(MonarrError::Policy(
                        "stale local preview revision, preview again".into(),
                    ));
                }
            }
            if let Some(ref expected_dig) = expected_content_digest {
                if expected_dig != &computed_content_digest {
                    return Err(MonarrError::Policy(
                        "upstream policy content changed since preview; preview again".into(),
                    ));
                }
            }
            if let Some(ref exp_rev_id) = expected_review_id {
                if !is_hex64(exp_rev_id) {
                    return Err(MonarrError::Policy(
                        "invalid review_id token; preview again".into(),
                    ));
                }
            }
            let active_review_id = if table_exists(&tx, "policy_sync_pins")? {
                let existing_pin = Database::get_policy_sync_pin_conn(&tx, &scope_key)?
                    .ok_or_else(|| {
                        MonarrError::Policy(
                            "missing unapplied policy preview pin; preview again".into(),
                        )
                    })?;
                if !existing_pin["applied_revision"].is_null() {
                    return Err(MonarrError::Policy(
                        "policy preview already applied or stale; preview again".into(),
                    ));
                }
                let matches_pin = existing_pin["content_digest"].as_str()
                    == Some(computed_content_digest.as_str())
                    && existing_pin["local_preview_revision"].as_str()
                        == Some(computed_preview_revision.as_str())
                    && existing_pin["snapshot_json"]["plan_id"].as_str() == Some(plan_id.as_str())
                    && existing_pin["snapshot_json"]["base_kind_rev"].as_str()
                        == Some(before.as_str());
                if !matches_pin {
                    return Err(MonarrError::Policy(
                        "policy preview was replaced or stale; preview again".into(),
                    ));
                }
                let stored_rev_id = existing_pin["snapshot_json"]["review_id"]
                    .as_str()
                    .filter(|s| is_hex64(s))
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        MonarrError::Policy(
                            "policy preview missing review_id; preview again".into(),
                        )
                    })?;
                if let Some(ref exp_rev_id) = expected_review_id {
                    if exp_rev_id != &stored_rev_id {
                        return Err(MonarrError::Policy(
                            "policy preview was replaced or stale; preview again".into(),
                        ));
                    }
                }
                stored_rev_id
            } else {
                expected_review_id
                    .clone()
                    .unwrap_or_else(next_policy_review_id)
            };
            record_prior_revision_snapshot_conn(&tx, &scope_key, kind, source, &before, &revision)?;
            for cf in &custom_formats {
                exec_upsert_custom_format(&tx, cf)?;
            }
            for dp in &delay_profiles {
                Database::upsert_delay_profile_tx(&tx, dp)?;
            }
            for rp in &release_profiles {
                Database::upsert_release_profile_tx(&tx, rp)?;
            }
            for (receipt, row) in &writes {
                exec_upsert_quality_profile(&tx, row)?;
                let proof = profile_hash(&tx, &row.id)?
                    .ok_or_else(|| db_error("missing imported profile"))?;
                store(&tx, receipt, &proof)?;
                store(
                    &tx,
                    &format!("policy.bundle.v1.{}", row.id),
                    &json!({
                        "kind": kind.as_str(),
                        "source": source,
                        "revision": revision,
                        "content_digest": computed_content_digest,
                        "local_preview_revision": computed_preview_revision,
                        "review_id": active_review_id,
                        "target_tags": target_tags,
                        "plan_id": plan_id
                    })
                    .to_string(),
                )?;
            }
            if table_exists(&tx, "policy_sync_pins")? {
                let now_rfc = Utc::now().to_rfc3339();
                let pin = json!({
                    "scope_key": scope_key,
                    "source": source,
                    "kind": kind.as_str(),
                    "upstream_revision": revision,
                    "content_digest": computed_content_digest,
                    "local_preview_revision": computed_preview_revision,
                    "snapshot_json": {
                        "review_id": active_review_id,
                        "plan_id": plan_id,
                        "base_kind_rev": before,
                        "source": source,
                        "instance": instance,
                        "revision": revision,
                        "target_tags": target_tags,
                        "unrepresentable_fields": unrepresentable_fields,
                        "profiles": changes,
                    },
                    "applied_revision": revision,
                    "applied_digest": computed_content_digest,
                    "applied_at": now_rfc,
                });
                Database::upsert_policy_sync_pin_tx(&tx, &pin)?;
            }
            tx.commit().map_err(db_error)?;
            active_review_id
        };
        Ok(json!({
            "source": source,
            "revision": revision,
            "kind": kind.as_str(),
            "plan_id": plan_id,
            "review_id": review_id,
            "content_digest": computed_content_digest,
            "local_preview_revision": computed_preview_revision,
            "target_tags": target_tags,
            "unrepresentable_fields": unrepresentable_fields,
            "dry_run": dry_run,
            "ready": ready,
            "blocked_reasons": blocked_user_cf,
            "would_reassign_profile": changes_binding,
            "applied": if dry_run { 0 } else { writes.len() },
            "profiles": changes
        }))
    }
}
