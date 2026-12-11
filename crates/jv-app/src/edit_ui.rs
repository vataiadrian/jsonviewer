//! Draft editor window (E1): edits a value / member / NDJSON line with live validation.
//! The piece list is touched only on "Save", as a validated production.

use crate::doc::OpenDoc;
use eframe::egui::{self, Key, Modifiers, RichText};
use jv_core::Format;
use jv_core::edit::ops::{MAX_DRAFT, Op};
use jv_core::edit::validate::{flatten_newlines, validate_value};
use jv_core::window::Kind;

/// Largest value loaded for editing (above this only replace / delete).
/// (The text field re-lays out on every keystroke — noticeably slow for larger values.)
const PREFILL_LIMIT: u64 = 256 * 1024;
/// Live validation up to this size (above it, on save).
const LIVE_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Debug)]
enum Kind2 {
    Edit {
        path: Vec<u64>,
        member: bool,
        orig_key: String,
        orig_value: Option<String>,
    },
    Insert {
        parent: Vec<u64>,
        at: u64,
        object: bool,
    },
}

pub struct EditDialog {
    kind: Kind2,
    key: String,
    value: String,
    ndjson_line: bool,
    error: Option<String>,
    checked: Option<String>,
    focus: bool,
    title: String,
}

pub enum DialogResult {
    Open,
    Cancelled,
    /// Successful save: labels and warnings of the executed operations.
    Committed(Vec<String>),
}

/// Byte offset → (line, column), 1-based.
fn line_col(s: &str, at: usize) -> (usize, usize) {
    let head = s.get(..at.min(s.len())).unwrap_or(s);
    let line = head.matches('\n').count() + 1;
    let col = head.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, col)
}

impl EditDialog {
    /// Edit an existing value (and, for an object member, its key).
    pub fn edit(d: &OpenDoc, path: &[u64]) -> Option<Self> {
        let info = d.info_at(path)?;
        let member = info.key.is_some();
        let orig_key = info
            .key
            .map(|k| {
                let w = jv_core::bytes::ByteSource::window(&d.src, k, 64 * 1024);
                jv_core::text::decode_string(w.bytes(), k, 64 * 1024).0
            })
            .unwrap_or_default();
        let (a, b) = d.subtree_range(&info);
        let orig_value = (b - a <= PREFILL_LIMIT)
            .then(|| String::from_utf8(d.src.read_range(a, b).into_owned()).ok())
            .flatten();
        let title = d.json_path(path).unwrap_or_else(|| "$".into());
        Some(Self {
            key: orig_key.clone(),
            value: orig_value.clone().unwrap_or_default(),
            ndjson_line: d.skel.format == Format::Ndjson && path.len() == 1,
            error: None,
            checked: None,
            focus: true,
            title: format!("Edit: {title}"),
            kind: Kind2::Edit {
                path: path.to_vec(),
                member,
                orig_key,
                orig_value,
            },
        })
    }

    /// New child at position `at` of container `parent`.
    pub fn insert(d: &OpenDoc, parent: &[u64], at: u64) -> Option<Self> {
        let object = match parent.is_empty() {
            true => false,
            false => d.info_at(parent)?.kind == Kind::Object,
        };
        if !parent.is_empty() && !d.info_at(parent)?.kind.is_container() {
            return None;
        }
        let where_ = d.json_path(parent).unwrap_or_else(|| "$".into());
        Some(Self {
            key: String::new(),
            value: "null".into(),
            ndjson_line: d.skel.format == Format::Ndjson && parent.is_empty(),
            error: None,
            checked: None,
            focus: true,
            title: format!("New item: {where_} [{at}]"),
            kind: Kind2::Insert {
                parent: parent.to_vec(),
                at,
                object,
            },
        })
    }

    fn validate(&mut self) {
        if self.checked.as_deref() == Some(self.value.as_str()) {
            return;
        }
        self.checked = Some(self.value.clone());
        if self.value.len() > LIVE_LIMIT {
            self.error = None;
            return;
        }
        let text = if self.ndjson_line {
            flatten_newlines(&self.value)
        } else {
            self.value.clone()
        };
        self.error = validate_value(text.as_bytes()).err().map(|e| {
            let (l, c) = line_col(&self.value, e.at);
            format!("line {l}, column {c}: {}", e.msg)
        });
    }

    fn ops(&self) -> Result<Vec<Op>, String> {
        match &self.kind {
            Kind2::Edit {
                path,
                member,
                orig_key,
                orig_value,
            } => {
                let mut ops = Vec::new();
                if *member && self.key != *orig_key {
                    ops.push(Op::Rename {
                        path: path.clone(),
                        key: self.key.clone(),
                    });
                }
                if orig_value.as_deref() != Some(self.value.as_str())
                    && !(orig_value.is_none() && self.value.is_empty())
                {
                    ops.push(Op::Replace {
                        path: path.clone(),
                        value: self.value.clone(),
                    });
                }
                Ok(ops)
            }
            Kind2::Insert { parent, at, object } => {
                if *object && self.key.is_empty() {
                    return Err("inserting into an object requires a key".into());
                }
                Ok(vec![Op::Insert {
                    parent: parent.clone(),
                    at: *at,
                    key: object.then(|| self.key.clone()),
                    value: self.value.clone(),
                }])
            }
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, d: &mut OpenDoc) -> DialogResult {
        self.validate();
        let mut save = false;
        let mut cancel = false;
        let has_key = matches!(
            self.kind,
            Kind2::Edit { member: true, .. } | Kind2::Insert { object: true, .. }
        );
        let too_big = matches!(
            self.kind,
            Kind2::Edit {
                orig_value: None,
                ..
            }
        );
        egui::Window::new(RichText::new(&self.title).strong())
            .collapsible(false)
            .resizable(true)
            .default_size([640.0, 360.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if has_key {
                    ui.horizontal(|ui| {
                        let l = ui.label("Key:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.key)
                                .desired_width(f32::INFINITY)
                                .hint_text("plain text — JSON escaping is automatic"),
                        )
                        .labelled_by(l.id);
                    });
                }
                ui.label(if self.ndjson_line {
                    "Value (JSON; line breaks become spaces — the NDJSON line stays on one line):"
                } else {
                    "Value (JSON — numbers and strings are kept byte for byte):"
                });
                if too_big {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "The value is larger than 256 KiB, so it is not loaded. Entering a new value replaces it; leaving it empty changes only the key.",
                    );
                }
                let resp = egui::ScrollArea::vertical()
                    .max_height(ui.available_height() - 64.0)
                    .show(ui, |ui| {
                        let r = ui.add(
                            egui::TextEdit::multiline(&mut self.value)
                                .code_editor()
                                .desired_rows(8)
                                .desired_width(f32::INFINITY),
                        );
                        crate::a11y::name(&r, "Value (JSON)");
                        r
                    })
                    .inner;
                if self.focus {
                    resp.request_focus();
                    self.focus = false;
                }
                match &self.error {
                    Some(e) => {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    None if self.value.len() > LIVE_LIMIT => {
                        ui.label(RichText::new("Large draft: validated on save.").weak());
                    }
                    None => {
                        ui.label(RichText::new("✔ valid JSON").weak());
                    }
                }
                ui.horizontal(|ui| {
                    let ok = self.error.is_none() || self.value.is_empty() && too_big;
                    save = ui
                        .add_enabled(ok, egui::Button::new("Apply"))
                        .on_hover_text("Ctrl+Enter — the file on disk changes only when you save (Ctrl+S)")
                        .clicked();
                    cancel = ui.button("Cancel").on_hover_text("Esc").clicked();
                });
            });
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
            save = self.error.is_none();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            cancel = true;
        }
        if cancel {
            return DialogResult::Cancelled;
        }
        if !save {
            return DialogResult::Open;
        }
        if self.value.len() > MAX_DRAFT {
            self.error = Some(format!("the draft can be at most {} MiB", MAX_DRAFT >> 20));
            return DialogResult::Open;
        }
        let ops = match self.ops() {
            Ok(o) => o,
            Err(e) => {
                self.error = Some(e);
                return DialogResult::Open;
            }
        };
        if ops.is_empty() {
            return DialogResult::Cancelled;
        }
        let mut done = Vec::new();
        for op in &ops {
            match d.commit(op) {
                Ok(out) => {
                    done.push(match out.warning {
                        Some(w) => format!("{} ({w})", out.label),
                        None => out.label,
                    });
                    // After a key rename the value is still at the same path.
                }
                Err(e) => {
                    self.error = Some(e);
                    return if done.is_empty() {
                        DialogResult::Open
                    } else {
                        DialogResult::Committed(done)
                    };
                }
            }
        }
        DialogResult::Committed(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_counts_chars() {
        assert_eq!(line_col("ab\ncé x", 7), (2, 4));
        assert_eq!(line_col("x", 0), (1, 1));
    }
}
