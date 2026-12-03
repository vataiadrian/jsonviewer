//! "Query (jq)" panel (ARCHITECTURE.md §16): a jq filter on the selected node, run in the
//! `--jq-worker` process. The UI only drains events; Cancel kills the worker.

use crate::doc::OpenDoc;
use crate::util::{count, group, human_bytes};
use eframe::egui::{self, Key, Modifiers, RichText};
use jv_core::jq::client::{self, Caps, Outcome, QueryEvent, QueryHandle};
use jv_core::jq::proto::{Job, Limits, Mode, Progress};
use jv_core::jq::{DEPTH_LIMIT, MEMORY_LIMIT, NODE_LIMIT};
use std::time::{Duration, Instant};

/// Outputs kept with their text (the rest are counted).
pub const MAX_OUTPUTS: u64 = 10_000;
/// Text kept per output.
const PREVIEW: u32 = 64 << 10;
/// Text kept across outputs.
const TEXT_CAP: u64 = 16 << 20;
/// Characters of an output shown in its list row.
const ROW_CHARS: usize = 240;

/// Quick templates: (menu label, filter).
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

pub struct OutputRow {
    pub offset: u64,
    pub text: String,
    pub truncated: bool,
}

/// What a run is about: the selected node at start.
#[derive(Clone, Debug)]
pub struct Target {
    pub label: String,
    pub offset: u64,
    pub size: u64,
}

#[derive(Default)]
pub struct QueryUi {
    pub open: bool,
    pub focus: bool,
    pub has_focus: bool,
    pub text: String,
    pub handle: Option<QueryHandle>,
    pub outputs: Vec<OutputRow>,
    /// All outputs, stored or not.
    pub total: u64,
    pub progress: Progress,
    pub started: Option<Instant>,
    pub elapsed: Option<Duration>,
    pub compile: Option<Duration>,
    pub outcome: Option<Outcome>,
    pub target: Option<Target>,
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

    /// A new document: forget everything but the filter text.
    pub fn reset(&mut self) {
        *self = Self {
            open: self.open,
            text: std::mem::take(&mut self.text),
            ..Default::default()
        };
    }

    /// The node a run would use now, or why there is none.
    pub fn target(d: &OpenDoc) -> Result<Target, String> {
        let path = d.view.selected.clone().unwrap_or_else(|| vec![0]);
        let info = d.info_at(&path).ok_or("select a node first")?;
        if info.partial {
            return Err("the selected node is not fully indexed yet".into());
        }
        let (a, b) = d.subtree_range(&info);
        if b < a || b > d.src.len() {
            return Err("the selected node is not fully indexed yet".into());
        }
        let label = d.json_path(&path).unwrap_or_else(|| "$".into());
        Ok(Target {
            label,
            offset: a,
            size: b - a,
        })
    }

    /// Starts the filter on `target` (the logical bytes of an edited document).
    pub fn start(&mut self, d: &OpenDoc, target: Target, notify: impl Fn() + Send + Sync + 'static) {
        self.handle = None;
        self.outputs.clear();
        self.total = 0;
        self.progress = Progress::default();
        self.elapsed = None;
        self.compile = None;
        self.outcome = None;
        self.selected = None;
        self.detail = None;
        self.stale = false;
        self.message = None;
        if target.size > NODE_LIMIT {
            self.message = Some(format!(
                "The selected node is {}; queries run on nodes up to {}",
                human_bytes(target.size),
                human_bytes(NODE_LIMIT)
            ));
            return;
        }
        let (pieces, add) = d.src.snapshot(target.offset, target.offset + target.size);
        let job = Job {
            base: d.path.clone(),
            offset: target.offset,
            mode: Mode::Single,
            filter: self.text.clone(),
            pretty: false,
            limits: Limits {
                memory: MEMORY_LIMIT,
                input: NODE_LIMIT,
                max_outputs: MAX_OUTPUTS,
                preview: PREVIEW,
                depth: DEPTH_LIMIT,
            },
            pieces,
            add,
        };
        let caps = Caps {
            outputs: MAX_OUTPUTS,
            text_bytes: TEXT_CAP,
        };
        let spawned = std::env::current_exe()
            .and_then(|exe| client::spawn(&exe, job, caps, notify));
        match spawned {
            Ok(h) => {
                self.handle = Some(h);
                self.started = Some(Instant::now());
                self.target = Some(target);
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
                QueryEvent::Progress(p) => self.progress = p,
                QueryEvent::Output(o) => {
                    self.total += 1;
                    self.outputs.push(OutputRow {
                        offset: o.offset,
                        text: o.text,
                        truncated: o.truncated,
                    });
                }
                QueryEvent::Dropped(n) => self.total += n,
                QueryEvent::RecordError { .. } => {}
                QueryEvent::Finished(o) => finished = Some(o),
            }
        }
        if let Some(o) = finished {
            self.elapsed = self.started.map(|t| t.elapsed());
            self.outcome = Some(o);
            self.handle = None;
            if self.selected.is_none() && !self.outputs.is_empty() {
                self.selected = Some(0);
            }
        }
    }

    /// One line on how the run stands or ended: (text, is_error).
    pub fn status(&self) -> (String, bool) {
        let outs = count(self.total, "output");
        let took = |d: Option<Duration>| d.map_or(String::new(), |d| format!(" in {} ms", d.as_millis()));
        if self.running() {
            let el = self.started.map_or(Duration::ZERO, |t| t.elapsed());
            let secs = el.as_secs_f64().max(1e-3);
            let mibs = self.progress.bytes as f64 / secs / (1 << 20) as f64;
            return (
                format!(
                    "Running… {:.1} s · {} read ({:.0} MiB/s) · {} · {} · worker {}",
                    el.as_secs_f64(),
                    human_bytes(self.progress.bytes),
                    mibs,
                    count(self.progress.records, "record"),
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
        match o {
            Outcome::Done { halt: None } => (
                format!(
                    "Done: {outs}{kept}{} · compile {} ms · worker peak {}",
                    took(self.elapsed),
                    self.compile.map_or(0, |c| c.as_millis()),
                    human_bytes(self.progress.rss)
                ),
                false,
            ),
            Outcome::Done { halt: Some(c) } => {
                (format!("Stopped by halt (exit code {c}) after {outs}{kept}"), false)
            }
            Outcome::CompileError(e) => (format!("Compile error: {e}"), true),
            Outcome::Error(e) => (format!("jq error after {outs}: {e}"), true),
            Outcome::Cancelled => (format!("Cancelled after {outs}{kept}"), false),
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

    pub fn panel(&mut self, ui: &mut egui::Ui, target: &Result<Target, String>) -> PanelAction {
        let mut act = PanelAction::default();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Query (jq)").strong());
            ui.add(egui::Button::selectable(true, "Selected node"))
                .on_hover_text("Run the filter once, on the selected node (up to 8 MiB)");
            ui.add_enabled(false, egui::Button::selectable(false, "Stream"))
                .on_disabled_hover_text(
                    "Run the filter on every NDJSON record / array element — not available yet",
                );
            match target {
                Ok(t) => {
                    let text = format!("{} · {}", t.label, human_bytes(t.size));
                    if t.size > NODE_LIMIT {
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
                for (label, code) in TEMPLATES {
                    if ui.button(*label).on_hover_text(*code).clicked() {
                        self.text = (*code).to_owned();
                        self.focus = true;
                        ui.close();
                    }
                }
            });
            let can_run = target.as_ref().is_ok_and(|t| t.size <= NODE_LIMIT)
                && !self.text.trim().is_empty();
            if self.running() {
                if ui.button("Cancel").on_hover_text("Stops the worker at once").clicked() {
                    self.cancel();
                }
            } else if ui
                .add_enabled(can_run, egui::Button::new("Run"))
                .on_hover_text("Ctrl+Enter")
                .clicked()
            {
                act.run = true;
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
                .hint_text(r#"jq filter, e.g. .[] | select(.level == "error") | .msg"#),
        );
        if self.focus {
            editor.request_focus();
            self.focus = false;
        }
        self.has_focus = editor.has_focus();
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
        ui.columns(2, |cols| {
            let [left, right] = cols else { return };
            egui::ScrollArea::vertical()
                .id_salt("jq-outputs")
                .auto_shrink([false, false])
                .show_rows(left, row_h, n, |ui, range| {
                    for i in range {
                        let Some(row) = self.outputs.get(i) else { continue };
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
                    .on_disabled_hover_text("The output is cut at 64 KiB")
                    .clicked()
                    && let Some((t, _)) = &detail
                {
                    ui.ctx().copy_text(t.clone());
                }
                let all_whole = self.total == n as u64 && self.outputs.iter().all(|r| !r.truncated);
                if ui
                    .add_enabled(all_whole, egui::Button::new("Copy all"))
                    .on_hover_text("Every output, one per line")
                    .on_disabled_hover_text("Some outputs are cut or were not kept")
                    .clicked()
                {
                    let all: Vec<&str> = self.outputs.iter().map(|r| r.text.as_str()).collect();
                    ui.ctx().copy_text(all.join("\n"));
                }
                if let Some((_, true)) = &detail {
                    ui.colored_label(ui.visuals().warn_fg_color, "cut at 64 KiB");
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
