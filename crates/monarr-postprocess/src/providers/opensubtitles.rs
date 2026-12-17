use super::*;
use monarr_db::rusqlite::TransactionBehavior;
use monarr_kernel::TokenBucket;
use std::collections::BTreeMap;
use std::sync::LazyLock;

// Worker, manual downloads, credential probes and VIP hosts use the same egress IP.
// Preserve the 120/minute budget without a burst at startup or after idle time.
pub(super) static REQUESTS: LazyLock<TokenBucket> = LazyLock::new(|| TokenBucket::new(120, 1));
pub(super) static DOWNLOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const LEDGER: &str = "quota.opensubtitles.downloads.v1";
const DAY_MS: i64 = 86_400_000;

pub(super) fn imdb_number(id: &str) -> Option<u64> {
    id.trim()
        .trim_start_matches("tt")
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

// OpenSubtitles redirects noncanonical requests before authentication. Do not
// follow Location with the API key. Build the canonical query on the pinned URL.
pub(super) fn search_url(
    base: &str,
    q: &SubtitleSearchQuery,
) -> std::result::Result<reqwest::Url, ProviderError> {
    let mut url = reqwest::Url::parse(&format!("{base}/subtitles"))
        .map_err(|e| ProviderError::InvalidPayload(e.to_string()))?;
    let tv = matches!(q.media_kind, MediaKind::Tv);
    let mut fields = BTreeMap::new();
    fields.insert("languages", normalize_lang_code(&q.language));
    fields.insert("type", if tv { "episode" } else { "movie" }.to_string());
    fields.insert(
        "foreign_parts_only",
        if q.forced { "only" } else { "exclude" }.to_string(),
    );
    match q.hi_policy {
        HearingImpairedPolicy::Exclude => {
            fields.insert("hearing_impaired", "exclude".into());
        }
        HearingImpairedPolicy::Only => {
            fields.insert("hearing_impaired", "only".into());
        }
        HearingImpairedPolicy::Include | HearingImpairedPolicy::Prefer => {}
    }
    if let Some(hash) = &q.moviehash {
        fields.insert("moviehash", hash.to_ascii_lowercase());
    }
    if let Some(size) = q.moviebytesize {
        fields.insert("moviebytesize", size.to_string());
    }
    let imdb = q.imdb_id.as_deref().and_then(imdb_number);
    if let Some(id) = imdb {
        fields.insert(
            if tv { "parent_imdb_id" } else { "imdb_id" },
            id.to_string(),
        );
    }
    if let Some(id) = q.tmdb_id {
        fields.insert(
            if tv { "parent_tmdb_id" } else { "tmdb_id" },
            id.to_string(),
        );
    }
    if tv {
        if let Some(s) = q.season {
            fields.insert("season_number", s.to_string());
        }
        if let Some(e) = q.episode {
            fields.insert("episode_number", e.to_string());
        }
    }
    if q.moviehash.is_none() && imdb.is_none() && q.tmdb_id.is_none() {
        fields.insert("query", q.title.trim().to_lowercase());
    }
    url.query_pairs_mut().extend_pairs(fields);
    Ok(url)
}

fn state_error(_: MonarrError) -> ProviderError {
    ProviderError::Network("OpenSubtitles quota storage unavailable".into())
}

pub(super) fn rate_error(until: DateTime<Utc>, message: &str) -> ProviderError {
    ProviderError::RateLimited {
        provider: "opensubtitles".into(),
        retry_after: (until - Utc::now()).to_std().ok(),
        daily_reset_at: Some(until),
        message: message.to_string(),
    }
}

pub(super) async fn check_download(db: &Database) -> std::result::Result<(), ProviderError> {
    if let Some(s) = get_subtitle_provider_state(db, "opensubtitles")
        .await
        .map_err(state_error)?
    {
        if !s.enabled {
            return Err(ProviderError::NotConfigured(
                "OpenSubtitles disabled".into(),
            ));
        }
        let reset = s
            .daily_reset_at
            .filter(|_| s.daily_remaining.is_some_and(|left| left <= 0));
        if let Some(until) = s.backoff_until.max(reset).filter(|dt| *dt > Utc::now()) {
            return Err(rate_error(until, "waiting for provider cooldown"));
        }
    }
    Ok(())
}

// This budget is local to the deployment. An unset limit leaves other plans
// on their provider-reported quota. Never store API keys or file identities.
pub(super) async fn reserve_download(db: &Database) -> std::result::Result<(), ProviderError> {
    let limit = match std::env::var("MONARR_OPENSUBTITLES_DOWNLOADS_PER_24H") {
        Err(std::env::VarError::NotPresent) => return Ok(()),
        raw => raw
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                ProviderError::NotConfigured("invalid OpenSubtitles download budget".into())
            })?,
    };
    if let Some(until) = reserve(db, limit, Utc::now().timestamp_millis())
        .await
        .map_err(state_error)?
    {
        let msg = "local 24-hour download budget reached";
        let until = record_subtitle_provider_failure(db, "opensubtitles", msg, Some(until))
            .await
            .map_err(state_error)?;
        return Err(rate_error(until, msg));
    }
    Ok(())
}

// Commit before POST /download. A timeout or interrupted response can still
// consume quota, so the reservation survives ambiguous failures and restarts.
async fn reserve(db: &Database, limit: usize, now: i64) -> Result<Option<DateTime<Utc>>> {
    db.with_conn(move |conn| {
        let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                params![LEDGER],
                |row| row.get(0),
            )
            .optional()
            .map_err(err)?;
        let mut times: Vec<i64> = serde_json::from_str(raw.as_deref().unwrap_or("[]"))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        times.retain(|t| *t > now - DAY_MS);
        if times.len() >= limit {
            times.sort_unstable();
            let oldest = times[times.len() - limit];
            let reset = oldest
                .checked_add(DAY_MS)
                .and_then(DateTime::from_timestamp_millis)
                .ok_or_else(|| MonarrError::Database("invalid quota reservation".into()))?;
            return Ok(Some(reset));
        }
        times.push(now);
        Database::set_kv_tx(&tx, LEDGER, &json!(times))?;
        tx.commit().map_err(err)?;
        Ok(None)
    })
    .await
}

pub(super) fn retry_at(headers: &HeaderMap) -> Option<DateTime<Utc>> {
    let value = headers.get("retry-after")?.to_str().ok()?;
    let now = Utc::now();
    if let Ok(secs) = value.parse::<i64>() {
        return now.checked_add_signed(ChronoDuration::try_seconds(secs.max(1))?);
    }
    DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .filter(|dt| *dt > now)
}

pub(super) fn reset_at(body: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(body.get("reset_time_utc")?.as_str()?)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .filter(|dt| *dt > Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn opensubtitles_last_slot_is_atomic_and_persistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limit.db");
        let now = Utc::now().timestamp_millis();
        let db = Database::open(&path).unwrap();
        let mut times = vec![now - 10_000; 1999];
        times.push(now - DAY_MS);
        db.set_kv(LEDGER, &json!(times)).await.unwrap();
        let (a, b) = tokio::join!(reserve(&db, 2000, now), reserve(&db, 2000, now));
        let deadline = DateTime::from_timestamp_millis(now + DAY_MS - 10_000).unwrap();
        let mut results = [a.unwrap(), b.unwrap()];
        results.sort();
        assert_eq!(results, [None, Some(deadline)]);
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(reserve(&db, 2000, now + 1).await.unwrap(), Some(deadline));
        assert_eq!(
            reserve(&db, 2000, deadline.timestamp_millis())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_kv(LEDGER).await.unwrap(),
            Some(json!([now, deadline.timestamp_millis()]))
        );
        db.set_kv(LEDGER, &json!({"bad": true})).await.unwrap();
        assert!(reserve(&db, 2000, now).await.is_err());
    }

    #[test]
    fn opensubtitles_ignores_expired_or_malformed_reset() {
        assert!(reset_at(&json!({"reset_time_utc":"2020-01-01T00:00:00Z"})).is_none());
        assert!(reset_at(&json!({"reset_time_utc":"broken"})).is_none());
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("90"));
        let now = Utc::now();
        assert!(retry_at(&headers).unwrap() >= now + ChronoDuration::seconds(90));
    }
}
