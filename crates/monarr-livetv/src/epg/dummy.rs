use monarr_db::livetv::{LiveTvChannelRow, LiveTvEpgProgrammeRow};

/// Apply per-channel `timeshift_mins` purely in UTC arithmetic at read/export time.
pub fn apply_timeshift_utc(ts_utc: i64, timeshift_mins: i64) -> i64 {
    ts_utc.saturating_add(timeshift_mins.saturating_mul(60))
}

/// Shift a programme row's start/stop timestamps by `timeshift_mins` (UTC arithmetic).
pub fn shift_programme(
    mut prog: LiveTvEpgProgrammeRow,
    timeshift_mins: i64,
) -> LiveTvEpgProgrammeRow {
    if timeshift_mins != 0 {
        prog.start_utc = apply_timeshift_utc(prog.start_utc, timeshift_mins);
        prog.stop_utc = apply_timeshift_utc(prog.stop_utc, timeshift_mins);
    }
    prog
}

/// Generate synthetic on-the-fly Dummy EPG blocks (`zero DB rows`) covering
/// `[window_start_utc, window_end_utc]` aligned to `channel.dummy_epg_block_mins`.
pub fn generate_dummy_programmes(
    channel: &LiveTvChannelRow,
    window_start_utc: i64,
    window_end_utc: i64,
) -> Vec<LiveTvEpgProgrammeRow> {
    if window_end_utc <= window_start_utc {
        return Vec::new();
    }
    let block_mins = channel.dummy_epg_block_mins.clamp(15, 1440);
    let block_secs = block_mins * 60;
    let first_start = (window_start_utc / block_secs) * block_secs;
    let mut cur = first_start;
    let mut out = Vec::new();
    let epg_chan_id = channel
        .epg_channel_id
        .clone()
        .unwrap_or_else(|| format!("dummy:{}", channel.id));

    // Bound maximum generated blocks per call to 128 (~3 weeks at 4h blocks).
    while cur < window_end_utc && out.len() < 128 {
        let stop = cur.saturating_add(block_secs);
        if stop > window_start_utc {
            out.push(LiveTvEpgProgrammeRow {
                id: 0,
                epg_channel_id: epg_chan_id.clone(),
                start_utc: cur,
                stop_utc: stop,
                title: channel.name.clone(),
                subtitle: None,
                description: Some(format!("Live broadcast on {}", channel.name)),
                category: Some("Live".into()),
                icon_url_hint: channel.logo_url_hint.clone(),
                season_num: None,
                episode_num: None,
                catchup_id: None,
                flags: 0,
            });
        }
        cur = stop;
    }

    out
}
