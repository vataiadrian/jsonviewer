//! "Query (jq)" panel (ARCHITECTURE.md §16): a jq filter on the selected node, or on every
//! NDJSON record / array element (stream), run in the `--jq-worker` process. The UI only drains
//! events; Cancel kills the worker. A run can also export its outputs (JSON Lines, or one array
//! for a stream over an array), replace the selected node with its single output, or change
//! the whole file with it (`mutate.rs`), after a preview, as one undoable edit.

use crate::doc::OpenDoc;
use crate::editing::{MutationPlan, Pending};
use crate::mutate::{self, Engine};
use crate::util::{count, group, human_bytes};
use eframe::egui::{self, Key, Modifiers, RichText};
use jv_core::Format;
use jv_core::edit::ops::{MAX_DRAFT, check_draft};
use jv_core::jq::client::{self, Caps, Outcome, QueryEvent, QueryHandle};
use jv_core::jq::edits;
use jv_core::jq::layout::Layout;
use jv_core::jq::mutation::{self, Literal};
use jv_core::jq::proto::{Job, Limits, Mode, Progress, Sink, SinkFormat};
use jv_core::jq::{
    DEPTH_LIMIT, MEMORY_LIMIT, NODE_LIMIT, RECORD_LIMIT, STREAM_PREVIEW, default_threads,
};
use jv_core::window::Kind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Outputs kept with their text (the rest are counted).
pub const MAX_OUTPUTS: u64 = 10_000;
/// Text kept per output of a node query.
const PREVIEW: u32 = 64 << 10;
/// Text kept across outputs.
const TEXT_CAP: u64 = 16 << 20;
/// Characters of an output shown in its list row.
const ROW_CHARS: usize = 240;
/// Record errors kept with their message.
const MAX_ERRORS: usize = 100;
/// Text of the current and the new value shown in the replacement preview.
const REPLACE_PREVIEW: usize = 32 << 10;

/// A ready-made filter of the Examples menu.
pub struct Example {
    pub label: &'static str,
    pub code: &'static str,
    /// One line on what it does.
    pub what: &'static str,
}

const fn ex(label: &'static str, code: &'static str, what: &'static str) -> Example {
    Example { label, code, what }
}

/// Examples of a node query (the input is the selected node, typically an array of objects).
#[rustfmt::skip]
pub const EXAMPLES: &[Example] = &[
    ex("Filter by field", r#".[] | select(.status == "error")"#,
        "Every element whose status is \"error\""),
    ex("Extract fields", ".[] | {id, name}",
        "A smaller object per element with only id and name"),
    ex("One field as an array", "map(.name)", "The name of every element, in one array"),
    ex("Count matches", "[.[] | select(.price > 100)] | length",
        "How many elements have a price over 100"),
    ex("Group and count", "group_by(.status) | map({status: .[0].status, count: length})",
        "One row per status with the number of elements"),
    ex("Count by field (reduce)", r#"reduce .[] as $x ({}; .[$x.status | tostring] += 1)"#,
        "An object of status -> count, built with reduce"),
    ex("Sort and take the first 5", "sort_by(.created) | reverse | .[:5]",
        "The five newest elements by their created field"),
    ex("Regex match", r#".[] | select(.name | test("^adm"; "i"))"#,
        "Names starting with adm, case ignored"),
    ex("Keys and sizes", "{keys: keys, length: length}",
        "The keys (or indices) of the node and its size"),
    ex("Search at any depth", "[.. | .id? // empty]",
        "Every id field anywhere below the node; .. walks every value"),
    ex("Null-valued keys", "to_entries | map(select(.value == null) | .key)",
        "The keys of an object whose value is null"),
    ex("Set a field (mutation)", ".[] |= (.active = true)",
        "Use with Replace node… or Whole-file mutation…: sets active on every element"),
    ex("Delete a field (mutation)", "del(.[] | .password)",
        "Use with Replace node… or Whole-file mutation…: drops password everywhere"),
];

/// Examples of a stream query (the input is one record / one array element).
#[rustfmt::skip]
pub const STREAM_EXAMPLES: &[Example] = &[
    ex("Filter by field", r#"select(.level == "error")"#, "Keep the error records"),
    ex("Filter and extract", r#"select(.level == "error") | {ts, msg}"#,
        "Error records, only their time and message"),
    ex("Field matches a regex", r#"select(.msg | test("timeout"; "i"))"#,
        "Records whose message mentions timeout, case ignored"),
    ex("Extract fields", "{id, name}", "A smaller object per record"),
    ex("Numeric threshold", "select(.duration_ms > 1000)", "Slow requests: over a second"),
    ex("Has a field", r#"select(has("error"))"#, "Records with an error field (objects only)"),
    ex("Nested field", ".user.id // empty", "One nested value per record; // empty skips missing ones"),
    ex("Rewrite a field (export)", ".tags |= map(ascii_downcase)",
        "With Transformed export…: every tag in lower case"),
];

/// The short jq guide of the panel's "?" button: (syntax, meaning).
/// A label kept whole in a wrapping row: it moves to the next row rather than breaking in two,
/// and is cut short only when it is longer than a whole row.
fn unbroken(ui: &mut egui::Ui, text: RichText) -> egui::Response {
    let galley = egui::WidgetText::from(text.clone()).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let mode = if galley.size().x <= ui.max_rect().width() {
        egui::TextWrapMode::Extend
    } else {
        egui::TextWrapMode::Truncate
    };
    ui.add(egui::Label::new(text).wrap_mode(mode))
}

pub const SYNTAX: &[(&str, &str)] = &[
    (".", "the input itself"),
    (
        ".name  .a.b  .[0]  .[2:5]",
        "a field, a nested field, an element, a slice",
    ),
    (".[]", "every element (or value) - one output each"),
    ("f | g", "pipe: g runs on every output of f"),
    (
        "[f]  {a: f, b}",
        "collect outputs into an array / build an object",
    ),
    ("select(cond)", "keep the input only where cond is true"),
    ("map(f)  keys  length  has(k)", "common builtins"),
    ("..", "every value at any depth"),
    ("a // b", "a, or b when a is null / false / empty"),
    (
        ".x |= f  .x = v  del(.x)",
        "update, set, delete (Replace node / mutation)",
    ),
    ("test(re; \"i\")", "regex match; \"i\" ignores case"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// The selected node, once (≤ 8 MiB).
    #[default]
    Node,
    /// Every NDJSON record, or every element of the selected array.
    Stream,
}

pub struct OutputRow {
    pub offset: u64,
    pub text: String,
    pub truncated: bool,
}

/// What a run is about, fixed at its start.
#[derive(Clone, Debug)]
pub struct Target {
    pub label: String,
    /// The node (or the array of a stream); empty for every NDJSON record.
    pub path: Vec<u64>,
    pub offset: u64,
    pub size: u64,
    pub mode: Mode,
}

/// What a run is for, besides showing its outputs.
#[derive(Clone, Debug)]
pub enum Purpose {
    Show,
    /// Every output also goes into this file.
    Export {
        path: PathBuf,
        format: SinkFormat,
    },
    /// The single output replaces the node (after [`QueryUi::show_replacement`]).
    Replace,
}

/// The edits a document had: a replacement prepared on another state is refused.
pub fn edit_key(d: &OpenDoc) -> (usize, Option<u64>) {
    let applied = d.src.map.applied();
    (applied.len(), applied.last().map(|t| t.seq))
}

/// A file removed when dropped (the worker's output of a replacement or mutation run, the
/// index snapshot of the general engine).
struct Scratch(PathBuf);

impl Scratch {
    /// The path, no longer removed here (its new owner removes it).
    fn into_path(self) -> PathBuf {
        let s = std::mem::ManuallyDrop::new(self);
        s.0.clone()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn scratch_path(ext: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "jsonviewer-jq-{}-{}.{ext}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

/// A whole-file mutation run in progress.
struct Mutating {
    target: edits::Target,
    file: Scratch,
    /// Removed by the worker at once, by the client at the end; here for a run that never
    /// started.
    _index: Option<Scratch>,
    label: String,
}

/// A finished mutation run: its edits file waits for planning ([`Self::into_parts`]).
pub struct MutationRun {
    target: edits::Target,
    file: Scratch,
    pub label: String,
}

impl MutationRun {
    /// (target, edits file — now the caller's to remove —, undo label).
    pub fn into_parts(self) -> (edits::Target, PathBuf, String) {
        let Self {
            target,
            file,
            label,
        } = self;
        (target, file.into_path(), label)
    }
}

/// A mutation being planned on another thread.
pub struct Planning {
    pub pending: Pending<MutationPlan>,
    pub since: Instant,
    pub label: String,
}

/// A planned mutation waiting for approval in its preview.
pub struct ReadyMutation {
    pub plan: MutationPlan,
    pub label: String,
    /// Run, snapshot and planning times, the worker's peak.
    pub timing: String,
    /// When the planning ended (for measurements).
    pub planning: Duration,
}

/// A replacement run in progress.
struct Replacing {
    path: Vec<u64>,
    label: String,
    file: Scratch,
    ndjson_line: bool,
    old_size: u64,
    old_head: String,
    layout: Layout,
    key: (usize, Option<u64>),
}

/// The checked result of a replacement run, waiting for approval.
pub struct Replacement {
    pub path: Vec<u64>,
    pub label: String,
    pub old_size: u64,
    /// The start of the current value (lossy UTF-8, at most [`REPLACE_PREVIEW`]).
    pub old_head: String,
    /// The new value, validated as the edit will be.
    pub text: String,
    pub layout: Layout,
    /// [`edit_key`] when the run started.
    pub key: (usize, Option<u64>),
}

/// An output on one line (a pretty export's text is the preview): every line break goes with
/// the indentation after it. JSON strings hold no raw line break, so the text stays the same JSON.
/// A prefilter literal as shown: a string in quotes, a number as is.
pub(crate) fn literal_text(l: &Literal) -> String {
    match l {
        Literal::Str(s) => format!("\"{}\"", String::from_utf8_lossy(s)),
        Literal::Int(n) => format!("{n} (number)"),
    }
}

pub(crate) fn one_line(text: String) -> String {
    if !text.contains('\n') {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut skip = false;
    for c in text.chars() {
        match c {
            '\n' => skip = true,
            '\r' => {}
            ' ' | '\t' if skip => {}
            _ => {
                skip = false;
                out.push(c);
            }
        }
    }
    out
}

/// `s` cut to at most `max` bytes on a character boundary: (text, cut).
fn head_of(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    (s.get(..i).unwrap_or(""), true)
}

/// Reads and checks the output of a replacement run.
fn read_replacement(file: &Path, ndjson_line: bool) -> Result<String, String> {
    let len = std::fs::metadata(file)
        .map_err(|e| format!("cannot read the result: {e}"))?
        .len();
    if len > MAX_DRAFT as u64 {
        return Err(format!("the result is larger than {} MiB", MAX_DRAFT >> 20));
    }
    let bytes = std::fs::read(file).map_err(|e| format!("cannot read the result: {e}"))?;
    let text = String::from_utf8(bytes).map_err(|_| "the result is not valid UTF-8".to_owned())?;
    check_draft(&text, ndjson_line).map(|(t, _)| t)
}

#[derive(Default)]
pub struct QueryUi {
    pub open: bool,
    pub focus: bool,
    pub has_focus: bool,
    /// The syntax help box is shown (the "?" button).
    pub help: bool,
    pub scope: Scope,
    pub text: String,
    /// Stream mode: manual prefilter (empty: derived from the filter when possible).
    pub prefilter: String,
    pub handle: Option<QueryHandle>,
    pub outputs: Vec<OutputRow>,
    /// All outputs, stored or not.
    pub total: u64,
    pub progress: Progress,
    /// Highest worker RSS reported during the run.
    pub peak_rss: u64,
    pub started: Option<Instant>,
    pub elapsed: Option<Duration>,
    pub compile: Option<Duration>,
    pub outcome: Option<Outcome>,
    pub target: Option<Target>,
    /// The prefilter of the run: (bytes as text, derived automatically).
    pub used_prefilter: Option<(String, bool)>,
    /// The run also writes every output to this file.
    pub export: Option<PathBuf>,
    /// First record errors: (record offset, message).
    pub errors: Vec<(u64, String)>,
    pub selected: Option<usize>,
    /// The document changed after the run: offsets may point elsewhere.
    pub stale: bool,
    pub message: Option<String>,
    /// The run is a replacement (its errors say "Not replaced").
    pub replace_run: bool,
    replacing: Option<Replacing>,
    /// A replacement waiting for approval in its preview.
    pub replacement: Option<Replacement>,
    /// The run is a whole-file mutation: its engine as shown.
    pub engine: Option<String>,
    /// Writing the index snapshot of a general-engine run took this long.
    pub snapshot_time: Option<Duration>,
    mutating: Option<Mutating>,
    /// A mutation run ended: the app plans its edits ([`OpenDoc::plan_mutation_preview`]).
    pub mutation_done: Option<MutationRun>,
    pub planning: Option<Planning>,
    /// A mutation waiting for approval in its preview.
    pub mutation: Option<ReadyMutation>,
    /// The preview asked for a transformed export instead (the app asks where and starts it).
    pub export_requested: bool,
    /// The mutation run is on the general engine: its preview offers no transformed export.
    general: bool,
    /// Pretty text of the selected output: (index, text, cut).
    detail: Option<(usize, String, bool)>,
}

/// The `--jq-worker` executable: this program itself.
#[cfg(not(test))]
fn worker_exe() -> std::io::Result<PathBuf> {
    std::env::current_exe()
}

/// In a unit-test binary (which is not the app): the app built in the same profile directory
/// (the test binary is under its `deps` or `build` folder). Plain `cargo test -p jv-app` builds
/// it for the integration tests; a run filtered with `--bin jsonviewer` does not, and then
/// uses whatever app build is there, so build the app first (`cargo build -p jv-app`).
#[cfg(test)]
fn worker_exe() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let name = format!("jsonviewer{}", std::env::consts::EXE_SUFFIX);
    exe.ancestors()
        .find(|d| d.file_name().is_some_and(|n| n == "deps" || n == "build"))
        .and_then(Path::parent)
        .map(|profile| profile.join(&name))
        .filter(|p| p.is_file())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "no {name} in the profile directory of {} (cargo build -p jv-app)",
                    exe.display()
                ),
            )
        })
}

/// Result of drawing the panel: what the app should do.
#[derive(Default)]
pub struct PanelAction {
    pub run: bool,
    /// Run with every output written to a file (the app asks where).
    pub export: bool,
    /// Run to replace the selected node with the single output.
    pub replace: bool,
    /// Run on the whole file and change it with the result.
    pub mutate: bool,
    /// Run on the whole file as a mutation and write the result to a new file (the app asks
    /// where).
    pub mutate_export: bool,
    pub jump: Option<u64>,
    pub close: bool,
}

impl QueryUi {
    pub fn running(&self) -> bool {
        self.handle.is_some()
    }

    /// Stops a run (kills the worker) and keeps its results.
    pub fn cancel(&mut self) {
        if let Some(h) = &self.handle {
            h.cancel();
        }
    }

    /// The document changed: stop a run; results stay visible but are marked stale. A pending
    /// replacement is dropped (it was made for the old content).
    pub fn invalidate(&mut self) {
        self.handle = None; // Drop → kill
        self.replacing = None;
        self.replacement = None;
        self.mutating = None;
        self.mutation_done = None;
        self.planning = None;
        self.mutation = None;
        if self.outcome.is_some() || !self.outputs.is_empty() {
            self.stale = true;
        }
    }

    /// A new document: forget everything but the filter, the prefilter and the scope.
    pub fn reset(&mut self) {
        *self = Self {
            open: self.open,
            scope: self.scope,
            text: std::mem::take(&mut self.text),
            prefilter: std::mem::take(&mut self.prefilter),
            ..Default::default()
        };
    }

    /// What a run in `scope` would use now, or why there is nothing.
    pub fn target(d: &OpenDoc, scope: Scope) -> Result<Target, String> {
        let ndjson = d.skel.format == Format::Ndjson;
        let mut path = d.view.selected.clone().unwrap_or_else(|| vec![0]);
        if scope == Scope::Stream {
            // The selected array, or the nearest array around the selection (after jumping to
            // a result the selection is one of its elements); in NDJSON only inside a record.
            let lowest = if ndjson { 2 } else { 1 };
            while path.len() >= lowest && d.info_at(&path).is_some_and(|i| i.kind != Kind::Array) {
                path.pop();
            }
            if path.len() < lowest {
                if ndjson {
                    return Ok(Target {
                        label: "every NDJSON record".into(),
                        path: Vec::new(),
                        offset: 0,
                        size: d.src.len(),
                        mode: Mode::Lines,
                    });
                }
                return Err("stream runs on the elements of an array: select one".into());
            }
        }
        let info = d.info_at(&path).ok_or("select a node first")?;
        if info.partial {
            return Err("the selected node is not fully indexed yet".into());
        }
        let (a, b) = d.subtree_range(&info);
        if b < a || b > d.src.len() {
            return Err("the selected node is not fully indexed yet".into());
        }
        let label = d.json_path(&path).unwrap_or_else(|| "$".into());
        match scope {
            Scope::Node => Ok(Target {
                label,
                path,
                offset: a,
                size: b - a,
                mode: Mode::Single,
            }),
            Scope::Stream => Ok(Target {
                label: format!("{label}[*]"),
                path,
                offset: a,
                size: b - a,
                mode: Mode::Elements,
            }),
        }
    }

    /// The prefilter a stream run of the current filter would use: (literal, derived).
    pub fn effective_prefilter(&self) -> Option<(Literal, bool)> {
        if !self.prefilter.is_empty() {
            return Some((Literal::Str(self.prefilter.as_bytes().to_vec()), false));
        }
        mutation::stream_literal(&self.text).map(|p| (p, true))
    }

    /// The file format of a transformed export of `target` into `path`: one array in the
    /// array's own layout for a stream over an array (unless the name ends in `.jsonl` /
    /// `.ndjson`), JSON Lines otherwise.
    pub fn export_format(d: &OpenDoc, target: &Target, path: &Path) -> SinkFormat {
        let lines = path.extension().is_some_and(|e| {
            let e = e.to_string_lossy().to_ascii_lowercase();
            e == "jsonl" || e == "ndjson"
        });
        if target.mode == Mode::Elements && !lines {
            SinkFormat::Array(Layout::of_range(
                &d.src,
                target.offset,
                target.offset + target.size,
            ))
        } else {
            SinkFormat::Lines
        }
    }

    /// Starts the filter on `target` (the logical bytes of an edited document).
    /// Forgets the previous run (a new one starts).
    fn clear_run(&mut self) {
        self.handle = None;
        self.engine = None;
        self.snapshot_time = None;
        self.mutating = None;
        self.mutation_done = None;
        self.planning = None;
        self.mutation = None;
        self.export_requested = false;
        self.general = false;
        self.outputs.clear();
        self.total = 0;
        self.progress = Progress::default();
        self.peak_rss = 0;
        self.elapsed = None;
        self.compile = None;
        self.outcome = None;
        self.selected = None;
        self.detail = None;
        self.stale = false;
        self.message = None;
        self.errors.clear();
        self.used_prefilter = None;
        self.export = None;
        self.replace_run = false;
        self.replacing = None;
        self.replacement = None;
    }

    /// Starts `self.text` on the whole file as a mutation: the engine is chosen from the filter
    /// ([`mutate::choose`]); its edits are planned and previewed when it ends.
    pub fn start_mutation(&mut self, d: &OpenDoc, notify: impl Fn() + Send + Sync + 'static) {
        self.clear_run();
        let filter = self.text.clone();
        let (engine, target) = match mutate::choose(&d.src, &d.skel, &d.cfg, &filter) {
            Ok(x) => x,
            Err(e) => {
                self.message = Some(format!("Not changed: {e}"));
                return;
            }
        };
        let file = Scratch(scratch_path("edits"));
        let index = if engine == Engine::General {
            let p = Scratch(scratch_path("skel"));
            let t = Instant::now();
            if let Err(e) = jv_core::jq::lazy::snapshot::write(&d.src, &d.skel, &d.cfg, &p.0) {
                self.message = Some(format!("Not changed: cannot write the index snapshot: {e}"));
                return;
            }
            self.snapshot_time = Some(t.elapsed());
            Some(p)
        } else {
            None
        };
        let job = mutate::job(
            &d.path,
            &d.src,
            &engine,
            &target,
            &filter,
            &file.0,
            index.as_ref().map(|s| s.0.as_path()),
        );
        if let Engine::Element {
            prefilter: Some(p), ..
        } = &engine
        {
            self.used_prefilter = Some((literal_text(p), true));
        }
        let shown = Target {
            label: "the whole file".into(),
            path: target.path.clone(),
            offset: target.start,
            size: target.end - target.start,
            mode: job.mode,
        };
        let caps = Caps {
            outputs: MAX_OUTPUTS,
            text_bytes: TEXT_CAP,
        };
        let spawned = worker_exe().and_then(|exe| client::spawn(&exe, job, caps, None, notify));
        match spawned {
            Ok(h) => {
                self.handle = Some(h);
                self.started = Some(Instant::now());
                self.target = Some(shown);
                self.engine = Some(engine.describe(d.skel.format));
                self.general = engine == Engine::General;
                self.mutating = Some(Mutating {
                    target,
                    file,
                    _index: index,
                    label: mutate::label(&filter),
                });
            }
            Err(e) => self.message = Some(format!("Cannot start the jq worker: {e}")),
        }
    }

    /// Why a transformed export of `self.text` should not start (checked before the file dialog):
    /// the filter needs the general engine, or it is already applied to the document — the
    /// export runs on the pending modifications, so it would run a second time.
    pub fn mutation_export_blocker(&self, d: &OpenDoc) -> Option<String> {
        let label = mutate::label(&self.text);
        if d.src.map.applied().iter().any(|t| t.label == label) {
            return Some(
                "this filter is already applied to the document (uncommitted modifications) — a \
                 transformed export would run it a second time. Use Export… to write the document \
                 as it is, or undo the mutation first"
                    .into(),
            );
        }
        match mutate::choose(&d.src, &d.skel, &d.cfg, &self.text) {
            Err(e) => Some(e),
            Ok((Engine::Element { .. }, _)) => None,
            Ok(_) => Some(format!(
                "Transformed export… writes element-wise mutations ({}) or any filter on NDJSON; \
                 this one needs the general engine",
                mutation::SHAPES
            )),
        }
    }

    /// Starts `self.text` on the whole file as a mutation whose result goes into the new file
    /// `path` instead of the document (ARCHITECTURE.md §16.10): no edit limit, nothing to
    /// undo. Element-wise mutations and NDJSON only.
    pub fn start_mutation_export(
        &mut self,
        d: &OpenDoc,
        path: PathBuf,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.clear_run();
        let filter = self.text.clone();
        let job = mutate::choose(&d.src, &d.skel, &d.cfg, &filter).and_then(|(engine, target)| {
            let job = mutate::export_job(&d.path, &d.src, &engine, &target, &filter)?;
            Ok((engine, target, job))
        });
        let (engine, target, job) = match job {
            Ok(x) => x,
            Err(e) => {
                self.message = Some(format!("Not written: {e}"));
                return;
            }
        };
        if let Some(p) = &job.prefilter {
            self.used_prefilter = Some((literal_text(p), true));
        }
        let shown = Target {
            label: "the whole file".into(),
            path: target.path.clone(),
            offset: target.start,
            size: target.end - target.start,
            mode: job.mode,
        };
        let caps = Caps {
            outputs: MAX_OUTPUTS,
            text_bytes: TEXT_CAP,
        };
        let spawned =
            worker_exe().and_then(|exe| client::spawn(&exe, job, caps, Some(path.clone()), notify));
        match spawned {
            Ok(h) => {
                self.handle = Some(h);
                self.started = Some(Instant::now());
                self.target = Some(shown);
                self.engine = Some(engine.describe(d.skel.format));
                self.export = Some(path);
            }
            Err(e) => self.message = Some(format!("Cannot start the jq worker: {e}")),
        }
    }

    /// Starts the filter on `target` (the logical bytes of an edited document).
    pub fn start(
        &mut self,
        d: &OpenDoc,
        target: Target,
        purpose: Purpose,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.clear_run();
        let stream = target.mode.is_stream();
        if !stream && target.size > NODE_LIMIT {
            self.message = Some(format!(
                "The selected node is {}; queries run on nodes up to {} — use Stream for arrays",
                human_bytes(target.size),
                human_bytes(NODE_LIMIT)
            ));
            return;
        }
        let prefilter = if stream {
            self.effective_prefilter()
        } else {
            None
        };
        self.used_prefilter = prefilter.as_ref().map(|(p, auto)| (literal_text(p), *auto));
        let (a, b) = (target.offset, target.offset + target.size);
        let (sink, export) = match purpose {
            Purpose::Show => (None, None),
            Purpose::Export { path, format } => (
                Some(Sink {
                    path: PathBuf::new(), // the client writes beside `path` and renames
                    format,
                }),
                Some(path),
            ),
            Purpose::Replace => {
                if stream {
                    self.message = Some("Replacing runs on the selected node, not a stream".into());
                    return;
                }
                let ndjson_line = d.skel.format == Format::Ndjson && target.path.len() == 1;
                // An NDJSON line stays one line.
                let layout = if ndjson_line {
                    Layout::compact()
                } else {
                    Layout::of_range(&d.src, a, b)
                };
                let old = d.src.read_range(a, b.min(a + REPLACE_PREVIEW as u64));
                let file = Scratch(scratch_path("json"));
                let sink = Sink {
                    path: file.0.clone(),
                    format: SinkFormat::Value(layout.clone()),
                };
                self.replacing = Some(Replacing {
                    path: target.path.clone(),
                    label: target.label.clone(),
                    file,
                    ndjson_line,
                    old_size: target.size,
                    old_head: String::from_utf8_lossy(&old).into_owned(),
                    layout,
                    key: edit_key(d),
                });
                self.replace_run = true;
                (Some(sink), None)
            }
        };
        let (pieces, add) = d.src.snapshot(a, b);
        let job = Job {
            base: d.path.clone(),
            offset: target.offset,
            mode: target.mode,
            filter: self.text.clone(),
            pretty: false,
            limits: Limits {
                memory: MEMORY_LIMIT,
                input: if stream { RECORD_LIMIT } else { NODE_LIMIT },
                max_outputs: MAX_OUTPUTS,
                preview: if stream { STREAM_PREVIEW } else { PREVIEW },
                depth: DEPTH_LIMIT,
                threads: default_threads(),
            },
            prefilter: prefilter.map(|(p, _)| p),
            sink,
            index: None,
            spill: d.src.spill_path().map(std::path::Path::to_path_buf),
            pieces,
            add,
        };
        let caps = Caps {
            outputs: MAX_OUTPUTS,
            text_bytes: TEXT_CAP,
        };
        let spawned =
            worker_exe().and_then(|exe| client::spawn(&exe, job, caps, export.clone(), notify));
        match spawned {
            Ok(h) => {
                self.handle = Some(h);
                self.started = Some(Instant::now());
                self.target = Some(target);
                self.export = export;
            }
            Err(e) => {
                self.replacing = None;
                self.message = Some(format!("Cannot start the jq worker: {e}"));
            }
        }
    }

    /// A replacement run ended: on success its checked result waits for approval.
    fn finish_replace(&mut self, r: Replacing, outcome: &Outcome) {
        match outcome {
            Outcome::Done { halt: None } => match read_replacement(&r.file.0, r.ndjson_line) {
                Ok(text) => {
                    self.replacement = Some(Replacement {
                        path: r.path,
                        label: r.label,
                        old_size: r.old_size,
                        old_head: r.old_head,
                        text,
                        layout: r.layout,
                        key: r.key,
                    });
                }
                Err(e) => self.message = Some(format!("Not replaced: {e}")),
            },
            Outcome::Done { halt: Some(c) } => {
                self.message = Some(format!(
                    "Not replaced: the filter stopped with halt (exit code {c})"
                ));
            }
            _ => {} // the status line says why
        }
    }

    /// The replacement preview: current → new size and text. `Some` when it is approved (the
    /// app commits it); Cancel / Esc drops it.
    pub fn show_replacement(&mut self, ctx: &egui::Context) -> Option<Replacement> {
        let r = self.replacement.as_ref()?;
        let (mut apply, mut cancel) = (false, false);
        let new_size = r.text.len() as u64;
        let delta = new_size as i64 - r.old_size as i64;
        egui::Window::new("Replace with the jq result")
            .collapsible(false)
            .resizable(true)
            .default_size([900.0, 480.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{}: {} → {} ({}{}) · {}",
                        r.label,
                        human_bytes(r.old_size),
                        human_bytes(new_size),
                        if delta >= 0 { "+" } else { "−" },
                        human_bytes(delta.unsigned_abs()),
                        r.layout.describe()
                    ))
                    .strong(),
                );
                let (new_head, new_cut) = head_of(&r.text, REPLACE_PREVIEW);
                let old_cut = r.old_size > REPLACE_PREVIEW as u64;
                let max_h = (ui.available_height() - 60.0).max(120.0);
                ui.columns(2, |cols| {
                    let [left, right] = cols else { return };
                    for (ui, title, text, cut, id) in [
                        (
                            left,
                            "Current",
                            r.old_head.as_str(),
                            old_cut,
                            "jq-replace-old",
                        ),
                        (right, "Replacement", new_head, new_cut, "jq-replace-new"),
                    ] {
                        ui.label(if cut {
                            format!("{title} (first {})", human_bytes(REPLACE_PREVIEW as u64))
                        } else {
                            title.to_owned()
                        });
                        egui::ScrollArea::both()
                            .id_salt(id)
                            .max_height(max_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(text).monospace())
                                        .selectable(true)
                                        .extend(),
                                );
                            });
                    }
                });
                ui.label("Applied as one edit: Ctrl+Z undoes it.");
                ui.horizontal(|ui| {
                    apply = ui.button("Apply").clicked();
                    cancel = ui.button("Cancel").on_hover_text("Esc").clicked();
                });
            });
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.replacement = None;
            self.message = Some("Not replaced (cancelled)".into());
            return None;
        }
        if apply {
            return self.replacement.take();
        }
        None
    }

    /// Drains events (non-blocking).
    pub fn pump(&mut self) {
        let Some(h) = &self.handle else { return };
        let mut finished = None;
        while let Ok(ev) = h.events.try_recv() {
            match ev {
                QueryEvent::Compiled { micros } => {
                    self.compile = Some(Duration::from_micros(micros));
                }
                QueryEvent::Progress(p) => {
                    self.peak_rss = self.peak_rss.max(p.rss);
                    self.progress = p;
                }
                QueryEvent::Output(o) => {
                    self.total += 1;
                    self.outputs.push(OutputRow {
                        offset: o.offset,
                        text: one_line(o.text),
                        truncated: o.truncated,
                    });
                }
                QueryEvent::Dropped(n) => self.total += n,
                QueryEvent::RecordError { offset, msg } => {
                    if self.errors.len() < MAX_ERRORS {
                        self.errors.push((offset, msg));
                    }
                }
                QueryEvent::Finished(o) => finished = Some(o),
            }
        }
        if let Some(o) = finished {
            if let Some(r) = self.replacing.take() {
                self.finish_replace(r, &o);
            }
            if let Some(m) = self.mutating.take() {
                match &o {
                    Outcome::Done { halt: None } => {
                        self.mutation_done = Some(MutationRun {
                            target: m.target,
                            file: m.file,
                            label: m.label,
                        });
                    }
                    Outcome::Done { halt: Some(c) } => {
                        self.message = Some(format!(
                            "Not changed: the filter stopped with halt (exit code {c})"
                        ));
                    }
                    _ => {} // the status line says why
                }
            }
            self.elapsed = self.started.map(|t| t.elapsed());
            // The final progress counts every output (the stored ones are capped).
            self.total = self.total.max(self.progress.outputs);
            self.outcome = Some(o);
            self.handle = None;
            if self.selected.is_none() && !self.outputs.is_empty() {
                self.selected = Some(0);
            }
        }
    }

    /// Records, prefilter and record errors of a stream run, e.g. " · 1,000 records (900
    /// skipped by the prefilter) · 3 record errors".
    fn stream_counts(&self) -> String {
        if !self.target.as_ref().is_some_and(|t| t.mode.is_stream()) {
            return String::new();
        }
        let p = &self.progress;
        let mut s = format!(" · {}", count(p.records, "record"));
        if self.used_prefilter.is_some() {
            s.push_str(&format!(" ({} skipped by the prefilter", group(p.skipped)));
            if p.prefilter_off {
                s.push_str(", then switched off: it let most records through");
            }
            s.push(')');
        }
        if p.errors > 0 {
            s.push_str(&format!(" · {}", count(p.errors, "record error")));
            if self.export.is_some() {
                s.push_str(" (left out of the export)");
            }
        }
        s
    }

    /// One line on how the run stands or ended: (text, is_error).
    pub fn status(&self) -> (String, bool) {
        let outs = count(self.total, "output");
        let took =
            |d: Option<Duration>| d.map_or(String::new(), |d| format!(" in {} ms", d.as_millis()));
        if let Some(engine) = &self.engine {
            return self.mutation_status(engine);
        }
        if self.running() {
            let el = self.started.map_or(Duration::ZERO, |t| t.elapsed());
            let secs = el.as_secs_f64().max(1e-3);
            let mibs = self.progress.bytes as f64 / secs / (1 << 20) as f64;
            let outs = count(self.progress.outputs.max(self.total), "output");
            return (
                format!(
                    "Running… {:.1} s · {} read ({:.0} MiB/s){} · {} · worker {}",
                    el.as_secs_f64(),
                    human_bytes(self.progress.bytes),
                    mibs,
                    self.stream_counts(),
                    outs,
                    human_bytes(self.progress.rss)
                ),
                false,
            );
        }
        let Some(o) = &self.outcome else {
            return (String::new(), false);
        };
        let kept = if self.total > self.outputs.len() as u64 {
            format!(" (first {} kept)", group(self.outputs.len() as u64))
        } else {
            String::new()
        };
        let exported = match (&self.export, o) {
            (Some(p), Outcome::Done { .. }) => format!(" · all written to {}", p.display()),
            _ => String::new(),
        };
        let counts = self.stream_counts();
        match o {
            Outcome::Done { halt: None } => (
                format!(
                    "Done: {outs}{kept}{}{counts} · compile {:.1} ms · worker peak {}{exported}",
                    took(self.elapsed),
                    self.compile.map_or(0.0, |c| c.as_secs_f64() * 1000.0),
                    human_bytes(self.peak_rss)
                ),
                false,
            ),
            Outcome::Done { halt: Some(c) } => (
                format!("Stopped by halt (exit code {c}) after {outs}{kept}{counts}{exported}"),
                false,
            ),
            Outcome::CompileError(e) => (format!("Compile error: {e}"), true),
            Outcome::Error(e) if self.replace_run => (format!("Not replaced: {e}"), true),
            Outcome::Error(e) => (format!("jq error after {outs}{counts}: {e}"), true),
            Outcome::Cancelled => (format!("Cancelled after {outs}{kept}{counts}"), false),
            Outcome::StackOverflow => (
                "The query recursed too deep (stack overflow) — the worker was stopped; the document is unaffected".into(),
                true,
            ),
            Outcome::MemoryLimit(m) => (
                format!(
                    "The query needed more than {} — the worker was stopped; the document is unaffected",
                    human_bytes(*m)
                ),
                true,
            ),
            Outcome::Crashed(s) => (format!("The jq worker failed: {s}"), true),
        }
    }

    /// [`Self::status`] of a whole-file mutation (or its transformed export): engine,
    /// progress, prefilter, worker RSS.
    fn mutation_status(&self, engine: &str) -> (String, bool) {
        let (what, not) = match &self.export {
            Some(_) => ("Transformed export", "Not written"),
            None => ("Whole-file mutation", "Not changed"),
        };
        let snap = self.snapshot_time.map_or(String::new(), |t| {
            format!(" · index snapshot {} ms", t.as_millis())
        });
        let counts = self.stream_counts();
        if self.running() {
            let el = self.started.map_or(Duration::ZERO, |t| t.elapsed());
            let mibs = self.progress.bytes as f64 / el.as_secs_f64().max(1e-3) / (1 << 20) as f64;
            return (
                format!(
                    "{what} ({engine}) running… {:.1} s · {} read ({mibs:.0} MiB/s){counts} · worker {}{snap}",
                    el.as_secs_f64(),
                    human_bytes(self.progress.bytes),
                    human_bytes(self.progress.rss)
                ),
                false,
            );
        }
        if let Some(p) = &self.planning {
            return (
                format!(
                    "Preparing the preview… {:.1} s (the edits are planned and checked)",
                    p.since.elapsed().as_secs_f64()
                ),
                false,
            );
        }
        let took = self
            .elapsed
            .map_or(String::new(), |d| format!(" in {:.1} s", d.as_secs_f64()));
        match &self.outcome {
            None => (String::new(), false),
            Some(Outcome::Done { .. }) if self.export.is_some() => (
                format!(
                    "Transformed export done{took} ({engine}){counts} · {} changed · worker peak {} · written to {}",
                    count(self.progress.outputs, "record"),
                    human_bytes(self.peak_rss),
                    self.export
                        .as_deref()
                        .map_or_else(String::new, |p| p.display().to_string())
                ),
                false,
            ),
            Some(Outcome::Done { .. }) => (
                format!(
                    "Mutation run done{took} ({engine}){counts} · worker peak {}{snap}",
                    human_bytes(self.peak_rss)
                ),
                false,
            ),
            Some(Outcome::Cancelled) => (
                format!(
                    "Cancelled{took} — nothing was {}{counts}",
                    if self.export.is_some() {
                        "written"
                    } else {
                        "changed"
                    }
                ),
                false,
            ),
            Some(Outcome::CompileError(e)) => (format!("Compile error: {e}"), true),
            Some(Outcome::Error(e)) => (format!("{not}: {e}"), true),
            Some(Outcome::StackOverflow) => (
                format!("{not}: the filter recursed too deep (stack overflow)"),
                true,
            ),
            Some(Outcome::MemoryLimit(m)) => (
                format!(
                    "{not}: the filter needed more than {} — the worker was stopped",
                    human_bytes(*m)
                ),
                true,
            ),
            Some(Outcome::Crashed(s)) => (format!("{not}: the jq worker failed: {s}"), true),
        }
    }

    /// The planning of a mutation ended: its preview opens (or why not).
    pub fn poll_planning(&mut self) {
        let Some(r) = self.planning.as_ref().and_then(|p| p.pending.try_take()) else {
            return;
        };
        let Some(p) = self.planning.take() else {
            return;
        };
        let planning = p.since.elapsed();
        match r {
            Ok(plan) if plan.planned.is_empty() => {
                self.message = Some("The filter changes nothing — no edits".into());
            }
            Ok(plan) => {
                let snap = self.snapshot_time.map_or(String::new(), |t| {
                    format!(" · index snapshot {} ms", t.as_millis())
                });
                let timing = format!(
                    "worker run {:.1} s ({}){snap} · planning {} ms · worker peak {}",
                    self.elapsed.map_or(0.0, |d| d.as_secs_f64()),
                    self.engine.as_deref().unwrap_or(""),
                    planning.as_millis(),
                    human_bytes(self.peak_rss)
                );
                self.mutation = Some(ReadyMutation {
                    plan,
                    label: p.label,
                    timing,
                    planning,
                });
            }
            Err(e) => self.message = Some(format!("Not changed: {e}")),
        }
    }

    /// The mutation preview; `Some` when it is approved (the app commits it).
    pub fn show_mutation(&mut self, ctx: &egui::Context) -> Option<ReadyMutation> {
        let m = self.mutation.as_ref()?;
        let export = if self.general {
            Err(
                "Transformed export… writes element-wise mutations and NDJSON; this filter runs \
                 on the general engine",
            )
        } else {
            Ok(())
        };
        match mutate::show(ctx, &m.plan.preview, &m.label, &m.timing, export) {
            mutate::Choice::None => None,
            mutate::Choice::Cancel => {
                self.mutation = None;
                self.message = Some("Not changed (cancelled)".into());
                None
            }
            mutate::Choice::Apply => self.mutation.take(),
            mutate::Choice::Export => {
                self.mutation = None;
                self.export_requested = true;
                None
            }
        }
    }

    /// The selected output, pretty-printed when it is complete JSON (computed once per selection).
    fn detail(&mut self) -> Option<(String, bool)> {
        let i = self.selected?;
        if let Some((k, t, cut)) = &self.detail
            && *k == i
        {
            return Some((t.clone(), *cut));
        }
        let made = self.make_detail(i)?;
        self.detail = Some((i, made.0.clone(), made.1));
        Some(made)
    }

    fn make_detail(&self, i: usize) -> Option<(String, bool)> {
        let row = self.outputs.get(i)?;
        if row.truncated {
            return Some((row.text.clone(), true));
        }
        let pretty = jv_core::jq::val::parse(row.text.as_bytes(), DEPTH_LIMIT as usize)
            .ok()
            .and_then(|v| {
                let mut out = Vec::new();
                jv_core::jq::write::write(
                    &v,
                    jv_core::jq::write::Style::PRETTY,
                    usize::MAX,
                    &mut out,
                )
                .then(|| String::from_utf8(out).ok())
                .flatten()
            });
        Some((pretty.unwrap_or_else(|| row.text.clone()), false))
    }

    fn cut_note(&self) -> String {
        let stream = self.target.as_ref().is_some_and(|t| t.mode.is_stream());
        let n = if stream { STREAM_PREVIEW } else { PREVIEW };
        format!("cut at {}", human_bytes(u64::from(n)))
    }

    /// The "?" box under the filter: the syntax in short and the manual's link.
    fn syntax_help(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            // Wrapped: in a narrow window Hide goes to a second row instead of off the edge.
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("jq in short").strong());
                ui.weak(match self.scope {
                    Scope::Node => "— the input is the selected node",
                    Scope::Stream => "— the filter runs once per record",
                });
                // Left to right: the panel's button row can be wider than the window, and a
                // right-aligned link would end up off-screen with it.
                ui.hyperlink_to("jq manual", crate::actions::JQ_MANUAL)
                    .on_hover_text(
                        "The manual of jaq, the jq engine of this app; it marks where jaq \
                         differs from jq",
                    );
                if ui.small_button("Hide").clicked() {
                    self.help = false;
                }
            });
            if ui.available_width() >= 520.0 {
                egui::Grid::new("jv-jq-syntax")
                    .num_columns(2)
                    .spacing([16.0, 2.0])
                    .show(ui, |ui| {
                        for (code, what) in SYNTAX {
                            ui.label(RichText::new(*code).monospace());
                            ui.weak(*what);
                            ui.end_row();
                        }
                    });
            } else {
                // Too narrow for two columns: the description under its code.
                for (code, what) in SYNTAX {
                    ui.label(RichText::new(*code).monospace());
                    ui.indent(*code, |ui| {
                        ui.add(egui::Label::new(RichText::new(*what).weak()).wrap());
                    });
                }
            }
        });
    }

    /// `can_replace`: whether the document may be edited now (else why not); `can_mutate`:
    /// whether the whole file may be changed now; `can_mutate_export`: whether a mutation's
    /// result may be written to a new file now.
    pub fn panel(
        &mut self,
        ui: &mut egui::Ui,
        target: &Result<Target, String>,
        can_replace: Result<(), &str>,
        can_mutate: Result<(), &str>,
        can_mutate_export: Result<(), &str>,
    ) -> PanelAction {
        let mut act = PanelAction::default();
        // Close first, from the right; the rest wraps onto a second row in a narrow window
        // instead of running under (and hiding) Close.
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if ui.button("Close").on_hover_text("Esc").clicked() {
                    act.close = true;
                }
                let row = egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true);
                ui.with_layout(row, |ui| {
                    ui.label(RichText::new("Query (jq)").strong());
                    if ui
                        .add(egui::Button::selectable(
                            self.scope == Scope::Node,
                            "Selected node",
                        ))
                        .on_hover_text("Run the filter once, on the selected node (up to 8 MiB)")
                        .clicked()
                    {
                        self.scope = Scope::Node;
                    }
                    if ui
                .add(egui::Button::selectable(
                    self.scope == Scope::Stream,
                    "Stream",
                ))
                .on_hover_text(
                    "Run the filter on every NDJSON record, or on every element of the selected \
                     array, on several threads (records up to 8 MiB)",
                )
                .clicked()
            {
                self.scope = Scope::Stream;
            }
                    match target {
                        Ok(t) => {
                            let text = format!("{} · {}", t.label, human_bytes(t.size));
                            if t.mode == Mode::Single && t.size > NODE_LIMIT {
                                let warn = ui.visuals().warn_fg_color;
                                unbroken(ui, RichText::new(text).color(warn)).on_hover_text(
                                    format!(
                                        "Larger than the {} limit of a node query",
                                        human_bytes(NODE_LIMIT)
                                    ),
                                );
                            } else {
                                unbroken(ui, RichText::new(text).monospace());
                            }
                        }
                        Err(e) => {
                            ui.colored_label(ui.visuals().warn_fg_color, e);
                        }
                    }
                    let examples = ui
                        .menu_button("Examples", |ui| {
                            let list = match self.scope {
                                Scope::Node => EXAMPLES,
                                Scope::Stream => STREAM_EXAMPLES,
                            };
                            ui.weak(match self.scope {
                                Scope::Node => "Input: the selected node",
                                Scope::Stream => "Input: one record (or array element)",
                            });
                            for e in list {
                                let b = ui
                                    .button(format!("{} — {}", e.label, e.what))
                                    .on_hover_text(RichText::new(e.code).monospace());
                                if b.clicked() {
                                    self.text = e.code.to_owned();
                                    self.focus = true;
                                    ui.close();
                                }
                            }
                        })
                        .response
                        .on_hover_text(
                            "Ready-made filters to start from; picking one puts it in the field",
                        );
                    crate::a11y::name(&examples, "jq examples");
                    let help = ui
                        .add(egui::Button::selectable(self.help, "?"))
                        .on_hover_text("jq syntax in short, and a link to the manual");
                    crate::a11y::name(&help, "jq syntax help");
                    if help.clicked() {
                        self.help = !self.help;
                    }
                    let can_run = target
                        .as_ref()
                        .is_ok_and(|t| t.mode.is_stream() || t.size <= NODE_LIMIT)
                        && !self.text.trim().is_empty();
                    if self.running() {
                        if ui
                            .button("Cancel")
                            .on_hover_text("Stops the worker at once")
                            .clicked()
                        {
                            self.cancel();
                        }
                    } else {
                        if ui
                            .add_enabled(can_run, egui::Button::new("Run"))
                            .on_hover_text("Ctrl+Enter")
                            .clicked()
                        {
                            act.run = true;
                        }
                        let mode = target.as_ref().map_or(Mode::Single, |t| t.mode);
                        let (label, hover) = match mode {
                            // A query target is never a whole-document mutation (F4-4 starts those).
                            Mode::Single | Mode::Document => (
                                "Export…",
                                "Run and write every output to a file, one per line (JSON Lines) — \
                         no 10,000 limit",
                            ),
                            Mode::Lines => (
                                "Transformed export…",
                                "Run and write the outputs of every record to a file, one per line \
                         (JSON Lines): a record without output is left out, one with N outputs \
                         gives N lines",
                            ),
                            Mode::Elements => (
                                "Transformed export…",
                                "Run and write the outputs of every element as one JSON array, in \
                         order and in the array's own layout (a .jsonl / .ndjson name gives \
                         JSON Lines)",
                            ),
                        };
                        if ui
                            .add_enabled(can_run, egui::Button::new(label))
                            .on_hover_text(hover)
                            .clicked()
                        {
                            act.export = true;
                        }
                        if self.scope == Scope::Node {
                            let blocker = match &can_replace {
                                Err(e) => Some((*e).to_owned()),
                                Ok(()) if !can_run => {
                                    Some("Select a node up to 8 MiB and enter a filter".to_owned())
                                }
                                Ok(()) => None,
                            };
                            let resp = ui
                        .add_enabled(blocker.is_none(), egui::Button::new("Replace node…"))
                        .on_hover_text(
                            "Run and replace the selected node with the filter's single output, \
                             in the document's layout — after a preview; Ctrl+Z undoes it",
                        );
                            let resp = match &blocker {
                                Some(b) => resp.on_disabled_hover_text(b.as_str()),
                                None => resp,
                            };
                            if resp.clicked() {
                                act.replace = true;
                            }
                        }
                        let blocker = match &can_mutate {
                            Err(e) => Some((*e).to_owned()),
                            Ok(()) if self.text.trim().is_empty() => {
                                Some("Enter a filter".to_owned())
                            }
                            Ok(()) => None,
                        };
                        let resp = ui
                            .add_enabled(
                                blocker.is_none(),
                                egui::Button::new("Whole-file mutation…"),
                            )
                            .on_hover_text(
                                "Run the filter on the whole file and change the document with its \
                         result — after a preview of the edits; one Ctrl+Z undoes them. \
                         Element-wise shapes (.users[] |= f, (.users[] | select(.id == 5)).x \
                         = v, del(.users[] | select(…))) run on every thread with a prefilter; \
                         anything else (.meta.x = 1, del(.users[5]), setpath, walk) on the \
                         general engine, one thread.",
                            );
                        let resp = match &blocker {
                            Some(b) => resp.on_disabled_hover_text(b.as_str()),
                            None => resp,
                        };
                        if resp.clicked() {
                            act.mutate = true;
                        }
                        let blocker = match &can_mutate_export {
                            Err(e) => Some((*e).to_owned()),
                            Ok(()) if self.text.trim().is_empty() => {
                                Some("Enter a filter".to_owned())
                            }
                            Ok(()) => None,
                        };
                        let resp = ui
                    .add_enabled(
                        blocker.is_none(),
                        egui::Button::new("Transformed export (whole file)…"),
                    )
                    .on_hover_text(
                        "Run the filter as a whole-file mutation, but write the changed document \
                         to a new file instead of editing this one: no 10,000-edit limit, \
                         records the filter leaves alone are copied byte for byte. Element-wise \
                         shapes (.users[] |= f, del(.users[] | select(…)), …) and any filter on \
                         NDJSON.",
                    );
                        let resp = match &blocker {
                            Some(b) => resp.on_disabled_hover_text(b.as_str()),
                            None => resp,
                        };
                        if resp.clicked() {
                            act.mutate_export = true;
                        }
                    }
                });
            });
        });
        let editor = ui.add(
            egui::TextEdit::multiline(&mut self.text)
                .code_editor()
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text(match self.scope {
                    Scope::Node => r#"jq filter, e.g. .[] | select(.level == "error") | .msg"#,
                    Scope::Stream => {
                        r#"jq filter per record, e.g. select(.level == "error") | .msg"#
                    }
                }),
        );
        crate::a11y::name(&editor, "jq filter");
        if self.focus {
            editor.request_focus();
            self.focus = false;
        }
        // A field that let go of the focus this frame still owns this frame's keys.
        let mut focused = editor.has_focus() || editor.lost_focus();
        if self.scope == Scope::Stream {
            ui.horizontal(|ui| {
                ui.label("Prefilter");
                let hint = match mutation::stream_literal(&self.text) {
                    Some(p) => format!("auto: {}", literal_text(&p)),
                    None => "none — text every matching record contains (optional)".into(),
                };
                let field = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.prefilter)
                            .hint_text(hint)
                            .desired_width(320.0),
                    )
                    .on_hover_text(
                        "Records whose text (after decoding JSON escapes) does not contain this \
                         are skipped without running the filter. Empty: taken from a filter of \
                         the form select(.field == \"text\"). A wrong prefilter drops results.",
                    );
                crate::a11y::name(&field, "Prefilter");
                focused |= field.has_focus() || field.lost_focus();
            });
        }
        if self.help {
            self.syntax_help(ui);
        }
        self.has_focus = focused;
        if self.has_focus {
            let (run, esc) = ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::COMMAND, Key::Enter),
                    i.key_pressed(Key::Escape),
                )
            });
            if run && !self.running() {
                act.run = true;
            }
            if esc {
                act.close = true;
            }
        }
        let (status, is_err) = self.status();
        ui.horizontal_wrapped(|ui| {
            if let Some(m) = &self.message {
                ui.colored_label(ui.visuals().warn_fg_color, clip_message(m))
                    .on_hover_text(m.as_str());
            }
            if is_err {
                ui.colored_label(ui.visuals().error_fg_color, clip_message(&status))
                    .on_hover_text(status.as_str());
            } else {
                ui.label(status);
            }
            if self.stale {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "The document changed since this run — results may be stale.",
                );
            }
        });
        if let Some((off, msg)) = self.errors.first() {
            ui.horizontal(|ui| {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!(
                        "First record error (byte {}): {}",
                        group(*off),
                        clip_message(msg)
                    ),
                );
                if ui
                    .small_button("Go")
                    .on_hover_text("Jump to the record")
                    .clicked()
                {
                    act.jump = Some(*off);
                }
            });
        }
        if self.outputs.is_empty() {
            // Keep the panel's height while there are no results (no jumping buttons).
            ui.allocate_space(ui.available_size());
        } else {
            self.results(ui, &mut act);
        }
        act
    }

    fn results(&mut self, ui: &mut egui::Ui, act: &mut PanelAction) {
        let row_h = ui.text_style_height(&egui::TextStyle::Monospace) + 4.0;
        let n = self.outputs.len();
        let cut_note = self.cut_note();
        ui.columns(2, |cols| {
            let [left, right] = cols else { return };
            egui::ScrollArea::vertical()
                .id_salt("jq-outputs")
                .auto_shrink([false, false])
                .show_rows(left, row_h, n, |ui, range| {
                    // One line per row: the virtualization assumes a fixed row height.
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    for i in range {
                        let Some(row) = self.outputs.get(i) else {
                            continue;
                        };
                        let mut line: String = row.text.chars().take(ROW_CHARS).collect();
                        if row.truncated || row.text.len() > line.len() {
                            line.push('…');
                        }
                        let text = RichText::new(format!("{:>5}  {line}", i + 1)).monospace();
                        let resp = ui.selectable_label(self.selected == Some(i), text);
                        if resp.clicked() {
                            self.selected = Some(i);
                            act.jump = Some(row.offset);
                        }
                    }
                });
            let detail = self.detail();
            right.horizontal(|ui| {
                let can_copy = detail.as_ref().is_some_and(|(_, cut)| !cut);
                if ui
                    .add_enabled(can_copy, egui::Button::new("Copy"))
                    .on_disabled_hover_text(format!("The output is {cut_note}"))
                    .clicked()
                    && let Some((t, _)) = &detail
                {
                    ui.ctx().copy_text(t.clone());
                }
                let all_whole = self.total == n as u64 && self.outputs.iter().all(|r| !r.truncated);
                if ui
                    .add_enabled(all_whole, egui::Button::new("Copy all"))
                    .on_hover_text("Every output, one per line")
                    .on_disabled_hover_text("Some outputs are cut or were not kept — use Export…")
                    .clicked()
                {
                    let all: Vec<&str> = self.outputs.iter().map(|r| r.text.as_str()).collect();
                    ui.ctx().copy_text(all.join("\n"));
                }
                if let Some((_, true)) = &detail {
                    ui.colored_label(ui.visuals().warn_fg_color, cut_note.as_str());
                }
            });
            egui::ScrollArea::both()
                .id_salt("jq-detail")
                .auto_shrink([false, false])
                .show(right, |ui| {
                    // No wrapping: a wrapped label drops the indentation of pretty text.
                    if let Some((t, _)) = &detail {
                        ui.add(
                            egui::Label::new(RichText::new(t).monospace())
                                .selectable(true)
                                .extend(),
                        );
                    }
                });
        });
    }
}

/// A message as the panel shows it: long ones (a jq error can quote the whole input) are cut to a
/// few lines, so the panel never pushes the tree off the window; the full text is on hover.
fn clip_message(m: &str) -> std::borrow::Cow<'_, str> {
    const MAX: usize = 400;
    match m.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}…", m.get(..i).unwrap_or(m)).into(),
        None => m.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn open(name: &str, content: &str) -> OpenDoc {
        let dir = jv_core::scratch::root().join(format!("jv-app-query-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        // A process id can come back: an earlier run's sidecar would be restored.
        let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&p));
        let mut d = OpenDoc::open(&p, jv_core::source::Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        d
    }

    fn stream_target(d: &mut OpenDoc, sel: &[u64]) -> Result<(String, Mode), String> {
        d.view.selected = Some(sel.to_vec());
        QueryUi::target(d, Scope::Stream).map(|t| (t.label, t.mode))
    }

    /// Stream takes the selected array or the nearest one around the selection (so jumping to a
    /// result keeps the target); NDJSON falls back to every record.
    #[test]
    fn the_stream_target_is_the_nearest_array() {
        let mut d = open("t.json", r#"{"a":[{"x":[1,2]},{"y":1}],"b":1}"#);
        let elems = |l: &str| Ok((l.to_owned(), Mode::Elements));
        assert_eq!(stream_target(&mut d, &[0, 0]), elems("$.a[*]"));
        assert_eq!(stream_target(&mut d, &[0, 0, 1]), elems("$.a[*]"));
        assert_eq!(stream_target(&mut d, &[0, 0, 1, 0]), elems("$.a[*]"));
        assert_eq!(stream_target(&mut d, &[0, 0, 0, 0]), elems("$.a[0].x[*]"));
        assert!(stream_target(&mut d, &[0, 1]).is_err());
        assert!(stream_target(&mut d, &[0]).is_err());

        let mut d = open("t.jsonl", "{\"a\":[1,2]}\n[3,4]\n{\"b\":{\"c\":1}}\n");
        let lines = Ok(("every NDJSON record".to_owned(), Mode::Lines));
        assert_eq!(stream_target(&mut d, &[0]), lines);
        assert_eq!(
            stream_target(&mut d, &[1]),
            lines,
            "a record that is an array: all records"
        );
        assert_eq!(stream_target(&mut d, &[2, 0, 0]), lines);
        assert_eq!(
            stream_target(&mut d, &[0, 0]).map(|t| t.1),
            Ok(Mode::Elements)
        );
        assert_eq!(
            stream_target(&mut d, &[0, 0, 1]).map(|t| t.1),
            Ok(Mode::Elements)
        );
    }

    /// A pretty export's preview goes into a one-line row as the same JSON.
    #[test]
    fn pretty_previews_become_one_line() {
        let pretty = "{\r\n\t\t\"a b\": [\n    1,\n    \"x  y\"\n  ]\n}";
        assert_eq!(one_line(pretty.into()), "{\"a b\": [1,\"x  y\"]}");
        assert_eq!(one_line("\" spaced  \"".into()), "\" spaced  \"");
    }

    /// A stream over an array exports one array in the array's layout, unless the name ends in
    /// .jsonl / .ndjson; NDJSON records and node queries export JSON Lines.
    #[test]
    fn an_array_stream_exports_an_array_unless_named_json_lines() {
        let mut d = open("exp.json", "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n");
        d.view.selected = Some(vec![0, 0]);
        let t = QueryUi::target(&d, Scope::Stream).unwrap();
        let fmt = |t: &Target, name: &str| QueryUi::export_format(&d, t, Path::new(name));
        assert_eq!(
            fmt(&t, "x.json"),
            SinkFormat::Array(Layout::pretty(b"  ", b"  ", false))
        );
        assert_eq!(
            fmt(&t, "x.txt"),
            SinkFormat::Array(Layout::pretty(b"  ", b"  ", false))
        );
        assert_eq!(fmt(&t, "x.JSONL"), SinkFormat::Lines);
        assert_eq!(fmt(&t, "x.ndjson"), SinkFormat::Lines);
        let node = QueryUi::target(&d, Scope::Node).unwrap();
        assert_eq!(fmt(&node, "x.json"), SinkFormat::Lines);

        let mut d = open("exp.jsonl", "{\"a\":1}\n{\"a\":2}\n");
        d.view.selected = Some(vec![0]);
        let t = QueryUi::target(&d, Scope::Stream).unwrap();
        assert_eq!(
            QueryUi::export_format(&d, &t, Path::new("x.json")),
            SinkFormat::Lines
        );
    }

    /// What a replacement run produces: the filter on the node, laid out as detected (the
    /// worker does the same; `tests/jq_worker.rs` runs the real one).
    fn result_of(d: &OpenDoc, t: &Target, filter: &str) -> String {
        let (a, b) = (t.offset, t.offset + t.size);
        let bytes = d.src.read_range(a, b).into_owned();
        let layout = Layout::of_range(&d.src, a, b);
        let p = jv_core::jq::engine::Program::compile(filter).unwrap();
        let mut out = Vec::new();
        p.run(jv_core::jq::val::parse(&bytes, 64).unwrap(), |v| {
            jv_core::jq::write::write_layout(&v, &layout, usize::MAX, &mut out)
        });
        String::from_utf8(out).unwrap()
    }

    /// A replacement is one edit of the open document: Ctrl+Z (`undo_edit`) restores every byte
    /// and deletes the sidecar, the .json is never written, and a result prepared before an
    /// edit no longer matches the document.
    #[test]
    fn a_replacement_is_one_undoable_edit() {
        use jv_core::edit::ops::Op;
        let text = "{\n  \"cfg\": {\n    \"retries\": 3,\n    \"ratio\": 1.10\n  },\n  \"tags\": [\"a\", \"b\"]\n}\n";
        let mut d = open("replace.json", text);
        let side = jv_core::edit::sidecar::beside(&d.path);
        d.view.selected = Some(vec![0, 0]);
        let t = QueryUi::target(&d, Scope::Node).unwrap();
        assert_eq!(t.path, [0, 0]);
        let key = edit_key(&d);
        let new = result_of(&d, &t, r#".retries += 2 | .modes = ["x"]"#);
        assert_eq!(
            new,
            "{\n    \"retries\": 5,\n    \"ratio\": 1.10,\n    \"modes\": [\n      \"x\"\n    ]\n  }"
        );
        let before = d.src.read_range(0, d.src.len()).into_owned();
        let (value, _) = check_draft(&new, false).unwrap();
        d.commit(&Op::Replace {
            path: t.path.clone(),
            value,
        })
        .unwrap();
        assert_eq!(d.src.map.pending(), 1, "one transaction");
        assert_ne!(edit_key(&d), key, "an older result is refused now");
        let after = String::from_utf8(d.src.read_range(0, d.src.len()).into_owned()).unwrap();
        assert_eq!(
            after,
            text.replace("{\n    \"retries\": 3,\n    \"ratio\": 1.10\n  }", &new)
        );
        assert!(side.is_file());
        assert_eq!(
            std::fs::read_to_string(&d.path).unwrap(),
            text,
            "the .json is untouched"
        );

        assert!(d.undo_edit().is_some());
        assert_eq!(
            d.src.read_range(0, d.src.len()).into_owned(),
            before,
            "every byte back"
        );
        assert_eq!(before, text.as_bytes());
        assert!(!side.exists(), "nothing left to keep");
        assert_eq!(edit_key(&d), key);
    }

    /// The worker's output is checked like a typed draft: invalid JSON, an oversized file and
    /// (in an NDJSON line) line breaks are handled before the preview.
    #[test]
    fn a_replacement_result_is_checked_before_the_preview() {
        let dir = jv_core::scratch::root().join(format!("jv-app-query-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("result.json");
        std::fs::write(&f, "{\"a\": [1,\n 2]}").unwrap();
        // A process id can come back: an earlier run's sidecar would be restored.
        let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&f));
        assert_eq!(read_replacement(&f, false).unwrap(), "{\"a\": [1,\n 2]}");
        assert!(!read_replacement(&f, true).unwrap().contains('\n'));
        std::fs::write(&f, "{\"a\": }").unwrap();
        assert!(
            read_replacement(&f, false)
                .unwrap_err()
                .contains("invalid JSON")
        );
        std::fs::write(&f, vec![b' '; MAX_DRAFT + 1]).unwrap();
        assert!(
            read_replacement(&f, false)
                .unwrap_err()
                .contains("larger than")
        );
        std::fs::remove_file(&f).unwrap();
        assert!(read_replacement(&f, false).is_err());
    }

    /// QA 8: after Apply, a transformed export with the same filter ran on the pending result and
    /// applied it twice. It is refused before the file dialog, as is a general-engine filter.
    #[test]
    fn transformed_export_refuses_an_applied_filter_and_the_general_engine() {
        use jv_core::edit::ops::Op;
        let mut d = open("txtwice.json", r#"{"items":[{"price":1},{"price":2}]}"#);
        let q = QueryUi {
            text: ".items[].price |= . * 2".into(),
            ..QueryUi::default()
        };
        assert_eq!(q.mutation_export_blocker(&d), None);
        let general = QueryUi {
            text: "sort_by(.x)".into(),
            ..QueryUi::default()
        };
        assert!(
            general
                .mutation_export_blocker(&d)
                .is_some_and(|e| e.contains("general engine"))
        );
        d.commit_batch(
            &[Op::Replace {
                path: vec![0, 0, 0, 0],
                value: "2".into(),
            }],
            &mutate::label(&q.text),
        )
        .unwrap();
        assert!(
            q.mutation_export_blocker(&d)
                .is_some_and(|e| e.contains("already applied"))
        );
        drop(d);
    }
}

#[cfg(test)]
mod clip_tests {
    use super::clip_message;

    #[test]
    fn long_messages_are_cut_on_a_char_boundary() {
        assert_eq!(clip_message("short"), "short");
        let long = "é".repeat(5000);
        let c = clip_message(&long);
        assert_eq!(c.chars().count(), 401);
        assert!(c.ends_with('…'));
    }
}

#[cfg(test)]
mod example_tests {
    use super::{EXAMPLES, Example, STREAM_EXAMPLES};
    use jv_core::jq::engine::{Program, RunEnd};
    use jv_core::jq::val;

    const ARRAY: &str = r#"[
        {"id": 1, "name": "admin", "status": "error", "price": 120, "created": "2026-01-02",
         "password": "x", "active": false, "meta": {"id": 7}},
        {"id": 2, "name": "bob", "status": "ok", "price": 80, "created": "2026-01-01",
         "password": "y", "active": true}
    ]"#;
    const OBJECT: &str = r#"{"a": null, "b": 1, "c": null}"#;
    const RECORD: &str = r#"{"id": 3, "name": "c", "level": "error", "ts": 1, "msg": "Timeout",
        "duration_ms": 1500, "error": "x", "user": {"id": 9}, "tags": ["A", "b"]}"#;

    fn outputs(e: &Example, input: &str) -> usize {
        let p = Program::compile(e.code)
            .unwrap_or_else(|err| panic!("{}: `{}` does not compile: {err}", e.label, e.code));
        let mut n = 0;
        let end = p.run(val::parse(input.as_bytes(), 64).unwrap(), |_| {
            n += 1;
            true
        });
        assert!(
            matches!(end, RunEnd::Finished),
            "{}: `{}` failed on its sample",
            e.label,
            e.code
        );
        n
    }

    /// Every example compiles in the app's engine (jaq) and gives output on a typical input:
    /// a menu entry that errors would teach the wrong thing.
    #[test]
    fn every_example_runs() {
        for e in EXAMPLES {
            let input = if e.code.starts_with("to_entries") {
                OBJECT
            } else {
                ARRAY
            };
            assert!(outputs(e, input) > 0, "{}: no output", e.label);
        }
        for e in STREAM_EXAMPLES {
            assert!(outputs(e, RECORD) > 0, "{}: no output", e.label);
        }
    }
}
