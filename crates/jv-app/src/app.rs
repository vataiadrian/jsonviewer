use crate::actions::{Cmd, tip};
use crate::doc::{CLIPBOARD_LIMIT, OpenDoc};
use crate::edit_ui::{DialogResult, EditDialog};
use crate::editing::{Structure, is_dirty, structure};
use crate::finalize::{OfferChoice, ShiftJob, ShiftOffer};
use crate::measure::Measure;
use crate::query::{Planning, Purpose, QueryUi, ReadyMutation, Replacement, edit_key};
use crate::restore::Snapshot;
use crate::save_ui::{After, Choice, SaveJob};
use crate::tree::{TreeAction, palette};
use crate::util::{count, group, human_bytes, memory};
use crate::watch::{FileState, FileWatch, WATCH_INTERVAL};
use eframe::egui::{self, Key, Modifiers, RichText, ThemePreference};
use jv_core::CoreError;
use jv_core::edit::format::{FormatError, FormatOptions, FormatStats};
use jv_core::edit::ops::Op;
use jv_core::jq::proto::Mode as JqMode;
use jv_core::search::{
    Scope, SearchEvent, SearchHandle, SearchQuery, spawn_search, spawn_search_in,
};
use jv_core::source::{Content, Mode};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Orange: marks unsaved changes.
const PENDING: egui::Color32 = egui::Color32::from_rgb(0xF0, 0x8C, 0x1A);

/// State of a background export ("Save as").
struct ExportJob {
    target: PathBuf,
    total: u64,
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: std::sync::mpsc::Receiver<Result<u64, String>>,
    started: Instant,
}

/// Format Document formats a document up to this size in memory (the result goes into the add
/// buffer); a bigger one streams into the spill file beside it, so any size works.
pub const FORMAT_IN_MEMORY: u64 = 8 * 1024 * 1024;
/// Largest in-memory result (pretty-printing a minified document can triple it).
const FORMAT_MEMORY_LIMIT: u64 = 64 * 1024 * 1024;

/// Where Format Document's result is.
enum Formatted {
    Memory(Vec<u8>),
    Spill(jv_core::edit::map::SpillSpan),
}

/// State of a background Format Document.
struct FormatJob {
    /// The document it formats (`opened_at` of [`OpenDoc`]): another one gets nothing.
    doc: Instant,
    total: u64,
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: std::sync::mpsc::Receiver<Result<(Option<Formatted>, FormatStats), FormatError>>,
    started: Instant,
}

/// Whether the document's first line break is CRLF (Format Document keeps the file's line ends).
fn crlf_document(d: &OpenDoc) -> bool {
    let head = d.src.read_range(0, d.src.len().min(1 << 20));
    head.iter()
        .position(|&b| b == b'\n')
        .is_some_and(|i| i > 0 && head.get(i - 1) == Some(&b'\r'))
}

/// Default read mode. Unix: pread — a file truncated by another program while it is mapped
/// kills the process with SIGBUS, and there is no Rust-safe way to recover from it; pread costs
/// next to nothing here (measured on Linux: 102 ms open, 7.78 ms scroll frames). Windows: mmap —
/// Windows refuses to truncate a mapped file (ERROR_USER_MAPPED_FILE), so there is no such risk.
const PREAD_DEFAULT: bool = cfg!(unix);
/// The Unix key is new, so an older stored `false` (from when mmap was the default everywhere)
/// doesn't keep the risky mode.
const TEXT_VIEW_KEY: &str = "text_view";
const INLINE_KEY: &str = "text_inline";
const MINIMAP_OFF_KEY: &str = "minimap_off";
const PREAD_KEY: &str = if cfg!(unix) { "pread_unix" } else { "pread" };

const MMAP_HELP: &str = if cfg!(unix) {
    "Positioned reads (pread) with a small page cache — the default here. Unticked, the file is \
     memory-mapped: navigation is a little faster, but if another program truncates the file while \
     it is open, the app is killed by SIGBUS. Takes effect from the next open (command line: \
     --mmap / --no-mmap)."
} else {
    "Positioned reads with a small page cache. The file is not kept mapped: other programs can \
     truncate / delete it, and it is reliable on network drives too. Slightly slower navigation. \
     Takes effect from the next open (command line: --no-mmap / --mmap)."
};

pub struct Args {
    pub file: Option<PathBuf>,
    pub measure_out: Option<PathBuf>,
    pub measure_search: Option<String>,
    /// `--mutate FILTER` (measure mode): a whole-file mutation, applied and undone.
    pub measure_mutate: Option<String>,
    pub screenshot: Option<PathBuf>,
    /// `--no-mmap`: pread mode (ARCHITECTURE.md §4) for this run.
    pub no_mmap: bool,
    /// `--mmap`: memory-mapped mode for this run (on Unix only by explicit request).
    pub mmap: bool,
    /// `--export OUTPUT|-`: headless materialization (including the sidecar), no GUI.
    pub export: Option<std::ffi::OsString>,
}

/// Store the offsets of this many hits (80 KB); the count keeps going beyond that.
const MAX_HITS: usize = 10_000;
/// A search made stale by an edit or a reload runs again once the changes pause this long.
const RERUN_DELAY: Duration = Duration::from_millis(400);

/// What the search bar searches in (the [`Scope`] without its value text).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScopeUi {
    #[default]
    All,
    Keys,
    Values,
    Pair,
}

impl ScopeUi {
    const ALL: [(ScopeUi, &'static str, &'static str); 4] = [
        (
            ScopeUi::All,
            "All",
            "Anywhere: keys, values and structure (e.g. \"email\":)",
        ),
        (ScopeUi::Keys, "Key", "Only inside object keys"),
        (
            ScopeUi::Values,
            "Value",
            "Only inside values: strings that are not keys, numbers, true / false / null",
        ),
        (
            ScopeUi::Pair,
            "Key=Value",
            "Members whose key is exactly the given key and whose value (string, number, true / false / null) contains the given text; one hit per member. Empty value: any value. Array elements are not member values",
        ),
    ];
}

#[derive(Default)]
pub struct SearchUi {
    pub open: bool,
    pub text: String,
    /// The value half of a Key=Value search (`text` is the key then).
    pub value_text: String,
    pub scope: ScopeUi,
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
    /// Context of the current hit (before, hit, after), ARCHITECTURE.md §8.
    pub context: Option<(String, String, String)>,
    /// After a reload: the previous hits (offsets) are stale, the search must be rerun.
    pub stale: bool,
    /// When the content last changed under the search (it reruns after [`RERUN_DELAY`]).
    pub stale_since: Option<Instant>,
    /// The search was rerun by the app (not asked for): its first hit does not move the cursor.
    pub quiet: bool,
}

impl SearchUi {
    /// The query the bar currently describes.
    pub fn query(&self) -> SearchQuery {
        SearchQuery {
            text: self.text.clone(),
            case_insensitive: self.case_insensitive,
            scope: match self.scope {
                ScopeUi::All => Scope::All,
                ScopeUi::Keys => Scope::Keys,
                ScopeUi::Values => Scope::Values,
                ScopeUi::Pair => Scope::Pair {
                    value: self.value_text.clone(),
                },
            },
        }
    }
}

/// Change-watcher notice (ARCHITECTURE.md §9.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Changed,
    Missing,
    Unreadable,
}

/// Whether an open failed only because another process holds the file (sharing or lock
/// violation on Windows). Such a lock is often momentary: a killed process's handles and byte
/// range locks are released by the system some time after it has ended.
/// The empty window: what the app does and the few keys worth knowing first. Returns the
/// command of a clicked button.
fn welcome(ui: &mut egui::Ui, dim: egui::Color32) -> Option<Cmd> {
    use crate::actions::shortcut;
    let mut picked = None;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 4.0 - 40.0).max(8.0));
        ui.label(
            RichText::new("Drop a JSON / NDJSON file here")
                .size(18.0)
                .color(dim),
        );
        ui.add_space(10.0);
        if ui
            .button(format!(
                "Open a file… ({})",
                shortcut(Cmd::Open).unwrap_or_default()
            ))
            .clicked()
        {
            picked = Some(Cmd::Open);
        }
        ui.add_space(18.0);
        let tips = [
            (Cmd::Palette, "every command, searchable by name"),
            (Cmd::Shortcuts, "all keyboard shortcuts"),
            (Cmd::Query, "jq filters, with examples to start from"),
            (Cmd::Search, "find text in keys and values"),
        ];
        for (cmd, what) in tips {
            let keys = shortcut(cmd).unwrap_or_default();
            let b = ui.add(
                egui::Button::new(RichText::new(format!("{keys}  {what}")).color(dim)).frame(false),
            );
            if b.clicked() {
                picked = Some(cmd);
            }
        }
    });
    picked
}

pub fn is_locked_error(e: &CoreError) -> bool {
    #[cfg(windows)]
    const LOCKED: &[i32] = &[32, 33]; // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    #[cfg(not(windows))]
    const LOCKED: &[i32] = &[];
    matches!(e, CoreError::Io(io) if io.raw_os_error().is_some_and(|c| LOCKED.contains(&c)))
}

/// How long an open waits for a momentary lock to go away before reporting it.
const OPEN_LOCK_WAIT: Duration = Duration::from_millis(1500);

/// Runs `open` again while it fails with [`is_locked_error`], for at most [`OPEN_LOCK_WAIT`].
fn retry_while_locked<T>(mut open: impl FnMut() -> Result<T, CoreError>) -> Result<T, CoreError> {
    let t = Instant::now();
    loop {
        match open() {
            Err(e) if is_locked_error(&e) && t.elapsed() < OPEN_LOCK_WAIT => {
                std::thread::sleep(Duration::from_millis(100));
            }
            r => return r,
        }
    }
}

/// Human-readable message for an open error (locked / half-written / vanished file).
pub fn describe_open_error(e: &CoreError) -> String {
    if let CoreError::Io(io) = e {
        if io.kind() == std::io::ErrorKind::NotFound {
            return "file not found (deleted or renamed?)".into();
        }
        if is_locked_error(e) {
            return "the file is locked by another program (save in progress?)".into();
        }
        if io.kind() == std::io::ErrorKind::PermissionDenied {
            return "access denied (locked by another program, or being deleted)".into();
        }
    }
    e.to_string()
}

/// The one message for a copy over the clipboard limit (a node, or a text selection).
fn not_copied(n: u64, node: bool) -> String {
    format!(
        "Not copied: the {} is about {}, the clipboard limit is {}{}",
        if node { "value" } else { "selection" },
        human_bytes(n),
        human_bytes(CLIPBOARD_LIMIT),
        if node {
            " (right-click: Save subtree to file…)"
        } else {
            ""
        }
    )
}

pub struct App {
    pub t0: Instant,
    ctx: egui::Context,
    pub first_frame_after: Option<Duration>,
    pub doc: Option<OpenDoc>,
    pub error: Option<String>,
    pub status: Option<(String, Instant)>,
    pub dark: bool,
    /// The window title last sent (see `sync_title`).
    title: String,
    /// The text view was drawn last: the tree follows its cursor when shown again.
    was_text: bool,
    /// Text view instead of the tree (Ctrl+2 / Ctrl+1; persisted, text by default).
    pub text_view: bool,
    /// Text view: short leaf containers on one line (persisted, on by default).
    pub inline: bool,
    /// Text view: the minimap hidden (its context menu; persisted, shown by default). Every
    /// document's text view follows it.
    pub minimap_off: bool,
    /// User setting: pread mode instead of mmap (persisted; default per platform, see
    /// [`PREAD_DEFAULT`]). `--no-mmap` / `--mmap` override it for one run.
    pub prefer_pread: bool,
    force_pread: bool,
    force_mmap: bool,
    /// The mapped file shrank on disk while open (Unix): pread for the rest of the session.
    session_pread: bool,
    pub search: SearchUi,
    /// "Query (jq)" panel (Ctrl+J).
    pub query: QueryUi,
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
    /// "Hide": a notice of that kind does not come back until the next open (with an
    /// active log it would otherwise return every 1.5 s).
    muted: Vec<NoticeKind>,
    /// The text view's "Formatted" mode: pretty-printed and read-only. `None`: automatic (on
    /// for a one-line, minified file, see [`Self::one_line`]). Reset when another file opens.
    pub formatted: Option<bool>,
    /// The open file is one long line (minified): the automatic choice for `formatted`.
    one_line: bool,
    /// Something was typed into the formatted (read-only) view: offer the real bytes.
    pub formatted_hint: bool,
    /// "Save changes to X?" is open, with what runs after the answer.
    pub unsaved_prompt: Option<After>,
    /// The running save (the document is closed meanwhile).
    pub save: Option<SaveJob>,
    /// A planned save waits for "drop the undo history?" to be answered.
    undo_warning: Option<(
        crate::save_ui::engine::SaveInput,
        crate::save_ui::engine::SavePlan,
        After,
    )>,
    /// The last save failed: shown until dismissed.
    pub save_error: Option<String>,
    /// The document's edit history while a save runs (moved onto the new file afterwards).
    save_history: Option<jv_core::edit::EditMap>,
    /// Crash recovery: unsaved changes were restored from the sidecar at open (Keep / Discard).
    pub restored: Option<Restored>,
    /// The next open is a reopen of our own (after a save or a cancelled save): a sidecar it
    /// finds holds this session's changes, not a crash's.
    quiet_reopen: bool,
    /// A window close was sent (after the unsaved changes were dealt with).
    pub closing: bool,
    dialog: Option<EditDialog>,
    confirm_discard: bool,
    /// The inapplicable-sidecar bar is hidden ("Open without it").
    conflict_hidden: bool,
    export: Option<ExportJob>,
    format_job: Option<FormatJob>,
    /// Note from the last commit (or recovery) shown in the orange bar: what stayed in the sidecar
    /// and why.
    commit_note: Option<String>,
    /// E3: the tail-shift confirmation dialog (new offer or resumption of an interrupted shift).
    shift_offer: Option<ShiftOffer>,
    /// E3: the running tail shift (no document is open meanwhile).
    shift_job: Option<ShiftJob>,
    /// The user asked to close during a running shift too, and confirmed it.
    allow_close: bool,
    /// `JV_UI_MAP=<file>`: the screen as JSON for scripted GUI tests (off otherwise).
    ui_map: Option<crate::ui_map::UiMap>,
    /// Command palette (Ctrl+Shift+P).
    pub palette: crate::actions::Palette,
    /// The keyboard shortcut sheet (F1).
    pub shortcuts_open: bool,
}

/// The restore bar's content.
#[derive(Clone, Debug)]
pub struct Restored {
    /// "5 min ago": when the sidecar was last written.
    pub when: String,
    pub torn: bool,
}

/// One long line (a minified file): no line break in the first 64 KiB, other than a final one.
fn one_line(d: &OpenDoc) -> bool {
    const PROBE: u64 = 1 << 16;
    let len = d.src.base.len();
    let w = jv_core::bytes::ByteSource::window(
        &d.src.base,
        0,
        usize::try_from(PROBE.min(len)).unwrap_or(0),
    );
    let b = w.bytes();
    let b = b.range(..).unwrap_or_default();
    let b = if len <= PROBE { b.trim_ascii_end() } else { b };
    !b.is_empty() && !b.contains(&b'\n')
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
            title: String::new(),
            was_text: false,
            text_view: cc
                .storage
                .and_then(|s| eframe::get_value::<bool>(s, TEXT_VIEW_KEY))
                .unwrap_or(true),
            inline: cc
                .storage
                .and_then(|s| eframe::get_value::<bool>(s, INLINE_KEY))
                .unwrap_or(true),
            minimap_off: cc
                .storage
                .and_then(|s| eframe::get_value::<bool>(s, MINIMAP_OFF_KEY))
                .unwrap_or(false),
            prefer_pread: cc
                .storage
                .and_then(|s| eframe::get_value::<bool>(s, PREAD_KEY))
                .unwrap_or(PREAD_DEFAULT),
            force_pread: args.no_mmap,
            force_mmap: args.mmap,
            session_pread: false,
            search: SearchUi {
                case_insensitive: true,
                ..Default::default()
            },
            query: QueryUi::default(),
            measure: args.measure_out.map(|out| {
                Measure::new(
                    out,
                    args.measure_search,
                    args.measure_mutate,
                    args.screenshot,
                )
            }),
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
            // `JV_RAW_VIEW=1`: start in the real-bytes view.
            formatted: crate::rawview::raw_view_requested().then_some(false),
            one_line: false,
            formatted_hint: false,
            unsaved_prompt: None,
            save: None,
            undo_warning: None,
            save_error: None,
            save_history: None,
            restored: None,
            quiet_reopen: false,
            closing: false,
            dialog: None,
            confirm_discard: false,
            conflict_hidden: false,
            export: None,
            format_job: None,
            commit_note: None,
            shift_offer: None,
            shift_job: None,
            allow_close: false,
            ui_map: crate::ui_map::UiMap::from_env(&cc.egui_ctx),
            palette: crate::actions::Palette::default(),
            shortcuts_open: false,
        };
        if let Some(f) = args.file {
            app.open(f);
        }
        app
    }

    /// Opens `path`, asking first if the open document has unsaved changes.
    pub fn open(&mut self, path: PathBuf) {
        self.request(After::Open(path));
    }

    fn open_now(&mut self, path: PathBuf) {
        self.formatted = None;
        self.search = SearchUi {
            case_insensitive: self.search.case_insensitive,
            scope: self.search.scope,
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
        // The spelling the document is opened under (its interrupted save's journal, sidecar
        // and spill file sit beside it).
        let path = crate::doc::long_path(&path);
        if self.shift_job.is_some() {
            self.flash("Tail shift in progress — wait for it to finish");
            return false;
        }
        if self.save.is_some() {
            self.flash("Saving — wait for it to finish");
            return false;
        }
        let quiet = std::mem::take(&mut self.quiet_reopen);
        self.restored = None;
        self.formatted_hint = false;
        self.unsaved_prompt = None;
        self.shift_offer = None;
        self.search.handle = None; // Drop → cancel
        self.query.reset(); // Drop → the worker is killed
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
        // resuming (the "Continue" button of the confirmation dialog).
        if let Some(r) = jv_core::edit::shift::pending(&path) {
            self.error = Some(format!(
                "{}: a tail shift was interrupted earlier — the file cannot be opened until it is resumed",
                path.display()
            ));
            self.shift_offer = Some(ShiftOffer::resuming(path, r));
            self.pending_snapshot = snap;
            return false;
        }
        // An interrupted save is finished (or rolled back) before the file is mapped. The
        // session's sidecar is looked up first: the file's identity is still the one it names.
        let side = std::fs::File::open(&path)
            .and_then(|f| jv_core::edit::sidecar::Fingerprint::quick(&f))
            .ok()
            .and_then(|q| jv_core::edit::sidecar::find(&path, &q));
        let recovered = match crate::save_ui::engine::recover(&path) {
            Ok(crate::save_ui::engine::Recovered::Nothing) => None,
            Ok(crate::save_ui::engine::Recovered::RolledForward) => {
                // The file now holds what the sidecar journaled: replaying it would apply the
                // edits twice (and its base no longer matches, a false "file changed").
                if let Some(side) = &side {
                    let _ = std::fs::remove_file(side);
                }
                let _ = std::fs::remove_file(crate::save_ui::engine::spill_path(&path));
                Some("An interrupted save was completed from its journal".to_owned())
            }
            Ok(crate::save_ui::engine::Recovered::Discarded) => Some(
                "An interrupted save was rolled back — the file is as it was before it".to_owned(),
            ),
            // Not finished: the file may be half rewritten, and only the journal (kept in place)
            // can finish it. Opening it would invite edits over a broken file, and the next
            // save would overwrite that journal.
            Err(e) => {
                let how = match &e {
                    crate::save_ui::engine::SaveError::Spill(_) => String::new(),
                    crate::save_ui::engine::SaveError::Mismatch(j) => format!(
                        " If the file was restored from a backup and is complete, move {} away \
                         and open it again.",
                        j.display()
                    ),
                    _ => " Fix the cause (free space, another program holding the file) and \
                          open it again: the save is finished then."
                        .to_owned(),
                };
                self.error = Some(format!(
                    "{}: an interrupted save could not be finished: {}{how}",
                    path.display(),
                    match &e {
                        crate::save_ui::engine::SaveError::Spill(_) => {
                            crate::save_ui::describe_error(&e).unwrap_or_default()
                        }
                        _ => e.to_string(),
                    }
                ));
                self.pending_snapshot = snap;
                return false;
            }
        };
        let ctx = self.ctx.clone();
        let pread =
            self.session_pread || (!self.force_mmap && (self.force_pread || self.prefer_pread));
        let mode = if pread { Mode::Pread } else { Mode::Mmap };
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        // Reopening right after the previous instance was killed can still meet its handles.
        match retry_while_locked(|| OpenDoc::open(&path, mode, Arc::clone(&notify))) {
            Ok(mut d) => {
                if let Some(s) = snap {
                    d.set_restore(s);
                }
                self.watch.watch(d.path.clone(), d.stamp);
                let loaded = d.edit.loaded;
                let conflict = d.edit.conflict.is_some();
                self.commit_note = d.edit.recovered.clone();
                self.one_line = one_line(&d);
                // A sidecar at open: only a crash leaves one behind now (a close asks to save or
                // drop the changes). Ask whether to keep what it restored.
                if !conflict
                    && !quiet
                    && let Some((_, torn)) = loaded
                {
                    let when = d
                        .edit
                        .sidecar_path()
                        .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
                        .map_or_else(|| "earlier".to_owned(), crate::save_ui::ago);
                    self.restored = Some(Restored { when, torn });
                }
                self.doc = Some(d);
                self.error = None;
                self.pending_snapshot = None;
                if let Some(m) = recovered {
                    self.flash(m);
                }
                true
            }
            Err(e) => {
                self.error = Some(format!(
                    "Could not open: {} — {}",
                    path.display(),
                    describe_open_error(&e)
                ));
                self.pending_snapshot = snap;
                false
            }
        }
    }

    /// F5: re-reads the file, keeping the view, asking first if there are unsaved changes.
    pub fn reload(&mut self) {
        self.request(After::Reload);
    }

    /// Runs `after` now, or asks "Save changes?" first if the document has unsaved changes.
    pub fn request(&mut self, after: After) {
        if after == After::Nothing {
            return;
        }
        if self.save.is_some() {
            if after == After::Close {
                if let Some(j) = &mut self.save {
                    j.after = After::Close;
                }
                self.flash("Saving — the window closes when the save finishes");
            } else {
                self.flash("Saving — wait for it to finish");
            }
            return;
        }
        if self.doc.as_ref().is_some_and(is_dirty) {
            self.unsaved_prompt = Some(after);
            return;
        }
        self.perform(after);
    }

    /// Runs a pending action once the unsaved changes are dealt with.
    fn perform(&mut self, after: After) {
        if !matches!(after, After::Nothing)
            && let Some(d) = &mut self.doc
        {
            d.drop_clean_session();
        }
        match after {
            After::Nothing => {}
            After::Close => {
                self.allow_close = true;
                self.closing = true;
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            After::Open(p) => self.open_now(p),
            After::Reload => self.reload_now(),
        }
    }

    /// [`Self::reload`] without the question.
    fn reload_now(&mut self) {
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
            self.flash(format!("Reloaded ({} ms)", t.elapsed().as_millis()));
        }
    }

    /// Content changed (reload, edit): the old hit offsets are meaningless — clear them, keep the
    /// search text.
    fn mark_search_stale(&mut self) {
        self.query.invalidate();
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
            s.stale_since = Some(Instant::now());
        }
        // A hit not yet shown in the editable view points at the old bytes.
        if let Some(d) = &mut self.doc {
            d.raw.hit = None;
        }
    }

    /// Like an editor's find, a search whose content changed (an edit, a reload, a discard)
    /// runs again by itself, while its bar is open, once the changes pause; it does not move
    /// the cursor.
    fn rerun_stale_search(&mut self) {
        let s = &self.search;
        if !s.stale || !s.open || s.query().hit_text().is_empty() || self.doc.is_none() {
            return;
        }
        let since = s.stale_since.map_or(RERUN_DELAY, |t| t.elapsed());
        if since < RERUN_DELAY {
            self.ctx.request_repaint_after(RERUN_DELAY - since);
            return;
        }
        self.start_search();
        self.search.quiet = true;
    }

    /// Shows the change-watcher thread's notice.
    fn on_file_state(&mut self, st: FileState) {
        let Some(d) = &self.doc else { return };
        // Unix: touching a page of a mapping beyond the new end of a truncated file raises
        // SIGBUS, which cannot be caught safely in Rust (a longjmp out of the handler would skip
        // destructors). Release the mapping right away and reopen in pread mode.
        if cfg!(unix)
            && d.src.mode() == Mode::Mmap
            && matches!(&st, FileState::Modified(s) if s.len < d.stamp.len)
        {
            self.session_pread = true;
            self.reload_now();
            self.flash(
                "The file shrank on disk — the memory mapping was released, reopened in pread mode",
            );
            return;
        }
        let notice = match st {
            FileState::Unchanged => None,
            FileState::Modified(s) => {
                let how = match s.len.cmp(&d.stamp.len) {
                    std::cmp::Ordering::Greater => {
                        format!("+{}", human_bytes(s.len - d.stamp.len))
                    }
                    std::cmp::Ordering::Less => format!("−{}", human_bytes(d.stamp.len - s.len)),
                    std::cmp::Ordering::Equal => "same size, new timestamp".to_owned(),
                };
                Some((
                    NoticeKind::Changed,
                    format!("The file changed on disk ({how})."),
                ))
            }
            FileState::Missing => Some((
                NoticeKind::Missing,
                "The file was deleted or renamed on disk. The view shows the content as of opening."
                    .to_owned(),
            )),
            FileState::Unreadable(e) => Some((
                NoticeKind::Unreadable,
                format!("The file is currently unavailable ({e})."),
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
        let q = self.search.query();
        if q.hit_text().is_empty() {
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
        s.quiet = false;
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
        if first_new && !self.search.quiet {
            self.goto_hit(0);
        }
    }

    pub fn goto_hit(&mut self, i: usize) {
        let Some(&off) = self.search.hits.get(i) else {
            return;
        };
        self.search.current = Some(i);
        // Only the view on screen takes the hit: one left pending would win over the selection
        // made later, at offsets edits may have moved.
        let raw_shown = self.text_view && !self.formatted_on();
        if let Some(d) = &mut self.doc {
            self.search.message = d.jump_to_offset(off).err();
            // Hit context — shows what matched even inside a 50 MB string.
            let len = self.search.query.as_ref().map_or(0, |q| {
                let probe = d.src.read_range(off, off + 64 * 1024);
                jv_core::search::match_len_at(&probe, q) as u64
            });
            self.search.context = Some(d.context_at(off, len, 40));
            // The text view selects the matched text (an editor's find), not just the line.
            d.text.hit = Some((off, len));
            d.raw.hit = raw_shown.then_some((off, len));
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

    fn toggle_query(&mut self) {
        self.query.open = !self.query.open;
        self.query.focus = self.query.open;
        if !self.query.open {
            self.query.has_focus = false;
        }
    }

    // ---------------- Commands (palette, shortcuts) ----------------

    /// Whether the app-wide key handler takes `cmd`'s keys now; when it does not, they stay
    /// for the focused field or view (Ctrl+Z in a dialog's text field, F3 typed in a field).
    fn key_live(&self, cmd: Cmd, dialogs: bool) -> bool {
        let fields = self.search.has_focus || self.query.has_focus;
        let overlay = self.palette.open || self.shortcuts_open;
        match cmd {
            Cmd::Palette => !dialogs && !self.shortcuts_open,
            Cmd::Shortcuts => !dialogs && !self.palette.open,
            // The palette's text field keeps Ctrl+Z etc.
            _ if overlay => false,
            Cmd::Undo | Cmd::Redo | Cmd::Save | Cmd::FormatDocument => !dialogs && !fields,
            Cmd::NextHit => self.search.open && !fields,
            _ => true,
        }
    }

    /// `Err(why)`: the command cannot run now (the palette greys it out with this reason).
    fn cmd_available(&self, cmd: Cmd) -> Result<(), &'static str> {
        let doc = self.doc.as_ref();
        let need_doc = || doc.map(|_| ()).ok_or("Open a file first");
        let selected = || {
            need_doc()?;
            doc.and_then(|d| d.view.selected.as_ref())
                .map(|_| ())
                .ok_or("Select a node first")
        };
        match cmd {
            Cmd::Open | Cmd::TreeView | Cmd::TextView | Cmd::InlineArrays | Cmd::Theme => Ok(()),
            Cmd::Palette | Cmd::Shortcuts | Cmd::JqManual => Ok(()),
            Cmd::Reload => self
                .last_path
                .as_ref()
                .map(|_| ())
                .ok_or("No file to reload"),
            Cmd::ExpandAll | Cmd::CollapseAll | Cmd::Search | Cmd::Query | Cmd::JqHelp => {
                need_doc()
            }
            Cmd::GoToLine => need_doc(),
            Cmd::CopyValue | Cmd::CopyPath | Cmd::CopySubtree => selected(),
            Cmd::NextHit | Cmd::PrevHit => {
                need_doc()?;
                if self.search.hits.is_empty() {
                    Err("No search hits (Ctrl+F)")
                } else {
                    Ok(())
                }
            }
            Cmd::Formatted => need_doc(),
            Cmd::Undo | Cmd::Redo if self.format_job.is_some() => {
                Err("Format Document runs — wait for it, or abort it")
            }
            Cmd::Undo => match doc {
                Some(d) if d.src.map.pending() > 0 => Ok(()),
                Some(_) => Err("Nothing to undo"),
                None => Err("Open a file first"),
            },
            Cmd::Redo => match doc {
                Some(d) if d.src.map.can_redo() => Ok(()),
                Some(_) => Err("Nothing to redo"),
                None => Err("Open a file first"),
            },
            Cmd::Save => need_doc(),
            // Why it cannot run (read-only, saving, …) is flashed by the command itself.
            Cmd::FormatDocument if self.format_job.is_some() => Err("Formatting already runs"),
            Cmd::FormatDocument => need_doc(),
        }
    }

    fn run_cmd(&mut self, ctx: &egui::Context, cmd: Cmd) {
        match cmd {
            Cmd::Open => {
                if let Some(p) = Self::open_dialog().pick_file() {
                    self.open(p);
                }
            }
            Cmd::Reload => self.reload(),
            Cmd::TreeView => self.text_view = false,
            Cmd::TextView => self.text_view = true,
            Cmd::InlineArrays => {
                self.inline = !self.inline;
                self.flash(if self.inline {
                    "Short arrays on one line"
                } else {
                    "Every value on its own line"
                });
            }
            Cmd::Theme => self.set_dark(ctx, !self.dark),
            Cmd::ExpandAll => {
                self.text_view = false;
                if let Some(d) = &mut self.doc {
                    let p = d.view.selected.clone().unwrap_or_else(|| vec![0]);
                    let n = d.expand_all(&p, 10_000, 5);
                    self.flash(format!("{} expanded", count(n as u64, "container")));
                }
            }
            Cmd::CollapseAll => {
                self.text_view = false;
                if let Some(d) = &mut self.doc {
                    d.collapse_all();
                }
            }
            Cmd::CopyValue | Cmd::CopyPath | Cmd::CopySubtree => {
                if let Some(p) = self.doc.as_ref().and_then(|d| d.view.selected.clone()) {
                    let a = match cmd {
                        Cmd::CopyPath => TreeAction::CopyPath(p),
                        Cmd::CopySubtree => TreeAction::CopySubtree(p),
                        _ => TreeAction::CopyValue(p),
                    };
                    self.handle_actions(ctx, vec![a]);
                }
            }
            Cmd::GoToLine => {
                self.text_view = true;
                if let Some(d) = &mut self.doc {
                    d.text.open_goto();
                }
            }
            Cmd::Search => {
                self.search.open = true;
                self.search.focus = true;
            }
            Cmd::NextHit => self.next_hit(true),
            Cmd::PrevHit => self.next_hit(false),
            Cmd::Query => self.toggle_query(),
            Cmd::JqHelp => {
                self.query.open = true;
                self.query.help = true;
            }
            Cmd::JqManual => ctx.open_url(egui::OpenUrl::new_tab(crate::actions::JQ_MANUAL)),
            Cmd::Formatted => self.set_formatted(!self.formatted_on()),
            Cmd::Undo => self.undo(),
            Cmd::Redo => self.redo(),
            Cmd::Save => self.request_save(After::Nothing),
            Cmd::FormatDocument => self.start_format(),
            Cmd::Palette => self.palette.toggle(),
            Cmd::Shortcuts => self.shortcuts_open = !self.shortcuts_open,
        }
    }

    fn set_dark(&mut self, ctx: &egui::Context, dark: bool) {
        self.dark = dark;
        ctx.set_theme(if dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        });
    }

    fn query_panel(&mut self, ui: &mut egui::Ui) {
        let refusal = self.edit_refusal();
        let Some(d) = &self.doc else { return };
        let target = QueryUi::target(d, self.query.scope);
        let can_replace = refusal.map_or(Ok(()), Err);
        let can_mutate = if let Some(b) = refusal {
            Err(b)
        } else if d.indexing() || !d.skel.complete {
            Err("The document is still being indexed")
        } else {
            Ok(())
        };
        // A transformed export leaves the document alone.
        let can_mutate_export = if d.indexing() || !d.skel.complete {
            Err("The document is still being indexed")
        } else {
            Ok(())
        };
        let act = self
            .query
            .panel(ui, &target, can_replace, can_mutate, can_mutate_export);
        if act.mutate
            && let Some(d) = &self.doc
        {
            let ctx = self.ctx.clone();
            self.query.start_mutation(d, move || ctx.request_repaint());
        }
        if act.mutate_export {
            // One button per frame: nothing else of `act` is set.
            self.start_mutation_export();
            return;
        }
        // The scope may have changed in the panel: the run uses the current one.
        let target = QueryUi::target(d, self.query.scope);
        let purpose = if act.export
            && let Ok(t) = &target
        {
            let Some(path) = self.query_export_target(t.mode) else {
                return;
            };
            let Some(d) = &self.doc else { return };
            let format = QueryUi::export_format(d, t, &path);
            Some(Purpose::Export { path, format })
        } else if act.replace {
            Some(Purpose::Replace)
        } else if act.run {
            Some(Purpose::Show)
        } else {
            None
        };
        if let Some(purpose) = purpose
            && let Ok(t) = target
            && let Some(d) = &self.doc
        {
            let ctx = self.ctx.clone();
            self.query
                .start(d, t, purpose, move || ctx.request_repaint());
        }
        if let Some(off) = act.jump
            && let Some(d) = &mut self.doc
            && let Err(e) = d.jump_to_offset(off)
        {
            self.flash(e);
        }
        if act.close {
            self.query.open = false;
            self.query.has_focus = false;
        }
    }

    /// Asks where the transformed export of the whole-file mutation in the Query panel goes
    /// (suggested: `name.jq.ext` with the document's extension) and starts it.
    fn start_mutation_export(&mut self) {
        let Some(d) = self.doc.as_ref() else { return };
        if let Some(why) = self.query.mutation_export_blocker(d) {
            self.flash(format!("Not exported: {why}"));
            return;
        }
        let ext = d
            .path
            .extension()
            .map_or_else(|| "json".to_owned(), |e| e.to_string_lossy().into_owned());
        let Some(path) = self.ask_export_target(&ext) else {
            return;
        };
        if let Some(d) = &self.doc {
            let ctx = self.ctx.clone();
            self.query
                .start_mutation_export(d, path, move || ctx.request_repaint());
        }
    }

    /// Asks where a query export goes; never onto the open document. A stream over an array
    /// suggests `.json` (one array), the rest `.jsonl`.
    fn query_export_target(&mut self, mode: JqMode) -> Option<std::path::PathBuf> {
        let ext = if mode == JqMode::Elements {
            "json"
        } else {
            "jsonl"
        };
        self.ask_export_target(ext)
    }

    /// Asks for an export file `name.jq.ext`; never the open document.
    fn ask_export_target(&mut self, ext: &str) -> Option<std::path::PathBuf> {
        let d = self.doc.as_ref()?;
        let stem = d
            .path
            .file_stem()
            .map_or_else(|| "query".to_owned(), |s| s.to_string_lossy().into_owned());
        let target = self
            .save_dialog()
            .set_file_name(format!("{stem}.jq.{ext}"))
            .save_file()?;
        if let Some(why) = jv_core::edit::target::export_refusal(&d.path, &target) {
            self.flash(format!("Not exported: {why}"));
            return None;
        }
        Some(target)
    }

    fn handle_actions(&mut self, ctx: &egui::Context, actions: Vec<TreeAction>) {
        for a in actions {
            let edit = matches!(
                a,
                TreeAction::Edit(_)
                    | TreeAction::InsertAfter(_)
                    | TreeAction::InsertInto(_)
                    | TreeAction::Delete(_)
            );
            if edit && let Some(d) = &mut self.doc {
                // The read-only attribute may have been cleared since the file was opened.
                d.refresh_access();
            }
            let refusal = self.edit_refusal();
            let editing = refusal.is_none();
            let Some(d) = &mut self.doc else { return };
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
                        self.flash(
                            "Children can only be inserted into a container (object / array)",
                        );
                    }
                }
                TreeAction::Delete(p) if editing => {
                    let msg = match d.commit(&Op::Delete { path: p }) {
                        Ok(o) => {
                            self.mark_search_stale();
                            format!("{} — Ctrl+Z: undo", o.label)
                        }
                        Err(e) => format!("Cannot delete: {e}"),
                    };
                    self.flash(msg);
                }
                TreeAction::Edit(_)
                | TreeAction::InsertAfter(_)
                | TreeAction::InsertInto(_)
                | TreeAction::Delete(_) => {
                    if let Some(why) = refusal {
                        self.flash(format!("Cannot edit: {why}"));
                    }
                }
                TreeAction::CopyPath(p) => {
                    if let Some(s) = d.json_path(&p) {
                        ctx.copy_text(s.clone());
                        self.flash(format!("Copied: {s}"));
                    }
                }
                TreeAction::CopyValue(p) | TreeAction::CopySubtree(p) => {
                    let Some(info) = d.info_at(&p) else { continue };
                    // Never a dialog from Ctrl+C: over the limit it says so (a Save dialog used to
                    // open here, and froze the window wherever the dialog did not show).
                    match d.clipboard_text(&info) {
                        Ok(t) => {
                            let n = t.len() as u64;
                            ctx.copy_text(t);
                            self.flash(format!("Copied to clipboard ({})", human_bytes(n)));
                        }
                        Err(n) => self.flash(not_copied(n, true)),
                    }
                }
                TreeAction::SaveSubtree(p) => self.save_subtree(&p),
                TreeAction::ExpandAll(p) => {
                    let n = d.expand_all(&p, 10_000, 5);
                    self.flash(format!(
                        "{} expanded (limit: 10,000 / 5 levels)",
                        count(n as u64, "container")
                    ));
                }
                TreeAction::CollapseSubtree(p) => d.collapse(&p),
                TreeAction::CopyText => {
                    let layout = jv_core::nav::lines::Layout {
                        inline: self.inline,
                    };
                    match d.text_selection(layout) {
                        Some(Ok(t)) => {
                            let n = t.len() as u64;
                            ctx.copy_text(t);
                            self.flash(format!("Copied to clipboard ({})", human_bytes(n)));
                        }
                        Some(Err(n)) => self.flash(not_copied(n, false)),
                        None => {}
                    }
                }
                TreeAction::Notice(msg) => self.flash(msg),
                TreeAction::Reload => {
                    self.reload();
                    return;
                }
                TreeAction::OpenIn(dir) => {
                    if let Some(p) = Self::open_dialog().set_directory(dir).pick_file() {
                        self.open(p);
                    }
                    return;
                }
            }
        }
    }

    /// The Open dialog, with the JSON file types first.
    fn open_dialog() -> rfd::FileDialog {
        rfd::FileDialog::new()
            .add_filter(
                "JSON / NDJSON",
                &["json", "jsonl", "ndjson", "ldjson", "txt", "log"],
            )
            .add_filter("All files", &["*"])
    }

    /// Subtree above 64 MiB: save to a file instead of the clipboard.
    /// A save dialog that starts in the open document's folder (not the system default, e.g.
    /// `~/Documents`).
    fn save_dialog(&self) -> rfd::FileDialog {
        let dir = self
            .doc
            .as_ref()
            .and_then(|d| d.path.parent())
            .filter(|p| !p.as_os_str().is_empty());
        match dir {
            Some(dir) => rfd::FileDialog::new().set_directory(dir),
            None => rfd::FileDialog::new(),
        }
    }

    fn save_subtree(&mut self, path: &[u64]) {
        let Some(d) = &self.doc else { return };
        let Some(info) = d.info_at(path) else { return };
        let (a, b) = d.subtree_range(&info);
        let Some(target) = self.save_dialog().set_file_name("subtree.json").save_file() else {
            return;
        };
        if let Some(why) = jv_core::edit::target::export_refusal(&d.path, &target) {
            self.flash(format!("Not saved: {why}"));
            return;
        }
        // Written in chunks (even pread mode never loads several GB at once).
        let res = std::fs::File::create(&target).and_then(|f| {
            let mut w = std::io::BufWriter::new(f);
            d.src.copy_range_to(a, b, &mut w)?;
            std::io::Write::flush(&mut w)
        });
        let msg = match res {
            Ok(()) => format!(
                "Subtree saved: {} ({})",
                target.display(),
                human_bytes(b - a)
            ),
            Err(e) => format!("Save error: {e}"),
        };
        self.flash(msg);
    }

    // ---------------- Editing (E1) ----------------

    /// Why the document cannot be edited now (`None`: it can). Tree edits (F2 / Insert /
    /// Delete) need a clean structure: after text edits the tree is stale until re-indexed.
    pub fn edit_refusal(&self) -> Option<&'static str> {
        if self.save.is_some() {
            return Some("saving — wait for it to finish");
        }
        let Some(d) = &self.doc else {
            return Some("open a file first");
        };
        if let Some(b) = d.edit_blocker() {
            return Some(b);
        }
        match structure(d) {
            Structure::Clean => None,
            Structure::Stale { .. } => {
                Some("the tree is being updated after the text edits — try again in a moment")
            }
        }
    }

    /// Whether the text view shows the formatted (pretty-printed, read-only) layout.
    pub fn formatted_on(&self) -> bool {
        self.formatted.unwrap_or(self.one_line)
    }

    fn set_formatted(&mut self, on: bool) {
        self.formatted = Some(on);
        self.formatted_hint = false;
        self.text_view = true;
        self.flash(if on {
            "Formatted: pretty-printed and read-only"
        } else {
            "Real bytes: the file's own text, editable"
        });
    }

    pub fn undo(&mut self) {
        let Some(d) = &mut self.doc else { return };
        let msg = match d.undo_edit() {
            Some(l) => {
                let tail = if !is_dirty(d) {
                    " — no unsaved changes left".to_owned()
                } else {
                    String::new()
                };
                format!("Undone: {l}{tail}")
            }
            None if d.src.map.pending() > 0 => {
                "Changes from before the last save can no longer be undone one by one \
                 (\"Discard changes…\" drops them all)"
                    .to_owned()
            }
            None => "Nothing to undo".to_owned(),
        };
        self.mark_search_stale();
        self.flash(msg);
    }

    fn redo(&mut self) {
        let Some(d) = &mut self.doc else { return };
        let msg = match d.redo_edit() {
            Some(l) => format!("Redone: {l}"),
            None => "Nothing to redo".to_owned(),
        };
        self.mark_search_stale();
        self.flash(msg);
    }

    // ---------------- Saving ----------------

    /// Ctrl+S: writes every change into the file on a background thread, then runs `after` (a
    /// close or open that asked first). Nothing to save: `after` runs right away.
    pub fn request_save(&mut self, after: After) {
        if self.save.is_some() {
            self.flash("Already saving");
            return;
        }
        let Some(d) = &mut self.doc else { return };
        if !is_dirty(d) {
            self.flash("No unsaved changes");
            self.perform(after);
            return;
        }
        if self.export.is_some() {
            self.flash("Not saving during an export — wait for it to finish");
            return;
        }
        if self.format_job.is_some() {
            self.flash("Not saving while Format Document runs — wait for it, or abort it");
            return;
        }
        d.refresh_access();
        if d.edit.read_only {
            self.save_error = Some(format!(
                "{} is read-only, so it cannot be saved. Use \"Save as…\" to write the changes \
                 to another file, or clear its read-only attribute and save again. Your changes \
                 are kept.",
                crate::save_ui::file_name(&d.path)
            ));
            return;
        }
        let input = crate::editing::save_input(d);
        match crate::save_ui::engine::plan(&input, false) {
            Err(e) => self.save_error = crate::save_ui::describe_error(&e),
            Ok(plan) if plan.undo_dropped => self.undo_warning = Some((input, plan, after)),
            Ok(plan) => self.run_save(input, plan, after),
        }
    }

    /// Closes the document (mapping, lock, sidecar writer) and starts the save engine on it.
    fn run_save(
        &mut self,
        input: crate::save_ui::engine::SaveInput,
        plan: crate::save_ui::engine::SavePlan,
        after: After,
    ) {
        let Some(d) = &mut self.doc else { return };
        let snap = Some(d.snapshot());
        let sidecar = d.edit.sidecar_path().map(std::path::Path::to_path_buf);
        // A cancelled or failed save reopens the file with the changes from the sidecar.
        if let Err(e) = d.flush_sidecar() {
            self.save_error = Some(format!(
                "The changes cannot be secured before saving ({e}) — nothing was written"
            ));
            return;
        }
        self.search.handle = None;
        self.mark_search_stale();
        self.watch.unwatch();
        self.dialog = None;
        self.formatted_hint = false;
        // The document stays on screen, read-only, until the engine asks for the file.
        if let Some(d) = &mut self.doc {
            d.edit.saving = true;
        }
        match SaveJob::spawn(input, plan, after, snap, sidecar, self.ctx.clone()) {
            Ok(j) => self.save = Some(j),
            Err(e) => {
                if let Some(d) = &mut self.doc {
                    d.edit.saving = false;
                }
                self.save_error = Some(e);
            }
        }
    }

    /// The save is about to write the file: close the document (keeping its edit history and
    /// the view) and let the engine go on.
    fn hand_over_for_save(&mut self) {
        let Some(job) = self.save.as_mut() else {
            return;
        };
        if !job.wants_file() {
            return;
        }
        if let Some(d) = &mut self.doc {
            job.snap = Some(d.snapshot());
            self.save_history = Some(std::mem::replace(
                &mut d.src.map,
                jv_core::edit::EditMap::new(0),
            ));
        }
        self.doc = None;
        job.hand_over();
    }

    /// A finished save: reopen the file (view kept), then run what waited for it.
    fn poll_save(&mut self) {
        self.hand_over_for_save();
        let Some(r) = self.save.as_ref().and_then(SaveJob::try_take) else {
            return;
        };
        let Some(job) = self.save.take() else { return };
        let secs = job.started.elapsed().as_secs_f64();
        let name = job.name();
        if !job.handed_over {
            // The engine never touched the file (nothing to write, cancelled, or it failed
            // early): the document is still open with its history.
            if let Some(d) = &mut self.doc {
                d.edit.saving = false;
                if r.is_ok() {
                    d.src.map.mark_saved();
                }
            }
            match r {
                Ok(_) => {
                    self.flash(format!("Saved {name} (nothing to write)"));
                    self.perform(job.after);
                }
                Err(e) => match crate::save_ui::describe_error(&e) {
                    None => self.flash("Save cancelled — the file on disk is unchanged"),
                    Some(m) => self.save_error = Some(m),
                },
            }
            return;
        }
        self.quiet_reopen = true;
        match r {
            Ok(out) => {
                // The file holds the changes: the crash-recovery journal is obsolete.
                if let Some(side) = &job.sidecar {
                    let _ = std::fs::remove_file(side);
                }
                let history = self.save_history.take();
                if self.open_with(job.path.clone(), job.snap) {
                    let kept = match (&mut self.doc, history) {
                        (Some(d), Some(h)) => crate::editing::rebase_after_save(d, h, &out),
                        _ => false,
                    };
                    self.commit_note = None;
                    self.flash(format!(
                        "Saved {name} ({}, {}){}",
                        human_bytes(out.new_len),
                        crate::finalize::secs(secs),
                        if kept {
                            ""
                        } else {
                            " — changes from before the save can no longer be undone"
                        }
                    ));
                } else if let Some(s) = &out.undo_stash {
                    let _ = std::fs::remove_file(&s.path);
                }
                // The changes are in the file: what waited for the save goes on either way.
                self.perform(job.after);
            }
            Err(e) => {
                // The sidecar replay restores the changes; the history before them goes. It is
                // dropped after the reopen: it holds the spill file, which the reopen's recovery
                // of an interrupted rewrite may still need.
                let history = self.save_history.take();
                self.open_with(job.path.clone(), job.snap);
                drop(history);
                match crate::save_ui::describe_error(&e) {
                    None => self.flash("Save cancelled — the file on disk is unchanged"),
                    Some(m) => self.save_error = Some(m),
                }
            }
        }
        self.quiet_reopen = false;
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
                self.flash(format!("Cannot start the tail shift: {e}"));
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
                        "Tail shift: {} · {} shifted — .json done, sidecar deleted, lock released",
                        crate::finalize::secs(secs),
                        human_bytes(job.total)
                    ));
                }
            }
            Err(e) => {
                self.open_with(path, job.snap);
                self.error = Some(format!(
                    "Tail shift interrupted: {e} — can be resumed from the journal (Continue)"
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
                        "The lengthened values stay in the sidecar — the .json was not touched further",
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

    /// Export / "Save as": writes the logical content on a background thread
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
        let Some(target) = self
            .save_dialog()
            .set_file_name(format!("{stem}.edited.{ext}"))
            .save_file()
        else {
            return;
        };
        if jv_core::edit::target::same_file(&d.path, &target) {
            self.flash("You cannot export onto the original file — save it with Ctrl+S instead");
            return;
        }
        if let Some(why) = jv_core::edit::target::export_refusal(&d.path, &target) {
            self.flash(format!("Not exported: {why}"));
            return;
        }
        let reader = match d.src.reader(&d.path) {
            Ok(r) => r,
            Err(e) => {
                self.flash(format!("Cannot start the export: {e}"));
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
                    Err(_) => Err("the export thread panicked".to_owned()),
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
            Err(e) => self.flash(format!("Cannot start the export: {e}")),
        }
    }

    /// Format Document: pretty-prints the logical content on a background thread, then applies
    /// it as one text edit (one Ctrl+Z). The file changes only on Ctrl+S.
    fn start_format(&mut self) {
        let Some(d) = &mut self.doc else { return };
        if self.format_job.is_some() {
            return;
        }
        if self.save.is_some() {
            self.flash("Not formatting while saving — wait for it to finish");
            return;
        }
        if let Some(why) = d.edit_blocker() {
            self.flash(format!("Cannot format: {why}"));
            return;
        }
        let total = d.src.len();
        if total == 0 {
            self.flash("Nothing to format: the document is empty");
            return;
        }
        let reader = match d.src.reader(&d.path) {
            Ok(r) => r,
            Err(e) => {
                self.flash(format!("Cannot format: {e}"));
                return;
            }
        };
        let opts = FormatOptions {
            crlf: crlf_document(d),
            ..FormatOptions::default()
        };
        // Big documents: the result streams into the spill file.
        let spill = if total > FORMAT_IN_MEMORY {
            match d.spill_appender() {
                Ok(a) => Some(a),
                Err(e) => {
                    self.flash(format!("Cannot format: {e}"));
                    return;
                }
            }
        } else {
            None
        };
        let done = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (done2, cancel2, ctx) = (Arc::clone(&done), Arc::clone(&cancel), self.ctx.clone());
        let spawned = std::thread::Builder::new()
            .name("jv-format".into())
            .spawn(move || {
                let mut last = Instant::now();
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut progress = |n| {
                        done2.store(n, Ordering::Relaxed);
                        if last.elapsed() > Duration::from_millis(100) {
                            last = Instant::now();
                            ctx.request_repaint();
                        }
                    };
                    match spill {
                        None => {
                            let mut out = Vec::new();
                            let stats = jv_core::edit::format::format(
                                reader,
                                &mut out,
                                opts,
                                FORMAT_MEMORY_LIMIT,
                                &cancel2,
                                &mut progress,
                            )?;
                            let res = (!stats.unchanged).then_some(Formatted::Memory(out));
                            Ok((res, stats))
                        }
                        Some(a) => {
                            // An error or a cancel drops the appender: it cuts its bytes off
                            // the spill file again.
                            let mut w = std::io::BufWriter::with_capacity(8 << 20, a);
                            let stats = jv_core::edit::format::format(
                                reader,
                                &mut w,
                                opts,
                                u64::MAX,
                                &cancel2,
                                &mut progress,
                            )?;
                            let a = w
                                .into_inner()
                                .map_err(|e| FormatError::Io(e.into_error()))?;
                            let res = (!stats.unchanged).then(|| Formatted::Spill(a.finish()));
                            Ok((res, stats))
                        }
                    }
                }));
                let r = r.unwrap_or_else(|_| {
                    Err(FormatError::Io(std::io::Error::other(
                        "the format thread panicked",
                    )))
                });
                let _ = tx.send(r);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => {
                d.edit.formatting = true;
                self.format_job = Some(FormatJob {
                    doc: d.opened_at,
                    total,
                    done,
                    cancel,
                    rx,
                    started: Instant::now(),
                });
            }
            Err(e) => self.flash(format!("Cannot format: {e}")),
        }
    }

    fn poll_format(&mut self) {
        let Some(job) = &self.format_job else { return };
        let Ok(r) = job.rx.try_recv() else { return };
        let job = self.format_job.take();
        let Some(d) = self
            .doc
            .as_mut()
            .filter(|d| job.as_ref().is_some_and(|j| j.doc == d.opened_at))
        else {
            return;
        };
        d.edit.formatting = false;
        let msg = match r {
            Ok((None, _)) => "Already formatted — nothing changed".to_owned(),
            Ok((Some(res), stats)) => {
                let len = d.src.len();
                let done = match &res {
                    Formatted::Memory(b) => {
                        d.commit_text(0, len, b, jv_core::edit::map::Group::New)
                    }
                    Formatted::Spill(span) => d.commit_spill(0, len, span),
                };
                match done {
                    Ok(_) => {
                        // The result is the document's own text now: show it as it is.
                        self.formatted = Some(false);
                        self.formatted_hint = false;
                        self.text_view = true;
                        d.text.cursor = Default::default();
                        d.text.anchor = None;
                        d.text.top = 0;
                        self.mark_search_stale();
                        format!(
                            "Formatted ({} → {}) — Ctrl+Z undoes it, Ctrl+S writes it into the file",
                            human_bytes(stats.read),
                            human_bytes(stats.written)
                        )
                    }
                    Err(e) => format!("Not formatted: {e}"),
                }
            }
            Err(FormatError::Cancelled) => "Format Document aborted — nothing changed".to_owned(),
            Err(e) => format!("Not formatted: {e}"),
        };
        self.flash(msg);
    }

    fn poll_export(&mut self) {
        let Some(job) = &self.export else { return };
        let Ok(r) = job.rx.try_recv() else { return };
        let msg = match r {
            Ok(n) => format!(
                "Exported: {} ({}, {:.1} s)",
                job.target.display(),
                human_bytes(n),
                job.started.elapsed().as_secs_f64()
            ),
            Err(e) => format!("Export failed: {e}"),
        };
        self.export = None;
        self.flash(msg);
    }

    /// The bars above the view: unsaved changes (or the crash-recovery restore), the
    /// formatted-view hint, the inapplicable-sidecar and lock notices, export progress.
    fn edit_banner(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &self.doc else { return };
        let dirty = is_dirty(d);
        let conflict = d.edit.conflict.clone().filter(|_| !self.conflict_hidden);
        let guard_error = d.edit.guard_error.clone();
        let sidecar = d.edit.sidecar_path().map(|p| p.display().to_string());
        let note = self.commit_note.clone();
        let restored = self.restored.clone().filter(|_| dirty);
        let hint = self.formatted_hint && self.text_view && self.formatted_on();
        if !dirty
            && conflict.is_none()
            && self.export.is_none()
            && self.format_job.is_none()
            && !hint
        {
            return;
        }
        let mut export = false;
        let mut save = false;
        let mut discard = false;
        let mut set_aside = false;
        let mut load_anyway = false;
        let mut cancel_export = false;
        let mut cancel_format = false;
        let mut keep = false;
        let mut drop_restored = false;
        let mut show_real = false;
        let mut hide_hint = false;
        egui::Panel::top("edits").show(ui, |ui| {
            ui.add_space(2.0);
            if let Some(c) = &conflict {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!(
                            "The file's sidecar cannot be applied ({}): {}.",
                            c.path.display(),
                            c.reason
                        ),
                    );
                    if c.unverified {
                        load_anyway = ui
                            .button("Load anyway")
                            .on_hover_text(
                                "Applies the modifications to the file as it is now. Choose this \
                                 only if no other program has edited the .json since (a backup or \
                                 sync tool that only touched its date is fine): edits applied to \
                                 changed content would corrupt it when saved",
                            )
                            .clicked();
                    }
                    // A live sidecar of another window is never set aside from here.
                    if !c.busy {
                        set_aside = ui
                            .button("Set sidecar aside (.bak)")
                            .on_hover_text(
                                "Renames it to .jvedit.bak (numbered if one exists already); the \
                                 file becomes editable afterwards",
                            )
                            .clicked();
                    }
                    if ui
                        .button("Open without it")
                        .on_hover_text("The sidecar stays in place; no editing in this session")
                        .clicked()
                    {
                        self.conflict_hidden = true;
                    }
                });
            }
            if let Some(r) = &restored {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "● Unsaved changes restored ({}){}",
                            r.when,
                            if r.torn {
                                " — the journal's damaged tail was cut off"
                            } else {
                                ""
                            }
                        ))
                        .color(PENDING)
                        .strong(),
                    )
                    .on_hover_text(
                        "jsonviewer did not close normally last time. These changes come from \
                         its crash-recovery journal; the file on disk is unchanged.",
                    );
                    keep = ui
                        .button("Keep")
                        .on_hover_text(
                            "Keep the changes: they stay unsaved until you save them (Ctrl+S); \
                             the file on disk is not touched",
                        )
                        .clicked();
                    drop_restored = ui
                        .button("Discard")
                        .on_hover_text(
                            "Drop the restored changes and show the file as it is on disk",
                        )
                        .clicked();
                });
            } else if dirty {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(
                            "● Unsaved changes — the file on disk is unchanged until you save.",
                        )
                        .color(PENDING)
                        .strong(),
                    )
                    .on_hover_text(match &sidecar {
                        Some(p) => format!("Crash-recovery journal: {p}"),
                        None => String::new(),
                    });
                    save = ui
                        .add_enabled(self.export.is_none(), egui::Button::new("Save"))
                        .on_hover_text(tip(Cmd::Save))
                        .on_disabled_hover_text("Export in progress")
                        .clicked();
                    export = ui
                        .add_enabled(self.export.is_none(), egui::Button::new("Save as…"))
                        .on_hover_text(
                            "Write the changed document to a new file; this one stays as it is",
                        )
                        .clicked();
                    discard = ui
                        .button("Discard changes…")
                        .on_hover_text(
                            "Drop every unsaved change and show the file as it is on disk",
                        )
                        .clicked();
                });
            }
            if dirty {
                if let Some(g) = &guard_error {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {g}"));
                }
                if let Some(n) = &note {
                    ui.label(RichText::new(n).color(PENDING));
                }
            }
            if hint {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("The formatted view is read-only.").strong());
                    ui.label("To type, switch to the file's real bytes.");
                    show_real = ui
                        .button("Show real bytes")
                        .on_hover_text(tip(Cmd::Formatted))
                        .clicked();
                    hide_hint = ui.button("Dismiss").clicked();
                });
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
                                "Export: {:.0}% · {:.0} MB/s",
                                frac * 100.0,
                                n as f64 / secs / 1e6
                            )),
                    );
                    cancel_export = ui.button("Abort").clicked();
                });
            }
            if let Some(job) = &self.format_job {
                ui.horizontal(|ui| {
                    let n = job.done.load(Ordering::Relaxed);
                    let frac = n as f32 / job.total.max(1) as f32;
                    let secs = job.started.elapsed().as_secs_f64().max(0.001);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(240.0)
                            .text(format!(
                                "Formatting: {:.0}% · {:.0} MB/s",
                                frac * 100.0,
                                n as f64 / secs / 1e6
                            )),
                    );
                    cancel_format = ui.button("Abort").clicked();
                });
            }
            ui.add_space(2.0);
        });
        if cancel_export && let Some(j) = &self.export {
            j.cancel.store(true, Ordering::Relaxed);
        }
        if cancel_format && let Some(j) = &self.format_job {
            j.cancel.store(true, Ordering::Relaxed);
        }
        if export {
            self.start_export();
        }
        if save {
            self.request_save(After::Nothing);
        }
        if discard {
            self.confirm_discard = true;
        }
        if keep {
            self.restored = None;
            self.flash("Restored changes kept — save them with Ctrl+S");
        }
        if drop_restored && let Some(d) = &mut self.doc {
            match d.discard_sidecar() {
                Ok(()) => {
                    self.reload_now();
                    self.flash("Restored changes discarded — the file is shown as it is on disk");
                }
                Err(e) => self.flash(format!("Cannot discard the restored changes: {e}")),
            }
        }
        if show_real {
            self.set_formatted(false);
        }
        if hide_hint {
            self.formatted_hint = false;
        }
        if load_anyway && let Some(d) = &mut self.doc {
            match d.load_trusting_date() {
                Ok(()) => {
                    self.reload_now();
                    self.restored = None;
                    self.flash("Sidecar re-anchored to the file's new date");
                }
                Err(e) => self.flash(format!("Cannot load the sidecar: {e}")),
            }
        }
        if set_aside && let Some(d) = &mut self.doc {
            match d.discard_sidecar() {
                Ok(()) => {
                    self.reload_now();
                    self.flash("Sidecar set aside (.jvedit.bak)");
                }
                Err(e) => self.flash(format!("Cannot set the sidecar aside: {e}")),
            }
        }
    }

    /// Commits an approved jq replacement as one edit, unless the document changed since its run.
    fn apply_replacement(&mut self, r: Replacement) {
        let refusal = self.edit_refusal();
        let Some(d) = &mut self.doc else { return };
        let refused = if let Some(why) = refusal {
            format!("Not replaced: {why}")
        } else if edit_key(d) != r.key {
            "Not replaced: the document changed since the run — run it again".to_owned()
        } else {
            match d.commit(&Op::Replace {
                path: r.path,
                value: r.text,
            }) {
                Ok(o) => {
                    self.mark_search_stale();
                    self.flash(format!("{} — Ctrl+Z: undo", o.label));
                    return;
                }
                Err(e) => format!("Not replaced: {e}"),
            }
        };
        self.query.message = Some(refused.clone());
        self.flash(refused);
    }

    /// A mutation run ended: plan its edits on another thread; a finished plan opens the
    /// preview.
    pub fn pump_mutation(&mut self) {
        if let Some(run) = self.query.mutation_done.take()
            && let Some(d) = &self.doc
        {
            let (target, file, label) = run.into_parts();
            match d.plan_mutation_preview(target, file.clone(), label.clone()) {
                Ok(pending) => {
                    self.query.planning = Some(Planning {
                        pending,
                        since: Instant::now(),
                        label,
                    });
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&file);
                    self.query.message = Some(format!("Not changed: {e}"));
                }
            }
        }
        self.query.poll_planning();
    }

    /// Commits an approved whole-file mutation as one transaction (one Ctrl+Z); refused if
    /// the document changed since it was planned. `Some(ms)`: applied in that time.
    pub fn apply_mutation(&mut self, m: ReadyMutation) -> Option<f64> {
        let refusal = self.edit_refusal();
        let Some(d) = &mut self.doc else { return None };
        let edits = m.plan.preview.edits;
        let refused = if let Some(why) = refusal {
            format!("Not changed: {why}")
        } else {
            let t = Instant::now();
            match d.commit_planned(m.plan.planned) {
                Ok(o) => {
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    self.mark_search_stale();
                    let text = format!(
                        "{} — {} applied in {ms:.0} ms — Ctrl+Z: undo",
                        o.label,
                        count(edits as u64, "edit")
                    );
                    self.query.stale = false;
                    self.query.message = Some(text.clone());
                    self.flash(text);
                    return Some(ms);
                }
                Err(e) => format!("Not changed: {e}"),
            }
        };
        self.query.message = Some(refused.clone());
        self.flash(refused);
        None
    }

    fn show_dialogs(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.query.show_replacement(ctx) {
            self.apply_replacement(r);
        }
        if let Some(m) = self.query.show_mutation(ctx) {
            self.apply_mutation(m);
        }
        if std::mem::take(&mut self.query.export_requested) {
            self.start_mutation_export();
        }
        if let (Some(dlg), Some(d)) = (&mut self.dialog, &mut self.doc) {
            match dlg.show(ctx, d) {
                DialogResult::Open => {}
                DialogResult::Cancelled => self.dialog = None,
                DialogResult::Committed(labels) => {
                    self.dialog = None;
                    self.mark_search_stale();
                    self.flash(format!("{} — Ctrl+Z: undo", labels.join("; ")));
                }
            }
        }
        if let Some(after) = self.unsaved_prompt.clone() {
            let name = self.doc.as_ref().map_or_else(
                || "the file".to_owned(),
                |d| crate::save_ui::file_name(&d.path),
            );
            match crate::save_ui::show_prompt(ctx, &name) {
                None => {}
                Some(Choice::Cancel) => self.unsaved_prompt = None,
                Some(Choice::Save) => {
                    self.unsaved_prompt = None;
                    self.request_save(after);
                }
                Some(Choice::DontSave) => {
                    self.unsaved_prompt = None;
                    // The crash-recovery journal goes with the changes.
                    match self.doc.as_mut().map(OpenDoc::discard_sidecar) {
                        Some(Err(e)) => self.flash(format!("Cannot drop the changes: {e}")),
                        _ => {
                            self.restored = None;
                            self.perform(after);
                        }
                    }
                }
            }
        }
        if self.undo_warning.is_some() {
            match crate::save_ui::show_undo_warning(ctx) {
                None => {}
                Some(false) => self.undo_warning = None,
                Some(true) => {
                    if let Some((input, plan, after)) = self.undo_warning.take() {
                        self.run_save(input, plan, after);
                    }
                }
            }
        }
        if let Some(m) = &self.save_error
            && crate::save_ui::show_error(ctx, m)
        {
            self.save_error = None;
        }
        if self.confirm_discard {
            let n = self.doc.as_ref().map_or(0, |d| d.src.map.pending());
            let mut close = false;
            let mut go = false;
            egui::Window::new("Discard changes")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!("Discard {}?", count(n as u64, "unsaved change")));
                    ui.label("The file on disk stays as it is.");
                    ui.label(RichText::new("This cannot be undone.").strong());
                    ui.horizontal(|ui| {
                        go = ui.button("Discard").clicked();
                        close = ui.button("Cancel").clicked();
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
                        self.reload_now();
                        self.flash(format!("{} discarded", count(n as u64, "change")));
                    }
                    Err(e) => self.flash(format!("Discard failed: {e}")),
                }
            } else if close {
                self.confirm_discard = false;
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        // A narrow window (e.g. a side panel) wraps onto more rows, with the settings at the
        // end, instead of cutting the buttons off at the edge.
        if ui.available_width() < 840.0 {
            ui.horizontal_wrapped(|ui| {
                self.toolbar_buttons(ui);
                self.toolbar_settings(ui);
            });
            return;
        }
        ui.horizontal(|ui| {
            self.toolbar_buttons(ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.toolbar_settings(ui);
            });
        });
    }

    fn toolbar_buttons(&mut self, ui: &mut egui::Ui) {
        if ui.button("Open…").on_hover_text(tip(Cmd::Open)).clicked() {
            self.run_cmd(ui.ctx(), Cmd::Open);
        }
        // No emoji in the toolbar: a missing glyph on the FIRST frame loads a system emoji font
        // (system_fonts), which delayed the first rows by 3–6 ms (measured).
        if ui
            .add_enabled(self.last_path.is_some(), egui::Button::new("Reload"))
            .on_hover_text(tip(Cmd::Reload))
            .clicked()
        {
            self.reload();
        }
        ui.separator();
        let has_doc = self.doc.is_some();
        if ui
            .selectable_label(!self.text_view, "Tree")
            .on_hover_text(tip(Cmd::TreeView))
            .clicked()
        {
            self.text_view = false;
        }
        if ui
            .selectable_label(self.text_view, "Text")
            .on_hover_text(format!(
                "{}. Fold with the arrows in the margin or {}, go to line with {}, select with the mouse or Shift+arrows, copy with {}",
                tip(Cmd::TextView),
                crate::actions::fold_keys(),
                crate::actions::shortcut(Cmd::GoToLine).unwrap_or_default(),
                crate::actions::shortcut(Cmd::CopyValue).unwrap_or_default(),
            ))
            .clicked()
        {
            self.text_view = true;
        }
        if self.text_view && has_doc {
            let on = self.formatted_on();
            if ui
                .selectable_label(on, "Formatted")
                .on_hover_text(tip(Cmd::Formatted))
                .clicked()
            {
                self.set_formatted(!on);
            }
        }
        if self.text_view && (self.formatted_on() || !has_doc) {
            ui.checkbox(&mut self.inline, "Short arrays on one line")
                .on_hover_text(
                    "Arrays and objects of a few plain values (up to 120 bytes) on one line, e.g. [x, y, z]. Off: every value on its own line, like a formatter would print it.",
                );
        }
        ui.separator();
        // Tree-only buttons: the text view folds from its gutter (and keeps the toolbar
        // narrow enough for a half-screen window).
        if !self.text_view
            && ui
                .add_enabled(has_doc, egui::Button::new("Expand"))
                .on_hover_text(tip(Cmd::ExpandAll))
                .clicked()
            && let Some(d) = &mut self.doc
        {
            let p = d.view.selected.clone().unwrap_or_else(|| vec![0]);
            let n = d.expand_all(&p, 10_000, 5);
            self.flash(format!("{} expanded", count(n as u64, "container")));
        }
        if !self.text_view
            && ui
                .add_enabled(has_doc, egui::Button::new("Collapse"))
                .on_hover_text(tip(Cmd::CollapseAll))
                .clicked()
            && let Some(d) = &mut self.doc
        {
            d.collapse_all();
        }
        if ui
            .add_enabled(has_doc, egui::Button::new("Search"))
            .on_hover_text(tip(Cmd::Search))
            .clicked()
        {
            self.search.open = true;
            self.search.focus = true;
        }
        if ui
            .add_enabled(
                has_doc,
                egui::Button::selectable(self.query.open, "Query (jq)"),
            )
            .on_hover_text(tip(Cmd::Query))
            .clicked()
        {
            self.toggle_query();
        }
        ui.separator();
        if let Some(d) = &self.doc {
            let (u, r) = (d.src.map.pending() > 0, d.src.map.can_redo());
            let undo = ui
                .add_enabled(u, egui::Button::new("↶"))
                .on_hover_text(format!(
                    "Undo ({}){}",
                    crate::actions::shortcut(Cmd::Undo).unwrap_or_default(),
                    d.src
                        .map
                        .last_label()
                        .map_or(String::new(), |l| format!(": {l}"))
                ));
            crate::a11y::name(&undo, "Undo");
            if undo.clicked() {
                self.undo();
            }
            let redo = ui
                .add_enabled(r, egui::Button::new("↷"))
                .on_hover_text(format!(
                    "Redo ({})",
                    crate::actions::shortcut(Cmd::Redo).unwrap_or_default()
                ));
            crate::a11y::name(&redo, "Redo");
            if redo.clicked() {
                self.redo();
            }
        }
    }

    fn toolbar_settings(&mut self, ui: &mut egui::Ui) {
        let label = if self.dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        if ui.button(label).on_hover_text(tip(Cmd::Theme)).clicked() {
            self.set_dark(ui.ctx(), !self.dark);
        }
        // pread mode (no mmap) — takes effect from the next open.
        let resp = ui
            .add_enabled(
                !self.force_pread && !self.force_mmap,
                egui::Checkbox::new(&mut self.prefer_pread, "No mmap"),
            )
            .on_hover_text(MMAP_HELP);
        if resp.changed() {
            self.flash(if cfg!(unix) && !self.prefer_pread {
                concat!(
                    "mmap from the next open — if another program truncates the file, ",
                    "the app crashes (SIGBUS)"
                )
            } else {
                "The setting takes effect from the next open"
            });
        }
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let mut start = false;
        let mut nav: Option<bool> = None;
        let mut close = false;
        ui.horizontal(|ui| {
            // Close first (from the right), so the counter and the messages cut short instead
            // of running under it in a narrow window.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").on_hover_text("Esc").clicked() {
                    close = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label("Search:");
                    for (scope, label, tip) in ScopeUi::ALL {
                        ui.selectable_value(&mut self.search.scope, scope, label)
                            .on_hover_text(tip);
                    }
                    let pair = self.search.scope == ScopeUi::Pair;
                    let hint = match self.search.scope {
                        ScopeUi::All => "key or value…",
                        ScopeUi::Keys => "text in a key…",
                        ScopeUi::Values => "text in a value…",
                        ScopeUi::Pair => "key (exact)",
                    };
                    // The fields give way in a narrow window so Find / Previous / Next / Close still fit.
                    let room = (ui.available_width() - 380.0).clamp(120.0, 320.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.search.text)
                            .desired_width(if pair { room / 2.0 } else { room })
                            .hint_text(hint),
                    );
                    crate::a11y::name(&resp, if pair { "Search key" } else { "Search" });
                    let value_resp = pair.then(|| {
                        ui.label("=");
                        let v = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.search.value_text)
                                    .desired_width(room / 2.0)
                                    .hint_text("value contains…"),
                            )
                            .on_hover_text("Empty: any value");
                        crate::a11y::name(&v, "Search value");
                        v
                    });
                    if self.search.focus {
                        resp.request_focus();
                        self.search.focus = false;
                    }
                    let fields = [Some(&resp), value_resp.as_ref()];
                    // A field that let go of the focus this frame (Enter, Tab) still owns this
                    // frame's keys: the text view must not see that Enter as a new line.
                    self.search.has_focus = fields
                        .iter()
                        .flatten()
                        .any(|r| r.has_focus() || r.lost_focus());
                    let entered = fields.iter().flatten().any(|r| r.lost_focus())
                        && ui.input(|i| i.key_pressed(Key::Enter));
                    if entered {
                        let same = self.search.query.as_ref() == Some(&self.search.query());
                        if same && !self.search.hits.is_empty() {
                            nav = Some(!ui.input(|i| i.modifiers.shift));
                        } else {
                            start = true;
                        }
                        // Keep typing where Enter was pressed.
                        match &value_resp {
                            Some(v) if v.lost_focus() => v.request_focus(),
                            _ => self.search.focus = true,
                        }
                    }
                    let aa = ui
                        .toggle_value(&mut self.search.case_insensitive, "Aa")
                        .on_hover_text("ASCII case-insensitive");
                    crate::a11y::name(&aa, "Case-insensitive");
                    if ui.button("Find").clicked() {
                        start = true;
                    }
                    if ui
                        .add_enabled(
                            !self.search.hits.is_empty(),
                            egui::Button::new("< Previous"),
                        )
                        .clicked()
                    {
                        nav = Some(false);
                    }
                    if ui
                        .add_enabled(!self.search.hits.is_empty(), egui::Button::new("Next >"))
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
                            format!(" (first {} navigable)", group(s.hits.len() as u64))
                        } else {
                            String::new()
                        };
                        let progress = match (&self.doc, s.done) {
                            (Some(d), false) if !d.src.is_empty() => format!(
                                " · searching… {:.0}%",
                                s.scanned as f64 * 100.0 / d.src.len() as f64
                            ),
                            _ => s
                                .elapsed
                                .map_or(String::new(), |e| format!(" · {} ms", e.as_millis())),
                        };
                        format!("{cur} / {}{capped}{progress}", count(s.total, "hit"))
                    };
                    let warn = ui.visuals().warn_fg_color;
                    if self.search.stale && ui.button("Search again").clicked() {
                        start = true;
                    }
                    ui.add(egui::Label::new(info).truncate());
                    if let Some(m) = &self.search.message {
                        ui.add(egui::Label::new(egui::RichText::new(m).color(warn)).truncate());
                    }
                    if self.search.stale {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "Content changed (reload / edit) — previous hits are stale.",
                                )
                                .color(warn),
                            )
                            .truncate(),
                        );
                    }
                });
            });
        });
        // Hit context on its own line (so the hit is not cut off even in a narrow window).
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
                    .on_hover_text("Context of the hit in the file");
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
            self.search.has_focus = false;
            self.search.handle = None;
        }
    }

    /// Window title: the open file, with `●` while it has unsaved changes (like an editor tab).
    pub fn title_text(&self) -> String {
        if let Some(j) = &self.save {
            // Unsaved until the save finishes.
            return format!("● {} — jsonviewer", j.name());
        }
        self.doc.as_ref().map_or_else(
            || "jsonviewer".to_owned(),
            |d| {
                let name = crate::save_ui::file_name(&d.path);
                let dot = if is_dirty(d) { "● " } else { "" };
                format!("{dot}{name} — jsonviewer")
            },
        )
    }

    fn sync_title(&mut self, ctx: &egui::Context) {
        let title = self.title_text();
        if self.title != title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    /// The status bar's left side: the file and its metrics, or a fresh message in their place.
    /// `Some(offset)`: the error button was clicked.
    fn status_left(&self, ui: &mut egui::Ui) -> Option<u64> {
        let mut jump = None;
        // A label only where it fits whole: a narrow window drops the metrics one by one.
        let fit = |ui: &mut egui::Ui, t: RichText| {
            let w = egui::WidgetText::from(t.clone())
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                )
                .size()
                .x;
            (w <= ui.available_width()).then(|| ui.label(t))
        };
        let flash = self
            .status
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(4))
            .map(|(m, _)| m.clone());
        // A fresh message (e.g. "Copied …", "Saved in place …") takes all the room left.
        let show_flash = |ui: &mut egui::Ui, m: &str| {
            let w = ui.available_width().max(40.0);
            ui.add_sized(
                [w, ui.spacing().interact_size.y],
                egui::Label::new(RichText::new(m).italics()).truncate(),
            )
            .on_hover_text(m);
        };
        let Some(d) = &self.doc else {
            fit(
                ui,
                RichText::new(format!(
                    "{}: keyboard shortcuts · {}: all commands",
                    crate::actions::shortcut(Cmd::Shortcuts).unwrap_or_default(),
                    crate::actions::shortcut(Cmd::Palette).unwrap_or_default(),
                )),
            );
            if let Some(m) = &flash {
                show_flash(ui, m);
            }
            return None;
        };
        let name = d.path.file_name().map_or_else(
            || d.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        // At most half the room: a long name must leave space for the rest.
        let half = egui::vec2(ui.available_width() / 2.0, ui.spacing().interact_size.y);
        ui.allocate_ui(half, |ui| {
            ui.add(egui::Label::new(RichText::new(&name).strong()).truncate())
                .on_hover_text(d.path.display().to_string());
        });
        if is_dirty(d) {
            ui.label(RichText::new("●").strong())
                .on_hover_text("Unsaved changes (Ctrl+S saves)");
        }
        // Parse errors before the metrics: the button stays reachable in a narrow window.
        if d.skel.error_count > 0 {
            let first = d.skel.errors.first().copied();
            let label = format!("(!) {}", count(d.skel.error_count, "error"));
            let hover = first.map_or(String::new(), |e| {
                let line = d
                    .skel
                    .line_of(&d.src.base, e.offset)
                    .map_or(String::new(), |l| format!("line {}, ", l + 1));
                format!("First: {}{} — click to jump", line, e)
            });
            if ui
                .add(egui::Button::new(
                    RichText::new(label).color(ui.visuals().error_fg_color),
                ))
                .on_hover_text(hover)
                .clicked()
            {
                // Error offsets are original offsets: translate them to logical ones in an
                // edited document.
                jump = first.map(|e| d.ix().logical_of_orig(e.offset));
            }
        }
        if let Some(e) = &d.index_error {
            let red = ui.visuals().error_fg_color;
            ui.add(
                egui::Label::new(RichText::new(format!("index error: {e}")).color(red)).truncate(),
            );
        }
        // In a narrow window a message pushes the metrics out.
        let metrics = flash.is_none() || ui.available_width() > 640.0;
        if metrics {
            fit(ui, RichText::new(human_bytes(d.src.len())));
            fit(
                ui,
                RichText::new(match d.skel.format {
                    jv_core::Format::Json => "JSON",
                    jv_core::Format::Ndjson => "NDJSON",
                }),
            );
            let (mode, tip) = match (d.src.mode(), d.src.fallback_reason()) {
                (Mode::Mmap, _) => ("mmap", "Memory-mapped file (default)".to_owned()),
                (Mode::Pread, Some(r)) => ("pread (fallback)", r.to_owned()),
                (Mode::Pread, None) => (
                    "pread",
                    "Positioned reads with a 4 MiB page cache (no mmap)".to_owned(),
                ),
            };
            if let Some(r) = fit(ui, RichText::new(mode).weak()) {
                r.on_hover_text(tip);
                ui.separator();
            }
        }
        // While indexing, a fresh message takes the place of the (still growing) element count.
        if metrics && !(d.indexing() && flash.is_some()) {
            let root_n = d.ix().root_children();
            let elems = if d.skel.format == jv_core::Format::Ndjson {
                count(root_n, "row")
            } else {
                let top = d
                    .skel
                    .containers
                    .get(1)
                    .filter(|c| c.parent == 0)
                    .and_then(|_| d.ix().container(1))
                    .map(|c| c.child_count);
                top.map_or_else(
                    || count(root_n, "top-level value"),
                    |n| format!("{} in the root", count(n, "item")),
                )
            };
            if fit(ui, RichText::new(elems)).is_some() {
                ui.separator();
            }
        }
        if d.indexing() && ui.available_width() >= 120.0 {
            let pct = d.skel.indexed_until as f64 * 100.0 / d.src.base.len().max(1) as f64;
            ui.add(
                egui::ProgressBar::new((pct / 100.0) as f32)
                    .desired_width(120.0)
                    .text(format!("index {pct:.0}%")),
            );
        }
        // A message from a reopen after a commit (reflink / tail shift) stays visible during
        // reindexing too.
        if let Some(m) = &flash {
            show_flash(ui, m);
        } else {
            if let Some(t) = d.indexed_after
                && !d.indexing()
            {
                fit(
                    ui,
                    RichText::new(format!("index done: {:.2} s", t.as_secs_f64())),
                );
            }
            if let Some(t) = d.first_rows_after {
                fit(
                    ui,
                    RichText::new(format!("first rows: {} ms", t.as_millis())),
                );
            }
        }
        jump
    }

    /// The running save in the status bar: progress, rate, time left, and Cancel while the
    /// engine still allows it (it no longer does once the original file is being rewritten).
    fn save_progress(&self, ui: &mut egui::Ui) {
        let Some(job) = &self.save else { return };
        ui.label(RichText::new(job.name()).strong());
        ui.label(RichText::new("●").strong());
        ui.add(
            egui::ProgressBar::new(job.fraction())
                .desired_width(160.0)
                .text(format!("{:.0}%", job.fraction() * 100.0)),
        );
        ui.label(job.progress_text());
        let cancellable = job.cancellable.load(Ordering::Relaxed);
        let cancelling = job.cancel.load(Ordering::Relaxed);
        if ui
            .add_enabled(cancellable && !cancelling, egui::Button::new("Cancel"))
            .on_hover_text("Stop saving; the file stays as it was")
            .on_disabled_hover_text(if cancelling {
                "Cancelling…"
            } else {
                "The file is being rewritten now: stopping halfway would leave it broken, so the \
                 save runs to the end"
            })
            .clicked()
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let mem = self.sample_memory(false);
        let peak = self.peak_ws;
        let mut jump_error: Option<u64> = None;
        let mut to_real = false;
        // The right side first (editor position, diagnostics), the file's information in what is
        // left: in a narrow window the left side is cut, nothing overlaps.
        let width = ui.available_width();
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.text_view
                    && let Some(d) = &self.doc
                    && let Some(pos) = if !self.formatted_on() {
                        &d.raw.status
                    } else {
                        &d.text.status
                    }
                {
                    // Like an editor's status bar: position, indentation, encoding, line ends.
                    if width > 640.0 {
                        if let Some(eol) = d.text.eol {
                            ui.label(eol).on_hover_text("Line ends in the file (the text view and copying use LF)");
                        }
                        ui.label("UTF-8");
                        ui.label("Spaces: 2").on_hover_text("Indentation of the text view");
                    }
                    ui.label(RichText::new(pos).strong());
                    if self.formatted_on()
                        && ui
                            .small_button("Read-only")
                            .on_hover_text(
                                "The formatted view is read-only. Click to edit the file's \
                                 real bytes (turns Formatted off)",
                            )
                            .clicked()
                    {
                        to_real = true;
                    }
                    ui.separator();
                }
                // The diagnostics give way to the file's own information.
                if ui.available_width() > 1000.0 {
                    if let Some((ws, private)) = mem {
                        ui.label(format!("RAM: {} (peak {}) · private {}", human_bytes(ws), human_bytes(peak), human_bytes(private)))
                            .on_hover_text("Working set / RSS: also includes the currently touched pages of the mmapped file (shared, the OS can reclaim them at any time). Private: the process's own allocations.");
                    }
                    ui.label(format!("UI: {:.1} ms", self.last_frame_cpu.as_secs_f64() * 1000.0)).on_hover_text("CPU time of the last frame (building the UI)");
                    if let Some(t) = self.first_frame_after {
                        ui.label(format!("startup: {} ms", t.as_millis())).on_hover_text("From process start to the first frame");
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let clip = ui.clip_rect().intersect(ui.max_rect());
                    ui.set_clip_rect(clip);
                    if self.save.is_some() {
                        self.save_progress(ui);
                    } else {
                        jump_error = self.status_left(ui);
                    }
                });
            });
        });
        if let (Some(off), Some(d)) = (jump_error, &mut self.doc)
            && let Err(e) = d.jump_to_offset(off)
        {
            self.flash(e);
        }
        if to_real {
            self.set_formatted(false);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        let ctx = ui.ctx().clone();
        if self.ui_map.is_some() {
            crate::ui_map::UiMap::begin(&ctx);
        }
        if self.first_frame_after.is_none() {
            self.first_frame_after = Some(self.t0.elapsed());
        }
        self.sync_title(&ctx);
        // Drag & drop
        let dropped: Option<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(p) = dropped {
            self.open(p);
        }
        // Closing with unsaved changes asks first (or waits for a running save).
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.shift_job.is_none()
            && (self.save.is_some() || self.doc.as_ref().is_some_and(is_dirty))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.request(After::Close);
        }
        // Closing without a question: a clean document's sidecar goes with it.
        if ctx.input(|i| i.viewport().close_requested())
            && self.save.is_none()
            && let Some(d) = &mut self.doc
        {
            d.drop_clean_session();
        }
        let dialogs = self.dialog.is_some()
            || self.query.replacement.is_some()
            || self.query.mutation.is_some()
            || self.confirm_discard
            || self.unsaved_prompt.is_some()
            || self.undo_warning.is_some()
            || self.save_error.is_some()
            || self.save.is_some()
            || self.shift_offer.is_some()
            || self.shift_job.is_some();
        // App-wide shortcuts, from the action table (src/actions.rs).
        for cmd in crate::actions::pressed(&ctx, |c| self.key_live(c, dialogs)) {
            // A key of a command that cannot run now does nothing (the palette says why).
            if self.cmd_available(cmd).is_ok() {
                self.run_cmd(&ctx, cmd);
            }
        }
        // The palette and the F1 sheet take their keys before the views do.
        let mut pal_state = std::mem::take(&mut self.palette);
        let picked = pal_state.show(&ctx, |c| self.cmd_available(c));
        self.palette = pal_state;
        match picked {
            Some(Ok(cmd)) => self.run_cmd(&ctx, cmd),
            Some(Err(why)) => self.flash(why),
            None => {}
        }
        if self.shortcuts_open {
            self.shortcuts_open = crate::actions::show_shortcuts(&ctx);
        }
        let modal = dialogs || self.palette.open || self.shortcuts_open;
        self.poll_export();
        self.poll_format();
        self.poll_shift();
        self.poll_save();
        // Change watching: the thread checks every 1.5 s while focused and wakes us only on change;
        // without focus it sleeps. Here we only report focus and pick up the result.
        self.watch.set_focused(ctx.input(|i| i.focused));
        if let Some(st) = self.watch.take() {
            self.on_file_state(st);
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
        self.rerun_stale_search();
        self.query.pump();
        self.pump_mutation();
        busy |= self.search.handle.is_some()
            || self.query.running()
            || self.query.planning.is_some()
            || self.export.is_some()
            || self.format_job.is_some()
            || self.save.is_some()
            || self.shift_job.is_some();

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
                        NoticeKind::Changed => "Reload (F5)",
                        _ => "Retry (F5)",
                    };
                    reload = ui.button(label).clicked();
                    hide = ui.button("Hide").clicked();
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
        // A closed bar has no field with the focus: the keys belong to the view again.
        if !self.search.open || self.doc.is_none() {
            self.search.has_focus = false;
        }
        let announce = self
            .status
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(4))
            .map_or("", |(m, _)| m.as_str());
        crate::a11y::announce(ui.ctx(), announce);
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(2.0);
            self.status_bar(ui);
            ui.add_space(2.0);
        });
        if self.query.open && self.doc.is_some() {
            egui::Panel::bottom("query")
                .resizable(true)
                .default_size(260.0)
                .min_size(120.0)
                .show(ui, |ui| {
                    ui.add_space(2.0);
                    self.query_panel(ui);
                });
        }
        let pal = palette(ui.visuals().dark_mode);
        let keyboard = !self.search.has_focus && !self.query.has_focus && !modal;
        // Tree edits are always offered; `handle_actions` says why one cannot run now.
        let editing = true;
        let formatted = self.formatted_on();
        let mut actions = Vec::new();
        let mut welcome_cmd = None;
        let mut raw_edited = false;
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
                            retry = ui.button("Retry (F5)").clicked();
                        }
                    });
                    if retry {
                        self.reload();
                    }
                }
                match &mut self.doc {
                    // Non-text (binary / UTF-16) file — a clear message instead of 200 000
                    // errors.
                    Some(d) if d.content != Content::Text && !d.indexing() && d.indexed_after.is_none() => {
                        let what = match d.content {
                            Content::Utf16Le => "UTF-16LE encoded text",
                            Content::Utf16Be => "UTF-16BE encoded text",
                            _ => "binary content (NUL bytes / control characters)",
                        };
                        let mut start = false;
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() / 3.0);
                            ui.heading("This file is not UTF-8 JSON");
                            ui.label(format!("Based on the first 8 KiB: {what}."));
                            if matches!(d.content, Content::Utf16Le | Content::Utf16Be) {
                                ui.label("Convert it to UTF-8 (e.g. PowerShell: Get-Content x.json | Set-Content -Encoding utf8 y.json).");
                            }
                            ui.add_space(8.0);
                            start = ui.button("Open anyway (as text)").clicked();
                        });
                        if start && let Err(e) = d.start_index() {
                            self.error = Some(e.to_string());
                        }
                    }
                    Some(d) if self.text_view => {
                        self.was_text = true;
                        let layout = jv_core::nav::lines::Layout { inline: self.inline };
                        // Formatted: the read-only pretty layout; off: the file's real bytes,
                        // editable (the raw view).
                        let hits = crate::search_marks::Hits {
                            all: if self.search.stale { &[] } else { &self.search.hits },
                            current: self.search.current,
                            search: self.search.started,
                            // A closed search bar shows no ticks (its hits stay for F3 /
                            // reopening).
                            hidden: !self.search.open,
                        };
                        actions = if formatted {
                            d.text.minimap.off = self.minimap_off;
                            let a = d.show_text(ui, &pal, keyboard, editing, layout, hits);
                            self.minimap_off = d.text.minimap.off;
                            a
                        } else {
                            d.raw.minimap.off = self.minimap_off;
                            let before = (d.src.map.version, d.src.map.add.len());
                            let a = d.show_raw(ui, &pal, keyboard, hits);
                            self.minimap_off = d.raw.minimap.off;
                            // Typed here: the search hits and jq results are of the old bytes.
                            raw_edited = before != (d.src.map.version, d.src.map.add.len());
                            a
                        };
                    }
                    Some(d) => {
                        // Back from the text view: the tree opens at the text cursor's node.
                        if std::mem::take(&mut self.was_text)
                            && let Some(p) = d.view.selected.clone()
                            && let Some(row) = d.reveal_path(&p)
                        {
                            d.view.top_row = row.saturating_sub(d.view.visible_rows / 2);
                            d.view.frac = 0.0;
                        }
                        actions = d.show_tree(ui, &pal, keyboard, editing);
                    }
                    None if self.save.is_some() => {
                        let name = self.save.as_ref().map(SaveJob::name).unwrap_or_default();
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() / 3.0);
                            ui.heading(format!("Saving {name}…"));
                            ui.label("The file opens again when the save is done.");
                        });
                    }
                    None => {
                        if let Some(cmd) = welcome(ui, pal.dim) {
                            welcome_cmd = Some(cmd);
                        }
                    }
                }
            });
        if raw_edited {
            self.mark_search_stale();
        }
        // Typing into the formatted (read-only) view: offer the real bytes.
        if self.text_view
            && formatted
            && keyboard
            // The text view holds the focus itself; its "Go to line" field takes typing.
            && self.doc.as_ref().is_some_and(|d| d.text.goto.is_none())
            && ctx.input(|i| {
                i.events.iter().any(|e| match e {
                    egui::Event::Text(t) => !t.is_empty(),
                    egui::Event::Key {
                        key: Key::Backspace,
                        pressed: true,
                        ..
                    } => true,
                    _ => false,
                })
            })
        {
            self.formatted_hint = true;
        }
        self.handle_actions(&ctx, actions);
        if let Some(cmd) = welcome_cmd {
            match self.cmd_available(cmd) {
                Ok(()) => self.run_cmd(&ctx, cmd),
                Err(why) => self.flash(why),
            }
        }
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
        crate::actions::open_links(&ctx);
        if let Some(m) = &mut self.ui_map {
            m.end(&ctx);
        }
        self.last_frame_cpu = frame_start.elapsed();
        if let Some(d) = &mut self.doc {
            crate::rawview::log_frame(d, self.last_frame_cpu);
        }
    }

    /// Scripted tests (JV_UI_MAP): see [`crate::ui_map::UiMap::filter_input`].
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(m) = &mut self.ui_map {
            m.filter_input(raw);
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "dark", &self.dark);
        eframe::set_value(storage, PREAD_KEY, &self.prefer_pread);
        eframe::set_value(storage, TEXT_VIEW_KEY, &self.text_view);
        eframe::set_value(storage, INLINE_KEY, &self.inline);
        eframe::set_value(storage, MINIMAP_OFF_KEY, &self.minimap_off);
    }

    /// The window clear color follows the theme (fixed dark by default).
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}

#[cfg(test)]
#[path = "gui_tests.rs"]
mod gui_tests;

#[cfg(test)]
mod open_retry_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_momentary_lock_is_waited_out() {
        let mut n = 0;
        let r = retry_while_locked(|| {
            n += 1;
            if n < 3 {
                Err(CoreError::Io(std::io::Error::from_raw_os_error(32)))
            } else {
                Ok(n)
            }
        });
        assert_eq!(r.ok(), Some(3));
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut n = 0;
        let r: Result<(), _> = retry_while_locked(|| {
            n += 1;
            Err(CoreError::Io(std::io::ErrorKind::NotFound.into()))
        });
        assert!(r.is_err());
        assert_eq!(n, 1);
    }
}
