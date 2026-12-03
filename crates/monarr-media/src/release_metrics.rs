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
        "max",
        "prime video",
        "amazon",
    ]
    .iter()
    .any(|k| raw.contains(k))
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
    let network = item_network(item);
    let tz = infer_network_origin_tz(network.as_deref());
    let (scheduled_local_iso, is_dst) = compute_tz_dst_info(air_utc, tz);
    let lag_minutes = (seen_at.signed_duration_since(air_utc).num_seconds() as f64) / 60.0;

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

fn network_lag_map(metrics: &[ReleaseTimingMetric]) -> HashMap<String, f64> {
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
        .list_release_timing_metrics(500)
        .await
        .unwrap_or_default();
    let lag_by_net = network_lag_map(&metrics);
    let canary_only = !cfg.tv_canary_item_ids.is_empty();

    let mut active_shows = Vec::new();
    for item in items {
        if item.kind != MediaKind::Tv || !item.monitored {
            continue;
        }
        if canary_only && !cfg.tv_canary_item_ids.contains(&item.id) {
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
    let metrics = db.list_release_timing_metrics(500).await?;
    let mut by_net_map: BTreeMap<String, Vec<&ReleaseTimingMetric>> = BTreeMap::new();
    let mut by_series_map: BTreeMap<String, Vec<&ReleaseTimingMetric>> = BTreeMap::new();
    for m in &metrics {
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
            let dst_count = rows.iter().filter(|r| r.is_dst).count();
            let std_count = rows.len() - dst_count;
            let tz = rows
                .first()
                .map(|r| r.origin_tz.clone())
                .unwrap_or_else(|| infer_network_origin_tz(Some(&network)).name().to_string());
            json!({
                "network": network,
                "origin_tz": tz,
                "samples": rows.len(),
                "dst_samples": dst_count,
                "standard_samples": std_count,
                "p25_lag_minutes": round1(percentile_sorted(&lags, 0.25)),
                "median_lag_minutes": round1(percentile_sorted(&lags, 0.5)),
                "p75_lag_minutes": round1(percentile_sorted(&lags, 0.75)),
            })
        })
        .collect();

    let by_series: Vec<Value> = by_series_map
        .into_iter()
        .map(|(series, rows)| {
            let mut lags: Vec<f64> = rows.iter().map(|r| r.lag_minutes).collect();
            lags.sort_by(|a, b| a.total_cmp(b));
            json!({
                "series_title": series,
                "network": rows.first().and_then(|r| r.network.clone()),
                "origin_tz": rows.first().map(|r| r.origin_tz.clone()),
                "samples": rows.len(),
                "median_lag_minutes": round1(percentile_sorted(&lags, 0.5)),
            })
        })
        .collect();

    let lag_by_net = network_lag_map(&metrics);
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

    let recent_observations: Vec<Value> = metrics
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

    Ok(json!({
        "total_observations": metrics.len(),
        "by_network": by_network,
        "by_series": by_series,
        "upcoming_windows": upcoming_windows,
        "recent_observations": recent_observations,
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
            next_adaptive_rss_delay(&db, &[item.clone()], &cfg, now).await;
        assert!(in_hot);
        assert_eq!(delay_hot, Duration::from_secs(cfg.rss_hot_interval_secs));
        assert_eq!(active, vec!["Abbott Elementary".to_string()]);

        let quiet_time = Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap();
        let (delay_quiet, in_quiet, _) =
            next_adaptive_rss_delay(&db, &[item.clone()], &cfg, quiet_time).await;
        assert!(!in_quiet);
        assert_eq!(
            delay_quiet,
            Duration::from_secs(cfg.rss_quiet_interval_secs)
        );

        let summary = summarize_release_metrics(&db, &[item]).await.unwrap();
        assert_eq!(summary["total_observations"], 1);
        assert_eq!(summary["by_network"][0]["median_lag_minutes"], 30.0);
    }
}
