//! Consumer-owned NZBGet jobs. The only wire path is a configured mount
//! alias plus a random leaf. A supplied name is display metadata only.
use super::{consumer_export, handoff, EngineInner, JobRecord, TransferFile};
use monarr_core::{
    config::{NzbgetExportConfig, UsenetCompatConfig, WebConfig},
    valid_nzbget_consumer, MonarrError, Result, TransferState,
};
use monarr_db::{UsenetQueueIdentity, UsenetQueueLookup};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Weak};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

pub(super) type LiveScope = Weak<RwLock<WebConfig>>;

// Calendar version of Monarr's consumer interface. Numeric discovery clients
// parse the leading component. Never advertise another implementation's build.
pub(super) const VERSION: &str = concat!("2026.12-Monarr-", env!("CARGO_PKG_VERSION"));

fn denied() -> MonarrError {
    MonarrError::Policy("Usenet consumer export unavailable".into())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ticket {
    pub(super) drone: String,
    title: String,
    route: String,
    // Replay compares the original request even after a local reschedule.
    #[serde(default, skip_serializing_if = "normal_priority")]
    pub(super) initial_priority: i32,
    #[serde(default, skip_serializing_if = "not_sab")]
    sab: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ordinary: bool,
    published: Option<Published>,
}

fn normal_priority(priority: &i32) -> bool {
    *priority == 0
}

fn not_sab(sab: &bool) -> bool {
    !*sab
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Published {
    leaf: String,
    proof: consumer_export::Receipt,
    parity_checked: bool,
    unpacked: bool,
}

fn route(export: &NzbgetExportConfig) -> String {
    let mut hash = Sha256::new();
    hash.update(export.directory.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(export.client_root.as_bytes());
    hex::encode(hash.finalize())
}

/// A local configuration check only. Never send these details in an RPC reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NzbgetExportStatus {
    Disabled,
    QueueKeyRequired,
    WriteRequired,
    HandoffConflict,
    InvalidClientRoot,
    NoNamedCategory,
    StorageUnavailable,
    DirectoryUnavailable,
    CheckPending,
    Ready,
}

fn configured(
    web: &WebConfig,
) -> std::result::Result<(bool, &NzbgetExportConfig), NzbgetExportStatus> {
    use NzbgetExportStatus::*;
    let cfg = &web.usenet_compat;
    if cfg.nzbget_export.is_none() && cfg.sabnzbd_export.is_none() {
        return Err(Disabled);
    }
    if !cfg.enabled {
        return Err(Disabled);
    }
    if web.usenet_queue_key().is_none() {
        return Err(QueueKeyRequired);
    }
    if !cfg.writable {
        return Err(WriteRequired);
    }
    if cfg.verified_handoff || (cfg.nzbget_export.is_some() && cfg.sabnzbd_export.is_some()) {
        return Err(HandoffConflict);
    }
    let (sab, export) = match (cfg.nzbget_export.as_ref(), cfg.sabnzbd_export.as_ref()) {
        (Some(export), None) => (false, export),
        (None, Some(export)) => (true, export),
        _ => return Err(HandoffConflict),
    };
    let alias = &export.client_root;
    if !alias.starts_with('/')
        || alias.len() > 1024
        || alias[1..].split('/').any(|p| {
            p.is_empty()
                || p.starts_with('.')
                || p.len() > 255
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
    {
        return Err(InvalidClientRoot);
    }
    Ok((sab, export))
}

fn has_named_category(cfg: &UsenetCompatConfig) -> bool {
    cfg.categories
        .iter()
        .any(|c| !c.is_empty() && super::compat::valid_category(c))
}

fn check_directory(inner: &EngineInner, export: &NzbgetExportConfig) -> Result<()> {
    consumer_export::validate_root(
        &export.directory,
        &inner.cfg.download_dir,
        inner.cfg.processing.worker_dir.as_deref(),
    )?;
    if let Some(watch) = inner.cfg.watch_dir.as_deref() {
        consumer_export::validate_root(&export.directory, watch, None)?;
    }
    Ok(())
}

fn scope(inner: &EngineInner, web: &WebConfig) -> Result<(bool, NzbgetExportConfig)> {
    let (sab, export) = configured(web).map_err(|_| denied())?;
    if !has_named_category(&web.usenet_compat) {
        return Err(denied());
    }
    check_directory(inner, export).map_err(|_| denied())?;
    Ok((sab, export.clone()))
}

pub(super) async fn status(
    inner: &std::sync::Arc<EngineInner>,
    persistent: bool,
) -> Option<NzbgetExportStatus> {
    use NzbgetExportStatus::*;
    let live = inner.consumer_scope.get()?.upgrade()?;
    let export = {
        let web = live.read().await;
        if web.usenet_compat.nzbget_export.is_none() && web.usenet_compat.sabnzbd_export.is_none() {
            return None;
        }
        let (_, export) = match configured(&web) {
            Ok(export) => export,
            Err(problem) => return Some(problem),
        };
        if !has_named_category(&web.usenet_compat) {
            return Some(NoNamedCategory);
        }
        export.clone()
    };
    if !persistent {
        return Some(StorageUnavailable);
    }
    // A stalled mount must not stall every status request or accumulate
    // blocking tasks. Keep the permit until the filesystem call exits.
    static PROBE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = PROBE.try_acquire() else {
        return Some(CheckPending);
    };
    let inner = inner.clone();
    let check = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        check_directory(&inner, &export).is_ok()
    });
    Some(
        match tokio::time::timeout(std::time::Duration::from_millis(250), check).await {
            Ok(Ok(true)) => Ready,
            Ok(_) => DirectoryUnavailable,
            Err(_) => CheckPending,
        },
    )
}

pub(super) async fn current(
    inner: &EngineInner,
    cfg: &UsenetCompatConfig,
) -> Result<NzbgetExportConfig> {
    let live = inner
        .consumer_scope
        .get()
        .and_then(Weak::upgrade)
        .ok_or_else(denied)?;
    let web = live.read().await;
    if &web.usenet_compat != cfg {
        return Err(denied());
    }
    let (_, export) = scope(inner, &web)?;
    Ok(export)
}

pub(super) fn same_owner(a: Option<&Ticket>, b: Option<&Ticket>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.sab == b.sab
                && a.ordinary == b.ordinary
                && a.drone == b.drone
                && a.title == b.title
                && a.route == b.route
                && a.initial_priority == b.initial_priority
        }
        (None, None) => true,
        _ => false,
    }
}

pub(super) fn protocol_matches(rec: &JobRecord, sab: bool) -> bool {
    rec.consumer
        .as_ref()
        .is_some_and(|ticket| !(ticket.sab && ticket.ordinary) && ticket.sab == sab)
}

impl Ticket {
    pub(super) fn new(
        export: &NzbgetExportConfig,
        title: String,
        drone: String,
        category: &str,
        initial_priority: i32,
    ) -> Result<Self> {
        if !(-100..=100).contains(&initial_priority)
            || !valid_nzbget_consumer(&title, &drone, category)
        {
            return Err(denied());
        }
        Ok(Self {
            drone,
            title,
            route: route(export),
            initial_priority,
            sab: false,
            ordinary: false,
            published: None,
        })
    }

    pub(super) fn new_sab(
        export: &NzbgetExportConfig,
        bytes: &[u8],
        category: &str,
        priority: i32,
    ) -> Result<Self> {
        if !(-1..=2).contains(&priority)
            || category.is_empty()
            || !super::compat::valid_category(category)
        {
            return Err(denied());
        }
        let mut hash = Sha256::new();
        hash.update(b"monarr-sab-consumer\0");
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
        hash.update([0]);
        hash.update(category.as_bytes());
        hash.update([0]);
        hash.update(priority.to_le_bytes());
        let drone = hex::encode(&hash.finalize()[..16]);
        let title = format!("monarr_sab_{}", &drone[..16]);
        if !valid_nzbget_consumer(&title, &drone, category) {
            return Err(denied());
        }
        Ok(Self {
            drone,
            title,
            route: route(export),
            initial_priority: priority,
            sab: true,
            ordinary: false,
            published: None,
        })
    }

    pub(super) fn new_ordinary(
        export: &NzbgetExportConfig,
        bytes: &[u8],
        category: &str,
        policy: &monarr_core::UsenetDuplicatePolicy,
    ) -> Result<Self> {
        let initial_priority = policy.initial_priority.map_or(0, std::num::NonZeroI32::get);
        if category.is_empty()
            || !super::compat::valid_category(category)
            || !policy.valid()
            || !(-100..=100).contains(&initial_priority)
        {
            return Err(denied());
        }
        let mut hash = Sha256::new();
        hash.update(b"monarr-nzbget-ordinary-consumer\0");
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
        hash.update([0]);
        hash.update((category.len() as u64).to_le_bytes());
        hash.update(category.as_bytes());
        hash.update([0]);
        hash.update((policy.name.len() as u64).to_le_bytes());
        hash.update(policy.name.as_bytes());
        hash.update([0]);
        hash.update((policy.key.len() as u64).to_le_bytes());
        hash.update(policy.key.as_bytes());
        hash.update([0]);
        hash.update(policy.score.to_le_bytes());
        hash.update([match policy.mode {
            monarr_core::UsenetDuplicateMode::Score => 0,
            monarr_core::UsenetDuplicateMode::All => 1,
            monarr_core::UsenetDuplicateMode::Force => 2,
        }]);
        hash.update(initial_priority.to_le_bytes());
        hash.update([u8::from(policy.initial_top)]);
        let drone = hex::encode(&hash.finalize()[..16]);
        let title = policy.name.clone();
        if !valid_nzbget_consumer(&title, &drone, category) {
            return Err(denied());
        }
        Ok(Self {
            drone,
            title,
            route: route(export),
            initial_priority,
            sab: false,
            ordinary: true,
            published: None,
        })
    }

    pub(super) fn is_ordinary(&self) -> bool {
        self.ordinary && !self.sab
    }

    pub(super) fn ordinary_route(&self) -> Option<&str> {
        (self.is_ordinary() && valid_route(&self.route)).then_some(self.route.as_str())
    }

    pub(super) fn discard_uncommitted(&mut self) {
        self.published = None;
    }

    pub(super) fn marker(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(if self.sab {
            b"monarr-sab-drone\0".as_slice()
        } else if self.ordinary {
            b"monarr-nzbget-ordinary-drone\0".as_slice()
        } else {
            b"monarr-nzbget-drone\0".as_slice()
        });
        hash.update(self.drone.as_bytes());
        hex::encode(&hash.finalize()[..16])
    }

    fn matches(&self, export: &NzbgetExportConfig, rec: &JobRecord) -> bool {
        !(rec.verified_handoff || (self.sab && self.ordinary))
            && valid_route(&self.route)
            && self.route == route(export)
            && if self.sab {
                (-1..=2).contains(&self.initial_priority)
            } else {
                (-100..=100).contains(&self.initial_priority)
            }
            && if self.ordinary {
                rec.duplicate.as_ref().is_some_and(|policy| {
                    policy.valid()
                        && policy.name == self.title
                        && policy.initial_priority.map_or(0, std::num::NonZeroI32::get)
                            == self.initial_priority
                })
            } else {
                rec.duplicate.is_none()
            }
            && valid_nzbget_consumer(
                &self.title,
                &self.drone,
                rec.info.category.as_deref().unwrap_or_default(),
            )
            && self
                .published
                .as_ref()
                .is_none_or(|p| consumer_export::valid_leaf(&p.leaf))
    }
}

fn valid_route(route: &str) -> bool {
    route.len() == 64
        && route
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn eligible(rec: &JobRecord, export: &NzbgetExportConfig) -> bool {
    rec.consumer.as_ref().is_some_and(|ticket| {
        ticket.matches(export, rec)
            && (rec.info.state != TransferState::Completed
                || (ticket.published.is_some()
                    && rec.info.client_state.as_deref() == Some("verified")))
    })
}

pub(super) fn project(
    row: &mut Value,
    rec: &JobRecord,
    identity: &UsenetQueueIdentity,
    export: &NzbgetExportConfig,
    history: bool,
) -> Result<()> {
    let ticket = rec.consumer.as_ref().ok_or_else(denied)?;
    if ticket.sab || !eligible(rec, export) || identity.marker != ticket.marker() {
        return Err(denied());
    }
    project_row(row, ticket, rec, export, history);
    Ok(())
}

fn project_row(
    row: &mut Value,
    ticket: &Ticket,
    rec: &JobRecord,
    export: &NzbgetExportConfig,
    history: bool,
) {
    row["Parameters"] = if ticket.ordinary {
        json!([])
    } else {
        json!([{"Name":"drone","Value":ticket.drone}])
    };
    row["NZBName"] = json!(ticket.title);
    if history {
        row["Name"] = json!(ticket.title);
        row["ScriptStatus"] = json!("NONE");
        let delivery = ticket
            .published
            .as_ref()
            .filter(|_| rec.info.state == TransferState::Completed);
        row["ParStatus"] = json!(if delivery.is_some_and(|d| d.parity_checked) {
            "SUCCESS"
        } else {
            "NONE"
        });
        row["UnpackStatus"] = json!(if delivery.is_some_and(|d| d.unpacked) {
            "SUCCESS"
        } else {
            "NONE"
        });
        if let Some(published) = delivery {
            row["MoveStatus"] = json!("SUCCESS");
            row["DestDir"] = json!(format!("{}/{}", export.client_root, published.leaf));
        } else {
            row["MoveStatus"] = json!("NONE");
        }
    }
}

pub(super) fn project_sab(
    row: &mut Value,
    rec: &JobRecord,
    identity: &UsenetQueueIdentity,
    export: &NzbgetExportConfig,
    history: bool,
) -> Result<()> {
    let ticket = rec.consumer.as_ref().ok_or_else(denied)?;
    if !ticket.sab || !eligible(rec, export) || identity.marker != ticket.marker() {
        return Err(denied());
    }
    if history {
        row["name"] = json!(ticket.title);
        if let Some(published) = ticket
            .published
            .as_ref()
            .filter(|_| rec.info.state == TransferState::Completed)
        {
            row["storage"] = json!(format!("{}/{}", export.client_root, published.leaf));
        }
    } else {
        row["filename"] = json!(ticket.title);
    }
    Ok(())
}

pub(super) struct Snapshot {
    hash: String,
    generation: u64,
    delivery: Published,
}

pub(super) fn receipt(rec: &JobRecord) -> Option<Snapshot> {
    Some(Snapshot {
        hash: rec.info.id.clone(),
        generation: rec.generation,
        delivery: rec.consumer.as_ref()?.published.clone()?,
    })
}

fn parse_sab_id(nzo_id: &str) -> Option<i64> {
    nzo_id
        .strip_prefix("SABnzbd_nzo_")?
        .parse::<i32>()
        .ok()
        .map(i64::from)
}

fn filter_history_reply(
    sab: bool,
    allowed: &std::collections::BTreeSet<i64>,
    reply: &mut Value,
) -> Result<()> {
    if sab {
        let history = reply
            .get_mut("history")
            .and_then(Value::as_object_mut)
            .ok_or_else(denied)?;
        let slots = history
            .get_mut("slots")
            .and_then(Value::as_array_mut)
            .ok_or_else(denied)?;
        let before = slots.len();
        slots.retain(|row| {
            row.get("storage").is_none()
                || row
                    .get("nzo_id")
                    .and_then(Value::as_str)
                    .and_then(parse_sab_id)
                    .is_some_and(|id| allowed.contains(&id))
        });
        let remaining = slots.len();
        let removed = before.saturating_sub(remaining);
        if removed > 0 {
            if let Some(noofslots) = history.get_mut("noofslots") {
                let count = noofslots
                    .as_u64()
                    .map(|n| n.saturating_sub(removed as u64))
                    .unwrap_or(remaining as u64);
                *noofslots = json!(count);
            }
        }
    } else {
        reply["result"]
            .as_array_mut()
            .ok_or_else(denied)?
            .retain(|row| {
                row.get("DestDir").is_none()
                    || row["NZBID"]
                        .as_i64()
                        .is_some_and(|id| allowed.contains(&id))
            });
    }
    Ok(())
}

// Check the exact exported tree without holding the queue lock or blocking
// a Tokio worker. Bound detached work if a client disconnects while polling.
pub(super) async fn verify_history(
    inner: &EngineInner,
    cfg: &UsenetCompatConfig,
    export: NzbgetExportConfig,
    proofs: BTreeMap<i32, Snapshot>,
    mut reply: Value,
) -> Result<Value> {
    if proofs.is_empty() {
        return Ok(reply);
    }
    let sab = cfg.sabnzbd_export.is_some();
    static CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let permit = CHECKS.try_acquire().map_err(|_| denied())?;
    let proofs = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut checked = proofs;
        checked.retain(|_, p| {
            p.delivery
                .proof
                .matches(&export.directory, &p.delivery.leaf)
        });
        checked
    })
    .await
    .map_err(|_| denied())?;
    // A remove, re-add or new local binding may have raced the disk scan.
    let jobs = inner.jobs.read().await;
    let db = inner.db.read().await.clone().ok_or_else(denied)?;
    let hashes = proofs.values().map(|p| p.hash.clone()).collect();
    let identities = db
        .native_queue_identities(UsenetQueueLookup::UnboundHashes(hashes))
        .await?;
    let export = current(inner, cfg).await?;
    let mut allowed = std::collections::BTreeSet::new();
    for identity in identities {
        let Some(p) = proofs.get(&identity.id) else {
            continue;
        };
        let Some(rec) = jobs.get(&p.hash) else {
            continue;
        };
        if rec.generation == p.generation
            && rec.info.state == TransferState::Completed
            && super::compat::visible(&rec.info, &identity, &cfg.categories)
            && eligible(rec, &export)
            && rec.consumer.as_ref().is_some_and(|ticket| {
                ticket.sab == sab
                    && ticket.marker() == identity.marker
                    && ticket
                        .published
                        .as_ref()
                        .is_some_and(|d| d.leaf == p.delivery.leaf)
            })
        {
            allowed.insert(i64::from(identity.id));
        }
    }
    filter_history_reply(sab, &allowed, &mut reply)?;
    Ok(reply)
}

pub(super) async fn stage(
    inner: &EngineInner,
    id: &str,
    files: &[TransferFile],
    cancel: &CancellationToken,
) -> Result<Option<consumer_export::Staged>> {
    let (export, raw, manifest) = {
        let jobs = inner.jobs.read().await;
        let rec = jobs.get(id).ok_or_else(denied)?;
        let Some(ticket) = &rec.consumer else {
            return Ok(None);
        };
        let live = inner
            .consumer_scope
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(denied)?;
        let web = live.read().await;
        let (sab, export) = scope(inner, &web)?;
        if ticket.sab != sab
            || !ticket.matches(&export, rec)
            || ticket.published.is_some()
            || rec.info.state != TransferState::Checking
            || !rec
                .info
                .category
                .as_ref()
                .is_some_and(|c| web.usenet_compat.categories.contains(c))
        {
            return Err(denied());
        }
        let manifest = handoff::media_manifest(rec, files)?;
        let limits = &inner.cfg.processing;
        if manifest.files.len() > limits.max_files
            || manifest.files.iter().map(|file| file.size).sum::<u64>() > limits.max_output_bytes
        {
            return Err(denied());
        }
        (export, rec.info.save_path.clone(), manifest)
    };
    consumer_export::stage(&export.directory, &raw, &manifest, cancel)
        .await
        .map(Some)
}

// Called under the jobs write lock. The final grant is held through the
// exclusive rename. No await separates the cancellation check from publication.
pub(super) async fn commit(
    inner: &EngineInner,
    rec: &mut JobRecord,
    staged: consumer_export::Staged,
    module_cancel: &CancellationToken,
) -> Result<()> {
    let db = inner.db.read().await.clone().ok_or_else(denied)?;
    let identity = db
        .native_queue_identities(UsenetQueueLookup::UnboundHashes(vec![rec.info.id.clone()]))
        .await?
        .pop()
        .ok_or_else(denied)?;
    let live = inner
        .consumer_scope
        .get()
        .and_then(Weak::upgrade)
        .ok_or_else(denied)?;
    let web = live.read().await;
    let cfg = &web.usenet_compat;
    let (sab, export) = scope(inner, &web)?;
    let ticket = rec.consumer.as_ref().ok_or_else(denied)?;
    if !super::compat::visible(&rec.info, &identity, &cfg.categories)
        || identity.marker != ticket.marker()
        || ticket.sab != sab
        || !ticket.matches(&export, rec)
        || ticket.published.is_some()
        || rec.info.state != TransferState::Checking
        || rec.job_cancel.is_cancelled()
        || module_cancel.is_cancelled()
    {
        return Err(denied());
    }
    // Allocate the name at the point of publication. A crash before the
    // SQLite checkpoint must never let a retry adopt or replace an orphan.
    let leaf = format!("monarr-{:032x}", rand::random::<u128>());
    let proof = staged.commit(&leaf)?;
    let parity_checked = rec.promotion.as_ref().is_some_and(|p| p.parity_checked);
    let unpacked = rec.promotion.as_ref().is_some_and(|p| p.unpacked);
    let ticket = rec.consumer.as_mut().ok_or_else(denied)?;
    ticket.published = Some(Published {
        leaf,
        proof,
        parity_checked,
        unpacked,
    });
    Ok(())
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_export() -> NzbgetExportConfig {
        NzbgetExportConfig {
            directory: PathBuf::from("/tmp/monarr-export"),
            client_root: "/imports".into(),
        }
    }

    #[test]
    fn sab_ticket_replay_marker_and_backward_compatible_serde() {
        let export = sample_export();
        let nzb = b"<nzb><file subject=\"secret\"/></nzb>";
        assert!(Ticket::new_sab(&export, nzb, "", 0).is_err());
        assert!(Ticket::new_sab(&export, nzb, "*", 0).is_err());
        assert!(Ticket::new_sab(&export, nzb, "tv", 3).is_err());
        assert!(Ticket::new_sab(&export, nzb, "tv", -2).is_err());

        let sab_a = Ticket::new_sab(&export, nzb, "tv", 1).unwrap();
        let sab_replay = Ticket::new_sab(&export, nzb, "tv", 1).unwrap();
        assert!(same_owner(Some(&sab_a), Some(&sab_replay)));
        assert_eq!(sab_a.marker(), sab_replay.marker());
        assert!(sab_a.sab);
        assert!(sab_a.title.starts_with("monarr_sab_"));
        assert!(!sab_a.title.contains("secret"));

        let diff_bytes = Ticket::new_sab(&export, b"<nzb/>", "tv", 1).unwrap();
        let diff_cat = Ticket::new_sab(&export, nzb, "movies", 1).unwrap();
        let diff_prio = Ticket::new_sab(&export, nzb, "tv", 0).unwrap();
        for other in [&diff_bytes, &diff_cat, &diff_prio] {
            assert!(!same_owner(Some(&sab_a), Some(other)));
            assert_ne!(sab_a.marker(), other.marker());
        }

        // Preserve NZBGet marker and omit `sab` field when false; reject protocol switch.
        let nzbget =
            Ticket::new(&export, sab_a.title.clone(), sab_a.drone.clone(), "tv", 1).unwrap();
        assert!(!nzbget.sab);
        assert_ne!(nzbget.marker(), sab_a.marker());
        assert!(!same_owner(Some(&sab_a), Some(&nzbget)));

        let encoded_nzbget = serde_json::to_value(&nzbget).unwrap();
        assert!(encoded_nzbget.get("sab").is_none());
        let decoded_nzbget: Ticket = serde_json::from_value(encoded_nzbget).unwrap();
        assert!(!decoded_nzbget.sab);
        assert!(same_owner(Some(&nzbget), Some(&decoded_nzbget)));

        let encoded_sab = serde_json::to_value(&sab_a).unwrap();
        assert_eq!(encoded_sab.get("sab"), Some(&json!(true)));
        let decoded_sab: Ticket = serde_json::from_value(encoded_sab).unwrap();
        assert!(decoded_sab.sab);
        assert!(same_owner(Some(&sab_a), Some(&decoded_sab)));
    }

    #[test]
    fn configured_supports_either_export_and_fails_closed_on_dual_or_handoff() {
        let export = sample_export();
        let mut web = WebConfig {
            usenet_compat: UsenetCompatConfig {
                enabled: true,
                writable: true,
                api_key: Some("queue-key".into()),
                categories: vec!["tv".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(configured(&web), Err(NzbgetExportStatus::Disabled));

        web.usenet_compat.nzbget_export = Some(export.clone());
        assert_eq!(configured(&web), Ok((false, &export)));

        web.usenet_compat.nzbget_export = None;
        web.usenet_compat.sabnzbd_export = Some(export.clone());
        assert_eq!(configured(&web), Ok((true, &export)));

        web.usenet_compat.nzbget_export = Some(export.clone());
        assert_eq!(configured(&web), Err(NzbgetExportStatus::HandoffConflict));

        web.usenet_compat.nzbget_export = None;
        web.usenet_compat.verified_handoff = true;
        assert_eq!(configured(&web), Err(NzbgetExportStatus::HandoffConflict));
    }

    #[test]
    fn filter_history_reply_removes_tampered_sab_slots_and_repairs_noofslots() {
        let allowed = [10_i64].into_iter().collect();
        let mut reply = json!({
            "history": {
                "noofslots": 5,
                "slots": [
                    { "nzo_id": "SABnzbd_nzo_10", "storage": "/imports/monarr-ok" },
                    { "nzo_id": "SABnzbd_nzo_11", "storage": "/imports/monarr-stale" },
                    { "nzo_id": "bad-id", "storage": "/imports/monarr-bad" },
                    { "nzo_id": "SABnzbd_nzo_12", "status": "Failed" }
                ]
            }
        });
        filter_history_reply(true, &allowed, &mut reply).unwrap();
        assert_eq!(reply["history"]["noofslots"], 3);
        let slots = reply["history"]["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0]["nzo_id"], "SABnzbd_nzo_10");
        assert_eq!(slots[1]["nzo_id"], "SABnzbd_nzo_12");

        let mut nzb_reply = json!({
            "result": [
                { "NZBID": 10, "DestDir": "/imports/monarr-ok" },
                { "NZBID": 11, "DestDir": "/imports/monarr-stale" },
                { "NZBID": 12 }
            ]
        });
        filter_history_reply(false, &allowed, &mut nzb_reply).unwrap();
        let rows = nzb_reply["result"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["NZBID"], 10);
        assert_eq!(rows[1]["NZBID"], 12);
    }

    fn sample_policy(name: &str) -> monarr_core::UsenetDuplicatePolicy {
        monarr_core::UsenetDuplicatePolicy {
            name: name.into(),
            key: "show-s01e01".into(),
            score: 100,
            mode: monarr_core::UsenetDuplicateMode::Score,
            initial_priority: std::num::NonZeroI32::new(50),
            initial_top: true,
        }
    }

    fn sample_job(
        category: Option<&str>,
        duplicate: Option<monarr_core::UsenetDuplicatePolicy>,
        consumer: Option<Ticket>,
    ) -> super::super::JobRecord {
        super::super::JobRecord {
            info: monarr_core::TransferInfo {
                id: "job-1".into(),
                info_hash: "job-1".into(),
                backend: monarr_core::TransferBackendKind::Usenet,
                instance_id: "usenet".into(),
                state: TransferState::Queued,
                category: category.map(str::to_owned),
                ..Default::default()
            },
            duplicate,
            initial_sab_priority: None,
            catalog_binding_id: None,
            backup: None,
            pending_backup: None,
            history_mark: None,
            history_hidden_at: None,
            at_front: false,
            group_slot: None,
            schedule: super::super::scheduler::GroupSchedule::default(),
            space: super::super::scheduler::Space::default(),
            doc: super::super::NzbDocument {
                files: Vec::new(),
                total_bytes: 0,
            },
            completed_segments: std::collections::BTreeSet::new(),
            file_states: Vec::new(),
            file_order: Vec::new(),
            schedule_revision: 0,
            active_articles: std::sync::Arc::from([]),
            generation: 1,
            verified_handoff: false,
            consumer,
            promotion: None,
            completion_hook: None,
            job_cancel: CancellationToken::new(),
            done_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            retry_after: None,
            active: false,
        }
    }

    #[test]
    fn ordinary_ticket_replay_marker_serde_and_domain_separation() {
        let export = sample_export();
        let nzb = b"<nzb><file subject=\"secret\"/></nzb>";
        let policy = sample_policy("Show.S01E01");

        assert!(Ticket::new_ordinary(&export, nzb, "", &policy).is_err());
        assert!(Ticket::new_ordinary(&export, nzb, "*", &policy).is_err());

        let mut bad_name = policy.clone();
        bad_name.name = "monarr_reserved".into();
        assert!(Ticket::new_ordinary(&export, nzb, "tv", &bad_name).is_err());

        let mut bad_prio = policy.clone();
        bad_prio.initial_priority = std::num::NonZeroI32::new(101);
        assert!(Ticket::new_ordinary(&export, nzb, "tv", &bad_prio).is_err());
        bad_prio.initial_priority = std::num::NonZeroI32::new(-101);
        assert!(Ticket::new_ordinary(&export, nzb, "tv", &bad_prio).is_err());

        let ord = Ticket::new_ordinary(&export, nzb, "tv", &policy).unwrap();
        let replay = Ticket::new_ordinary(&export, nzb, "tv", &policy).unwrap();
        assert!(ord.is_ordinary());
        assert!(!ord.sab);
        assert_eq!(ord.title, policy.name);
        assert_eq!(ord.initial_priority, 50);
        assert!(valid_route(&ord.route));
        assert_eq!(ord.ordinary_route(), Some(ord.route.as_str()));
        assert_eq!(ord.drone.len(), 32);
        assert_eq!(ord.marker().len(), 32);
        assert!(same_owner(Some(&ord), Some(&replay)));
        assert_eq!(ord.marker(), replay.marker());
        assert_eq!(ord.drone, replay.drone);

        let mut other_export = export.clone();
        other_export.client_root = "/other-imports".into();
        let foreign = Ticket::new_ordinary(&other_export, nzb, "tv", &policy).unwrap();
        assert_ne!(ord.ordinary_route(), foreign.ordinary_route());
        assert!(!same_owner(Some(&ord), Some(&foreign)));

        let mut diff_score = policy.clone();
        diff_score.score = 200;
        let mut diff_key = policy.clone();
        diff_key.key = "other-key".into();
        let mut diff_mode = policy.clone();
        diff_mode.mode = monarr_core::UsenetDuplicateMode::All;
        let mut diff_top = policy.clone();
        diff_top.initial_top = false;
        for other in [
            Ticket::new_ordinary(&export, b"<nzb/>", "tv", &policy).unwrap(),
            Ticket::new_ordinary(&export, nzb, "movies", &policy).unwrap(),
            Ticket::new_ordinary(&export, nzb, "tv", &diff_score).unwrap(),
            Ticket::new_ordinary(&export, nzb, "tv", &diff_key).unwrap(),
            Ticket::new_ordinary(&export, nzb, "tv", &diff_mode).unwrap(),
            Ticket::new_ordinary(&export, nzb, "tv", &diff_top).unwrap(),
        ] {
            assert!(!same_owner(Some(&ord), Some(&other)));
            assert_ne!(ord.drone, other.drone);
            assert_ne!(ord.marker(), other.marker());
        }

        // Domain separation from legacy drone and SAB tickets.
        let drone = Ticket::new(&export, ord.title.clone(), ord.drone.clone(), "tv", 50).unwrap();
        assert!(!drone.is_ordinary());
        assert_eq!(drone.ordinary_route(), None);
        assert_ne!(drone.marker(), ord.marker());
        assert!(!same_owner(Some(&ord), Some(&drone)));

        let sab = Ticket::new_sab(&export, nzb, "tv", 1).unwrap();
        assert!(!sab.is_ordinary());
        assert_eq!(sab.ordinary_route(), None);
        assert_ne!(sab.drone, ord.drone);
        assert_ne!(sab.marker(), ord.marker());

        // Preserve previous serialized form for drone/sab and round-trip ordinary.
        let encoded_drone = serde_json::to_value(&drone).unwrap();
        assert!(encoded_drone.get("ordinary").is_none());
        assert!(encoded_drone.get("sab").is_none());
        let encoded_sab = serde_json::to_value(&sab).unwrap();
        assert!(encoded_sab.get("ordinary").is_none());
        assert_eq!(encoded_sab.get("sab"), Some(&json!(true)));

        let encoded_ord = serde_json::to_value(&ord).unwrap();
        assert_eq!(encoded_ord.get("ordinary"), Some(&json!(true)));
        assert!(encoded_ord.get("sab").is_none());
        let decoded_ord: Ticket = serde_json::from_value(encoded_ord).unwrap();
        assert!(decoded_ord.is_ordinary());
        assert_eq!(decoded_ord.ordinary_route(), ord.ordinary_route());
        assert_eq!(decoded_ord.marker(), ord.marker());
        assert!(same_owner(Some(&ord), Some(&decoded_ord)));
    }

    #[test]
    fn saved_ticket_validation_rejects_sab_ordinary_and_mismatches() {
        let export = sample_export();
        let nzb = b"<nzb><file subject=\"clip\"/></nzb>";
        let policy = sample_policy("Show.S01E01");
        let ord = Ticket::new_ordinary(&export, nzb, "tv", &policy).unwrap();

        let valid_rec = sample_job(Some("tv"), Some(policy.clone()), Some(ord.clone()));
        assert!(eligible(&valid_rec, &export));
        assert!(protocol_matches(&valid_rec, false));
        assert!(!protocol_matches(&valid_rec, true));

        // Prevent sab + ordinary combination in tampered saved tickets.
        let mut sab_ord = ord.clone();
        sab_ord.sab = true;
        assert!(!sab_ord.is_ordinary());
        assert_eq!(sab_ord.ordinary_route(), None);
        let rec_sab_ord = sample_job(Some("tv"), Some(policy.clone()), Some(sab_ord));
        assert!(!eligible(&rec_sab_ord, &export));
        assert!(!protocol_matches(&rec_sab_ord, false));
        assert!(!protocol_matches(&rec_sab_ord, true));

        // Reject wrong digest, wrong route, bad category, bad priority, and mismatched duplicate.
        let mut bad_drone = ord.clone();
        bad_drone.drone = "A".repeat(32);
        assert!(!eligible(
            &sample_job(Some("tv"), Some(policy.clone()), Some(bad_drone)),
            &export
        ));

        let mut bad_route = ord.clone();
        bad_route.route = "bad-route".into();
        assert_eq!(bad_route.ordinary_route(), None);
        assert!(!eligible(
            &sample_job(Some("tv"), Some(policy.clone()), Some(bad_route)),
            &export
        ));

        assert!(!eligible(
            &sample_job(Some(""), Some(policy.clone()), Some(ord.clone())),
            &export
        ));
        assert!(!eligible(
            &sample_job(Some("*"), Some(policy.clone()), Some(ord.clone())),
            &export
        ));

        let mut bad_prio = ord.clone();
        bad_prio.initial_priority = 101;
        assert!(!eligible(
            &sample_job(Some("tv"), Some(policy.clone()), Some(bad_prio)),
            &export
        ));

        assert!(!eligible(
            &sample_job(Some("tv"), None, Some(ord.clone())),
            &export
        ));

        let mut diff_policy = policy.clone();
        diff_policy.name = "Other.Show".into();
        assert!(!eligible(
            &sample_job(Some("tv"), Some(diff_policy), Some(ord.clone())),
            &export
        ));

        let drone = Ticket::new(&export, "Show.S01E01".into(), "a".repeat(32), "tv", 0).unwrap();
        assert!(!eligible(
            &sample_job(Some("tv"), Some(policy), Some(drone)),
            &export
        ));
    }

    #[test]
    fn ordinary_projection_hides_drone_and_paths() {
        let export = sample_export();
        let nzb = b"<nzb><file subject=\"clip\"/></nzb>";
        let policy = sample_policy("Show.S01E01");
        let ord = Ticket::new_ordinary(&export, nzb, "tv", &policy).unwrap();
        let rec = sample_job(Some("tv"), Some(policy), Some(ord.clone()));

        let mut row = json!({});
        project_row(&mut row, &ord, &rec, &export, false);
        assert_eq!(row["Parameters"], json!([]));
        assert_eq!(row["NZBName"], json!("Show.S01E01"));
        let serialized = row.to_string();
        assert!(!serialized.contains(&ord.drone));
        assert!(!serialized.contains(&ord.marker()));
        assert!(!serialized.contains(export.directory.to_str().unwrap()));

        let drone = Ticket::new(&export, "Legacy".into(), "b".repeat(32), "tv", 0).unwrap();
        let mut drone_row = json!({});
        project_row(&mut drone_row, &drone, &rec, &export, false);
        assert_eq!(
            drone_row["Parameters"],
            json!([{"Name": "drone", "Value": "b".repeat(32)}])
        );
        assert_eq!(drone_row["NZBName"], json!("Legacy"));
    }
}
