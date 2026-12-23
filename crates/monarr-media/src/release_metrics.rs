use chrono::{DateTime, Duration as ChronoDuration, Utc};
use chrono_tz::{OffsetComponents, Tz};
use monarr_core::config::MediaConfig;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, Result};
use monarr_db::{Database, ReleaseTimingMetric};
use monarr_scoring::parse_episode_title;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use uuid::Uuid;

/// Upper bound (30 days) for a fresh episode release lag observation; anything older is
/// historical archive/backfill and must not skew live drop-lag medians or RSS windows.
pub const MAX_FRESH_RELEASE_LAG_MINUTES: f64 = 30.0 * 24.0 * 60.0;

/// Maximum lead time (12 hours) for a valid pre-air/timezone early release observation;
/// larger negative deltas (multi-day screeners, mismatched broadcast vs streaming dates)
/// are treated as pre-air outliers.
pub const MAX_PRE_AIR_LEAD_MINUTES: f64 = 12.0 * 60.0;

const BACKFILL_CREATED_GRACE_HOURS: i64 = 6;
const METRIC_FETCH_LIMIT: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservationClass {
    Fresh,
    PreAirEarly,
    PreAirOutlier,
    HistoricalBackfill,
}

impl ObservationClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::PreAirEarly => "pre_air_early",
            Self::PreAirOutlier => "pre_air_outlier",
            Self::HistoricalBackfill => "historical_backfill",
        }
    }
}

fn classify_observation_fields(
    air_utc: DateTime<Utc>,
    seen_at: DateTime<Utc>,
    lag_minutes: f64,
    item_created_at: Option<DateTime<Utc>>,
) -> ObservationClass {
    if !lag_minutes.is_finite() || lag_minutes > MAX_FRESH_RELEASE_LAG_MINUTES {
        return ObservationClass::HistoricalBackfill;
    }
    if let Some(created_at) = item_created_at {
        // Episode already aired >6h before Monarr began tracking the series, and was only
        // discovered after tracking started -> historical backfill import, not live release lag.
        if seen_at >= created_at
            && air_utc < created_at - ChronoDuration::hours(BACKFILL_CREATED_GRACE_HOURS)
        {
            return ObservationClass::HistoricalBackfill;
        }
    }
    if lag_minutes < -MAX_PRE_AIR_LEAD_MINUTES {
        return ObservationClass::PreAirOutlier;
    }
    if lag_minutes < 0.0 {
        return ObservationClass::PreAirEarly;
    }
    ObservationClass::Fresh
}

/// Returns true when a multi-episode match spans more than 24 hours of air dates,
/// indicating a retrospective season-pack compilation rather than a single drop window.
pub fn is_spanning_season_pack<'a>(nodes: impl IntoIterator<Item = &'a CatalogNode>) -> bool {
    let mut count = 0usize;
    let mut min_air: Option<DateTime<Utc>> = None;
    let mut max_air: Option<DateTime<Utc>> = None;
    for n in nodes {
        count += 1;
        if let Some(air) = n.air_or_release_at {
            min_air = Some(min_air.map_or(air, |m| m.min(air)));
            max_air = Some(max_air.map_or(air, |m| m.max(air)));
        }
    }
    if count <= 2 {
        return false;
    }
    match (min_air, max_air) {
        (Some(lo), Some(hi)) => hi.signed_duration_since(lo) > ChronoDuration::hours(24),
        _ => false,
    }
}

/// Infer the primary broadcast / release origin IANA timezone for a TV network.
/// Using IANA zones automatically handles EST/EDT, PST/PDT, GMT/BST, etc.
pub fn infer_network_origin_tz(network: Option<&str>) -> Tz {
    let raw = network.unwrap_or("").trim().to_ascii_lowercase();
    if raw.is_empty() {
        return chrono_tz::America::New_York;
    }
    if [
        "netflix",
        "apple tv",
        "apple tv+",
        "disney+",
        "disney plus",
        "hulu",
        "paramount+",
        "paramount plus",
        "peacock",
        "prime video",
        "amazon",
    ]
    .iter()
    .any(|k| raw.contains(k))
        || matches!(raw.as_str(), "max" | "hbo max")
        || raw
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == "max")
            && !raw.contains("cinemax")
            && !raw.contains("newsmax")
            && !raw.contains("showmax")
    {
        return chrono_tz::America::Los_Angeles;
    }
    if ["bbc", "itv", "channel 4", "channel 5", "sky", "uktv"]
        .iter()
        .any(|k| raw.contains(k))
    {
        return chrono_tz::Europe::London;
    }
    if ["cbc", "ctv", "global", "crave", "citytv"]
        .iter()
        .any(|k| raw.contains(k))
    {
        return chrono_tz::America::Toronto;
    }
    // US Broadcast & Cable (ABC, CBS, NBC, FOX, FX, AMC, HBO, USA Network, CW, Showtime, etc.)
    chrono_tz::America::New_York
}

/// Convert a UTC timestamp into its origin IANA local ISO-8601 string and DST active flag.
pub fn compute_tz_dst_info(utc: DateTime<Utc>, tz: Tz) -> (String, bool) {
    let local = utc.with_timezone(&tz);
    let is_dst = local.offset().dst_offset() != ChronoDuration::zero();
    (local.to_rfc3339(), is_dst)
}

fn item_network(item: &CatalogItem) -> Option<String> {
    item.metadata_json
        .get("network")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub async fn record_tv_release_observation(
    db: &Database,
    item: &CatalogItem,
    node: &CatalogNode,
    source: &str,
    tracker: &str,
    release_title: &str,
    seen_at: DateTime<Utc>,
) -> Result<()> {
    let Some(air_utc) = node.air_or_release_at else {
        return Ok(());
    };
    let lag_minutes = (seen_at.signed_duration_since(air_utc).num_seconds() as f64) / 60.0;
    if matches!(
        classify_observation_fields(air_utc, seen_at, lag_minutes, Some(item.created_at)),
        ObservationClass::HistoricalBackfill | ObservationClass::PreAirOutlier
    ) {
        return Ok(());
    }
    let network = item_network(item);
    let tz = infer_network_origin_tz(network.as_deref());
    let (scheduled_local_iso, is_dst) = compute_tz_dst_info(air_utc, tz);

    let parsed = parse_episode_title(release_title);
    let season = node
        .index_number
        .or_else(|| parsed.season_numbers.first().copied());
    let episode = node
        .secondary_index
        .or_else(|| parsed.episode_numbers.first().copied());
    let group_key = parsed
        .release_group
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    let metric = ReleaseTimingMetric {
        id: Uuid::new_v4().to_string(),
        source: source.to_string(),
        tracker: tracker.to_string(),
        catalog_item_id: item.id.clone(),
        series_title: item.title.clone(),
        network,
        origin_tz: tz.name().to_string(),
        season,
        episode,
        release_title: release_title.to_string(),
        release_group: Some(group_key),
        scheduled_air_utc: air_utc,
        scheduled_local_iso,
        first_seen_utc: seen_at,
        lag_minutes,
        is_dst,
    };
    db.record_release_timing_metric(&metric).await
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn filter_fresh_metrics<'a>(
    metrics: &'a [ReleaseTimingMetric],
    items: &[CatalogItem],
) -> Vec<&'a ReleaseTimingMetric> {
    let created_by_item: HashMap<&str, DateTime<Utc>> = items
        .iter()
        .map(|i| (i.id.as_str(), i.created_at))
        .collect();
    metrics
        .iter()
        .filter(|m| {
            classify_observation_fields(
                m.scheduled_air_utc,
                m.first_seen_utc,
                m.lag_minutes,
                created_by_item.get(m.catalog_item_id.as_str()).copied(),
            ) == ObservationClass::Fresh
        })
        .collect()
}

fn network_lag_map(metrics: &[&ReleaseTimingMetric]) -> HashMap<String, f64> {
    let mut grouped: HashMap<String, Vec<f64>> = HashMap::new();
    for m in metrics {
        let key = m
            .network
            .as_deref()
            .unwrap_or("Unknown")
            .trim()
            .to_ascii_lowercase();
        grouped.entry(key).or_default().push(m.lag_minutes);
    }
    let mut out = HashMap::new();
    for (k, mut vals) in grouped {
        vals.sort_by(|a, b| a.total_cmp(b));
        out.insert(k, percentile_sorted(&vals, 0.5));
    }
    out
}

pub fn default_expected_lag_minutes(network: Option<&str>) -> f64 {
    let net = network.unwrap_or("").to_ascii_lowercase();
    if [
        "apple tv",
        "disney+",
        "paramount+",
        "netflix",
        "hulu",
        "peacock",
        "prime video",
    ]
    .iter()
    .any(|k| net.contains(k))
    {
        // Streaming platforms often drop at or slightly ahead of listed timestamp.
        return 0.0;
    }
    // Traditional broadcast/cable releases typically appear ~35 minutes after broadcast start.
    35.0
}

/// Compute adaptive TV RSS polling delay plus active hot-window show context.
pub async fn next_adaptive_rss_delay(
    db: &Database,
    items: &[CatalogItem],
    cfg: &MediaConfig,
    now: DateTime<Utc>,
) -> (Duration, bool, Vec<String>) {
    if !cfg.adaptive_rss_windows {
        return (
            Duration::from_secs(cfg.rss_sync_interval_secs.max(60)),
            false,
            Vec::new(),
        );
    }
    let metrics = db
        .list_release_timing_metrics(METRIC_FETCH_LIMIT)
        .await
        .unwrap_or_default();
    let fresh_metrics = filter_fresh_metrics(&metrics, items);
    let lag_by_net = network_lag_map(&fresh_metrics);
    let canary_ids = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
    let canary_only = !canary_ids.is_empty();

    let mut active_shows = Vec::new();
    for item in items {
        if item.kind != MediaKind::Tv || !item.monitored {
            continue;
        }
        if canary_only && !canary_ids.contains(&item.id) {
            continue;
        }
        let nodes = db.list_catalog_nodes(&item.id).await.unwrap_or_default();
        let net = item_network(item);
        let net_key = net
            .as_deref()
            .unwrap_or("Unknown")
            .trim()
            .to_ascii_lowercase();
        let expected_lag = lag_by_net
            .get(&net_key)
            .copied()
            .unwrap_or_else(|| default_expected_lag_minutes(net.as_deref()));

        for n in nodes {
            if n.node_kind != CatalogNodeKind::Episode || !n.monitored || n.cutoff_met {
                continue;
            }
            let Some(air_utc) = n.air_or_release_at else {
                continue;
            };
            let predicted_drop = air_utc + ChronoDuration::seconds((expected_lag * 60.0) as i64);
            let win_start = predicted_drop - ChronoDuration::minutes(20);
            let win_end = predicted_drop + ChronoDuration::minutes(120);
            if now >= win_start && now <= win_end {
                active_shows.push(item.title.clone());
                break;
            }
        }
    }

    let in_hot = !active_shows.is_empty();
    let secs = if in_hot {
        cfg.rss_hot_interval_secs.max(60)
    } else {
        cfg.rss_quiet_interval_secs.max(60)
    };
    (Duration::from_secs(secs), in_hot, active_shows)
}

pub async fn summarize_release_metrics(db: &Database, items: &[CatalogItem]) -> Result<Value> {
    let metrics = db.list_release_timing_metrics(METRIC_FETCH_LIMIT).await?;
    let created_by_item: HashMap<&str, DateTime<Utc>> = items
        .iter()
        .map(|i| (i.id.as_str(), i.created_at))
        .collect();

    let mut fresh: Vec<&ReleaseTimingMetric> = Vec::new();
    let mut pre_air_early: Vec<&ReleaseTimingMetric> = Vec::new();
    let mut pre_air_outliers: Vec<&ReleaseTimingMetric> = Vec::new();
    let mut backfill: Vec<&ReleaseTimingMetric> = Vec::new();
    let mut excluded_rows: Vec<(ObservationClass, &ReleaseTimingMetric)> = Vec::new();

    let mut pre_air_count_by_net: HashMap<String, usize> = HashMap::new();
    let mut backfill_count_by_net: HashMap<String, usize> = HashMap::new();
    let mut pre_air_by_net_map: BTreeMap<String, Vec<&ReleaseTimingMetric>> = BTreeMap::new();

    for m in &metrics {
        let net_key = m.network.clone().unwrap_or_else(|| "Unknown".to_string());
        let cls = classify_observation_fields(
            m.scheduled_air_utc,
            m.first_seen_utc,
            m.lag_minutes,
            created_by_item.get(m.catalog_item_id.as_str()).copied(),
        );
        match cls {
            ObservationClass::Fresh => fresh.push(m),
            ObservationClass::PreAirEarly => {
                *pre_air_count_by_net.entry(net_key.clone()).or_default() += 1;
                pre_air_by_net_map.entry(net_key).or_default().push(m);
                pre_air_early.push(m);
                excluded_rows.push((cls, m));
            }
            ObservationClass::PreAirOutlier => {
                *pre_air_count_by_net.entry(net_key).or_default() += 1;
                pre_air_outliers.push(m);
                excluded_rows.push((cls, m));
            }
            ObservationClass::HistoricalBackfill => {
                *backfill_count_by_net.entry(net_key).or_default() += 1;
                backfill.push(m);
                excluded_rows.push((cls, m));
            }
        }
    }

    let mut by_net_map: BTreeMap<String, Vec<&ReleaseTimingMetric>> = BTreeMap::new();
    let mut by_series_map: BTreeMap<String, Vec<&ReleaseTimingMetric>> = BTreeMap::new();
    for &m in &fresh {
        let net_key = m.network.clone().unwrap_or_else(|| "Unknown".to_string());
        by_net_map.entry(net_key).or_default().push(m);
        by_series_map
            .entry(m.series_title.clone())
            .or_default()
            .push(m);
    }

    let by_network: Vec<Value> = by_net_map
        .into_iter()
        .map(|(network, rows)| {
            let mut lags: Vec<f64> = rows.iter().map(|r| r.lag_minutes).collect();
            lags.sort_by(|a, b| a.total_cmp(b));
            let avg_lag = lags.iter().sum::<f64>() / (lags.len() as f64);
            let dst_count = rows.iter().filter(|r| r.is_dst).count();
            let std_count = rows.len() - dst_count;
            let tz = rows
                .first()
                .map(|r| r.origin_tz.clone())
                .unwrap_or_else(|| infer_network_origin_tz(Some(&network)).name().to_string());
            let pre_air_samples = pre_air_count_by_net.get(&network).copied().unwrap_or(0);
            let backfill_excluded_samples =
                backfill_count_by_net.get(&network).copied().unwrap_or(0);
            json!({
                "network": network,
                "origin_tz": tz,
                "samples": rows.len(),
                "dst_samples": dst_count,
                "standard_samples": std_count,
                "pre_air_samples": pre_air_samples,
                "backfill_excluded_samples": backfill_excluded_samples,
                "p25_lag_minutes": round1(percentile_sorted(&lags, 0.25)),
                "median_lag_minutes": round1(percentile_sorted(&lags, 0.5)),
                "p75_lag_minutes": round1(percentile_sorted(&lags, 0.75)),
                "avg_lag_minutes": round1(avg_lag),
            })
        })
        .collect();

    let by_series: Vec<Value> = by_series_map
        .into_iter()
        .map(|(series, rows)| {
            let mut lags: Vec<f64> = rows.iter().map(|r| r.lag_minutes).collect();
            lags.sort_by(|a, b| a.total_cmp(b));
            let avg_lag = lags.iter().sum::<f64>() / (lags.len() as f64);
            json!({
                "series_title": series,
                "network": rows.first().and_then(|r| r.network.clone()),
                "origin_tz": rows.first().map(|r| r.origin_tz.clone()),
                "samples": rows.len(),
                "median_lag_minutes": round1(percentile_sorted(&lags, 0.5)),
                "avg_lag_minutes": round1(avg_lag),
            })
        })
        .collect();

    let pre_air_by_network: Vec<Value> = pre_air_by_net_map
        .into_iter()
        .map(|(network, rows)| {
            let mut leads: Vec<f64> = rows.iter().map(|r| -r.lag_minutes).collect();
            leads.sort_by(|a, b| a.total_cmp(b));
            let median_lead = round1(percentile_sorted(&leads, 0.5));
            let tz = rows
                .first()
                .map(|r| r.origin_tz.clone())
                .unwrap_or_else(|| infer_network_origin_tz(Some(&network)).name().to_string());
            json!({
                "network": network,
                "origin_tz": tz,
                "samples": rows.len(),
                "median_lead_minutes": median_lead,
                "median_raw_lag_minutes": round1(-median_lead),
            })
        })
        .collect();

    let lag_by_net = network_lag_map(&fresh);
    let now = Utc::now();
    let horizon_end = now + ChronoDuration::hours(48);
    let horizon_start = now - ChronoDuration::hours(6);

    let mut upcoming_windows = Vec::new();
    for item in items {
        if item.kind != MediaKind::Tv || !item.monitored {
            continue;
        }
        let nodes = db.list_catalog_nodes(&item.id).await.unwrap_or_default();
        let net = item_network(item);
        let tz = infer_network_origin_tz(net.as_deref());
        let net_key = net
            .as_deref()
            .unwrap_or("Unknown")
            .trim()
            .to_ascii_lowercase();
        let expected_lag = lag_by_net
            .get(&net_key)
            .copied()
            .unwrap_or_else(|| default_expected_lag_minutes(net.as_deref()));

        for n in nodes {
            if n.node_kind != CatalogNodeKind::Episode || !n.monitored || n.cutoff_met {
                continue;
            }
            let Some(air_utc) = n.air_or_release_at else {
                continue;
            };
            if air_utc < horizon_start || air_utc > horizon_end {
                continue;
            }
            let (air_local_iso, air_is_dst) = compute_tz_dst_info(air_utc, tz);
            let predicted_drop = air_utc + ChronoDuration::seconds((expected_lag * 60.0) as i64);
            let (drop_local_iso, drop_is_dst) = compute_tz_dst_info(predicted_drop, tz);
            let win_start = predicted_drop - ChronoDuration::minutes(20);
            let win_end = predicted_drop + ChronoDuration::minutes(120);
            let active_now = now >= win_start && now <= win_end;
            upcoming_windows.push(json!({
                "catalog_item_id": item.id,
                "series_title": item.title,
                "network": net,
                "origin_tz": tz.name(),
                "season": n.index_number,
                "episode": n.secondary_index,
                "episode_title": n.title,
                "air_utc": air_utc.to_rfc3339(),
                "air_local": air_local_iso,
                "is_dst": air_is_dst || drop_is_dst,
                "expected_lag_minutes": round1(expected_lag),
                "predicted_drop_utc": predicted_drop.to_rfc3339(),
                "predicted_drop_local": drop_local_iso,
                "window_start_utc": win_start.to_rfc3339(),
                "window_end_utc": win_end.to_rfc3339(),
                "in_hot_window_now": active_now,
            }));
        }
    }
    upcoming_windows.sort_by(|a, b| {
        a.get("predicted_drop_utc")
            .and_then(Value::as_str)
            .cmp(&b.get("predicted_drop_utc").and_then(Value::as_str))
    });

    let recent_observations: Vec<Value> = fresh
        .iter()
        .take(25)
        .map(|m| {
            json!({
                "source": m.source,
                "tracker": m.tracker,
                "series_title": m.series_title,
                "network": m.network,
                "origin_tz": m.origin_tz,
                "season": m.season,
                "episode": m.episode,
                "release_group": m.release_group,
                "release_title": m.release_title,
                "scheduled_local": m.scheduled_local_iso,
                "first_seen_utc": m.first_seen_utc.to_rfc3339(),
                "lag_minutes": round1(m.lag_minutes),
                "is_dst": m.is_dst,
            })
        })
        .collect();

    let excluded_observations: Vec<Value> = excluded_rows
        .iter()
        .take(25)
        .map(|(cls, m)| {
            json!({
                "classification": cls.as_str(),
                "series_title": m.series_title,
                "network": m.network,
                "season": m.season,
                "episode": m.episode,
                "lag_minutes": round1(m.lag_minutes),
                "scheduled_local": m.scheduled_local_iso,
                "first_seen_utc": m.first_seen_utc.to_rfc3339(),
            })
        })
        .collect();

    Ok(json!({
        "total_observations": fresh.len(),
        "raw_total_observations": metrics.len(),
        "fresh_window_max_minutes": MAX_FRESH_RELEASE_LAG_MINUTES,
        "pre_air_lead_max_minutes": MAX_PRE_AIR_LEAD_MINUTES,
        "backfill_observations_excluded": backfill.len(),
        "pre_air_observations_count": pre_air_early.len(),
        "pre_air_outlier_observations_excluded": pre_air_outliers.len(),
        "by_network": by_network,
        "by_series": by_series,
        "pre_air_by_network": pre_air_by_network,
        "upcoming_windows": upcoming_windows,
        "recent_observations": recent_observations,
        "excluded_observations": excluded_observations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use monarr_core::NodeStatus;

    #[test]
    fn dst_transitions_tracked_accurately_for_us_broadcast_and_streaming() {
        let ny = infer_network_origin_tz(Some("ABC (US)"));
        assert_eq!(ny, chrono_tz::America::New_York);

        let winter_utc = Utc.with_ymd_and_hms(2026, 12, 3, 1, 30, 0).unwrap();
        let (winter_iso, winter_dst) = compute_tz_dst_info(winter_utc, ny);
        assert!(!winter_dst);
        assert!(winter_iso.ends_with("-05:00"));

        let summer_utc = Utc.with_ymd_and_hms(2026, 7, 16, 0, 30, 0).unwrap();
        let (summer_iso, summer_dst) = compute_tz_dst_info(summer_utc, ny);
        assert!(summer_dst);
        assert!(summer_iso.ends_with("-04:00"));

        let la = infer_network_origin_tz(Some("Apple TV+"));
        assert_eq!(la, chrono_tz::America::Los_Angeles);
        let (_, la_dst) = compute_tz_dst_info(summer_utc, la);
        assert!(la_dst);
    }

    #[tokio::test]
    async fn adaptive_rss_windows_switch_between_hot_and_quiet_with_metrics() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 3, 2, 0, 0).unwrap();

        let item = CatalogItem {
            id: "sonarr:400".into(),
            kind: MediaKind::Tv,
            title: "Abbott Elementary".into(),
            year: Some(2021),
            external_id: Some("400".into()),
            monitored: true,
            quality_profile: "HD-720p First TV".into(),
            root_path: std::path::PathBuf::from("/data/Library/tv/Abbott Elementary"),
            status: "continuing".into(),
            metadata_json: json!({ "network": "ABC (US)" }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let past_ep = CatalogNode {
            id: "sonarr:400:s06e06".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(6),
            secondary_index: Some(6),
            title: "Prev".into(),
            air_or_release_at: Some(Utc.with_ymd_and_hms(2026, 11, 26, 1, 30, 0).unwrap()),
            monitored: true,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let tonight_ep = CatalogNode {
            id: "sonarr:400:s06e07".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(6),
            secondary_index: Some(7),
            title: "One Hundred".into(),
            air_or_release_at: Some(Utc.with_ymd_and_hms(2026, 12, 3, 1, 30, 0).unwrap()),
            monitored: true,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&past_ep).await.unwrap();
        db.upsert_catalog_node(&tonight_ep).await.unwrap();

        // Learned median lag = 30 min -> tonight_ep predicted drop is 02:00Z == `now`!
        record_tv_release_observation(
            &db,
            &item,
            &past_ep,
            "irc",
            "btn",
            "Abbott.Elementary.S06E06.Prev.720p.WEB-DL-NTb",
            Utc.with_ymd_and_hms(2026, 11, 26, 2, 0, 0).unwrap(),
        )
        .await
        .unwrap();

        let cfg = MediaConfig::default();
        let (delay_hot, in_hot, active) =
            next_adaptive_rss_delay(&db, std::slice::from_ref(&item), &cfg, now).await;
        assert!(in_hot);
        assert_eq!(delay_hot, Duration::from_secs(cfg.rss_hot_interval_secs));
        assert_eq!(active, vec!["Abbott Elementary".to_string()]);

        let quiet_time = Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap();
        let (delay_quiet, in_quiet, _) =
            next_adaptive_rss_delay(&db, std::slice::from_ref(&item), &cfg, quiet_time).await;
        assert!(!in_quiet);
        assert_eq!(
            delay_quiet,
            Duration::from_secs(cfg.rss_quiet_interval_secs)
        );

        let summary = summarize_release_metrics(&db, std::slice::from_ref(&item))
            .await
            .unwrap();
        assert_eq!(summary["total_observations"], 1);
        assert_eq!(summary["by_network"][0]["median_lag_minutes"], 30.0);
    }

    fn make_test_item(
        id: &str,
        title: &str,
        network: &str,
        created_at: DateTime<Utc>,
    ) -> CatalogItem {
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Tv,
            title: title.into(),
            year: Some(2024),
            external_id: Some(id.into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: std::path::PathBuf::from(format!("/data/tv/{title}")),
            status: "continuing".into(),
            metadata_json: json!({ "network": network }),
            created_at,
            updated_at: created_at,
        }
    }

    #[tokio::test]
    async fn summarize_excludes_historical_backfill_and_negative_outliers() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("release_metrics_restart.db");
        let db = Database::open(&db_path).unwrap();
        let now = Utc::now();
        let created = now - ChronoDuration::days(5);

        let abc_item = make_test_item("sonarr:1", "Fresh Show", "ABC (US)", created);
        let netflix_item = make_test_item("sonarr:2", "Stream Show", "Netflix", created);
        let bbc_item = make_test_item("sonarr:3", "Doctor Who (2005)", "BBC One", created);
        let showtime_item = make_test_item(
            "sonarr:4",
            "Early Cable",
            "Paramount+ with Showtime",
            created,
        );
        let disney_item = make_test_item("sonarr:5", "Early Stream", "Disney+", created);

        for it in [
            &abc_item,
            &netflix_item,
            &bbc_item,
            &showtime_item,
            &disney_item,
        ] {
            db.upsert_catalog_item(it).await.unwrap();
        }

        // Upcoming episodes within next 6 hours to verify expected_lag_minutes fallback & learned values.
        for (idx, it) in [
            &abc_item,
            &netflix_item,
            &bbc_item,
            &showtime_item,
            &disney_item,
        ]
        .iter()
        .enumerate()
        {
            let ep = CatalogNode {
                id: format!("{}:upcoming", it.id),
                catalog_item_id: it.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(9),
                secondary_index: Some((idx + 1) as i32),
                title: "Upcoming".into(),
                air_or_release_at: Some(now + ChronoDuration::hours(3)),
                monitored: true,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: created,
                updated_at: created,
            };
            db.upsert_catalog_node(&ep).await.unwrap();
        }

        // Insert pre-existing dirty DB rows simulating the production NAS state.
        let dirty_and_fresh = vec![
            // Fresh ABC observations: 30m and 40m -> median 35m (or 40m depending on rounded index)
            ReleaseTimingMetric {
                id: "m-abc-1".into(),
                source: "irc".into(),
                tracker: "btn".into(),
                catalog_item_id: abc_item.id.clone(),
                series_title: abc_item.title.clone(),
                network: Some("ABC (US)".into()),
                origin_tz: "America/New_York".into(),
                season: Some(1),
                episode: Some(1),
                release_title: "Fresh.Show.S01E01".into(),
                release_group: Some("NTb".into()),
                scheduled_air_utc: now - ChronoDuration::days(2),
                scheduled_local_iso: (now - ChronoDuration::days(2)).to_rfc3339(),
                first_seen_utc: now - ChronoDuration::days(2) + ChronoDuration::minutes(30),
                lag_minutes: 30.0,
                is_dst: false,
            },
            ReleaseTimingMetric {
                id: "m-abc-2".into(),
                source: "irc".into(),
                tracker: "btn".into(),
                catalog_item_id: abc_item.id.clone(),
                series_title: abc_item.title.clone(),
                network: Some("ABC (US)".into()),
                origin_tz: "America/New_York".into(),
                season: Some(1),
                episode: Some(2),
                release_title: "Fresh.Show.S01E02".into(),
                release_group: Some("NTb".into()),
                scheduled_air_utc: now - ChronoDuration::days(1),
                scheduled_local_iso: (now - ChronoDuration::days(1)).to_rfc3339(),
                first_seen_utc: now - ChronoDuration::days(1) + ChronoDuration::minutes(40),
                lag_minutes: 40.0,
                is_dst: false,
            },
            // Fresh Netflix observation: 15m
            ReleaseTimingMetric {
                id: "m-nf-fresh".into(),
                source: "rss".into(),
                tracker: "btn".into(),
                catalog_item_id: netflix_item.id.clone(),
                series_title: netflix_item.title.clone(),
                network: Some("Netflix".into()),
                origin_tz: "America/Los_Angeles".into(),
                season: Some(2),
                episode: Some(1),
                release_title: "Stream.Show.S02E01".into(),
                release_group: Some("FLUX".into()),
                scheduled_air_utc: now - ChronoDuration::hours(12),
                scheduled_local_iso: (now - ChronoDuration::hours(12)).to_rfc3339(),
                first_seen_utc: now - ChronoDuration::hours(12) + ChronoDuration::minutes(15),
                lag_minutes: 15.0,
                is_dst: false,
            },
            // Backfill Netflix (>30 days): 3.65M min
            ReleaseTimingMetric {
                id: "m-nf-old".into(),
                source: "rss".into(),
                tracker: "btn".into(),
                catalog_item_id: netflix_item.id.clone(),
                series_title: netflix_item.title.clone(),
                network: Some("Netflix".into()),
                origin_tz: "America/Los_Angeles".into(),
                season: Some(1),
                episode: Some(1),
                release_title: "Stream.Show.S01E01".into(),
                release_group: Some("FLUX".into()),
                scheduled_air_utc: now - ChronoDuration::minutes(3_649_504),
                scheduled_local_iso: (now - ChronoDuration::minutes(3_649_504)).to_rfc3339(),
                first_seen_utc: now - ChronoDuration::hours(2),
                lag_minutes: 3_649_504.1,
                is_dst: false,
            },
            // Backfill BBC One (Doctor Who 2005): ~10.33M min
            ReleaseTimingMetric {
                id: "m-bbc-old".into(),
                source: "rss".into(),
                tracker: "btn".into(),
                catalog_item_id: bbc_item.id.clone(),
                series_title: bbc_item.title.clone(),
                network: Some("BBC One".into()),
                origin_tz: "Europe/London".into(),
                season: Some(1),
                episode: Some(1),
                release_title: "Doctor.Who.2005.S01E01".into(),
                release_group: Some("BTN".into()),
                scheduled_air_utc: now - ChronoDuration::minutes(10_330_222),
                scheduled_local_iso: (now - ChronoDuration::minutes(10_330_222)).to_rfc3339(),
                first_seen_utc: now - ChronoDuration::hours(1),
                lag_minutes: 10_330_222.3,
                is_dst: false,
            },
            // Backfill within 30d window, but episode aired 3 days BEFORE item.created_at and seen after
            ReleaseTimingMetric {
                id: "m-abc-precreated".into(),
                source: "rss".into(),
                tracker: "btn".into(),
                catalog_item_id: abc_item.id.clone(),
                series_title: abc_item.title.clone(),
                network: Some("ABC (US)".into()),
                origin_tz: "America/New_York".into(),
                season: Some(0),
                episode: Some(1),
                release_title: "Fresh.Show.S00E01".into(),
                release_group: Some("NTb".into()),
                scheduled_air_utc: created - ChronoDuration::days(3),
                scheduled_local_iso: (created - ChronoDuration::days(3)).to_rfc3339(),
                first_seen_utc: created + ChronoDuration::hours(2),
                lag_minutes: 4_440.0,
                is_dst: false,
            },
            // Extreme pre-air outlier: -3858.1 min
            ReleaseTimingMetric {
                id: "m-showtime-neg".into(),
                source: "irc".into(),
                tracker: "btn".into(),
                catalog_item_id: showtime_item.id.clone(),
                series_title: showtime_item.title.clone(),
                network: Some("Paramount+ with Showtime".into()),
                origin_tz: "America/New_York".into(),
                season: Some(1),
                episode: Some(1),
                release_title: "Early.Cable.S01E01".into(),
                release_group: Some("NTb".into()),
                scheduled_air_utc: now + ChronoDuration::hours(64),
                scheduled_local_iso: (now + ChronoDuration::hours(64)).to_rfc3339(),
                first_seen_utc: now,
                lag_minutes: -3858.1,
                is_dst: false,
            },
            // Moderate pre-air / timezone early drop: -218.1 min
            ReleaseTimingMetric {
                id: "m-disney-early".into(),
                source: "irc".into(),
                tracker: "btn".into(),
                catalog_item_id: disney_item.id.clone(),
                series_title: disney_item.title.clone(),
                network: Some("Disney+".into()),
                origin_tz: "America/Los_Angeles".into(),
                season: Some(1),
                episode: Some(1),
                release_title: "Early.Stream.S01E01".into(),
                release_group: Some("FLUX".into()),
                scheduled_air_utc: now + ChronoDuration::minutes(218),
                scheduled_local_iso: (now + ChronoDuration::minutes(218)).to_rfc3339(),
                first_seen_utc: now,
                lag_minutes: -218.1,
                is_dst: false,
            },
        ];
        for m in &dirty_and_fresh {
            db.record_release_timing_metric(m).await.unwrap();
        }

        let all_items = vec![abc_item, netflix_item, bbc_item, showtime_item, disney_item];
        let summary = summarize_release_metrics(&db, &all_items).await.unwrap();

        assert_eq!(summary["total_observations"], 3);
        assert_eq!(summary["raw_total_observations"], 8);
        assert_eq!(summary["backfill_observations_excluded"], 3);
        assert_eq!(summary["pre_air_observations_count"], 1);
        assert_eq!(summary["pre_air_outlier_observations_excluded"], 1);

        let by_net = summary["by_network"].as_array().unwrap();
        assert_eq!(
            by_net.len(),
            2,
            "only ABC (US) and Netflix have fresh stats"
        );
        assert_eq!(by_net[0]["network"], "ABC (US)");
        assert_eq!(by_net[0]["samples"], 2);
        assert_eq!(by_net[0]["median_lag_minutes"], 40.0);
        assert_eq!(by_net[0]["avg_lag_minutes"], 35.0);
        assert_eq!(by_net[0]["backfill_excluded_samples"], 1);
        assert_eq!(by_net[1]["network"], "Netflix");
        assert_eq!(by_net[1]["samples"], 1);
        assert_eq!(by_net[1]["median_lag_minutes"], 15.0);
        assert_eq!(by_net[1]["backfill_excluded_samples"], 1);

        // No negative or multi-million medians anywhere in by_network / by_series
        for row in by_net {
            let med = row["median_lag_minutes"].as_f64().unwrap();
            assert!((0.0..=MAX_FRESH_RELEASE_LAG_MINUTES).contains(&med));
        }
        for row in summary["by_series"].as_array().unwrap() {
            let med = row["median_lag_minutes"].as_f64().unwrap();
            assert!((0.0..=MAX_FRESH_RELEASE_LAG_MINUTES).contains(&med));
        }

        // Pre-air early drop surfaced cleanly with positive lead magnitude
        let pre_air = summary["pre_air_by_network"].as_array().unwrap();
        assert_eq!(pre_air.len(), 1);
        assert_eq!(pre_air[0]["network"], "Disney+");
        assert_eq!(pre_air[0]["median_lead_minutes"], 218.1);
        assert_eq!(pre_air[0]["median_raw_lag_minutes"], -218.1);

        // Recent observations contain only fresh observations
        assert_eq!(summary["recent_observations"].as_array().unwrap().len(), 3);
        assert_eq!(
            summary["excluded_observations"].as_array().unwrap().len(),
            5
        );

        // Upcoming windows must never use -3858.1, -218.1, or 10.33M min
        let windows = summary["upcoming_windows"].as_array().unwrap();
        assert_eq!(windows.len(), 5);
        for w in windows {
            let exp = w["expected_lag_minutes"].as_f64().unwrap();
            assert!(
                (0.0..=60.0).contains(&exp),
                "unexpected expected_lag_minutes {exp} for {}",
                w["network"]
            );
        }

        // Reopen persisted database to verify reported totals survive restart unchanged.
        drop(db);
        let reopened = Database::open(&db_path).unwrap();
        let after_restart = summarize_release_metrics(&reopened, &all_items)
            .await
            .unwrap();
        assert_eq!(
            after_restart["total_observations"],
            summary["total_observations"]
        );
        assert_eq!(
            after_restart["raw_total_observations"],
            summary["raw_total_observations"]
        );
        assert_eq!(
            after_restart["backfill_observations_excluded"],
            summary["backfill_observations_excluded"]
        );
        assert_eq!(
            after_restart["pre_air_observations_count"],
            summary["pre_air_observations_count"]
        );
        assert_eq!(
            after_restart["pre_air_outlier_observations_excluded"],
            summary["pre_air_outlier_observations_excluded"]
        );
        assert_eq!(after_restart["by_network"], summary["by_network"]);
        assert_eq!(after_restart["by_series"], summary["by_series"]);
        assert_eq!(
            after_restart["pre_air_by_network"],
            summary["pre_air_by_network"]
        );
        assert_eq!(
            after_restart["recent_observations"],
            summary["recent_observations"]
        );
        assert_eq!(
            after_restart["excluded_observations"],
            summary["excluded_observations"]
        );
        assert_eq!(
            after_restart["upcoming_windows"],
            summary["upcoming_windows"]
        );
    }

    #[tokio::test]
    async fn record_tv_release_observation_guards_backfill_pre_air_and_spanning_packs() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let created = now - ChronoDuration::days(2);
        let item = make_test_item("sonarr:99", "Guard Show", "BBC One", created);
        db.upsert_catalog_item(&item).await.unwrap();

        let make_ep = |ep_num: i32, air: DateTime<Utc>| CatalogNode {
            id: format!("sonarr:99:s01e{ep_num:02}"),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(ep_num),
            title: format!("Ep {ep_num}"),
            air_or_release_at: Some(air),
            monitored: true,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: created,
            updated_at: created,
        };

        // 1. Historical >30 days -> ignored at ingestion
        let ancient = make_ep(1, now - ChronoDuration::days(365));
        record_tv_release_observation(&db, &item, &ancient, "rss", "btn", "Guard.S01E01", now)
            .await
            .unwrap();

        // 2. Aired 1 day before catalog item was created, seen after created -> ignored
        let pre_created = make_ep(2, created - ChronoDuration::days(1));
        record_tv_release_observation(&db, &item, &pre_created, "rss", "btn", "Guard.S01E02", now)
            .await
            .unwrap();

        // 3. Extreme negative pre-air leak (-48h < -12h) -> ignored
        let extreme_early = make_ep(3, now + ChronoDuration::hours(48));
        record_tv_release_observation(
            &db,
            &item,
            &extreme_early,
            "irc",
            "btn",
            "Guard.S01E03",
            now,
        )
        .await
        .unwrap();

        // 4. Moderate pre-air (-3h) -> persisted as pre_air_early without polluting fresh stats
        let moderate_early = make_ep(4, now + ChronoDuration::hours(3));
        record_tv_release_observation(
            &db,
            &item,
            &moderate_early,
            "irc",
            "btn",
            "Guard.S01E04",
            now,
        )
        .await
        .unwrap();

        // 5. Fresh observation (+25 min) -> persisted and summarized
        let fresh = make_ep(5, now - ChronoDuration::minutes(25));
        record_tv_release_observation(&db, &item, &fresh, "irc", "btn", "Guard.S01E05", now)
            .await
            .unwrap();

        let rows = db.list_release_timing_metrics(50).await.unwrap();
        assert_eq!(rows.len(), 2);

        let summary = summarize_release_metrics(&db, std::slice::from_ref(&item))
            .await
            .unwrap();
        assert_eq!(summary["total_observations"], 1);
        assert_eq!(summary["pre_air_observations_count"], 1);
        assert_eq!(summary["by_network"][0]["median_lag_minutes"], 25.0);

        // Spanning season-pack detection (>2 episodes spanning >24h) vs same-day streaming drop
        let week1 = make_ep(1, now - ChronoDuration::days(21));
        let week2 = make_ep(2, now - ChronoDuration::days(14));
        let week3 = make_ep(3, now - ChronoDuration::days(7));
        assert!(is_spanning_season_pack([&week1, &week2, &week3]));

        let drop_a = make_ep(1, now);
        let drop_b = make_ep(2, now);
        let drop_c = make_ep(3, now);
        assert!(!is_spanning_season_pack([&drop_a, &drop_b, &drop_c]));
    }
}
