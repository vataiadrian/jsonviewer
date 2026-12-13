//! Scratch space for tests and benches.
//!
//! Every test fixture lives under one shared folder, `<temp>/jsonviewer-tests`, instead of
//! loose in the system temp folder. nextest runs each test in its own process, so fixture
//! names keyed by process id pile up by the thousand; nothing removes them when a test ends
//! or crashes. Instead, the first call in a process sweeps entries that have not been
//! touched for [`MAX_AGE`], at most once per [`SWEEP_EVERY`] across all processes. Several
//! runs at once (other worktrees) are safe: nothing a live run uses is that old.
//!
//! Not part of the public API.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// Entries older than this are leftovers of finished runs.
pub const MAX_AGE: Duration = Duration::from_secs(3 * 60 * 60);
/// How often a sweep runs at most (nextest starts thousands of processes per run).
pub const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

const MARKER: &str = ".last-sweep";

/// The shared scratch folder; created, and swept of stale entries, on first use.
#[doc(hidden)]
pub fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join("jsonviewer-tests");
        let _ = std::fs::create_dir_all(&root);
        sweep(&root, SystemTime::now());
        root
    })
}

/// Removes entries of `root` untouched for [`MAX_AGE`], unless a sweep ran recently.
fn sweep(root: &Path, now: SystemTime) {
    let marker = root.join(MARKER);
    let recent = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| now.duration_since(t).ok())
        .is_some_and(|age| age < SWEEP_EVERY);
    if recent || std::fs::write(&marker, b"").is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name() == MARKER {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let stale = meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= MAX_AGE);
        if !stale {
            continue;
        }
        // Errors are fine: a file still open elsewhere stays until a later sweep.
        let _ = if meta.is_dir() {
            std::fs::remove_dir_all(e.path())
        } else {
            std::fs::remove_file(e.path())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_only_stale_entries_and_only_once_in_a_while() {
        let root = std::env::temp_dir().join(format!("jv-scratch-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("old-dir")).unwrap();
        std::fs::write(root.join("old-dir").join("a.json"), b"[]").unwrap();
        std::fs::write(root.join("fresh.json"), b"[]").unwrap();
        // Pretend the clock is MAX_AGE later: both entries are stale, so both go.
        let later = SystemTime::now() + MAX_AGE + Duration::from_secs(60);
        sweep(&root, later);
        assert!(!root.join("old-dir").exists());
        assert!(!root.join("fresh.json").exists());
        assert!(root.join(MARKER).exists());
        // The marker was just written: a sweep right away does nothing, even for stale entries.
        std::fs::write(root.join("again.json"), b"[]").unwrap();
        sweep(&root, SystemTime::now() + Duration::from_secs(1));
        assert!(root.join("again.json").exists());
        // At the real current time nothing is stale.
        std::fs::remove_file(root.join(MARKER)).unwrap();
        sweep(&root, SystemTime::now());
        assert!(root.join("again.json").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn root_is_one_shared_folder() {
        assert!(root().is_dir());
        assert!(root().ends_with("jsonviewer-tests"));
    }
}
