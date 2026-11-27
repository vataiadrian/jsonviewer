//! Saját worker-pool az indexeléshez és a kereséshez: `n − 1` szál, hogy a UI-szálnak mindig
//! maradjon egy szabad logikai mag (a 4. fázisban a teljesen leterhelt globális rayon-pool
//! mérhetően lassította az első képkockákat).

use std::sync::OnceLock;

static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

/// A worker-szálak száma (legalább 1).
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

/// Feladat indítása a worker-poolon (ha a pool nem jött létre, a globális rayon-poolon).
pub fn spawn(f: impl FnOnce() + Send + 'static) {
    match pool() {
        Some(p) => p.spawn(f),
        None => rayon::spawn(f),
    }
}

/// Párhuzamos iterátorok futtatása a worker-poolon.
pub fn install<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    match pool() {
        Some(p) => p.install(f),
        None => f(),
    }
}
