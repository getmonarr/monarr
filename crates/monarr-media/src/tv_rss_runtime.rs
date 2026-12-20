#[cfg(feature = "tv")]
use chrono::Utc;
use monarr_core::config::MediaConfig;
use monarr_core::MediaKind;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
#[cfg(any(feature = "tv", feature = "movies"))]
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;
#[cfg(any(feature = "tv", feature = "movies"))]
use tracing::{debug, info};

use crate::MediaManager;

#[cfg(any(feature = "tv", feature = "movies"))]
fn rss_interval(cfg: &MediaConfig) -> Duration {
    Duration::from_secs(cfg.rss_sync_interval_secs.max(60))
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn tv_metadata_interval(cfg: &MediaConfig) -> Duration {
    Duration::from_secs(cfg.tv_metadata_refresh_interval_secs.max(3600))
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn movie_metadata_interval(cfg: &MediaConfig) -> Duration {
    Duration::from_secs(cfg.movie_metadata_refresh_interval_secs.max(3600))
}

fn catalog_automation_enabled(cfg: &MediaConfig, kind: MediaKind) -> bool {
    let domain = cfg.domain_automation(kind);
    domain.enabled
        && domain
            .canary_item_ids
            .iter()
            .any(|id| !id.trim().is_empty())
}

pub(crate) fn catalog_search_interval(cfg: &MediaConfig, kind: MediaKind) -> Duration {
    Duration::from_secs(
        cfg.domain_automation(kind)
            .metadata_refresh_interval_secs
            .max(60),
    )
}

fn sanitize_error_without_raw_paths(raw: &str) -> String {
    let redacted_urls = monarr_core::redact_embedded_urls(raw);
    let mut out = String::with_capacity(redacted_urls.len());
    for segment in redacted_urls.split_inclusive(char::is_whitespace) {
        let trimmed_ws = segment.trim_end_matches(char::is_whitespace);
        let ws = &segment[trimmed_ws.len()..];
        let (prefix, rest) = match trimmed_ws.find('=') {
            Some(idx) if !trimmed_ws[..idx].contains('/') && !trimmed_ws[..idx].contains('\\') => {
                (&trimmed_ws[..=idx], &trimmed_ws[idx + 1..])
            }
            _ => ("", trimmed_ws),
        };
        let inner = rest.trim_matches(|c: char| {
            matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':')
        });
        let is_path = inner.starts_with('/')
            || inner.starts_with("~/")
            || inner.starts_with("\\\\")
            || (inner.len() >= 3
                && inner.as_bytes()[0].is_ascii_alphabetic()
                && inner.as_bytes()[1] == b':'
                && (inner.as_bytes()[2] == b'\\' || inner.as_bytes()[2] == b'/'));
        if is_path {
            out.push_str(prefix);
            out.push_str("<path>");
        } else {
            out.push_str(trimmed_ws);
        }
        out.push_str(ws);
    }
    out
}

async fn sleep_while_enabled<E, I>(
    mgr: &MediaManager,
    cancel: &CancellationToken,
    cfg_rx: &mut watch::Receiver<u64>,
    is_enabled: E,
    interval_for: I,
    delay: Duration,
) -> bool
where
    E: Fn(&MediaConfig) -> bool,
    I: Fn(&MediaConfig) -> Duration,
{
    let _ = cfg_rx.borrow_and_update();
    if cancel.is_cancelled() || !is_enabled(&mgr.media_cfg()) {
        return false;
    }
    let start = tokio::time::Instant::now();
    let mut deadline = start + delay;
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return false,
            _ = &mut sleep => return is_enabled(&mgr.media_cfg()),
            res = cfg_rx.changed() => {
                if res.is_err() {
                    return false;
                }
                let cfg = mgr.media_cfg();
                if !is_enabled(&cfg) {
                    return false;
                }
                let capped = start + interval_for(&cfg);
                if capped < deadline {
                    deadline = capped;
                    sleep.as_mut().reset(deadline);
                }
            }
        }
    }
}

/// Drive a domain automation loop that stays dormant without DB or network
/// polling while `is_enabled(&mgr.media_cfg())` is false and wakes immediately
/// when `MediaManager::update_media_config` publishes a runtime config change.
pub(crate) async fn run_automation_loop<E, I, F, Fut>(
    mgr: Arc<MediaManager>,
    cancel: CancellationToken,
    is_enabled: E,
    interval_for: I,
    mut run_cycle: F,
) where
    E: Fn(&MediaConfig) -> bool + Copy,
    I: Fn(&MediaConfig) -> Duration + Copy,
    F: FnMut(Arc<MediaManager>) -> Fut,
    Fut: Future<Output = Duration>,
{
    let mut cfg_rx = mgr.subscribe_media_cfg();
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let _ = cfg_rx.borrow_and_update();
        let cfg = mgr.media_cfg();
        if !is_enabled(&cfg) {
            tokio::select! {
                _ = cancel.cancelled() => return,
                res = cfg_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
            }
            continue;
        }

        let initial_delay = interval_for(&cfg);
        if !sleep_while_enabled(
            &mgr,
            &cancel,
            &mut cfg_rx,
            is_enabled,
            interval_for,
            initial_delay,
        )
        .await
        {
            continue;
        }

        loop {
            if cancel.is_cancelled() || !is_enabled(&mgr.media_cfg()) {
                break;
            }
            let next_delay = run_cycle(Arc::clone(&mgr)).await;
            if !sleep_while_enabled(
                &mgr,
                &cancel,
                &mut cfg_rx,
                is_enabled,
                interval_for,
                next_delay,
            )
            .await
            {
                break;
            }
        }
    }
}

#[cfg(any(feature = "tv", feature = "movies"))]
pub(crate) fn spawn_tv_automation_loops(
    mgr: &Arc<MediaManager>,
    cancel: &CancellationToken,
    handles: &mut Vec<JoinHandle<()>>,
) {
    let mgr_rss = Arc::clone(mgr);
    let cancel_rss = cancel.clone();
    handles.push(tokio::spawn(run_automation_loop(
        mgr_rss,
        cancel_rss,
        |cfg| cfg.tv_automation_enabled,
        rss_interval,
        |mgr| async move {
            match mgr.run_tv_rss_sync_cycle(None).await {
                Ok(rep) => {
                    info!(
                        dry_run = rep.dry_run,
                        rss_candidates = rep.rss_candidates,
                        would_grab = rep.would_grab.len(),
                        grabbed = rep.grabbed.len(),
                        "periodic TV RSS sync completed"
                    );
                }
                Err(err) => {
                    warn!(
                        error = %sanitize_error_without_raw_paths(&err.to_string()),
                        "periodic TV RSS sync failed"
                    );
                }
            }
            let rss_cfg_snap = mgr.media_cfg();
            #[cfg(feature = "tv")]
            let (sleep_dur, in_hot, active_shows) = {
                let tv_items = mgr
                    .db
                    .list_catalog_items(Some(MediaKind::Tv))
                    .await
                    .unwrap_or_default();
                crate::release_metrics::next_adaptive_rss_delay(
                    &mgr.db,
                    &tv_items,
                    &rss_cfg_snap,
                    Utc::now(),
                )
                .await
            };
            #[cfg(not(feature = "tv"))]
            let (sleep_dur, in_hot, active_shows) =
                (rss_interval(&rss_cfg_snap), false, Vec::<String>::new());
            debug!(
                next_poll_secs = sleep_dur.as_secs(),
                in_hot_window = in_hot,
                active_shows = ?active_shows,
                "scheduled next TV RSS poll"
            );
            sleep_dur
        },
    )));

    let mgr_meta = Arc::clone(mgr);
    let cancel_meta = cancel.clone();
    handles.push(tokio::spawn(run_automation_loop(
        mgr_meta,
        cancel_meta,
        |cfg| cfg.tv_automation_enabled,
        tv_metadata_interval,
        |mgr| async move {
            if let Err(err) = mgr.refresh_tv_series_metadata(None).await {
                warn!(
                    error = %sanitize_error_without_raw_paths(&err.to_string()),
                    "periodic TV metadata refresh failed"
                );
            }
            tv_metadata_interval(&mgr.media_cfg())
        },
    )));
}

#[cfg(any(feature = "tv", feature = "movies"))]
pub(crate) fn spawn_movie_automation_loops(
    mgr: &Arc<MediaManager>,
    cancel: &CancellationToken,
    handles: &mut Vec<JoinHandle<()>>,
) {
    #[cfg(feature = "movies")]
    {
        let mgr = Arc::clone(mgr);
        let stop = cancel.clone();
        handles.push(tokio::spawn(async move {
            // Match the TV backlog cadence, independently of RSS and config refreshes.
            let mut ticker = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(120),
                Duration::from_secs(15 * 60),
            );
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = ticker.tick() => {
                        if let Err(err) = mgr.run_movie_backlog_cycle(&stop).await {
                            warn!(error = %sanitize_error_without_raw_paths(&err.to_string()),
                                "periodic movie backlog search failed");
                        }
                    }
                }
            }
        }));
    }

    let mgr_rss = Arc::clone(mgr);
    let cancel_rss = cancel.clone();
    handles.push(tokio::spawn(run_automation_loop(
        mgr_rss,
        cancel_rss,
        |cfg| cfg.movie_automation_enabled,
        rss_interval,
        |mgr| async move {
            match mgr.run_movie_rss_sync_cycle(None).await {
                Ok(rep) => {
                    info!(
                        dry_run = rep.dry_run,
                        rss_candidates = rep.rss_candidates,
                        would_grab = rep.would_grab.len(),
                        grabbed = rep.grabbed.len(),
                        "periodic Movie RSS sync completed"
                    );
                }
                Err(err) => {
                    warn!(
                        error = %sanitize_error_without_raw_paths(&err.to_string()),
                        "periodic Movie RSS sync failed"
                    );
                }
            }
            rss_interval(&mgr.media_cfg())
        },
    )));

    let mgr_meta = Arc::clone(mgr);
    let cancel_meta = cancel.clone();
    handles.push(tokio::spawn(run_automation_loop(
        mgr_meta,
        cancel_meta,
        |cfg| cfg.movie_automation_enabled,
        movie_metadata_interval,
        |mgr| async move {
            if let Err(err) = mgr.refresh_movie_metadata(None).await {
                warn!(
                    error = %sanitize_error_without_raw_paths(&err.to_string()),
                    "periodic Movie metadata refresh failed"
                );
            }
            movie_metadata_interval(&mgr.media_cfg())
        },
    )));
}

pub(crate) async fn run_catalog_automation_loop(
    mgr: Arc<MediaManager>,
    cancel: CancellationToken,
    kind: MediaKind,
) {
    let cycle_cancel = cancel.clone();
    run_automation_loop(
        mgr,
        cancel,
        move |cfg| catalog_automation_enabled(cfg, kind),
        move |cfg| catalog_search_interval(cfg, kind),
        move |mgr| {
            let cancel = cycle_cancel.clone();
            async move {
                if let Err(err) = mgr.run_catalog_missing_cycle(kind, &cancel).await {
                    let sanitized = sanitize_error_without_raw_paths(&err.to_string());
                    warn!(
                        kind = kind.as_str(),
                        error = %sanitized,
                        "periodic catalog missing-item cycle failed"
                    );
                }
                catalog_search_interval(&mgr.media_cfg(), kind)
            }
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::config::ExternalClientsConfig;
    use monarr_core::{EventBus, ImportMode, Module};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    fn test_manager(cfg: MediaConfig) -> Arc<MediaManager> {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        Arc::new(MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        ))
    }

    #[tokio::test]
    async fn tv_automation_scheduler_hot_enables_disables_and_cancels() {
        let mgr = test_manager(MediaConfig {
            tv_automation_enabled: false,
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let cycles = Arc::new(AtomicUsize::new(0));
        let cycle_notify = Arc::new(Notify::new());

        let handle = {
            let mgr = Arc::clone(&mgr);
            let cancel = cancel.clone();
            let cycles = Arc::clone(&cycles);
            let cycle_notify = Arc::clone(&cycle_notify);
            tokio::spawn(run_automation_loop(
                mgr,
                cancel,
                |cfg| cfg.tv_automation_enabled,
                |_| Duration::from_millis(15),
                move |_mgr| {
                    let cycles = Arc::clone(&cycles);
                    let cycle_notify = Arc::clone(&cycle_notify);
                    async move {
                        cycles.fetch_add(1, Ordering::SeqCst);
                        cycle_notify.notify_waiters();
                        Duration::from_millis(15)
                    }
                },
            ))
        };

        // Remains dormant while disabled.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), 0);

        // Hot-enable at runtime wakes the loop and starts executing cycles.
        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: true,
            tv_automation_dry_run: true,
            ..Default::default()
        });
        tokio::time::timeout(Duration::from_secs(1), cycle_notify.notified())
            .await
            .expect("TV automation loop should wake and run after hot-enable");
        assert!(cycles.load(Ordering::SeqCst) >= 1);

        // Hot-disable stops further cycles without polling.
        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: false,
            ..Default::default()
        });
        tokio::task::yield_now().await;
        let count_after_disable = cycles.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), count_after_disable);

        // Re-enable resumes cycles, then cancellation exits cleanly.
        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: true,
            ..Default::default()
        });
        tokio::time::timeout(Duration::from_secs(1), cycle_notify.notified())
            .await
            .expect("TV automation loop should resume after re-enable");
        assert!(cycles.load(Ordering::SeqCst) > count_after_disable);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("TV automation loop should exit on cancel")
            .expect("TV automation loop task panicked");
    }

    #[tokio::test]
    async fn tv_automation_scheduler_shortens_wait_on_interval_shrink() {
        let mgr = test_manager(MediaConfig {
            tv_automation_enabled: true,
            rss_sync_interval_secs: 3600,
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let cycles = Arc::new(AtomicUsize::new(0));
        let cycle_notify = Arc::new(Notify::new());

        let handle = {
            let mgr = Arc::clone(&mgr);
            let cancel = cancel.clone();
            let cycles = Arc::clone(&cycles);
            let cycle_notify = Arc::clone(&cycle_notify);
            tokio::spawn(run_automation_loop(
                mgr,
                cancel,
                |cfg| cfg.tv_automation_enabled,
                |cfg| {
                    if cfg.rss_sync_interval_secs >= 3600 {
                        Duration::from_secs(3600)
                    } else {
                        Duration::from_millis(15)
                    }
                },
                move |_mgr| {
                    let cycles = Arc::clone(&cycles);
                    let cycle_notify = Arc::clone(&cycle_notify);
                    async move {
                        cycles.fetch_add(1, Ordering::SeqCst);
                        cycle_notify.notify_waiters();
                        Duration::from_secs(3600)
                    }
                },
            ))
        };

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), 0);

        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: true,
            rss_sync_interval_secs: 60,
            ..Default::default()
        });
        tokio::time::timeout(Duration::from_secs(1), cycle_notify.notified())
            .await
            .expect("shrinking interval at runtime should wake sleep promptly");
        assert!(cycles.load(Ordering::SeqCst) >= 1);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("scheduler should exit on cancel")
            .expect("scheduler task panicked");
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn tv_media_module_hot_enable_disable_and_cancel_lifecycle() {
        let mgr = test_manager(MediaConfig {
            tv_automation_enabled: false,
            ..Default::default()
        });
        let module = crate::TvMediaModule::new(Arc::clone(&mgr));
        let cancel = CancellationToken::new();

        let handle = {
            let cancel = cancel.clone();
            tokio::spawn(async move { module.run(cancel).await })
        };

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(mgr.is_kind_active(MediaKind::Tv));
        assert!(!mgr.is_kind_active(MediaKind::Movie));

        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: true,
            tv_automation_dry_run: true,
            tv_canary_item_ids: vec!["sonarr:1".to_string()],
            ..Default::default()
        });
        assert!(mgr.media_cfg().tv_automation_enabled);
        assert!(mgr.media_cfg().tv_automation_dry_run);

        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: false,
            ..Default::default()
        });
        assert!(!mgr.media_cfg().tv_automation_enabled);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("TvMediaModule::run should exit promptly on cancel")
            .expect("TvMediaModule::run task panicked")
            .expect("TvMediaModule::run returned error");
        assert!(!mgr.is_kind_active(MediaKind::Tv));
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_automation_scheduler_hot_enables_disables_and_cancels() {
        let mgr = test_manager(MediaConfig {
            movie_automation_enabled: false,
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let cycles = Arc::new(AtomicUsize::new(0));
        let cycle_notify = Arc::new(Notify::new());

        let handle = {
            let mgr = Arc::clone(&mgr);
            let cancel = cancel.clone();
            let cycles = Arc::clone(&cycles);
            let cycle_notify = Arc::clone(&cycle_notify);
            tokio::spawn(run_automation_loop(
                mgr,
                cancel,
                |cfg| cfg.movie_automation_enabled,
                |_| Duration::from_millis(15),
                move |_mgr| {
                    let cycles = Arc::clone(&cycles);
                    let cycle_notify = Arc::clone(&cycle_notify);
                    async move {
                        cycles.fetch_add(1, Ordering::SeqCst);
                        cycle_notify.notify_waiters();
                        Duration::from_millis(15)
                    }
                },
            ))
        };

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), 0);

        mgr.update_media_config(MediaConfig {
            movie_automation_enabled: true,
            movie_automation_dry_run: true,
            ..Default::default()
        });
        tokio::time::timeout(Duration::from_secs(1), cycle_notify.notified())
            .await
            .expect("Movie automation loop should wake after hot-enable");
        assert!(cycles.load(Ordering::SeqCst) >= 1);

        mgr.update_media_config(MediaConfig {
            movie_automation_enabled: false,
            ..Default::default()
        });
        tokio::task::yield_now().await;
        let count_after_disable = cycles.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), count_after_disable);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("Movie automation loop should exit on cancel")
            .expect("Movie automation loop task panicked");
    }

    #[test]
    fn music_search_interval_clamps_to_at_least_60s() {
        assert_eq!(
            catalog_search_interval(
                &MediaConfig {
                    music_search_interval_secs: 0,
                    ..Default::default()
                },
                MediaKind::Music,
            ),
            Duration::from_secs(60)
        );
        assert_eq!(
            catalog_search_interval(
                &MediaConfig {
                    music_search_interval_secs: 15,
                    ..Default::default()
                },
                MediaKind::Music,
            ),
            Duration::from_secs(60)
        );
        assert_eq!(
            catalog_search_interval(
                &MediaConfig {
                    music_search_interval_secs: 3600,
                    ..Default::default()
                },
                MediaKind::Music,
            ),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn sanitize_error_without_raw_paths_redacts_unix_and_windows_paths() {
        let unix = sanitize_error_without_raw_paths(
            "storage error: '/mnt/Music/Artist/01.flac' failed at path=/var/lib/monarr",
        );
        assert!(!unix.contains("/mnt/Music"));
        assert!(!unix.contains("/var/lib/monarr"));
        assert!(unix.contains("<path>"));

        let win = sanitize_error_without_raw_paths(r"io error: C:\Music\Album failed");
        assert!(!win.contains(r"C:\Music"));
        assert!(win.contains("<path>"));

        let plain = sanitize_error_without_raw_paths("database error: connection busy");
        assert_eq!(plain, "database error: connection busy");
    }

    #[tokio::test]
    async fn music_automation_scheduler_hot_enables_disables_and_cancels() {
        let mgr = test_manager(MediaConfig {
            music_automation_enabled: false,
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let cycles = Arc::new(AtomicUsize::new(0));
        let cycle_notify = Arc::new(Notify::new());

        let handle = {
            let mgr = Arc::clone(&mgr);
            let cancel = cancel.clone();
            let cycles = Arc::clone(&cycles);
            let cycle_notify = Arc::clone(&cycle_notify);
            tokio::spawn(run_automation_loop(
                mgr,
                cancel,
                |cfg| cfg.music_automation_enabled,
                |_| Duration::from_millis(15),
                move |_mgr| {
                    let cycles = Arc::clone(&cycles);
                    let cycle_notify = Arc::clone(&cycle_notify);
                    async move {
                        cycles.fetch_add(1, Ordering::SeqCst);
                        cycle_notify.notify_waiters();
                        Duration::from_millis(15)
                    }
                },
            ))
        };

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), 0);

        mgr.update_media_config(MediaConfig {
            music_automation_enabled: true,
            music_automation_dry_run: true,
            ..Default::default()
        });
        tokio::time::timeout(Duration::from_secs(1), cycle_notify.notified())
            .await
            .expect("Music automation loop should wake after hot-enable");
        assert!(cycles.load(Ordering::SeqCst) >= 1);

        mgr.update_media_config(MediaConfig {
            music_automation_enabled: false,
            ..Default::default()
        });
        tokio::task::yield_now().await;
        let count_after_disable = cycles.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(cycles.load(Ordering::SeqCst), count_after_disable);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("Music automation loop should exit on cancel")
            .expect("Music automation loop task panicked");
    }

    #[test]
    fn catalog_search_interval_clamps_to_at_least_60s() {
        let mut cfg = MediaConfig {
            music_search_interval_secs: 0,
            ..Default::default()
        };
        cfg.reader_automation.book.search_interval_secs = 15;
        cfg.reader_automation.audiobook.search_interval_secs = 60;
        cfg.reader_automation.comic.search_interval_secs = 5;
        cfg.reader_automation.manga.search_interval_secs = 1800;

        assert_eq!(
            catalog_search_interval(&cfg, MediaKind::Music),
            Duration::from_secs(60)
        );
        assert_eq!(
            catalog_search_interval(&cfg, MediaKind::Book),
            Duration::from_secs(60)
        );
        assert_eq!(
            catalog_search_interval(&cfg, MediaKind::Audiobook),
            Duration::from_secs(60)
        );
        assert_eq!(
            catalog_search_interval(&cfg, MediaKind::Comic),
            Duration::from_secs(60)
        );
        assert_eq!(
            catalog_search_interval(&cfg, MediaKind::Manga),
            Duration::from_secs(1800)
        );
    }

    #[test]
    fn catalog_automation_enabled_requires_enabled_and_non_blank_canary() {
        let mut cfg = MediaConfig {
            music_automation_enabled: true,
            ..Default::default()
        };
        assert!(!catalog_automation_enabled(&cfg, MediaKind::Music));

        cfg.music_canary_item_ids = vec!["  ".to_string()];
        assert!(!catalog_automation_enabled(&cfg, MediaKind::Music));

        cfg.music_canary_item_ids = vec!["artist-1".to_string()];
        assert!(catalog_automation_enabled(&cfg, MediaKind::Music));

        cfg.reader_automation.book.enabled = true;
        assert!(!catalog_automation_enabled(&cfg, MediaKind::Book));

        cfg.reader_automation.book.canary_item_ids = vec!["   ".to_string()];
        assert!(!catalog_automation_enabled(&cfg, MediaKind::Book));

        cfg.reader_automation.book.canary_item_ids = vec!["book-1".to_string()];
        assert!(catalog_automation_enabled(&cfg, MediaKind::Book));
        assert!(!catalog_automation_enabled(&cfg, MediaKind::Audiobook));
    }

    #[tokio::test]
    async fn reader_automation_scheduler_runs_enabled_kind_with_sibling_disabled_hot_reconfigures_and_cancels(
    ) {
        let mut initial_cfg = MediaConfig::default();
        initial_cfg.reader_automation.book.enabled = true;
        // Missing canary keeps book dormant without extra clock loops.
        initial_cfg.reader_automation.book.canary_item_ids.clear();
        initial_cfg.reader_automation.audiobook.enabled = false;

        let mgr = test_manager(initial_cfg);
        let cancel = CancellationToken::new();
        let book_cycles = Arc::new(AtomicUsize::new(0));
        let audiobook_cycles = Arc::new(AtomicUsize::new(0));
        let book_notify = Arc::new(Notify::new());
        let audiobook_notify = Arc::new(Notify::new());

        let handle = {
            let mgr = Arc::clone(&mgr);
            let cancel = cancel.clone();
            let book_cycles = Arc::clone(&book_cycles);
            let audiobook_cycles = Arc::clone(&audiobook_cycles);
            let book_notify = Arc::clone(&book_notify);
            let audiobook_notify = Arc::clone(&audiobook_notify);
            tokio::spawn(async move {
                let ((), ()) = tokio::join!(
                    run_automation_loop(
                        Arc::clone(&mgr),
                        cancel.clone(),
                        move |cfg| catalog_automation_enabled(cfg, MediaKind::Book),
                        |_| Duration::from_millis(15),
                        move |_mgr| {
                            let cycles = Arc::clone(&book_cycles);
                            let notify = Arc::clone(&book_notify);
                            async move {
                                cycles.fetch_add(1, Ordering::SeqCst);
                                notify.notify_waiters();
                                Duration::from_millis(15)
                            }
                        },
                    ),
                    run_automation_loop(
                        mgr,
                        cancel,
                        move |cfg| catalog_automation_enabled(cfg, MediaKind::Audiobook),
                        |_| Duration::from_millis(15),
                        move |_mgr| {
                            let cycles = Arc::clone(&audiobook_cycles);
                            let notify = Arc::clone(&audiobook_notify);
                            async move {
                                cycles.fetch_add(1, Ordering::SeqCst);
                                notify.notify_waiters();
                                Duration::from_millis(15)
                            }
                        },
                    ),
                );
            })
        };

        // Both remain dormant without canary / while disabled.
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(book_cycles.load(Ordering::SeqCst), 0);
        assert_eq!(audiobook_cycles.load(Ordering::SeqCst), 0);

        // Enable book with canary while sibling audiobook stays disabled.
        let mut book_only_cfg = MediaConfig::default();
        book_only_cfg.reader_automation.book.enabled = true;
        book_only_cfg.reader_automation.book.canary_item_ids = vec!["book-1".to_string()];
        book_only_cfg.reader_automation.audiobook.enabled = false;
        mgr.update_media_config(book_only_cfg);

        tokio::time::timeout(Duration::from_secs(1), book_notify.notified())
            .await
            .expect("Book automation loop should wake and run after hot-enable with canary");
        assert!(book_cycles.load(Ordering::SeqCst) >= 1);
        assert_eq!(audiobook_cycles.load(Ordering::SeqCst), 0);

        // Disable book, enable audiobook with canary.
        let mut audiobook_only_cfg = MediaConfig::default();
        audiobook_only_cfg.reader_automation.book.enabled = false;
        audiobook_only_cfg.reader_automation.audiobook.enabled = true;
        audiobook_only_cfg
            .reader_automation
            .audiobook
            .canary_item_ids = vec!["audiobook-1".to_string()];
        mgr.update_media_config(audiobook_only_cfg);

        tokio::task::yield_now().await;
        let book_after_disable = book_cycles.load(Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(1), audiobook_notify.notified())
            .await
            .expect("Audiobook automation loop should wake after hot-enable with canary");
        assert!(audiobook_cycles.load(Ordering::SeqCst) >= 1);
        assert_eq!(book_cycles.load(Ordering::SeqCst), book_after_disable);

        // Removing canary stops audiobook without disabling flag.
        let mut no_canary_cfg = MediaConfig::default();
        no_canary_cfg.reader_automation.audiobook.enabled = true;
        no_canary_cfg
            .reader_automation
            .audiobook
            .canary_item_ids
            .clear();
        mgr.update_media_config(no_canary_cfg);

        tokio::task::yield_now().await;
        let audiobook_after_canary_clear = audiobook_cycles.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            audiobook_cycles.load(Ordering::SeqCst),
            audiobook_after_canary_clear
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("Reader automation loops should exit on cancel")
            .expect("Reader automation loops task panicked");
    }
}
