//! Whole-file mutation (ARCHITECTURE.md §16.9): which engine runs a filter, the worker job, the
//! preview of the planned edits (counts, size change, save cost, the first edits) and its dialog.
//! The run itself is a [`crate::query::QueryUi`] run; planning and applying are
//! [`crate::doc::OpenDoc::plan_mutation_preview`] and `commit_planned`.

use crate::query::{literal_text, one_line};
use crate::util::{count, group, human_bytes};
use eframe::egui::{self, Key, Modifiers, RichText};
use jv_core::edit::EditedSource;
use jv_core::edit::inplace::{self, Class};
use jv_core::edit::ops::{Op, Planned};
use jv_core::index::Skeleton;
use jv_core::jq::edits::{self, Target};
use jv_core::jq::mutation::{self, Literal};
use jv_core::jq::proto::{Job, Limits, Mode, Sink, SinkFormat};
use jv_core::jq::{
    DEPTH_LIMIT, MEMORY_LIMIT, NODE_LIMIT, RECORD_LIMIT, STREAM_PREVIEW, default_threads,
};
use jv_core::nav::Doc;
use jv_core::{Format, IndexConfig};
use std::path::Path;

/// Edits listed in the preview.
pub const PREVIEW_ROWS: usize = 200;
/// Characters of a value in a preview row.
const CELL: usize = 160;
/// Outputs a mutation run may report (it reports none: its result is the edits file).
const MAX_OUTPUTS: u64 = 10_000;

/// The engine of a whole-file mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Engine {
    /// Element by element over one array (every NDJSON line), on several threads, with the
    /// prefilter the filter gives.
    Element {
        keys: Vec<String>,
        threads: u32,
        prefilter: Option<Literal>,
    },
    /// The lazy engine on the whole document, on one thread.
    General,
}

impl Engine {
    /// E.g. "element mode, 15 threads, prefilter 2530000 (number)" or "general engine (single
    /// thread)".
    pub fn describe(&self, format: Format) -> String {
        match self {
            Self::Element {
                threads, prefilter, ..
            } => {
                let unit = match format {
                    Format::Json => "element",
                    Format::Ndjson => "line",
                };
                let mut s = format!("{unit} mode, {threads} threads");
                if let Some(p) = prefilter {
                    s.push_str(&format!(", prefilter {}", literal_text(p)));
                }
                s
            }
            Self::General => "general engine (single thread)".into(),
        }
    }
}

/// Chooses the engine of `filter`: element-wise when it has such a shape over an array that
/// exists (NDJSON: always — the filter runs on every line), the general engine otherwise
/// (`.meta.x = 1`, `del(.users[5])`, `setpath(…)`, `walk(f)`…).
pub fn choose(
    src: &EditedSource,
    skel: &Skeleton,
    cfg: &IndexConfig,
    filter: &str,
) -> Result<(Engine, Target), String> {
    if !skel.complete {
        return Err("the document is not fully indexed yet".into());
    }
    let threads = default_threads();
    if cfg.format == Format::Ndjson {
        let target = edits::target(src, skel, cfg, &[])?;
        let engine = Engine::Element {
            keys: Vec::new(),
            threads,
            prefilter: mutation::line_literal(filter),
        };
        return Ok((engine, target));
    }
    if let Ok(m) = mutation::recognize(filter)
        && let Ok(target) = edits::target(src, skel, cfg, &m.keys)
    {
        let engine = Engine::Element {
            keys: m.keys,
            threads,
            prefilter: m.literal,
        };
        return Ok((engine, target));
    }
    Ok((Engine::General, edits::document_target(src)))
}

/// The worker job of a mutation: its edits go to `file`; the general engine reads the index
/// snapshot at `index`.
pub fn job(
    base: &Path,
    src: &EditedSource,
    engine: &Engine,
    target: &Target,
    filter: &str,
    file: &Path,
    index: Option<&Path>,
) -> Job {
    let (mode, input, threads, prefilter, spec) = match engine {
        Engine::Element {
            keys,
            threads,
            prefilter,
        } => (
            if target.path.is_empty() {
                Mode::Lines
            } else {
                Mode::Elements
            },
            RECORD_LIMIT,
            *threads,
            prefilter.clone(),
            edits::spec(src, target, keys),
        ),
        Engine::General => (Mode::Document, NODE_LIMIT, 1, None, Default::default()),
    };
    let (pieces, add) = src.snapshot(target.start, target.end);
    Job {
        base: base.to_owned(),
        offset: target.start,
        mode,
        filter: filter.to_owned(),
        pretty: false,
        limits: Limits {
            memory: MEMORY_LIMIT,
            input,
            max_outputs: MAX_OUTPUTS,
            preview: STREAM_PREVIEW,
            depth: DEPTH_LIMIT,
            threads,
        },
        prefilter,
        sink: Some(Sink {
            path: file.to_owned(),
            format: SinkFormat::Edits(spec),
        }),
        index: index.map(Path::to_owned),
        spill: src.spill_path().map(Path::to_owned),
        pieces,
        add,
    }
}

/// The worker job of a transformed export of a mutation (ARCHITECTURE.md §16.10): the same
/// records as [`job`], but the whole new document goes into the sink (the client writes it
/// beside the chosen file and renames it). Element engine only: the general engine's result is
/// one lazily patched document that only becomes edits.
pub fn export_job(
    base: &Path,
    src: &EditedSource,
    engine: &Engine,
    target: &Target,
    filter: &str,
) -> Result<Job, String> {
    let Engine::Element { keys, .. } = engine else {
        return Err(format!(
            "Transformed export… writes element-wise mutations ({}) or any filter on NDJSON; \
             this one needs the general engine",
            mutation::SHAPES
        ));
    };
    let spec = edits::transform_spec(src, target, keys)?;
    let mut job = job(base, src, engine, target, filter, Path::new(""), None);
    job.sink = Some(Sink {
        path: Default::default(), // the client writes beside the chosen file and renames
        format: SinkFormat::Transformed(Box::new(spec)),
    });
    Ok(job)
}

/// The undo label of a mutation: `jq: ` and the filter on one line, shortened.
pub fn label(filter: &str) -> String {
    let one: String = filter.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s: String = one.chars().take(80).collect();
    if one.chars().count() > 80 {
        s.push('…');
    }
    format!("jq: {s}")
}

/// One edit as listed in the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub path: String,
    pub old: String,
    pub new: String,
}

/// What a planned mutation does, for its preview.
#[derive(Clone, Debug, Default)]
pub struct Preview {
    pub edits: usize,
    /// Edits per kind ("replace", "delete"…), only the kinds present.
    pub kinds: Vec<(&'static str, usize)>,
    /// The document's length change.
    pub delta: i64,
    /// What saving to the .json will take, with every pending edit.
    pub save: String,
    /// The first [`PREVIEW_ROWS`] edits.
    pub rows: Vec<Row>,
    pub warnings: Vec<String>,
}

impl Preview {
    /// E.g. "3 edits (2 replace, 1 delete) · +12 B".
    pub fn headline(&self) -> String {
        let kinds: Vec<String> = self.kinds.iter().map(|(k, n)| format!("{n} {k}")).collect();
        format!(
            "{} ({}) · {}{}",
            count(self.edits as u64, "edit"),
            kinds.join(", "),
            if self.delta >= 0 { "+" } else { "−" },
            human_bytes(self.delta.unsigned_abs())
        )
    }
}

/// `text` on one line, cut to [`CELL`] characters.
fn cell(text: String) -> String {
    let line = one_line(text);
    if line.chars().count() <= CELL {
        return line;
    }
    let mut s: String = line.chars().take(CELL).collect();
    s.push('…');
    s
}

/// A member's key as a JSON Path step, as the tree's paths write it.
fn key_step(k: &str) -> String {
    jv_core::text::key_segment(k)
}

/// The preview of `ops` (planned as `planned`) on `src`, without the save cost.
pub fn preview(
    src: &EditedSource,
    skel: &Skeleton,
    cfg: &IndexConfig,
    ops: &[Op],
    planned: &Planned,
) -> Preview {
    let doc = Doc::with_index(src, src.index(skel), cfg);
    let path_of = |p: &[u64]| -> String {
        match doc.resolve(p) {
            Some(v) if v.is_empty() => "$".into(),
            Some(v) => doc.json_path(&v),
            None => format!("{p:?}"),
        }
    };
    let text_of = |p: &[u64]| -> String {
        let Some(info) = doc.resolve(p).and_then(|v| v.last().copied()) else {
            return "?".into();
        };
        let (a, b) = (info.value, doc.value_end(&info));
        let bytes = src.read_range(a, b.min(a + 4 * CELL as u64));
        let mut t = String::from_utf8_lossy(&bytes).into_owned();
        if b > a + 4 * CELL as u64 {
            t.push('…');
        }
        cell(t)
    };
    let mut kinds = [
        ("replace", 0),
        ("delete", 0),
        ("insert", 0),
        ("rename", 0),
        ("split", 0),
    ];
    let mut rows = Vec::new();
    for op in ops {
        let k = match op {
            Op::Replace { .. } => 0,
            Op::Delete { .. } => 1,
            Op::Insert { .. } | Op::InsertMany { .. } => 2,
            Op::Rename { .. } => 3,
            Op::ReplaceMany { .. } => 4,
        };
        if let Some(e) = kinds.get_mut(k) {
            e.1 += 1;
        }
        if rows.len() >= PREVIEW_ROWS {
            continue;
        }
        let row = match op {
            Op::Replace { path, value } => Row {
                path: path_of(path),
                old: text_of(path),
                new: cell(value.clone()),
            },
            Op::Delete { path } => Row {
                path: path_of(path),
                old: text_of(path),
                new: "(deleted)".into(),
            },
            Op::Rename { path, key } => Row {
                path: path_of(path),
                old: "(key)".into(),
                new: cell(format!("{key:?}")),
            },
            Op::ReplaceMany { path, values } => Row {
                path: path_of(path),
                old: text_of(path),
                new: cell(values.join(", ")),
            },
            Op::Insert {
                parent,
                at,
                key,
                value,
            } => Row {
                path: match key {
                    Some(k) => format!("{}{}", path_of(parent), key_step(k)),
                    None => format!("{}[{at}]", path_of(parent)),
                },
                old: "(new)".into(),
                new: cell(value.clone()),
            },
            Op::InsertMany { parent, at, items } => Row {
                path: format!(
                    "{}{}",
                    path_of(parent),
                    match items.first() {
                        Some((Some(k), _)) => key_step(k),
                        _ => format!("[{at}]"),
                    }
                ),
                old: "(new)".into(),
                new: cell(format!(
                    "{}: {}",
                    count(items.len() as u64, "value"),
                    items
                        .iter()
                        .map(|(_, v)| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            },
        };
        rows.push(row);
    }
    Preview {
        edits: ops.len(),
        kinds: kinds.into_iter().filter(|(_, n)| *n > 0).collect(),
        delta: planned.delta(),
        save: String::new(),
        rows,
        warnings: planned.warnings().to_vec(),
    }
}

/// What saving to the .json will take once `planned` is applied to `src` (with every other
/// pending edit): in place, a reflink splice of the grown sections (ReFS / XFS / Btrfs block cloning), or a
/// tail shift rewriting the file after the first grown section. `dir`: the document's folder.
pub fn save_cost(mut src: EditedSource, cfg: &IndexConfig, planned: Planned, dir: &Path) -> String {
    if let Err(e) = src.apply_planned(cfg, planned) {
        return format!("save: cannot estimate ({e})");
    }
    let plan = inplace::plan(&src, cfg.format);
    let grown: Vec<_> = plan
        .spans
        .iter()
        .filter(|s| matches!(s.class, Class::Remains(_)))
        .collect();
    if grown.is_empty() {
        return format!(
            "save: in place ({} written)",
            count(plan.spans.len() as u64, "section")
        );
    }
    let in_place = plan.spans.len() - grown.len();
    let first = grown.iter().map(|s| s.a).min().unwrap_or(0);
    let head = if in_place > 0 {
        format!("{} in place, then ", count(in_place as u64, "section"))
    } else {
        String::new()
    };
    if jv_core::edit::reflink::probe(dir).is_some() {
        format!(
            "save: {head}{} by block cloning (reflink): only the changed clusters are written",
            count(grown.len() as u64, "grown section")
        )
    } else {
        format!(
            "save: {head}a tail shift rewrites {} after byte {}",
            human_bytes(plan.len_after.saturating_sub(first)),
            group(first)
        )
    }
}

/// The preview dialog's decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    None,
    Apply,
    Cancel,
    /// Write the result to a new file instead ([`export_job`]).
    Export,
}

/// The preview dialog: headline, save cost, warnings and the first edits (path, old → new).
/// `export`: whether a transformed export can write the result instead (else why not).
pub fn show(
    ctx: &egui::Context,
    p: &Preview,
    label: &str,
    timing: &str,
    export: Result<(), &str>,
) -> Choice {
    let mut choice = Choice::None;
    egui::Window::new("Whole-file mutation")
        .collapsible(false)
        .resizable(true)
        .default_size([980.0, 560.0])
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(RichText::new(label).monospace());
            ui.label(RichText::new(p.headline()).strong());
            ui.label(&p.save);
            if !timing.is_empty() {
                ui.label(RichText::new(timing).weak());
            }
            for w in &p.warnings {
                ui.colored_label(ui.visuals().warn_fg_color, w);
            }
            if p.edits > p.rows.len() {
                ui.label(format!(
                    "The first {} of {} edits:",
                    group(p.rows.len() as u64),
                    group(p.edits as u64)
                ));
            }
            let max_h = (ui.available_height() - 50.0).max(120.0);
            egui::ScrollArea::both()
                .id_salt("jq-mutation-rows")
                .max_height(max_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("jq-mutation-grid")
                        .striped(true)
                        .num_columns(3)
                        .show(ui, |ui| {
                            for r in &p.rows {
                                ui.label(RichText::new(&r.path).monospace());
                                ui.label(RichText::new(&r.old).monospace().weak());
                                ui.label(RichText::new(format!("→ {}", r.new)).monospace());
                                ui.end_row();
                            }
                        });
                });
            ui.label("Applied as one edit: Ctrl+Z undoes all of it.");
            ui.horizontal(|ui| {
                if ui.button("Apply").clicked() {
                    choice = Choice::Apply;
                }
                if ui.button("Cancel").on_hover_text("Esc").clicked() {
                    choice = Choice::Cancel;
                }
                let resp = ui
                    .add_enabled(export.is_ok(), egui::Button::new("Transformed export…"))
                    .on_hover_text(
                        "Leave this document as it is and write the changed document to a new \
                         file (the filter runs again)",
                    );
                let resp = match export {
                    Err(e) => resp.on_disabled_hover_text(e),
                    Ok(()) => resp,
                };
                if resp.clicked() {
                    choice = Choice::Export;
                }
            });
        });
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        choice = Choice::Cancel;
    }
    choice
}

#[cfg(test)]
mod tests {
    use super::*;
    use jv_core::source::{Mode as SrcMode, Source};

    fn open(name: &str, text: &str, format: Format) -> (EditedSource, Skeleton, IndexConfig) {
        let dir = jv_core::scratch::root().join(format!("jv-app-mutate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        // A process id can come back: an earlier run's sidecar would be restored.
        let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&p));
        let cfg = IndexConfig::new(format);
        let skel = jv_core::index::index_slice(text.as_bytes(), &cfg).unwrap();
        let src = EditedSource::new(Source::open(&p, SrcMode::Pread).unwrap());
        (src, skel, cfg)
    }

    #[test]
    fn the_engine_follows_the_filter() {
        let text = r#"{"meta": {"n": 1}, "users": [{"id": 1, "score": 2}, {"id": 2, "score": 3}]}"#;
        let (src, skel, cfg) = open("choose.json", text, Format::Json);
        for (filter, element) in [
            ("(.users[] | select(.id == 2)).score |= 999", true),
            (".users[] |= del(.score)", true),
            ("del(.users[] | select(.id == 1))", true),
            (".meta.n = 2", false),
            ("del(.users[1])", false),
            (r#"setpath(["meta", "n"]; 5)"#, false),
            ("walk(if type == \"number\" then . + 1 else . end)", false),
            (".missing[] |= 1", false),
        ] {
            let (e, t) = choose(&src, &skel, &cfg, filter).unwrap();
            assert_eq!(matches!(e, Engine::Element { .. }), element, "{filter}");
            if element {
                assert_eq!(t.path, vec![0, 1], "{filter}");
            } else {
                assert_eq!((t.start, t.end), (0, text.len() as u64));
            }
        }
        let (e, _) = choose(
            &src,
            &skel,
            &cfg,
            "(.users[] | select(.id == 2)).score |= 9",
        )
        .unwrap();
        assert!(e.describe(Format::Json).ends_with(", prefilter 2 (number)"));
        assert_eq!(
            Engine::General.describe(Format::Json),
            "general engine (single thread)"
        );
        let (_, t) = choose(&src, &skel, &cfg, ".meta.n = 2").unwrap();
        let f = Path::new("x.edits");
        let j = job(
            Path::new("b.json"),
            &src,
            &Engine::General,
            &t,
            ".meta.n = 2",
            f,
            Some(Path::new("x.skel")),
        );
        assert_eq!(
            (j.mode, j.limits.threads, j.limits.input),
            (Mode::Document, 1, NODE_LIMIT)
        );
        assert!(j.index.is_some() && j.prefilter.is_none());
        let lines = "{\"a\":1}\n{\"a\":2}\n";
        let (src, skel, cfg) = open("choose.jsonl", lines, Format::Ndjson);
        let (e, t) = choose(&src, &skel, &cfg, r#"(select(.a == 2)).b = 1"#).unwrap();
        assert!(matches!(
            &e,
            Engine::Element {
                prefilter: Some(_),
                ..
            }
        ));
        assert!(e.describe(Format::Ndjson).starts_with("line mode"));
        let j = job(Path::new("b.jsonl"), &src, &e, &t, "x", f, None);
        assert_eq!(j.mode, Mode::Lines);
        // A filter that drops the lines it does not select gets no prefilter.
        let (e, _) = choose(&src, &skel, &cfg, r#"select(.a == 2) | .b = 1"#).unwrap();
        assert!(matches!(
            &e,
            Engine::Element {
                prefilter: None,
                ..
            }
        ));
    }

    #[test]
    fn the_preview_lists_paths_old_and_new() {
        let text = "{\"meta\": {\"n\": 1}, \"users\": [10, 20, 30], \"x y\": true}\n";
        let (src, skel, cfg) = open("preview.json", text, Format::Json);
        let ops = vec![
            Op::Replace {
                path: vec![0, 0, 0],
                value: "22".into(),
            },
            Op::Delete {
                path: vec![0, 1, 1],
            },
            Op::Insert {
                parent: vec![0, 0],
                at: 1,
                key: Some("m".into()),
                value: "{\n  \"deep\": [1,\n 2]}".into(),
            },
            Op::Replace {
                path: vec![0, 2],
                value: "false".into(),
            },
        ];
        let planned = src.plan_many(&skel, &cfg, &ops, "jq: t").unwrap();
        let p = preview(&src, &skel, &cfg, &ops, &planned);
        assert_eq!(p.edits, 4);
        assert_eq!(p.kinds, vec![("replace", 2), ("delete", 1), ("insert", 1)]);
        let row = |path: &str, old: &str, new: &str| Row {
            path: path.into(),
            old: old.into(),
            new: new.into(),
        };
        assert_eq!(
            p.rows,
            vec![
                row("$.meta.n", "1", "22"),
                row("$.users[1]", "20", "(deleted)"),
                row("$.meta.m", "(new)", "{\"deep\": [1,2]}"),
                row("$['x y']", "true", "false"),
            ]
        );
        let mut after = src
            .planning_copy()
            .open(
                &jv_core::scratch::root()
                    .join(format!("jv-app-mutate-{}", std::process::id()))
                    .join("preview.json"),
            )
            .unwrap();
        after.edit_many(&skel, &cfg, &ops, "x").unwrap();
        assert_eq!(p.delta, after.len() as i64 - text.len() as i64);
        assert!(
            p.headline()
                .starts_with("4 edits (2 replace, 1 delete, 1 insert) · +")
        );
        // Saving: the grown document needs more than in-place writes; the same length fits.
        let dir = jv_core::scratch::root();
        let same = vec![Op::Replace {
            path: vec![0, 0, 0],
            value: "7".into(),
        }];
        let planned = src.plan_many(&skel, &cfg, &same, "jq: s").unwrap();
        let copy = src
            .planning_copy()
            .open(
                &jv_core::scratch::root()
                    .join(format!("jv-app-mutate-{}", std::process::id()))
                    .join("preview.json"),
            )
            .unwrap();
        assert_eq!(
            save_cost(copy, &cfg, planned, dir),
            "save: in place (1 section written)"
        );
        assert_eq!(label("  .a  |=\n 1 "), "jq: .a |= 1");
        assert!(label(&"x".repeat(100)).ends_with("x…"));
    }
}
