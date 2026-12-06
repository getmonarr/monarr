//! Programmable deterministic storage fault-injection hooks compiled ONLY under
//! `#[cfg(any(test, feature = "bt-chaos-hooks"))]`, guaranteeing zero runtime
//! overhead in default production builds.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Storage operation point where a deterministic fault can be injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageFaultOp {
    Open,
    Write,
    Read,
    Sync,
    Rename,
    StatSpace,
}

/// Fault behavior executed when a [`StorageFaultRule`] matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageFaultAction {
    /// Return a synthetic [`std::io::Error`] with the given [`ErrorKind`].
    IoError(ErrorKind),
    /// Sleep the current blocking I/O thread for the given duration (outside the registry lock).
    Delay(Duration),
    /// Truncate the target file to 0 bytes (simulating crash/power-loss truncation) and fail the op.
    TruncateZero,
}

/// A deterministic rule matching a storage operation on paths containing `path_substring`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageFaultRule {
    /// Optional substring matched against `path.to_string_lossy()`.
    /// Always set a per-test directory substring when tests run in parallel.
    pub path_substring: Option<String>,
    /// Operation kind to intercept.
    pub op: StorageFaultOp,
    /// Optional 1-based match count (`Some(1)` triggers only on the first matching call;
    /// `None` triggers on every matching call while the guard is alive).
    pub trigger_on_nth: Option<usize>,
    /// Action to take when triggered.
    pub action: StorageFaultAction,
}

struct RegisteredRule {
    scope_id: u64,
    rule: StorageFaultRule,
    seen_matches: usize,
    scope_triggers: Arc<AtomicUsize>,
}

#[derive(Default)]
struct FaultRegistry {
    rules: Vec<RegisteredRule>,
}

fn registry() -> &'static Mutex<FaultRegistry> {
    static REGISTRY: OnceLock<Mutex<FaultRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(FaultRegistry::default()))
}

static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);

/// RAII-scoped fault registration guard. Automatically unregisters all rules belonging to
/// this scope when dropped so tests never leak fault state across cases.
#[derive(Debug)]
pub struct StorageFaultGuard {
    scope_id: u64,
    triggers: Arc<AtomicUsize>,
}

impl StorageFaultGuard {
    /// Install one or more fault rules scoped to the lifetime of the returned guard.
    pub fn install(rules: Vec<StorageFaultRule>) -> Self {
        let scope_id = NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed);
        let triggers = Arc::new(AtomicUsize::new(0));
        if let Ok(mut reg) = registry().lock() {
            for rule in rules {
                reg.rules.push(RegisteredRule {
                    scope_id,
                    rule,
                    seen_matches: 0,
                    scope_triggers: Arc::clone(&triggers),
                });
            }
        }
        Self { scope_id, triggers }
    }

    /// Convenience constructor for installing a single [`StorageFaultRule`].
    pub fn install_one(rule: StorageFaultRule) -> Self {
        Self::install(vec![rule])
    }

    /// Total number of times rules registered by this guard have fired.
    pub fn trigger_count(&self) -> usize {
        self.triggers.load(Ordering::Acquire)
    }

    /// Explicitly drop this guard and clear its fault rules immediately.
    pub fn clear(self) {
        drop(self);
    }
}

impl Drop for StorageFaultGuard {
    fn drop(&mut self) {
        if let Ok(mut reg) = registry().lock() {
            reg.rules.retain(|entry| entry.scope_id != self.scope_id);
        }
    }
}

/// Evaluate active fault rules for `(op, path)` and execute any matched [`StorageFaultAction`].
///
/// The global registry lock is always released before performing [`StorageFaultAction::Delay`]
/// or filesystem truncation so a hung mount never blocks concurrent operations on sibling mounts.
pub fn check_fault(op: StorageFaultOp, path: &Path) -> io::Result<()> {
    let matched_action: Option<StorageFaultAction> = {
        let Ok(mut reg) = registry().lock() else {
            return Ok(());
        };
        if reg.rules.is_empty() {
            return Ok(());
        }
        let path_str = path.to_string_lossy();
        let mut chosen = None;
        for entry in &mut reg.rules {
            if entry.rule.op != op {
                continue;
            }
            if let Some(ref needle) = entry.rule.path_substring {
                if !path_str.contains(needle.as_str()) {
                    continue;
                }
            }
            entry.seen_matches = entry.seen_matches.saturating_add(1);
            let should_fire = match entry.rule.trigger_on_nth {
                Some(nth) => entry.seen_matches == nth,
                None => true,
            };
            if should_fire {
                entry.scope_triggers.fetch_add(1, Ordering::AcqRel);
                chosen = Some(entry.rule.action.clone());
                break;
            }
        }
        chosen
    };

    match matched_action {
        None => Ok(()),
        Some(StorageFaultAction::IoError(kind)) => Err(io::Error::new(
            kind,
            format!(
                "injected chaos storage fault ({op:?}, {kind:?}) on '{}'",
                path.display()
            ),
        )),
        Some(StorageFaultAction::Delay(duration)) => {
            std::thread::sleep(duration);
            Ok(())
        }
        Some(StorageFaultAction::TruncateZero) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path);
            Err(io::Error::new(
                ErrorKind::Interrupted,
                format!(
                    "injected chaos truncate-zero fault ({op:?}) on '{}'",
                    path.display()
                ),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn guard_fires_nth_rule_and_cleans_up_on_drop() {
        let needle = format!("chaos_hook_unit_{}", std::process::id());
        let p = PathBuf::from(format!("/tmp/{needle}/file.bin"));
        {
            let guard = StorageFaultGuard::install_one(StorageFaultRule {
                path_substring: Some(needle),
                op: StorageFaultOp::Write,
                trigger_on_nth: Some(2),
                action: StorageFaultAction::IoError(ErrorKind::StorageFull),
            });
            assert!(check_fault(StorageFaultOp::Write, &p).is_ok());
            let err = check_fault(StorageFaultOp::Write, &p).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::StorageFull);
            assert!(check_fault(StorageFaultOp::Write, &p).is_ok());
            assert_eq!(guard.trigger_count(), 1);
        }
        // After Drop, rule must be completely removed.
        assert!(check_fault(StorageFaultOp::Write, &p).is_ok());
    }
}
