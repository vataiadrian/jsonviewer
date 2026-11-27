//! Olcsó külső változásfigyelés (F5): `metadata()` (méret + módosítási idő), csak fókuszban.
//!
//! Szándékosan NINCS automatikus újraindexelés és nincs fájlrendszer-értesítő (inotify / RDCW):
//! egy félig kiírt mentést nem olvasunk be magunktól, egy folyamatosan írt log pedig nem pörgeti
//! a CPU-t. Az ellenőrzést egy alvó szál végzi ([`FileWatch`]): fókuszban 1,5 s-onként egyetlen
//! `metadata()` hívás, és CSAK változáskor ébreszti a felületet — változás nélkül egyetlen
//! képkocka sem rajzolódik újra. Fókusz nélkül a szál a condvaron alszik (0% CPU).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// Fókuszban ennyi időnként nézünk rá a fájlra.
pub const WATCH_INTERVAL: Duration = Duration::from_millis(1500);

/// A fájl „ujjlenyomata”. Ismert korlát: ugyanakkora méretű átírást az időbélyeg felbontásán belül
/// (NTFS: 100 ns, ext4: 1 ns, FAT: 2 s) nem lát.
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
    /// Törölték vagy átnevezték.
    Missing,
    /// Más I/O hiba (pl. zárolva, törlés folyamatban).
    Unreadable(String),
}

/// A lemezen lévő fájl összevetése a megnyitáskori állapottal.
pub fn compare(path: &Path, base: &FileStamp) -> FileState {
    match FileStamp::of(path) {
        Ok(s) if s == *base => FileState::Unchanged,
        Ok(s) => FileState::Modified(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => FileState::Missing,
        Err(e) => FileState::Unreadable(e.to_string()),
    }
}

/// Mikor kell ránézni a fájlra: fókusz megszerzésekor azonnal, fókuszban `interval`-onként,
/// fókusz nélkül soha.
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

    /// Megnyitás után: a következő ellenőrzés egy teljes intervallum múlva.
    pub fn reset(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// Mennyi idő van hátra a következő esedékes ellenőrzésig (fókuszban).
    pub fn remaining(&self, now: Instant) -> Duration {
        self.last.map_or(Duration::ZERO, |t| {
            self.interval
                .saturating_sub(now.saturating_duration_since(t))
        })
    }

    /// `true`, ha most kell ellenőrizni.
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
    /// Megnyitásonként nő: a régi fájlra vonatkozó eredmény nem keveredik az újjal.
    generation: u64,
    focused: bool,
    quit: bool,
    result: Option<(u64, FileState)>,
}

type Shared = Arc<(Mutex<Ctl>, Condvar)>;

/// Háttérszálas változásfigyelő. A UI képkockánként közli a fókuszt ([`Self::set_focused`]),
/// és átveszi a változást ([`Self::take`]); a szál csak változáskor hívja a `wake`-et.
pub struct FileWatch {
    shared: Shared,
    /// Csak tesztek olvassák (a szál írja).
    #[cfg_attr(not(test), allow(dead_code))]
    checks: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl FileWatch {
    /// Ha a szál nem indítható, a figyelés egyszerűen kikapcsol (az F5 továbbra is működik).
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

    /// Új fájl figyelése (a megnyitáskori ujjlenyomathoz képest).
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

    /// Képkockánként hívható: csak változáskor ébreszti a szálat.
    pub fn set_focused(&self, focused: bool) {
        self.with(|c| {
            let changed = c.focused != focused;
            c.focused = focused;
            changed
        });
    }

    /// Az aktuális fájl legutóbbi állapotváltozása (egyszer adja vissza).
    pub fn take(&self) -> Option<FileState> {
        let (lock, _) = &*self.shared;
        let mut c = lock.lock().ok()?;
        let gen_now = c.generation;
        match c.result.take() {
            Some((g, st)) if g == gen_now => Some(st),
            _ => None,
        }
    }

    /// Eddig elvégzett `metadata()` hívások.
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
        // Várakozás, amíg esedékes nem lesz egy ellenőrzés (fókusz nélkül: határozatlan ideig).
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
        // A `metadata()` a zár NÉLKÜL fut (egy lassú hálózati meghajtó se fogja meg a UI-t).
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
        let dir = std::env::temp_dir().join(format!("jv-app-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn detects_size_mtime_delete_and_recreate() {
        let p = tmp("w.json");
        std::fs::write(&p, "{\"a\":1}").unwrap();
        let base = FileStamp::of(&p).unwrap();
        assert_eq!(compare(&p, &base), FileState::Unchanged);

        // Hozzáfűzés: a méret változik.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(matches!(compare(&p, &base), FileState::Modified(s) if s.len == base.len + 1));

        // Azonos méretű átírás: csak az időbélyeg különbözik (determinisztikusan beállítva).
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

        // Törlés / átnevezés.
        let moved = tmp("w-moved.json");
        std::fs::rename(&p, &moved).unwrap();
        assert_eq!(compare(&p, &base), FileState::Missing);
        std::fs::remove_file(&moved).unwrap();
        assert_eq!(compare(&p, &base), FileState::Missing);

        // Újra létrejön.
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

        // Fókusz nélkül: egyetlen metadata() hívás sincs.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(w.checks(), 0);

        // Fókuszban: ellenőriz, de változás nélkül NEM ébreszti a UI-t.
        w.set_focused(true);
        assert!(wait_for(|| (w.checks() >= 4).then_some(())).is_some());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        assert_eq!(w.take(), None);

        // Változás: pontosan egy ébresztés, akárhány ellenőrzés jön utána.
        std::fs::write(&p, "{\"a\":12}").unwrap();
        let st = wait_for(|| w.take()).unwrap();
        assert!(matches!(st, FileState::Modified(s) if s.len == 8));
        let c = w.checks();
        assert!(wait_for(|| (w.checks() >= c + 4).then_some(())).is_some());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // Új megnyitás (új generáció): a régi eredmény nem szivárog át.
        w.watch(p.clone(), FileStamp::of(&p).unwrap());
        assert_eq!(w.take(), None);

        // Fókuszvesztés: a szál elalszik.
        w.set_focused(false);
        std::thread::sleep(Duration::from_millis(60));
        let c = w.checks();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(w.checks(), c);

        // Drop: a szál azonnal kilép (nem lóg a join).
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
        // Háttérben soha.
        assert!(!w.due(false, ms(0)));
        assert!(!w.due(false, ms(60_000)));
        // Fókusz megszerzése: azonnal.
        assert!(w.due(true, ms(60_001)));
        // Fókuszban: csak intervallumonként.
        assert!(!w.due(true, ms(60_100)));
        assert!(!w.due(true, ms(61_400)));
        assert!(w.due(true, ms(61_501)));
        assert!(!w.due(true, ms(62_000)));
        // Fókuszvesztés, majd visszaszerzés: újra azonnal.
        assert!(!w.due(false, ms(62_100)));
        assert!(w.due(true, ms(62_200)));
    }
}
