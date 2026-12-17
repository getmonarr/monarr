use async_trait::async_trait;
use monarr_core::{MediaKind, Module, ModuleId, MonarrError, Result};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio_util::sync::CancellationToken;

use crate::MediaManager;

/// Adapts a standalone catalog `Module` (`MediaMusic`, `MediaBooks`, `MediaIllustrated`)
/// to `MediaManager`'s refcounted shared runtime without duplicating event loops.
pub struct CatalogMediaModule {
    manager: Arc<MediaManager>,
    inner: Arc<dyn Module>,
}

impl CatalogMediaModule {
    /// Wrap `inner` with shared runtime acquisition/release on `manager`.
    pub fn new(manager: Arc<MediaManager>, inner: Arc<dyn Module>) -> Self {
        Self { manager, inner }
    }
}

fn catalog_kinds_for_module(id: ModuleId) -> Result<&'static [MediaKind]> {
    match id {
        ModuleId::MediaMusic => Ok(&[MediaKind::Music]),
        ModuleId::MediaBooks => Ok(&[MediaKind::Book, MediaKind::Audiobook]),
        ModuleId::MediaIllustrated => Ok(&[MediaKind::Comic, MediaKind::Manga]),
        other => Err(MonarrError::Config(format!(
            "unsupported catalog media module '{}'",
            other.as_str()
        ))),
    }
}

struct SharedRuntimeGuard {
    manager: Arc<MediaManager>,
    acquired: Vec<MediaKind>,
    armed: bool,
}

impl SharedRuntimeGuard {
    fn new(manager: Arc<MediaManager>, capacity: usize) -> Self {
        Self {
            manager,
            acquired: Vec::with_capacity(capacity),
            armed: true,
        }
    }

    fn push(&mut self, kind: MediaKind) {
        self.acquired.push(kind);
    }

    fn take_for_release(&mut self) -> Vec<MediaKind> {
        self.armed = false;
        std::mem::take(&mut self.acquired)
    }
}

impl Drop for SharedRuntimeGuard {
    fn drop(&mut self) {
        if !self.armed || self.acquired.is_empty() {
            return;
        }
        let kinds = std::mem::take(&mut self.acquired);
        let manager = Arc::clone(&self.manager);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                for kind in kinds.into_iter().rev() {
                    manager.release_shared_runtime(kind).await;
                }
            });
        } else if let Ok(mut rt) = manager.shared_runtime.try_lock() {
            let mut active = manager
                .active_kinds
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for kind in &kinds {
                rt.active_domains.remove(kind);
                active.remove(kind);
            }
            if rt.active_domains.is_empty() {
                if let Some(cancel) = rt.shared_cancel.take() {
                    cancel.cancel();
                }
            }
        }
    }
}

struct CatchUnwind<F>(F);

impl<F: Future + Unpin> Future for CatchUnwind<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Pin::new(&mut self.0).poll(cx)
        })) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(val)) => Poll::Ready(Ok(val)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

async fn run_module_automation_loops(
    manager: Arc<MediaManager>,
    cancel: CancellationToken,
    kinds: &[MediaKind],
) {
    match kinds {
        [] => {}
        [kind] => {
            crate::tv_rss_runtime::run_catalog_automation_loop(manager, cancel, *kind).await;
        }
        [first, second] => {
            let ((), ()) = tokio::join!(
                crate::tv_rss_runtime::run_catalog_automation_loop(
                    Arc::clone(&manager),
                    cancel.clone(),
                    *first,
                ),
                crate::tv_rss_runtime::run_catalog_automation_loop(manager, cancel, *second),
            );
        }
        _ => {
            for &kind in kinds {
                crate::tv_rss_runtime::run_catalog_automation_loop(
                    Arc::clone(&manager),
                    cancel.clone(),
                    kind,
                )
                .await;
            }
        }
    }
}

#[async_trait]
impl Module for CatalogMediaModule {
    fn id(&self) -> ModuleId {
        self.inner.id()
    }

    fn display_name(&self) -> &'static str {
        self.inner.display_name()
    }

    fn description(&self) -> &'static str {
        self.inner.description()
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let kinds = catalog_kinds_for_module(self.inner.id())?;
        let mut guard = SharedRuntimeGuard::new(Arc::clone(&self.manager), kinds.len());
        for &kind in kinds {
            self.manager.acquire_shared_runtime(kind).await;
            guard.push(kind);
        }

        let loop_cancel = cancel.child_token();
        let inner_fut = CatchUnwind(self.inner.run(cancel));
        let automation_fut = CatchUnwind(Box::pin(run_module_automation_loops(
            Arc::clone(&self.manager),
            loop_cancel.clone(),
            kinds,
        )));
        tokio::pin!(inner_fut);
        tokio::pin!(automation_fut);
        let outcome = tokio::select! {
            res = &mut inner_fut => {
                loop_cancel.cancel();
                res
            }
            res = &mut automation_fut => match res {
                Ok(()) => inner_fut.await,
                Err(payload) => Err(payload),
            }
        };

        let acquired = guard.take_for_release();
        for kind in acquired.into_iter().rev() {
            self.manager.release_shared_runtime(kind).await;
        }

        match outcome {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    async fn health_check(&self) -> Result<String> {
        self.inner.health_check().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, MediaConfig};
    use monarr_core::{EventBus, ImportMode};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::collections::HashSet;
    use tokio::sync::Notify;

    struct FakeModule {
        id: ModuleId,
        display: &'static str,
        description: &'static str,
        health: &'static str,
        started: Arc<Notify>,
        fail_with: Option<String>,
        should_panic: bool,
    }

    impl FakeModule {
        fn ok(id: ModuleId, display: &'static str, description: &'static str) -> Self {
            Self {
                id,
                display,
                description,
                health: "healthy",
                started: Arc::new(Notify::new()),
                fail_with: None,
                should_panic: false,
            }
        }
    }

    #[async_trait]
    impl Module for FakeModule {
        fn id(&self) -> ModuleId {
            self.id
        }

        fn display_name(&self) -> &'static str {
            self.display
        }

        fn description(&self) -> &'static str {
            self.description
        }

        async fn run(&self, cancel: CancellationToken) -> Result<()> {
            self.started.notify_one();
            if self.should_panic {
                panic!("fake module panic");
            }
            if let Some(ref msg) = self.fail_with {
                return Err(MonarrError::Internal(msg.clone()));
            }
            cancel.cancelled().await;
            Ok(())
        }

        async fn health_check(&self) -> Result<String> {
            Ok(self.health.to_string())
        }
    }

    fn test_manager() -> Arc<MediaManager> {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        Arc::new(MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        ))
    }

    #[tokio::test]
    async fn delegates_module_metadata_and_health_check() -> Result<()> {
        let mgr = test_manager();
        let inner = Arc::new(FakeModule::ok(
            ModuleId::MediaMusic,
            "Music Catalog",
            "Standalone music lifecycle",
        ));
        let module = CatalogMediaModule::new(mgr, inner);

        assert_eq!(module.id(), ModuleId::MediaMusic);
        assert_eq!(module.display_name(), "Music Catalog");
        assert_eq!(module.description(), "Standalone music lifecycle");
        assert_eq!(module.health_check().await?, "healthy");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_unsupported_module_id_without_acquiring_runtime() {
        let mgr = test_manager();
        let inner = Arc::new(FakeModule::ok(
            ModuleId::MediaTv,
            "TV",
            "Unsupported in CatalogMediaModule",
        ));
        let module = CatalogMediaModule::new(Arc::clone(&mgr), inner);

        let err = module.run(CancellationToken::new()).await.unwrap_err();
        assert!(matches!(err, MonarrError::Config(_)));
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);
    }

    #[tokio::test]
    async fn concurrent_music_and_readers_share_one_loop_and_teardown_on_last_cancel() -> Result<()>
    {
        let mgr = test_manager();

        let music_inner = Arc::new(FakeModule::ok(
            ModuleId::MediaMusic,
            "Music",
            "Music catalog",
        ));
        let books_inner = Arc::new(FakeModule::ok(
            ModuleId::MediaBooks,
            "Books",
            "Books and audiobooks catalog",
        ));
        let illustrated_inner = Arc::new(FakeModule::ok(
            ModuleId::MediaIllustrated,
            "Illustrated",
            "Comics and manga catalog",
        ));

        let music_started = Arc::clone(&music_inner.started);
        let books_started = Arc::clone(&books_inner.started);
        let illustrated_started = Arc::clone(&illustrated_inner.started);

        let music_mod = Arc::new(CatalogMediaModule::new(Arc::clone(&mgr), music_inner));
        let books_mod = Arc::new(CatalogMediaModule::new(Arc::clone(&mgr), books_inner));
        let illustrated_mod =
            Arc::new(CatalogMediaModule::new(Arc::clone(&mgr), illustrated_inner));

        let music_cancel = CancellationToken::new();
        let books_cancel = CancellationToken::new();
        let illustrated_cancel = CancellationToken::new();

        let music_handle = {
            let m = Arc::clone(&music_mod);
            let c = music_cancel.clone();
            tokio::spawn(async move { m.run(c).await })
        };
        music_started.notified().await;

        let books_handle = {
            let m = Arc::clone(&books_mod);
            let c = books_cancel.clone();
            tokio::spawn(async move { m.run(c).await })
        };
        books_started.notified().await;

        let illustrated_handle = {
            let m = Arc::clone(&illustrated_mod);
            let c = illustrated_cancel.clone();
            tokio::spawn(async move { m.run(c).await })
        };
        illustrated_started.notified().await;

        assert_eq!(mgr.active_shared_loop_count(), 1);
        assert_eq!(
            mgr.active_kinds_snapshot(),
            HashSet::from([
                MediaKind::Music,
                MediaKind::Book,
                MediaKind::Audiobook,
                MediaKind::Comic,
                MediaKind::Manga,
            ])
        );

        // Disabling one module retains the remaining domains and shared loop.
        music_cancel.cancel();
        music_handle.await.unwrap()?;
        assert_eq!(mgr.active_shared_loop_count(), 1);
        assert_eq!(
            mgr.active_kinds_snapshot(),
            HashSet::from([
                MediaKind::Book,
                MediaKind::Audiobook,
                MediaKind::Comic,
                MediaKind::Manga,
            ])
        );

        books_cancel.cancel();
        books_handle.await.unwrap()?;
        assert_eq!(mgr.active_shared_loop_count(), 1);
        assert_eq!(
            mgr.active_kinds_snapshot(),
            HashSet::from([MediaKind::Comic, MediaKind::Manga])
        );

        // Cancelling the last module tears down the shared runtime.
        illustrated_cancel.cancel();
        illustrated_handle.await.unwrap()?;
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn releases_acquired_kinds_on_inner_error_and_panic() {
        let mgr = test_manager();

        let err_inner = Arc::new(FakeModule {
            id: ModuleId::MediaBooks,
            display: "Books",
            description: "Failing books",
            health: "ok",
            started: Arc::new(Notify::new()),
            fail_with: Some("boom".to_string()),
            should_panic: false,
        });
        let err_mod = CatalogMediaModule::new(Arc::clone(&mgr), err_inner);
        let err = err_mod.run(CancellationToken::new()).await.unwrap_err();
        assert!(matches!(err, MonarrError::Internal(ref m) if m == "boom"));
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);

        let panic_inner = Arc::new(FakeModule {
            id: ModuleId::MediaIllustrated,
            display: "Illustrated",
            description: "Panicking illustrated",
            health: "ok",
            started: Arc::new(Notify::new()),
            fail_with: None,
            should_panic: true,
        });
        let panic_mod = CatalogMediaModule::new(Arc::clone(&mgr), panic_inner);
        let join_err = tokio::spawn(async move { panic_mod.run(CancellationToken::new()).await })
            .await
            .unwrap_err();
        assert!(join_err.is_panic());
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);
    }

    #[tokio::test]
    async fn music_catalog_module_attaches_automation_lifecycle_and_cleans_up_on_cancel_error_and_panic(
    ) -> Result<()> {
        let mgr = test_manager();

        let music_inner = Arc::new(FakeModule::ok(
            ModuleId::MediaMusic,
            "Music",
            "Music catalog",
        ));
        let started = Arc::clone(&music_inner.started);
        let music_mod = Arc::new(CatalogMediaModule::new(Arc::clone(&mgr), music_inner));
        let cancel = CancellationToken::new();

        let handle = {
            let m = Arc::clone(&music_mod);
            let c = cancel.clone();
            tokio::spawn(async move { m.run(c).await })
        };
        started.notified().await;
        assert!(mgr.is_kind_active(MediaKind::Music));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        mgr.update_media_config(MediaConfig {
            music_automation_enabled: true,
            music_automation_dry_run: true,
            ..Default::default()
        });
        assert!(mgr.media_cfg().music_automation_enabled);
        mgr.update_media_config(MediaConfig {
            music_automation_enabled: false,
            ..Default::default()
        });
        assert!(!mgr.media_cfg().music_automation_enabled);

        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("Music CatalogMediaModule::run should exit promptly on cancel")
            .expect("Music CatalogMediaModule::run task panicked")?;
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);

        let err_inner = Arc::new(FakeModule {
            id: ModuleId::MediaMusic,
            display: "Music",
            description: "Failing music",
            health: "ok",
            started: Arc::new(Notify::new()),
            fail_with: Some("boom".to_string()),
            should_panic: false,
        });
        let err_mod = CatalogMediaModule::new(Arc::clone(&mgr), err_inner);
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            err_mod.run(CancellationToken::new()),
        )
        .await
        .expect("Music CatalogMediaModule::run should exit promptly on inner error")
        .unwrap_err();
        assert!(matches!(err, MonarrError::Internal(ref m) if m == "boom"));
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);

        let panic_inner = Arc::new(FakeModule {
            id: ModuleId::MediaMusic,
            display: "Music",
            description: "Panicking music",
            health: "ok",
            started: Arc::new(Notify::new()),
            fail_with: None,
            should_panic: true,
        });
        let panic_mod = CatalogMediaModule::new(Arc::clone(&mgr), panic_inner);
        let join_err = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::spawn(async move { panic_mod.run(CancellationToken::new()).await }),
        )
        .await
        .expect("Music CatalogMediaModule::run should exit promptly on inner panic")
        .unwrap_err();
        assert!(join_err.is_panic());
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn reader_catalog_modules_attach_automation_lifecycle_and_clean_up_on_cancel_error_and_panic(
    ) -> Result<()> {
        let mgr = test_manager();

        let books_inner = Arc::new(FakeModule::ok(
            ModuleId::MediaBooks,
            "Books",
            "Books and audiobooks catalog",
        ));
        let started = Arc::clone(&books_inner.started);
        let books_mod = Arc::new(CatalogMediaModule::new(Arc::clone(&mgr), books_inner));
        let cancel = CancellationToken::new();

        let handle = {
            let m = Arc::clone(&books_mod);
            let c = cancel.clone();
            tokio::spawn(async move { m.run(c).await })
        };
        started.notified().await;
        assert!(mgr.is_kind_active(MediaKind::Book));
        assert!(mgr.is_kind_active(MediaKind::Audiobook));
        assert_eq!(mgr.active_shared_loop_count(), 1);

        let mut enabled_book_cfg = MediaConfig::default();
        enabled_book_cfg.reader_automation.book.enabled = true;
        enabled_book_cfg.reader_automation.book.dry_run = true;
        enabled_book_cfg.reader_automation.book.canary_item_ids = vec!["book-1".to_string()];
        enabled_book_cfg.reader_automation.audiobook.enabled = false;
        mgr.update_media_config(enabled_book_cfg);
        assert!(mgr.media_cfg().domain_automation(MediaKind::Book).enabled);
        assert!(
            !mgr.media_cfg()
                .domain_automation(MediaKind::Audiobook)
                .enabled
        );

        mgr.update_media_config(MediaConfig::default());
        assert!(!mgr.media_cfg().domain_automation(MediaKind::Book).enabled);

        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("Books CatalogMediaModule::run should exit promptly on cancel")
            .expect("Books CatalogMediaModule::run task panicked")?;
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);

        let err_inner = Arc::new(FakeModule {
            id: ModuleId::MediaBooks,
            display: "Books",
            description: "Failing books",
            health: "ok",
            started: Arc::new(Notify::new()),
            fail_with: Some("boom".to_string()),
            should_panic: false,
        });
        let err_mod = CatalogMediaModule::new(Arc::clone(&mgr), err_inner);
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            err_mod.run(CancellationToken::new()),
        )
        .await
        .expect("Books CatalogMediaModule::run should exit promptly on inner error")
        .unwrap_err();
        assert!(matches!(err, MonarrError::Internal(ref m) if m == "boom"));
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);

        let panic_inner = Arc::new(FakeModule {
            id: ModuleId::MediaIllustrated,
            display: "Illustrated",
            description: "Panicking illustrated",
            health: "ok",
            started: Arc::new(Notify::new()),
            fail_with: None,
            should_panic: true,
        });
        let panic_mod = CatalogMediaModule::new(Arc::clone(&mgr), panic_inner);
        let join_err = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::spawn(async move { panic_mod.run(CancellationToken::new()).await }),
        )
        .await
        .expect("Illustrated CatalogMediaModule::run should exit promptly on inner panic")
        .unwrap_err();
        assert!(join_err.is_panic());
        assert!(mgr.active_kinds_snapshot().is_empty());
        assert_eq!(mgr.active_shared_loop_count(), 0);
        Ok(())
    }
}
