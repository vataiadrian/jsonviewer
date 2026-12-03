//! "Query (jq)" panel (ARCHITECTURE.md §16): a jq filter on the selected node, or on every
//! NDJSON record / array element (stream), run in the `--jq-worker` process. The UI only drains
//! events; Cancel kills the worker.

use crate::doc::OpenDoc;
use crate::util::{count, group, human_bytes};
use eframe::egui::{self, Key, Modifiers, RichText};
use jv_core::Format;
use jv_core::jq::client::{self, Caps, Outcome, QueryEvent, QueryHandle};
use jv_core::jq::proto::{Job, Limits, Mode, Progress};
use jv_core::jq::{
    DEPTH_LIMIT, MEMORY_LIMIT, NODE_LIMIT, RECORD_LIMIT, STREAM_PREVIEW, default_threads, prefilter,
};
use jv_core::window::Kind;
use std::path::PathBuf;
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

/// Quick templates of a node query: (menu label, filter).
pub const TEMPLATES: &[(&str, &str)] = &[
    ("Filter by field", r#".[] | select(.status == "error")"#),
    (
        "Count by field (reduce)",
        r#"reduce .[] as $x ({}; .[$x.status | tostring] += 1)"#,
    ),
    (
        "Group and count",
        r#"group_by(.status) | map({status: .[0].status, count: length})"#,
    ),
    ("Extract fields", ".[] | {id, name}"),
];

/// Quick templates of a stream query (the input is one record).
pub const STREAM_TEMPLATES: &[(&str, &str)] = &[
    ("Filter by field", r#"select(.level == "error")"#),
    (
        "Filter and extract",
        r#"select(.level == "error") | {ts, msg}"#,
    ),
    (
        "Field matches a regex",
        r#"select(.msg | test("timeout"; "i"))"#,
    ),
    ("Extract fields", "{id, name}"),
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
    pub offset: u64,
    pub size: u64,
    pub mode: Mode,
}

#[derive(Default)]
pub struct QueryUi {
    pub open: bool,
    pub focus: bool,
    pub has_focus: bool,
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
    /// Pretty text of the selected output: (index, text, cut).
    detail: Option<(usize, String, bool)>,
}

/// Result of drawing the panel: what the app should do.
#[derive(Default)]
pub struct PanelAction {
    pub run: bool,
    /// Run with every output written to a file (the app asks where).
    pub export: bool,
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

    /// The document changed: stop a run; results stay visible but are marked stale.
    pub fn invalidate(&mut self) {
        self.handle = None; // Drop → kill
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
                offset: a,
                size: b - a,
                mode: Mode::Single,
            }),
            Scope::Stream => Ok(Target {
                label: format!("{label}[*]"),
                offset: a,
                size: b - a,
                mode: Mode::Elements,
            }),
        }
    }

    /// The prefilter a stream run of the current filter would use: (bytes, derived).
    pub fn effective_prefilter(&self) -> Option<(Vec<u8>, bool)> {
        if !self.prefilter.is_empty() {
            return Some((self.prefilter.as_bytes().to_vec(), false));
        }
        prefilter::derive(&self.text).map(|p| (p, true))
    }

    /// Starts the filter on `target` (the logical bytes of an edited document); with `export`
    /// every output also goes into that file.
    pub fn start(
        &mut self,
        d: &OpenDoc,
        target: Target,
        export: Option<PathBuf>,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.handle = None;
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
        self.used_prefilter = prefilter
            .as_ref()
            .map(|(p, auto)| (String::from_utf8_lossy(p).into_owned(), *auto));
        let (pieces, add) = d.src.snapshot(target.offset, target.offset + target.size);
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
            sink: None,
            pieces,
            add,
        };
        let caps = Caps {
            outputs: MAX_OUTPUTS,
            text_bytes: TEXT_CAP,
        };
        let spawned = std::env::current_exe()
            .and_then(|exe| client::spawn(&exe, job, caps, export.clone(), notify));
        match spawned {
            Ok(h) => {
                self.handle = Some(h);
                self.started = Some(Instant::now());
                self.target = Some(target);
                self.export = export;
            }
            Err(e) => self.message = Some(format!("Cannot start the jq worker: {e}")),
        }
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
                        text: o.text,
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
            s.push_str(&format!(" ({} skipped by the prefilter)", group(p.skipped)));
        }
        if p.errors > 0 {
            s.push_str(&format!(" · {}", count(p.errors, "record error")));
        }
        s
    }

    /// One line on how the run stands or ended: (text, is_error).
    pub fn status(&self) -> (String, bool) {
        let outs = count(self.total, "output");
        let took =
            |d: Option<Duration>| d.map_or(String::new(), |d| format!(" in {} ms", d.as_millis()));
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

    pub fn panel(&mut self, ui: &mut egui::Ui, target: &Result<Target, String>) -> PanelAction {
        let mut act = PanelAction::default();
        ui.horizontal(|ui| {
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
                        ui.colored_label(ui.visuals().warn_fg_color, text)
                            .on_hover_text(format!(
                                "Larger than the {} limit of a node query",
                                human_bytes(NODE_LIMIT)
                            ));
                    } else {
                        ui.label(RichText::new(text).monospace());
                    }
                }
                Err(e) => {
                    ui.colored_label(ui.visuals().warn_fg_color, e);
                }
            }
            ui.menu_button("Templates", |ui| {
                let list = match self.scope {
                    Scope::Node => TEMPLATES,
                    Scope::Stream => STREAM_TEMPLATES,
                };
                for (label, code) in list {
                    if ui.button(*label).on_hover_text(*code).clicked() {
                        self.text = (*code).to_owned();
                        self.focus = true;
                        ui.close();
                    }
                }
            });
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
                if ui
                    .add_enabled(can_run, egui::Button::new("Export…"))
                    .on_hover_text(
                        "Run and write every output to a file, one per line (JSON Lines) — \
                         no 10,000 limit",
                    )
                    .clicked()
                {
                    act.export = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").on_hover_text("Esc").clicked() {
                    act.close = true;
                }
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
        if self.focus {
            editor.request_focus();
            self.focus = false;
        }
        let mut focused = editor.has_focus();
        if self.scope == Scope::Stream {
            ui.horizontal(|ui| {
                ui.label("Prefilter");
                let hint = match prefilter::derive(&self.text) {
                    Some(p) => format!("auto: \"{}\"", String::from_utf8_lossy(&p)),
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
                focused |= field.has_focus();
            });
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
                ui.colored_label(ui.visuals().warn_fg_color, m);
            }
            if is_err {
                ui.colored_label(ui.visuals().error_fg_color, status);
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
                    format!("First record error (byte {}): {msg}", group(*off)),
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
                    if let Some((t, _)) = &detail {
                        ui.add(egui::Label::new(RichText::new(t).monospace()).selectable(true));
                    }
                });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn open(name: &str, content: &str) -> OpenDoc {
        let dir = std::env::temp_dir().join(format!("jv-app-query-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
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
}
