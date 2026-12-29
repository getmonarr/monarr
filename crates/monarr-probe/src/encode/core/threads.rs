//! Bounded worker-thread budget shared across codecs.

/// Resolve the worker budget for software video codecs.
///
/// Respects `RAYON_NUM_THREADS` when explicitly set (clamped to `1..=32`) so
/// single-threaded benchmarks and capped workers stay strictly bounded. When
/// unset, defaults to a modest parallelism cap suitable for interactive
/// transcoding.
pub(crate) fn thread_budget() -> usize {
    if let Ok(raw) = std::env::var("RAYON_NUM_THREADS") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            return n.clamp(1, 32);
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get().min(4))
        .unwrap_or(1)
}
