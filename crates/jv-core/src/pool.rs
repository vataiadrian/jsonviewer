//! Dedicated worker pool for indexing and search: `n − 1` threads, so the UI thread always
//! keeps a free logical core (in phase 4 the fully saturated global rayon pool measurably
//! slowed down the first frames).

use std::sync::OnceLock;

static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

/// Number of worker threads (at least 1).
pub fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .saturating_sub(1)
        .max(1)
}

fn pool() -> Option<&'static rayon::ThreadPool> {
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(worker_threads())
            .thread_name(|i| format!("jv-worker-{i}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// Spawns a task on the worker pool (on the global rayon pool if the pool was not created).
pub fn spawn(f: impl FnOnce() + Send + 'static) {
    match pool() {
        Some(p) => p.spawn(f),
        None => rayon::spawn(f),
    }
}

/// Runs parallel iterators on the worker pool.
pub fn install<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    match pool() {
        Some(p) => p.install(f),
        None => f(),
    }
}
