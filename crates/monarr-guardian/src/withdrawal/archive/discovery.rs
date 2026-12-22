//! BTN metadata discovery. A matching byte count is a lead only. Never
//! follow a download link, change snatch history or create a cleanup receipt.
use super::{policy_error, GuardianEngine, Reader};
use monarr_core::{IndexerSearchIntent, Result};
use monarr_indexers::btn_rpc::{validate_sha1_infohash, BtnResolution, BtnSearchFilter};
use monarr_scoring::parse_episode_title;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

const PAGE: usize = 250;
const MAX_PAGES: usize = 3;
const MAX_CALLS: usize = 24;
const MAX_CANDIDATES: usize = 64;
const MAX_MATCHES: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    review_id: String,
    seasons: Vec<Season>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Season {
    tvdb: u64,
    season: i32,
    sizes: Vec<u64>,
}

fn validated(raw: &[u8]) -> Option<Request> {
    if raw.len() > 65536 {
        return None;
    }
    let r: Request = serde_json::from_slice(raw).ok()?;
    let mut seen = HashSet::new();
    ((16..=64).contains(&r.review_id.len())
        && r.review_id.bytes().all(|b| b.is_ascii_hexdigit())
        && (1..=16).contains(&r.seasons.len())
        && r.seasons.iter().all(|s| {
            (1..=u32::MAX as u64).contains(&s.tvdb)
                && (1..=9999).contains(&s.season)
                && seen.insert((s.tvdb, s.season))
                && (1..=128).contains(&s.sizes.len())
                && s.sizes.iter().all(|&v| v > 0 && v <= i64::MAX as u64)
                && s.sizes.iter().collect::<HashSet<_>>().len() == s.sizes.len()
        }))
    .then_some(r)
}

fn number(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let s = v.as_str()?;
    if s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

// Reject ambiguous aliases instead of selecting one by map order.
fn field<'a>(v: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let mut fields = v
        .as_object()?
        .iter()
        .filter(|(k, _)| names.iter().any(|n| k.eq_ignore_ascii_case(n)));
    let (_, first) = fields.next()?;
    fields.next().is_none().then_some(first)
}

fn title(row: &Value) -> Option<&str> {
    let s = field(row, &["ReleaseName"])?.as_str()?;
    if s.is_empty() || s.len() > 240 {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if !s
        .chars()
        .all(|c| c.is_alphanumeric() || " ._+-,()[]'’&!".contains(c))
        || s.split(|c: char| !c.is_alphanumeric())
            .any(|word| word.len() >= 32)
        || [
            "passkey",
            "authkey",
            "torrent_pass",
            "api_key",
            "apikey",
            "password",
            "bearer ",
            "www.",
        ]
        .iter()
        .any(|t| lower.contains(t))
    {
        return None;
    }
    Some(s)
}

#[derive(Serialize)]
struct Slot {
    slot: Option<usize>,
    size: u64,
}

#[derive(Serialize)]
struct Candidate<'a> {
    torrent_id: u64,
    release: &'a str,
    hash: Option<String>,
    size: u64,
    files: Option<usize>,
    matches: Vec<Slot>,
}

// A list is usable only as a whole. Slot indices refer to the provider's
// array order. Never serialize filenames, paths or auxiliary RPC fields.
fn file_sizes(list: &Value, total: u64) -> Option<Vec<u64>> {
    let rows = list.as_array()?;
    if rows.is_empty() || rows.len() > 4096 {
        return None;
    }
    let mut sizes = Vec::with_capacity(rows.len());
    let mut sum = 0u64;
    for f in rows {
        let bytes = number(field(f, &["Size", "FileSize", "Length"])?)?;
        if bytes == 0 {
            return None;
        }
        sum = sum.checked_add(bytes)?;
        sizes.push(bytes);
    }
    (sum == total).then_some(sizes)
}

#[derive(Default, Serialize)]
struct Report {
    tvdb: u64,
    season: i32,
    complete: bool,
    results: Option<u64>,
    scanned: usize,
    eligible: usize,
    filelists: usize,
    malformed_filelists: usize,
    truncated: bool,
    candidates: Vec<Value>,
    #[serde(skip)]
    matches: usize,
    #[serde(skip)]
    seen: HashSet<u64>,
}

impl Report {
    fn row(&mut self, key: &str, row: &Value, sizes: &[u64]) -> Option<()> {
        let id = number(field(row, &["TorrentID"])?)?;
        let size = number(field(row, &["Size"])?)?;
        let release = title(row)?;
        let pack = match field(row, &["Category"])?.as_str()? {
            s if s.eq_ignore_ascii_case("Season") => true,
            s if s.eq_ignore_ascii_case("Episode") => false,
            _ => return None,
        };
        if id == 0
            || size == 0
            || key.parse::<u64>().is_ok_and(|tid| tid != id)
            || number(field(row, &["TvdbID"])?)? != self.tvdb
            || field(row, &["Resolution"])?.as_str()? != "1080p"
        {
            return None;
        }
        let matches_season = |raw: &str| {
            let parsed = parse_episode_title(raw);
            match parsed.season_numbers.as_slice() {
                [] => None,
                [s] => Some(*s == self.season),
                _ => Some(false),
            }
        };
        let from_release = matches_season(release);
        let from_group = field(row, &["GroupName"])
            .and_then(Value::as_str)
            .filter(|name| name.len() <= 240)
            .and_then(matches_season);
        if from_release.or(from_group) != Some(true) || from_group == Some(false) {
            return None;
        }
        if !self.seen.insert(id) {
            self.truncated = true;
            return None;
        }
        self.eligible += 1;
        let hash = field(row, &["InfoHash", "info_hash"])
            .and_then(Value::as_str)
            .and_then(validate_sha1_infohash);
        if validate_sha1_infohash(key).is_some_and(|k| hash.as_deref().is_some_and(|h| h != k)) {
            self.truncated = true;
            return None;
        }
        let mut candidate = Candidate {
            torrent_id: id,
            release,
            hash,
            size,
            files: None,
            matches: vec![],
        };
        let lists = ["FileList", "Files"];
        if let Some(list) = field(row, &lists).filter(|v| !v.is_null()) {
            let Some(values) = file_sizes(list, size) else {
                self.malformed_filelists += 1;
                return None;
            };
            self.filelists += 1;
            candidate.files = Some(values.len());
            for (slot, n) in values.into_iter().enumerate() {
                if sizes.contains(&n) {
                    if self.matches + candidate.matches.len() >= MAX_MATCHES {
                        self.truncated = true;
                        break;
                    }
                    candidate.matches.push(Slot {
                        slot: Some(slot),
                        size: n,
                    });
                }
            }
            if candidate.matches.is_empty() {
                return None;
            }
        } else if row
            .as_object()?
            .keys()
            .filter(|k| lists.iter().any(|n| k.eq_ignore_ascii_case(n)))
            .count()
            > 1
        {
            self.malformed_filelists += 1;
            return None;
        } else if !pack {
            if !sizes.contains(&size) {
                return None;
            }
            // A single episode's aggregate size cannot prove file coverage.
            candidate.matches.push(Slot { slot: None, size });
        }
        if self.candidates.len() >= MAX_CANDIDATES
            || self.matches + candidate.matches.len() > MAX_MATCHES
        {
            self.truncated = true;
            return None;
        }
        self.matches += candidate.matches.len();
        self.candidates.push(json!(candidate));
        Some(())
    }

    fn page(&mut self, response: &Value, sizes: &[u64]) -> Option<()> {
        let total = number(response.get("results")?)?;
        if self.results.is_some_and(|last| last != total) {
            return None;
        }
        self.results = Some(total);
        if total == 0 && (response["torrents"].is_null() || response["torrents"] == json!([])) {
            self.complete = true;
            return Some(());
        }
        let rows = response["torrents"].as_object()?;
        if rows.len() > PAGE
            || (self.scanned + rows.len()) as u64 > total
            || (rows.is_empty() && total > 0)
        {
            return None;
        }
        for (k, row) in rows {
            let _ = self.row(k, row, sizes);
        }
        self.scanned += rows.len();
        self.complete = self.scanned as u64 == total && !self.truncated;
        Some(())
    }
}

pub(super) async fn discover(
    engine: &GuardianEngine,
    request: &[u8],
    stop: &Reader,
) -> Result<Value> {
    let req = validated(request).ok_or_else(|| policy_error("invalid discovery request"))?;
    let client = engine
        .btn_rpc
        .read()
        .await
        .clone()
        .ok_or_else(|| policy_error("tracker client"))?;
    let reader = client
        .for_archive_review()
        .ok_or_else(|| policy_error("provider configuration"))?;
    let mut reports: Vec<_> = req
        .seasons
        .iter()
        .map(|s| Report {
            tvdb: s.tvdb,
            season: s.season,
            ..Default::default()
        })
        .collect();
    let mut calls = 0;
    let mut reason = None;
    // Round-robin pages so a large series cannot starve the next one.
    // A single TVDB query covers season packs and individual episodes.
    'pages: for _ in 0..MAX_PAGES {
        let mut seen = HashSet::new();
        for i in 0..reports.len() {
            let tvdb = reports[i].tvdb;
            if !seen.insert(tvdb) || reports[i].complete || reports[i].truncated {
                continue;
            }
            if calls >= MAX_CALLS {
                reason = Some("call limit");
                break 'pages;
            }
            if stop()
                || !engine
                    .btn_rpc
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &client))
            {
                reason = Some("stopped");
                break 'pages;
            }
            if reader.wait_archive_capacity(false).await.is_err() {
                reason = Some("capacity");
                break 'pages;
            }
            if stop()
                || !engine
                    .btn_rpc
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &client))
            {
                reason = Some("stopped");
                break 'pages;
            }
            let query = BtnSearchFilter {
                tvdb: Some(tvdb),
                resolution: Some(BtnResolution::P1080),
                ..Default::default()
            };
            calls += 1;
            let response = reader
                .call_raw(
                    "getTorrents",
                    vec![json!(query), json!(PAGE), json!(reports[i].scanned)],
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            let Ok(response) = response else {
                reason = Some("provider");
                break 'pages;
            };
            for (report, season) in reports
                .iter_mut()
                .zip(&req.seasons)
                .filter(|(r, _)| r.tvdb == tvdb)
            {
                if report.page(&response, &season.sizes).is_none() {
                    reason = Some("page format");
                    break 'pages;
                }
            }
            tokio::task::yield_now().await;
        }
    }
    let complete = reports.iter().all(|r| r.complete);
    if !complete && reason.is_none() {
        reason = Some("limit or inconsistent page");
    }
    Ok(
        json!({"review_id":req.review_id,"complete":complete,"calls":calls,"reason":reason,"seasons":reports}),
    )
}

const REPORT: &str = "library.storage.tracker_discovery.v1";

impl GuardianEngine {
    pub async fn tracker_discovery_report(&self) -> Result<Option<Value>> {
        self.db.get_kv(REPORT).await
    }

    /// Only a locally staged, bounded request can start discovery. Its result
    /// is never an input to clearance, a grab or an approval.
    pub async fn discover_archives(&self, dir: &std::path::Path, stop: Reader) -> Result<()> {
        let raw = super::read(dir, "discover.json", 65536)?;
        let id = validated(&raw)
            .ok_or_else(|| policy_error("invalid discovery request"))?
            .review_id;
        if stop()
            || self
                .tracker_discovery_report()
                .await?
                .is_some_and(|v| v["review_id"] == id)
        {
            return Ok(());
        }
        self.db
            .set_kv(
                REPORT,
                &json!({"review_id":id,"state":"checking","started_at":chrono::Utc::now()}),
            )
            .await?;
        let path = dir.to_owned();
        let owned = raw.clone();
        let cancel: Reader = Arc::new(move || {
            stop() || !super::read(&path, "discover.json", 65536).is_ok_and(|v| v == owned)
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1500),
            discover(self, &raw, &cancel),
        )
        .await;
        let mut report = match result {
            Ok(Ok(r)) => r,
            _ => {
                json!({"review_id":id,"complete":false,"reason":"provider unavailable or timeout"})
            }
        };
        report["state"] = json!(if report["complete"] == true {
            "done"
        } else {
            "held"
        });
        report["checked_at"] = json!(chrono::Utc::now());
        self.db.set_kv(REPORT, &report).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Report {
        Report {
            tvdb: 123,
            season: 2,
            ..Default::default()
        }
    }

    fn pack() -> Value {
        json!({"TorrentID":"12","TvdbID":123,"Category":"Season","Resolution":"1080p",
        "GroupName":"Season 2","ReleaseName":"Example.S02.1080p.DSNP.WEB-DL",
        "InfoHash":"A".repeat(40),"Size":"120","FileList":[
            {"Path":"/private/path","Size":"30"},{"FileSize":90}
        ],"DownloadURL":"https://example.invalid/private","Passkey":"private"})
    }

    #[test]
    fn validates_only_bounded_season_and_size_lists() {
        let mut r =
            json!({"review_id":"a".repeat(32),"seasons":[{"tvdb":123,"season":2,"sizes":[90]}]});
        let valid = |r: &Value| validated(r.to_string().as_bytes()).is_some();
        assert!(valid(&r));
        r["seasons"][0]["path"] = json!("/private");
        assert!(!valid(&r));
        r["seasons"][0].as_object_mut().unwrap().remove("path");
        for invalid in [json!([0]), json!([90, 90]), json!([]), json!(["90"])] {
            r["seasons"][0]["sizes"] = invalid;
            assert!(!valid(&r));
        }
        r["seasons"] = json!((1..=17)
            .map(|season| json!({"tvdb":123,"season":season,"sizes":[1]}))
            .collect::<Vec<_>>());
        assert!(!valid(&r));
    }

    #[test]
    fn identifies_exact_slots_only_and_never_serializes_provider_fields() {
        let mut r = report();
        r.page(&json!({"results":"1","torrents":{"12":pack()}}), &[90])
            .unwrap();
        assert!(r.complete);
        assert_eq!((r.eligible, r.filelists, r.malformed_filelists), (1, 1, 0));
        assert_eq!(
            r.candidates,
            vec![json!({
                "torrent_id":12,"release":"Example.S02.1080p.DSNP.WEB-DL",
                "hash":"a".repeat(40),"size":120,"files":2,"matches":[{"slot":1,"size":90}]
            })]
        );
        assert!(!json!(r).to_string().contains("private"));
    }

    #[test]
    fn missing_filelist_is_distinct_from_a_bad_list() {
        let mut row = pack();
        row.as_object_mut().unwrap().remove("FileList");
        let mut r = report();
        r.row("12", &row, &[90]).unwrap();
        assert_eq!(r.candidates[0]["matches"], json!([]));
        assert!(r.candidates[0]["files"].is_null());
        row["Category"] = json!("Episode");
        row["ReleaseName"] = json!("Example.S02E01.1080p");
        row["GroupName"] = json!("S02E01");
        let mut r = report();
        r.row("12", &row, &[120]).unwrap();
        assert_eq!(
            r.candidates[0]["matches"],
            json!([{"slot":null,"size":120}])
        );
        for bad in [
            json!([{"Size":119}]),
            json!([{"Size":120,"Length":120}]),
            json!([]),
        ] {
            row["FileList"] = bad;
            let mut r = report();
            assert!(r.row("12", &row, &[120]).is_none());
            assert_eq!(r.malformed_filelists, 1);
            assert!(r.candidates.is_empty());
        }
    }

    #[test]
    fn rejects_mismatches_unsafe_titles_and_inconsistent_pages() {
        for (k, v) in [
            ("TVDBID", json!(987)),
            ("Resolution", json!("720p")),
            ("ReleaseName", json!("Example.S03.1080p")),
            ("ReleaseName", json!("Example.S02.https://example.invalid")),
            (
                "ReleaseName",
                json!(format!("Example.S02.{}", "a".repeat(32))),
            ),
        ] {
            let mut row = pack();
            row[k] = v;
            assert!(report().row("12", &row, &[90]).is_none());
        }
        let mut r = report();
        r.page(&json!({"results":2,"torrents":{"12":pack()}}), &[90])
            .unwrap();
        assert!(!r.complete);
        assert!(r
            .page(&json!({"results":3,"torrents":{"12":pack()}}), &[90])
            .is_none());
        r.page(&json!({"results":2,"torrents":{"12":pack()}}), &[90])
            .unwrap();
        assert!(r.truncated && !r.complete);
        assert_eq!(r.candidates.len(), 1);
    }
}
