//! Bounded legacy subtitle intake. No background execution or publication.
use crate::{
    discover_all_sidecars, evaluate_profile_for_file,
    providers::{list_subtitle_tracks_for_file, resolve_effective_profile_for_item},
    subtitle_language_name,
    subtitle_module::{
        basename_str, dedupe_wanted_slots, format_episode_code, merge_sidecar_rows,
        subtitle_file_revision,
    },
    subtitles::{file_mediainfo_fingerprint, normalize_lang_code},
    worker::enqueue_guarded,
    EnqueuePostprocessJob, PostProcessJobStatus, SubtitleLanguageProfile,
};
use chrono::Utc;
use monarr_core::{
    MediaAudioTrack, MediaInfoSummary, MediaSubtitleTrack, MonarrError, PostProcessJobKind,
};
use monarr_db::{
    rusqlite::{self, params, Connection, OptionalExtension},
    Database, MediaFileEntry,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, os::unix::fs::MetadataExt, path::Path, sync::Arc};

use monarr_core::Result;
type Gate = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub sha256: String,
    pub stat_token: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub languages: Vec<String>,
    pub enabled: bool,
    pub live_enabled: bool,
    pub providers_enabled: usize,
}

#[derive(Default, Serialize)]
pub struct Report {
    pub selected: usize,
    pub reverified: usize,
    pub ineligible: usize,
    pub profile_deferred: usize,
    pub probe_deferred: usize,
    pub satisfied: usize,
    pub upgrade_deferred: usize,
    pub queued: usize,
    pub would_queue: usize,
    pub provider_requests: usize,
}

fn ensure(ok: bool, msg: &'static str) -> Result<()> {
    if !ok {
        return Err(MonarrError::Policy(msg.into()));
    }
    Ok(())
}

fn sql(_: rusqlite::Error) -> MonarrError {
    MonarrError::Database("subtitle recovery check failed".into())
}

fn named_language(raw: &str) -> Option<String> {
    if raw.trim() != raw {
        return None;
    }
    subtitle_language_name(raw)?;
    Some(normalize_lang_code(raw))
}

fn languages<'a>(values: impl Iterator<Item = &'a str>) -> Option<Vec<String>> {
    let mut codes = values.map(named_language).collect::<Option<Vec<_>>>()?;
    codes.sort_unstable();
    (!codes.is_empty() && codes.windows(2).all(|pair| pair[0] != pair[1])).then_some(codes)
}

/// Only selected legacy recovery requires every slot to exclude matching audio.
/// Compare canonical sets while retaining the profile's original search order.
pub fn recovery_languages(profile: &SubtitleLanguageProfile) -> Option<Vec<String>> {
    if profile.cutoff_lang.is_some()
        || profile.only_forced
        || profile
            .items
            .iter()
            .any(|slot| !slot.audio_exclude || slot.forced)
    {
        return None;
    }
    languages(profile.items.iter().map(|slot| slot.lang.as_str()))
}

fn policy_languages(policy: &Policy) -> Result<Vec<String>> {
    ensure(
        policy.enabled && policy.live_enabled && policy.providers_enabled > 0,
        "inactive policy",
    )?;
    languages(policy.languages.iter().map(String::as_str))
        .ok_or_else(|| MonarrError::Policy("invalid recovery languages".into()))
}

pub fn validate(policy: &Policy, batch: &[Selection]) -> Result<()> {
    policy_languages(policy)?;
    validate_selection(batch)
}

/// Validate the private manifest before looking up each selected item's policy.
pub fn validate_selection(batch: &[Selection]) -> Result<()> {
    ensure((1..=100).contains(&batch.len()), "invalid batch size")?;
    let mut ids = HashSet::new();
    for s in batch {
        ensure(
            ids.insert(&s.media_file_id)
                && [&s.media_file_id, &s.catalog_item_id, &s.stat_token]
                    .iter()
                    .all(|v| {
                        !v.trim().is_empty() && v.len() <= 512 && !v.chars().any(char::is_control)
                    })
                && s.sha256.len() == 64
                && s.sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid selection",
        )?;
    }
    Ok(())
}

fn live(file: &MediaFileEntry, expected: &Selection, library: &Path) -> bool {
    let path = &file.path;
    if file.id != expected.media_file_id
        || file.catalog_item_id != expected.catalog_item_id
        || !path.starts_with(library)
        || monarr_core::types::is_restricted_catalog_path(path)
        || !path
            .canonicalize()
            .is_ok_and(|p| p.as_os_str() == path.as_os_str())
    {
        return false;
    }
    let Ok(m) = path.symlink_metadata() else {
        return false;
    };
    m.is_file()
        && m.len() > 0
        && m.dev() == file.dev
        && m.ino() == file.ino
        && m.len() == file.size_bytes
        && format!(
            "{}:{}:{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec()
        ) == expected.stat_token
}

// Bind eligibility again inside the canonical queue API's write transaction.
// No alternate enqueue, deletion, manual payload or planned-job transition.

#[derive(PartialEq)]
struct Eligible {
    kind: String,
    path: String,
    job: String,
    profile: String,
    inode: String,
    missing: bool,
}
fn eligible(c: &Connection, t: &Selection, trusted: bool) -> Result<Option<Eligible>> {
    c.query_row("WITH chosen(id,owner,sha,stamp) AS (VALUES(?1,?2,?3,?4))
       SELECT c.kind,f.path,json_array(j.updated_at,j.detail_json,j.attempts),
          (SELECT json_array(p.id,p.updated_at,p.items_json,p.cutoff_lang,p.upgrade_enabled)
           FROM subtitle_language_profiles p WHERE p.id=coalesce(
             (SELECT profile_id FROM item_subtitle_profiles WHERE catalog_item_id=s.owner),
             (SELECT id FROM subtitle_language_profiles WHERE is_default=1 ORDER BY created_at ASC LIMIT 1))),
          r.media_file_id IS NULL, json_array(f.dev,f.ino,f.size_bytes,c.root_path)
       FROM chosen s
       JOIN media_files f ON s.id=f.id AND f.catalog_item_id=s.owner
          JOIN catalog_items c ON c.id=s.owner AND c.kind IN ('tv','movie')
          LEFT JOIN media_file_revisions r ON r.media_file_id=s.id
          JOIN postprocess_jobs j ON j.id='bazarr:fetch:'||s.id AND j.media_file_id=s.id AND j.catalog_item_id=s.owner
          WHERE f.superseded=0 AND f.dev>0 AND f.ino>0 AND f.size_bytes>0
            AND c.root_path IS NOT NULL AND length(rtrim(c.root_path,'/'))>0
            AND substr(f.path,1,length(rtrim(c.root_path,'/'))+1)=rtrim(c.root_path,'/')||'/'
            AND NOT EXISTS(SELECT 1 FROM catalog_items denied
                LEFT JOIN media_files alias ON alias.catalog_item_id=denied.id
                WHERE monarr_restricted_kind(denied.kind) AND (
                    (alias.dev=f.dev AND alias.ino=f.ino) OR alias.path=f.path
                    OR (trim(denied.root_path)<>'' AND substr(f.path,1,length(rtrim(denied.root_path,'/'))+1)=rtrim(denied.root_path,'/')||'/')))
            AND ((lower(hex(r.sha256))=s.sha AND r.stat_token=s.stamp)
                 OR (?5 AND r.media_file_id IS NULL))
            AND j.module_id='subtitles' AND j.job_kind='subtitle_fetch'
            AND j.status='blocked' AND j.dry_run=0 AND j.lease_owner IS NULL AND j.lease_expires_at IS NULL
            AND j.last_error='media file revision unavailable before processing'
            AND json_type(j.detail_json)='object'
            AND NOT EXISTS(SELECT 1 FROM json_each(j.detail_json) WHERE key NOT IN
              ('file_name','episode_code','season','episode','missing_languages','missing_slots',
               'upgrade_slots','file_revision','media_fingerprint'))
            AND NOT EXISTS(SELECT 1 FROM postprocess_jobs other WHERE other.media_file_id=s.id
                 AND other.id<>j.id AND (other.status IN ('queued','running','retry_wait')
                     OR (other.status='planned' AND other.dry_run<>1)
                     OR other.lease_owner IS NOT NULL OR other.lease_expires_at IS NOT NULL))
            AND NOT EXISTS(SELECT 1 FROM item_subtitle_profiles b WHERE b.catalog_item_id=s.owner AND
                 (b.disabled<>0 OR (b.profile_id IS NOT NULL AND NOT EXISTS(
                   SELECT 1 FROM subtitle_language_profiles p WHERE p.id=b.profile_id))))
            AND NOT EXISTS(SELECT 1 FROM kv_settings k WHERE k.key GLOB 'publication.subtitle.v1.*'
                 AND (coalesce(json_extract(k.value_json,'$.media_file_id'),'')=''
                   OR (json_extract(k.value_json,'$.media_file_id')=s.id AND
                       json_extract(k.value_json,'$.state') IS NOT 'committed')))",
       params![t.media_file_id,t.catalog_item_id,t.sha256,t.stat_token,trusted],
       |r|Ok(Eligible{kind:r.get(0)?,path:r.get(1)?,job:r.get(2)?,profile:r.get(3)?,missing:r.get(4)?,inode:r.get(5)?})).optional().map_err(sql)
}

fn track_language(st: &Value) -> Option<String> {
    let tags = &st["tags"];
    let raw = tags
        .get("language")
        .or_else(|| tags.get("LANGUAGE"))?
        .as_str()?;
    named_language(raw)
}

// A subtitle-only container header cannot establish which languages to skip.
// Require a complete stream inventory with an explicit language for every
// audio stream. Leave ambiguous or untagged files for review.
fn streams(doc: &Value, size: u64, mut info: MediaInfoSummary) -> Option<MediaInfoSummary> {
    let rows = doc.get("streams")?.as_array()?;
    let format = &doc["format"];
    if rows.len() != usize::try_from(format["nb_streams"].as_u64()?).ok()?
        || format["size"].as_str()?.parse::<u64>().ok()? != size
    {
        return None;
    }
    info.probe_source = "native_container".into();
    info.container = Some(format["format_name"].as_str()?.to_string());
    info.audio_languages.clear();
    info.audio_tracks.clear();
    info.subtitle_languages.clear();
    info.subtitle_tracks.clear();
    let mut video = false;
    for (n, st) in rows.iter().enumerate() {
        let index = u32::try_from(st["index"].as_u64()?).ok()?;
        if index as usize != n {
            return None;
        }
        let kind = st["codec_type"].as_str()?;
        let flag = |key: &str| st["disposition"][key].as_i64() == Some(1);
        if kind == "video" && !flag("attached_pic") && !video {
            // A missing legacy revision has no trusted video metadata to carry
            // forward. Record the inventory's main video with its track proof.
            let dimension = |key: &str| u32::try_from(st[key].as_u64()?).ok().filter(|n| *n > 0);
            info.video_width = Some(dimension("width")?);
            info.video_height = Some(dimension("height")?);
            let codec = st["codec_name"].as_str().filter(|c| !c.is_empty())?;
            info.video_codec.get_or_insert_with(|| codec.to_owned());
            video = true;
        }
        if !matches!(kind, "audio" | "subtitle") {
            continue;
        }
        let codec = st["codec_name"].as_str()?.to_owned();
        let title = st["tags"]["title"].as_str().map(str::to_owned);
        let language = track_language(st);
        if kind == "audio" {
            let code = language.as_ref()?;
            if !info.audio_languages.contains(code) {
                info.audio_languages.push(code.clone());
            }
            info.audio_tracks.push(MediaAudioTrack {
                stream_index: index,
                codec,
                language,
                title,
                default: flag("default"),
                forced: flag("forced"),
                ..Default::default()
            });
        } else {
            let name = title.as_deref().unwrap_or_default().to_lowercase();
            let code = language.as_ref()?;
            if !info.subtitle_languages.contains(code) {
                info.subtitle_languages.push(code.clone());
            }
            info.subtitle_tracks.push(MediaSubtitleTrack {
                stream_index: index,
                codec,
                language,
                title,
                default: flag("default"),
                forced: flag("forced") || name.contains("forced"),
                hearing_impaired: flag("hearing_impaired")
                    || name.contains("sdh")
                    || name.contains("(cc)")
                    || name.contains("hearing"),
            });
        }
    }
    (video && crate::subtitles::unambiguous_audio(&info)).then_some(info)
}

/// Refresh existing revisions only. No provider or worker is started.
/// The legacy probe path is retained for API compatibility and never executed.
pub async fn refresh(
    db: &Database,
    batch: &[Selection],
    library: &Path,
    ffprobe: &Path,
    policy: &Policy,
) -> Result<Report> {
    process(
        db,
        batch,
        library,
        ffprobe,
        policy,
        false,
        Arc::new(|| true),
    )
    .await
}

/// For independently authenticated receipts only. The caller owns the live
/// policy and verified manifest. Never supply client-selected digests here.
pub async fn refresh_trusted(
    db: &Database,
    batch: &[Selection],
    library: &Path,
    ffprobe: &Path,
    policy: &Policy,
) -> Result<Report> {
    refresh_trusted_guarded(db, batch, library, ffprobe, policy, Arc::new(|| true)).await
}

/// The gate is called at item boundaries and again in the writer transaction.
/// Supply a non-blocking live policy check that never calls the database.
pub async fn refresh_trusted_guarded(
    db: &Database,
    batch: &[Selection],
    library: &Path,
    ffprobe: &Path,
    policy: &Policy,
    gate: Gate,
) -> Result<Report> {
    process(db, batch, library, ffprobe, policy, true, gate).await
}

async fn process(
    db: &Database,
    batch: &[Selection],
    library: &Path,
    _ffprobe: &Path,
    policy: &Policy,
    trusted: bool,
    gate: Gate,
) -> Result<Report> {
    let expected_languages = policy_languages(policy)?;
    validate_selection(batch)?;
    ensure(
        library.is_absolute()
            && library
                .canonicalize()
                .is_ok_and(|p| p.as_os_str() == library.as_os_str()),
        "invalid library",
    )?;
    let mut report = Report {
        selected: batch.len(),
        ..Default::default()
    };
    for target in batch {
        ensure(gate(), "live policy disabled")?;
        let selected = target.clone();
        let Some(mut baseline) = db
            .with_conn(move |c| eligible(c, &selected, trusted))
            .await?
        else {
            report.ineligible += 1;
            continue;
        };
        let Some(profile) = resolve_effective_profile_for_item(db, &target.catalog_item_id)
            .await?
            .filter(|p| recovery_languages(p).as_ref() == Some(&expected_languages))
        else {
            report.profile_deferred += 1;
            continue;
        };
        let Some(mf) = db
            .get_media_file(&target.media_file_id)
            .await?
            .filter(|f| f.path == Path::new(&baseline.path) && live(f, target, library))
        else {
            report.ineligible += 1;
            continue;
        };
        let Some(fp) = file_mediainfo_fingerprint(&mf.path) else {
            report.ineligible += 1;
            continue;
        };
        let id = mf.id.clone();
        let key = fp.clone();
        let prior = db
            .with_conn(move |c| {
                c.query_row(
                    "SELECT mediainfo_json FROM media_file_details
            WHERE media_file_id=?1 AND mediainfo_fingerprint=?2 AND mediainfo_json IS NOT NULL",
                    [id, key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(sql)
            })
            .await?;
        let cached = prior
            .as_deref()
            .filter(|_| !baseline.missing)
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| MonarrError::Parse("invalid media cache".into()))?
            .unwrap_or_default();
        let summary = monarr_probe::ffprobe(
            Path::new("native"),
            &mf.path,
            monarr_probe::Profile::Metadata,
        )
        .await
        .ok()
        .filter(|p| p.status.success() && p.stderr.is_empty())
        .and_then(|p| serde_json::from_slice::<Value>(&p.stdout).ok())
        .and_then(|doc| streams(&doc, mf.size_bytes, cached));
        let Some(info) = summary else {
            report.probe_deferred += 1;
            continue;
        };
        ensure(live(&mf, target, library), "file changed during probe")?;
        let selected = target.clone();
        let current = db
            .with_conn(move |c| eligible(c, &selected, trusted))
            .await?;
        ensure(
            gate() && current.as_ref() == Some(&baseline),
            "queue or policy changed",
        )?;
        if baseline.missing {
            let bytes = (0..64)
                .step_by(2)
                .map(|i| u8::from_str_radix(&target.sha256[i..i + 2], 16))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| MonarrError::Parse("invalid digest".into()))?;
            if !db.verify_legacy_media_file(&mf.id, &bytes).await? {
                report.ineligible += 1;
                continue;
            }
            baseline.missing = false;
            report.reverified += 1;
            ensure(
                gate() && live(&mf, target, library),
                "file or policy changed",
            )?;
        }
        // This API verifies the complete file bytes under Monarr's current
        // owner and revision before storing either embedded or audio results.
        db.save_verified_mediainfo(&mf.id, &info, &fp).await?;
        ensure(
            live(&mf, target, library),
            "file changed during verification",
        )?;
        let db_tracks = list_subtitle_tracks_for_file(db, &mf.id).await?;
        ensure(
            db_tracks
                .iter()
                .all(|t| t.catalog_item_id == mf.catalog_item_id),
            "track owner mismatch",
        )?;
        let now = Utc::now();
        let sidecars = merge_sidecar_rows(
            &mf.id,
            &mf.catalog_item_id,
            &discover_all_sidecars(&mf.path),
            &db_tracks,
            now,
        );
        let slots = dedupe_wanted_slots(evaluate_profile_for_file(
            &profile,
            &info.audio_languages,
            &info.subtitle_tracks,
            &sidecars,
            baseline.kind == "movie",
            now,
        ));
        if slots.iter().any(|s| s.is_upgrade) {
            report.upgrade_deferred += 1;
            continue;
        }
        let wanted: Vec<_> = slots
            .iter()
            .filter(|s| s.needs_download)
            .map(|s| s.lang.clone())
            .collect();
        if wanted.is_empty() {
            ensure(
                gate() && live(&mf, target, library),
                "queue precondition changed",
            )?;
            let selected = target.clone();
            let guard = gate.clone();
            let expected = serde_json::to_string(&info)
                .map_err(|_| MonarrError::Parse("media info".into()))?;
            let fp_check = fp.clone();
            let now_rfc = Utc::now().to_rfc3339();
            let job_id = format!("bazarr:fetch:{}", mf.id);
            db.with_conn(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                ensure(
                    guard() && eligible(&tx, &selected, false)?.as_ref() == Some(&baseline),
                    "queue or policy changed",
                )?;
                let current = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_file_details WHERE media_file_id=?1
                    AND mediainfo_fingerprint=?2 AND mediainfo_json=?3)",
                        params![selected.media_file_id, fp_check, expected],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(sql)?;
                ensure(current, "audio evidence changed")?;
                let updated = tx
                    .execute(
                        "UPDATE postprocess_jobs
                         SET status = 'succeeded', last_error = NULL, updated_at = ?2, finished_at = ?2
                         WHERE id = ?1 AND status = 'blocked' AND lease_owner IS NULL",
                        params![job_id, now_rfc],
                    )
                    .map_err(sql)?;
                ensure(updated == 1, "failed to mark satisfied job succeeded")?;
                tx.commit().map_err(sql)?;
                Ok(())
            })
            .await?;
            report.satisfied += 1;
            continue;
        }
        ensure(
            wanted.iter().all(|l| !info.audio_languages.contains(l)),
            "audio exclusion mismatch",
        )?;
        let owner = mf.catalog_item_id.clone();
        let id = mf.id.clone();
        let (season, episode) = db
            .with_conn(move |c| {
                c.query_row(
                    "SELECT CASE WHEN count(*)=1 THEN min(index_number) END,
                    CASE WHEN count(*)=1 THEN min(secondary_index) END
             FROM catalog_nodes WHERE catalog_item_id=?1 AND node_kind='episode'
               AND (json_extract(domain_meta_json,'$.episode_file_id')=?2
                 OR json_extract(domain_meta_json,'$.media_file_id')=?2)",
                    [owner, id],
                    |r| Ok((r.get::<_, Option<i32>>(0)?, r.get::<_, Option<i32>>(1)?)),
                )
                .map_err(sql)
            })
            .await?;
        let revision = subtitle_file_revision(&mf.path)
            .ok_or_else(|| MonarrError::Policy("missing revision".into()))?;
        let mut spec = EnqueuePostprocessJob::new(
            format!("bazarr:fetch:{}", mf.id),
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.media_file_id = Some(mf.id.clone());
        spec.catalog_item_id = Some(mf.catalog_item_id.clone());
        spec.priority = 70;
        spec.force_requeue = true;
        spec.detail_json = json!({
            "file_revision":revision,"media_fingerprint":{"sha256":target.sha256,
                "dev":mf.dev,"ino":mf.ino,"size_bytes":mf.size_bytes},
            "missing_languages":wanted,"missing_slots":slots,"upgrade_slots":[],
            "season":season,"episode":episode,"episode_code":format_episode_code(season,episode,&mf.path),
            "file_name":basename_str(&mf.path)
        });

        ensure(
            gate() && live(&mf, target, library),
            "queue precondition changed",
        )?;
        let selected = target.clone();
        let guard = gate.clone();
        let expected =
            serde_json::to_string(&info).map_err(|_| MonarrError::Parse("media info".into()))?;
        let job = enqueue_guarded(db, &spec, move |c| {
            ensure(
                guard() && eligible(c, &selected, false)?.as_ref() == Some(&baseline),
                "queue or policy changed",
            )?;
            let current = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM media_file_details WHERE media_file_id=?1
                AND mediainfo_fingerprint=?2 AND mediainfo_json=?3)",
                    params![selected.media_file_id, fp, expected],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(sql)?;
            ensure(current, "audio evidence changed")
        })
        .await?;
        ensure(
            job.id == spec.id
                && job.status == PostProcessJobStatus::Queued
                && job.attempts == 0
                && job.detail_json == spec.detail_json
                && live(&mf, target, library),
            "queue verification failed",
        )?;
        report.queued += 1;
    }
    Ok(report)
}
