//! Reorder only the slots owned by the caller's waiting, unbound uploads.
//! Other categories, active transfers and catalog jobs keep their positions.
use super::super::JobRecord;
use super::{order, permitted, visible, UsenetEngine, UsenetQueueLookup, MAX_NATIVE_JOBS};
use monarr_core::{Result, UsenetQueueMove, UsenetSabDestination, UsenetSabSort};
use monarr_db::{Database, UsenetQueueIdentity};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod sab_tests;
mod sort;
#[cfg(test)]
mod tests;

pub(super) async fn apply(
    engine: &UsenetEngine,
    db: &Database,
    categories: &[String],
    ids: Vec<i32>,
    movement: UsenetQueueMove,
) -> Result<bool> {
    if ids.is_empty() || ids.len() > 256 || movement == UsenetQueueMove::Reorder {
        return Ok(false);
    }
    let count = ids.len();
    let mut wanted: BTreeSet<_> = ids.into_iter().collect();
    if wanted.len() != count || wanted.first().is_some_and(|id| *id <= 0) {
        return Ok(false);
    }
    let mut jobs = engine.inner.jobs.write().await;
    let Some(mut owners) =
        bulk_owners(db, &jobs, categories, JobRecord::queue_schedule_editable).await?
    else {
        return Ok(false);
    };
    owners.sort_unstable_by_key(|q| jobs[&q.info_hash].queue_position());
    let selected: Vec<_> = owners.iter().map(|q| wanted.remove(&q.id)).collect();
    if !wanted.is_empty() {
        return Ok(false);
    }

    // Offsets count eligible groups only. A reversed ID list must never
    // reverse the selected jobs relative to one another.
    let indices = (0..owners.len()).collect::<Vec<_>>();
    let permutation = order::shifted(&indices, &selected, &[], movement);
    commit(engine, db, &mut jobs, owners, permutation, None).await
}

async fn bulk_owners(
    db: &Database,
    jobs: &BTreeMap<String, JobRecord>,
    categories: &[String],
    eligible: fn(&JobRecord) -> bool,
) -> Result<Option<Vec<UsenetQueueIdentity>>> {
    let hashes: Vec<_> = jobs
        .values()
        .filter(|r| {
            permitted(r.info.category.as_deref().unwrap_or_default(), categories) && eligible(r)
        })
        .take(MAX_NATIVE_JOBS + 1)
        .map(|r| r.info.info_hash.clone())
        .collect();
    if hashes.len() > MAX_NATIVE_JOBS {
        return Ok(None);
    }
    let owners = db
        .native_queue_identities(UsenetQueueLookup::UnboundHashes(hashes))
        .await?;
    if owners.iter().any(|owner| {
        jobs.get(&owner.info_hash)
            .is_none_or(|r| !visible(&r.info, owner, categories))
    }) {
        return Ok(None);
    }
    Ok(Some(owners))
}

pub(super) async fn sort_sab(
    engine: &UsenetEngine,
    db: &Database,
    categories: &[String],
    field: UsenetSabSort,
    descending: bool,
) -> Result<bool> {
    let mut jobs = engine.inner.jobs.write().await;
    let Some(mut owners) =
        bulk_owners(db, &jobs, categories, JobRecord::sab_schedule_editable).await?
    else {
        return Ok(false);
    };
    if owners.is_empty() {
        return Ok(true);
    }
    owners.sort_unstable_by_key(|q| jobs[&q.info_hash].sab_position());
    let permutation = sort::permutation(&owners, &jobs, field, descending);
    commit(engine, db, &mut jobs, owners, permutation, None).await
}

pub(super) enum SabEdit {
    Switch(UsenetSabDestination),
    Priority(i32),
}

pub(super) async fn schedule_sab(
    engine: &UsenetEngine,
    db: &Database,
    categories: &[String],
    id: i32,
    edit: SabEdit,
) -> Result<Option<(i32, i32)>> {
    let mut jobs = engine.inner.jobs.write().await;
    // Numeric destinations refer to the complete, unfiltered queue visible
    // to this key. Protected rows still occupy their displayed positions.
    let mut queue = Vec::new();
    for rec in jobs.values() {
        if rec.consumer.is_none()
            && rec.history_hidden_at.is_none()
            && permitted(rec.info.category.as_deref().unwrap_or_default(), categories)
            && !super::status(&rec.info)?.0
        {
            if queue.len() == MAX_NATIVE_JOBS {
                return Ok(None);
            }
            queue.push(rec);
        }
    }
    queue.sort_unstable_by_key(|rec| rec.sab_position());
    let hashes = queue
        .iter()
        .filter(|rec| rec.sab_schedule_editable())
        .map(|rec| rec.info.info_hash.clone())
        .collect();
    let mut owners = db
        .native_queue_identities(UsenetQueueLookup::UnboundHashes(hashes))
        .await?
        .into_iter()
        .map(|q| (q.info_hash.clone(), q))
        .collect::<BTreeMap<_, _>>();
    let owner_at = |index: usize| owners.get(&queue.get(index)?.info.info_hash);
    let find =
        |wanted: i32| (0..queue.len()).find(|&i| owner_at(i).is_some_and(|q| q.id == wanted));
    let Some(source) = find(id) else {
        return Ok(None);
    };
    let old = queue[source].schedule.priority;
    let (dest, priority, target) = match edit {
        SabEdit::Switch(to) => {
            let Some(dest) = (match to {
                UsenetSabDestination::Id(other) => find(other),
                UsenetSabDestination::Index(i) => Some(i),
            }) else {
                return Ok(None);
            };
            if dest == source || owner_at(dest).is_none() {
                return Ok(None);
            }
            (dest, queue[dest].schedule.priority, Some(dest))
        }
        SabEdit::Priority(priority @ -1..=2) => {
            // An explicit change joins the tail of its class, except Force
            // which goes to the head. A replay preserves manual ordering.
            let dest = if old == priority {
                source
            } else {
                queue
                    .iter()
                    .enumerate()
                    .filter(|(i, rec)| {
                        *i != source
                            && (rec.schedule.priority > priority
                                || (priority != 2 && rec.schedule.priority == priority))
                    })
                    .count()
            };
            (dest, priority, None)
        }
        SabEdit::Priority(_) => return Ok(None),
    };

    // Ranking moves the source into a priority band. Its old slot may fall
    // anywhere in that band. Shift the smallest interval needed to place it
    // exactly at the requested position, leaving all other slots untouched.
    let mut band = Vec::new();
    let mut higher = 0;
    for (i, rec) in queue.iter().enumerate() {
        if i == source || rec.schedule.priority == priority {
            band.push(i)
        } else if rec.schedule.priority > priority {
            higher += 1
        }
    }
    band.sort_unstable_by_key(|&i| queue[i].queue_position());
    let start = band
        .iter()
        .position(|&i| i == source)
        .expect("source included");
    let Some(end) = dest.checked_sub(higher).filter(|&n| n < band.len()) else {
        return Ok(None);
    };
    let first = start.min(end);
    let mut touched = band[first..=start.max(end)].to_vec();
    let mut permutation = (0..touched.len()).collect::<Vec<_>>();
    let moved = permutation.remove(start - first);
    permutation.insert(end - first, moved);
    // Even a target whose slot is unchanged must still belong to the caller.
    if let Some(target) = target.filter(|i| !touched.contains(i)) {
        permutation.push(touched.len());
        touched.push(target);
    }
    let mut rows = Vec::with_capacity(touched.len());
    for index in touched {
        let info = &queue[index].info;
        let Some(owner) = owners
            .remove(&info.info_hash)
            .filter(|o| visible(info, o, categories))
        else {
            return Ok(None);
        };
        rows.push(owner);
    }
    // A same-rank move still depends on the persisted source rank. The
    // database validates a no-op without rewriting its checkpoint.
    let rank = Some((id, old, priority));
    let ok = commit(engine, db, &mut jobs, rows, permutation, rank).await?;
    Ok(ok.then_some((dest as i32, priority)))
}

async fn commit(
    engine: &UsenetEngine,
    db: &Database,
    jobs: &mut BTreeMap<String, JobRecord>,
    owners: Vec<UsenetQueueIdentity>,
    permutation: Vec<usize>,
    priority: Option<(i32, i32, i32)>,
) -> Result<bool> {
    let mut keys = Vec::with_capacity(owners.len());
    let rows = owners
        .into_iter()
        .map(|owner| {
            let rec = &jobs[&owner.info_hash];
            keys.push((owner.id, owner.info_hash.clone()));
            (owner, rec.group_slot.clone(), rec.initial_slot())
        })
        .collect();
    let Some(slots) = db
        .save_usenet_group_schedule(rows, permutation, priority)
        .await?
    else {
        return Ok(false);
    };
    for ((id, hash), slot) in keys.into_iter().zip(slots) {
        let rec = jobs.get_mut(&hash).expect("locked group");
        rec.group_slot = slot;
        if let Some((_, _, new)) = priority.filter(|p| p.0 == id) {
            rec.schedule.priority = new;
        }
    }
    engine.inner.wake.notify_one();
    Ok(true)
}

#[cfg(all(test, unix))]
mod regression_tests {
    use crate::{tests::make_nzb, UsenetEngine};
    use monarr_core::{
        config::{
            NzbgetExportConfig, UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Sabnzbd,
            WebConfig,
        },
        UsenetQueueCommand as Cmd,
        UsenetSabDestination::{Id, Index},
        UsenetSabSort,
    };
    use monarr_db::Database;
    use serde_json::{json, Value};
    use std::{os::unix::fs::PermissionsExt, sync::Arc};
    use tempfile::tempdir;
    use tokio::sync::RwLock;

    fn sab_id(reply: &Value) -> i32 {
        assert_eq!(reply["status"], true);
        reply["nzo_ids"][0]
            .as_str()
            .unwrap()
            .strip_prefix("SABnzbd_nzo_")
            .unwrap()
            .parse()
            .unwrap()
    }

    #[tokio::test]
    async fn usenet_group_order_sab_excludes_old_consumer_tickets_after_export_removal() {
        let root = tempdir().unwrap();
        let canonical = root.path().canonicalize().unwrap();
        let export_dir = canonical.join("export");
        std::fs::create_dir(&export_dir).unwrap();
        std::fs::set_permissions(&export_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let export_scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("fixture".into()),
            categories: vec!["tv".into()],
            verified_handoff: false,
            nzbget_export: None,
            sabnzbd_export: Some(NzbgetExportConfig {
                directory: export_dir,
                client_root: "/imports".into(),
            }),
        };
        let web = Arc::new(RwLock::new(WebConfig {
            usenet_compat: export_scope.clone(),
            ..Default::default()
        }));
        let cfg = UsenetConfig {
            download_dir: canonical.join("downloads"),
            ..Default::default()
        };
        let engine =
            UsenetEngine::new_with_db(cfg, Database::open(&canonical.join("test.sqlite")).unwrap())
                .with_consumer_scope(Arc::downgrade(&web));

        let old_reply = engine
            .queue_command(
                Sabnzbd,
                Cmd::AppendSab {
                    bytes: make_nzb("old-consumer", &[(1, 10, "old@test")]),
                    category: "tv".into(),
                    paused: true,
                    priority: 1,
                },
                &export_scope,
            )
            .await
            .unwrap();
        let old_id = sab_id(&old_reply);

        let local_scope = UsenetCompatConfig {
            sabnzbd_export: None,
            ..export_scope
        };
        let a = sab_id(
            &engine
                .queue_command(
                    Sabnzbd,
                    Cmd::AppendSab {
                        bytes: make_nzb("local-a", &[(1, 20, "a@test")]),
                        category: "tv".into(),
                        paused: true,
                        priority: 0,
                    },
                    &local_scope,
                )
                .await
                .unwrap(),
        );
        let b = sab_id(
            &engine
                .queue_command(
                    Sabnzbd,
                    Cmd::AppendSab {
                        bytes: make_nzb("local-b", &[(1, 12, "b@test")]),
                        category: "tv".into(),
                        paused: true,
                        priority: 0,
                    },
                    &local_scope,
                )
                .await
                .unwrap(),
        );

        let switch = engine
            .queue_command(
                Sabnzbd,
                Cmd::SabSwitch {
                    id: b,
                    destination: Index(0),
                },
                &local_scope,
            )
            .await
            .unwrap();
        assert_eq!(switch, json!({"result":{"position":0,"priority":0}}));

        let rank = engine
            .queue_command(
                Sabnzbd,
                Cmd::SabPriority { id: a, priority: 1 },
                &local_scope,
            )
            .await
            .unwrap();
        assert_eq!(rank, json!({"position":0}));

        let rejected = engine
            .queue_command(
                Sabnzbd,
                Cmd::SabSwitch {
                    id: b,
                    destination: Id(old_id),
                },
                &local_scope,
            )
            .await
            .unwrap();
        assert_eq!(rejected, json!({"result":{"position":-1,"priority":0}}));

        let sorted = engine
            .queue_command(
                Sabnzbd,
                Cmd::SabSort {
                    field: UsenetSabSort::Size,
                    descending: false,
                },
                &local_scope,
            )
            .await
            .unwrap();
        assert_eq!(sorted, json!({"status":true}));

        let list = engine
            .queue_command(
                Sabnzbd,
                Cmd::List {
                    history: false,
                    start: 0,
                    limit: 20,
                    filters: Default::default(),
                },
                &local_scope,
            )
            .await
            .unwrap();
        let slots = list["queue"]["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0]["nzo_id"], format!("SABnzbd_nzo_{a}"));
        assert_eq!(slots[1]["nzo_id"], format!("SABnzbd_nzo_{b}"));
    }
}
