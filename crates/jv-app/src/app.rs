use crate::doc::{CLIPBOARD_LIMIT, OpenDoc};
use crate::edit_ui::{DialogResult, EditDialog};
use crate::finalize::{OfferChoice, ShiftJob, ShiftOffer};
use crate::measure::Measure;
use crate::restore::Snapshot;
use crate::tree::{TreeAction, palette};
use crate::util::{group, human_bytes, memory};
use crate::watch::{FileState, FileWatch, WATCH_INTERVAL};
use eframe::egui::{self, Key, Modifiers, RichText, ThemePreference};
use jv_core::CoreError;
use jv_core::edit::ops::Op;
use jv_core::search::{SearchEvent, SearchHandle, SearchQuery, spawn_search, spawn_search_in};
use jv_core::source::{Content, Mode};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Orange: marks uncommitted modifications (those living only in the sidecar).
const PENDING: egui::Color32 = egui::Color32::from_rgb(0xF0, 0x8C, 0x1A);

/// State of a background export („Mentés másként” ("Save as")).
struct ExportJob {
    target: PathBuf,
    total: u64,
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: std::sync::mpsc::Receiver<Result<u64, String>>,
    started: Instant,
}

pub struct Args {
    pub file: Option<PathBuf>,
    pub measure_out: Option<PathBuf>,
    pub measure_search: Option<String>,
    pub screenshot: Option<PathBuf>,
    /// `--no-mmap`: pread mode (F11) for this run.
    pub no_mmap: bool,
    /// `--export OUTPUT|-`: headless materialization (including the sidecar), no GUI.
    pub export: Option<std::ffi::OsString>,
}

/// Store the offsets of this many hits (80 KB); the count keeps going beyond that.
const MAX_HITS: usize = 10_000;

#[derive(Default)]
pub struct SearchUi {
    pub open: bool,
    pub text: String,
    pub case_insensitive: bool,
    pub handle: Option<SearchHandle>,
    pub query: Option<SearchQuery>,
    pub hits: Vec<u64>,
    pub total: u64,
    pub scanned: u64,
    pub done: bool,
    pub current: Option<usize>,
    pub started: Option<Instant>,
    pub first_hit_after: Option<Duration>,
    pub elapsed: Option<Duration>,
    pub focus: bool,
    pub has_focus: bool,
    pub message: Option<String>,
    /// Context of the current hit (before, hit, after) — F10.
    pub context: Option<(String, String, String)>,
    /// After a reload: the previous hits (offsets) are stale, the search must be rerun.
    pub stale: bool,
}

/// Change-watcher notice (F5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Changed,
    Missing,
    Unreadable,
}

/// Human-readable message for an open error (locked / half-written / vanished file).
pub fn describe_open_error(e: &CoreError) -> String {
    #[cfg(windows)]
    const LOCKED: &[i32] = &[32, 33]; // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    #[cfg(not(windows))]
    const LOCKED: &[i32] = &[];
    if let CoreError::Io(io) = e {
        if io.kind() == std::io::ErrorKind::NotFound {
            return "a fájl nem található (törölték vagy átnevezték?)".into();
        }
        if io.raw_os_error().is_some_and(|c| LOCKED.contains(&c)) {
            return "a fájlt egy másik program zárolja (mentés folyamatban?)".into();
        }
        if io.kind() == std::io::ErrorKind::PermissionDenied {
            return "hozzáférés megtagadva (zárolja egy másik program, vagy törlés alatt áll)"
                .into();
        }
    }
    e.to_string()
}

pub struct App {
    pub t0: Instant,
    ctx: egui::Context,
    pub first_frame_after: Option<Duration>,
    pub doc: Option<OpenDoc>,
    pub error: Option<String>,
    pub status: Option<(String, Instant)>,
    pub dark: bool,
    /// User setting: pread mode instead of mmap (persisted). `--no-mmap` overrides it.
    pub prefer_pread: bool,
    force_pread: bool,
    pub search: SearchUi,
    pub measure: Option<Measure>,
    mem: Option<(u64, u64)>,
    peak_ws: u64,
    mem_at: Option<Instant>,
    pub last_frame_cpu: Duration,
    /// The file last attempted to open — F5 retries this one even after a failed reload.
    last_path: Option<PathBuf>,
    /// View kept from a failed reload: the next successful attempt restores it.
    pending_snapshot: Option<Snapshot>,
    watch: FileWatch,
    pub notice: Option<(NoticeKind, String)>,
    /// „Elrejtés” ("Hide"): a notice of that kind does not come back until the next open (with an
    /// active log it would otherwise return every 1.5 s).
    muted: Vec<NoticeKind>,
    /// Editor mode (Ctrl+E). Viewer mode by default: Enter navigates, nothing is modified, the file
    /// is not locked.
    pub editing: bool,
    dialog: Option<EditDialog>,
    confirm_discard: bool,
    /// The inapplicable-sidecar bar is hidden („Megnyitás nélküle” ("Open without it")).
    conflict_hidden: bool,
    export: Option<ExportJob>,
    /// Note from the last commit (or recovery) shown in the orange bar: what stayed in the sidecar
    /// and why.
    commit_note: Option<String>,
    /// E3: the tail-shift confirmation dialog (new offer or resumption of an interrupted shift).
    shift_offer: Option<ShiftOffer>,
    /// E3: the running tail shift (no document is open meanwhile).
    shift_job: Option<ShiftJob>,
    /// The user asked to close during a running shift too, and confirmed it.
    allow_close: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, args: Args, t0: Instant) -> Self {
        let dark = cc
            .storage
            .and_then(|s| eframe::get_value::<bool>(s, "dark"))
            .unwrap_or(true);
        cc.egui_ctx.set_theme(if dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        });
        let mut app = Self {
            t0,
            ctx: cc.egui_ctx.clone(),
            first_frame_after: None,
            doc: None,
            error: None,
            status: None,
            dark,
            prefer_pread: cc
                .storage
                .and_then(|s| eframe::get_value::<bool>(s, "pread"))
                .unwrap_or(false),
            force_pread: args.no_mmap,
            search: SearchUi {
                case_insensitive: true,
                ..Default::default()
            },
            measure: args
                .measure_out
                .map(|out| Measure::new(out, args.measure_search, args.screenshot)),
            mem: None,
            peak_ws: 0,
            mem_at: None,
            last_frame_cpu: Duration::ZERO,
            last_path: None,
            pending_snapshot: None,
            watch: {
                let ctx = cc.egui_ctx.clone();
                FileWatch::spawn(WATCH_INTERVAL, move || ctx.request_repaint())
            },
            notice: None,
            muted: Vec::new(),
            editing: false,
            dialog: None,
            confirm_discard: false,
            conflict_hidden: false,
            export: None,
            commit_note: None,
            shift_offer: None,
            shift_job: None,
            allow_close: false,
        };
        if let Some(f) = args.file {
            app.open(f);
        }
        app
    }

    pub fn open(&mut self, path: PathBuf) {
        self.search = SearchUi {
            case_insensitive: self.search.case_insensitive,
            ..Default::default()
        };
        self.open_with(path, None);
    }

    /// Open with a clean lifecycle: first release EVERY old resource (stop search and indexer via
    /// the
    /// cancel flag, drop the old `Source` — mmap / pread handle), only then open the new one. mmap
    /// vs
    /// pread comes from the user setting, so it survives a reload too.
    fn open_with(&mut self, path: PathBuf, snap: Option<Snapshot>) -> bool {
        if self.shift_job.is_some() {
            self.flash("Farok-eltolás folyamatban — várd meg a végét");
            return false;
        }
        self.shift_offer = None;
        self.search.handle = None; // Drop → cancel
        self.dialog = None;
        self.confirm_discard = false;
        self.conflict_hidden = false;
        // IndexHandle Drop → cancel; Source Drop → unmap / close handle; sidecar flushed, lock
        // released
        self.doc = None;
        self.notice = None;
        self.muted.clear();
        self.last_path = Some(path.clone());
        self.watch.unwatch();
        // E3: interrupted tail shift — the file's interior is inconsistent and can be opened only
        // after
        // resuming (the „Folytatás” ("Continue") button of the confirmation dialog).
        if let Some(r) = jv_core::edit::shift::pending(&path) {
            self.error = Some(format!(
                "{}: egy farok-eltolás korábban megszakadt — a fájl a folytatásig nem nyitható meg",
                path.display()
            ));
            self.shift_offer = Some(ShiftOffer::resuming(path, r));
            self.pending_snapshot = snap;
            return false;
        }
        let ctx = self.ctx.clone();
        let mode = if self.force_pread || self.prefer_pread {
            Mode::Pread
        } else {
            Mode::Mmap
        };
        match OpenDoc::open(&path, mode, Arc::new(move || ctx.request_repaint())) {
            Ok(mut d) => {
                if let Some(s) = snap {
                    d.set_restore(s);
                }
                self.watch.watch(d.path.clone(), d.stamp);
                let loaded = d.edit.loaded;
                let conflict = d.edit.conflict.is_some();
                self.commit_note = d.edit.recovered.clone();
                self.doc = Some(d);
                self.error = None;
                self.pending_snapshot = None;
                if conflict {
                    self.editing = false;
                } else if let Some((n, torn)) = loaded {
                    // Existing sidecar: switch to editor mode automatically.
                    self.editing = true;
                    self.flash(format!(
                        "Sidecar betöltve: {n} nem véglegesített módosítás — szerkesztő mód{}",
                        if torn {
                            " (a napló sérült farka levágva)"
                        } else {
                            ""
                        }
                    ));
                }
                true
            }
            Err(e) => {
                self.error = Some(format!(
                    "Nem sikerült megnyitni: {} — {}",
                    path.display(),
                    describe_open_error(&e)
                ));
                self.pending_snapshot = snap;
                false
            }
        }
    }

    /// F5: re-reads the file, keeping the view (expanded branches, selection, position).
    pub fn reload(&mut self) {
        let Some(path) = self
            .doc
            .as_ref()
            .map(|d| d.path.clone())
            .or_else(|| self.last_path.clone())
        else {
            return;
        };
        let t = Instant::now();
        let snap = match &mut self.doc {
            Some(d) => Some(d.snapshot()),
            None => self.pending_snapshot.take(),
        };
        self.mark_search_stale();
        if self.open_with(path, snap) {
            self.flash(format!("Újratöltve ({} ms)", t.elapsed().as_millis()));
        }
    }

    /// Content changed (reload, edit): the old hit offsets are meaningless — clear them, keep the
    /// search text.
    fn mark_search_stale(&mut self) {
        let s = &mut self.search;
        if s.query.is_some() || !s.hits.is_empty() || s.stale {
            s.handle = None;
            s.hits.clear();
            s.total = 0;
            s.scanned = 0;
            s.done = false;
            s.current = None;
            s.context = None;
            s.elapsed = None;
            s.first_hit_after = None;
            s.query = None;
            s.message = None;
            s.stale = true;
        }
    }

    /// Shows the change-watcher thread's notice.
    fn on_file_state(&mut self, st: FileState) {
        let Some(d) = &self.doc else { return };
        let notice = match st {
            FileState::Unchanged => None,
            FileState::Modified(s) => {
                let how = match s.len.cmp(&d.stamp.len) {
                    std::cmp::Ordering::Greater => {
                        format!("+{}", human_bytes(s.len - d.stamp.len))
                    }
                    std::cmp::Ordering::Less => format!("−{}", human_bytes(d.stamp.len - s.len)),
                    std::cmp::Ordering::Equal => "azonos méret, új időbélyeg".to_owned(),
                };
                Some((
                    NoticeKind::Changed,
                    format!("A fájl megváltozott a lemezen ({how})."),
                ))
            }
            FileState::Missing => Some((
                NoticeKind::Missing,
                "A fájl törlődött vagy átnevezték a lemezen. A nézet a megnyitáskori tartalmat mutatja."
                    .to_owned(),
            )),
            FileState::Unreadable(e) => Some((
                NoticeKind::Unreadable,
                format!("A fájl jelenleg nem érhető el ({e})."),
            )),
        };
        self.notice = notice.filter(|(k, _)| !self.muted.contains(k));
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    pub fn sample_memory(&mut self, force: bool) -> Option<(u64, u64)> {
        if force
            || self
                .mem_at
                .is_none_or(|t| t.elapsed() > Duration::from_millis(500))
        {
            self.mem = memory();
            self.mem_at = Some(Instant::now());
            if let Some((ws, _)) = self.mem {
                self.peak_ws = self.peak_ws.max(ws);
            }
        }
        self.mem
    }

    pub fn peak_ws(&self) -> u64 {
        self.peak_ws
    }

    pub fn start_search(&mut self) {
        let Some(d) = &self.doc else { return };
        let q = SearchQuery {
            text: self.search.text.clone(),
            case_insensitive: self.search.case_insensitive,
        };
        if q.text.is_empty() {
            return;
        }
        let s = &mut self.search;
        s.handle = None; // stops the previous search
        s.hits.clear();
        s.total = 0;
        s.scanned = 0;
        s.done = false;
        s.current = None;
        s.message = None;
        s.context = None;
        s.first_hit_after = None;
        s.elapsed = None;
        s.stale = false;
        s.started = Some(Instant::now());
        let ctx = self.ctx.clone();
        let notify = move || ctx.request_repaint();
        // In an edited document, search the logical content (hits are logical offsets).
        let h = if d.src.map.is_identity() {
            spawn_search(&d.path, d.src.len(), q.clone(), MAX_HITS, notify)
        } else {
            d.src
                .reader(&d.path)
                .map_err(CoreError::Io)
                .and_then(|r| spawn_search_in(r, q.clone(), MAX_HITS, notify))
        };
        match h {
            Ok(h) => {
                s.handle = Some(h);
                s.query = Some(q);
            }
            Err(e) => s.message = Some(e.to_string()),
        }
    }

    /// Takes search events (non-blocking). Jumps to the first hit automatically.
    fn pump_search(&mut self) {
        let Some(h) = &self.search.handle else { return };
        let mut first_new = false;
        let mut finished = false;
        while let Ok(ev) = h.events.try_recv() {
            match ev {
                SearchEvent::Hits(v) => {
                    if self.search.hits.is_empty() && !v.is_empty() {
                        first_new = true;
                        self.search.first_hit_after = self.search.started.map(|t| t.elapsed());
                    }
                    self.search.total += v.len() as u64;
                    self.search.hits.extend(v);
                }
                SearchEvent::Progress { scanned } => self.search.scanned = scanned,
                SearchEvent::Done { total, elapsed } => {
                    self.search.total = total;
                    self.search.elapsed = Some(elapsed);
                    finished = true;
                }
                SearchEvent::Failed(e) => {
                    self.search.message = Some(e);
                    finished = true;
                }
            }
        }
        if finished {
            self.search.done = true;
            self.search.handle = None;
        }
        if first_new {
            self.goto_hit(0);
        }
    }

    pub fn goto_hit(&mut self, i: usize) {
        let Some(&off) = self.search.hits.get(i) else {
            return;
        };
        self.search.current = Some(i);
        if let Some(d) = &mut self.doc {
            self.search.message = d.jump_to_offset(off).err();
            // F10: hit context — shows what matched even inside a 50 MB string.
            let len = self.search.query.as_ref().map_or(0, |q| {
                let probe = d.src.read_range(off, off + 64 * 1024);
                jv_core::search::match_len_at(&probe, q) as u64
            });
            self.search.context = Some(d.context_at(off, len, 40));
        }
    }

    fn next_hit(&mut self, forward: bool) {
        let n = self.search.hits.len();
        if n == 0 {
            return;
        }
        let i = match (self.search.current, forward) {
            (None, _) => 0,
            (Some(c), true) => (c + 1) % n,
            (Some(c), false) => (c + n - 1) % n,
        };
        self.goto_hit(i);
    }

    fn handle_actions(&mut self, ctx: &egui::Context, actions: Vec<TreeAction>) {
        for a in actions {
            let Some(d) = &mut self.doc else { return };
            let editing = self.editing && d.edit_blocker().is_none();
            match a {
                TreeAction::Edit(p) if editing => {
                    self.dialog = EditDialog::edit(d, &p);
                }
                TreeAction::InsertAfter(p) if editing => {
                    if let Some((&last, parent)) = p.split_last() {
                        self.dialog = EditDialog::insert(d, parent, last + 1);
                    }
                }
                TreeAction::InsertInto(p) if editing => {
                    self.dialog = EditDialog::insert(d, &p, 0);
                    if self.dialog.is_none() {
                        self.flash("Csak konténerbe (objektum / tömb) lehet gyereket beszúrni");
                    }
                }
                TreeAction::Delete(p) if editing => {
                    let msg = match d.commit(&Op::Delete { path: p }) {
                        Ok(o) => {
                            self.mark_search_stale();
                            format!("{} — Ctrl+Z: visszavonás", o.label)
                        }
                        Err(e) => format!("Nem törölhető: {e}"),
                    };
                    self.flash(msg);
                }
                TreeAction::Edit(_)
                | TreeAction::InsertAfter(_)
                | TreeAction::InsertInto(_)
                | TreeAction::Delete(_) => {}
                TreeAction::CopyPath(p) => {
                    if let Some(s) = d.json_path(&p) {
                        ctx.copy_text(s.clone());
                        self.flash(format!("Másolva: {s}"));
                    }
                }
                TreeAction::CopyValue(p) | TreeAction::CopySubtree(p) => {
                    let Some(info) = d.info_at(&p) else { continue };
                    match d.value_text(&info, CLIPBOARD_LIMIT) {
                        Some(t) => {
                            let n = t.len() as u64;
                            ctx.copy_text(t);
                            self.flash(format!("Vágólapra másolva ({})", human_bytes(n)));
                        }
                        None => self.save_subtree(&p),
                    }
                }
                TreeAction::ExpandAll(p) => {
                    let n = d.expand_all(&p, 10_000, 5);
                    self.flash(format!(
                        "{} konténer kinyitva (korlát: 10 000 / 5 szint)",
                        group(n as u64)
                    ));
                }
                TreeAction::CollapseSubtree(p) => d.collapse(&p),
            }
        }
    }

    /// Subtree above 64 MiB: save to a file instead of the clipboard.
    fn save_subtree(&mut self, path: &[u64]) {
        let Some(d) = &self.doc else { return };
        let Some(info) = d.info_at(path) else { return };
        let (a, b) = d.subtree_range(&info);
        let Some(target) = rfd::FileDialog::new()
            .set_file_name("reszfa.json")
            .save_file()
        else {
            return;
        };
        // Written in chunks (even pread mode never loads several GB at once).
        let res = std::fs::File::create(&target).and_then(|f| {
            let mut w = std::io::BufWriter::new(f);
            d.src.copy_range_to(a, b, &mut w)?;
            std::io::Write::flush(&mut w)
        });
        let msg = match res {
            Ok(()) => format!(
                "Részfa mentve: {} ({})",
                target.display(),
                human_bytes(b - a)
            ),
            Err(e) => format!("Mentési hiba: {e}"),
        };
        self.flash(msg);
    }

    // ---------------- Editing (E1) ----------------

    fn toggle_editing(&mut self) {
        let Some(d) = &self.doc else { return };
        if !self.editing
            && let Some(why) = d.edit_blocker()
        {
            self.flash(format!("A szerkesztő mód nem kapcsolható be: {why}"));
            return;
        }
        self.editing = !self.editing;
        let pending = d.src.map.pending();
        self.flash(match (self.editing, pending) {
            (true, _) => "Szerkesztő mód (Enter: szerkesztés)".to_owned(),
            (false, 0) => "Olvasó mód".to_owned(),
            (false, n) => format!("Olvasó mód ({n} módosítás a sidecarban)"),
        });
    }

    fn undo(&mut self) {
        let Some(d) = &mut self.doc else { return };
        let msg = match d.undo_edit() {
            Some(l) => {
                let left = d.src.map.pending();
                let tail = if left == 0 {
                    " — nincs több módosítás, a sidecar törölve, a fájl zárolása feloldva"
                        .to_owned()
                } else {
                    String::new()
                };
                format!("Visszavonva: {l}{tail}")
            }
            None if d.src.map.pending() > 0 => {
                "A legutóbbi véglegesítés előtti módosítások egyenként már nem vonhatók vissza \
                 (a „Sidecar elvetése” mind eldobja)"
                    .to_owned()
            }
            None => "Nincs mit visszavonni".to_owned(),
        };
        self.mark_search_stale();
        self.flash(msg);
    }

    fn redo(&mut self) {
        let Some(d) = &mut self.doc else { return };
        let msg = match d.redo_edit() {
            Some(l) => format!("Újra: {l}"),
            None => "Nincs mit újra végrehajtani".to_owned(),
        };
        self.mark_search_stale();
        self.flash(msg);
    }

    /// Ctrl+S: makes the sidecar durable, then (in editor mode, with a finished index) writes the
    /// in-place-writable modifications into the .json (E2).
    fn save_sidecar(&mut self) {
        let Some(d) = &self.doc else { return };
        let t = Instant::now();
        let flushed = d.flush_sidecar();
        if self.editing && d.commit_blocker().is_none() && self.export.is_none() {
            self.commit_in_place();
            return;
        }
        let msg = match flushed {
            Ok(true) => format!(
                "Sidecar lemezre írva ({:.1} ms) — a .json változatlan{}",
                t.elapsed().as_secs_f64() * 1000.0,
                d.commit_blocker()
                    .map_or(String::new(), |b| format!(" ({b})"))
            ),
            Ok(false) => "Nincs nem véglegesített módosítás".to_owned(),
            Err(e) => format!("A sidecar nem írható: {e}"),
        };
        self.flash(msg);
    }

    /// „Véglegesítés a .json-ba” ("Commit to .json", E2): classes A / D in place, with an undo
    /// journal.
    /// The change watcher does not report our own write as an external change (detached before,
    /// re-armed with the new fingerprint afterwards).
    fn commit_in_place(&mut self) -> bool {
        if self.export.is_some() {
            self.flash("Export közben nem írunk a .json-ba — várd meg a végét");
            return false;
        }
        // A running search would read the old bytes: stop it, the hits are stale.
        self.search.handle = None;
        self.mark_search_stale();
        let Some(d) = &mut self.doc else { return false };
        self.watch.unwatch();
        let r = d.commit_in_place();
        self.watch.watch(d.path.clone(), d.stamp);
        let pending = d.src.map.pending();
        match r {
            Ok(s) => {
                let head = if s.written == 0 {
                    "Helyben nem írható módosítás nincs".to_owned()
                } else {
                    format!(
                        "Mentve helyben ({:.1} ms, 0 GB másolás): {} szakasz, {}",
                        s.ms,
                        s.written,
                        human_bytes(s.bytes)
                    )
                };
                self.commit_note = (!s.remaining.is_empty()).then(|| {
                    let mut lines: Vec<String> = s
                        .remaining
                        .iter()
                        .take(5)
                        .map(|(p, why)| format!("{p}: {why}"))
                        .collect();
                    if s.remaining.len() > 5 {
                        lines.push(format!("… és még {}", s.remaining.len() - 5));
                    }
                    format!(
                        "A sidecarban maradt {} szakasz (a .json-ba még nem került): {}",
                        s.remaining.len(),
                        lines.join(" · ")
                    )
                });
                let tail = if pending == 0 {
                    " — minden a .json-ban, a sidecar törölve, a zár feloldva".to_owned()
                } else {
                    format!(" — {pending} szakasz a sidecarban maradt")
                };
                self.flash(format!("{head}{tail}"));
                true
            }
            Err(e) => {
                self.flash(format!("A véglegesítés nem sikerült: {e}"));
                false
            }
        }
    }

    /// „Véglegesítés a .json-ba” ("Commit to .json") button (E2 + E3): first everything writable in
    /// place (classes A / D / B); for the remaining grown spans the reflink fast path (if the
    /// volume
    /// supports block cloning), otherwise the tail-shift confirmation dialog. Ctrl+S does only the
    /// first step.
    fn finalize(&mut self) {
        if !self.commit_in_place() {
            return;
        }
        let Some(d) = &self.doc else { return };
        let left = d.src.map.pending();
        if left == 0 {
            return;
        }
        let Some(side) = d.edit.sidecar_path().map(std::path::Path::to_path_buf) else {
            return;
        };
        let dir = d
            .path
            .parent()
            .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
        if let Some(cluster) = jv_core::edit::reflink::probe(&dir)
            && self.finalize_reflink(cluster, &side)
        {
            return;
        }
        let Some(d) = &self.doc else { return };
        match jv_core::edit::shift::ShiftPlan::new(&d.src, jv_core::edit::shift::CHUNK) {
            Ok(plan) => {
                self.shift_offer = Some(ShiftOffer::new(
                    d.path.clone(),
                    side,
                    plan,
                    d.src.map.add.clone(),
                    left,
                ));
            }
            Err(e) => self.flash(format!(
                "A maradék nem írható a .json-ba: {e} — exportálással menthető"
            )),
        }
    }

    /// Class C fast path: `.jvnew` from clones + bridges → commit point in the sidecar → atomic
    /// swap
    /// → reopen (the view is kept). `false`: failed, the tail-shift offer may follow.
    fn finalize_reflink(&mut self, cluster: u64, side: &std::path::Path) -> bool {
        use jv_core::edit::reflink;
        let Some(d) = &mut self.doc else { return false };
        let path = d.path.clone();
        let out = reflink::new_path(&path);
        let t = Instant::now();
        #[cfg(windows)]
        let st = reflink::splice(&d.src, &path, &out, cluster, &reflink::BlockClone);
        #[cfg(not(windows))]
        let st: std::io::Result<reflink::SpliceStats> = {
            let _ = cluster;
            Err(std::io::Error::other("nincs blokk-klón"))
        };
        let st = match st {
            Ok(st) => st,
            Err(e) => {
                let _ = std::fs::remove_file(&out);
                self.flash(format!("A reflink nem sikerült ({e}) — farok-eltolás kell"));
                return false;
            }
        };
        let snap = d.snapshot();
        self.search.handle = None;
        self.mark_search_stale();
        self.watch.unwatch();
        self.doc = None; // mapping, lock, sidecar writer gone — before the rename
        let r = reflink::install(&path, side, st.new_len, false);
        let ok = self.open_with(path, Some(snap));
        match r {
            Ok(()) if ok => {
                self.commit_note = None;
                self.flash(format!(
                    "Reflink: {:.0} ms · {} írás · {} klón — a .json kész, sidecar törölve, zár feloldva",
                    t.elapsed().as_secs_f64() * 1000.0,
                    human_bytes(st.written),
                    human_bytes(st.cloned)
                ));
            }
            Ok(()) => {}
            Err(e) => self.flash(format!("A reflink-csere nem sikerült: {e}")),
        }
        true
    }

    /// Starts the confirmed tail shift: the document (mapping, lock, sidecar writer) is dropped and
    /// a
    /// background thread starts; on completion the file is reopened, keeping the view.
    fn start_shift(&mut self, o: ShiftOffer) {
        let path = o.path.clone();
        let snap = match &mut self.doc {
            Some(d) => Some(d.snapshot()),
            None => self.pending_snapshot.take(),
        };
        self.search.handle = None;
        self.mark_search_stale();
        self.watch.unwatch();
        self.dialog = None;
        self.doc = None;
        self.error = None;
        match crate::finalize::spawn(o, snap, self.ctx.clone()) {
            Ok(j) => self.shift_job = Some(j),
            Err(e) => {
                self.open_with(path, None);
                self.flash(format!("A farok-eltolás nem indítható: {e}"));
            }
        }
    }

    fn poll_shift(&mut self) {
        let Some(job) = &self.shift_job else { return };
        let Ok(r) = job.rx.try_recv() else { return };
        let Some(job) = self.shift_job.take() else {
            return;
        };
        let secs = job.started.elapsed().as_secs_f64();
        let path = job.path.clone();
        match r {
            Ok(()) => {
                if self.open_with(path, job.snap) {
                    self.commit_note = None;
                    self.flash(format!(
                        "Farok-eltolás: {} · {} eltolva — a .json kész, sidecar törölve, zár feloldva",
                        crate::finalize::secs(secs),
                        human_bytes(job.total)
                    ));
                }
            }
            Err(e) => {
                self.open_with(path, job.snap);
                self.error = Some(format!(
                    "A farok-eltolás megszakadt: {e} — a naplóból folytatható (Folytatás)"
                ));
            }
        }
    }

    /// E3 windows: confirmation / resume, progress, close protection.
    fn shift_windows(&mut self, ctx: &egui::Context) {
        if let Some(job) = &mut self.shift_job {
            if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                job.close_asked = true;
            }
            if crate::finalize::show_progress(ctx, job) {
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        let Some(o) = &self.shift_offer else { return };
        match crate::finalize::show_offer(ctx, o) {
            OfferChoice::None => {}
            OfferChoice::Keep => {
                let resume = o.resume.is_some();
                self.shift_offer = None;
                if !resume {
                    self.flash(
                        "A hosszabb lett értékek a sidecarban maradnak — a .json-hoz nem nyúltunk tovább",
                    );
                }
            }
            OfferChoice::SaveAs => {
                self.shift_offer = None;
                self.start_export();
            }
            OfferChoice::Start => {
                if let Some(o) = self.shift_offer.take() {
                    self.start_shift(o);
                }
            }
        }
    }

    /// Export / „Mentés másként” ("Save as"): writes the logical content on a background thread
    /// (`.tmp` → rename).
    fn start_export(&mut self) {
        let Some(d) = &self.doc else { return };
        if self.export.is_some() {
            return;
        }
        let stem = d
            .path
            .file_stem()
            .map_or_else(|| "export".to_owned(), |s| s.to_string_lossy().into_owned());
        let ext = d
            .path
            .extension()
            .map_or_else(|| "json".to_owned(), |s| s.to_string_lossy().into_owned());
        let Some(target) = rfd::FileDialog::new()
            .set_file_name(format!("{stem}.edited.{ext}"))
            .save_file()
        else {
            return;
        };
        let same = match (
            std::fs::canonicalize(&target),
            std::fs::canonicalize(&d.path),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => target == d.path,
        };
        if same {
            self.flash("Az eredeti fájlra nem exportálhatsz — a helyben írás az E2-ben érkezik");
            return;
        }
        let reader = match d.src.reader(&d.path) {
            Ok(r) => r,
            Err(e) => {
                self.flash(format!("Az export nem indítható: {e}"));
                return;
            }
        };
        let total = reader.total();
        let done = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (done2, cancel2, target2, ctx) = (
            Arc::clone(&done),
            Arc::clone(&cancel),
            target.clone(),
            self.ctx.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("jv-export".into())
            .spawn(move || {
                let mut last = Instant::now();
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    jv_core::edit::reader::export(reader, &target2, &cancel2, |n| {
                        done2.store(n, Ordering::Relaxed);
                        if last.elapsed() > Duration::from_millis(100) {
                            last = Instant::now();
                            ctx.request_repaint();
                        }
                    })
                }));
                let r = match r {
                    Ok(Ok(n)) => Ok(n),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("az export szál pánikolt".to_owned()),
                };
                let _ = tx.send(r);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => {
                self.export = Some(ExportJob {
                    target,
                    total,
                    done,
                    cancel,
                    rx,
                    started: Instant::now(),
                })
            }
            Err(e) => self.flash(format!("Az export nem indítható: {e}")),
        }
    }

    fn poll_export(&mut self) {
        let Some(job) = &self.export else { return };
        let Ok(r) = job.rx.try_recv() else { return };
        let msg = match r {
            Ok(n) => format!(
                "Exportálva: {} ({}, {:.1} s)",
                job.target.display(),
                human_bytes(n),
                job.started.elapsed().as_secs_f64()
            ),
            Err(e) => format!("Export sikertelen: {e}"),
        };
        self.export = None;
        self.flash(msg);
    }

    /// Orange bar for uncommitted modifications; conflict and lock notices; export progress.
    fn edit_banner(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &self.doc else { return };
        let pending = d.src.map.pending();
        let conflict = d.edit.conflict.clone().filter(|_| !self.conflict_hidden);
        let guard_error = d.edit.guard_error.clone();
        let sidecar = d.edit.sidecar_path().map(|p| p.display().to_string());
        let can_commit = match (d.commit_blocker(), self.export.is_some()) {
            (Some(b), _) => Some(b.to_owned()),
            (None, true) => Some("export folyamatban".to_owned()),
            (None, false) => None,
        };
        let note = self.commit_note.clone();
        if pending == 0 && conflict.is_none() && self.export.is_none() {
            return;
        }
        let mut export = false;
        let mut commit = false;
        let mut discard = false;
        let mut set_aside = false;
        let mut cancel_export = false;
        egui::Panel::top("edits").show(ui, |ui| {
            ui.add_space(2.0);
            if let Some(c) = &conflict {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!(
                            "A fájlhoz tartozó sidecar nem alkalmazható ({}): {}.",
                            c.path.display(),
                            c.reason
                        ),
                    );
                    set_aside = ui
                        .button("Sidecar félretétele (.bak)")
                        .on_hover_text("Átnevezi .jvedit.bak-ra; utána a fájl szerkeszthető")
                        .clicked();
                    if ui
                        .button("Megnyitás nélküle")
                        .on_hover_text("A sidecar a helyén marad; ebben a munkamenetben nem szerkeszthetsz")
                        .clicked()
                    {
                        self.conflict_hidden = true;
                    }
                });
            }
            if pending > 0 {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "● {} nem véglegesített módosítás (Sidecar) — A lemezen lévő .json még változatlan.",
                            group(pending as u64)
                        ))
                        .color(PENDING)
                        .strong(),
                    )
                    .on_hover_text(sidecar.unwrap_or_default());
                    commit = ui
                        .add_enabled(can_commit.is_none(), egui::Button::new("Véglegesítés a .json-ba"))
                        .on_hover_text(
                            "Az azonos hosszú / rövidülő értékek, a törlések, az NDJSON-sorok fájlvégi \
                             hozzáfűzése és a közeli whitespace-be kiférő hosszabb értékek helyben, \
                             undo-naplóval íródnak a .json-ba (Ctrl+S: csak ez a lépés). A maradék \
                             hosszabb értékekhez reflink (ReFS / Dev Drive), különben megerősítés után \
                             farok-eltolás.",
                        )
                        .on_disabled_hover_text(can_commit.unwrap_or_default())
                        .clicked();
                    export = ui
                        .add_enabled(self.export.is_none(), egui::Button::new("Exportálás…"))
                        .on_hover_text("A módosított tartalom kiírása új fájlba (Mentés másként)")
                        .clicked();
                    discard = ui
                        .button("Sidecar elvetése…")
                        .on_hover_text("Minden nem véglegesített módosítás eldobása; a .json zárolása feloldódik")
                        .clicked();
                });
                if let Some(g) = &guard_error {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {g}"));
                }
                if let Some(n) = &note {
                    ui.label(RichText::new(n).color(PENDING));
                }
            }
            if let Some(job) = &self.export {
                ui.horizontal(|ui| {
                    let n = job.done.load(Ordering::Relaxed);
                    let frac = n as f32 / job.total.max(1) as f32;
                    let secs = job.started.elapsed().as_secs_f64().max(0.001);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(240.0)
                            .text(format!(
                                "Export: {:.0} % · {:.0} MB/s",
                                frac * 100.0,
                                n as f64 / secs / 1e6
                            )),
                    );
                    cancel_export = ui.button("Megszakítás").clicked();
                });
            }
            ui.add_space(2.0);
        });
        if cancel_export && let Some(j) = &self.export {
            j.cancel.store(true, Ordering::Relaxed);
        }
        if export {
            self.start_export();
        }
        if commit {
            self.finalize();
        }
        if discard {
            self.confirm_discard = true;
        }
        if set_aside && let Some(d) = &mut self.doc {
            match d.discard_sidecar() {
                Ok(()) => {
                    self.flash("A sidecar félretéve (.jvedit.bak)");
                    self.reload();
                }
                Err(e) => self.flash(format!("A sidecar nem tehető félre: {e}")),
            }
        }
    }

    fn show_dialogs(&mut self, ctx: &egui::Context) {
        if let (Some(dlg), Some(d)) = (&mut self.dialog, &mut self.doc) {
            match dlg.show(ctx, d) {
                DialogResult::Open => {}
                DialogResult::Cancelled => self.dialog = None,
                DialogResult::Committed(labels) => {
                    self.dialog = None;
                    self.mark_search_stale();
                    self.flash(format!("{} — Ctrl+Z: visszavonás", labels.join("; ")));
                }
            }
        }
        if self.confirm_discard {
            let n = self.doc.as_ref().map_or(0, |d| d.src.map.pending());
            let mut close = false;
            let mut go = false;
            egui::Window::new("Sidecar elvetése")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "Elveted a(z) {} nem véglegesített módosítást?",
                        group(n as u64)
                    ));
                    ui.label(
                        "A sidecar törlődik, a zárolás feloldódik. A .json-ba már beírt (véglegesített) \
                         módosításokat ez nem érinti.",
                    );
                    ui.label(RichText::new("Ez nem vonható vissza.").strong());
                    ui.horizontal(|ui| {
                        go = ui.button("Elvetés").clicked();
                        close = ui.button("Mégse").clicked();
                    });
                });
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                close = true;
            }
            if go && let Some(d) = &mut self.doc {
                let r = d.discard_sidecar();
                self.confirm_discard = false;
                match r {
                    Ok(()) => {
                        // The view (expanded branches, position) is kept; the content is the
                        // original.
                        self.reload();
                        self.flash(format!(
                            "{} módosítás elvetve — a sidecar törölve",
                            group(n as u64)
                        ));
                    }
                    Err(e) => self.flash(format!("Az elvetés nem sikerült: {e}")),
                }
            } else if close {
                self.confirm_discard = false;
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Megnyitás…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter(
                        "JSON / NDJSON",
                        &["json", "jsonl", "ndjson", "ldjson", "txt", "log"],
                    )
                    .add_filter("Minden fájl", &["*"])
                    .pick_file()
            {
                self.open(p);
            }
            // No emoji in the toolbar: a missing glyph on the FIRST frame loads a system emoji font
            // (system_fonts), which delayed the first rows by 3–6 ms (measured, since F5).
            if ui
                .add_enabled(
                    self.last_path.is_some(),
                    egui::Button::new("Újratöltés"),
                )
                .on_hover_text("F5 — a fájl újraolvasása; a kinyitott ágak, a kijelölés és a pozíció megmarad")
                .clicked()
            {
                self.reload();
            }
            ui.separator();
            let has_doc = self.doc.is_some();
            if ui
                .add_enabled(has_doc, egui::Button::new("Kinyit"))
                .on_hover_text("A kijelölt (vagy a gyökér) alatt, max. 10 000 konténer / 5 szint")
                .clicked()
                && let Some(d) = &mut self.doc
            {
                let p = d.view.selected.clone().unwrap_or_else(|| vec![0]);
                let n = d.expand_all(&p, 10_000, 5);
                self.flash(format!("{} konténer kinyitva", group(n as u64)));
            }
            if ui
                .add_enabled(has_doc, egui::Button::new("Összecsuk"))
                .on_hover_text("Mindent összecsuk")
                .clicked()
                && let Some(d) = &mut self.doc
            {
                d.collapse_all();
            }
            if ui
                .add_enabled(has_doc, egui::Button::new("Keresés"))
                .on_hover_text("Ctrl/Cmd + F")
                .clicked()
            {
                self.search.open = true;
                self.search.focus = true;
            }
            ui.separator();
            if ui
                .add_enabled(has_doc, egui::Button::selectable(self.editing, "Szerkesztés"))
                .on_hover_text(
                    "Ctrl+E — szerkesztő mód. Enter / F2: szerkesztés, Insert: új elem utána, \
                     Shift+Insert: új elem a konténer elejére, Delete: törlés, Ctrl+Z / Ctrl+Y: \
                     visszavonás / újra, Ctrl+S: a sidecar lemezre írása. A módosítások a \
                     <fájl>.jvedit sidecarba kerülnek, a .json érintetlen marad. Olvasó módban \
                     semmi nem módosul, és a fájl nincs zárolva.",
                )
                .clicked()
            {
                self.toggle_editing();
            }
            if self.editing
                && let Some(d) = &self.doc
            {
                let (u, r) = (d.src.map.pending() > 0, d.src.map.can_redo());
                if ui
                    .add_enabled(u, egui::Button::new("↶"))
                    .on_hover_text(format!(
                        "Visszavonás (Ctrl+Z){}",
                        d.src.map.last_label().map_or(String::new(), |l| format!(": {l}"))
                    ))
                    .clicked()
                {
                    self.undo();
                }
                if ui
                    .add_enabled(r, egui::Button::new("↷"))
                    .on_hover_text("Újra (Ctrl+Y)")
                    .clicked()
                {
                    self.redo();
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.dark {
                    "Világos téma"
                } else {
                    "Sötét téma"
                };
                if ui.button(label).clicked() {
                    self.dark = !self.dark;
                    ui.ctx().set_theme(if self.dark {
                        ThemePreference::Dark
                    } else {
                        ThemePreference::Light
                    });
                }
                // F11: pread mode (no mmap) — takes effect from the next open.
                let resp = ui
                    .add_enabled(!self.force_pread, egui::Checkbox::new(&mut self.prefer_pread, "mmap nélkül"))
                    .on_hover_text(
                        "Pozicionált olvasás kis lapcache-sel. A fájlt nem tartja mappelve: más program \
                         csonkíthatja / törölheti, hálózati meghajtón is megbízható. Kicsit lassabb navigáció. \
                         A következő megnyitástól érvényes (parancssorból: --no-mmap).",
                    );
                if resp.changed() {
                    self.flash("A beállítás a következő megnyitástól érvényes");
                }
            });
        });
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let mut start = false;
        let mut nav: Option<bool> = None;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label("Keresés:");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.search.text)
                    .desired_width(320.0)
                    .hint_text("kulcs vagy érték…"),
            );
            if self.search.focus {
                resp.request_focus();
                self.search.focus = false;
            }
            self.search.has_focus = resp.has_focus();
            if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let same = self.search.query.as_ref().is_some_and(|q| {
                    q.text == self.search.text && q.case_insensitive == self.search.case_insensitive
                });
                if same && !self.search.hits.is_empty() {
                    nav = Some(!ui.input(|i| i.modifiers.shift));
                } else {
                    start = true;
                }
                self.search.focus = true;
            }
            ui.toggle_value(&mut self.search.case_insensitive, "Aa")
                .on_hover_text("ASCII kis/nagybetű-érzéketlen");
            if ui.button("Keres").clicked() {
                start = true;
            }
            if ui
                .add_enabled(!self.search.hits.is_empty(), egui::Button::new("< Előző"))
                .clicked()
            {
                nav = Some(false);
            }
            if ui
                .add_enabled(
                    !self.search.hits.is_empty(),
                    egui::Button::new("Következő >"),
                )
                .clicked()
            {
                nav = Some(true);
            }
            let s = &self.search;
            let info = if s.query.is_none() {
                String::new()
            } else {
                let cur = s.current.map_or("–".into(), |c| group(c as u64 + 1));
                let capped = if s.total > s.hits.len() as u64 {
                    format!(" (az első {} navigálható)", group(s.hits.len() as u64))
                } else {
                    String::new()
                };
                let progress = match (&self.doc, s.done) {
                    (Some(d), false) if !d.src.is_empty() => format!(
                        " · keresés… {:.0} %",
                        s.scanned as f64 * 100.0 / d.src.len() as f64
                    ),
                    _ => s
                        .elapsed
                        .map_or(String::new(), |e| format!(" · {} ms", e.as_millis())),
                };
                format!("{cur} / {} találat{capped}{progress}", group(s.total))
            };
            ui.label(info);
            if let Some(m) = &self.search.message {
                ui.colored_label(ui.visuals().warn_fg_color, m);
            }
            if self.search.stale {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "A tartalom megváltozott (újratöltés / szerkesztés) — a korábbi találatok elavultak.",
                );
                if ui.button("Újrakeresés").clicked() {
                    start = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Bezár").on_hover_text("Esc").clicked() {
                    close = true;
                }
            });
        });
        // F10: hit context on its own line (so the hit is not cut off even in a narrow window).
        ui.horizontal(|ui| {
            if let Some((pre, hit, post)) = &self.search.context {
                let mono = egui::FontId::monospace(12.0);
                let dim = ui.visuals().weak_text_color();
                let mut job = egui::text::LayoutJob::default();
                let fmt = |color, bg| egui::TextFormat {
                    font_id: mono.clone(),
                    color,
                    background: bg,
                    ..Default::default()
                };
                job.append(
                    &format!("…{pre}"),
                    0.0,
                    fmt(dim, egui::Color32::TRANSPARENT),
                );
                job.append(
                    hit,
                    0.0,
                    fmt(
                        ui.visuals().strong_text_color(),
                        ui.visuals().selection.bg_fill,
                    ),
                );
                job.append(
                    &format!("{post}…"),
                    0.0,
                    fmt(dim, egui::Color32::TRANSPARENT),
                );
                ui.label(job)
                    .on_hover_text("A találat környezete a fájlban");
            }
        });
        if start {
            self.start_search();
        }
        if let Some(f) = nav {
            self.next_hit(f);
        }
        if close || (self.search.has_focus && ui.input(|i| i.key_pressed(Key::Escape))) {
            self.search.open = false;
            self.search.handle = None;
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let mem = self.sample_memory(false);
        let peak = self.peak_ws;
        let mut jump_error: Option<u64> = None;
        ui.horizontal(|ui| {
            if let Some(d) = &self.doc {
                let name = d.path.file_name().map_or_else(|| d.path.display().to_string(), |n| n.to_string_lossy().into_owned());
                ui.label(RichText::new(name).strong());
                ui.label(human_bytes(d.src.len()));
                ui.label(match d.skel.format {
                    jv_core::Format::Json => "JSON",
                    jv_core::Format::Ndjson => "NDJSON",
                });
                let (mode, tip) = match (d.src.mode(), d.src.fallback_reason()) {
                    (Mode::Mmap, _) => ("mmap", "Memóriába mappelt fájl (alapértelmezett)".to_owned()),
                    (Mode::Pread, Some(r)) => ("pread (fallback)", r.to_owned()),
                    (Mode::Pread, None) => ("pread", "Pozicionált olvasás 4 MiB-os lapcache-sel (mmap nélkül)".to_owned()),
                };
                ui.label(RichText::new(mode).weak()).on_hover_text(tip);
                ui.separator();
                let flash = self
                    .status
                    .as_ref()
                    .filter(|(_, at)| at.elapsed() < Duration::from_secs(4))
                    .map(|(m, _)| m.clone());
                let root_n = d.ix().root_children();
                let elems = if d.skel.format == jv_core::Format::Ndjson {
                    format!("{} sor", group(root_n))
                } else {
                    let top = d.skel.containers.get(1).filter(|c| c.parent == 0).and_then(|_| d.ix().container(1)).map(|c| c.child_count);
                    top.map_or_else(|| format!("{} top-level érték", group(root_n)), |n| format!("{} elem a gyökérben", group(n)))
                };
                // While indexing, a fresh message takes the place of the (still growing) element
                // count.
                if !(d.indexing() && flash.is_some()) {
                    ui.label(elems);
                    ui.separator();
                }
                if d.indexing() {
                    let pct = d.skel.indexed_until as f64 * 100.0 / d.src.len().max(1) as f64;
                    ui.add(egui::ProgressBar::new((pct / 100.0) as f32).desired_width(120.0).text(format!("index {pct:.0} %")));
                    // A message from a reopen after a commit (reflink / tail shift) must stay
                    // visible during
                    // reindexing too.
                    if let Some(m) = &flash {
                        let max = (ui.available_width() - 560.0).max(120.0);
                        ui.add_sized(
                            [max, ui.spacing().interact_size.y],
                            egui::Label::new(RichText::new(m).italics()).truncate(),
                        )
                        .on_hover_text(m);
                    }
                } else if let Some(m) = &flash {
                    // Fresh feedback (e.g. „Mentve helyben …” ("Saved in place …")) replaces the
                    // static metrics;
                    // room is left for the RAM / UI labels on the right.
                    let max = (ui.available_width() - 560.0).max(120.0);
                    ui.add_sized(
                        [max, ui.spacing().interact_size.y],
                        egui::Label::new(RichText::new(m).italics()).truncate(),
                    )
                    .on_hover_text(m);
                } else if let Some(t) = d.indexed_after {
                    ui.label(format!("index kész: {:.2} s", t.as_secs_f64()));
                }
                if flash.is_none() && let Some(t) = d.first_rows_after {
                    ui.label(format!("első sorok: {} ms", t.as_millis()));
                }
                if let Some(e) = &d.index_error {
                    ui.colored_label(ui.visuals().error_fg_color, format!("index hiba: {e}"));
                }
                if d.skel.error_count > 0 {
                    let first = d.skel.errors.first().copied();
                    let label = format!("(!) {} hiba", group(d.skel.error_count));
                    let hover = first.map_or(String::new(), |e| {
                        let line = d.skel.line_of(&d.src.base, e.offset).map_or(String::new(), |l| format!("{}. sor, ", l + 1));
                        format!("Első: {}{} — kattints az ugráshoz", line, e)
                    });
                    if ui.add(egui::Button::new(RichText::new(label).color(ui.visuals().error_fg_color))).on_hover_text(hover).clicked() {
                        // Error offsets are original offsets: translate them to logical ones in an
                        // edited document.
                        jump_error = first.map(|e| d.ix().logical_of_orig(e.offset));
                    }
                }
            } else {
                ui.label("Húzz ide egy JSON / NDJSON fájlt, vagy nyomd meg a Megnyitás gombot.");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some((ws, private)) = mem {
                    ui.label(format!("RAM: {} (csúcs {}) · privát {}", human_bytes(ws), human_bytes(peak), human_bytes(private)))
                        .on_hover_text("Working set / RSS: a mmap-elt fájl éppen érintett lapjait is tartalmazza (megosztott, az OS bármikor visszaveheti). Privát: a folyamat saját allokációi.");
                }
                ui.label(format!("UI: {:.1} ms", self.last_frame_cpu.as_secs_f64() * 1000.0)).on_hover_text("Az utolsó képkocka CPU-ideje (felület felépítése)");
                if let Some(t) = self.first_frame_after {
                    ui.label(format!("indulás: {} ms", t.as_millis())).on_hover_text("Folyamatindítástól az első képkockáig");
                }
                if self.doc.is_none()
                    && let Some((m, at)) = &self.status
                    && at.elapsed() < Duration::from_secs(4)
                {
                    ui.add(egui::Label::new(RichText::new(m).italics()).truncate());
                }
            });
        });
        if let (Some(off), Some(d)) = (jump_error, &mut self.doc)
            && let Err(e) = d.jump_to_offset(off)
        {
            self.flash(e);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        let ctx = ui.ctx().clone();
        if self.first_frame_after.is_none() {
            self.first_frame_after = Some(self.t0.elapsed());
        }
        // Drag & drop
        let dropped: Option<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(p) = dropped {
            self.open(p);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) && self.doc.is_some() {
            self.search.open = true;
            self.search.focus = true;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O))
            && let Some(p) = rfd::FileDialog::new().pick_file()
        {
            self.open(p);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5)) {
            self.reload();
        }
        let modal = self.dialog.is_some()
            || self.confirm_discard
            || self.shift_offer.is_some()
            || self.shift_job.is_some();
        if !modal && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::E)) {
            self.toggle_editing();
        }
        if !modal && !self.search.has_focus {
            let (redo, undo, save) = ctx.input_mut(|i| {
                (
                    i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
                        || i.consume_key(Modifiers::COMMAND, Key::Y),
                    i.consume_key(Modifiers::COMMAND, Key::Z),
                    i.consume_key(Modifiers::COMMAND, Key::S),
                )
            });
            if self.editing && undo {
                self.undo();
            }
            if self.editing && redo {
                self.redo();
            }
            if save {
                self.save_sidecar();
            }
        }
        self.poll_export();
        self.poll_shift();
        // Change watching: the thread checks every 1.5 s while focused and wakes us only on change;
        // without focus it sleeps. Here we only report focus and pick up the result.
        self.watch.set_focused(ctx.input(|i| i.focused));
        if let Some(st) = self.watch.take() {
            self.on_file_state(st);
        }
        if self.search.open
            && !self.search.has_focus
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F3))
        {
            self.next_hit(true);
        }

        let mut busy = false;
        if let Some(d) = &mut self.doc {
            d.pump();
            busy |= d.indexing();
            if d.restoring() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.pump_search();
        busy |= self.search.handle.is_some() || self.export.is_some() || self.shift_job.is_some();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui);
            ui.add_space(2.0);
        });
        if let Some((kind, text)) = self.notice.clone() {
            let mut reload = false;
            let mut hide = false;
            egui::Panel::top("notice").show(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let color = match kind {
                        NoticeKind::Changed => ui.visuals().warn_fg_color,
                        _ => ui.visuals().error_fg_color,
                    };
                    ui.colored_label(color, text);
                    let label = match kind {
                        NoticeKind::Changed => "Újratöltés (F5)",
                        _ => "Újrapróbálás (F5)",
                    };
                    reload = ui.button(label).clicked();
                    hide = ui.button("Elrejtés").clicked();
                });
                ui.add_space(2.0);
            });
            if hide {
                self.notice = None;
                self.muted.push(kind);
            }
            if reload {
                self.reload();
            }
        }
        self.edit_banner(ui);
        if self.search.open && self.doc.is_some() {
            egui::Panel::top("search").show(ui, |ui| {
                ui.add_space(2.0);
                self.search_bar(ui);
                ui.add_space(2.0);
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(2.0);
            self.status_bar(ui);
            ui.add_space(2.0);
        });
        let pal = palette(ui.visuals().dark_mode);
        let keyboard = !self.search.has_focus && !modal;
        let editing = self.editing;
        let mut actions = Vec::new();
        egui::CentralPanel::default()
            // Without a fill, eframe's fixed dark clear color would show through even in the light
            // theme.
            .frame(egui::Frame::NONE.fill(ui.visuals().panel_fill))
            .show(ui, |ui| {
                if let Some(err) = &self.error {
                    let mut retry = false;
                    ui.horizontal(|ui| {
                        ui.colored_label(ui.visuals().error_fg_color, err);
                        if self.doc.is_none() && self.last_path.is_some() {
                            retry = ui.button("Újrapróbálás (F5)").clicked();
                        }
                    });
                    if retry {
                        self.reload();
                    }
                }
                match &mut self.doc {
                    // F2: non-text (binary / UTF-16) file — a clear message instead of 200 000
                    // errors.
                    Some(d) if d.content != Content::Text && !d.indexing() && d.indexed_after.is_none() => {
                        let what = match d.content {
                            Content::Utf16Le => "UTF-16LE kódolású szöveg",
                            Content::Utf16Be => "UTF-16BE kódolású szöveg",
                            _ => "bináris tartalom (NUL-bájtok / vezérlőkarakterek)",
                        };
                        let mut start = false;
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() / 3.0);
                            ui.heading("Ez a fájl nem UTF-8 JSON");
                            ui.label(format!("Az első 8 KiB alapján: {what}."));
                            if matches!(d.content, Content::Utf16Le | Content::Utf16Be) {
                                ui.label("Konvertáld UTF-8-ra (pl. PowerShell: Get-Content x.json | Set-Content -Encoding utf8 y.json).");
                            }
                            ui.add_space(8.0);
                            start = ui.button("Megnyitás mégis (szövegként)").clicked();
                        });
                        if start && let Err(e) = d.start_index() {
                            self.error = Some(e.to_string());
                        }
                    }
                    Some(d) => actions = d.show_tree(ui, &pal, keyboard, editing),
                    None => {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new(
                                    "Húzz ide egy JSON / NDJSON fájlt (Ctrl/Cmd + O: megnyitás)",
                                )
                                .size(16.0)
                                .color(pal.dim),
                            );
                        });
                    }
                }
            });
        self.handle_actions(&ctx, actions);
        self.show_dialogs(&ctx);
        self.shift_windows(&ctx);

        if let Some(mut m) = self.measure.take() {
            m.step(self, &ctx);
            self.measure = Some(m);
            ctx.request_repaint();
        } else if busy {
            // Background threads wake the UI themselves on every event; this is just a safety
            // heartbeat.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.last_frame_cpu = frame_start.elapsed();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "dark", &self.dark);
        eframe::set_value(storage, "pread", &self.prefer_pread);
    }

    /// The window clear color follows the theme (fixed dark by default).
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}
