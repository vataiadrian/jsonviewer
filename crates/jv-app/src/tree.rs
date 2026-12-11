//! Custom virtualized list: `u64` row index + sub-row pixel offset.
//!
//! Deliberately NOT `ScrollArea::show_rows`: with an f32 content height, 100 M rows × 20 px = 2·10⁹
//! px,
//! where f32 resolution is ~128 px — scrolling would jump. Here the position is a `u64` row + an
//! `f32`
//! fraction.

use crate::doc::{OpenDoc, ParentKind, RowData};
use crate::util::{count, group};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Key, Modifiers, Pos2, Rect, Sense, Shape, Stroke,
    Ui, Vec2,
    text::{LayoutJob, TextFormat},
};
use jv_core::Format;
use jv_core::bytes::ByteSource;
use jv_core::window::Kind;

pub struct Palette {
    pub key: Color32,
    pub string: Color32,
    pub number: Color32,
    pub literal: Color32,
    pub dim: Color32,
    pub text: Color32,
    pub error: Color32,
    pub selected: Color32,
    pub hover: Color32,
}

/// Ctrl+C (or Ctrl+Insert): the windowing layer turns these into [`egui::Event::Copy`] and
/// never delivers the key itself, so a `consume_key(COMMAND, C)` alone misses them.
pub(crate) fn take_copy(i: &mut egui::InputState) -> bool {
    let n = i.events.len();
    i.events.retain(|e| !matches!(e, egui::Event::Copy));
    i.events.len() != n || i.consume_key(Modifiers::COMMAND, Key::C)
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            key: Color32::from_rgb(0x8c, 0xb4, 0xe8),
            string: Color32::from_rgb(0xa5, 0xc9, 0x8a),
            number: Color32::from_rgb(0xe0, 0xa8, 0x70),
            literal: Color32::from_rgb(0xc5, 0x9a, 0xe0),
            dim: Color32::from_gray(0x80),
            text: Color32::from_gray(0xd8),
            error: Color32::from_rgb(0xf0, 0x6c, 0x6c),
            selected: Color32::from_rgba_unmultiplied(0x50, 0x80, 0xc0, 0x50),
            hover: Color32::from_rgba_unmultiplied(0xff, 0xff, 0xff, 0x0c),
        }
    } else {
        Palette {
            key: Color32::from_rgb(0x1f, 0x4e, 0x8c),
            string: Color32::from_rgb(0x2e, 0x6b, 0x1f),
            number: Color32::from_rgb(0xa1, 0x52, 0x00),
            literal: Color32::from_rgb(0x7a, 0x3b, 0x9e),
            dim: Color32::from_gray(0x80),
            text: Color32::from_gray(0x20),
            error: Color32::from_rgb(0xc0, 0x20, 0x20),
            selected: Color32::from_rgba_unmultiplied(0x40, 0x80, 0xe0, 0x40),
            hover: Color32::from_rgba_unmultiplied(0, 0, 0, 0x0a),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeAction {
    CopyPath(Vec<u64>),
    CopyValue(Vec<u64>),
    CopySubtree(Vec<u64>),
    /// Write the node's JSON to a file the user picks (any size).
    SaveSubtree(Vec<u64>),
    ExpandAll(Vec<u64>),
    CollapseSubtree(Vec<u64>),
    /// Editor mode (E1): edit value / key.
    Edit(Vec<u64>),
    /// New sibling after the selected one.
    InsertAfter(Vec<u64>),
    /// New child at the start of the selected container.
    InsertInto(Vec<u64>),
    Delete(Vec<u64>),
    /// Text view: copy the selected text.
    CopyText,
    /// Breadcrumb: open a file from this folder.
    OpenIn(std::path::PathBuf),
    /// Read the file again (text view after a save).
    Reload,
    /// A message for the status bar (why a key did nothing).
    Notice(String),
}

const ROW_H: f32 = 20.0;
const INDENT: f32 = 16.0;
const SCROLLBAR_W: f32 = 12.0;
/// A very long key must not fill the row — the value must stay visible too.
const MAX_KEY_CHARS: usize = 60;
/// No further indentation beyond this depth; a depth marker is shown at the start of the row.
const MAX_INDENT_DEPTH: usize = 24;
const MAX_VALUE_CHARS: usize = 400;

/// Left edge of the row content (indentation stops at MAX_INDENT_DEPTH levels).
fn indent_x(left: f32, path_len: usize) -> f32 {
    left + 6.0 + path_len.saturating_sub(1).min(MAX_INDENT_DEPTH) as f32 * INDENT
}

fn truncate_chars(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((i, _)) => (s[..i].to_owned(), true),
        None => (s.to_owned(), false),
    }
}

fn escape_visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push('·'),
            c => out.push(c),
        }
    }
    out
}

fn row_job(od: &OpenDoc, row: &RowData, pal: &Palette, font: &FontId) -> LayoutJob {
    let mut job = LayoutJob::default();
    let push = |job: &mut LayoutJob, text: &str, color: Color32| {
        job.append(
            text,
            0.0,
            TextFormat {
                font_id: font.clone(),
                color,
                ..Default::default()
            },
        );
    };
    let info = &row.info;
    // Beyond the indentation cap the depth is shown as a number.
    let depth = row.path.len().saturating_sub(1);
    if depth > MAX_INDENT_DEPTH {
        push(&mut job, &format!("»{depth} "), pal.dim);
    }
    match row.parent {
        ParentKind::Object => {
            if let Some(k) = info.key {
                let w = od.src.window(k, MAX_KEY_CHARS * 4 + 16);
                let (key, _) = jv_core::text::decode_string(w.bytes(), k, MAX_KEY_CHARS * 4);
                let (key, cut) = truncate_chars(&escape_visible(&key), MAX_KEY_CHARS);
                push(&mut job, &key, pal.key);
                if cut {
                    push(&mut job, "…", pal.dim);
                }
                push(&mut job, ": ", pal.dim);
            }
        }
        ParentKind::Array => push(&mut job, &format!("[{}]  ", info.ordinal), pal.dim),
        ParentKind::Root => {
            let single = od.skel.format == Format::Json
                && od.rows.row_count() > 0
                && od.ix().root_children() == 1;
            if single {
                push(&mut job, "$  ", pal.dim);
            } else {
                push(&mut job, &format!("#{}  ", info.ordinal + 1), pal.dim);
            }
        }
    }
    match info.kind {
        Kind::Object | Kind::Array => {
            let (open, close, unit) = if info.kind == Kind::Object {
                ("{", "}", "key")
            } else {
                ("[", "]", "item")
            };
            if row.expanded {
                push(&mut job, open, pal.dim);
            } else {
                push(&mut job, &format!("{open}…{close}"), pal.dim);
            }
            // While a container is still growing (indexing) the count is a lower bound: "12+ items".
            let label = if row.growing {
                format!("  {}+ {unit}s", group(info.n))
            } else {
                format!("  {}", count(info.n, unit))
            };
            push(&mut job, &label, pal.dim);
        }
        Kind::String => {
            let w = od.src.window(info.value, MAX_VALUE_CHARS * 4 + 16);
            let (s, cut_bytes) =
                jv_core::text::decode_string(w.bytes(), info.value, MAX_VALUE_CHARS * 4);
            let (s, cut) = truncate_chars(&escape_visible(&s), MAX_VALUE_CHARS);
            push(&mut job, &format!("\"{s}"), pal.string);
            if cut || cut_bytes {
                push(&mut job, "…", pal.dim);
            }
            push(&mut job, "\"", pal.string);
        }
        Kind::Number => push(
            &mut job,
            &jv_core::text::raw_slice(
                od.src.window(info.value, 64).bytes(),
                info.value,
                info.n,
                64,
            ),
            pal.number,
        ),
        Kind::True => push(&mut job, "true", pal.literal),
        Kind::False => push(&mut job, "false", pal.literal),
        Kind::Null => push(&mut job, "null", pal.literal),
        Kind::Invalid => push(&mut job, "(!) invalid value", pal.error),
    }
    if info.partial {
        // A too-long string is not an error, it just doesn't fit in the window (ARCHITECTURE.md §6.2); a truncated
        // container is.
        if info.kind == Kind::String {
            push(&mut job, "  (long string)", pal.dim);
        } else {
            push(&mut job, "  (!) truncated/invalid", pal.error);
        }
    }
    job
}

fn triangle(painter: &egui::Painter, center: Pos2, expanded: bool, color: Color32) {
    let s = 4.0;
    let pts = if expanded {
        vec![
            center + Vec2::new(-s, -s * 0.5),
            center + Vec2::new(s, -s * 0.5),
            center + Vec2::new(0.0, s * 0.7),
        ]
    } else {
        vec![
            center + Vec2::new(-s * 0.5, -s),
            center + Vec2::new(-s * 0.5, s),
            center + Vec2::new(s * 0.7, 0.0),
        ]
    };
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

impl OpenDoc {
    fn scroll_px(&mut self, dy: f32, max_top: u64) {
        let total = self.view.frac + dy;
        let whole = (total / ROW_H).floor();
        self.view.frac = total - whole * ROW_H;
        if whole < 0.0 {
            let back = (-whole) as u64;
            if back > self.view.top_row {
                self.view.top_row = 0;
                self.view.frac = 0.0;
            } else {
                self.view.top_row -= back;
            }
        } else {
            self.view.top_row = self.view.top_row.saturating_add(whole as u64);
        }
        if self.view.top_row >= max_top {
            self.view.top_row = max_top;
            self.view.frac = 0.0;
        }
    }

    fn ensure_visible(&mut self, row: u64, full_rows: u64) {
        if row < self.view.top_row {
            self.view.top_row = row;
            self.view.frac = 0.0;
        } else if row + 1 >= self.view.top_row + full_rows {
            self.view.top_row = (row + 2).saturating_sub(full_rows);
            self.view.frac = 0.0;
        }
    }

    fn select_row(&mut self, row: u64, full_rows: u64) {
        if let Some(p) = self.rows.resolve(row) {
            self.view.selected = Some(p);
            self.ensure_visible(row, full_rows);
        }
    }

    fn handle_keys(
        &mut self,
        ui: &Ui,
        full_rows: u64,
        editing: bool,
        actions: &mut Vec<TreeAction>,
    ) {
        let total = self.rows.row_count();
        if total == 0 {
            return;
        }
        let sel_row = self
            .view
            .selected
            .as_ref()
            .and_then(|p| self.rows.row_of(p));
        // In editor mode Enter / F2 edits and Insert / Delete modify; in viewer mode they do
        // nothing
        // (Enter toggles), so nothing gets modified by accident.
        let (edit, ins_after, ins_into, del) = if editing {
            ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Enter)
                        || i.consume_key(Modifiers::NONE, Key::F2),
                    i.consume_key(Modifiers::NONE, Key::Insert),
                    i.consume_key(Modifiers::SHIFT, Key::Insert),
                    i.consume_key(Modifiers::NONE, Key::Delete),
                )
            })
        } else {
            (false, false, false, false)
        };
        let (down, up, pgdn, pgup, home, end, right, left, enter, copy) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::PageUp),
                i.consume_key(Modifiers::NONE, Key::Home),
                i.consume_key(Modifiers::NONE, Key::End),
                i.consume_key(Modifiers::NONE, Key::ArrowRight),
                i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                i.consume_key(Modifiers::NONE, Key::Enter)
                    || i.consume_key(Modifiers::NONE, Key::Space),
                take_copy(i),
            )
        });
        let cur = sel_row.unwrap_or(self.view.top_row);
        let last = total - 1;
        let target = if down {
            Some(if sel_row.is_some() {
                (cur + 1).min(last)
            } else {
                cur
            })
        } else if up {
            Some(cur.saturating_sub(1))
        } else if pgdn {
            Some((cur + full_rows.max(1)).min(last))
        } else if pgup {
            Some(cur.saturating_sub(full_rows.max(1)))
        } else if home {
            Some(0)
        } else if end {
            Some(last)
        } else {
            None
        };
        if let Some(t) = target {
            self.select_row(t, full_rows);
            return;
        }
        let Some(path) = self.view.selected.clone() else {
            if ins_after && editing && self.rows.row_count() == 0 {
                actions.push(TreeAction::InsertInto(Vec::new()));
            }
            if copy {
                actions.push(TreeAction::Notice(
                    "Nothing copied: select a row first".into(),
                ));
            }
            return;
        };
        if edit {
            actions.push(TreeAction::Edit(path));
            return;
        }
        if ins_after {
            actions.push(TreeAction::InsertAfter(path));
            return;
        }
        if ins_into {
            actions.push(TreeAction::InsertInto(path));
            return;
        }
        if del {
            actions.push(TreeAction::Delete(path));
            return;
        }
        if right {
            if self.rows.is_expanded(&path) {
                self.select_row(cur + 1, full_rows);
            } else {
                self.expand(&path);
            }
        } else if left {
            if self.rows.is_expanded(&path) {
                self.collapse(&path);
            } else if let Some((_, parent)) = path.split_last().filter(|(_, p)| !p.is_empty())
                && let Some(r) = self.rows.row_of(parent)
            {
                self.select_row(r, full_rows);
            }
        } else if enter {
            self.toggle(&path);
        } else if copy {
            actions.push(TreeAction::CopyValue(path));
        }
    }

    /// Draws the tree. `keyboard`: whether to handle keys (not when the search field has focus);
    /// `editing`: editor mode (E1).
    pub fn show_tree(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        keyboard: bool,
        editing: bool,
    ) -> Vec<TreeAction> {
        let mut actions = Vec::new();
        let full = ui.available_rect_before_wrap();
        let list_rect =
            Rect::from_min_max(full.min, Pos2::new(full.max.x - SCROLLBAR_W, full.max.y));
        let sb_rect = Rect::from_min_max(Pos2::new(full.max.x - SCROLLBAR_W, full.min.y), full.max);
        let resp = ui.allocate_rect(list_rect, Sense::click());
        crate::a11y::hold_focus(ui, resp.id, keyboard);
        let a11y = crate::a11y::node(ui.ctx(), &resp, egui::accesskit::Role::Tree, "JSON tree");
        let sb = ui.interact(
            sb_rect,
            ui.scope_id().with("jv-scrollbar"),
            Sense::click_and_drag(),
        );

        let full_rows = ((list_rect.height() / ROW_H).floor() as u64).max(1);
        let vis_rows = full_rows + 2;
        self.view.visible_rows = full_rows;
        let total = self.rows.row_count();
        let max_top = total.saturating_sub(full_rows);

        if resp.hovered() || sb.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                self.scroll_px(-dy, max_top);
            }
        }
        if (sb.dragged() || sb.clicked())
            && max_top > 0
            && let Some(p) = sb.interact_pointer_pos()
        {
            let thumb_h = thumb_height(sb_rect.height(), full_rows, total);
            let t = ((p.y - sb_rect.top() - thumb_h / 2.0) / (sb_rect.height() - thumb_h).max(1.0))
                .clamp(0.0, 1.0);
            self.view.top_row = (f64::from(t) * max_top as f64).round() as u64;
            self.view.frac = 0.0;
        }
        if keyboard {
            self.handle_keys(ui, full_rows, editing, &mut actions);
        }
        if self.view.top_row > max_top {
            self.view.top_row = max_top;
            self.view.frac = 0.0;
        }

        let rows = self.visible(self.view.top_row, vis_rows);
        let mut a11y_ui = a11y.then(|| crate::a11y::children(ui, &resp));
        let mut active = None;
        let painter = ui.painter_at(list_rect);
        let font = FontId::monospace(13.0);
        let hover_pos = resp.hover_pos();
        let row_at = |pos: Pos2| -> Option<usize> {
            let i = ((pos.y - list_rect.top() + self.view.frac) / ROW_H).floor();
            (i >= 0.0).then_some(i as usize)
        };
        for (i, row) in rows.iter().enumerate() {
            let y = list_rect.top() + i as f32 * ROW_H - self.view.frac;
            let r = Rect::from_min_size(
                Pos2::new(list_rect.left(), y),
                Vec2::new(list_rect.width(), ROW_H),
            );
            if self.view.selected.as_ref() == Some(&row.path) {
                painter.rect_filled(r, CornerRadius::ZERO, pal.selected);
            } else if hover_pos.is_some_and(|p| r.contains(p)) {
                painter.rect_filled(r, CornerRadius::ZERO, pal.hover);
            }
            let x = indent_x(list_rect.left(), row.path.len());
            if row.info.kind.is_container() {
                triangle(
                    &painter,
                    Pos2::new(x + 6.0, y + ROW_H / 2.0),
                    row.expanded,
                    pal.dim,
                );
            }
            let job = row_job(self, row, pal, &font);
            if let Some(aui) = a11y_ui.as_mut() {
                let id = resp.id.with(&row.path);
                let selected = self.view.selected.as_ref() == Some(&row.path);
                if selected {
                    active = Some(id);
                }
                let label = job.text.clone();
                crate::a11y::item(aui, id, r.intersect(list_rect), |n| {
                    n.set_role(egui::accesskit::Role::TreeItem);
                    n.set_label(label);
                    n.set_level(row.path.len());
                    n.set_selected(selected);
                    if row.info.kind.is_container() {
                        n.set_expanded(row.expanded);
                    }
                });
            }
            let galley = painter.layout_job(job);
            // Clip per row — a pile of stacked combining marks (Zalgo) must not bleed into
            // neighboring rows.
            crate::ui_map::note(ui.ctx(), "row", r.intersect(list_rect), || {
                galley.text().to_owned()
            });
            painter.with_clip_rect(r.intersect(list_rect)).galley(
                Pos2::new(x + 16.0, y + (ROW_H - galley.size().y) / 2.0),
                galley,
                pal.text,
            );
        }
        if a11y {
            crate::a11y::set_active(ui.ctx(), resp.id, active);
        }
        if rows.is_empty() {
            let msg = if self.indexing() {
                "Indexing…"
            } else {
                "No value to display"
            };
            painter.text(
                list_rect.center(),
                Align2::CENTER_CENTER,
                msg,
                FontId::proportional(14.0),
                pal.dim,
            );
        }

        // Clicks: triangle → expand/collapse, row → select, double click → expand/collapse.
        let clicked_row = if resp.clicked() || resp.double_clicked() || resp.secondary_clicked() {
            resp.interact_pointer_pos().and_then(|p| {
                row_at(p)
                    .and_then(|i| rows.get(i))
                    .map(|row| (p, row.clone()))
            })
        } else {
            None
        };
        if let Some((p, row)) = clicked_row {
            let x = indent_x(list_rect.left(), row.path.len());
            let on_triangle = row.info.kind.is_container() && p.x >= x - 2.0 && p.x <= x + 14.0;
            self.view.selected = Some(row.path.clone());
            if resp.double_clicked() && editing && !row.info.kind.is_container() {
                actions.push(TreeAction::Edit(row.path.clone()));
            } else if (resp.clicked() && on_triangle) || resp.double_clicked() {
                self.toggle(&row.path);
            }
        }
        resp.context_menu(|ui| {
            let Some(path) = self.view.selected.clone() else {
                ui.close();
                return;
            };
            if ui.button("Copy JSON Path").clicked() {
                actions.push(TreeAction::CopyPath(path.clone()));
                ui.close();
            }
            if ui.button("Copy value").clicked() {
                actions.push(TreeAction::CopyValue(path.clone()));
                ui.close();
            }
            if ui.button("Copy subtree (JSON)").clicked() {
                actions.push(TreeAction::CopySubtree(path.clone()));
                ui.close();
            }
            if ui.button("Save subtree to file…").clicked() {
                actions.push(TreeAction::SaveSubtree(path.clone()));
                ui.close();
            }
            ui.separator();
            if ui.button("Expand all below").clicked() {
                actions.push(TreeAction::ExpandAll(path.clone()));
                ui.close();
            }
            if ui.button("Collapse").clicked() {
                actions.push(TreeAction::CollapseSubtree(path.clone()));
                ui.close();
            }
            if editing {
                ui.separator();
                if ui.button("Edit (Enter / F2)").clicked() {
                    actions.push(TreeAction::Edit(path.clone()));
                    ui.close();
                }
                if ui.button("New item after (Insert)").clicked() {
                    actions.push(TreeAction::InsertAfter(path.clone()));
                    ui.close();
                }
                if ui.button("New item at the start (Shift+Insert)").clicked() {
                    actions.push(TreeAction::InsertInto(path.clone()));
                    ui.close();
                }
                if ui.button("Delete (Delete)").clicked() {
                    actions.push(TreeAction::Delete(path));
                    ui.close();
                }
            }
        });

        // Scrollbar.
        let sb_painter = ui.painter_at(sb_rect);
        sb_painter.rect_filled(sb_rect, CornerRadius::ZERO, ui.visuals().extreme_bg_color);
        if total > full_rows {
            let thumb_h = thumb_height(sb_rect.height(), full_rows, total);
            let t = self.view.top_row as f64 / max_top.max(1) as f64;
            let y = sb_rect.top() + (sb_rect.height() - thumb_h) * t as f32;
            let thumb = Rect::from_min_size(
                Pos2::new(sb_rect.left() + 2.0, y),
                Vec2::new(SCROLLBAR_W - 4.0, thumb_h),
            );
            let c = if sb.dragged() || sb.hovered() {
                pal.text
            } else {
                pal.dim
            };
            sb_painter.rect_filled(thumb, CornerRadius::same(3), c.gamma_multiply(0.6));
        }
        actions
    }
}

/// Height of the scrollbar thumb: proportional, at least 24 px, never taller than the track.
/// The track can be squeezed to nothing (a long message above the tree): no panic then.
fn thumb_height(track: f32, full_rows: u64, total: u64) -> f32 {
    let track = if track.is_finite() {
        track.max(0.0)
    } else {
        0.0
    };
    (track * full_rows as f32 / total.max(1) as f32).clamp(24.0_f32.min(track), track)
}

#[cfg(test)]
mod tests {
    use super::thumb_height;

    /// QA: after a long jq error the tree area was 0 px high and `clamp(24, 0)` panicked.
    #[test]
    fn thumb_fits_any_track() {
        assert_eq!(thumb_height(0.0, 1, 1000), 0.0);
        assert_eq!(thumb_height(10.0, 1, 1000), 10.0);
        assert_eq!(thumb_height(-5.0, 1, 1000), 0.0);
        assert_eq!(thumb_height(f32::NAN, 1, 1000), 0.0);
        assert_eq!(thumb_height(400.0, 1, 1000), 24.0);
        assert_eq!(thumb_height(400.0, 50, 100), 200.0);
        assert_eq!(thumb_height(400.0, 50, 0), 400.0);
    }
}
