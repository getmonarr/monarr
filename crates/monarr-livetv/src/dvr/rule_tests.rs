use super::tests::test_engine;
use super::{ActiveDvrGuard, ACTIVE_DVR_STATE};
use crate::LiveTvEngine;
use chrono::Utc;
use monarr_core::LiveTvModuleConfig;
use monarr_db::livetv::{
    LiveTvChannelRow, LiveTvDvrRecordingRow, LiveTvDvrRuleRow, LiveTvEpgChannelRow,
    LiveTvEpgProgrammeRow, LiveTvEpgSourceRow,
};
use serde_json::json;
use std::collections::HashSet;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

const EPG_CHANNEL: &str = "epg-rt-1";

/// An engine with one channel (`channel_id`) that takes its guide from [`EPG_CHANNEL`].
async fn engine_with_guide(dir: &std::path::Path, channel_id: &str) -> LiveTvEngine {
    let engine = test_engine(LiveTvModuleConfig::default(), dir);
    let now = Utc::now().to_rfc3339();
    let db = engine.db();
    db.upsert_livetv_epg_source(&LiveTvEpgSourceRow {
        id: "epgsrc-rt".into(),
        name: "Guide".into(),
        kind: "xmltv_file".into(),
        source_id: None,
        vault_secret_key: None,
        url_hint: None,
        priority: 1,
        refresh_interval_secs: 3600,
        retention_past_hours: 24,
        retention_future_hours: 48,
        ingest_matched_only: false,
        allow_private_ip: false,
        enabled: true,
        etag: None,
        last_modified: None,
        last_sync_at: None,
        last_channel_count: 0,
        last_programme_count: 0,
        last_error: None,
        created_at: now.clone(),
        updated_at: now.clone(),
    })
    .await
    .unwrap();
    db.upsert_livetv_epg_channels_batch(&[LiveTvEpgChannelRow {
        id: EPG_CHANNEL.into(),
        epg_source_id: "epgsrc-rt".into(),
        xmltv_id: "rt.1".into(),
        display_name: "News One".into(),
        normalized_name: "newsone".into(),
        icon_url_hint: None,
    }])
    .await
    .unwrap();
    db.upsert_livetv_channel(&LiveTvChannelRow {
        id: channel_id.into(),
        xc_stream_id: None,
        channel_number: Some(1.0),
        name: "News One".into(),
        slug: channel_id.into(),
        group_id: None,
        logo_url_hint: None,
        logo_cache_key: None,
        epg_channel_id: Some(EPG_CHANNEL.into()),
        epg_match_mode: "manual".into(),
        dummy_epg_block_mins: 60,
        timeshift_mins: 0,
        stream_profile_id: Some("direct".into()),
        is_hd: true,
        is_favorite: false,
        catchup_mode: None,
        catchup_days: 0,
        catchup_source_template: None,
        enabled: true,
        created_at: now.clone(),
        updated_at: now,
    })
    .await
    .unwrap();
    engine
}

async fn add_news_rule(engine: &LiveTvEngine) {
    let now = Utc::now().to_rfc3339();
    engine
        .db()
        .upsert_livetv_dvr_rule(&LiveTvDvrRuleRow {
            id: "rule-rt".into(),
            name: "Evening News".into(),
            enabled: true,
            channel_id: None,
            title_regex: "^Evening News$".into(),
            category_filter: None,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            target_kind: "tv".into(),
            keep_latest_n: 0,
            created_at: now.clone(),
            updated_at: now,
        })
        .await
        .unwrap();
}

/// Add one-hour "Evening News" guide rows at the given start times.
async fn add_news(engine: &LiveTvEngine, starts: &[i64]) {
    let rows: Vec<LiveTvEpgProgrammeRow> = starts
        .iter()
        .map(|&start_utc| LiveTvEpgProgrammeRow {
            id: 0,
            epg_channel_id: EPG_CHANNEL.into(),
            start_utc,
            stop_utc: start_utc + 3600,
            title: "Evening News".into(),
            subtitle: None,
            description: None,
            category: None,
            icon_url_hint: None,
            season_num: None,
            episode_num: None,
            catchup_id: None,
            flags: 0,
        })
        .collect();
    engine
        .db()
        .upsert_livetv_epg_programmes_chunked(&rows)
        .await
        .unwrap();
}

/// What a complete ingest does last: drop future rows that the new guide no longer has.
async fn keep_only(engine: &LiveTvEngine, starts: &[i64]) {
    let now = Utc::now().timestamp();
    engine
        .db()
        .delete_unseen_livetv_epg_programmes(
            EPG_CHANNEL,
            starts.iter().copied().collect::<HashSet<i64>>(),
            now,
            now + 7 * 86_400,
        )
        .await
        .unwrap();
}

/// `(id, start)` of every recording, earliest first.
async fn recordings(engine: &LiveTvEngine) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = engine
        .db()
        .list_all_livetv_dvr_recordings()
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.id, r.start_utc))
        .collect();
    out.sort_by_key(|(_, start)| *start);
    out
}

fn starts(recs: &[(String, i64)]) -> Vec<i64> {
    recs.iter().map(|(_, s)| *s).collect()
}

#[tokio::test]
async fn dvr_rule_follows_a_show_moved_earlier_and_stays_there() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-earlier").await;
    add_news_rule(&engine).await;
    let old = Utc::now().timestamp() + 7200;
    let new = old - 1800;

    add_news(&engine, &[old]).await;
    engine.evaluate_dvr_rules().await;
    let before = recordings(&engine).await;
    assert_eq!(starts(&before), [old]);

    // The old row is still there: every pass must settle on the new time.
    add_news(&engine, &[new]).await;
    for _ in 0..3 {
        engine.evaluate_dvr_rules().await;
        assert_eq!(recordings(&engine).await, [(before[0].0.clone(), new)]);
    }

    keep_only(&engine, &[new]).await;
    engine.evaluate_dvr_rules().await;
    assert_eq!(recordings(&engine).await, [(before[0].0.clone(), new)]);
}

#[tokio::test]
async fn dvr_rule_keeps_one_recording_per_episode_when_the_whole_evening_shifts() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-evening").await;
    add_news_rule(&engine).await;
    let first = Utc::now().timestamp() + 7200;
    let second = first + 3600;

    add_news(&engine, &[first, second]).await;
    engine.evaluate_dvr_rules().await;
    let mut before = recordings(&engine).await;
    assert_eq!(starts(&before), [first, second]);

    // 45 minutes later: the first new slot overlaps both old ones.
    for shift in [2700, -2700] {
        let (a, b) = (before[0].1 + shift, before[1].1 + shift);
        add_news(&engine, &[a, b]).await;
        for removed_old_rows in [false, true] {
            if removed_old_rows {
                keep_only(&engine, &[a, b]).await;
            }
            engine.evaluate_dvr_rules().await;
            let after = recordings(&engine).await;
            assert_eq!(starts(&after), [a, b], "shift {shift}");
            assert_eq!(after[0].0, before[0].0);
            assert_eq!(after[1].0, before[1].0);
        }
        before = recordings(&engine).await;
    }
}

#[tokio::test]
async fn dvr_rule_rematches_a_recording_whose_guide_row_was_deleted() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-detached").await;
    add_news_rule(&engine).await;
    let old = Utc::now().timestamp() + 7200;
    let new = old + 3 * 3600;
    let next_day = old + 86_400;

    add_news(&engine, &[old, next_day]).await;
    engine.evaluate_dvr_rules().await;
    let before = recordings(&engine).await;
    assert_eq!(starts(&before), [old, next_day]);

    // While the import runs, the guide has both times. That must not add a second recording.
    let import = engine
        .admission()
        .acquire_livetv_epg_import()
        .await
        .unwrap();
    add_news(&engine, &[new]).await;
    engine.evaluate_dvr_rules().await;
    assert_eq!(recordings(&engine).await, before);
    keep_only(&engine, &[new, next_day]).await;
    drop(import);

    for _ in 0..2 {
        engine.evaluate_dvr_rules().await;
        assert_eq!(
            recordings(&engine).await,
            [(before[0].0.clone(), new), before[1].clone()]
        );
    }
}

#[tokio::test]
async fn one_off_recording_follows_its_show_without_any_rule() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-oneoff").await;
    let old = Utc::now().timestamp() + 7200;
    let new = old + 3 * 3600;
    add_news(&engine, &[old, old + 86_400]).await;
    let programme = engine
        .db()
        .query_livetv_epg_guide(&[EPG_CHANNEL.into()], old, old + 60, 10)
        .await
        .unwrap()
        .remove(0);
    let one_off = engine
        .livetv_dvr_schedule_recording(json!({ "programme_id": programme.id }))
        .await
        .unwrap();
    let manual = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": "ch-rt-oneoff",
            "title": "Evening News",
            "start_utc": old - 7000,
            "stop_utc": old - 6000
        }))
        .await
        .unwrap();

    add_news(&engine, &[new]).await;
    keep_only(&engine, &[new, old + 86_400]).await;
    engine.evaluate_dvr_rules().await;
    // The hand-made recording has no programme and must keep the time the user gave it.
    assert_eq!(
        recordings(&engine).await,
        [
            (manual["id"].as_str().unwrap().to_string(), old - 7000),
            (one_off["id"].as_str().unwrap().to_string(), new),
        ]
    );
}

#[tokio::test]
async fn dvr_rule_leaves_the_times_of_a_hand_made_recording_alone() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-manual").await;
    add_news_rule(&engine).await;
    let start = Utc::now().timestamp() + 7200;
    let manual = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": "ch-rt-manual",
            "title": "Evening News",
            "start_utc": start - 900,
            "stop_utc": start + 5400
        }))
        .await
        .unwrap();
    add_news(&engine, &[start]).await;

    for _ in 0..2 {
        engine.evaluate_dvr_rules().await;
        // Same row, same times, and the programme counts as covered: no second recording.
        let rows = engine.db().list_all_livetv_dvr_recordings().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(serde_json::to_value(&rows[0]).unwrap(), manual);
    }
}

#[tokio::test]
async fn dvr_rule_does_not_repeat_recordings_hidden_by_the_display_cap() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-cap").await;
    add_news_rule(&engine).await;
    let start = Utc::now().timestamp() + 7200;
    add_news(&engine, &[start]).await;
    engine.evaluate_dvr_rules().await;
    let first = recordings(&engine).await;
    assert_eq!(first.len(), 1);

    let template = engine
        .db()
        .get_livetv_dvr_recording(&first[0].0)
        .await
        .unwrap()
        .unwrap();
    for i in 0..500 {
        engine
            .db()
            .upsert_livetv_dvr_recording(&LiveTvDvrRecordingRow {
                id: format!("dvr-rt-cap-{i}"),
                epg_programme_id: None,
                rule_id: None,
                title: format!("Other {i}"),
                kind: "manual".into(),
                start_utc: start + 86_400 + i,
                stop_utc: start + 90_000 + i,
                ..template.clone()
            })
            .await
            .unwrap();
    }
    engine.evaluate_dvr_rules().await;
    assert_eq!(recordings(&engine).await.len(), 501);
}

#[tokio::test]
async fn back_to_back_recording_gets_its_own_row_while_the_first_one_records() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-b2b").await;
    let start = Utc::now().timestamp() - 600;
    let schedule = |title: &str, start: i64| {
        json!({
            "channel_id": "ch-rt-b2b",
            "title": title,
            "start_utc": start,
            "stop_utc": start + 3600,
            "pre_pad_mins": 5,
            "post_pad_mins": 10
        })
    };
    let first = engine
        .schedule_dvr_recording_inner(schedule("Show A", start), false)
        .await
        .unwrap();
    let first_id = first["id"].as_str().unwrap().to_string();
    engine
        .db()
        .update_livetv_dvr_recording_progress(&first_id, "recording", None, None, 1, None)
        .await
        .unwrap();
    ACTIVE_DVR_STATE
        .lock()
        .unwrap()
        .jobs
        .insert(first_id.clone(), CancellationToken::new());
    let _job = ActiveDvrGuard(first_id.clone());

    let second = engine
        .schedule_dvr_recording_inner(schedule("Show B", start + 3600), false)
        .await
        .unwrap();
    assert_ne!(second["id"], first["id"]);
    assert_eq!(second["status"], "scheduled");
    assert_eq!(second["title"], "Show B");

    // The rule evaluator must not skip a programme for the first one's padding either.
    add_news_rule(&engine).await;
    add_news(&engine, &[start + 7200]).await;
    engine
        .db()
        .update_livetv_dvr_recording_progress(
            second["id"].as_str().unwrap(),
            "recording",
            None,
            None,
            1,
            None,
        )
        .await
        .unwrap();
    engine.evaluate_dvr_rules().await;
    assert_eq!(
        starts(&recordings(&engine).await),
        [start, start + 3600, start + 7200]
    );
}

#[tokio::test]
async fn dvr_library_target_other_is_saved_as_dvr() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-target").await;
    let start = Utc::now().timestamp() + 7200;
    for (i, (sent, stored)) in [
        ("other", "dvr"),
        ("dvr", "dvr"),
        ("Movie", "movie"),
        ("tv", "tv"),
        ("bogus", "tv"),
    ]
    .into_iter()
    .enumerate()
    {
        let rule = engine
            .livetv_dvr_upsert_rule(json!({
                "name": sent, "title_regex": "x", "target_kind": sent
            }))
            .await
            .unwrap();
        assert_eq!(rule["target_kind"], stored);
        let rec = engine
            .livetv_dvr_schedule_recording(json!({
                "channel_id": "ch-rt-target",
                "title": sent,
                "start_utc": start + i as i64 * 3600,
                "stop_utc": start + (i as i64 + 1) * 3600,
                "target_kind": sent
            }))
            .await
            .unwrap();
        assert_eq!(rec["target_kind"], stored);
    }
}

#[tokio::test]
async fn dvr_rule_records_each_placeholder_block_once() {
    let dir = tempdir().unwrap();
    let engine = engine_with_guide(dir.path(), "ch-rt-dummy").await;
    let mut channel = engine
        .db()
        .get_livetv_channel("ch-rt-dummy")
        .await
        .unwrap()
        .unwrap();
    channel.name = "Evening News".into();
    channel.epg_match_mode = "dummy".into();
    channel.dummy_epg_block_mins = 720;
    engine.db().upsert_livetv_channel(&channel).await.unwrap();
    add_news_rule(&engine).await;

    engine.evaluate_dvr_rules().await;
    let before = recordings(&engine).await;
    assert!(before.len() >= 4, "{before:?}");
    assert!(before.windows(2).all(|w| w[1].1 - w[0].1 == 43_200));

    // A cancelled block must stay cancelled, although all blocks share one programme id.
    engine
        .db()
        .update_livetv_dvr_recording_progress(&before[1].0, "cancelled", None, None, 0, None)
        .await
        .unwrap();
    for _ in 0..2 {
        engine.evaluate_dvr_rules().await;
        assert_eq!(recordings(&engine).await, before);
    }
}
