//! Measure mode (`--measure out.json`): plays a scripted scenario in a real window on a real file
//! (open → first rows → full index → scroll to middle/end → search + jump → whole-file jq
//! mutation: run, preview, apply, undo → screenshot), writes the measured timings + RSS to
//! JSON, then closes the window.

use crate::app::App;
use crate::util::encode_png;
use crossbeam_channel::{Receiver, bounded};
use eframe::egui;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    WaitRows,
    WaitIndex,
    ScrollMid,
    ScrollEnd,
    Search,
    Mutate,
    Shot,
    Finish,
    Closed,
}

pub struct Measure {
    out: PathBuf,
    search: Option<String>,
    mutate: Option<String>,
    screenshot: Option<PathBuf>,
    phase: Phase,
    frames: u32,
    phase_started: Instant,
    kv: Vec<(String, String)>,
    scroll_frames_ms: Vec<f64>,
    shot_rx: Option<Receiver<Result<(), String>>>,
}

const MIB: f64 = 1024.0 * 1024.0;
const TIMEOUT: Duration = Duration::from_secs(900);

impl Measure {
    pub fn new(
        out: PathBuf,
        search: Option<String>,
        mutate: Option<String>,
        screenshot: Option<PathBuf>,
    ) -> Self {
        Self {
            out,
            search,
            mutate,
            screenshot,
            phase: Phase::WaitRows,
            frames: 0,
            phase_started: Instant::now(),
            kv: Vec::new(),
            scroll_frames_ms: Vec::new(),
            shot_rx: None,
        }
    }

    fn put(&mut self, k: &str, v: impl ToString) {
        self.kv.push((k.to_owned(), v.to_string()));
    }

    fn put_str(&mut self, k: &str, v: &str) {
        self.kv.push((
            k.to_owned(),
            format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")),
        ));
    }

    fn put_mem(&mut self, app: &mut App, label: &str) {
        if let Some((ws, private)) = app.sample_memory(true) {
            self.put(
                &format!("ws_{label}_mib"),
                format!("{:.1}", ws as f64 / MIB),
            );
            self.put(
                &format!("private_{label}_mib"),
                format!("{:.1}", private as f64 / MIB),
            );
        }
    }

    fn go(&mut self, p: Phase) {
        self.phase = p;
        self.frames = 0;
        self.phase_started = Instant::now();
    }

    /// The whole-file mutation: start it, wait for its preview, apply it, undo it.
    fn mutate(&mut self, app: &mut App, ctx: &egui::Context) {
        let Some(filter) = self.mutate.clone() else {
            self.go(Phase::Shot);
            return;
        };
        if self.frames == 1 {
            if let Some(d) = &app.doc
                && d.edit_blocker().is_none()
            {
                app.editing = true;
                app.query.open = true;
                app.query.text = filter.clone();
                let c = ctx.clone();
                app.query.start_mutation(d, move || c.request_repaint());
            }
            self.put_str("mutate_filter", &filter);
            return;
        }
        if app.query.running() || app.query.planning.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }
        if let Some(e) = &app.query.engine {
            self.put_str("mutate_engine", &e.clone());
        }
        if let Some(t) = app.query.snapshot_time {
            self.put("mutate_snapshot_ms", t.as_millis());
        }
        self.put(
            "mutate_run_ms",
            app.query.elapsed.map_or(0, |t| t.as_millis()),
        );
        self.put(
            "mutate_worker_peak_mib",
            format!("{:.1}", app.query.peak_rss as f64 / MIB),
        );
        self.put("mutate_records", app.query.progress.records);
        self.put("mutate_skipped", app.query.progress.skipped);
        let Some(m) = app.query.mutation.take() else {
            let (status, _) = app.query.status();
            let msg = app.query.message.clone().unwrap_or(status);
            self.put_str("mutate_error", &msg);
            self.go(Phase::Shot);
            return;
        };
        self.put("mutate_planning_ms", m.planning.as_millis());
        self.put("mutate_edits", m.plan.preview.edits);
        self.put_str("mutate_preview", &m.plan.preview.headline());
        self.put_str("mutate_save", &m.plan.preview.save);
        if let Some(r) = m.plan.preview.rows.first() {
            self.put_str(
                "mutate_first_edit",
                &format!("{}: {} -> {}", r.path, r.old, r.new),
            );
        }
        match app.apply_mutation(m) {
            Some(ms) => self.put("mutate_apply_ms", format!("{ms:.1}")),
            None => self.put_str(
                "mutate_apply_error",
                &app.query.message.clone().unwrap_or_default(),
            ),
        }
        self.put_mem(app, "after_mutation");
        let t = Instant::now();
        app.undo();
        self.put(
            "mutate_undo_ms",
            format!("{:.1}", t.elapsed().as_secs_f64() * 1000.0),
        );
        self.go(Phase::Shot);
    }

    pub fn step(&mut self, app: &mut App, ctx: &egui::Context) {
        self.frames += 1;
        app.sample_memory(true);
        if self.phase_started.elapsed() > TIMEOUT && self.phase != Phase::Closed {
            self.put_str("timeout_in_phase", &format!("{:?}", self.phase));
            self.go(Phase::Finish);
        }
        match self.phase {
            Phase::WaitRows => {
                if app.error.is_some() || app.doc.is_none() {
                    let e = app.error.clone().unwrap_or_else(|| "no file open".into());
                    self.put_str("error", &e);
                    self.go(Phase::Finish);
                    return;
                }
                let Some(d) = &app.doc else { return };
                if let Some(t) = d.first_rows_after {
                    let (len, fmt) = (d.src.len(), format!("{:?}", d.skel.format));
                    self.put("file_bytes", len);
                    self.put_str("format", &fmt);
                    self.put(
                        "process_to_first_frame_ms",
                        app.first_frame_after.map_or(0, |t| t.as_millis()),
                    );
                    self.put("open_to_first_rows_ms", t.as_millis());
                    self.put("process_to_first_rows_ms", app.t0.elapsed().as_millis());
                    self.put_mem(app, "first_rows");
                    self.go(Phase::WaitIndex);
                } else if !d.indexing() && self.frames > 30 {
                    // The index is done, but not a single row can be displayed (e.g. a binary /
                    // BOM-prefixed file):
                    // record that too, and continue on to the screenshot.
                    self.put("file_bytes", d.src.len());
                    self.put_str("first_rows", "no rows to display");
                    self.go(Phase::WaitIndex);
                }
            }
            Phase::WaitIndex => {
                let Some(d) = &app.doc else { return };
                if !d.indexing() {
                    let idx_ms = d.indexed_after.map_or(0, |t| t.as_millis());
                    let len = d.src.len();
                    let cks: usize = d.skel.containers.iter().map(|c| c.checkpoints.len()).sum();
                    let (errs, bigs, rows) = (
                        d.skel.error_count,
                        d.skel.containers.len(),
                        d.rows.row_count(),
                    );
                    let root_children = d.skel.root().map_or(0, |r| r.child_count);
                    let top_children = d.skel.containers.get(1).map_or(0, |c| c.child_count);
                    let index_err = d.index_error.clone();
                    self.put("index_total_ms", idx_ms);
                    self.put(
                        "index_mib_per_s",
                        format!("{:.0}", len as f64 / MIB / (idx_ms.max(1) as f64 / 1000.0)),
                    );
                    self.put("parse_errors", errs);
                    self.put("big_containers", bigs);
                    self.put("checkpoints", cks);
                    self.put("root_children", root_children);
                    self.put("top_container_children", top_children);
                    self.put("visible_row_count", rows);
                    if let Some(e) = index_err {
                        self.put_str("index_error", &e);
                    }
                    self.put_mem(app, "after_index");
                    // For the scroll test, expand the largest visible container (JSON: the `users`
                    // array);
                    // otherwise there would be only a few rows and the measurement would say
                    // nothing.
                    if let Some(d) = &mut app.doc {
                        let biggest = d
                            .visible(0, 50)
                            .into_iter()
                            .filter(|r| r.info.kind.is_container() && !r.expanded)
                            .max_by_key(|r| r.info.n);
                        if let Some(r) = biggest.filter(|r| r.info.n > 1000) {
                            d.expand(&r.path);
                        }
                        d.view.top_row = d.rows.row_count() / 2;
                    }
                    let rows_now = app.doc.as_ref().map_or(0, |d| d.rows.row_count());
                    self.put("scroll_test_row_count", rows_now);
                    self.go(Phase::ScrollMid);
                }
            }
            Phase::ScrollMid => {
                // Jump ~1000 rows every frame: the visible-rows cache never hits, so this is the
                // worst case
                // (continuous fast scrolling in the middle of the file).
                if self.frames > 1 {
                    self.scroll_frames_ms
                        .push(app.last_frame_cpu.as_secs_f64() * 1000.0);
                }
                if let Some(d) = &mut app.doc {
                    d.view.top_row = d.view.top_row.saturating_add(997);
                }
                if self.frames >= 120 {
                    let mut v = self.scroll_frames_ms.clone();
                    v.sort_by(f64::total_cmp);
                    if !v.is_empty() {
                        let avg = v.iter().sum::<f64>() / v.len() as f64;
                        let p95 = v.get(v.len() * 95 / 100).copied().unwrap_or(0.0);
                        let max = v.last().copied().unwrap_or(0.0);
                        self.put("scroll_frames", v.len());
                        self.put("scroll_frame_cpu_avg_ms", format!("{avg:.2}"));
                        self.put("scroll_frame_cpu_p95_ms", format!("{p95:.2}"));
                        self.put("scroll_frame_cpu_max_ms", format!("{max:.2}"));
                    }
                    self.put_mem(app, "after_scroll");
                    if let Some(d) = &mut app.doc {
                        d.view.top_row = u64::MAX;
                    }
                    self.go(Phase::ScrollEnd);
                }
            }
            Phase::ScrollEnd => {
                if self.frames == 3 {
                    self.put(
                        "end_frame_cpu_ms",
                        format!("{:.2}", app.last_frame_cpu.as_secs_f64() * 1000.0),
                    );
                }
                if self.frames >= 5 {
                    if let Some(d) = &mut app.doc {
                        d.view.top_row = 0;
                        d.view.frac = 0.0;
                    }
                    self.go(Phase::Search);
                }
            }
            Phase::Search => {
                let Some(term) = self.search.clone() else {
                    self.go(Phase::Mutate);
                    return;
                };
                if self.frames == 1 {
                    app.search.open = true;
                    app.search.text = term.clone();
                    app.start_search();
                    return;
                }
                if app.search.done {
                    let first = app
                        .search
                        .first_hit_after
                        .map_or(-1, |t| t.as_millis() as i64);
                    let total = app.search.elapsed.map_or(0, |t| t.as_millis());
                    let hits = app.search.total;
                    let stored = app.search.hits.len();
                    self.put_str("search_term", &term);
                    self.put("search_first_hit_ms", first);
                    self.put("search_total_ms", total);
                    self.put("search_hits", hits);
                    // Jump to the middle stored hit: only its ancestors get expanded.
                    if stored > 0 {
                        let t = Instant::now();
                        app.goto_hit(stored / 2);
                        self.put(
                            "jump_to_hit_ms",
                            format!("{:.2}", t.elapsed().as_secs_f64() * 1000.0),
                        );
                        let path = app
                            .doc
                            .as_ref()
                            .and_then(|d| d.view.selected.as_ref().and_then(|p| d.json_path(p)));
                        if let Some(p) = path {
                            self.put_str("jumped_to_path", &p);
                        }
                        if let Some(m) = app.search.message.clone() {
                            self.put_str("jump_message", &m);
                        }
                    }
                    self.put_mem(app, "after_search");
                    self.go(Phase::Mutate);
                }
            }
            Phase::Mutate => self.mutate(app, ctx),
            Phase::Shot => {
                let Some(path) = self.screenshot.clone() else {
                    self.go(Phase::Finish);
                    return;
                };
                if self.frames == 3 {
                    let (tx, rx) = bounded(1);
                    ctx.request_screenshot(move |img| {
                        let [w, h] = img.size;
                        let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                        let png = encode_png(
                            u32::try_from(w).unwrap_or(0),
                            u32::try_from(h).unwrap_or(0),
                            &rgba,
                        );
                        let _ = tx.send(std::fs::write(&path, png).map_err(|e| e.to_string()));
                    });
                    self.shot_rx = Some(rx);
                }
                if let Some(rx) = &self.shot_rx {
                    if let Ok(r) = rx.try_recv() {
                        if let Err(e) = r {
                            self.put_str("screenshot_error", &e);
                        }
                        self.go(Phase::Finish);
                    } else if self.frames > 300 {
                        self.put_str("screenshot_error", "timed out");
                        self.go(Phase::Finish);
                    }
                }
            }
            Phase::Finish => {
                self.put_mem(app, "final");
                self.put("ws_peak_mib", format!("{:.1}", app.peak_ws() as f64 / MIB));
                let mut json = String::from("{\n");
                for (i, (k, v)) in self.kv.iter().enumerate() {
                    let comma = if i + 1 < self.kv.len() { "," } else { "" };
                    let _ = writeln!(json, "  \"{k}\": {v}{comma}");
                }
                json.push_str("}\n");
                let _ = std::fs::write(&self.out, json);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                self.go(Phase::Closed);
            }
            Phase::Closed => {}
        }
    }
}
