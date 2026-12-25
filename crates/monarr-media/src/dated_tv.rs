//! Match dated channel downloads without moving them into another series' ownership.
//! A dated alias is evidence for availability, never a file-management permission.

use crate::MediaManager;
use chrono::{NaiveDate, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, NodeStatus, Result,
};
use monarr_db::{
    rusqlite::{named_params, params, Connection, Error},
    MediaFileEntry, MediaRevision,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod russian;

pub(crate) const KEY: &str = "dated_tv_file_id";
const OBSERVED: &str = "dated_tv_observation";
// Bound both failed reads and successes. The scheduler can resume a full batch
// after ten seconds. An idle library keeps the slower periodic inventory cadence.
const PROOF_BATCH: usize = 16;
pub(super) struct Scan {
    next: Instant,
    after: Option<String>,
}

// Read-only locations of consolidated TV files. Only the database can
// establish a secondary location. A metadata hint never expands this scope.
#[derive(Default)]
struct SeriesLocations(HashMap<String, HashSet<PathBuf>>);

impl SeriesLocations {
    async fn load(db: &monarr_db::Database) -> Result<Self> {
        let mut locations = Self::default();
        for (_, owner, root) in db.tv_series_locations().await? {
            if root.is_absolute()
                && root.parent().is_some()
                && !crate::has_parent_dir_component(&root)
            {
                locations.0.entry(owner).or_default().insert(root);
            }
        }
        Ok(locations)
    }

    fn owns_root(&self, owner: &CatalogItem, root: &Path) -> bool {
        root == owner.root_path
            || (owner.kind == MediaKind::Tv
                && self
                    .0
                    .get(&owner.id)
                    .is_some_and(|roots| roots.contains(root)))
    }
}

fn russian_dub_heuristics_enabled(item: &CatalogItem) -> bool {
    if item.metadata_json["russian_dub_edition"] == true
        || item.metadata_json["edition_language"].as_str() == Some("ru")
    {
        return true;
    }
    if let Ok(raw) = std::env::var("MONARR_ENABLE_RUSSIAN_DUB_HEURISTICS") {
        let trimmed = raw.trim();
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
        if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
    }
    cfg!(test)
}

fn russian_archive(item: &CatalogItem) -> bool {
    russian_dub_heuristics_enabled(item)
        && MediaManager::youtube_series(item)
        && MediaManager::russian_youtube_edition(&item.title)
}

// A linked dub has its own schedule. Revalidate legacy aliases, but do not
// create new cross-edition aliases or use another edition to suppress a grab.
fn separate_editions(owner: &CatalogItem, target: &CatalogItem) -> bool {
    owner.id != target.id && (russian_archive(owner) || russian_archive(target))
}

fn numbered(path: &Path, owner: &CatalogItem, locations: &SeriesLocations) -> Option<(i32, i32)> {
    if !MediaManager::youtube_series(owner)
        || crate::has_parent_dir_component(path)
        || !path
            .ancestors()
            .skip(1)
            .any(|dir| locations.owns_root(owner, dir))
        || !matches!(path.extension()?.to_str()?, "mp4" | "mkv" | "webm")
    {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let russian = russian_archive(owner);
    if words(stem).split_whitespace().any(|w| {
        matches!(
            w,
            "trailer" | "sample" | "preview" | "teaser" | "promo" | "shorts"
        ) || (russian
            && matches!(
                w,
                "трейлер" | "анонс" | "тизер" | "сборник" | "коллекция" | "эфир"
            ))
    }) {
        return None;
    }
    let parsed = monarr_scoring::parse_episode_title(stem);
    match (
        parsed.season_numbers.as_slice(),
        parsed.episode_numbers.as_slice(),
    ) {
        ([season], [episode]) if !parsed.is_split_episode => Some((*season, *episode)),
        _ => None,
    }
}

fn number(n: &CatalogNode) -> Option<(i32, i32)> {
    Some((n.index_number?, n.secondary_index?))
}

fn airing(n: &CatalogNode) -> Option<(NaiveDate, String)> {
    let title = words(&n.title);
    if title.is_empty() || n.node_kind != CatalogNodeKind::Episode {
        return None;
    }
    Some((n.air_or_release_at?.date_naive(), title))
}

// A numbered file's episode identity comes from its own series. Aliases may
// have a different sequence number but must have the same title and air date.
fn numbered_source(nodes: &[CatalogNode], pair: (i32, i32)) -> Option<&CatalogNode> {
    let mut rows = nodes
        .iter()
        .filter(|n| n.node_kind == CatalogNodeKind::Episode && number(n) == Some(pair));
    rows.next().filter(|_| rows.next().is_none())
}

// Stat-bound observation of a complete read for legacy files with no independently
// trusted digest. This is strictly local episode availability. Never synthesize a
// media_file_revisions row, playback grant or verified badge from scanned bytes.
#[cfg(unix)]
fn observation(file: &MediaFileEntry) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.path.symlink_metadata().ok()?;
    if !meta.is_file()
        || !file.path.is_absolute()
        || crate::is_restricted_catalog_path(&file.path)
        || (meta.dev(), meta.ino(), meta.len()) != (file.dev, file.ino, file.size_bytes)
        || meta.len() == 0
        || meta.dev() == 0
        || meta.ino() == 0
        || meta.ctime_nsec() == 0
        || file.path.parent()?.is_symlink()
    {
        return None;
    }
    Some(format!(
        "{}:{}:{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

#[cfg(not(unix))]
fn observation(_: &MediaFileEntry) -> Option<String> {
    None
}

#[derive(Clone)]
struct Proof {
    file: MediaFileEntry,
    revision: MediaRevision,
    observation: Option<String>,
    bound_node: Option<(String, String)>,
}

fn db_err(e: Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn words(text: &str) -> String {
    let normalized = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    // Channel archive filenames escape digits as fullwidth characters.
    // Keep the numbers themselves significant (e.g. Lesson 1 vs Lesson 2).
    if normalized.is_ascii() {
        return normalized;
    }
    normalized
        .chars()
        .map(|c| match c {
            '０'..='９' => (b'0' + (c as u32 - '０' as u32) as u8) as char,
            _ => c,
        })
        .collect()
}

// Require the date in the actual channel naming scheme, including the optional ordinal,
// source video ID and year directory. An ordinary SxxExx cannot enter this path.
fn archive_video(path: &Path) -> Option<&str> {
    let (_, id) = path
        .file_stem()?
        .to_str()?
        .strip_suffix(']')?
        .rsplit_once(" [")?;
    (id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
    .then_some(id)
}

fn reviewed_video(n: &CatalogNode) -> Option<&str> {
    let r = &n.domain_meta["edition_upload"];
    (r["season"].as_i64() == Some(i64::from(n.index_number?))
        && r["episode"].as_i64() == Some(i64::from(n.secondary_index?))
        && r["title"] == n.title)
        .then_some(())?;
    r["video_id"].as_str()
}

fn dated_title(
    path: &Path,
    owner: &CatalogItem,
    locations: &SeriesLocations,
) -> Option<(NaiveDate, String)> {
    let parent = path.parent()?;
    if !locations.owns_root(owner, parent.parent()?)
        || !matches!(path.extension()?.to_str()?, "mp4" | "mkv" | "webm")
    {
        return None;
    }
    let (stamp, title) = path
        .file_stem()?
        .to_str()?
        .strip_prefix('s')?
        .split_once(" - ")?;
    let (year, day) = stamp.split_once(".e")?;
    let (title, video) = title.strip_suffix(']')?.rsplit_once(" [")?;
    if year.len() != 4
        || !(day.len() == 6 || (day.len() == 4 && russian_archive(owner)))
        || !day.bytes().all(|b| b.is_ascii_digit())
        || parent.file_name()?.to_str()? != format!("Season {year}")
        || video.len() != 11
        || !video
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return None;
    }
    let date = NaiveDate::parse_from_str(&format!("{year}{}", &day[..4]), "%Y%m%d").ok()?;
    if words(title).split_whitespace().any(|w| {
        matches!(
            w,
            "trailer" | "preview" | "teaser" | "promo" | "shorts" | "трейлер" | "анонс" | "тизер"
        )
    }) {
        return None;
    }
    Some((date, title.to_owned()))
}

// Only an explicit, shared TVDB alias can reconcile different primary TVDB
// numbers. Require one common channel, TMDB and IMDb identity, and no dissenting
// metadata or external IDs. Run the same check inside the publication transaction.
type TvdbAliases = HashMap<String, HashSet<String>>;

fn tvdb_aliases(conn: &Connection, pair: Option<(&str, &str)>) -> Result<TvdbAliases> {
    let mut stmt = conn.prepare_cached(
        "WITH linked AS MATERIALIZED (
           SELECT c.id, c.metadata_json AS meta, e.value AS channel,
                  CAST(json_extract(c.metadata_json,'$.tvdb_id') AS TEXT) AS tvdb
           FROM external_ids e JOIN catalog_items c ON c.id=e.catalog_item_id
           WHERE c.kind='tv' AND e.scheme='youtube_channel' AND (?1 IS NULL OR c.id IN (?1,?2))
           GROUP BY c.id HAVING count(*)=1 AND length(e.value)=24
             AND e.value GLOB 'UC*' AND e.value NOT GLOB '*[^A-Za-z0-9_-]*'
         ), evidence AS (
           SELECT l.id, CASE WHEN e.scheme='tv_maze' THEN 'tvmaze' ELSE e.scheme END AS scheme,e.value
           FROM linked l JOIN external_ids e ON e.catalog_item_id=l.id
           WHERE e.scheme IN ('imdb','tmdb','tvmaze','tv_maze')
           UNION SELECT id,'tmdb',CAST(json_extract(meta,'$.tmdb_id') AS TEXT) FROM linked
           UNION SELECT id,'imdb',CAST(json_extract(meta,'$.imdb_id') AS TEXT) FROM linked
           UNION SELECT id,'tvmaze',CAST(json_extract(meta,'$.tvmaze_id') AS TEXT) FROM linked
         ), identity AS (
           SELECT id,max(value) FILTER(WHERE scheme='tmdb') AS tmdb,
                     max(value) FILTER(WHERE scheme='imdb') AS imdb,
                     max(value) FILTER(WHERE scheme='tvmaze') AS tvmaze
           FROM evidence WHERE value NOT IN ('','0') GROUP BY id
           HAVING count(*) FILTER(WHERE scheme='tmdb')=1
              AND count(*) FILTER(WHERE scheme='imdb')=1
              AND count(*) FILTER(WHERE scheme='tvmaze')<=1
         )
         SELECT a.id,b.id FROM linked a JOIN linked b ON a.channel=b.channel AND a.id<b.id
         JOIN identity x ON x.id=a.id JOIN identity y ON y.id=b.id
         WHERE a.tvdb!=b.tvdb AND x.tmdb=y.tmdb AND x.imdb=y.imdb
           AND x.tmdb NOT GLOB '*[^0-9]*' AND x.imdb GLOB 'tt[0-9]*' AND substr(x.imdb,3) NOT GLOB '*[^0-9]*'
           AND (x.tvmaze IS NULL OR y.tvmaze IS NULL OR x.tvmaze=y.tvmaze)
           AND a.tvdb GLOB '[1-9]*' AND a.tvdb NOT GLOB '*[^0-9]*'
           AND b.tvdb GLOB '[1-9]*' AND b.tvdb NOT GLOB '*[^0-9]*'
           AND EXISTS (SELECT 1 FROM external_ids p JOIN external_ids q ON p.scheme=q.scheme AND p.value=q.value
                       WHERE p.catalog_item_id=a.id AND q.catalog_item_id=b.id AND p.scheme='tvdb')
           AND NOT EXISTS (SELECT 1 FROM external_ids e WHERE e.catalog_item_id IN (a.id,b.id)
                            AND e.scheme='tvdb' AND e.value NOT IN (a.tvdb,b.tvdb))
           AND EXISTS (SELECT 1 FROM external_ids e WHERE e.catalog_item_id=a.id AND e.scheme='tvdb' AND e.value=a.tvdb)
           AND EXISTS (SELECT 1 FROM external_ids e WHERE e.catalog_item_id=b.id AND e.scheme='tvdb' AND e.value=b.tvdb)"
    ).map_err(db_err)?;
    let rows = stmt
        .query_map(params![pair.map(|p| p.0), pair.map(|p| p.1)], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(db_err)?;
    let mut aliases = TvdbAliases::new();
    for row in rows {
        let (a, b) = row.map_err(db_err)?;
        aliases.entry(a.clone()).or_default().insert(b.clone());
        aliases.entry(b).or_default().insert(a);
    }
    Ok(aliases)
}

fn same_series(owner: &CatalogItem, target: &CatalogItem, aliases: &TvdbAliases) -> bool {
    if owner.kind != MediaKind::Tv || target.kind != MediaKind::Tv {
        return false;
    }
    if owner.id == target.id {
        return true;
    }
    let mut shared = false;
    let mut identified = false;
    for key in ["tvdb_id", "tmdb_id", "tvmaze_id", "imdb_id"] {
        let a = &owner.metadata_json[key];
        let b = &target.metadata_json[key];
        if a.is_null() || a == 0 || a == "" {
            continue;
        }
        identified = true;
        if b.is_null() || b == 0 || b == "" {
            continue;
        }
        if a != b
            && !(key == "tvdb_id"
                && aliases
                    .get(&owner.id)
                    .is_some_and(|ids| ids.contains(&target.id)))
        {
            return false;
        }
        shared = true;
    }
    if identified {
        return shared;
    }
    // Filesystem discovery can produce a language-specific sibling with no IDs
    // or episode tree. Only a direct sibling named "<same series> (LL)" qualifies.
    let Some((name, locale)) = owner
        .title
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
    else {
        return false;
    };
    owner.root_path.parent() == target.root_path.parent()
        && locale.len() == 2
        && locale.bytes().all(|b| b.is_ascii_uppercase())
        && name == target.title
        && owner.root_path.ends_with(&owner.title)
        && target.root_path.ends_with(&target.title)
}

// Some metadata feeds clip titles at 100 characters before trimming spaces.
// Only a single missing final letter is allowed. This evidence applies solely
// to existing dated files on the exact release day, never to remote searches.
fn clipped_title(video: &str, title: &str, raw: &str) -> bool {
    (99..=100).contains(&raw.chars().count())
        && title.chars().count() >= 85
        && title.split_whitespace().count() >= 8
        && title.ends_with(char::is_alphabetic)
        && video
            .strip_prefix(title)
            .is_some_and(|rest| rest.chars().count() == 1 && rest.starts_with(char::is_alphabetic))
}

fn title_matches(video: &str, node: &CatalogNode) -> bool {
    let title = words(&node.title);
    title.chars().count() >= 12
        && title.split_whitespace().count() >= 3
        && (video == title
            || clipped_title(video, &title, &node.title)
            || (title.split_whitespace().count() >= 4
                && format!(" {video} ").contains(&format!(" {title} "))))
}

impl MediaManager {
    /// Compare a short episode name with the heading of a branded upload.
    /// The second field must start with the multi-word series name. Neither
    /// a tag in the description nor a series name by itself identifies an episode.
    pub fn branded_youtube_episode(series: &str, episode: &str, upload: &str) -> bool {
        let Some((heading, suffix)) = upload.split_once(['|', '｜']) else {
            return false;
        };
        let series = words(series);
        let episode = words(episode);
        series.split_whitespace().count() >= 2
            && episode.split_whitespace().count() >= 2
            && episode.chars().count() >= 12
            && episode != series
            && format!("{} ", words(suffix)).starts_with(&format!("{series} "))
            && format!(" {} ", words(heading)).contains(&format!(" {episode} "))
            && !words(upload).split_whitespace().any(|word| {
                matches!(
                    word,
                    "trailer"
                        | "promo"
                        | "teaser"
                        | "shorts"
                        | "preview"
                        | "livestream"
                        | "compilation"
                        | "highlights"
                        | "more"
                        | "episodes"
                        | "hours"
                )
            })
    }
}

// Provider dates can straddle midnight. Require an exact descriptive title
// or an independently branded heading to bridge one day.
fn neighboring_dates(day: NaiveDate) -> impl Iterator<Item = NaiveDate> {
    [Some(day), day.pred_opt(), day.succ_opt()]
        .into_iter()
        .flatten()
}

// Local channel archives also put the brand before the episode or at
// the end of the heading. Never search tags for an episode name.
fn local_branded_heading(owner: &CatalogItem, episode: &str, raw: &str) -> bool {
    let Some((heading, suffix)) = raw.split_once(['|', '｜']) else {
        return false;
    };
    let series = words(&owner.title);
    let episode = words(episode);
    if !MediaManager::youtube_series(owner)
        || series.split_whitespace().count() < 2
        || episode == series
        || words(raw).split_whitespace().any(|w| {
            matches!(
                w,
                "livestream"
                    | "compilation"
                    | "highlights"
                    | "more"
                    | "episodes"
                    | "hour"
                    | "hours"
                    | "clip"
                    | "clips"
                    | "shorts"
                    | "preview"
                    | "promo"
                    | "trailer"
                    | "teaser"
                    | "part"
                    | "parts"
            )
        })
    {
        return false;
    }
    let first = words(heading);
    let caption = if let Some((_, label)) = heading
        .split_once(" - ")
        .filter(|(brand, _)| words(brand) == series)
    {
        words(label)
    } else if first == series {
        words(suffix.split(['|', '｜']).next().unwrap_or_default())
    } else if let Some(label) = first.strip_suffix(&format!(" {series}")) {
        label.to_owned()
    } else if words(suffix.split(['|', '｜']).next().unwrap_or_default()) == series {
        first
    } else {
        return false;
    };
    if episode.split_whitespace().count() >= 2 {
        return episode.chars().count() >= 12
            && format!(" {caption} ").contains(&format!(" {episode} "));
    }
    // A short catalog topic needs an explicit teaching heading, or a
    // distinctive whole word in a very short title. Permit a spelling
    // boundary such as "Spider Web" vs "Spiderweb" only for the whole title.
    if !episode.chars().all(char::is_alphabetic) {
        return false;
    }
    (episode.chars().count() >= 5 && caption == format!("learn about {episode}"))
        || (episode.chars().count() >= 8
            && (caption.replace(' ', "") == episode
                || (caption.split_whitespace().count() <= 3
                    && caption.split_whitespace().any(|word| word == episode)
                    && !caption
                        .split_whitespace()
                        .any(|word| matches!(word, "and" | "or" | "vs")))))
}

fn dated_match(day: NaiveDate, raw: &str, owner: &CatalogItem, node: &CatalogNode) -> bool {
    let Some(airing) = node.air_or_release_at.map(|t| t.date_naive()) else {
        return false;
    };
    if owner.id == node.catalog_item_id && russian_archive(owner) {
        return day == airing
            && MediaManager::russian_youtube_episode(&owner.title, node, raw).is_some();
    }
    let title = words(raw);
    match (day - airing).num_days() {
        -1..=1
            if MediaManager::branded_youtube_episode(&owner.title, &node.title, raw)
                || local_branded_heading(owner, &node.title, raw) =>
        {
            true
        }
        0 => title_matches(&title, node),
        -1 | 1 => title.split_whitespace().count() >= 4 && words(&node.title) == title,
        _ => false,
    }
}

fn marker(n: &CatalogNode) -> Option<&str> {
    n.domain_meta.get(KEY)?.as_str()
}

// Legacy Sonarr sometimes parsed the trailing "-E10" of a YouTube ID
// as S01E10. Only a contradictory, single-episode legacy import qualifies.
// A title change or date mismatch alone is never enough to remove a link.
fn mistaken_episode(path: &Path, id: &str, series: &CatalogItem, linked: &str) -> Option<i32> {
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !numeric(id.strip_prefix("sonarr:ef:")?)
        || !numeric(series.id.strip_prefix("sonarr:")?)
        || !MediaManager::youtube_series(series)
    {
        return None;
    }
    let (_, end) = path
        .file_stem()?
        .to_str()?
        .strip_suffix(']')?
        .rsplit_once("-E")?;
    if end.len() != 2
        || !numeric(end)
        || end == "00"
        || serde_json::from_str::<Vec<String>>(linked).ok()? != [format!("{}:s01e{end}", series.id)]
    {
        return None;
    }
    end.parse().ok()
}

fn contradictory_import(node: &CatalogNode, file_id: &str, day: NaiveDate, raw: &str) -> bool {
    let Some((date, episode)) = airing(node) else {
        return false;
    };
    let title = words(raw);
    node.status == NodeStatus::Available
        && node.monitored
        && node.domain_meta["episode_file_id"] == file_id
        && node.domain_meta["sonarr_episode_id"]
            .as_u64()
            .is_some_and(|v| v > 0)
        && node.domain_meta.as_object().is_some_and(|obj| {
            obj.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "sonarr_episode_id"
                        | "tvdb_id"
                        | "air_date"
                        | "absolute_episode_number"
                        | "scene_season_number"
                        | "scene_episode_number"
                        | "scene_absolute_episode_number"
                        | "finale_type"
                        | "overview"
                        | "runtime"
                        | "episode_file_id"
                )
            })
        })
        && (day - date).num_days().abs() > 1
        && episode.split_whitespace().count() >= 3
        && title.split_whitespace().count() >= 3
        && !episode
            .split_whitespace()
            .any(|e| title.split_whitespace().any(|w| e == w))
}

fn refresh_coverage(conn: &Connection, item_id: &str) -> Result<()> {
    // Wall and detail views consume both cached metadata and live
    // episode rows. Count episodes, not files or ownership aliases.
    conn.execute(
                    "WITH coverage AS (
                         SELECT count(*) AS total, count(*) FILTER(WHERE status='available') AS present,
                                count(*) FILTER(WHERE monitored=1 AND julianday(air_or_release_at)<=julianday('now')) AS aired,
                                count(*) FILTER(WHERE monitored=1 AND julianday(air_or_release_at)<=julianday('now') AND status!='available') AS missing
                         FROM catalog_nodes WHERE catalog_item_id=?1 AND node_kind='episode')
                     UPDATE catalog_items SET
                        metadata_json=json_set(metadata_json,'$.episode_count',total,'$.episode_file_count',present,
                                               '$.percent_of_episodes',100.0*present/total),
                        status=CASE WHEN aired>0 AND missing=0 THEN 'available' WHEN present>0 THEN 'partial' ELSE 'wanted' END,
                        updated_at=?2
                     FROM coverage WHERE id=?1 AND total>0 AND status NOT IN ('retired','unmonitored')",
                    params![item_id,Utc::now().to_rfc3339()]
                ).map_err(db_err)?;
    Ok(())
}

impl MediaManager {
    /// Handle only the absence of a baseline. A failed, changed or held native
    /// revision must never fall through to this display-only path.
    async fn legacy_observations(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, (MediaFileEntry, String)>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let requested = json!(ids).to_string();
        let files = self.db.with_conn(move |conn| {
            let mut stmt = conn.prepare_cached(
                "WITH blocked AS MATERIALIZED (
                    SELECT x.root_path, xf.dev, xf.ino, xf.path FROM catalog_items x
                    LEFT JOIN media_files xf ON xf.catalog_item_id=x.id WHERE monarr_restricted_kind(x.kind))
                 SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,f.dev,f.ino,f.quality_label,f.score,f.imported_at
                 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                 WHERE f.id IN (SELECT value FROM json_each(?1)) AND c.kind='tv' AND f.superseded=0
                 AND f.source_info_hash IS NULL AND NOT EXISTS
                   (SELECT 1 FROM media_file_revisions r WHERE r.media_file_id=f.id)
                 AND NOT EXISTS (SELECT 1 FROM blocked x WHERE
                       (x.dev=f.dev AND x.ino=f.ino) OR x.path=f.path
                        OR (x.root_path!='' AND instr(f.path,rtrim(x.root_path,'/')||'/')=1))"
            ).map_err(db_err)?;
            let rows = stmt.query_map([requested], |r| Ok(MediaFileEntry {
                id:r.get(0)?,catalog_item_id:r.get(1)?,path:r.get::<_,String>(2)?.into(),
                size_bytes:r.get::<_,i64>(3)? as u64,dev:r.get::<_,i64>(4)? as u64,ino:r.get::<_,i64>(5)? as u64,
                quality_label:r.get(6)?,score:r.get(7)?,source_info_hash:None,
                imported_at:r.get::<_,String>(8)?.parse().unwrap_or_default()
            })).map_err(db_err)?;
            rows.collect::<std::result::Result<Vec<_>,_>>().map_err(db_err)
        }).await?;
        tokio::task::spawn_blocking(move || {
            files
                .into_iter()
                .filter_map(|file| {
                    let stamp = observation(&file)?;
                    Some((file.id.clone(), (file, stamp)))
                })
                .collect()
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // Only for complete local archives. Some providers list a different
    // premiere date. Never broaden remote searches or infer the channel
    // from the title. Read the matching yt-dlp sidecar only for a long
    // exact title with a known runtime and a small date discrepancy.
    async fn archive_evidence(
        &self,
        owner: &CatalogItem,
        item: &CatalogItem,
        node: &CatalogNode,
        path: &Path,
        locations: &SeriesLocations,
    ) -> bool {
        use monarr_arr::domains::youtube_identity::official_channels;
        let Some((date, raw)) = dated_title(path, owner, locations) else {
            return false;
        };
        let Some((aired, title)) = airing(node) else {
            return false;
        };
        let Some(minutes) = node.domain_meta["runtime"].as_u64() else {
            return false;
        };
        if !(2..=31).contains(&(date - aired).num_days().abs())
            || !(5..=720).contains(&minutes)
            || title.chars().count() < 60
            || title.split_whitespace().count() < 8
            || words(&raw) != title
            || !Self::youtube_series(item)
            || !Self::youtube_series(owner)
        {
            return false;
        }
        let mut channel = None;
        for source in [owner, item] {
            let Ok(ids) = self.db.list_external_ids(&source.id).await else {
                return false;
            };
            let Ok(allowed) = official_channels(source, &ids) else {
                return false;
            };
            let [id] = allowed.as_slice() else {
                return false;
            };
            if channel.replace(id.clone()).is_some_and(|old| old != *id) {
                return false;
            }
            if owner.id == item.id {
                break;
            }
        }
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            #[derive(serde::Deserialize)]
            struct Upload {
                id: String,
                channel_id: String,
                title: String,
                upload_date: String,
                duration: u64,
            }
            const MAX: u64 = 4 * 1024 * 1024;
            let info = path.with_extension("info.json");
            let Ok(meta) = info.symlink_metadata() else {
                return false;
            };
            if !meta.is_file()
                || meta.len() > MAX
                || crate::is_restricted_catalog_path(&info)
                || !info.canonicalize().is_ok_and(|p| p == info)
            {
                return false;
            }
            let Ok(file) = std::fs::File::open(info) else {
                return false;
            };
            let mut bytes = Vec::new();
            if file.take(MAX + 1).read_to_end(&mut bytes).ok() != Some(meta.len() as usize) {
                return false;
            }
            let Ok(upload) = serde_json::from_slice::<Upload>(&bytes) else {
                return false;
            };
            channel.as_ref() == Some(&upload.channel_id)
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_suffix(']'))
                    .and_then(|s| s.rsplit_once(" ["))
                    .is_some_and(|(_, id)| id == upload.id)
                && upload.upload_date == date.format("%Y%m%d").to_string()
                && words(&upload.title) == title
                && (minutes * 60).abs_diff(upload.duration) <= 30
        })
        .await
        .unwrap_or(false)
    }

    /// Read-only resolution. A stale or manually forged marker alone is not proof.
    pub(crate) async fn dated_tv_aliases(
        &self,
        nodes: &[CatalogNode],
    ) -> Result<HashMap<String, MediaFileEntry>> {
        let ids: Vec<_> = nodes.iter().filter_map(marker).map(str::to_owned).collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let files = self.db.monarr_revision_badges(&ids).await?;
        let missing: Vec<_> = nodes
            .iter()
            .filter(|n| n.domain_meta[OBSERVED].is_object())
            .filter_map(marker)
            .filter(|id| !files.contains_key(*id))
            .map(str::to_owned)
            .collect();
        let legacy = self.legacy_observations(&missing).await?;
        let series: HashSet<_> = nodes
            .iter()
            .filter(|n| marker(n).is_some())
            .map(|n| n.catalog_item_id.clone())
            .chain(files.values().map(|f| f.catalog_item_id.clone()))
            .chain(legacy.values().map(|(f, _)| f.catalog_item_id.clone()))
            .collect();
        let items: HashMap<_, _> = self
            .db
            .get_catalog_items_by_ids(&series.into_iter().collect::<Vec<_>>())
            .await?
            .into_iter()
            .map(|it| (it.id.clone(), it))
            .collect();
        let aliases = self.db.with_conn(|conn| tvdb_aliases(conn, None)).await?;
        let locations = SeriesLocations::load(&self.db).await?;
        let mut numbered_airings = HashMap::new();
        let mut source_nodes = HashMap::new();
        for file in files.values().chain(legacy.values().map(|(f, _)| f)) {
            let Some(owner) = items.get(&file.catalog_item_id) else {
                continue;
            };
            if dated_title(&file.path, owner, &locations).is_some() {
                continue;
            }
            let Some(pair) = numbered(&file.path, owner, &locations) else {
                continue;
            };
            if !source_nodes.contains_key(&owner.id) {
                source_nodes.insert(
                    owner.id.clone(),
                    self.db.list_catalog_nodes(&owner.id).await?,
                );
            }
            if let Some(key) = numbered_source(&source_nodes[&owner.id], pair).and_then(airing) {
                numbered_airings.insert(&file.id, key);
            }
        }
        let mut resolved = HashMap::new();
        for n in nodes {
            let Some(id) = marker(n) else {
                continue;
            };
            let Some(f) = files.get(id).or_else(|| {
                let (f, stamp) = legacy.get(id)?;
                (n.domain_meta[OBSERVED]["file_id"] == id
                    && n.domain_meta[OBSERVED]["stamp"] == *stamp
                    && n.domain_meta[OBSERVED]["sha256"].as_str()?.len() == 64)
                    .then_some(f)
            }) else {
                continue;
            };
            let (Some(owner), Some(target)) =
                (items.get(&f.catalog_item_id), items.get(&n.catalog_item_id))
            else {
                continue;
            };
            if n.node_kind != CatalogNodeKind::Episode
                || n.status != NodeStatus::Available
                || f.source_info_hash.is_some()
                || !same_series(owner, target, &aliases)
            {
                continue;
            }
            let matches = if let Some((date, title)) = dated_title(&f.path, owner, &locations) {
                if let Some(video) = reviewed_video(n).filter(|_| russian_archive(target)) {
                    // Use the same edition and release identity as the writer.
                    // A shifted upload day cannot invalidate a proven local file.
                    owner.id == target.id && archive_video(&f.path) == Some(video)
                } else {
                    dated_match(date, &title, owner, n)
                        || self
                            .archive_evidence(owner, target, n, &f.path, &locations)
                            .await
                }
            } else {
                airing(n).is_some_and(|key| numbered_airings.get(&f.id) == Some(&key))
            };
            if matches {
                resolved.insert(n.id.clone(), f.clone());
            }
        }
        Ok(resolved)
    }

    /// Exclusion only. Ambiguity, a pending integrity read, and an unbound file
    /// all prevent another grab. None of them establish episode availability.
    pub async fn youtube_local_coverage(
        &self,
        item: &CatalogItem,
        nodes: &[CatalogNode],
    ) -> Result<HashSet<String>> {
        if item.kind != MediaKind::Tv {
            return Ok(HashSet::new());
        }
        let aliases = self.db.with_conn(|conn| tvdb_aliases(conn, None)).await?;
        let locations = SeriesLocations::load(&self.db).await?;
        let owners: HashMap<_, _> = self
            .db
            .list_catalog_items(Some(MediaKind::Tv))
            .await?
            .into_iter()
            .filter(|source| {
                same_series(source, item, &aliases) && !separate_editions(source, item)
            })
            .map(|source| (source.id.clone(), source))
            .collect();
        let ids: Vec<_> = owners.keys().cloned().collect();
        let files = self.db.list_media_files_for_items(&ids).await?;
        let links = self.db.list_media_file_details_for_items(&ids).await?;
        let mut held: HashSet<_> = links
            .values()
            .flatten()
            .flat_map(|d| d.node_ids.iter().cloned())
            .collect();
        let mut matched = HashSet::new();
        let mut dates = HashMap::<NaiveDate, Vec<_>>::new();
        let mut archives = HashMap::<String, Vec<_>>::new();
        let mut numbers = HashMap::<String, HashSet<_>>::new();
        let russian = russian_archive(item);
        let mut local_ids = HashSet::new();
        for f in files {
            let Some(owner) = owners.get(&f.catalog_item_id) else {
                continue;
            };
            if russian && owner.id == item.id {
                if let Some(id) = archive_video(&f.path) {
                    local_ids.insert(id.to_owned());
                }
            }
            if let Some((date, title)) = dated_title(&f.path, owner, &locations) {
                if title.len() >= 60 {
                    archives
                        .entry(words(&title))
                        .or_default()
                        .push((owner, f.path));
                }
                dates.entry(date).or_default().push((title, owner));
            } else if let Some(pair) = numbered(&f.path, owner, &locations) {
                numbers.entry(owner.id.clone()).or_default().insert(pair);
            }
        }
        // If a shared provider imported a second schedule under a different
        // TVDB series, only the original episode may request a new download.
        // Preserve both entries and any prior bindings. A duplicate schedule
        // is never evidence that a local file exists.
        let mut originals = HashSet::new();
        for id in ids {
            let siblings;
            let eps = if id == item.id {
                nodes
            } else {
                siblings = self.db.list_catalog_nodes(&id).await?;
                &siblings
            };
            for n in eps
                .iter()
                .filter(|n| n.catalog_item_id == id && n.node_kind == CatalogNodeKind::Episode)
            {
                if aliases.get(&item.id).is_some_and(|a| a.contains(&id))
                    && n.domain_meta["sonarr_episode_id"]
                        .as_u64()
                        .is_some_and(|x| x > 0)
                    && n.domain_meta["tvdb_id"].as_u64().is_some_and(|x| x > 0)
                {
                    if let Some(key) = number(n).zip(airing(n)) {
                        originals.insert(key);
                    }
                }
                let mut covered = n.status == NodeStatus::Available
                    || (russian && reviewed_video(n).is_some_and(|id| local_ids.contains(id)))
                    || marker(n).is_some()
                    || !n.domain_meta["episode_file_id"].is_null()
                    || held.contains(&n.id)
                    || number(n).is_some_and(|pair| {
                        numbers.get(&id).is_some_and(|set| set.contains(&pair))
                    })
                    || n.air_or_release_at.is_some_and(|d| {
                        neighboring_dates(d.date_naive()).any(|day| {
                            dates.get(&day).is_some_and(|rows| {
                                rows.iter()
                                    .any(|(title, series)| dated_match(day, title, series, n))
                            })
                        })
                    });
                // A repeat may use a new video ID and upload day. An exact
                // title and known episode number can hold the acquisition,
                // but cannot grant availability without the dated proof.
                if !covered && russian && n.domain_meta["absolute_episode_number"].is_u64() {
                    covered = dates.values().flatten().any(|(title, owner)| {
                        owner.id == item.id
                            && Self::russian_youtube_episode(&item.title, n, title).is_some()
                    });
                }
                // Suppress a duplicate grab even before the archive's full
                // integrity check. A shifted date still requires sidecar proof.
                if !covered && !archives.is_empty() {
                    if let Some(files) = archives.get(&words(&n.title)) {
                        for (owner, path) in files {
                            if self
                                .archive_evidence(owner, &owners[&id], n, path, &locations)
                                .await
                            {
                                covered = true;
                                break;
                            }
                        }
                    }
                }
                if covered {
                    held.insert(n.id.clone());
                    if let Some(key) = airing(n) {
                        matched.insert(key);
                    }
                }
            }
        }
        if !originals.is_empty() {
            for node in nodes {
                if node.domain_meta["sonarr_episode_id"].is_null()
                    && node.domain_meta["tvdb_id"].is_null()
                    && node.domain_meta["tvmaze_episode_id"]
                        .as_u64()
                        .is_some_and(|x| x > 0)
                    && number(node)
                        .zip(airing(node))
                        .is_some_and(|key| originals.contains(&key))
                {
                    held.insert(node.id.clone());
                }
            }
        }
        Ok(nodes
            .iter()
            .filter(|n| {
                n.catalog_item_id == item.id
                    && n.node_kind == CatalogNodeKind::Episode
                    && (held.contains(&n.id) || airing(n).is_some_and(|key| matched.contains(&key)))
            })
            .map(|n| n.id.clone())
            .collect())
    }

    /// A first scan, a scan holding the lock, and an unfinished batch all
    /// suspend acquisition. Recheck coverage per target even after a full pass.
    pub async fn youtube_matching_pending(&self) -> bool {
        let Ok(scan) = self.dated_tv_scan.try_lock() else {
            return true;
        };
        scan.as_ref().is_none_or(|state| state.after.is_some())
    }

    pub async fn reconcile_dated_tv_files(&self) -> Result<usize> {
        Ok(self.scan_dated_tv_files(None).await?.unwrap_or(0))
    }

    /// Check one missing episode against its own edition's files. A completed
    /// scan can find a match or a gap. Callers must still recheck local coverage
    /// and reservations before acquiring anything.
    pub async fn reconcile_youtube_episode_files(
        &self,
        item_id: &str,
        node_id: &str,
    ) -> Result<bool> {
        Ok(self
            .scan_dated_tv_files(Some((item_id, Some(node_id))))
            .await?
            .is_some())
    }

    /// One bounded pass over one linked archive. Never touch siblings or
    /// advance the cursor of the normal library-wide scan.
    pub async fn reconcile_youtube_edition(&self, item_id: &str) -> Result<bool> {
        Ok(self
            .scan_dated_tv_files(Some((item_id, None)))
            .await?
            .is_some())
    }

    // None means the requested pass was not admitted or could not finish.
    async fn scan_dated_tv_files(
        &self,
        scope: Option<(&str, Option<&str>)>,
    ) -> Result<Option<usize>> {
        let guard = self.automation_guard(MediaKind::Tv);
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled
            || cfg.tv_automation_dry_run
            || (scope.is_some() && !cfg.youtube_tv_auto_download)
        {
            return Ok(None);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "match dated TV files")?;
        let Ok(mut next_scan) = self.dated_tv_scan.try_lock() else {
            return Ok(None);
        };
        let canary = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
        let (after, shows) = if let Some((id, _)) = scope {
            use monarr_arr::domains::youtube_identity::official_channels;
            let Some(item) = self.db.get_catalog_item(id).await? else {
                return Ok(None);
            };
            // Only a separate edition can safely exclude every sibling's files.
            if !russian_archive(&item)
                || (!canary.is_empty() && !canary.contains(&item.id))
                || !official_channels(&item, &self.db.list_external_ids(id).await?)
                    .is_ok_and(|links| !links.is_empty())
            {
                return Ok(None);
            }
            (None, vec![item])
        } else {
            if next_scan
                .as_ref()
                .is_some_and(|scan| Instant::now() < scan.next)
            {
                return Ok(None);
            }
            let after = next_scan.take().and_then(|scan| scan.after);
            (
                after,
                self.db.list_catalog_items(Some(MediaKind::Tv)).await?,
            )
        };
        let items: HashMap<_, _> = shows
            .into_iter()
            .filter(|i| i.monitored && !matches!(i.status.as_str(), "retired" | "unmonitored"))
            .map(|it| (it.id.clone(), it))
            .collect();
        if scope.is_some() && items.is_empty() {
            return Ok(None);
        }
        let scoped_owner = scope.map(|(id, _)| id.to_owned());
        let youtube_owners = json!(items
            .values()
            .filter(|c| Self::youtube_series(c))
            .map(|c| &c.id)
            .collect::<Vec<_>>())
        .to_string();
        let (videos, mut targets) = self
            .db
            .with_conn(move |conn| {
                let filter = if scoped_owner.is_some() {
                    "f.catalog_item_id=?1"
                } else {
                    "(f.path GLOB '*/Season ????/s????.e?????? - *'
                      OR f.catalog_item_id IN (SELECT value FROM json_each(?1)))"
                };
                let mut stmt = conn
                    .prepare_cached(&format!(
                        "SELECT f.id, f.catalog_item_id, f.path, r.media_file_id IS NOT NULL, d.node_ids_json FROM media_files f
                 JOIN catalog_items c ON c.id=f.catalog_item_id
                 LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
                 LEFT JOIN media_file_details d ON d.media_file_id=f.id
                 WHERE c.kind='tv' AND f.superseded=0 AND f.source_info_hash IS NULL
                   AND {filter}"
                    ))
                    .map_err(db_err)?;
                let files = stmt
                    .query_map([scoped_owner.as_ref().unwrap_or(&youtube_owners)], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, bool>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    })
                    .map_err(db_err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                if let Some(id) = scoped_owner {
                    return Ok((files, HashSet::from([id])));
                }
                // Include previously matched shows even when their videos disappeared.
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT DISTINCT catalog_item_id FROM catalog_nodes
                 WHERE node_kind='episode' AND instr(domain_meta_json,'\"dated_tv_file_id\"')>0",
                    )
                    .map_err(db_err)?;
                let stale = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_err)?
                    .collect::<std::result::Result<HashSet<_>, _>>()
                    .map_err(db_err)?;
                Ok((files, stale))
            })
            .await?;
        let aliases = if scope.is_some() {
            TvdbAliases::new()
        } else {
            self.db.with_conn(|conn| tvdb_aliases(conn, None)).await?
        };
        let locations = SeriesLocations::load(&self.db).await?;
        let mut by_date = HashMap::<NaiveDate, Vec<_>>::new();
        let mut archives = HashMap::<String, Vec<_>>::new();
        let mut owners = HashSet::new();
        let mut source_nodes = HashMap::new();
        let mut native = HashSet::new();
        let mut bindings = HashMap::new();
        let mut conflicts = Vec::new();
        for (fid, owner, path, has_revision, linked) in videos {
            let Some(source) = items.get(&owner) else {
                continue;
            };
            let bound = linked.filter(|raw| raw != "[]");
            let (date, title, pair) = if let Some((date, title)) =
                dated_title(Path::new(&path), source, &locations)
            {
                if let Some(ids) = bound {
                    // A secondary location conveys no authority to clear an
                    // existing Sonarr file binding.
                    if scope.is_some()
                        || Path::new(&path).parent().and_then(Path::parent)
                            != Some(source.root_path.as_path())
                        || has_revision
                        || (!canary.is_empty() && !canary.contains(&owner))
                    {
                        continue;
                    }
                    let Some(ep) = mistaken_episode(Path::new(&path), &fid, source, &ids) else {
                        continue;
                    };
                    if !source_nodes.contains_key(&owner) {
                        source_nodes
                            .insert(owner.clone(), self.db.list_catalog_nodes(&owner).await?);
                    }
                    if let Some(node) =
                        numbered_source(&source_nodes[&owner], (1, ep)).filter(|n| {
                            serde_json::from_str::<Vec<String>>(&ids).ok().as_deref()
                                == Some(std::slice::from_ref(&n.id))
                                && contradictory_import(n, &fid, date, &title)
                        })
                    {
                        conflicts.push((fid, path, source, node.clone()));
                    }
                    continue;
                }
                (date, title, None)
            } else if let Some(pair) = numbered(Path::new(&path), source, &locations) {
                // Interpret SxxExx in the owning series first. A sibling may
                // reuse it only for the same title and air date.
                if !source_nodes.contains_key(&owner) {
                    source_nodes.insert(owner.clone(), self.db.list_catalog_nodes(&owner).await?);
                }
                let Some(n) = numbered_source(&source_nodes[&owner], pair) else {
                    continue;
                };
                if let Some(ids) = bound {
                    if serde_json::from_str::<Vec<String>>(&ids).ok().as_deref()
                        != Some(std::slice::from_ref(&n.id))
                    {
                        continue;
                    }
                    bindings.insert(fid.clone(), (n.id.clone(), n.updated_at.to_rfc3339()));
                }
                let Some((date, title)) = airing(n) else {
                    continue;
                };
                (date, title, Some(pair))
            } else {
                continue;
            };
            if has_revision {
                native.insert(fid.clone());
            }
            if owners.insert(owner) {
                targets.extend(
                    items
                        .values()
                        .filter(|it| same_series(source, it, &aliases))
                        .map(|i| i.id.clone()),
                );
            }
            by_date
                .entry(date)
                .or_default()
                .push((fid, source, title, path, pair));
        }
        let mut reviewed = HashMap::new();
        for candidate in by_date.values().flatten().filter(|v| v.4.is_none()) {
            if russian_archive(candidate.1) {
                if let Some(id) = archive_video(Path::new(&candidate.3)) {
                    reviewed
                        .entry((&candidate.1.id, id))
                        .and_modify(|v| *v = None)
                        .or_insert(Some(candidate));
                }
            }
            archives
                .entry(words(&candidate.2))
                .or_default()
                .push(candidate);
        }
        let mut proposals = Vec::new();
        let mut used = HashMap::new();
        let mut ambiguous = HashSet::new();
        let mut conflicting_dates = HashSet::new();
        let now = Utc::now();
        for target in targets {
            if !canary.is_empty() && !canary.contains(&target) {
                continue;
            }
            let Some(item) = items.get(&target) else {
                continue;
            };
            let nodes = self.db.list_catalog_nodes(&target).await?;
            if let Some((id, Some(requested))) = scope {
                if !nodes.iter().any(|n| {
                    n.id == requested
                        && n.catalog_item_id == id
                        && n.node_kind == CatalogNodeKind::Episode
                        && n.monitored
                        && matches!(n.status, NodeStatus::Wanted | NodeStatus::Missing)
                        && n.domain_meta[KEY].is_null()
                        && n.domain_meta["episode_file_id"].is_null()
                        && number(n).is_some()
                        && airing(n).is_some()
                        && n.air_or_release_at.is_some_and(|at| at <= now)
                        && n.parent_node_id.as_ref().is_none_or(|parent| {
                            nodes.iter().any(|p| {
                                &p.id == parent
                                    && p.monitored
                                    && p.status != NodeStatus::Unmonitored
                                    && matches!(
                                        p.node_kind,
                                        CatalogNodeKind::Season | CatalogNodeKind::Special
                                    )
                            })
                        })
                }) {
                    return Ok(None);
                }
            }
            for node in nodes {
                if node.node_kind != CatalogNodeKind::Episode || !node.monitored {
                    continue;
                }
                let old = marker(&node);
                if old.is_none() && !matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                {
                    continue;
                }
                // The same publisher can release a localized upload years after
                // broadcast. Require its exact reviewed ID in this root. Keep the
                // usual conflict, revision and transactional admission checks.
                let review = russian_archive(item)
                    .then(|| reviewed_video(&node))
                    .flatten();
                let (no_direct_match, mut matched) = if let Some(id) = review {
                    let file = reviewed
                        .get(&(&item.id, id))
                        .copied()
                        .flatten()
                        .filter(|_| node.air_or_release_at.is_some_and(|d| d <= now));
                    (false, file)
                } else {
                    let mut matches = node
                        .air_or_release_at
                        .filter(|d| *d <= now)
                        .into_iter()
                        .flat_map(|d| neighboring_dates(d.date_naive()))
                        .flat_map(|day| {
                            by_date
                                .get(&day)
                                .into_iter()
                                .flatten()
                                .map(move |v| (day, v))
                        })
                        .filter_map(|(day, candidate)| {
                            let (file_id, source, title, _, pair) = candidate;
                            if separate_editions(source, item) && old != Some(file_id.as_str()) {
                                return None;
                            }
                            (same_series(source, item, &aliases)
                                && match pair {
                                    Some(_) => airing(&node).is_some_and(|(aired, text)| {
                                        aired == day && text == *title
                                    }),
                                    None => dated_match(day, title, source, &node),
                                })
                            .then_some(candidate)
                        });
                    // Two copies can legitimately exist under separate aliases.
                    // Prefer a single exact copy on this item's own root only if
                    // every competing sibling also identifies the full airing.
                    let first = matches.next();
                    let matched = first.and_then(|first| {
                        let Some(second) = matches.next() else {
                            return Some(first);
                        };
                        let mut local = None;
                        let title = words(&node.title);
                        for candidate in [first, second].into_iter().chain(matches) {
                            let (_, source, label, _, pair) = candidate;
                            if pair.is_none() && words(label) != title {
                                return None;
                            }
                            if source.id == item.id
                                && Path::new(&candidate.3).starts_with(&item.root_path)
                                && local.replace(candidate).is_some()
                            {
                                return None;
                            }
                        }
                        local
                    });
                    (first.is_none(), matched)
                };
                // Never resolve a contested date or choose between multiple
                // uploads of the same title by looking at the sidecar.
                if no_direct_match && node.air_or_release_at.is_some_and(|t| t <= now) {
                    if let Some(rows) = archives.get(&words(&node.title)) {
                        let mut related = rows.iter().copied().filter(|v| {
                            same_series(v.1, item, &aliases)
                                && (!separate_editions(v.1, item) || old == Some(v.0.as_str()))
                        });
                        if let (Some(candidate), None) = (related.next(), related.next()) {
                            if self
                                .archive_evidence(
                                    candidate.1,
                                    item,
                                    &node,
                                    Path::new(&candidate.3),
                                    &locations,
                                )
                                .await
                            {
                                matched = Some(candidate);
                            }
                        }
                    }
                }
                if let Some((id, ..)) = matched {
                    let key = airing(&node);
                    if let Some(prior) = used.insert(id, key.clone()) {
                        if prior != key {
                            ambiguous.insert(id);
                            if prior.as_ref().map(|v| v.0) != key.as_ref().map(|v| v.0) {
                                conflicting_dates.insert(id);
                            }
                        }
                    }
                }
                // Keep all same-series comparisons above to detect a file claimed
                // by competing episodes. Only prove and publish the selected one.
                if let Some((_, Some(requested))) = scope {
                    if node.id != requested {
                        continue;
                    }
                    if !no_direct_match && matched.is_none() {
                        return Ok(None);
                    }
                }
                if old.is_some() || matched.is_some() {
                    proposals.push((node, item, matched));
                }
            }
        }
        // Keep aliases contiguous and advance past attempted proofs even if a
        // source is inaccessible or rejected at commit. Retry them next pass.
        proposals.sort_by_key(|(_, _, candidate)| candidate.map(|(id, ..)| id));
        let ids: HashSet<_> = proposals
            .iter()
            .filter_map(|(_, _, candidate)| candidate.map(|(id, ..)| id.clone()))
            .collect();
        // Cheap revision stamps filter missing/changed files before assigning the
        // bounded full-proof budget. One proof serves all aliases for that video.
        let (native_ids, mut legacy_ids): (Vec<_>, Vec<_>) =
            ids.into_iter().partition(|id| native.contains(id));
        legacy_ids.extend(conflicts.iter().map(|(id, ..)| id.clone()));
        let valid = self.db.monarr_revision_badges(&native_ids).await?;
        let legacy = self.legacy_observations(&legacy_ids).await?;
        let mut proofs = HashMap::new();
        let mut attempts = HashSet::new();
        let mut pending = false;
        let mut changed = 0;
        let proof_required = !proposals.is_empty();
        for (id, path, source, node) in conflicts {
            let Some((file, stamp)) = legacy.get(&id).filter(|(file, _)| {
                file.catalog_item_id == source.id && file.path == Path::new(&path)
            }) else {
                continue;
            };
            let _lock = self.lock_item_dispatch(&source.id).await;
            self.verify_automation_guard(guard, &source.id, std::slice::from_ref(&node.id))
                .await?;
            changed += self
                .release_legacy_conflict(node, source, file.clone(), stamp.clone())
                .await?;
        }
        for (node, item, candidate) in proposals {
            let old = marker(&node);
            // A shorter, same-day catalog title that is also a prefix of
            // the full upload must not invalidate the exact title. Keep the
            // shorter row held by local coverage, without counting it twice.
            let candidate = candidate.filter(|(id, _, raw, _, pair)| {
                (!ambiguous.contains(id)
                    || (!conflicting_dates.contains(id)
                        && pair.is_none()
                        && words(raw) == words(&node.title)))
                    && node.domain_meta["episode_file_id"].is_null()
                    && matches!(
                        node.status,
                        NodeStatus::Wanted | NodeStatus::Missing | NodeStatus::Available
                    )
            });
            let mut proof = None;
            if let Some((id, src, _, path, _)) = candidate {
                let file = Path::new(path);
                let previous = &node.domain_meta[OBSERVED];
                if !valid.contains_key(id) && !legacy.contains_key(id) {
                    // An offline mount is not a deletion. Release only a missing
                    // file whose parent directory remains accessible.
                    if old != Some(id)
                        || !matches!(tokio::fs::try_exists(file).await, Ok(false))
                        || !tokio::fs::metadata(file.parent().expect("dated path has parent"))
                            .await
                            .is_ok_and(|m| m.is_dir())
                    {
                        continue;
                    }
                } else {
                    if old == Some(id)
                        && node.status == NodeStatus::Available
                        && (valid.contains_key(id)
                            || legacy
                                .get(id)
                                .is_some_and(|(_, stamp)| previous["stamp"] == *stamp))
                    {
                        continue;
                    }
                    if !proofs.contains_key(id) {
                        if after.as_ref().is_some_and(|start| id <= start) || attempts.contains(id)
                        {
                            continue;
                        }
                        if attempts.len() >= PROOF_BATCH {
                            pending = true;
                            continue;
                        }
                        attempts.insert(id);
                        let result = if let Some((entry, stamp)) = legacy.get(id) {
                            self.db.capture_file_revision(entry).await.map(|revision| {
                                Some(Proof {
                                    file: entry.clone(),
                                    revision,
                                    observation: Some(stamp.clone()),
                                    bound_node: bindings.get(id).cloned(),
                                })
                            })
                        } else {
                            self.db.verified_media_file_revision(id).await.map(|pair| {
                                pair.map(|(file, revision)| Proof {
                                    file,
                                    revision,
                                    observation: None,
                                    bound_node: bindings.get(id).cloned(),
                                })
                            })
                        };
                        match result {
                            Ok(Some(p))
                                if p.file.catalog_item_id == src.id && p.file.path == file =>
                            {
                                proofs.insert(id, p);
                            }
                            Ok(_) | Err(MonarrError::Io(_)) => continue,
                            Err(MonarrError::Policy(reason))
                                if reason == "media revision unavailable" =>
                            {
                                continue
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    proof = proofs.get(id).cloned();
                    // Never silently accept an in-place replacement of observed bytes.
                    if previous["file_id"] == *id
                        && previous["sha256"].as_str().is_some_and(|prior| {
                            proof.as_ref().is_some_and(|p| p.revision.sha256() != prior)
                        })
                    {
                        proof = None;
                    }
                }
            }
            if proof.is_none() && old.is_none() {
                continue;
            }
            let _dispatch = self.lock_item_dispatch(&item.id).await;
            self.verify_automation_guard(guard, &item.id, std::slice::from_ref(&node.id))
                .await?;
            let alternate = proof.as_ref().is_some_and(|p| {
                aliases
                    .get(&p.file.catalog_item_id)
                    .is_some_and(|ids| ids.contains(&item.id))
            });
            changed += self.publish_dated_match(node, proof, alternate).await?;
        }
        if let Some((_, None)) = scope {
            return Ok((!pending).then_some(changed));
        }
        if scope.is_some() {
            return Ok((!pending && (!proof_required || changed == 1)).then_some(changed));
        }
        *next_scan = Some(Scan {
            next: Instant::now() + Duration::from_secs(if pending { 10 } else { 15 * 60 }),
            after: if pending {
                attempts.into_iter().max().cloned()
            } else {
                None
            },
        });
        Ok(Some(changed))
    }

    // Release only the two contradictory Sonarr references. Preserve the
    // media row, original owner, bytes and the prior assignment for review.
    async fn release_legacy_conflict(
        &self,
        node: CatalogNode,
        item: &CatalogItem,
        file: MediaFileEntry,
        stamp: String,
    ) -> Result<usize> {
        let root = item.root_path.to_string_lossy().into_owned();
        self.db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let now = Utc::now().to_rfc3339();
            let count = tx.execute(
                "UPDATE catalog_nodes AS n
                 SET status='wanted',cutoff_met=0,updated_at=:now,
                     domain_meta_json=json_set(json_remove(n.domain_meta_json,'$.episode_file_id'),
                       '$.dated_tv_conflict',json_object('reason','sonarr_video_id_episode_suffix',
                          'episode_file_id',f.id,'path',f.path,'node_ids',json(d.node_ids_json),
                          'status',n.status,'cutoff_met',n.cutoff_met,'node_updated_at',n.updated_at,
                          'details_updated_at',d.updated_at,'released_at',:now))
                 FROM media_files f JOIN media_file_details d ON d.media_file_id=f.id
                      JOIN catalog_items c ON c.id=f.catalog_item_id
                 WHERE n.id=:node AND n.catalog_item_id=:owner AND n.node_kind='episode'
                   AND n.status='available' AND n.updated_at=:updated AND n.monitored=1
                   AND n.index_number=1 AND n.secondary_index=:ep AND n.title=:title
                   AND n.air_or_release_at=:air AND json_extract(n.domain_meta_json,'$.episode_file_id')=:file
                   AND json_type(n.domain_meta_json,'$.manual_override') IS NULL
                   AND json_type(n.domain_meta_json,'$.dated_tv_file_id') IS NULL
                   AND json_type(n.domain_meta_json,'$.dated_tv_conflict') IS NULL
                   AND EXISTS(SELECT 1 FROM catalog_nodes s WHERE s.id=n.parent_node_id
                       AND s.node_kind='season' AND s.catalog_item_id=c.id AND s.monitored=1
                       AND s.status!='unmonitored' AND s.index_number=1)
                   AND c.kind='tv' AND c.id=:owner AND c.root_path=:root AND c.monitored=1
                   AND c.status NOT IN ('retired','unmonitored')
                   AND json_type(c.metadata_json,'$.manual_override') IS NULL
                   AND f.id=:file AND f.path=:path AND f.dev=:dev AND f.ino=:ino AND f.size_bytes=:size
                   AND f.superseded=0 AND f.source_info_hash IS NULL AND d.node_ids_json=json_array(n.id)
                   AND NOT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id=f.id)
                   AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings b WHERE b.media_file_id=f.id
                        OR b.catalog_node_id=n.id OR (b.dev=f.dev AND b.ino=f.ino))
                   AND NOT EXISTS(SELECT 1 FROM transfer_bindings b,json_each(b.node_ids_json) j
                        WHERE b.catalog_item_id=c.id AND j.value=n.id)
                   AND NOT EXISTS(SELECT 1 FROM media_files other JOIN media_file_details od
                        ON od.media_file_id=other.id,json_each(od.node_ids_json) j
                        WHERE other.catalog_item_id=c.id AND other.id!=f.id AND j.value=n.id)
                   AND NOT EXISTS(SELECT 1 FROM catalog_nodes e WHERE e.catalog_item_id=c.id
                        AND e.id!=n.id AND (json_extract(e.domain_meta_json,'$.episode_file_id')=f.id
                        OR json_extract(e.domain_meta_json,'$.dated_tv_file_id')=f.id))",
                named_params!{
                    ":node":node.id, ":owner":node.catalog_item_id, ":now":now,
                    ":updated":node.updated_at.to_rfc3339(),":ep":node.secondary_index,":title":node.title,
                    ":air":node.air_or_release_at.map(|v|v.to_rfc3339()),":root":root,
                    ":file":file.id,":path":file.path.to_string_lossy(),":dev":file.dev as i64,
                    ":ino":file.ino as i64,":size":file.size_bytes as i64
                }
            ).map_err(db_err)?;
            if count != 1 || observation(&file).as_ref() != Some(&stamp) {
                return Ok(0);
            }
            if tx.execute(
                "UPDATE media_file_details SET node_ids_json='[]',updated_at=?1
                 WHERE media_file_id=?2 AND node_ids_json=json_array(?3)",
                params![now,file.id,node.id],
            ).map_err(db_err)? != 1 {
                return Ok(0);
            }
            refresh_coverage(&tx, &node.catalog_item_id)?;
            tx.commit().map_err(db_err)?;
            Ok(1)
        }).await
    }

    async fn publish_dated_match(
        &self,
        node: CatalogNode,
        proof: Option<Proof>,
        alternate: bool,
    ) -> Result<usize> {
        self.db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            let active:bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM media_files f
                 JOIN media_file_details d ON d.media_file_id=f.id, json_each(d.node_ids_json) j
                 WHERE f.catalog_item_id=?1 AND f.superseded=0 AND j.value=?2)",
                params![node.catalog_item_id, node.id], |r| r.get(0)
            ).map_err(db_err)?;
            let mut meta = node.domain_meta.clone();
            let Some(obj) = meta.as_object_mut() else {return Ok(0);};
            let status = if let Some(Proof {file, revision,observation,bound_node}) = proof.filter(|_| !active) {
                // Only the episode receives an availability link. No transfer or file
                // owner is created, reassigned, or made eligible for a delete.
                if alternate && tvdb_aliases(&tx,Some((&file.catalog_item_id,&node.catalog_item_id)))?.is_empty() {
                    return Ok(0);
                }
                let admitted:bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM media_files f
                     JOIN catalog_items c ON c.id=f.catalog_item_id
                     LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
                     LEFT JOIN media_file_details d ON d.media_file_id=f.id
                     WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3 AND f.superseded=0
                       AND f.source_info_hash IS NULL AND c.kind='tv' AND c.monitored=1
                       AND ((?6 AND r.media_file_id IS NULL) OR (NOT ?6 AND lower(hex(r.sha256))=?4))
                       AND f.dev=?7 AND f.ino=?8 AND f.size_bytes=?9
                       AND ((?10 IS NULL AND (d.media_file_id IS NULL OR d.node_ids_json='[]')) OR
                         EXISTS(SELECT 1 FROM catalog_nodes n JOIN json_each(d.node_ids_json) j ON j.value=n.id
                         WHERE n.catalog_item_id=?2 AND n.node_kind='episode' AND json_array_length(d.node_ids_json)=1
                             AND n.id=?10 AND n.updated_at=?11))
                       AND NOT EXISTS (SELECT 1 FROM external_ids a
                           JOIN external_ids b ON a.scheme=b.scheme
                           WHERE a.catalog_item_id=?2 AND b.catalog_item_id=?5 AND ?2!=?5
                             AND a.scheme IN ('tvdb','imdb','tmdb','tv_maze') AND a.value!=b.value
                             AND NOT EXISTS (SELECT 1 FROM external_ids x JOIN external_ids y
                               ON x.scheme=y.scheme AND x.value=y.value WHERE x.catalog_item_id=?2
                               AND y.catalog_item_id=?5 AND x.scheme=a.scheme)))",
                    params![file.id, file.catalog_item_id, file.path.to_string_lossy(),
                            revision.sha256(), node.catalog_item_id, observation.is_some(),
                            file.dev as i64, file.ino as i64,file.size_bytes as i64, bound_node.as_ref().map(|p|&p.0),bound_node.as_ref().map(|p|&p.1)],
                    |r| r.get(0)
                ).map_err(db_err)?;
                if !admitted || revision.check_current(&file).is_err() {return Ok(0);}
                if let Some(stamp) = observation {
                    obj.insert(OBSERVED.into(),json!({"file_id":file.id,"stamp":stamp,"sha256":revision.sha256()}));
                } else {obj.remove(OBSERVED);}
                obj.insert(KEY.into(), file.id.into());
                "available"
            } else {
                if obj.remove(KEY).is_none() {return Ok(0);}
                // Keep the last digest for an in-place replacement, even after a
                // missing-file interval. This never grants playback permission.
                if !active && node.status == NodeStatus::Available && node.domain_meta["episode_file_id"].is_null() {
                    "wanted"
                } else {
                    node.status.as_str()
                }
            };
            let count = tx.execute(
                "UPDATE catalog_nodes SET domain_meta_json=?1,status=?2,updated_at=?3
                 WHERE id=?4 AND catalog_item_id=?5 AND status=?6 AND monitored=1
                   AND updated_at=?7 AND node_kind='episode'
                   AND EXISTS (SELECT 1 FROM catalog_items WHERE id=?5 AND monitored=1 AND kind='tv')",
                params![meta.to_string(), status, Utc::now().to_rfc3339(), node.id,
                        node.catalog_item_id, node.status.as_str(), node.updated_at.to_rfc3339()]
            ).map_err(db_err)?;
            if count > 0 {
                refresh_coverage(&tx,&node.catalog_item_id)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(count)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::{
        config::{ExternalClientsConfig, MediaConfig},
        EventBus, ImportMode,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use serde_json::json;

    fn manager() -> Result<(tempfile::TempDir, Database, MediaManager)> {
        let tmp = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let bus = EventBus::default();
        let cfg = MediaConfig {
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            tv_root: tmp.path().to_owned(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), bus.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            bus,
        );
        Ok((tmp, db, mgr))
    }
    fn owned(item: &CatalogItem, title: &str) -> Result<MediaFileEntry> {
        let season = item.root_path.join("Season 2020");
        std::fs::create_dir_all(&season)?;
        let path = season.join(format!("s2020.e121701 - {title} [Z0Qu4mje6YE].mp4"));
        std::fs::write(&path, b"dated video")?;
        Ok(MediaFileEntry::discovered(
            &item.id,
            path.clone(),
            &path.metadata()?,
        ))
    }

    fn episode(item: &CatalogItem, title: &str) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: format!("{}-episode", item.id),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(7),
            secondary_index: Some(11),
            title: title.to_owned(),
            monitored: true,
            air_or_release_at: Some("2020-12-17T00:00:00Z".parse().unwrap()),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({"runtime":7}),
            created_at: now,
            updated_at: now,
        }
    }

    fn show(root: &Path, title: &str, meta: serde_json::Value) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: title.to_owned(),
            kind: MediaKind::Tv,
            title: title.to_owned(),
            root_path: root.join(title),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            status: "partial".into(),
            metadata_json: meta,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn reviewed_edition_holds_and_proves_shifted_archive_once() -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let ru = show(tmp.path(), "Winter (RU)", json!({"is_youtube":true}));
        let file = owned(&ru, "Снег (Серия 3)")?;
        db.register_discovered_media(std::slice::from_ref(&ru), vec![file.clone()])
            .await?;
        let mut cfg = mgr.media_cfg();
        cfg.youtube_tv_auto_download = true;
        mgr.update_media_config(cfg);
        let channel = "UCAAAAAAAAAAAAAAAAAAAAAA";
        mgr.add_external_id(monarr_core::ExternalIdRef {
            catalog_item_id: ru.id.clone(),
            scheme: monarr_core::ExternalIdScheme::YouTubeChannel,
            value: channel.into(),
        })
        .await?;
        let mut node = episode(&ru, "Снег");
        node.air_or_release_at = Some("2017-01-01T00:00:00Z".parse().unwrap());
        node.domain_meta["edition_upload"] = json!({"season":7,"episode":11,"title":"Снег",
            "video_id":"Z0Qu4mje6YE","channel_id":channel});
        db.upsert_catalog_node(&node).await?;
        assert!(mgr
            .youtube_local_coverage(&ru, std::slice::from_ref(&node))
            .await?
            .contains(&node.id));
        assert!(mgr.reconcile_youtube_edition(&ru.id).await?);
        let rows = db.list_catalog_nodes(&ru.id).await?;
        assert_eq!(marker(&rows[0]), Some(file.id.as_str()));
        assert_eq!(rows[0].status, NodeStatus::Available);
        assert!(mgr.reconcile_youtube_edition(&ru.id).await?);
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 0);
        let links = mgr.current_episode_files(&ru.id).await?;
        assert_eq!(links[&file.id], vec![node.id.clone()]);
        let mut stale = rows[0].clone();
        stale.domain_meta["edition_upload"]["video_id"] = json!("xxxxxxxxxxx");
        assert!(mgr.dated_tv_aliases(&[stale]).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn linked_russian_episode_is_held_once_and_never_added_to_the_other_edition() -> Result<()>
    {
        let (tmp, db, mgr) = manager()?;
        let ru = show(
            tmp.path(),
            "Masha and the Bear (RU)",
            json!({"is_youtube":true}),
        );
        let original = show(tmp.path(), "Masha and the Bear", json!({"tvdb_id":136401}));
        let title = "Городские джунгли";
        let mut node = episode(&ru, title);
        node.domain_meta["absolute_episode_number"] = json!(172);
        let upload = "Маша и Медведь 💥 НОВАЯ СЕРИЯ 2020 💥 Городские джунгли (Серия １７２) Masha and the Bear";
        let file = owned(&ru, upload)?;
        let alternate = file
            .path
            .with_file_name(format!("s2020.e1217 - {upload} [abcdefghijk].mp4"));
        let (day, label) = dated_title(&alternate, &ru, &SeriesLocations::default()).unwrap();
        assert!(dated_match(day, &label, &ru, &node));
        assert!(!dated_match(
            day,
            &format!("{upload} Коллекция"),
            &ru,
            &node
        ));
        assert!(!dated_match(
            day,
            &upload.replace("１７２", "１７３"),
            &ru,
            &node
        ));
        let mut snow = episode(&ru, "Как снег на голову");
        snow.id = "ru-snow".into();
        snow.secondary_index = Some(12);
        snow.domain_meta["absolute_episode_number"] = json!(194);
        let snow_path = file.path.with_file_name(
            "s2020.e1217 - Маша и Медведь 💥 Как снег на голову (Серия １９４) Masha and the Bear [abcdefghijk].mp4",
        );
        std::fs::write(&snow_path, b"numbered premiere")?;
        let local = MediaFileEntry::discovered(&ru.id, snow_path.clone(), &snow_path.metadata()?);
        db.register_discovered_media(
            &[ru.clone(), original.clone()],
            vec![file.clone(), local.clone()],
        )
        .await?;
        let sibling = episode(&original, title);
        let mut gap = episode(&ru, "Сказка о потерянном времени");
        gap.id = "ru-gap".into();
        gap.secondary_index = Some(13);
        db.upsert_catalog_nodes_batch(&[node.clone(), sibling.clone(), snow.clone(), gap.clone()])
            .await?;
        let mut shifted = node.clone();
        shifted.air_or_release_at = Some("2020-12-14T00:00:00Z".parse().unwrap());
        assert!(!dated_match(day, &label, &ru, &shifted));
        assert!(mgr
            .youtube_local_coverage(&ru, &[shifted])
            .await?
            .contains(&node.id));
        assert_eq!(
            mgr.youtube_local_coverage(&ru, std::slice::from_ref(&node))
                .await?,
            HashSet::from([node.id.clone()])
        );
        assert!(mgr
            .youtube_local_coverage(&original, &[sibling])
            .await?
            .is_empty());

        let mut cfg = mgr.media_cfg();
        cfg.youtube_tv_auto_download = true;
        mgr.update_media_config(cfg);
        assert!(
            !mgr.reconcile_youtube_episode_files(&ru.id, &snow.id)
                .await?
        );
        mgr.add_external_id(monarr_core::ExternalIdRef {
            catalog_item_id: ru.id.clone(),
            scheme: monarr_core::ExternalIdScheme::YouTubeChannel,
            value: "UCAAAAAAAAAAAAAAAAAAAAAA".into(),
        })
        .await?;
        let due = Instant::now() + Duration::from_secs(600);
        {
            let mut cursor = mgr.dated_tv_scan.lock().await;
            *cursor = Some(Scan {
                next: due,
                after: Some("suspended".into()),
            });
            assert!(
                !mgr.reconcile_youtube_episode_files(&ru.id, &snow.id)
                    .await?
            );
        }
        assert!(mgr.reconcile_youtube_episode_files(&ru.id, &gap.id).await?);
        assert!(
            mgr.reconcile_youtube_episode_files(&ru.id, &snow.id)
                .await?
        );
        assert!(mgr.youtube_matching_pending().await);
        let rows = db.list_catalog_nodes(&ru.id).await?;
        assert_eq!(
            marker(rows.iter().find(|n| n.id == snow.id).unwrap()),
            Some(local.id.as_str())
        );
        assert!(rows
            .iter()
            .filter(|n| n.id != snow.id)
            .all(|n| n.status == NodeStatus::Wanted));
        assert!(
            !mgr.reconcile_youtube_episode_files(&ru.id, &snow.id)
                .await?
        );
        let cursor = mgr.dated_tv_scan.lock().await.take().unwrap();
        assert_eq!(cursor.next, due);
        assert_eq!(cursor.after.as_deref(), Some("suspended"));
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert_eq!(
            db.list_catalog_nodes(&original.id).await?[0].status,
            NodeStatus::Wanted
        );
        let rows = db.list_catalog_nodes(&ru.id).await?;
        assert_eq!(
            marker(rows.iter().find(|n| n.id == node.id).unwrap()),
            Some(file.id.as_str())
        );
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn dated_tv_matches_verified_sibling_and_duplicates_without_changing_ownership(
    ) -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let show = |title, meta| show(tmp.path(), title, meta);
        let ru = show("Masha and the Bear (RU)", json!({}));
        let original = show("Masha and the Bear", json!({"tvdb_id":136401}));
        let ms = show(
            "Ms Rachel",
            json!({"tvdb_id":433067,"tmdb_id":255552,"network":"YouTube"}),
        );
        let duplicate = show("Ms Rachel - Songs for Littles", ms.metadata_json.clone());
        let conflict = show("Another show", json!({"tvdb_id":1,"tmdb_id":255552}));
        let a = owned(
            &ru,
            "Маша и Медведь 💥 Как снег на голову (Серия １９４) Masha and the Bear",
        )?;
        let b = owned(
            &ms,
            "Educational Videos for Toddlers - Farm Animals & Colors",
        )?;
        let teaser = owned(
            &ms,
            "Preview - Educational Videos for Toddlers - Farm Animals & Colors",
        )?;
        db.register_discovered_media(
            &[
                ru,
                original.clone(),
                ms.clone(),
                duplicate.clone(),
                conflict.clone(),
            ],
            vec![a.clone(), b.clone(), teaser],
        )
        .await?;
        let title = "Educational Videos for Toddlers - Farm Animals & Colors";
        let mut wrong_date = episode(&original, "Как снег на голову");
        wrong_date.id = "other-date".into();
        wrong_date.air_or_release_at = Some("2020-12-18T00:00:00Z".parse().unwrap());
        db.upsert_catalog_nodes_batch(&[
            episode(&original, "Как снег на голову"),
            wrong_date,
            episode(&ms, title),
            episode(&duplicate, title),
            episode(&conflict, title),
        ])
        .await?;
        // An imported title may retain an extra provider alias in external_ids.
        db.with_conn(|conn| {
            conn.execute_batch("INSERT INTO external_ids(id,catalog_item_id,scheme,value) VALUES
               ('r1','Ms Rachel','tvdb','433067'),('r2','Ms Rachel - Songs for Littles','tvdb','433067'),
               ('r3','Ms Rachel - Songs for Littles','tvdb','888888')").map_err(db_err)
        }).await?;
        let mut same_airing = episode(&ms, title);
        same_airing.id = "same-airing".into();
        same_airing.secondary_index = Some(12);
        db.upsert_catalog_nodes_batch(&[same_airing]).await?;
        let held = mgr
            .youtube_local_coverage(&ms, &db.list_catalog_nodes(&ms.id).await?)
            .await?;
        assert_eq!(held.len(), 2);
        assert!(mgr
            .youtube_local_coverage(&conflict, &db.list_catalog_nodes(&conflict.id).await?)
            .await?
            .is_empty());
        assert!(mgr.youtube_matching_pending().await);
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 4);
        assert!(!mgr.youtube_matching_pending().await);
        let nodes = db.list_catalog_nodes_for_kind(MediaKind::Tv).await?;
        let aliases = mgr.dated_tv_aliases(&nodes).await?;
        assert_eq!(aliases.len(), 4);
        assert_eq!(aliases["same-airing"].id, b.id);
        assert_eq!(aliases["Masha and the Bear-episode"].id, a.id);
        assert_eq!(aliases["Ms Rachel-episode"].id, b.id);
        assert_eq!(aliases["Ms Rachel - Songs for Littles-episode"].id, b.id);
        assert_eq!(db.list_wanted_missing_tv_nodes().await?.len(), 2);
        assert_eq!(
            mgr.series_detail(&duplicate.id).await?["seasons"][0]["episodes"][0]["file"]
                ["catalog_item_id"],
            ms.id
        );
        assert!(db
            .list_media_files(Some(duplicate.id.clone()))
            .await?
            .is_empty());
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 0);
        std::fs::remove_file(&a.path)?;
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert_eq!(db.list_wanted_missing_tv_nodes().await?.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn alternate_tvdb_rows_need_the_shared_channel_and_matching_provider_evidence(
    ) -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let first = show(
            tmp.path(),
            "Blippi",
            json!({"network":"YouTube","tvdb_id":322673,"tmdb_id":125760,"imdb_id":"tt6594882"}),
        );
        let mut other = show(tmp.path(), "Adventures", first.metadata_json.clone());
        other.metadata_json["tvdb_id"] = json!(419429);
        let title = "Explore A Backhoe with Blippi";
        let f = owned(&first, title)?;
        db.register_discovered_media(&[first.clone(), other.clone()], vec![f.clone()])
            .await?;
        let eps = vec![episode(&other, title)];
        db.upsert_catalog_nodes_batch(&eps).await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO external_ids(id,catalog_item_id,scheme,value) VALUES
           ('t1','Blippi','tvdb','322673'),('t2','Adventures','tvdb','419429'),
           ('y1','Blippi','youtube_channel','UCAAAAAAAAAAAAAAAAAAAAAA'),
           ('y2','Adventures','youtube_channel','UCAAAAAAAAAAAAAAAAAAAAAA'),
           ('m1','Blippi','tvmaze','60848'),('m2','Adventures','tvmaze','60848')",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(mgr.youtube_local_coverage(&other, &eps).await?.is_empty());
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO external_ids(id,catalog_item_id,scheme,value)
             VALUES ('alias','Adventures','tvdb','322673')",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(mgr
            .youtube_local_coverage(&other, &eps)
            .await?
            .contains(&eps[0].id));
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        let nodes = db.list_catalog_nodes(&other.id).await?;
        assert_eq!(mgr.dated_tv_aliases(&nodes).await?[&eps[0].id].id, f.id);
        for sql in [
            "UPDATE external_ids SET value='UCBBBBBBBBBBBBBBBBBBBBBB' WHERE id='y2'",
            "UPDATE external_ids SET value='UCAAAAAAAAAAAAAAAAAAAAAA' WHERE id='y2'; UPDATE external_ids SET value='42' WHERE id='m2'",
            "UPDATE external_ids SET value='60848' WHERE id='m2'; INSERT INTO external_ids VALUES ('conflict','Adventures','tmdb','1')"
        ] {
            db.with_conn(move |conn|conn.execute_batch(sql).map_err(db_err)).await?;
            assert!(mgr.dated_tv_aliases(&nodes).await?.is_empty());
            assert!(mgr.youtube_local_coverage(&other,&eps).await?.is_empty());
        }
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert_eq!(db.list_wanted_missing_tv_nodes().await?.len(), 1);
        let mut primary = episode(&first, "A different episode with no local file");
        primary.domain_meta = json!({"sonarr_episode_id":101,"tvdb_id":102});
        let mut borrowed = episode(&other, &primary.title);
        borrowed.domain_meta = json!({"tvmaze_episode_id":103});
        db.upsert_catalog_nodes_batch(&[primary.clone(), borrowed.clone()])
            .await?;
        assert!(mgr
            .youtube_local_coverage(&other, std::slice::from_ref(&borrowed))
            .await?
            .is_empty());
        db.with_conn(|conn| {
            conn.execute_batch("DELETE FROM external_ids WHERE id='conflict'")
                .map_err(db_err)
        })
        .await?;
        assert!(mgr
            .youtube_local_coverage(&other, std::slice::from_ref(&borrowed))
            .await?
            .contains(&borrowed.id));
        assert!(mgr
            .youtube_local_coverage(&first, &[primary])
            .await?
            .is_empty());
        borrowed.secondary_index = Some(99);
        assert!(mgr
            .youtube_local_coverage(&other, &[borrowed])
            .await?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn numbered_legacy_observations_are_local_only_and_drop_on_drift() -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let ms = show(
            tmp.path(),
            "Ms Rachel",
            json!({"network":"YouTube","tvdb_id":433067}),
        );
        let duplicate = show(tmp.path(), "Songs for Littles", ms.metadata_json.clone());
        db.upsert_catalog_items_batch(&[ms.clone(), duplicate.clone()])
            .await?;
        let mut fresh = episode(&ms, "The red train song");
        fresh.id = "ms-fresh".into();
        fresh.secondary_index = Some(13);
        fresh.status = NodeStatus::Available;
        let mut sibling = fresh.clone();
        sibling.id = "ms-sibling".into();
        sibling.catalog_item_id = duplicate.id.clone();
        sibling.status = NodeStatus::Wanted;
        let mut alternate = fresh.clone();
        alternate.id = "ms-alternate".into();
        alternate.status = NodeStatus::Missing;
        alternate.secondary_index = Some(14);
        db.upsert_catalog_nodes_batch(&[fresh, sibling, alternate])
            .await?;
        let held = mgr
            .youtube_local_coverage(&duplicate, &db.list_catalog_nodes(&duplicate.id).await?)
            .await?;
        assert!(
            held.contains("ms-sibling"),
            "a just-imported airing blocks a duplicate grab"
        );
        let season = ms.root_path.join("Season 07");
        std::fs::create_dir_all(&season)?;
        let path = season.join("Ms Rachel - S07E13 - The red train song.mp4");
        std::fs::write(&path, b"legacy video")?;
        let numbered = MediaFileEntry::discovered(&ms.id, path.clone(), &path.metadata()?);
        db.register_discovered_media(&[], vec![numbered.clone()])
            .await?;
        let legacy_id = numbered.id.clone();
        db.with_conn(move |conn| {
            conn.execute("INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at) VALUES (?1, json_array('ms-fresh'), ?2)",params![legacy_id,Utc::now().to_rfc3339()]).map_err(db_err)?;
            conn.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id=?1",
                [legacy_id],
            )
            .map_err(db_err)
        })
        .await?;
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 2);
        let detail = mgr.series_detail(&duplicate.id).await?;
        assert_eq!(detail["stats"]["seasons"][0]["available_count"], 1);
        assert_eq!(
            mgr.list_wanted_missing(Some(MediaKind::Tv)).await?["count"],
            0
        );
        assert!(
            db.verified_media_file(&numbered.id).await?.is_none(),
            "availability must not bless legacy files"
        );
        let eps = db.list_catalog_nodes(&duplicate.id).await?;
        assert_eq!(
            mgr.dated_tv_aliases(&eps).await?["ms-sibling"].id,
            numbered.id
        );
        std::fs::write(&path, b"changed file")?;
        assert!(!mgr.dated_tv_aliases(&eps).await?.contains_key("ms-sibling"));
        Ok(())
    }

    #[tokio::test]
    async fn contradictory_youtube_id_binding_is_reversible_and_release_needs_no_overrides(
    ) -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let mut item = show(tmp.path(), "Blippi Wonders", json!({"network":"YouTube"}));
        item.id = "sonarr:414373".into();
        let mut n = episode(&item, "Ocean Sea Creatures!");
        n.id = format!("{}:s01e10", item.id);
        n.index_number = Some(1);
        n.secondary_index = Some(10);
        n.air_or_release_at = Some("2020-01-02T12:00:00Z".parse().unwrap());
        n.parent_node_id = Some(format!("{}:s01", item.id));
        n.status = NodeStatus::Available;
        n.cutoff_met = true;
        let mut season = n.clone();
        season.node_kind = CatalogNodeKind::Season;
        season.id = n.parent_node_id.clone().unwrap();
        season.parent_node_id = None;
        season.secondary_index = None;
        let mut file = owned(&item, "Blippi's Halloween Hideout Song! ｜ Blippi Wonders")?;
        let ids = json!([n.id]).to_string();
        file.id = "sonarr:ef:153951".into();
        assert!(mistaken_episode(&file.path, &file.id, &item, &ids).is_none());
        let path = std::path::PathBuf::from(
            file.path
                .to_string_lossy()
                .replace("Z0Qu4mje6YE", "KsRe_5C-E10"),
        );
        std::fs::rename(&file.path, &path)?;
        file.path = path;
        n.domain_meta = json!({"episode_file_id":file.id,"sonarr_episode_id":19702,
            "air_date":"2020-01-02"});
        let (day, title) = dated_title(&file.path, &item, &SeriesLocations::default()).unwrap();
        assert!(contradictory_import(&n, &file.id, day, &title));
        assert!(!contradictory_import(
            &n,
            &file.id,
            n.air_or_release_at.unwrap().date_naive(),
            &title
        ));
        assert!(!contradictory_import(&n, &file.id, day, &n.title));
        n.domain_meta["manual_override"] = json!(true);
        db.register_discovered_media(std::slice::from_ref(&item), vec![file.clone()])
            .await?;
        db.upsert_catalog_nodes_batch(&[season, n.clone()]).await?;
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
                          VALUES ('sonarr:ef:153951',?1,?2)",
                params![ids, Utc::now().to_rfc3339()],
            )
            .map_err(db_err)?;
            conn.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id='sonarr:ef:153951'",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 0);
        n.domain_meta
            .as_object_mut()
            .unwrap()
            .remove("manual_override");
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&n))
            .await?;
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        let nodes = db.list_catalog_nodes(&item.id).await?;
        let released = nodes.iter().find(|e| e.id == n.id).unwrap();
        assert_eq!(released.status, NodeStatus::Wanted);
        assert!(!released.cutoff_met);
        assert!(released.domain_meta["episode_file_id"].is_null());
        assert_eq!(
            released.domain_meta["dated_tv_conflict"]["episode_file_id"],
            file.id
        );
        assert_eq!(
            released.domain_meta["dated_tv_conflict"]["node_ids"],
            json!([n.id])
        );
        assert!(mgr.youtube_local_coverage(&item, &nodes).await?.is_empty());
        assert_eq!(
            db.list_media_files(Some(item.id.clone())).await?[0].path,
            file.path
        );
        assert_eq!(std::fs::read(file.path)?, b"dated video");
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().metadata_json["episode_file_count"],
            0
        );
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn exact_local_copy_wins_over_numbered_sibling_and_preserves_digit_identity() -> Result<()>
    {
        let (tmp, db, mgr) = manager()?;
        let item = show(
            tmp.path(),
            "Ms Rachel",
            json!({"network":"YouTube","tvdb_id":433067}),
        );
        let other = show(tmp.path(), "Songs for Littles", item.metadata_json.clone());
        let file = owned(&item, "５ Little Ducks Went Out One Day")?;
        let path = other
            .root_path
            .join("Season 07")
            .join("Songs for Littles - S07E11 - 5 Little Ducks Went Out One Day.mkv");
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, b"numbered")?;
        let copy = MediaFileEntry::discovered(&other.id, path.clone(), &path.metadata()?);
        db.register_discovered_media(
            &[item.clone(), other.clone()],
            vec![file.clone(), copy.clone()],
        )
        .await?;
        let n = episode(&item, "5 Little Ducks Went Out One Day");
        let mut different = episode(&item, "6 Little Ducks Went Out One Day");
        different.id = "different".into();
        different.secondary_index = Some(12);
        db.upsert_catalog_nodes_batch(&[episode(&other, &n.title), n.clone(), different])
            .await?;
        let nodes = db.list_catalog_nodes(&item.id).await?;
        assert_eq!(
            mgr.youtube_local_coverage(&item, &nodes).await?,
            HashSet::from([n.id.clone()])
        );
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 2);
        let nodes = db.list_catalog_nodes_for_kind(MediaKind::Tv).await?;
        let aliases = mgr.dated_tv_aliases(&nodes).await?;
        assert_eq!(aliases[&n.id].id, file.id);
        assert_eq!(aliases["Songs for Littles-episode"].id, copy.id);
        Ok(())
    }

    #[test]
    fn local_channel_headings_need_explicit_brand_and_an_exact_topic() {
        let show = show(
            Path::new("/tv"),
            "Blippi Wonders",
            json!({"network":"YouTube"}),
        );
        let day = NaiveDate::from_ymd_opt(2020, 12, 18).unwrap();
        for (episode_name,upload) in [
            ("Fruit & Vegetables","Blippi Wonders - Fruit & Vegetables! ｜ Blippi Animated Series ｜ Cartoons For Kids"),
            ("Spiderweb","Blippi Wonders - Spider Web! ｜ Blippi Animated Series"),
            ("Kangaroo","Blippi Wonders - Australian Kangaroo Race! ｜ Blippi Animated Series"),
            ("Flies","Blippi Wonders - Learn About Flies! ｜ Blippi Animated Series"),
            ("Halloween Party","You're Invited to Blippi's HALLOWEEN Party! Blippi Wonders ｜ Educational Cartoons for Kids"),
            ("Penguins","Can Penguins FLY？! ｜ Blippi Wonders ｜ Educational Cartoons for Kids"),
        ] {
            let n=episode(&show,episode_name);
            assert!(dated_match(day,upload,&show,&n),"{upload}");
            assert!(!dated_match(day.succ_opt().unwrap(),upload,&show,&n));
        }
        for upload in [
            "Blippi Wonders - Spider Webs! ｜ Blippi Animated Series",
            "Blippi Wonders - Spider Web! ｜ 1 Hour Compilation",
            "Blippi Wonders - Spider Web! ｜ Trailer",
            "Another Show - Spider Web! ｜ Educational Cartoons",
            "Blippi Wonders - Another Title ｜ Spider Web!",
        ] {
            assert!(
                !dated_match(day, upload, &show, &episode(&show, "Spiderweb")),
                "{upload}"
            );
        }
    }

    #[tokio::test]
    async fn branded_heading_requires_correct_series_and_distinct_episode_phrase() -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let item = show(tmp.path(), "Blippi Wonders", json!({"network":"YouTube"}));
        let file = owned(
            &item,
            "Bear Hibernation! ｜ Blippi Wonders ｜ Cartoons for Kids",
        )?;
        db.register_discovered_media(std::slice::from_ref(&item), vec![file])
            .await?;
        let mut n = episode(&item, "Bear Hibernation");
        n.air_or_release_at = Some("2020-12-16T00:00:00Z".parse().unwrap());
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&n))
            .await?;
        assert_eq!(
            mgr.youtube_local_coverage(&item, std::slice::from_ref(&n))
                .await?
                .len(),
            1
        );
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert!(mgr
            .dated_tv_aliases(&db.list_catalog_nodes(&item.id).await?)
            .await?
            .contains_key(&n.id));
        for invalid in [
            "Bear Hibernation | Another Series",
            "Bear Hibernation and more | Blippi Wonders",
            "Other video | Blippi Wonders | Bear Hibernation",
            "Bear Hibernations | Blippi Wonders",
        ] {
            assert!(!MediaManager::branded_youtube_episode(
                &item.title,
                &n.title,
                invalid
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn consolidated_tv_matches_only_verified_secondary_locations() -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let root = tmp.path().canonicalize()?;
        let mut primary = show(
            &root,
            "School",
            json!({
                "network": "YouTube", "tvdb_id": 701, "tmdb_id": 702
            }),
        );
        primary.id = "sonarr:701".into();
        std::fs::create_dir_all(&primary.root_path)?;
        let mut old = primary.clone();
        old.id = "fs:tv:old-school".into();
        old.root_path = root.join("Old School");
        let long = "Learning about the seasons with our teacher on a trip to the forest";
        let archived = owned(&old, long)?;
        let info = archived.path.with_extension("info.json");
        std::fs::write(
            &info,
            json!({"title":long, "id":"Z0Qu4mje6YE",
            "channel_id":"UCAAAAAAAAAAAAAAAAAAAAAA","upload_date":"20201217","duration":421})
            .to_string(),
        )?;
        let make_file = |relative: &str| -> Result<MediaFileEntry> {
            let path = old.root_path.join(relative);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, b"video")?;
            Ok(MediaFileEntry::discovered(
                &old.id,
                path.clone(),
                &path.metadata()?,
            ))
        };
        let dated = make_file("Season 2020/s2020.e121702 - Learn to count [Z0Qu4mje6YF].mp4")?;
        let numbered_file = make_file("Season 07/School - S07E12 - Science.mkv")?;
        db.register_discovered_media(
            &[primary.clone(), old.clone()],
            vec![dated.clone(), numbered_file.clone(), archived.clone()],
        )
        .await?;
        for item in [&primary, &old] {
            db.upsert_external_id(&monarr_core::ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: monarr_core::ExternalIdScheme::YouTubeChannel,
                value: "UCAAAAAAAAAAAAAAAAAAAAAA".into(),
            })
            .await?;
            let mut season = episode(item, "Season 7");
            season.id = format!("{}:s07", item.id);
            season.node_kind = CatalogNodeKind::Season;
            season.secondary_index = None;
            season.air_or_release_at = None;
            let mut nodes = vec![season.clone()];
            for (ep, title) in [(11, "Learn to count"), (12, "Science"), (13, long)] {
                let mut node = episode(item, title);
                node.parent_node_id = Some(season.id.clone());
                node.id = format!("{}:s07e{ep}", item.id);
                node.secondary_index = Some(ep);
                if ep == 13 {
                    node.air_or_release_at = Some("2020-11-17T00:00:00Z".parse().unwrap());
                }
                nodes.push(node);
            }
            db.upsert_catalog_nodes_batch(&nodes).await?;
        }
        assert_eq!(db.consolidate_tv_series().await?, 1);
        let item = db.get_catalog_item(&primary.id).await?.unwrap();
        assert_eq!(item.root_path, primary.root_path);
        let rows = db.list_catalog_nodes(&item.id).await?;
        assert_eq!(mgr.youtube_local_coverage(&item, &rows).await?.len(), 3);
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 3);
        let rows = db.list_catalog_nodes(&item.id).await?;
        let aliases = mgr.dated_tv_aliases(&rows).await?;
        for (ep, file) in [(11, &dated), (12, &numbered_file), (13, &archived)] {
            let matched = &aliases[&format!("{}:s07e{ep}", item.id)];
            assert_eq!(matched.catalog_item_id, item.id);
            assert_eq!(matched.id, file.id);
            assert_eq!(matched.path, file.path);
        }
        std::fs::remove_file(info)?;
        assert_eq!(mgr.dated_tv_aliases(&rows).await?.len(), 2);
        let locations = SeriesLocations::load(&db).await?;
        let mut forged = item.clone();
        forged.id = "unrelated".into();
        forged.metadata_json["fs_root_path"] = json!(old.root_path);
        assert!(dated_title(&dated.path, &forged, &locations).is_none());
        assert!(numbered(&numbered_file.path, &forged, &locations).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn date_shift_needs_matching_archive_id_channel_title_and_runtime() -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let item = show(
            &tmp.path().canonicalize()?,
            "School",
            json!({"network":"YouTube"}),
        );
        let title = "Learning about the seasons with our teacher on a trip to the forest";
        let file = owned(&item, title)?;
        let info = file.path.with_extension("info.json");
        db.register_discovered_media(std::slice::from_ref(&item), vec![file.clone()])
            .await?;
        db.with_conn(|conn|conn.execute(
            "INSERT INTO external_ids VALUES ('y','School','youtube_channel','UCAAAAAAAAAAAAAAAAAAAAAA')",[]
        ).map_err(db_err)).await?;
        let mut ep = episode(&item, title);
        ep.air_or_release_at = Some("2020-11-17T00:00:00Z".parse().unwrap());
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep))
            .await?;
        let upload = json!({"title":title,"id":"Z0Qu4mje6YE","channel_id":"UCAAAAAAAAAAAAAAAAAAAAAA","upload_date":"20201217","duration":421});
        for (k, v) in [
            ("title", json!("Another video")),
            ("id", json!("Z0Qu4mje6YF")),
            ("channel_id", json!("UCBBBBBBBBBBBBBBBBBBBBBB")),
            ("upload_date", json!("20201117")),
            ("duration", json!(155)),
        ] {
            let mut wrong = upload.clone();
            wrong[k] = v;
            std::fs::write(&info, wrong.to_string())?;
            assert!(
                !mgr.archive_evidence(&item, &item, &ep, &file.path, &SeriesLocations::default())
                    .await
            );
        }
        std::fs::write(&info, upload.to_string())?;
        assert!(
            mgr.archive_evidence(&item, &item, &ep, &file.path, &SeriesLocations::default())
                .await
        );
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        let rows = db.list_catalog_nodes(&item.id).await?;
        assert_eq!(mgr.dated_tv_aliases(&rows).await?[&ep.id].id, file.id);
        std::fs::remove_file(info)?;
        assert!(mgr.dated_tv_aliases(&rows).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn exact_upload_wins_over_partial_on_same_day_and_clipped_titles_require_one_letter(
    ) -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let item = show(tmp.path(), "School", json!({"network":"YouTube"}));
        let title = "Bus videos for children by School | Educational Videos for Kids";
        let file = owned(&item, title)?;
        db.register_discovered_media(std::slice::from_ref(&item), vec![file])
            .await?;
        let n = episode(&item, title);
        let mut short = episode(&item, "Bus videos for children by School");
        short.id = "short".into();
        short.secondary_index = Some(12);
        db.upsert_catalog_nodes_batch(&[n.clone(), short]).await?;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        let nodes = db.list_catalog_nodes(&item.id).await?;
        let aliases = mgr.dated_tv_aliases(&nodes).await?;
        assert!(aliases.contains_key(&n.id) && !aliases.contains_key("short"));
        assert_eq!(mgr.youtube_local_coverage(&item, &nodes).await?.len(), 2);

        let raw=" Educational Videos for Toddlers with The Toddler Teacher - Abcs, Colors, Letters, Numbers in Englis";
        let ep = episode(&item, raw);
        let day = ep.air_or_release_at.unwrap().date_naive();
        assert!(dated_match(day, &format!("{raw}h"), &item, &ep));
        assert!(!dated_match(
            day.succ_opt().unwrap(),
            &format!("{raw}h"),
            &item,
            &ep
        ));
        assert!(!dated_match(
            day,
            &format!("{raw}h compilation"),
            &item,
            &ep
        ));
        assert!(!dated_match(day, &format!("{raw}2"), &item, &ep));
        Ok(())
    }

    #[tokio::test]
    async fn neighboring_upload_day_requires_an_exact_unique_descriptive_title() -> Result<()> {
        let (tmp, db, mgr) = manager()?;
        let item = show(tmp.path(), "Blippi", json!({"network":"YouTube"}));
        let title = "Explore A Backhoe with Blippi";
        let file = owned(&item, title)?;
        db.register_discovered_media(std::slice::from_ref(&item), vec![file])
            .await?;
        let mut n = episode(&item, title);
        n.air_or_release_at = Some("2020-12-16T00:00:00Z".parse().unwrap());
        let mut partial = n.clone();
        partial.title = "Explore A Backhoe with".into();
        partial.id = "partial".into();
        partial.secondary_index = Some(12);
        db.upsert_catalog_nodes_batch(&[n.clone(), partial]).await?;
        let before = db.list_catalog_nodes(&item.id).await?;
        assert_eq!(
            mgr.youtube_local_coverage(&item, &before).await?,
            HashSet::from([n.id.clone()])
        );
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert!(mgr
            .dated_tv_aliases(&db.list_catalog_nodes(&item.id).await?)
            .await?
            .contains_key(&n.id));
        // A second, different airing of the same title makes the first match ambiguous.
        let mut second = n;
        second.id = "another-day".into();
        second.secondary_index = Some(13);
        second.air_or_release_at = Some("2020-12-18T00:00:00Z".parse().unwrap());
        db.upsert_catalog_nodes_batch(&[second]).await?;
        *mgr.dated_tv_scan.lock().await = None;
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        let after = db.list_catalog_nodes(&item.id).await?;
        assert!(mgr.dated_tv_aliases(&after).await?.is_empty());
        assert_eq!(mgr.youtube_local_coverage(&item, &after).await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn matching_yields_and_ambiguous_local_candidates_stay_unavailable_but_held() -> Result<()>
    {
        let (tmp, db, mgr) = manager()?;
        let item = show(tmp.path(), "Blippi", json!({"network":"YouTube"}));
        let mut files = Vec::new();
        let mut eps = Vec::new();
        for i in 0..PROOF_BATCH + 2 {
            let title = format!("Farm animals and colors number {i}");
            let mut n = episode(&item, &title);
            n.id = format!("ep-{i}");
            n.secondary_index = Some(i as i32 + 1);
            files.push(owned(&item, &title)?);
            if i == 0 {
                files.push(owned(&item, &format!("Alternate - {title}"))?);
            }
            eps.push(n);
        }
        db.register_discovered_media(std::slice::from_ref(&item), files)
            .await?;
        db.upsert_catalog_nodes_batch(&eps).await?;
        assert_eq!(
            mgr.youtube_local_coverage(&item, &eps).await?.len(),
            eps.len()
        );
        assert_eq!(mgr.reconcile_dated_tv_files().await?, PROOF_BATCH);
        assert!(mgr.youtube_matching_pending().await);
        mgr.dated_tv_scan.lock().await.as_mut().unwrap().next = Instant::now();
        assert_eq!(mgr.reconcile_dated_tv_files().await?, 1);
        assert!(!mgr.youtube_matching_pending().await);
        let wanted = db.list_wanted_missing_tv_nodes().await?;
        assert_eq!(wanted.len(), 1);
        assert_eq!(wanted[0].node_id, "ep-0");
        let current = db.get_catalog_item(&item.id).await?.unwrap();
        assert_eq!(current.metadata_json["episode_file_count"], eps.len() - 1);
        assert_eq!(current.metadata_json["episode_count"], eps.len());
        assert_eq!(current.status, "partial");
        Ok(())
    }
}
