//! Cheap external change detection (ARCHITECTURE.md §9.4): `metadata()` (size + mtime), only while focused.
//!
//! Deliberately NO automatic reindexing and no filesystem notifications (inotify / RDCW):
//! we never read a half-written save on our own, and a continuously written log does not spin
//! the CPU. The check runs on a sleeping thread ([`FileWatch`]): while focused, a single
//! `metadata()` call every 1.5 s, and it wakes the UI ONLY on change — without a change not a
//! single frame is redrawn. Without focus the thread sleeps on the condvar (0% CPU).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// Check interval while focused.
pub const WATCH_INTERVAL: Duration = Duration::from_millis(1500);

/// The file's "fingerprint". Known limitation: a same-size rewrite within the timestamp resolution
/// (NTFS: 100 ns, ext4: 1 ns, FAT: 2 s) goes unnoticed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl FileStamp {
    pub fn of(path: &Path) -> io::Result<Self> {
        let m = std::fs::metadata(path)?;
        Ok(Self {
            len: m.len(),
            modified: m.modified().ok(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileState {
    Unchanged,
    Modified(FileStamp),
    /// Deleted or renamed.
    Missing,
    /// Other I/O error (e.g. locked, deletion in progress).
    Unreadable(String),
}

/// Compares the file on disk with its state at open time.
pub fn compare(path: &Path, base: &FileStamp) -> FileState {
    match FileStamp::of(path) {
        Ok(s) if s == *base => FileState::Unchanged,
        Ok(s) => FileState::Modified(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => FileState::Missing,
        Err(e) => FileState::Unreadable(e.to_string()),
    }
}

/// When to check the file: immediately on gaining focus, every `interval` while focused,
/// never without focus.
#[derive(Debug)]
pub struct Watcher {
    interval: Duration,
    last: Option<Instant>,
    was_focused: bool,
}

impl Watcher {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
            was_focused: false,
        }
    }

    /// After opening: the next check is one full interval later.
    pub fn reset(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// Time left until the next due check (while focused).
    pub fn remaining(&self, now: Instant) -> Duration {
        self.last.map_or(Duration::ZERO, |t| {
            self.interval
                .saturating_sub(now.saturating_duration_since(t))
        })
    }

    /// `true` if a check is due now.
    pub fn due(&mut self, focused: bool, now: Instant) -> bool {
        let gained = focused && !self.was_focused;
        self.was_focused = focused;
        if !focused {
            return false;
        }
        let due = gained
            || self
                .last
                .is_none_or(|t| now.saturating_duration_since(t) >= self.interval);
        if due {
            self.last = Some(now);
        }
        due
    }
}

#[derive(Default)]
struct Ctl {
    target: Option<(PathBuf, FileStamp)>,
    /// Incremented on every open: a result for the old file never mixes with the new one.
    generation: u64,
    focused: bool,
    quit: bool,
    result: Option<(u64, FileState)>,
}

type Shared = Arc<(Mutex<Ctl>, Condvar)>;

/// Background-thread change watcher. The UI reports focus every frame ([`Self::set_focused`])
/// and picks up changes ([`Self::take`]); the thread calls `wake` only on change.
pub struct FileWatch {
    shared: Shared,
    /// Read only by tests (written by the thread).
    #[cfg_attr(not(test), allow(dead_code))]
    checks: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl FileWatch {
    /// If the thread cannot be spawned, watching is simply disabled (F5 still works).
    pub fn spawn(interval: Duration, wake: impl Fn() + Send + 'static) -> Self {
        let shared: Shared = Arc::new((Mutex::new(Ctl::default()), Condvar::new()));
        let checks = Arc::new(AtomicU64::new(0));
        let (s2, c2) = (Arc::clone(&shared), Arc::clone(&checks));
        let thread = std::thread::Builder::new()
            .name("jv-watch".into())
            .spawn(move || watch_loop(&s2, interval, &c2, &wake))
            .ok();
        Self {
            shared,
            checks,
            thread,
        }
    }

    fn with(&self, f: impl FnOnce(&mut Ctl) -> bool) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut c) = lock.lock()
            && f(&mut c)
        {
            cv.notify_all();
        }
    }

    /// Watches a new file (relative to its fingerprint at open time).
    pub fn watch(&self, path: PathBuf, stamp: FileStamp) {
        self.with(|c| {
            c.target = Some((path, stamp));
            c.generation += 1;
            c.result = None;
            true
        });
    }

    pub fn unwatch(&self) {
        self.with(|c| {
            c.target = None;
            c.generation += 1;
            c.result = None;
            true
        });
    }

    /// Safe to call every frame: wakes the thread only on change.
    pub fn set_focused(&self, focused: bool) {
        self.with(|c| {
            let changed = c.focused != focused;
            c.focused = focused;
            changed
        });
    }

    /// The latest state change of the current file (returned once).
    pub fn take(&self) -> Option<FileState> {
        let (lock, _) = &*self.shared;
        let mut c = lock.lock().ok()?;
        let gen_now = c.generation;
        match c.result.take() {
            Some((g, st)) if g == gen_now => Some(st),
            _ => None,
        }
    }

    /// Number of `metadata()` calls made so far.
    #[cfg(test)]
    pub fn checks(&self) -> u64 {
        self.checks.load(Ordering::Relaxed)
    }
}

impl Drop for FileWatch {
    fn drop(&mut self) {
        self.with(|c| {
            c.quit = true;
            true
        });
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch_loop(shared: &Shared, interval: Duration, checks: &AtomicU64, wake: &dyn Fn()) {
    let (lock, cv) = &**shared;
    let mut sched = Watcher::new(interval);
    let mut seen_gen = 0u64;
    let mut reported = FileState::Unchanged;
    loop {
        // Wait until a check is due (without focus: indefinitely).
        let (path, stamp, generation) = {
            let Ok(mut c) = lock.lock() else { return };
            loop {
                if c.quit {
                    return;
                }
                if c.generation != seen_gen {
                    seen_gen = c.generation;
                    reported = FileState::Unchanged;
                    sched.reset(Instant::now());
                }
                let active = c.focused && c.target.is_some();
                let now = Instant::now();
                if sched.due(active, now)
                    && let Some((p, s)) = c.target.clone()
                {
                    break (p, s, c.generation);
                }
                c = if active {
                    match cv.wait_timeout(c, sched.remaining(now).max(Duration::from_millis(1))) {
                        Ok((c, _)) => c,
                        Err(_) => return,
                    }
                } else {
                    match cv.wait(c) {
                        Ok(c) => c,
                        Err(_) => return,
                    }
                };
            }
        };
        // `metadata()` runs WITHOUT the lock (so even a slow network drive cannot stall the UI).
        checks.fetch_add(1, Ordering::Relaxed);
        let st = compare(&path, &stamp);
        if st != reported {
            reported = st.clone();
            let Ok(mut c) = lock.lock() else { return };
            if c.generation == generation {
                c.result = Some((generation, st));
                drop(c);
                wake();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = jv_core::scratch::root().join(format!("jv-app-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn detects_size_mtime_delete_and_recreate() {
        let p = tmp("w.json");
        std::fs::write(&p, "{\"a\":1}").unwrap();
        let base = FileStamp::of(&p).unwrap();
        assert_eq!(compare(&p, &base), FileState::Unchanged);

        // Append: the size changes.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(matches!(compare(&p, &base), FileState::Modified(s) if s.len == base.len + 1));

        // Same-size rewrite: only the timestamp differs (set deterministically).
        std::fs::write(&p, "{\"a\":2}").unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        let t = base.modified.unwrap() + Duration::from_secs(7);
        f.set_modified(t).unwrap();
        drop(f);
        match compare(&p, &base) {
            FileState::Modified(s) => {
                assert_eq!(s.len, base.len);
                assert_eq!(s.modified, Some(t));
            }
            other => panic!("{other:?}"),
        }

        // Delete / rename.
        let moved = tmp("w-moved.json");
        std::fs::rename(&p, &moved).unwrap();
        assert_eq!(compare(&p, &base), FileState::Missing);
        std::fs::remove_file(&moved).unwrap();
        assert_eq!(compare(&p, &base), FileState::Missing);

        // Recreated.
        std::fs::write(&p, "{\"a\":1}").unwrap();
        assert!(matches!(
            compare(&p, &base),
            FileState::Modified(_) | FileState::Unchanged
        ));
    }

    fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if let Some(v) = f() {
                return Some(v);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn background_watch_wakes_ui_only_on_change_and_only_when_focused() {
        let p = tmp("bg.json");
        std::fs::write(&p, "{\"a\":1}").unwrap();
        let wakes = Arc::new(AtomicU64::new(0));
        let w2 = Arc::clone(&wakes);
        let w = FileWatch::spawn(Duration::from_millis(20), move || {
            w2.fetch_add(1, Ordering::Relaxed);
        });
        w.watch(p.clone(), FileStamp::of(&p).unwrap());

        // Without focus: not a single metadata() call.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(w.checks(), 0);

        // Focused: checks, but does NOT wake the UI without a change.
        w.set_focused(true);
        assert!(wait_for(|| (w.checks() >= 4).then_some(())).is_some());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        assert_eq!(w.take(), None);

        // Change: exactly one wake-up, no matter how many checks follow.
        std::fs::write(&p, "{\"a\":12}").unwrap();
        let st = wait_for(|| w.take()).unwrap();
        assert!(matches!(st, FileState::Modified(s) if s.len == 8));
        let c = w.checks();
        assert!(wait_for(|| (w.checks() >= c + 4).then_some(())).is_some());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // New open (new generation): the old result does not leak through.
        w.watch(p.clone(), FileStamp::of(&p).unwrap());
        assert_eq!(w.take(), None);

        // Focus lost: the thread goes to sleep.
        w.set_focused(false);
        std::thread::sleep(Duration::from_millis(60));
        let c = w.checks();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(w.checks(), c);

        // Drop: the thread exits immediately (join does not hang).
        let t = Instant::now();
        drop(w);
        assert!(t.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn watcher_checks_only_when_focused() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut w = Watcher::new(WATCH_INTERVAL);
        w.reset(t0);
        // Never in the background.
        assert!(!w.due(false, ms(0)));
        assert!(!w.due(false, ms(60_000)));
        // On gaining focus: immediately.
        assert!(w.due(true, ms(60_001)));
        // While focused: only once per interval.
        assert!(!w.due(true, ms(60_100)));
        assert!(!w.due(true, ms(61_400)));
        assert!(w.due(true, ms(61_501)));
        assert!(!w.due(true, ms(62_000)));
        // Focus lost, then regained: immediately again.
        assert!(!w.due(false, ms(62_100)));
        assert!(w.due(true, ms(62_200)));
    }
}
