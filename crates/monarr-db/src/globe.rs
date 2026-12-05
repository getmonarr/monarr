use crate::Database;
use chrono::{DateTime, Duration, Utc};
use monarr_core::{
    GlobeCityRank, GlobeCumulativeResponse, GlobeHistoryBucket, GlobeHistoryFlow, GlobeHomeAnchor,
    GlobeTimelapseResponse, MonarrError, Result,
};
use rusqlite::{params, types::Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct GlobeFlowDeltaRow {
    pub observed_at: DateTime<Utc>,
    pub info_hash: String,
    pub backend: String,
    pub geo_key: String,
    pub area_label: String,
    pub country_code: Option<String>,
    pub lat: f32,
    pub lon: f32,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub peak_dl_bps: u64,
    pub peak_ul_bps: u64,
    pub peer_samples: u64,
    pub have_pulses: u64,
}

fn bucket_hour_str(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:00:00Z").to_string()
}

fn bucket_day_str(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d").to_string()
}

impl Database {
    pub async fn record_globe_flow_deltas(&self, deltas: Vec<GlobeFlowDeltaRow>) -> Result<()> {
        if deltas.is_empty() {
            return Ok(());
        }
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt_h = tx
                    .prepare_cached(
                        "INSERT INTO globe_flow_hourly (
                            bucket_hour, info_hash, backend, geo_key, area_label, country_code,
                            lat, lon, bytes_in, bytes_out, peak_dl_bps, peak_ul_bps,
                            peer_samples, have_pulses
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(bucket_hour, info_hash, geo_key) DO UPDATE SET
                            backend = CASE WHEN excluded.backend != '' THEN excluded.backend ELSE globe_flow_hourly.backend END,
                            area_label = excluded.area_label,
                            country_code = COALESCE(excluded.country_code, globe_flow_hourly.country_code),
                            bytes_in = globe_flow_hourly.bytes_in + excluded.bytes_in,
                            bytes_out = globe_flow_hourly.bytes_out + excluded.bytes_out,
                            peak_dl_bps = MAX(globe_flow_hourly.peak_dl_bps, excluded.peak_dl_bps),
                            peak_ul_bps = MAX(globe_flow_hourly.peak_ul_bps, excluded.peak_ul_bps),
                            peer_samples = globe_flow_hourly.peer_samples + excluded.peer_samples,
                            have_pulses = globe_flow_hourly.have_pulses + excluded.have_pulses",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let mut stmt_d = tx
                    .prepare_cached(
                        "INSERT INTO globe_flow_daily (
                            bucket_day, info_hash, backend, geo_key, area_label, country_code,
                            lat, lon, bytes_in, bytes_out, peak_dl_bps, peak_ul_bps,
                            peer_samples, have_pulses
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(bucket_day, info_hash, geo_key) DO UPDATE SET
                            backend = CASE WHEN excluded.backend != '' THEN excluded.backend ELSE globe_flow_daily.backend END,
                            area_label = excluded.area_label,
                            country_code = COALESCE(excluded.country_code, globe_flow_daily.country_code),
                            bytes_in = globe_flow_daily.bytes_in + excluded.bytes_in,
                            bytes_out = globe_flow_daily.bytes_out + excluded.bytes_out,
                            peak_dl_bps = MAX(globe_flow_daily.peak_dl_bps, excluded.peak_dl_bps),
                            peak_ul_bps = MAX(globe_flow_daily.peak_ul_bps, excluded.peak_ul_bps),
                            peer_samples = globe_flow_daily.peer_samples + excluded.peer_samples,
                            have_pulses = globe_flow_daily.have_pulses + excluded.have_pulses",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                for row in &deltas {
                    let hour = bucket_hour_str(row.observed_at);
                    let day = bucket_day_str(row.observed_at);
                    let hash = row.info_hash.trim().to_ascii_lowercase();
                    let backend = row.backend.trim().to_ascii_lowercase();
                    let bin = i64::try_from(row.bytes_in).unwrap_or(i64::MAX);
                    let bout = i64::try_from(row.bytes_out).unwrap_or(i64::MAX);
                    let pdl = i64::try_from(row.peak_dl_bps).unwrap_or(i64::MAX);
                    let pul = i64::try_from(row.peak_ul_bps).unwrap_or(i64::MAX);
                    let samples = i64::try_from(row.peer_samples).unwrap_or(i64::MAX);
                    let haves = i64::try_from(row.have_pulses).unwrap_or(i64::MAX);

                    stmt_h
                        .execute(params![
                            hour,
                            hash,
                            backend,
                            row.geo_key,
                            row.area_label,
                            row.country_code,
                            row.lat as f64,
                            row.lon as f64,
                            bin,
                            bout,
                            pdl,
                            pul,
                            samples,
                            haves,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;

                    stmt_d
                        .execute(params![
                            day,
                            hash,
                            backend,
                            row.geo_key,
                            row.area_label,
                            row.country_code,
                            row.lat as f64,
                            row.lon as f64,
                            bin,
                            bout,
                            pdl,
                            pul,
                            samples,
                            haves,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn prune_globe_hourly(&self, retain_days: u32) -> Result<usize> {
        let cutoff = bucket_hour_str(Utc::now() - Duration::days(retain_days.max(1) as i64));
        self.with_conn(move |conn| {
            let deleted = conn
                .execute(
                    "DELETE FROM globe_flow_hourly WHERE bucket_hour < ?1",
                    params![cutoff],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    pub async fn query_globe_timelapse(
        &self,
        range: &str,
        info_hash: Option<String>,
        backend: Option<String>,
        home: GlobeHomeAnchor,
    ) -> Result<GlobeTimelapseResponse> {
        let range_norm = normalize_range(range);
        let use_hourly = matches!(range_norm, "1h" | "24h" | "7d");
        let granularity = if use_hourly { "hourly" } else { "daily" }.to_string();
        let cutoff = range_cutoff(range_norm, use_hourly);
        let hash_filter = info_hash
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        let backend_filter = normalize_backend(backend);

        let range_owned = range_norm.to_string();
        let hash_ret = hash_filter.clone();

        self.with_conn(move |conn| {
            let (table, col) = if use_hourly {
                ("globe_flow_hourly", "bucket_hour")
            } else {
                ("globe_flow_daily", "bucket_day")
            };

            let mut where_parts = Vec::new();
            let mut bind_vals: Vec<Value> = Vec::new();
            if let Some(c) = cutoff {
                where_parts.push(format!("{col} >= ?{}", bind_vals.len() + 1));
                bind_vals.push(Value::Text(c));
            }
            if let Some(ref h) = hash_filter {
                where_parts.push(format!("info_hash = ?{}", bind_vals.len() + 1));
                bind_vals.push(Value::Text(h.clone()));
            }
            if let Some(ref b) = backend_filter {
                where_parts.push(format!("backend = ?{}", bind_vals.len() + 1));
                bind_vals.push(Value::Text(b.clone()));
            }
            let where_sql = if where_parts.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", where_parts.join(" AND "))
            };

            let sql = format!(
                "SELECT {col}, geo_key, MAX(area_label), MAX(country_code),
                        AVG(lat), AVG(lon),
                        SUM(bytes_in), SUM(bytes_out),
                        MAX(peak_dl_bps), MAX(peak_ul_bps), SUM(have_pulses)
                 FROM {table}
                 {where_sql}
                 GROUP BY {col}, geo_key
                 ORDER BY {col} ASC, (SUM(bytes_in) + SUM(bytes_out)) DESC"
            );

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let params_iter = rusqlite::params_from_iter(bind_vals.iter());
            let mut rows = stmt
                .query(params_iter)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut buckets_map: BTreeMap<String, GlobeHistoryBucket> = BTreeMap::new();
            while let Some(r) = rows
                .next()
                .map_err(|e| MonarrError::Database(e.to_string()))?
            {
                let bucket_ts: String =
                    r.get(0).map_err(|e| MonarrError::Database(e.to_string()))?;
                let geo_key: String = r.get(1).map_err(|e| MonarrError::Database(e.to_string()))?;
                let area_label: String =
                    r.get(2).map_err(|e| MonarrError::Database(e.to_string()))?;
                let country_code: Option<String> =
                    r.get(3).map_err(|e| MonarrError::Database(e.to_string()))?;
                let lat: f64 = r.get(4).map_err(|e| MonarrError::Database(e.to_string()))?;
                let lon: f64 = r.get(5).map_err(|e| MonarrError::Database(e.to_string()))?;
                let bytes_in: i64 = r.get(6).map_err(|e| MonarrError::Database(e.to_string()))?;
                let bytes_out: i64 = r.get(7).map_err(|e| MonarrError::Database(e.to_string()))?;
                let peak_dl: i64 = r.get(8).map_err(|e| MonarrError::Database(e.to_string()))?;
                let peak_ul: i64 = r.get(9).map_err(|e| MonarrError::Database(e.to_string()))?;
                let haves: i64 = r
                    .get(10)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let bin_u = bytes_in.max(0) as u64;
                let bout_u = bytes_out.max(0) as u64;

                let entry =
                    buckets_map
                        .entry(bucket_ts.clone())
                        .or_insert_with(|| GlobeHistoryBucket {
                            bucket_ts,
                            total_in: 0,
                            total_out: 0,
                            flows: Vec::new(),
                        });
                entry.total_in = entry.total_in.saturating_add(bin_u);
                entry.total_out = entry.total_out.saturating_add(bout_u);
                if entry.flows.len() < 300 {
                    entry.flows.push(GlobeHistoryFlow {
                        geo_key,
                        area_label,
                        country_code,
                        lat: lat as f32,
                        lon: lon as f32,
                        bytes_in: bin_u,
                        bytes_out: bout_u,
                        peak_dl_bps: peak_dl.max(0) as u64,
                        peak_ul_bps: peak_ul.max(0) as u64,
                        have_pulses: haves.max(0) as u64,
                    });
                }
            }

            Ok(GlobeTimelapseResponse {
                range: range_owned,
                granularity,
                info_hash: hash_ret,
                home,
                buckets: buckets_map.into_values().collect(),
            })
        })
        .await
    }

    pub async fn query_globe_cumulative(
        &self,
        range: &str,
        info_hash: Option<String>,
        backend: Option<String>,
        home: GlobeHomeAnchor,
    ) -> Result<GlobeCumulativeResponse> {
        let range_norm = normalize_range(range);
        let use_hourly = matches!(range_norm, "1h" | "24h" | "7d");
        let cutoff = range_cutoff(range_norm, use_hourly);
        let hash_filter = info_hash
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        let backend_filter = normalize_backend(backend);

        let range_owned = range_norm.to_string();
        let hash_ret = hash_filter.clone();

        self.with_conn(move |conn| {
            let (table, col) = if use_hourly {
                ("globe_flow_hourly", "bucket_hour")
            } else {
                ("globe_flow_daily", "bucket_day")
            };

            let mut where_parts = Vec::new();
            let mut bind_vals: Vec<Value> = Vec::new();
            if let Some(c) = cutoff {
                where_parts.push(format!("{col} >= ?{}", bind_vals.len() + 1));
                bind_vals.push(Value::Text(c));
            }
            if let Some(ref h) = hash_filter {
                where_parts.push(format!("info_hash = ?{}", bind_vals.len() + 1));
                bind_vals.push(Value::Text(h.clone()));
            }
            if let Some(ref b) = backend_filter {
                where_parts.push(format!("backend = ?{}", bind_vals.len() + 1));
                bind_vals.push(Value::Text(b.clone()));
            }
            let where_sql = if where_parts.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", where_parts.join(" AND "))
            };

            let sql = format!(
                "SELECT geo_key, MAX(area_label), MAX(country_code),
                        AVG(lat), AVG(lon),
                        SUM(bytes_in), SUM(bytes_out),
                        MAX(peak_dl_bps), MAX(peak_ul_bps), SUM(have_pulses)
                 FROM {table}
                 {where_sql}
                 GROUP BY geo_key
                 ORDER BY (SUM(bytes_in) + SUM(bytes_out)) DESC
                 LIMIT 500"
            );

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let params_iter = rusqlite::params_from_iter(bind_vals.iter());
            let mut rows = stmt
                .query(params_iter)
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut flows = Vec::new();
            let mut total_bytes_in = 0u64;
            let mut total_bytes_out = 0u64;

            while let Some(r) = rows
                .next()
                .map_err(|e| MonarrError::Database(e.to_string()))?
            {
                let geo_key: String = r.get(0).map_err(|e| MonarrError::Database(e.to_string()))?;
                let area_label: String =
                    r.get(1).map_err(|e| MonarrError::Database(e.to_string()))?;
                let country_code: Option<String> =
                    r.get(2).map_err(|e| MonarrError::Database(e.to_string()))?;
                let lat: f64 = r.get(3).map_err(|e| MonarrError::Database(e.to_string()))?;
                let lon: f64 = r.get(4).map_err(|e| MonarrError::Database(e.to_string()))?;
                let bin_u = r
                    .get::<_, i64>(5)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .max(0) as u64;
                let bout_u = r
                    .get::<_, i64>(6)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .max(0) as u64;
                let peak_dl = r
                    .get::<_, i64>(7)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .max(0) as u64;
                let peak_ul = r
                    .get::<_, i64>(8)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .max(0) as u64;
                let haves = r
                    .get::<_, i64>(9)
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .max(0) as u64;

                total_bytes_in = total_bytes_in.saturating_add(bin_u);
                total_bytes_out = total_bytes_out.saturating_add(bout_u);
                flows.push(GlobeCityRank {
                    geo_key,
                    area_label,
                    country_code,
                    lat: lat as f32,
                    lon: lon as f32,
                    bytes_in: bin_u,
                    bytes_out: bout_u,
                    peak_dl_bps: peak_dl,
                    peak_ul_bps: peak_ul,
                    have_pulses: haves,
                });
            }

            let mut top_sources: Vec<GlobeCityRank> =
                flows.iter().filter(|f| f.bytes_in > 0).cloned().collect();
            top_sources.sort_by(|a, b| b.bytes_in.cmp(&a.bytes_in));
            top_sources.truncate(10);

            let mut top_destinations: Vec<GlobeCityRank> =
                flows.iter().filter(|f| f.bytes_out > 0).cloned().collect();
            top_destinations.sort_by(|a, b| b.bytes_out.cmp(&a.bytes_out));
            top_destinations.truncate(10);

            Ok(GlobeCumulativeResponse {
                range: range_owned,
                info_hash: hash_ret,
                home,
                total_bytes_in,
                total_bytes_out,
                flows,
                top_sources,
                top_destinations,
            })
        })
        .await
    }
}

fn normalize_backend(raw: Option<String>) -> Option<String> {
    let s = raw?.trim().to_ascii_lowercase();
    if s.is_empty() || s == "all" {
        return None;
    }
    match s.as_str() {
        "qbit" | "qbittorrent" => Some("qbittorrent".to_string()),
        "native_bt" | "native-bt" | "monarr_bt" | "monarr-bt" => Some("native_bt".to_string()),
        _ => Some(s),
    }
}

fn normalize_range(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1h" => "1h",
        "24h" | "1d" => "24h",
        "7d" | "1w" => "7d",
        "30d" | "1m" => "30d",
        _ => "all",
    }
}

fn range_cutoff(range: &str, use_hourly: bool) -> Option<String> {
    let now = Utc::now();
    let delta = match range {
        "1h" => Duration::hours(1),
        "24h" => Duration::hours(24),
        "7d" => Duration::days(7),
        "30d" => Duration::days(30),
        _ => return None,
    };
    let dt = now - delta;
    Some(if use_hourly {
        bucket_hour_str(dt)
    } else {
        bucket_day_str(dt)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_home() -> GlobeHomeAnchor {
        GlobeHomeAnchor {
            lat: 40.71,
            lon: -74.01,
            label: "New York".into(),
            configured: true,
        }
    }

    #[tokio::test]
    async fn globe_history_accumulates_queries_and_prunes_hourly() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let old = now - Duration::days(45);

        db.record_globe_flow_deltas(vec![
            GlobeFlowDeltaRow {
                observed_at: now - Duration::hours(2),
                info_hash: "ABCD1234".into(),
                backend: "qbittorrent".into(),
                geo_key: "NL:Amsterdam".into(),
                area_label: "Amsterdam, NL".into(),
                country_code: Some("NL".into()),
                lat: 52.37,
                lon: 4.90,
                bytes_in: 500_000,
                bytes_out: 100_000,
                peak_dl_bps: 250_000,
                peak_ul_bps: 50_000,
                peer_samples: 1,
                have_pulses: 4,
            },
            GlobeFlowDeltaRow {
                observed_at: now - Duration::hours(2),
                info_hash: "ABCD1234".into(),
                backend: "qbittorrent".into(),
                geo_key: "NL:Amsterdam".into(),
                area_label: "Amsterdam, NL".into(),
                country_code: Some("NL".into()),
                lat: 52.37,
                lon: 4.90,
                bytes_in: 250_000,
                bytes_out: 50_000,
                peak_dl_bps: 400_000,
                peak_ul_bps: 20_000,
                peer_samples: 1,
                have_pulses: 2,
            },
            GlobeFlowDeltaRow {
                observed_at: now,
                info_hash: "EFGH5678".into(),
                backend: "native_bt".into(),
                geo_key: "JP:Tokyo".into(),
                area_label: "Tokyo, JP".into(),
                country_code: Some("JP".into()),
                lat: 35.68,
                lon: 139.76,
                bytes_in: 100_000,
                bytes_out: 900_000,
                peak_dl_bps: 100_000,
                peak_ul_bps: 600_000,
                peer_samples: 2,
                have_pulses: 1,
            },
            GlobeFlowDeltaRow {
                observed_at: old,
                info_hash: "ABCD1234".into(),
                backend: "qbittorrent".into(),
                geo_key: "DE:Frankfurt".into(),
                area_label: "Frankfurt, DE".into(),
                country_code: Some("DE".into()),
                lat: 50.11,
                lon: 8.68,
                bytes_in: 1_000_000,
                bytes_out: 200_000,
                peak_dl_bps: 500_000,
                peak_ul_bps: 100_000,
                peer_samples: 1,
                have_pulses: 0,
            },
        ])
        .await
        .unwrap();

        let tl = db
            .query_globe_timelapse("24h", None, None, test_home())
            .await
            .unwrap();
        assert_eq!(tl.granularity, "hourly");
        assert_eq!(tl.buckets.len(), 2);
        assert_eq!(tl.buckets[0].total_in, 750_000);
        assert_eq!(tl.buckets[0].total_out, 150_000);
        assert_eq!(tl.buckets[0].flows[0].peak_dl_bps, 400_000);
        assert_eq!(tl.buckets[0].flows[0].have_pulses, 6);

        let tl_native = db
            .query_globe_timelapse("24h", None, Some("native_bt".into()), test_home())
            .await
            .unwrap();
        assert_eq!(tl_native.buckets.len(), 1);
        assert_eq!(tl_native.buckets[0].flows[0].geo_key, "JP:Tokyo");

        let cum_all = db
            .query_globe_cumulative("all", None, None, test_home())
            .await
            .unwrap();
        assert_eq!(cum_all.total_bytes_in, 1_850_000);
        assert_eq!(cum_all.total_bytes_out, 1_250_000);
        assert_eq!(cum_all.top_sources[0].geo_key, "DE:Frankfurt");
        assert_eq!(cum_all.top_destinations[0].geo_key, "JP:Tokyo");

        let cum_qbit = db
            .query_globe_cumulative("all", None, Some("qbittorrent".into()), test_home())
            .await
            .unwrap();
        assert_eq!(cum_qbit.flows.len(), 2);
        assert_eq!(cum_qbit.total_bytes_in, 1_750_000);

        let filtered = db
            .query_globe_cumulative("24h", Some("abcd1234".into()), None, test_home())
            .await
            .unwrap();
        assert_eq!(filtered.flows.len(), 1);
        assert_eq!(filtered.total_bytes_in, 750_000);

        let pruned = db.prune_globe_hourly(30).await.unwrap();
        assert_eq!(pruned, 1);

        // Daily table retains 45-day-old Frankfurt entry indefinitely.
        let cum_after = db
            .query_globe_cumulative("all", None, None, test_home())
            .await
            .unwrap();
        assert_eq!(cum_after.flows.len(), 3);
    }
}
