//! Text view: the document pretty-printed like in a code editor (line numbers, folding, indent
//! guides, free selection), generated only for the visible lines (`jv_core::nav::lines`).
//!
//! Positions are lines of the *visible* document (folded ranges removed); the gutter shows
//! the line number of the fully expanded document. The selection of the tree view (a path) is
//! shared: moving the cursor selects the node, and a selection made elsewhere (tree, search,
//! jq) scrolls the text to it.

use crate::doc::{OpenDoc, View};
use crate::minimap::{Folds, Minimap};
use crate::tree::{Palette, TreeAction};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Key, Modifiers, Pos2, Rect, Sense, Stroke,
    StrokeKind, Ui, Vec2,
    text::{CCursor, LayoutJob, TextFormat},
};
use jv_core::edit::{EditedSource, IndexView};
use jv_core::index::Skeleton;
use jv_core::nav::Doc;
use jv_core::nav::lines::{Layout, Line, Part, Rendered, TOKEN_CAP, Tok};
use jv_core::window::Kind;
use std::collections::HashSet;
use std::sync::Arc;

type D<'a> = Doc<'a, EditedSource>;

const ROW_H: f32 = 18.0;
const FONT: f32 = 13.0;
const SCROLLBAR_W: f32 = 12.0;
const GUTTER_PAD: f32 = 10.0;
const FOLD_W: f32 = 14.0;
const BREADCRUMB_H: f32 = 22.0;
/// Larger selections are not copied at all: all or nothing, like the tree's Copy value (one
/// limit for every copy, [`crate::doc::CLIPBOARD_LIMIT`]). Rendering takes about a microsecond
/// a line on the UI thread, so the limit keeps a copy around a second at worst.
pub(crate) const COPY_LIMIT: usize = crate::doc::CLIPBOARD_LIMIT as usize;

/// A position in the visible document: line and character column of the rendered text
/// (indentation included).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPos {
    pub line: u64,
    pub col: usize,
}

#[derive(Clone, Debug)]
struct VisLine {
    /// Line number in the fully expanded document.
    full: u64,
    line: Line,
    text: Rendered,
    folded: bool,
}

/// Cache key: document version, index progress, folds, first line, layout.
type CacheKey = (u64, u64, u64, u64, Layout);

/// Edited-index key: document version, edit version, add-buffer length.
type IxKey = (u64, u64, usize);

/// The index the text view navigates.
#[derive(Clone)]
enum TextIx {
    /// No edits: the Skeleton itself.
    Plain,
    /// Edits: the logical index with the line counts brought up to date.
    Edited(Arc<Skeleton>),
    /// Edits whose line counts are not available (written in place in this session, or the
    /// file is still being indexed).
    Unavailable,
}

#[derive(Default)]
pub struct TextState {
    pub top: u64,
    pub frac: f32,
    pub cursor: TextPos,
    /// Other end of the selection (`None`: nothing selected).
    pub anchor: Option<TextPos>,
    /// Collapsed containers by path.
    folds: HashSet<Vec<u64>>,
    fold_gen: u64,
    /// Outermost folds: (full line of the fold's opening line, hidden lines after it).
    fold_map: Vec<(u64, u64)>,
    fold_key: Option<(u64, u64, Layout)>,
    /// The tree selection last synchronized with the cursor.
    synced: Option<Vec<u64>>,
    /// "Go to line" field (Ctrl+G).
    pub goto: Option<String>,
    goto_focus: bool,
    cache: Option<(CacheKey, Vec<VisLine>)>,
    drag: bool,
    /// Layout of the last frame: switching it keeps the top line and the cursor on their nodes.
    layout: Option<Layout>,
    /// Where the text was drawn last frame (tests aim the pointer with it).
    pub text_rect: Option<Rect>,
    /// Status bar text (`Ln …, Col …`), refreshed every frame the view is drawn.
    pub status: Option<String>,
    /// Line ends of the file (`LF` / `CRLF`, from its first line break; `None`: none seen).
    pub eol: Option<&'static str>,
    eol_checked: bool,
    /// Column that vertical moves aim for (kept across shorter lines, like an editor).
    goal_col: Option<usize>,
    /// Horizontal scroll in points (Shift+wheel, or following the cursor).
    hscroll: f32,
    /// Index of the edited document, computed once per edit.
    edited_ix: Option<(IxKey, TextIx)>,
    pub(crate) minimap: Minimap,
    /// The search hits' lines, for their ticks on the scrollbar.
    pub(crate) hit_marks: crate::search_marks::HitMarks<jv_core::nav::lines::LineHint>,
    /// A search hit to select once its node is shown: (offset, length) in the document.
    pub hit: Option<(u64, u64)>,
}

fn color_of(t: Tok, pal: &Palette) -> Color32 {
    match t {
        Tok::Key => pal.key,
        Tok::Str => pal.string,
        Tok::Num => pal.number,
        Tok::Lit => pal.literal,
        Tok::Punct => pal.text,
        Tok::Invalid => pal.error,
        Tok::More => pal.dim,
    }
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn char_slice(s: &str, from: usize, to: usize) -> &str {
    let start = s.char_indices().nth(from).map_or(s.len(), |(i, _)| i);
    let end = s.char_indices().nth(to).map_or(s.len(), |(i, _)| i);
    s.get(start..end.max(start)).unwrap_or("")
}

/// UTF-16 code units in the first `col` characters of `s` (an editor's `Col`, like VS Code).
fn utf16_col(s: &str, col: usize) -> usize {
    s.chars().take(col).map(char::len_utf16).sum()
}

/// The character column at UTF-16 column `u` of `s` (inside a surrogate pair: after it).
fn char_col(s: &str, u: usize) -> usize {
    let mut acc = 0;
    for (i, c) in s.chars().enumerate() {
        if acc >= u {
            return i;
        }
        acc += c.len_utf16();
    }
    chars(s)
}

/// The colored text of a line, indentation included (one galley character per column).
fn line_job(v: &VisLine, font: &FontId, pal: &Palette, brackets: &[Color32; 3]) -> LayoutJob {
    let mut job = LayoutJob::default();
    let fmt = |color| TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    job.append(&"  ".repeat(v.text.depth), 0.0, fmt(pal.text));
    // Bracket pair colors by nesting level (like an editor): a closing line's bracket
    // belongs to the level of its line.
    let mut level = v.text.depth + usize::from(v.line.part == Part::Close);
    for (t, s) in &v.text.spans {
        if *t != Tok::Punct {
            job.append(s, 0.0, fmt(color_of(*t, pal)));
            continue;
        }
        let mut run = String::new();
        for c in s.chars() {
            let lv = match c {
                '{' | '[' => {
                    level += 1;
                    Some(level - 1)
                }
                '}' | ']' => {
                    level = level.saturating_sub(1);
                    Some(level)
                }
                _ => None,
            };
            match lv {
                Some(lv) => {
                    if !run.is_empty() {
                        job.append(&std::mem::take(&mut run), 0.0, fmt(pal.text));
                    }
                    let mut b = [0u8; 4];
                    job.append(
                        c.encode_utf8(&mut b),
                        0.0,
                        fmt(brackets.get(lv % 3).copied().unwrap_or(pal.text)),
                    );
                }
                None => run.push(c),
            }
        }
        if !run.is_empty() {
            job.append(&run, 0.0, fmt(pal.text));
        }
    }
    job
}

/// Laid-out visible lines: column ↔ x from the galley, so wide glyphs (emoji, CJK from a
/// fallback font) do not shift the cursor and the selection off the text.
struct Galleys {
    rows: Vec<Arc<egui::Galley>>,
    /// Width of a regular monospace cell (past the end of a line, or off screen).
    cw: f32,
}

impl Galleys {
    fn new(ui: &Ui, vis: &[VisLine], font: &FontId, pal: &Palette, cw: f32) -> Self {
        let brackets = bracket_colors(ui.visuals().dark_mode);
        let rows = vis
            .iter()
            .map(|v| ui.painter().layout_job(line_job(v, font, pal, &brackets)))
            .collect();
        Self { rows, cw }
    }

    /// x of column `col` on row `i` (relative to the start of the text).
    fn x(&self, i: usize, col: usize) -> f32 {
        let Some(g) = self.rows.get(i) else {
            return col as f32 * self.cw;
        };
        let n = g.job.text.chars().count();
        let end = g.pos_from_cursor(CCursor::new(n.min(col))).min.x;
        end + col.saturating_sub(n) as f32 * self.cw
    }

    /// Column nearest to x on row `i`.
    fn col(&self, i: usize, x: f32) -> usize {
        match self.rows.get(i) {
            Some(g) => g.cursor_from_pos(Vec2::new(x, g.size().y / 2.0)).index.0,
            None => (x / self.cw).round().max(0.0) as usize,
        }
    }

    fn widest(&self) -> f32 {
        self.rows.iter().map(|g| g.size().x).fold(0.0, f32::max)
    }
}

/// Bracket pair colors (VS Code's defaults).
fn bracket_colors(dark: bool) -> [Color32; 3] {
    if dark {
        [
            Color32::from_rgb(0xff, 0xd7, 0x00),
            Color32::from_rgb(0xda, 0x70, 0xd6),
            Color32::from_rgb(0x17, 0x9f, 0xff),
        ]
    } else {
        [
            Color32::from_rgb(0x04, 0x31, 0xfa),
            Color32::from_rgb(0x31, 0x93, 0x31),
            Color32::from_rgb(0x7b, 0x38, 0x14),
        ]
    }
}

/// `Go to line` input: `1234`, `1,234` or `1234:5` (line, optional UTF-16 column; 1-based).
fn parse_goto(s: &str) -> Option<(u64, usize)> {
    let (line, col) = match s.split_once(':') {
        Some((l, c)) => (l, Some(c)),
        None => (s, None),
    };
    let num = |t: &str| t.trim().replace([' ', '_', ','], "").parse::<u64>().ok();
    let line = num(line)?;
    let col = match col {
        Some(c) => usize::try_from(num(c)?).ok()?,
        None => 1,
    };
    Some((line, col))
}

fn closer(kind: Kind) -> &'static str {
    if kind == Kind::Object { "}" } else { "]" }
}

/// A context-menu label with the command's shortcut from the action table: "Copy (Ctrl+C)".
fn menu_label(name: &str, cmd: crate::actions::Cmd) -> String {
    match crate::actions::shortcut(cmd) {
        Some(k) => format!("{name} ({k})"),
        None => name.to_owned(),
    }
}

impl TextState {
    /// Opens the "Go to line" field (Ctrl+G, or the command palette).
    pub fn open_goto(&mut self) {
        self.goto = Some(String::new());
        self.goto_focus = true;
    }

    /// Rebuilds the fold map if the document, the layout or the folds changed.
    fn refresh_folds(&mut self, doc: &D<'_>, version: u64, l: Layout) {
        let key = (version, self.fold_gen, l);
        if self.fold_key == Some(key) {
            return;
        }
        self.fold_key = Some(key);
        let mut spans: Vec<(u64, u64)> = self
            .folds
            .iter()
            .filter_map(|p| {
                let a = doc.text_line_of(p, false, l)?;
                let b = doc.text_line_of(p, true, l)?;
                (b > a).then_some((a, b - a))
            })
            .collect();
        spans.sort_unstable();
        self.fold_map.clear();
        let mut end = 0u64;
        for (a, h) in spans {
            if !self.fold_map.is_empty() && a <= end {
                continue; // inside an earlier fold
            }
            self.fold_map.push((a, h));
            end = a + h;
        }
    }

    fn hidden(&self) -> u64 {
        self.fold_map.iter().map(|f| f.1).sum()
    }

    /// Visible line → full line.
    fn full_of(&self, v: u64) -> u64 {
        let mut acc = 0u64;
        for &(s, h) in &self.fold_map {
            if s - acc < v {
                acc += h;
            } else {
                break;
            }
        }
        v + acc
    }

    /// Full line → visible line (a hidden line maps to its fold's line).
    fn vis_of(&self, f: u64) -> u64 {
        let mut acc = 0u64;
        for &(s, h) in &self.fold_map {
            if f <= s {
                break;
            }
            if f <= s + h {
                return s - acc;
            }
            acc += h;
        }
        f - acc
    }

    fn toggle_fold(&mut self, path: &[u64]) {
        if !self.folds.remove(path) {
            self.folds.insert(path.to_vec());
        }
        self.fold_gen += 1;
        self.fold_key = None;
        self.cache = None;
    }

    /// Opens every fold that hides `path` (its folded ancestors); `true` if one was opened.
    fn unfold_to(&mut self, doc: &D<'_>, version: u64, path: &[u64], l: Layout) -> bool {
        let n = self.folds.len();
        self.folds
            .retain(|f| !(f.len() < path.len() && path.starts_with(f)));
        if self.folds.len() == n {
            return false;
        }
        self.fold_gen += 1;
        self.fold_key = None;
        self.cache = None;
        self.refresh_folds(doc, version, l);
        true
    }

    /// An edit inserted / removed children (`RowSplice`): folds below them follow their node, folds
    /// inside removed or replaced nodes go.
    pub fn apply_splice(&mut self, r: &jv_core::edit::map::RowSplice) {
        let d = r.parent.len();
        let n = self.folds.len();
        let folds: HashSet<Vec<u64>> = std::mem::take(&mut self.folds)
            .into_iter()
            .filter_map(|mut p| {
                if r.collapse
                    .as_ref()
                    .is_some_and(|c| p.starts_with(c) && p.len() > c.len())
                {
                    return None;
                }
                if p.len() <= d || !p.starts_with(&r.parent) {
                    return Some(p);
                }
                let o = p.get_mut(d)?;
                if *o >= r.at && *o < r.at + r.removed {
                    return None;
                }
                if *o >= r.at + r.removed {
                    *o = *o - r.removed + r.inserted;
                }
                Some(p)
            })
            .collect();
        let changed = folds.len() != n || folds != self.folds;
        self.folds = folds;
        if changed || n > 0 {
            self.fold_gen += 1;
            self.fold_key = None;
        }
        self.cache = None;
    }

    pub fn unfold_all(&mut self) {
        self.folds.clear();
        self.fold_gen += 1;
        self.fold_key = None;
        self.cache = None;
    }

    /// `n` visible lines from visible line `top`.
    fn lines(
        &mut self,
        doc: &D<'_>,
        key: (u64, u64),
        top: u64,
        n: usize,
        l: Layout,
    ) -> Vec<VisLine> {
        let ck = (key.0, key.1, self.fold_gen, top, l);
        if let Some((k, v)) = &self.cache
            && *k == ck
            && v.len() >= n
        {
            return v.clone();
        }
        let mut out = Vec::with_capacity(n);
        let mut full = self.full_of(top);
        'outer: while out.len() < n {
            for line in doc.text_lines(full, l) {
                let folded = line.part == Part::Open && self.folds.contains(&line.path);
                let mut text = doc.render_line(&line, TOKEN_CAP);
                if folded {
                    text.spans.push((Tok::More, " … ".into()));
                    text.spans.push((Tok::Punct, closer(line.info.kind).into()));
                    if !line.last {
                        text.spans.push((Tok::Punct, ",".into()));
                    }
                }
                let path = line.path.clone();
                out.push(VisLine {
                    full,
                    line,
                    text,
                    folded,
                });
                if out.len() >= n {
                    break 'outer;
                }
                if folded {
                    match doc.text_line_of(&path, true, l) {
                        Some(c) => {
                            full = c + 1;
                            continue 'outer;
                        }
                        None => break 'outer,
                    }
                }
                full += 1;
            }
            break;
        }
        self.cache = Some((ck, out.clone()));
        out
    }

    /// Scrolls so that visible line `v` is on screen (a third from the top if it was away).
    fn reveal(&mut self, v: u64, rows: u64) {
        if v < self.top || v >= self.top + rows.saturating_sub(1) {
            self.top = v.saturating_sub(rows / 3);
            self.frac = 0.0;
        }
    }

    /// Keeps the cursor's line on screen, scrolling as little as possible.
    fn reveal_line(&mut self, v: u64, rows: u64) {
        if v < self.top {
            self.top = v;
            self.frac = 0.0;
        } else if v + 1 >= self.top + rows {
            self.top = (v + 2).saturating_sub(rows);
            self.frac = 0.0;
        }
    }

    /// Moves the cursor (keeping the selection anchor with `extend`).
    fn move_to(&mut self, p: TextPos, extend: bool) {
        if extend {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = p;
    }

    fn selection(&self) -> Option<(TextPos, TextPos)> {
        let a = self.anchor?;
        (a != self.cursor).then(|| {
            if a < self.cursor {
                (a, self.cursor)
            } else {
                (self.cursor, a)
            }
        })
    }

    /// The line at visible line `v` (from the visible lines if there, else generated).
    fn line_at(&self, doc: &D<'_>, vis: &[VisLine], v: u64, l: Layout) -> Option<(Line, String)> {
        if let Some(x) = v
            .checked_sub(self.top)
            .and_then(|i| vis.get(usize::try_from(i).ok()?))
        {
            return Some((x.line.clone(), x.text.text()));
        }
        let line = doc.text_lines(self.full_of(v), l).next()?;
        let text = doc.render_line(&line, TOKEN_CAP).text();
        Some((line, text))
    }

    /// The selected text as shown, folded parts expanded; `Err(at least this many bytes)` when
    /// larger than [`COPY_LIMIT`].
    fn copy(&self, doc: &D<'_>, l: Layout) -> Option<Result<String, u64>> {
        let (a, b) = self.selection()?;
        let fa = self.full_of(a.line);
        let mut fb = self.full_of(b.line);
        let mut b_col = b.col;
        // A selection ending on a folded line takes the whole container.
        if let Some(x) = doc.text_lines(fb, l).next()
            && x.part == Part::Open
            && self.folds.contains(&x.path)
            && let Some(c) = doc.text_line_of(&x.path, true, l)
        {
            fb = c;
            b_col = usize::MAX;
        }
        // The source bytes under the selection, before any rendering: a select-all on a big file
        // is refused at once (the rendered text differs only by whitespace).
        if let (Some(x), Some(y)) = (doc.text_lines(fa, l).next(), doc.text_lines(fb, l).next()) {
            let raw = line_span(doc, &y).1.saturating_sub(line_span(doc, &x).0);
            if raw > COPY_LIMIT as u64 {
                return Some(Err(raw));
            }
        }
        let mut out = String::new();
        for (full, line) in (fa..).zip(doc.text_lines(fa, l)) {
            let text = copy_line(doc, &line, COPY_LIMIT.saturating_sub(out.len()) + 1);
            let n = chars(&text);
            let from = if full == fa { a.col.min(n) } else { 0 };
            let to = if full == fb { b_col.min(n) } else { n };
            out.push_str(char_slice(&text, from, to));
            if out.len() > COPY_LIMIT {
                return Some(Err(out.len() as u64));
            }
            if full >= fb {
                return Some(Ok(out));
            }
            out.push('\n');
        }
        Some(Ok(out))
    }
}

/// The columns of a search hit at `off` (`len` bytes) on `line`. Keys and scalars show their
/// source bytes as they are, so the column counts the characters before the hit; a short
/// container on one line is respaced, so there the hit's text is looked up after the key.
fn hit_cols(doc: &D<'_>, line: &Line, off: u64, len: u64) -> Option<(usize, usize)> {
    if line.part == Part::Close {
        return None;
    }
    let r = doc.render_line(line, TOKEN_CAP);
    let text = r.text();
    let indent = 2 * r.depth;
    let key_chars = r
        .spans
        .first()
        .filter(|(t, _)| *t == Tok::Key)
        .map_or(0, |(_, t)| chars(t));
    let info = &line.info;
    let (tok_src, tok_col) = match info.key {
        Some(k) if off < info.value => (k, indent),
        Some(_) => (info.value, indent + key_chars + 2),
        None => (info.value, indent),
    };
    let lossy = |a: u64, b: u64| String::from_utf8_lossy(&doc.src.read_range(a, b)).into_owned();
    let m = chars(&lossy(off, off.saturating_add(len)));
    let total = chars(&text);
    let start = if line.part == Part::Leaf && info.kind.is_container() {
        let needle = lossy(off, off.saturating_add(len));
        let from = text
            .char_indices()
            .nth(tok_col)
            .map_or(text.len(), |(i, _)| i);
        let at = text.get(from..)?.find(&needle)? + from;
        chars(text.get(..at)?)
    } else {
        // Past the shown part of a long token: nothing to select.
        if off < tok_src || off - tok_src > TOKEN_CAP as u64 {
            return None;
        }
        tok_col + chars(&lossy(tok_src, off))
    };
    (start < total).then(|| (start, (start + m).min(total)))
}

/// The source bytes a line shows.
fn line_span(doc: &D<'_>, line: &Line) -> (u64, u64) {
    let i = &line.info;
    match line.part {
        Part::Open => (i.start, i.value + 1),
        Part::Close => {
            let end = doc.value_end(i);
            (end.saturating_sub(1), end)
        }
        Part::Leaf => (i.start, doc.value_end(i)),
    }
}

/// A line's text for copying: tokens in full, up to `budget` bytes each. Rendered short first:
/// a token's text is read through a window as long as the cap, and an unbounded cap read up to
/// the rest of the file for every string (pread), which froze the app on a large Ctrl+A, Ctrl+C.
fn copy_line(doc: &D<'_>, line: &Line, budget: usize) -> String {
    let r = doc.render_line(line, TOKEN_CAP);
    if r.spans.iter().any(|(t, _)| *t == Tok::More) {
        doc.render_line(line, budget.max(TOKEN_CAP)).text()
    } else {
        r.text()
    }
}

/// Everything the text view needs from the open document, borrowed field by field.
struct Ctx<'a, 'b> {
    st: &'a mut TextState,
    view: &'a mut View,
    doc: &'a D<'b>,
    key: (u64, u64),
    l: Layout,
    file: &'a std::path::Path,
    /// Editor mode: Enter / F2 edits the cursor's node, Insert adds one, Delete removes a
    /// node whose lines are selected whole.
    editing: bool,
    hits: crate::search_marks::Hits<'a>,
}

impl Ctx<'_, '_> {
    fn total(&self) -> u64 {
        self.doc
            .text_line_estimate(self.l)
            .saturating_sub(self.st.hidden())
            .max(1)
    }

    /// The cursor's line selects its node in the shared (tree) selection.
    fn sync_selection(&mut self, vis: &[VisLine]) {
        if let Some((line, _)) = self.st.line_at(self.doc, vis, self.st.cursor.line, self.l) {
            self.view.selected = Some(line.path.clone());
            self.st.synced = Some(line.path);
        }
    }

    fn jump_to_path(&mut self, path: &[u64], rows: u64, center: bool) {
        self.st.unfold_to(self.doc, self.key.0, path, self.l);
        if let Some(f) = self.doc.text_line_of(path, false, self.l) {
            let v = self.st.vis_of(f);
            self.st.move_to(TextPos { line: v, col: 0 }, false);
            if center {
                self.st.reveal(v, rows);
            } else {
                self.st.top = v;
                self.st.frac = 0.0;
            }
            self.view.selected = Some(path.to_vec());
            self.st.synced = Some(path.to_vec());
        }
    }

    /// The node an edit applies to: the cursor line's node, or the node selected inside it (a
    /// member of a container shown on one line, picked by a search hit or in the tree).
    fn edit_target(&self, vis: &[VisLine]) -> Option<Vec<u64>> {
        let (line, _) = self
            .st
            .line_at(self.doc, vis, self.st.cursor.line, self.l)?;
        match &self.view.selected {
            Some(p) if p.starts_with(&line.path) => Some(p.clone()),
            _ => Some(line.path),
        }
    }

    /// The node whose lines the selection covers exactly (from its indentation or the start of
    /// its first line to the end of its last line, or the start of the next one).
    fn whole_node_selected(&self, vis: &[VisLine]) -> Option<Vec<u64>> {
        let (a, b) = self.st.selection()?;
        let (first, _) = self.st.line_at(self.doc, vis, a.line, self.l)?;
        if first.part == Part::Close || a.col > 2 * first.depth() {
            return None;
        }
        let last = match first.part {
            Part::Leaf => a.line,
            _ => self
                .st
                .vis_of(self.doc.text_line_of(&first.path, true, self.l)?),
        };
        let to_end = b.line == last && b.col >= self.line_len(vis, last);
        let to_next = b.line == last + 1 && b.col == 0;
        (to_end || to_next).then_some(first.path)
    }

    /// The visible line of the bracket matching the one on the cursor's line.
    fn matching_bracket(&self, vis: &[VisLine]) -> Option<u64> {
        let i = self.st.cursor.line.checked_sub(self.st.top)?;
        let v = vis.get(usize::try_from(i).ok()?)?;
        let close = match v.line.part {
            Part::Open if !v.folded => true,
            Part::Close => false,
            _ => return None,
        };
        let f = self.doc.text_line_of(&v.line.path, close, self.l)?;
        Some(self.st.vis_of(f))
    }

    fn line_len(&self, vis: &[VisLine], v: u64) -> usize {
        self.st
            .line_at(self.doc, vis, v, self.l)
            .map_or(0, |(_, t)| chars(&t))
    }

    /// Keys; `true` if the cursor moved.
    fn keys(&mut self, ui: &Ui, vis: &[VisLine], rows: u64, actions: &mut Vec<TreeAction>) -> bool {
        let shift = ui.input(|i| i.modifiers.shift);
        let m = if shift {
            Modifiers::SHIFT
        } else {
            Modifiers::NONE
        };
        let cm = Modifiers::COMMAND | m;
        // Word moves: Ctrl+arrows, Option+arrows on macOS (checked before the plain arrows).
        let wm = if cfg!(target_os = "macos") {
            Modifiers::ALT | m
        } else {
            Modifiers::CTRL | m
        };
        let (word_left, word_right, esc) = ui.input_mut(|i| {
            (
                i.consume_key(wm, Key::ArrowLeft),
                i.consume_key(wm, Key::ArrowRight),
                // Esc clears a selection; without one it is left to the rest of the app.
                self.st.selection().is_some() && i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if esc {
            self.st.anchor = None;
            return true;
        }
        let (down, up, pgdn, pgup, home, end, left, right, doc_home, doc_end) = ui.input_mut(|i| {
            (
                i.consume_key(m, Key::ArrowDown),
                i.consume_key(m, Key::ArrowUp),
                i.consume_key(m, Key::PageDown),
                i.consume_key(m, Key::PageUp),
                i.consume_key(m, Key::Home),
                i.consume_key(m, Key::End),
                i.consume_key(m, Key::ArrowLeft),
                i.consume_key(m, Key::ArrowRight),
                i.consume_key(cm, Key::Home),
                i.consume_key(cm, Key::End),
            )
        });
        let (copy, select_all, goto, fold, unfold) = ui.input_mut(|i| {
            (
                crate::tree::take_copy(i),
                i.consume_key(Modifiers::COMMAND, Key::A),
                i.consume_key(Modifiers::COMMAND, Key::G),
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenBracket),
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::CloseBracket),
            )
        });
        if self.editing {
            let (edit, ins_after, ins_into, del) = ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::F2),
                    i.consume_key(Modifiers::NONE, Key::Insert),
                    i.consume_key(Modifiers::SHIFT, Key::Insert),
                    i.consume_key(Modifiers::NONE, Key::Delete),
                )
            });
            if let Some(path) = self.edit_target(vis) {
                if edit {
                    actions.push(TreeAction::Edit(path));
                } else if ins_after {
                    actions.push(TreeAction::InsertAfter(path));
                } else if ins_into {
                    actions.push(TreeAction::InsertInto(path));
                }
            }
            if del {
                // Without a selection the cursor's node goes (as the selected row in the tree);
                // a selection must cover a node's lines whole.
                let target = if self.st.selection().is_some() {
                    self.whole_node_selected(vis)
                } else {
                    self.edit_target(vis)
                };
                actions.push(match target {
                    Some(path) => TreeAction::Delete(path),
                    None => TreeAction::Notice(
                        "Not deleted: select whole lines of a value, or no selection for the cursor's value"
                            .into(),
                    ),
                });
            }
        }
        if copy {
            if self.st.selection().is_some() {
                actions.push(TreeAction::CopyText);
            } else if let Some(p) = self.view.selected.clone().or_else(|| {
                // Right after opening nothing is selected yet: the cursor's node.
                self.st
                    .line_at(self.doc, vis, self.st.cursor.line, self.l)
                    .map(|(x, _)| x.path)
            }) {
                actions.push(TreeAction::CopyValue(p));
            }
        }
        if goto {
            self.st.open_goto();
        }
        let total = self.total();
        let last = total.saturating_sub(1);
        let c = self.st.cursor;
        if fold || unfold {
            let Some((x, _)) = self.st.line_at(self.doc, vis, c.line, self.l) else {
                return false;
            };
            // The container on the cursor's line, or the one around it; folding a folded line
            // folds its parent (repeated Ctrl+Shift+[ climbs, like in an editor).
            let parent = |p: &[u64]| {
                p.split_last()
                    .map(|(_, p)| p.to_vec())
                    .filter(|p| !p.is_empty())
            };
            let path = match x.part {
                Part::Open if fold && self.st.folds.contains(&x.path) => parent(&x.path),
                Part::Open => Some(x.path),
                _ => parent(&x.path),
            };
            if let Some(p) = path
                && self.st.folds.contains(&p) != fold
            {
                self.st.toggle_fold(&p);
                self.st.refresh_folds(self.doc, self.key.0, self.l);
                self.jump_to_path(&p, rows, true);
                return true;
            }
            return false;
        }
        if select_all {
            self.st.anchor = Some(TextPos::default());
            self.st.cursor = TextPos {
                line: last,
                col: self.line_len(vis, last),
            };
            return true;
        }
        // Like VS Code: with a selection, Up starts from its start and Down from its end
        // (Ctrl+A then Up goes to the top).
        let c = match self.st.selection() {
            Some((a, b)) if !shift && (up || pgup || down || pgdn) => {
                self.st.goal_col = None;
                if up || pgup { a } else { b }
            }
            _ => c,
        };
        let at = |line: u64, col: usize| TextPos { line, col };
        let vertical = |line: u64, this: &mut Self| {
            let goal = *this.st.goal_col.get_or_insert(c.col);
            at(line, goal.min(this.line_len(vis, line)))
        };
        let target = if down {
            Some(vertical((c.line + 1).min(last), self))
        } else if up {
            Some(vertical(c.line.saturating_sub(1), self))
        } else if pgdn {
            Some(vertical((c.line + rows).min(last), self))
        } else if pgup {
            Some(vertical(c.line.saturating_sub(rows), self))
        } else if doc_home {
            Some(TextPos::default())
        } else if doc_end {
            Some(at(last, self.line_len(vis, last)))
        } else if word_left || word_right {
            let t: Vec<char> = self
                .st
                .line_at(self.doc, vis, c.line, self.l)
                .map_or_else(Vec::new, |(_, t)| t.chars().collect());
            Some(if word_left {
                match word_left_of(&t, c.col.min(t.len())) {
                    Some(col) => at(c.line, col),
                    None if c.line > 0 => at(c.line - 1, self.line_len(vis, c.line - 1)),
                    None => c,
                }
            } else {
                match word_right_of(&t, c.col) {
                    Some(col) => at(c.line, col),
                    None if c.line < last => at(c.line + 1, 0),
                    None => c,
                }
            })
        } else if !shift
            && (left || right)
            && let Some((a, b)) = self.st.selection()
        {
            // An arrow without Shift collapses the selection to its edge, as in editors.
            Some(if left { a } else { b })
        } else if home {
            // First to the indentation, then to column 0.
            let indent = self
                .st
                .line_at(self.doc, vis, c.line, self.l)
                .map_or(0, |(x, _)| 2 * x.depth());
            Some(at(c.line, if c.col == indent { 0 } else { indent }))
        } else if end {
            Some(at(c.line, self.line_len(vis, c.line)))
        } else if left {
            Some(if c.col > 0 {
                at(c.line, c.col - 1)
            } else if c.line > 0 {
                at(c.line - 1, self.line_len(vis, c.line - 1))
            } else {
                c
            })
        } else if right {
            Some(if c.col < self.line_len(vis, c.line) {
                at(c.line, c.col + 1)
            } else if c.line < last {
                at(c.line + 1, 0)
            } else {
                c
            })
        } else {
            None
        };
        let Some(t) = target else { return false };
        if !(down || up || pgdn || pgup) {
            self.st.goal_col = None;
        }
        self.st.move_to(t, shift);
        self.st.reveal_line(t.line, rows);
        true
    }

    /// VS Code-like breadcrumb: the file's folders (a click opens the file dialog there), the
    /// file, then the containers around the cursor (a click jumps to them).
    fn breadcrumb(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        pal: &Palette,
        rows: u64,
        vis: &[VisLine],
        actions: &mut Vec<TreeAction>,
    ) {
        enum Go {
            Dir(std::path::PathBuf),
            Node(Vec<u64>),
        }
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, ui.visuals().faint_bg_color);
        // (icon, label, target)
        let mut segs: Vec<(&str, String, Go)> = Vec::new();
        let mut dir = std::path::PathBuf::new();
        let parent = self.file.parent().map(std::path::Path::to_path_buf);
        for c in parent.iter().flat_map(|p| p.components()) {
            dir.push(c);
            let label = match c {
                std::path::Component::RootDir => continue,
                c => c.as_os_str().to_string_lossy().into_owned(),
            };
            segs.push(("", label, Go::Dir(dir.clone())));
        }
        let folders = segs.len();
        let name = self
            .file
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        segs.push(("{}", name, Go::Node(vec![0])));
        // The cursor's node, and the containers around it.
        if let Some((line, _)) = self.st.line_at(self.doc, vis, self.st.cursor.line, self.l) {
            let own = matches!(line.info.kind, Kind::Object | Kind::Array);
            let n = line.path.len() - usize::from(!own);
            let path = line.path.get(..n).unwrap_or_default();
            for (d, info) in self
                .doc
                .resolve(path)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                let label = match info.key {
                    Some(k) => {
                        let w = jv_core::bytes::ByteSource::window(self.doc.src, k, 256);
                        let (s, cut) = jv_core::text::decode_string(w.bytes(), k, 120);
                        if cut { format!("{s}…") } else { s }
                    }
                    // A single top-level value is the file itself; NDJSON records are `#n`.
                    None if d == 0 && self.doc.ix.root_children() == 1 => continue,
                    None if d == 0 => format!("#{}", info.ordinal + 1),
                    None => info.ordinal.to_string(),
                };
                let icon = match info.kind {
                    Kind::Object => "{}",
                    Kind::Array => "[]",
                    _ => "",
                };
                segs.push((
                    icon,
                    label,
                    Go::Node(path.get(..=d).unwrap_or_default().to_vec()),
                ));
            }
        }
        let font = FontId::proportional(12.5);
        let sep = painter.layout_no_wrap(" › ".into(), font.clone(), pal.dim);
        let galleys: Vec<_> = segs
            .iter()
            .enumerate()
            .map(|(i, (icon, label, _))| {
                let color = if i < folders { pal.dim } else { pal.text };
                let mut job = LayoutJob::default();
                if !icon.is_empty() {
                    job.append(
                        icon,
                        0.0,
                        TextFormat::simple(FontId::monospace(11.0), pal.number),
                    );
                    job.append(" ", 0.0, TextFormat::simple(font.clone(), color));
                }
                job.append(label, 0.0, TextFormat::simple(font.clone(), color));
                painter.layout_job(job)
            })
            .collect();
        // Too long: drop folders from the left (shown as `…`).
        let width = |from: usize| -> f32 {
            galleys
                .get(from..)
                .unwrap_or_default()
                .iter()
                .map(|g| g.size().x + sep.size().x)
                .sum()
        };
        let mut first = 0;
        while first < folders && width(first) > rect.width() - 40.0 {
            first += 1;
        }
        let mut x = rect.left() + 8.0;
        let y = rect.center().y;
        if first > 0 {
            let g = painter.layout_no_wrap("… › ".into(), font.clone(), pal.dim);
            let w = g.size().x;
            painter.galley(Pos2::new(x, y - g.size().y / 2.0), g, pal.dim);
            x += w;
        }
        // For a screen reader: a navigation landmark holding one link per segment, the last
        // one (the cursor's node) marked as the current location.
        let nav = ui.interact(rect, ui.scope_id().with("jv-crumbs"), Sense::hover());
        let a11y = crate::a11y::node(
            ui.ctx(),
            &nav,
            egui::accesskit::Role::Navigation,
            "Breadcrumb",
        );
        let crumbs = crate::a11y::children(ui, &nav);
        let last = segs.len().saturating_sub(1);
        let mut go = None;
        // Segments not drawn (folders dropped on the left, what runs past the right edge) are
        // still links for a screen reader, at that edge. Their rect is negative, so egui's hit
        // test never gives them a real click (even a zero-size one catches clicks nearby).
        let mut overflow = false;
        for (i, g) in galleys.into_iter().enumerate() {
            let shown = i >= first && !overflow;
            if !shown && !a11y {
                continue;
            }
            if shown && i > first {
                painter.galley(Pos2::new(x, y - sep.size().y / 2.0), sep.clone(), pal.dim);
                x += sep.size().x;
            }
            let edge = Pos2::new(
                if i < first { rect.left() } else { rect.right() },
                rect.top(),
            );
            let r = if shown {
                Rect::from_min_size(
                    Pos2::new(x - 2.0, rect.top() + 2.0),
                    Vec2::new(g.size().x + 4.0, rect.height() - 4.0),
                )
            } else {
                Rect::from_min_max(edge + Vec2::splat(1.0), edge)
            };
            let resp = crumbs.interact(r, ui.scope_id().with(("jv-crumb", i)), Sense::click());
            if a11y && let Some((_, label, target)) = segs.get(i) {
                ui.ctx().accesskit_node_builder(resp.id, |n| {
                    n.set_role(egui::accesskit::Role::Link);
                    match target {
                        Go::Dir(d) => {
                            n.set_label(format!("Folder {label}"));
                            n.set_description(format!("Open a file from {}", d.display()));
                        }
                        Go::Node(_) => n.set_label(label.as_str()),
                    }
                    n.add_action(egui::accesskit::Action::Click);
                    if i == last {
                        n.set_aria_current(egui::accesskit::AriaCurrent::Location);
                    }
                    if !shown {
                        n.set_bounds(crate::a11y::rect(Rect::from_min_size(edge, Vec2::ZERO)));
                    }
                });
            }
            if resp.clicked() {
                go = Some(i);
            }
            if !shown {
                continue;
            }
            if resp.hovered() {
                painter.rect_filled(r, CornerRadius::same(3), pal.hover);
            }
            let w = g.size().x;
            painter.galley(Pos2::new(x, y - g.size().y / 2.0), g, pal.text);
            if let Some(Go::Dir(d)) = segs.get(i).map(|s| &s.2) {
                resp.on_hover_text(format!("Open a file from {}", d.display()));
            }
            x += w;
            overflow = x > rect.right();
        }
        match go.map(|i| segs.swap_remove(i).2) {
            Some(Go::Dir(d)) => actions.push(TreeAction::OpenIn(d)),
            Some(Go::Node(p)) => self.jump_to_path(&p, rows, true),
            None => {}
        }
    }

    /// Status bar text of the text view: `Ln 16, Col 33` (and the selection's size). Columns
    /// and sizes count UTF-16 code units, like VS Code (an emoji is 2).
    fn status(&self, vis: &[VisLine]) -> String {
        let c = self.st.cursor;
        let text = self
            .st
            .line_at(self.doc, vis, c.line, self.l)
            .map(|x| x.1)
            .unwrap_or_default();
        let col = utf16_col(&text, c.col);
        let mut s = format!("Ln {}, Col {}", self.st.full_of(c.line) + 1, col + 1);
        if let Some((a, b)) = self.st.selection() {
            if a.line == b.line {
                let n = utf16_col(&text, b.col) - utf16_col(&text, a.col);
                s += &format!(" ({n} selected)");
            } else {
                s += &format!(" ({} lines selected)", b.line - a.line + 1);
            }
        }
        s
    }

    fn goto_box(&mut self, ui: &mut Ui, area: Rect, rows: u64) {
        // Line numbers of the fully expanded document, as in the gutter.
        let total = self.doc.text_line_estimate(self.l).max(1);
        let mut close = false;
        let mut go: Option<String> = None;
        egui::Area::new(ui.scope_id().with("jv-goto"))
            .fixed_pos(Pos2::new(area.center().x - 150.0, area.top() + 8.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Go to line:");
                        let total = crate::util::group(total);
                        let Some(s) = self.st.goto.as_mut() else {
                            return;
                        };
                        let r = ui.add(
                            egui::TextEdit::singleline(s)
                                .desired_width(140.0)
                                .hint_text(format!("1 – {total}[:col]")),
                        );
                        if self.st.goto_focus {
                            r.request_focus();
                            self.st.goto_focus = false;
                        }
                        if r.lost_focus() {
                            if ui.input(|i| i.key_pressed(Key::Enter)) {
                                go = Some(s.clone());
                            }
                            close = true;
                        }
                    });
                });
            });
        if let Some((n, col)) = go.as_deref().and_then(parse_goto) {
            let f = n.saturating_sub(1).min(total.saturating_sub(1));
            // A line inside a fold opens it.
            if let Some(line) = self.doc.text_lines(f, self.l).next() {
                self.st.unfold_to(self.doc, self.key.0, &line.path, self.l);
            }
            let v = self.st.vis_of(f).min(self.total().saturating_sub(1));
            self.st.top = v.saturating_sub(rows / 2);
            self.st.frac = 0.0;
            let vis = self
                .st
                .lines(self.doc, self.key, self.st.top, rows as usize, self.l);
            // The column counts UTF-16 units, like the status bar.
            let col = self
                .st
                .line_at(self.doc, &vis, v, self.l)
                .map_or(0, |(_, t)| {
                    char_col(&t, col.saturating_sub(1)).min(chars(&t))
                });
            self.st.move_to(TextPos { line: v, col }, false);
            self.st.goal_col = None;
            self.sync_selection(&vis);
        }
        if close {
            self.st.goto = None;
        }
    }
}

impl OpenDoc {
    fn ix_key(&self) -> IxKey {
        (self.version, self.src.map.version, self.src.map.add.len())
    }

    /// The text view's index as last computed (no work; an outdated one counts as unavailable).
    fn cached_text_ix(&self) -> TextIx {
        if self.src.map.is_identity() {
            return TextIx::Plain;
        }
        match &self.text.edited_ix {
            Some((k, ix)) if *k == self.ix_key() => ix.clone(),
            _ => TextIx::Unavailable,
        }
    }

    /// The text view's index; for an edited document computed once per edit (pending edits
    /// only, see `jv_core::nav::lines::edited_index`).
    fn text_ix(&mut self) -> TextIx {
        if self.src.map.is_identity() {
            self.text.edited_ix = None;
            return TextIx::Plain;
        }
        let key = self.ix_key();
        if let Some((k, ix)) = &self.text.edited_ix
            && *k == key
        {
            return ix.clone();
        }
        let ix = match jv_core::nav::lines::edited_index(&self.src, &self.skel, &self.cfg) {
            Some(flat) => TextIx::Edited(Arc::new(flat)),
            None => TextIx::Unavailable,
        };
        self.text.edited_ix = Some((key, ix.clone()));
        ix
    }

    /// The text view's document: `ix` from [`Self::text_ix`].
    fn text_doc<'a>(&'a self, ix: &'a TextIx) -> Doc<'a, EditedSource> {
        let view = match ix {
            TextIx::Edited(flat) => IndexView::plain(flat),
            _ => self.src.index(&self.skel),
        };
        Doc::with_index(&self.src, view, &self.cfg)
    }

    /// The selected text for the clipboard; `Err(at least this many bytes)` above the limit.
    pub fn text_selection(&self, l: Layout) -> Option<Result<String, u64>> {
        let ix = self.cached_text_ix();
        let doc = self.text_doc(&ix);
        self.text.copy(&doc, l)
    }

    /// Draws the text view.
    pub fn show_text(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        keyboard: bool,
        editing: bool,
        l: Layout,
        hits: crate::search_marks::Hits<'_>,
    ) -> Vec<TreeAction> {
        let indexing = self.indexing();
        if !self.text.eol_checked {
            self.text.eol_checked = true;
            let w = jv_core::bytes::ByteSource::window(&self.src, 0, 1 << 16);
            let b = w.bytes();
            let b = b.range(..).unwrap_or_default();
            self.text.eol = b.iter().position(|&c| c == b'\n').map(|i| {
                if i > 0 && b.get(i - 1) == Some(&b'\r') {
                    "CRLF"
                } else {
                    "LF"
                }
            });
        }
        let key = (
            self.version,
            self.skel.indexed_until ^ u64::from(self.skel.complete),
        );
        let ix = self.text_ix();
        let view = match &ix {
            TextIx::Edited(flat) => IndexView::plain(flat),
            _ => self.src.index(&self.skel),
        };
        let doc = Doc::with_index(&self.src, view, &self.cfg);
        let mut cx = Ctx {
            st: &mut self.text,
            view: &mut self.view,
            doc: &doc,
            key,
            l,
            file: &self.path,
            editing,
            hits,
        };
        let actions = show(&mut cx, ui, pal, keyboard, indexing);
        if self.first_rows_after.is_none()
            && self.text.cache.as_ref().is_some_and(|c| !c.1.is_empty())
        {
            self.first_rows_after = Some(self.opened_at.elapsed());
        }
        actions
    }
}

fn show(
    cx: &mut Ctx<'_, '_>,
    ui: &mut Ui,
    pal: &Palette,
    keyboard: bool,
    indexing: bool,
) -> Vec<TreeAction> {
    let mut actions = Vec::new();
    let full_rect = ui.available_rect_before_wrap();
    if !cx.doc.text_supported() {
        cx.st.status = None;
        let saved = !cx.doc.src.map.is_dirty();
        let msg = if saved {
            "Saved. The text view needs the file indexed again."
        } else if indexing {
            "Indexing…"
        } else {
            "Part of the edits is already written to the file: \
             the text view shows the document again after a reload (F5, unsaved edits are kept)"
        };
        ui.painter().text(
            full_rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(14.0),
            pal.dim,
        );
        if saved {
            let r = Rect::from_center_size(
                full_rect.center() + Vec2::new(0.0, 32.0),
                Vec2::new(140.0, 24.0),
            );
            if ui.put(r, egui::Button::new("Reindex (F5)")).clicked() {
                actions.push(TreeAction::Reload);
            }
        }
        return actions;
    }
    if cx.st.layout.is_some_and(|l| l != cx.l) {
        // Line numbers change with the layout: keep the top line's node at the top and put
        // the cursor back on the selected node.
        let top_path = cx
            .st
            .cache
            .as_ref()
            .and_then(|c| c.1.first())
            .map(|v| v.line.path.clone());
        cx.st.fold_key = None;
        cx.st.cache = None;
        cx.st.refresh_folds(cx.doc, cx.key.0, cx.l);
        if let Some(f) = top_path.and_then(|p| cx.doc.text_line_of(&p, false, cx.l)) {
            cx.st.top = cx.st.vis_of(f);
            cx.st.frac = 0.0;
        }
        cx.st.anchor = None;
        cx.st.synced = None; // re-placed on the selection below
    }
    cx.st.layout = Some(cx.l);
    cx.st.refresh_folds(cx.doc, cx.key.0, cx.l);
    let font = FontId::monospace(FONT);
    let cw = ui.ctx().fonts_mut(|f| f.glyph_width(&font, 'x')).max(1.0);

    let crumb_rect = Rect::from_min_size(full_rect.min, Vec2::new(full_rect.width(), BREADCRUMB_H));
    let body = Rect::from_min_max(
        Pos2::new(full_rect.min.x, full_rect.min.y + BREADCRUMB_H),
        full_rect.max,
    );
    let total = cx.total();
    // The gutter shows the fully expanded document's line numbers, folds or not.
    let digits = cx.doc.text_line_estimate(cx.l).to_string().len().max(3) as f32;
    let gutter_w = digits * cw + GUTTER_PAD + FOLD_W;
    let mm_w = cx.st.minimap.width(body.width() - gutter_w - SCROLLBAR_W);
    let text_rect = Rect::from_min_max(
        Pos2::new(body.min.x + gutter_w, body.min.y),
        Pos2::new(body.max.x - SCROLLBAR_W - mm_w, body.max.y),
    );
    let mm_rect = Rect::from_min_max(
        Pos2::new(text_rect.right(), body.min.y),
        Pos2::new(body.max.x - SCROLLBAR_W, body.max.y),
    );
    let sb_rect = Rect::from_min_max(Pos2::new(body.max.x - SCROLLBAR_W, body.min.y), body.max);
    cx.st.text_rect = Some(text_rect);
    let resp = ui.allocate_rect(
        Rect::from_min_max(body.min, text_rect.max),
        Sense::click_and_drag(),
    );
    crate::a11y::hold_focus(ui, resp.id, keyboard);
    let sb = ui.interact(
        sb_rect,
        ui.scope_id().with("jv-text-sb"),
        Sense::click_and_drag(),
    );
    let full_rows = ((text_rect.height() / ROW_H).floor() as u64).max(1);
    let max_top = total.saturating_sub(full_rows);
    let (mm_top, mm) = if mm_w > 0.0 {
        let (t, r) = cx
            .st
            .minimap
            .interact(ui, mm_rect, cx.st.top, full_rows, total);
        (t, Some(r))
    } else {
        (None, None)
    };
    // While indexing the line count is an estimate: a cursor placed past the real end comes back.
    let last = total.saturating_sub(1);
    if cx.st.cursor.line > last {
        cx.st.cursor = TextPos { line: last, col: 0 };
    }
    if let Some(a) = cx.st.anchor.as_mut()
        && a.line > last
    {
        *a = TextPos { line: last, col: 0 };
    }

    // A selection made elsewhere (tree, search, jq) → scroll to it.
    if cx.view.selected != cx.st.synced {
        cx.st.synced = cx.view.selected.clone();
        if let Some(p) = cx.view.selected.clone()
            && let Some(f) = cx.doc.text_line_of(&p, false, cx.l)
        {
            // A hit inside a folded block opens the fold.
            cx.st.unfold_to(cx.doc, cx.key.0, &p, cx.l);
            let v = cx.st.vis_of(f);
            cx.st.cursor = TextPos { line: v, col: 0 };
            cx.st.anchor = None;
            cx.st.reveal(v, full_rows);
        }
    }

    // A search hit: its text selected on its line (after the jump above to its node).
    let mut hit_moved = false;
    if let Some((off, len)) = cx.st.hit.take()
        && let Some(p) = cx.view.selected.clone()
        && let Some(f) = cx.doc.text_line_of(&p, false, cx.l)
        && let Some(line) = cx.doc.text_lines(f, cx.l).next()
        && let Some((a, b)) = hit_cols(cx.doc, &line, off, len)
    {
        let v = cx.st.vis_of(f);
        cx.st.anchor = Some(TextPos { line: v, col: a });
        cx.st.cursor = TextPos { line: v, col: b };
        cx.st.goal_col = None;
        cx.st.reveal(v, full_rows);
        hit_moved = true;
    }

    // Scrolling.
    if resp.hovered() || sb.hovered() || mm.as_ref().is_some_and(|m| m.hovered()) {
        let (dx, dy) = ui.input(|i| (i.smooth_scroll_delta.x, i.smooth_scroll_delta.y));
        cx.st.hscroll = (cx.st.hscroll - dx).max(0.0);
        if dy != 0.0 {
            let t = cx.st.frac - dy;
            let whole = (t / ROW_H).floor();
            cx.st.frac = t - whole * ROW_H;
            if whole < 0.0 {
                let back = (-whole) as u64;
                if back > cx.st.top {
                    cx.st.top = 0;
                    cx.st.frac = 0.0;
                } else {
                    cx.st.top -= back;
                }
            } else {
                cx.st.top = cx.st.top.saturating_add(whole as u64);
            }
        }
    }
    if (sb.dragged() || sb.clicked())
        && max_top > 0
        && let Some(p) = sb.interact_pointer_pos()
    {
        let thumb_h = thumb_height(sb_rect.height(), full_rows, total);
        let t = ((p.y - sb_rect.top() - thumb_h / 2.0) / (sb_rect.height() - thumb_h).max(1.0))
            .clamp(0.0, 1.0);
        cx.st.top = (f64::from(t) * max_top as f64).round() as u64;
        cx.st.frac = 0.0;
    }
    if let Some(t) = mm_top {
        cx.st.top = t;
        cx.st.frac = 0.0;
    }

    // Keyboard (on the lines currently on screen, before any move).
    let mut moved = false;
    if keyboard && cx.st.goto.is_none() {
        let vis = cx
            .st
            .lines(cx.doc, cx.key, cx.st.top, full_rows as usize + 2, cx.l);
        moved = cx.keys(ui, &vis, full_rows, &mut actions);
    }
    let key_moved = moved || hit_moved;
    // Folds opened above (a jump or a search hit into a folded block) make the document longer.
    let total = cx.total();
    let max_top = total.saturating_sub(full_rows);
    if cx.st.top > max_top {
        cx.st.top = max_top;
        cx.st.frac = 0.0;
    }

    let mut vis = cx
        .st
        .lines(cx.doc, cx.key, cx.st.top, full_rows as usize + 2, cx.l);
    let mut gl = Galleys::new(ui, &vis, &font, pal, cw);
    // Horizontal: keep the cursor's column in view after a key, never past the longest line.
    if key_moved {
        let i = usize::try_from(cx.st.cursor.line.saturating_sub(cx.st.top)).unwrap_or(usize::MAX);
        let x = gl.x(i, cx.st.cursor.col);
        if x < cx.st.hscroll {
            cx.st.hscroll = (x - 4.0 * cw).max(0.0);
        } else if x > cx.st.hscroll + text_rect.width() - 2.0 * cw {
            cx.st.hscroll = x - text_rect.width() + 8.0 * cw;
        }
    }
    let widest = gl.widest();
    let max_h = (widest + 2.0 * cw - text_rect.width()).max(0.0);
    if !key_moved {
        cx.st.hscroll = cx.st.hscroll.min(max_h);
    }
    let hscroll = cx.st.hscroll;
    let x0 = text_rect.left() - hscroll;
    let pos_at = |p: Pos2, top: u64, frac: f32, gl: &Galleys| -> TextPos {
        let i = ((p.y - text_rect.top() + frac) / ROW_H).floor().max(0.0) as u64;
        let col = gl.col(usize::try_from(i).unwrap_or(usize::MAX), p.x - x0);
        TextPos {
            line: (top + i).min(total.saturating_sub(1)),
            col,
        }
    };

    // Mouse: click / drag selects, a click on the fold marker folds.
    // A drag is recognized only after the pointer moved: it starts where the button went down.
    let press = if resp.drag_started() {
        ui.input(|i| i.pointer.press_origin())
    } else {
        resp.interact_pointer_pos()
    };
    if (resp.drag_started() || resp.clicked())
        && let Some(p) = press
    {
        let tp = pos_at(p, cx.st.top, cx.st.frac, &gl);
        let tp = TextPos {
            col: tp.col.min(cx.line_len(&vis, tp.line)),
            ..tp
        };
        if p.x < text_rect.left() {
            let i = usize::try_from(tp.line - cx.st.top).unwrap_or(usize::MAX);
            if p.x >= text_rect.left() - FOLD_W - 2.0
                && let Some(v) = vis.get(i)
                && v.line.part == Part::Open
            {
                let path = v.line.path.clone();
                cx.st.toggle_fold(&path);
                cx.st.refresh_folds(cx.doc, cx.key.0, cx.l);
                vis = cx
                    .st
                    .lines(cx.doc, cx.key, cx.st.top, full_rows as usize + 2, cx.l);
                gl = Galleys::new(ui, &vis, &font, pal, cw);
            }
        } else {
            let extend = ui.input(|i| i.modifiers.shift);
            cx.st.move_to(tp, extend);
            cx.st.goal_col = None;
            cx.st.drag = resp.drag_started();
            moved = true;
        }
    }
    if resp.triple_clicked()
        && let Some(p) = resp.interact_pointer_pos()
        && p.x >= text_rect.left()
    {
        // Triple click: the whole line, up to the start of the next one (as in editors).
        let tp = pos_at(p, cx.st.top, cx.st.frac, &gl);
        cx.st.anchor = Some(TextPos {
            line: tp.line,
            col: 0,
        });
        cx.st.cursor = if tp.line < total.saturating_sub(1) {
            TextPos {
                line: tp.line + 1,
                col: 0,
            }
        } else {
            TextPos {
                line: tp.line,
                col: cx.line_len(&vis, tp.line),
            }
        };
        moved = true;
    } else if resp.double_clicked()
        && let Some(p) = resp.interact_pointer_pos()
        && p.x >= text_rect.left()
    {
        // Double click: select the token under the pointer.
        let tp = pos_at(p, cx.st.top, cx.st.frac, &gl);
        if let Some(v) = vis.get(usize::try_from(tp.line - cx.st.top).unwrap_or(usize::MAX)) {
            let mut c = 2 * v.text.depth;
            for (_, s) in &v.text.spans {
                let n = chars(s);
                if tp.col >= c && tp.col < c + n && !s.trim().is_empty() {
                    cx.st.anchor = Some(TextPos {
                        line: tp.line,
                        col: c,
                    });
                    cx.st.cursor = TextPos {
                        line: tp.line,
                        col: c + n,
                    };
                }
                c += n;
            }
        }
    }
    if cx.st.drag
        && resp.dragged()
        && let Some(p) = resp.interact_pointer_pos()
    {
        let tp = pos_at(p, cx.st.top, cx.st.frac, &gl);
        let tp = TextPos {
            col: tp.col.min(cx.line_len(&vis, tp.line)),
            ..tp
        };
        cx.st.anchor.get_or_insert(cx.st.cursor);
        cx.st.cursor = tp;
        // Auto-scroll at the edges.
        if p.y < text_rect.top() {
            cx.st.top = cx.st.top.saturating_sub(1);
            ui.ctx().request_repaint();
        } else if p.y > text_rect.bottom() {
            cx.st.top = (cx.st.top + 1).min(max_top);
            ui.ctx().request_repaint();
        }
    }
    if resp.drag_stopped() {
        cx.st.drag = false;
    }
    // Auto-scroll may have moved the top line: draw what is there now.
    vis = cx
        .st
        .lines(cx.doc, cx.key, cx.st.top, full_rows as usize + 2, cx.l);
    if moved {
        cx.sync_selection(&vis);
    }
    let gl = Galleys::new(ui, &vis, &font, pal, cw);

    // Drawing.
    let painter = ui.painter_at(body);
    let cur = cx.st.cursor;
    let sel = cx.st.selection();
    let bracket = cx.matching_bracket(&vis);
    let dim_guide = pal.dim.gamma_multiply(0.35);
    let text_painter = painter.with_clip_rect(text_rect);
    for (i, v) in vis.iter().enumerate() {
        let y = text_rect.top() + i as f32 * ROW_H - cx.st.frac;
        let vl = cx.st.top + i as u64;
        let row = Rect::from_min_max(
            Pos2::new(body.left(), y),
            Pos2::new(text_rect.right(), y + ROW_H),
        );
        let text_row = Rect::from_min_max(Pos2::new(text_rect.left(), y), row.max);
        if vl == cur.line && sel.is_none() {
            painter.rect_filled(text_row, CornerRadius::ZERO, pal.hover);
        }
        let line_text = v.text.text();
        crate::ui_map::note(ui.ctx(), "line", text_row.intersect(text_rect), || {
            format!("{}: {}", v.full + 1, line_text.trim())
        });
        if let Some((a, b)) = sel
            && vl >= a.line
            && vl <= b.line
        {
            let n = chars(&line_text);
            let from = if vl == a.line { a.col } else { 0 };
            let to = if vl == b.line { b.col } else { n + 1 };
            if to > from {
                let r = Rect::from_min_max(
                    Pos2::new(x0 + gl.x(i, from), y),
                    Pos2::new(x0 + gl.x(i, to), y + ROW_H),
                );
                painter.rect_filled(r.intersect(text_rect), CornerRadius::ZERO, pal.selected);
            }
        }
        // Line number (of the fully expanded document).
        painter.text(
            Pos2::new(text_rect.left() - FOLD_W - 4.0, y + ROW_H / 2.0),
            Align2::RIGHT_CENTER,
            (v.full + 1).to_string(),
            font.clone(),
            if vl == cur.line { pal.text } else { pal.dim },
        );
        // Fold marker: on hover over the gutter, always when folded.
        if v.line.part == Part::Open {
            let hot = resp
                .hover_pos()
                .is_some_and(|p| p.x < text_rect.left() && p.y >= y && p.y < y + ROW_H);
            let gutter_hover = resp.hover_pos().is_some_and(|p| p.x < text_rect.left());
            if hot || v.folded || gutter_hover {
                let c = Pos2::new(text_rect.left() - FOLD_W / 2.0 - 1.0, y + ROW_H / 2.0);
                triangle(&painter, c, !v.folded, if hot { pal.text } else { pal.dim });
            }
        }
        // Indent guides.
        for d in 1..=v.text.depth {
            let x = x0 + ((d - 1) as f32 * 2.0 + 0.5) * cw;
            text_painter.line_segment(
                [Pos2::new(x, y), Pos2::new(x, y + ROW_H)],
                Stroke::new(1.0, dim_guide),
            );
        }
        // Matching bracket of the cursor's line.
        if bracket == Some(vl) {
            let col = 2 * v.text.depth
                + v.text
                    .spans
                    .iter()
                    .take_while(|(t, s)| {
                        !(*t == Tok::Punct && matches!(s.as_str(), "{" | "[" | "}" | "]"))
                    })
                    .map(|(_, s)| chars(s))
                    .sum::<usize>();
            let (a, b) = (gl.x(i, col), gl.x(i, col + 1));
            let r = Rect::from_min_size(Pos2::new(x0 + a, y + 1.0), Vec2::new(b - a, ROW_H - 2.0));
            text_painter.rect_stroke(
                r,
                CornerRadius::same(2),
                Stroke::new(1.0, pal.dim),
                StrokeKind::Inside,
            );
        }
        let Some(galley) = gl.rows.get(i).cloned() else {
            continue;
        };
        let gy = y + (ROW_H - galley.size().y) / 2.0;
        // Clip per row: stacked combining marks must not bleed into neighboring rows.
        painter
            .with_clip_rect(text_row.intersect(text_rect))
            .galley(Pos2::new(x0, gy), galley, pal.text);
        if vl == cur.line {
            let x = x0 + gl.x(i, cur.col);
            text_painter.line_segment(
                [Pos2::new(x, y + 2.0), Pos2::new(x, y + ROW_H - 2.0)],
                Stroke::new(1.5, pal.text),
            );
        }
    }
    if vis.is_empty() {
        let msg = if indexing {
            "Indexing…"
        } else {
            "No value to display"
        };
        painter.text(
            text_rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(14.0),
            pal.dim,
        );
    }

    if let Some(r) = &mm {
        paint_minimap(cx, ui, pal, indexing, full_rows, Some(r.hovered()), None);
    }
    cx.breadcrumb(ui, crumb_rect, pal, full_rows, &vis, &mut actions);
    cx.st.status = Some(cx.status(&vis));

    resp.context_menu(|ui| {
        if cx.st.selection().is_some()
            && ui
                .button(menu_label("Copy", crate::actions::Cmd::CopyValue))
                .clicked()
        {
            actions.push(TreeAction::CopyText);
            ui.close();
        }
        if let Some(path) = cx.view.selected.clone() {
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
                actions.push(TreeAction::SaveSubtree(path));
                ui.close();
            }
        }
        if cx.editing
            && let Some(path) = cx.edit_target(&vis)
        {
            ui.separator();
            if ui.button("Edit… (F2)").clicked() {
                actions.push(TreeAction::Edit(path.clone()));
                ui.close();
            }
            if ui.button("Insert after… (Ins)").clicked() {
                actions.push(TreeAction::InsertAfter(path.clone()));
                ui.close();
            }
            if ui.button("Insert child… (Shift+Ins)").clicked() {
                actions.push(TreeAction::InsertInto(path.clone()));
                ui.close();
            }
            if ui
                .button("Delete")
                .on_hover_text("Del: with the node's whole lines selected")
                .clicked()
            {
                actions.push(TreeAction::Delete(path));
                ui.close();
            }
        }
        ui.separator();
        if ui
            .button(menu_label("Go to line…", crate::actions::Cmd::GoToLine))
            .clicked()
        {
            cx.st.open_goto();
            ui.close();
        }
        if ui.button("Unfold all").clicked() {
            cx.st.unfold_all();
            ui.close();
        }
        let label = if cx.st.minimap.off {
            "Show minimap"
        } else {
            "Hide minimap"
        };
        if ui.button(label).clicked() {
            cx.st.minimap.off = !cx.st.minimap.off;
            ui.close();
        }
    });

    if crate::a11y::node(
        ui.ctx(),
        &resp,
        egui::accesskit::Role::MultilineTextInput,
        "Text view",
    ) {
        let line_of = |p: TextPos| {
            usize::try_from(p.line.checked_sub(cx.st.top)?)
                .ok()
                .and_then(|i| vis.get(i))
                .map(|v| v.full + 1)
        };
        let desc = match line_of(cur) {
            Some(n) => format!("Line {n} of {}", cx.doc.text_line_estimate(cx.l)),
            None => String::new(),
        };
        ui.ctx().accesskit_node_builder(resp.id, |n| {
            n.set_read_only();
            n.set_description(desc);
        });
        let origin = Pos2::new(x0, text_rect.top() - cx.st.frac);
        accessible_lines(
            ui,
            resp.id,
            &vis,
            cx.st.top,
            cur,
            cx.st.anchor,
            origin,
            &font,
        );
    }

    if cx.st.goto.is_some() {
        cx.goto_box(ui, text_rect, full_rows);
    }

    // Scrollbar.
    let sbp = ui.painter_at(sb_rect);
    sbp.rect_filled(sb_rect, CornerRadius::ZERO, ui.visuals().extreme_bg_color);
    if total > full_rows {
        paint_minimap(cx, ui, pal, indexing, full_rows, None, Some(sb_rect));
    }
    if total > full_rows {
        let thumb_h = thumb_height(sb_rect.height(), full_rows, total);
        let t = cx.st.top as f64 / max_top.max(1) as f64;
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
        sbp.rect_filled(thumb, CornerRadius::same(3), c.gamma_multiply(0.6));
    }
    hit_ticks(cx, ui, sb_rect, total);
    actions
}

/// The search hits as ticks on the scrollbar track `rect`.
fn hit_ticks(cx: &mut Ctx<'_, '_>, ui: &Ui, rect: Rect, total: u64) {
    let hits = cx.hits;
    if hits.hidden || (hits.all.is_empty() && cx.st.hit_marks.is_empty()) {
        return;
    }
    let map = &cx.doc.src.map;
    // Not the document's own version: it also moves with tree expands and indexing steps.
    let key = (
        hits.search,
        map.version,
        map.add.len(),
        cx.st.fold_gen,
        cx.l.inline,
    );
    let track = crate::search_marks::Track {
        total,
        height: rect.height(),
    };
    let (doc, l) = (cx.doc, cx.l);
    let mut marks = std::mem::take(&mut cx.st.hit_marks);
    let st = &*cx.st;
    let done = marks.update(hits, key, cx.key.1, track, |off, hint| {
        doc.text_line_at(off, l, hint)
            .map(|(f, h)| (st.vis_of(f), h))
    });
    if !done {
        ui.ctx().request_repaint();
    }
    marks.paint(ui, rect, total, hits.current);
    cx.st.hit_marks = marks;
}

/// Character class for word moves: word characters, whitespace, everything else.
fn word_class(c: char) -> u8 {
    if c.is_alphanumeric() || c == '_' {
        0
    } else if c.is_whitespace() {
        1
    } else {
        2
    }
}

/// Ctrl+Left: the start of the word before `col` (whitespace skipped); `None` at column 0.
fn word_left_of(t: &[char], col: usize) -> Option<usize> {
    let head = t.get(..col).filter(|h| !h.is_empty())?;
    let ws = head
        .iter()
        .rev()
        .take_while(|c| word_class(**c) == 1)
        .count();
    let rest = head.get(..head.len() - ws).unwrap_or_default();
    let word = rest.last().map_or(0, |&l| {
        let k = word_class(l);
        rest.iter()
            .rev()
            .take_while(|c| word_class(**c) == k)
            .count()
    });
    Some(rest.len() - word)
}

/// Ctrl+Right: the end of the word after `col` (whitespace skipped); `None` at the line's end.
fn word_right_of(t: &[char], col: usize) -> Option<usize> {
    let tail = t.get(col..).filter(|t| !t.is_empty())?;
    let ws = tail.iter().take_while(|c| word_class(**c) == 1).count();
    let rest = tail.get(ws..).unwrap_or_default();
    let word = rest.first().map_or(0, |&f| {
        let k = word_class(f);
        rest.iter().take_while(|c| word_class(**c) == k).count()
    });
    Some(col + ws + word)
}

/// The lines on screen as AccessKit text runs, with the caret and the selection, so a screen
/// reader can read the cursor's line, the selected text and move by character / word / line.
/// A selection end above or below the screen is clamped to the first or last line on it.
#[allow(clippy::too_many_arguments)]
fn accessible_lines(
    ui: &Ui,
    id: egui::Id,
    vis: &[VisLine],
    top: u64,
    cursor: TextPos,
    anchor: Option<TextPos>,
    origin: Pos2,
    font: &FontId,
) {
    let mut text = String::new();
    let mut starts = Vec::with_capacity(vis.len() + 1);
    let mut n = 0;
    for v in vis {
        starts.push(n);
        let t = v.text.text();
        n += chars(&t) + 1;
        text.push_str(&t);
        text.push('\n');
    }
    let at = |p: TextPos| -> CCursor {
        let i = p.line.saturating_sub(top);
        match usize::try_from(i).ok().and_then(|i| starts.get(i)) {
            _ if p.line < top => CCursor::new(0),
            Some(&s) => CCursor::new(s + p.col),
            None => CCursor::new(n.saturating_sub(1)),
        }
    };
    let range = egui::text_selection::CCursorRange {
        primary: at(cursor),
        secondary: at(anchor.unwrap_or(cursor)),
        h_pos: None,
    };
    let mut job = LayoutJob::simple(text, font.clone(), Color32::TRANSPARENT, f32::INFINITY);
    for s in &mut job.sections {
        s.format.line_height = Some(ROW_H);
    }
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    egui::text_selection::accesskit_text::update_accesskit_for_text_widget(
        ui.ctx(),
        id,
        Some(range),
        egui::emath::TSTransform::from_translation(origin.to_vec2()),
        &galley,
    );
}

/// The minimap (`hovered` given) or the structure strip in the scrollbar (`strip` given).
fn paint_minimap(
    cx: &mut Ctx<'_, '_>,
    ui: &Ui,
    pal: &Palette,
    indexing: bool,
    rows: u64,
    hovered: Option<bool>,
    strip: Option<Rect>,
) {
    let mut mm = std::mem::take(&mut cx.st.minimap);
    let total = cx.total();
    let st = &*cx.st;
    let full_of = |v| st.full_of(v);
    let folds = Folds {
        set: &st.folds,
        full_of: &full_of,
    };
    // What the lines say changes with the edits only: the document's own version also moves
    // with every indexing step, and keying on it cleared the minimap every frame of a load.
    let map = &cx.doc.src.map;
    let version = map.version.wrapping_shl(24) ^ map.add.len() as u64;
    let (doc, l) = (cx.doc, cx.l);
    let key = (version, st.fold_gen, u64::from(l.inline));
    let mut lines = |v, n| crate::minimap::formatted_lines(doc, &folds, l, v, n);
    if let Some(h) = hovered {
        let cursor = st.cursor.line;
        mm.paint(
            ui, &mut lines, key, indexing, pal, st.top, rows, total, cursor, h,
        );
    }
    if let Some(r) = strip {
        mm.paint_strip(ui, r, &mut lines, key, indexing, pal, total);
    }
    cx.st.minimap = mm;
}

fn triangle(painter: &egui::Painter, center: Pos2, expanded: bool, color: Color32) {
    let s = 3.5;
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
    painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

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
    use super::*;

    #[test]
    fn fold_map_round_trips() {
        let st = TextState {
            fold_map: vec![(2, 3), (10, 4)],
            ..Default::default()
        };
        // Folds: full line 2 hides 3 lines (3..=5), full line 10 hides 4 lines (11..=14).
        let full: Vec<u64> = (0..12).map(|v| st.full_of(v)).collect();
        assert_eq!(full, [0, 1, 2, 6, 7, 8, 9, 10, 15, 16, 17, 18]);
        for (v, f) in full.iter().enumerate() {
            assert_eq!(st.vis_of(*f), v as u64);
        }
        assert_eq!(st.vis_of(4), 2);
        assert_eq!(st.vis_of(14), 7);
    }

    use eframe::egui::{Event, PointerButton, RawInput};
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn open(content: &str, name: &str) -> OpenDoc {
        let dir =
            jv_core::scratch::root().join(format!("jv-app-text-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        // A process id can come back: an earlier run's sidecar would be restored.
        let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&p));
        let mut d = OpenDoc::open(&p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!d.indexing());
        d
    }

    /// Headless egui frames around `show_text`.
    struct Harness {
        ctx: egui::Context,
        doc: OpenDoc,
        l: Layout,
        actions: Vec<TreeAction>,
        editing: bool,
        /// Draw the tree instead of the text view.
        tree: bool,
        /// The last AccessKit update (with `ctx.enable_accesskit()`).
        ak: Option<egui::accesskit::TreeUpdate>,
    }

    impl Harness {
        fn new(content: &str, name: &str) -> Self {
            let mut h = Self {
                ctx: egui::Context::default(),
                doc: open(content, name),
                l: Layout { inline: true },
                actions: Vec::new(),
                editing: false,
                tree: false,
                ak: None,
            };
            h.frame(vec![]);
            h.frame(vec![]);
            h
        }

        fn frame(&mut self, events: Vec<Event>) {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let pal = crate::tree::palette(true);
            let (doc, l, editing, tree) = (&mut self.doc, self.l, self.editing, self.tree);
            let mut acts = Vec::new();
            let mut out = self.ctx.run_ui(input, |ui| {
                acts = if tree {
                    doc.show_tree(ui, &pal, true, editing)
                } else {
                    doc.show_text(ui, &pal, true, editing, l, Default::default())
                };
            });
            out.textures_delta.clear();
            self.ak = out
                .platform_output
                .accesskit_update
                .take()
                .or(self.ak.take());
            self.actions.extend(acts);
        }

        /// Pointer position of visible row `i` (from the top of the screen), at text column `col`
        /// or (negative) in the fold gutter.
        fn at(&self, i: usize, col: f32) -> Pos2 {
            let r = self.doc.text.text_rect.unwrap();
            let y = r.top() + (i as f32 + 0.5) * ROW_H;
            let x = if col < 0.0 {
                r.left() - FOLD_W / 2.0
            } else {
                let cw = self
                    .ctx
                    .fonts_mut(|f| f.glyph_width(&FontId::monospace(FONT), 'x'));
                r.left() + col * cw + 1.0
            };
            Pos2::new(x, y)
        }

        fn press(&mut self, p: Pos2, pressed: bool) {
            self.frame(vec![
                Event::PointerMoved(p),
                Event::PointerButton {
                    pos: p,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ]);
        }

        fn click(&mut self, p: Pos2) {
            self.press(p, true);
            self.press(p, false);
            self.frame(vec![]);
        }

        fn row_text(&mut self, i: usize) -> String {
            let ix = self.doc.text_ix();
            let view = match &ix {
                TextIx::Edited(flat) => IndexView::plain(flat),
                _ => self.doc.src.index(&self.doc.skel),
            };
            let st = &mut self.doc.text;
            let doc = Doc::with_index(&self.doc.src, view, &self.doc.cfg);
            let key = (
                self.doc.version,
                self.doc.skel.indexed_until ^ u64::from(self.doc.skel.complete),
            );
            let top = st.top;
            let v = st.lines(&doc, key, top, i + 1, self.l);
            v[i].text.text()
        }
    }

    const SAMPLE: &str =
        r#"{"a": 1, "list": [{"x": 1, "y": [1, 2]}, {"x": 2, "y": [3, 4]}], "z": "end"}"#;

    #[test]
    fn click_folds_and_drag_selects() {
        let mut h = Harness::new(SAMPLE, "fold.json");
        assert_eq!(h.row_text(2), "  \"list\": [");
        // Fold the first element of "list" (row 3) by clicking its gutter marker.
        let p = h.at(3, -1.0);
        h.click(p);
        assert_eq!(h.row_text(3), "    { … },");
        assert_eq!(h.row_text(4), "    {");
        // Clicking again unfolds it.
        h.click(p);
        assert_eq!(h.row_text(4), "      \"x\": 1,");

        // A click on a text row moves the cursor and selects its node.
        let p = h.at(4, 8.0);
        h.click(p);
        assert_eq!(h.doc.text.cursor, TextPos { line: 4, col: 8 });
        assert_eq!(h.doc.view.selected.as_deref(), Some(&[0, 1, 0, 0][..]));

        // Drag from row 1 col 2 to row 2 col 8, then copy.
        let (a, b) = (h.at(1, 2.0), h.at(2, 8.0));
        h.press(a, true);
        h.frame(vec![Event::PointerMoved(a + Vec2::new(20.0, 4.0))]);
        h.frame(vec![Event::PointerMoved(b)]);
        h.press(b, false);
        let l = h.l;
        let text = h.doc.text_selection(l).unwrap().unwrap();
        assert_eq!(text, "\"a\": 1,\n  \"list\"");

        // Ctrl+C (arrives as a Copy event, not as a key) asks the app to copy the selection.
        h.frame(vec![Event::Copy]);
        assert!(h.actions.iter().any(|a| matches!(a, TreeAction::CopyText)));
    }

    #[test]
    fn follows_outside_selection_and_layout_switch() {
        let mut h = Harness::new(SAMPLE, "sync.json");
        // A selection made in the tree / by search moves the cursor to the node's line.
        h.doc.view.selected = Some(vec![0, 1, 1]);
        h.frame(vec![]);
        assert_eq!(h.doc.text.cursor.line, 7);
        assert_eq!(h.row_text(7), "    {");
        // Every value on its own line: the [1, 2] above takes 3 more lines, the cursor follows.
        h.l = Layout { inline: false };
        h.frame(vec![]);
        assert_eq!(h.doc.text.cursor.line, 10);
        assert_eq!(h.doc.view.selected.as_deref(), Some(&[0, 1, 1][..]));
    }

    fn key(key: Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// A screen reader sees the text view as a focused read-only text field whose text runs are
    /// the lines on screen, with the selection; the tree as a focused tree whose active item is
    /// the selected row.
    #[test]
    fn accessibility_tree() {
        use egui::accesskit::Role;
        let mut h = Harness::new(SAMPLE, "a11y.json");
        h.ctx.enable_accesskit();
        h.frame(vec![]);
        h.frame(vec![key(Key::A, Modifiers::COMMAND)]);
        let u = h.ak.take().expect("AccessKit update");
        let (id, view) = u
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::MultilineTextInput)
            .expect("text view node");
        assert_eq!(view.label(), Some("Text view"));
        assert!(view.is_read_only());
        assert_eq!(u.focus, *id);
        assert!(view.description().is_some_and(|d| d.starts_with("Line ")));
        let runs: Vec<&str> = u
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::TextRun)
            .filter_map(|(_, n)| n.value())
            .collect();
        let first = h.row_text(1);
        assert!(
            runs.iter().any(|r| r.trim_end() == first),
            "{first:?} in {runs:?}"
        );
        // Ctrl+A: the selection runs from the first character to past the screen.
        let sel = view.text_selection().expect("selection");
        assert_eq!(sel.anchor.character_index, 0);
        assert_ne!(sel.anchor.node, sel.focus.node);

        h.tree = true;
        h.frame(vec![]);
        h.frame(vec![key(Key::ArrowDown, Modifiers::NONE)]);
        h.frame(vec![]);
        let u = h.ak.take().expect("AccessKit update");
        let node = |id| u.nodes.iter().find(|(i, _)| *i == id).map(|(_, n)| n);
        let (id, tree) = u
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Tree)
            .expect("tree node");
        assert_eq!(u.focus, *id);
        let items: Vec<_> = tree
            .children()
            .iter()
            .filter_map(|c| node(*c))
            .flat_map(|n| n.children().iter().filter_map(|c| node(*c)))
            .filter(|n| n.role() == Role::TreeItem)
            .collect();
        assert!(items.len() > 2, "{} items", items.len());
        let active = node(tree.active_descendant().expect("active row")).unwrap();
        assert_eq!(active.role(), Role::TreeItem);
        assert!(active.is_selected() == Some(true));
        assert!(active.label().is_some_and(|l| !l.is_empty()));
    }

    #[test]
    fn word_moves() {
        let t: Vec<char> = r#"  "key_1": [true, -12.5e3],"#.chars().collect();
        let mut stops = vec![t.len()];
        while let Some(c) = word_left_of(&t, *stops.last().unwrap()) {
            stops.push(c);
        }
        assert_eq!(stops, [27, 25, 22, 21, 19, 18, 16, 12, 11, 8, 3, 2, 0]);
        let mut stops = vec![0];
        while let Some(c) = word_right_of(&t, *stops.last().unwrap()) {
            stops.push(c);
        }
        assert_eq!(stops, [0, 3, 8, 10, 12, 16, 17, 19, 21, 22, 25, 27]);
        assert_eq!(word_left_of(&t, 0), None);
        assert_eq!(word_right_of(&t, t.len()), None);
        assert_eq!(word_right_of(&['é', 'ő', ' ', 'x'], 0), Some(2));
    }

    /// Editor parity: arrows collapse a selection, Esc clears it, Ctrl+End goes to the very end,
    /// Ctrl+Right moves by word, triple click takes the line.
    #[test]
    fn selection_keys_like_an_editor() {
        let mut h = Harness::new(SAMPLE, "selkeys.json");
        let line1 = h.row_text(1);
        h.click(h.at(1, 0.0));
        h.frame(vec![key(Key::ArrowRight, Modifiers::CTRL)]);
        let after_word = h.doc.text.cursor;
        assert_eq!(after_word.line, 1);
        assert_eq!(
            word_right_of(&line1.chars().collect::<Vec<_>>(), 0),
            Some(after_word.col)
        );
        h.frame(vec![key(Key::A, Modifiers::COMMAND)]);
        assert!(h.doc.text.anchor.is_some());
        h.frame(vec![key(Key::ArrowLeft, Modifiers::NONE)]);
        assert_eq!(h.doc.text.cursor, TextPos::default());
        assert_eq!(h.doc.text.selection(), None);
        h.frame(vec![key(Key::A, Modifiers::COMMAND)]);
        h.frame(vec![key(Key::Escape, Modifiers::NONE)]);
        assert_eq!(h.doc.text.selection(), None);
        h.frame(vec![key(Key::End, Modifiers::COMMAND)]);
        let end = h.doc.text.cursor;
        assert!(end.col > 0, "{end:?}");
        let p = h.at(1, 2.0);
        for _ in 0..3 {
            h.press(p, true);
            h.press(p, false);
        }
        h.frame(vec![]);
        assert_eq!(
            h.doc.text.selection(),
            Some((TextPos { line: 1, col: 0 }, TextPos { line: 2, col: 0 }))
        );
    }

    #[test]
    fn go_to_line_and_fold_keys() {
        let mut h = Harness::new(SAMPLE, "goto.json");
        h.frame(vec![key(Key::G, Modifiers::COMMAND)]);
        h.frame(vec![]);
        h.frame(vec![Event::Text("9".into())]);
        h.frame(vec![key(Key::Enter, Modifiers::NONE)]);
        h.frame(vec![]);
        assert!(h.doc.text.goto.is_none());
        assert_eq!(h.doc.text.cursor.line, 8);
        assert_eq!(h.doc.view.selected.as_deref(), Some(&[0, 1, 1, 0][..]));
        // Ctrl+Shift+[ folds the container around the cursor's line, ] unfolds it.
        let fold = Modifiers::COMMAND | Modifiers::SHIFT;
        h.frame(vec![key(Key::OpenBracket, fold)]);
        assert_eq!(h.doc.text.cursor.line, 7);
        assert_eq!(h.row_text(7 - h.doc.text.top as usize), "    { … }");
        h.frame(vec![key(Key::CloseBracket, fold)]);
        assert_eq!(h.row_text(8 - h.doc.text.top as usize), "      \"x\": 2,");
    }

    #[test]
    fn long_lines_scroll_sideways() {
        let long = "x".repeat(400);
        let mut h = Harness::new(&format!("{{\"a\": \"{long}\", \"b\": 1}}"), "wide.json");
        h.frame(vec![key(Key::ArrowDown, Modifiers::NONE)]);
        h.frame(vec![key(Key::End, Modifiers::NONE)]);
        assert!(h.doc.text.hscroll > 0.0);
        // Clicking keeps working in the scrolled coordinates: the column under the pointer.
        let p = h.at(1, 10.0);
        h.click(p);
        let cw = h
            .ctx
            .fonts_mut(|f| f.glyph_width(&FontId::monospace(FONT), 'x'));
        let x0 = h.doc.text.text_rect.unwrap().left() - h.doc.text.hscroll;
        assert!(h.doc.text.hscroll > 100.0);
        assert_eq!(h.doc.text.cursor.col, ((p.x - x0) / cw).round() as usize);
        h.frame(vec![key(Key::Home, Modifiers::NONE)]);
        h.frame(vec![key(Key::Home, Modifiers::NONE)]);
        assert_eq!(h.doc.text.hscroll, 0.0);
        // Shift+wheel (a horizontal delta) scrolls, but not past the longest line.
        h.frame(vec![
            Event::PointerMoved(p),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(-1.0e6, 0.0),
                modifiers: Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
            },
        ]);
        for _ in 0..30 {
            h.frame(vec![]);
        }
        let r = h.doc.text.text_rect.unwrap();
        let max = (410.0 + 2.0) * cw - r.width(); // `  "a": "x…x",` plus two columns
        let hs = h.doc.text.hscroll;
        assert!(hs > 0.0 && hs <= max + 0.5, "{hs} {max}");
    }

    #[test]
    fn retest_findings() {
        let mut h = Harness::new(SAMPLE, "retest.json");
        // A click far right of a line's end puts the cursor at its end.
        let p = h.at(1, 60.0);
        h.click(p);
        assert_eq!(h.doc.text.cursor, TextPos { line: 1, col: 9 }); // `  "a": 1,`
        // Down keeps aiming for the column: row 2 `  "list": [` is 11 long, so 9 fits.
        h.frame(vec![key(Key::ArrowDown, Modifiers::NONE)]);
        assert_eq!(h.doc.text.cursor, TextPos { line: 2, col: 9 });
        h.frame(vec![key(Key::ArrowDown, Modifiers::NONE)]);
        assert_eq!(h.doc.text.cursor, TextPos { line: 3, col: 5 }); // `    {`
        h.frame(vec![key(Key::ArrowDown, Modifiers::NONE)]);
        assert_eq!(h.doc.text.cursor, TextPos { line: 4, col: 9 });

        // Fold the element, then repeated Ctrl+Shift+[ folds its parent ("list").
        let fold = Modifiers::COMMAND | Modifiers::SHIFT;
        h.frame(vec![key(Key::OpenBracket, fold)]);
        assert_eq!(h.row_text(3), "    { … },");
        h.frame(vec![key(Key::OpenBracket, fold)]);
        assert_eq!(h.row_text(2), "  \"list\": [ … ],");
        assert_eq!(h.row_text(3), "  \"z\": \"end\"");

        // A selection made elsewhere (search hit) inside the folds opens them.
        h.doc.view.selected = Some(vec![0, 1, 1, 0]);
        h.frame(vec![]);
        // (the first element stays folded: 3 lines hidden above)
        assert_eq!(h.doc.text.cursor.line, 5);
        assert_eq!(h.row_text(5), "      \"x\": 2,");

        // Ctrl+G takes the gutter's line numbers and opens a fold around the target.
        h.frame(vec![key(Key::OpenBracket, fold)]); // folds [0, 1, 1]
        h.frame(vec![key(Key::OpenBracket, fold)]); // and "list"
        h.frame(vec![key(Key::G, Modifiers::COMMAND)]);
        h.frame(vec![]);
        h.frame(vec![Event::Text("10".into())]);
        h.frame(vec![key(Key::Enter, Modifiers::NONE)]);
        h.frame(vec![]);
        assert_eq!(h.doc.text.cursor.line, 6);
        assert_eq!(h.doc.view.selected.as_deref(), Some(&[0, 1, 1, 1][..]));
    }

    #[test]
    fn hit_in_a_fold_scrolls_into_view() {
        let items: Vec<String> = (0..300).map(|i| format!("{{\"n\": {i}}}")).collect();
        let mut h = Harness::new(&format!("{{\"list\": [{}]}}", items.join(", ")), "hit.json");
        h.frame(vec![key(Key::ArrowDown, Modifiers::NONE)]);
        h.frame(vec![key(
            Key::OpenBracket,
            Modifiers::COMMAND | Modifiers::SHIFT,
        )]);
        assert_eq!(h.row_text(1), "  \"list\": [ … ]");
        // A search hit deep inside the folded list: opened, and the view scrolls to it.
        h.doc.view.selected = Some(vec![0, 0, 250]);
        h.frame(vec![]);
        h.frame(vec![]);
        let st = &h.doc.text;
        assert_eq!(st.cursor.line, 252);
        assert!(st.top > 200 && st.top <= 252, "top {}", st.top);
    }

    /// Glyphs from a fallback font (emoji, CJK) can be wider than a monospace cell: the cursor,
    /// the selection and clicks follow the glyphs, and `Col` counts UTF-16 units like VS Code.
    #[test]
    fn wide_glyphs_and_utf16_columns() {
        // `e` takes two UTF-16 units; `w` is a bundled icon, made three cells wide here like a
        // system emoji font draws an emoji.
        let (e, w) = ("\u{1F600}", egui::special_emojis::GITHUB);
        let mut h = Harness::new(
            &format!("{{\"e\": \"{e}{w}{w}x\", \"n\": 1}}"),
            "glyphs.json",
        );
        let mut defs = egui::FontDefinitions::default();
        if let Some(fd) = defs.font_data.get_mut("egui-icons") {
            Arc::make_mut(fd).tweak.scale = 3.0;
        }
        h.ctx.set_fonts(defs);
        h.l = Layout { inline: false }; // one line per member
        h.frame(vec![]);
        h.frame(vec![]);
        let row = h.row_text(1);
        assert_eq!(row, format!("  \"e\": \"{e}{w}{w}x\","));
        let (x_col, end) = (11, chars(&row));
        let font = FontId::monospace(FONT);
        let cw = h.ctx.fonts_mut(|f| f.glyph_width(&font, 'x'));
        let pal = crate::tree::palette(true);
        let vis = h.doc.text.cache.as_ref().unwrap().1.clone();
        // Column <-> x round trip on the row, and past the end of the line.
        let ctx = h.ctx.clone();
        let mut xs = Vec::new();
        let _ = ctx.run_ui(RawInput::default(), |ui| {
            let g = Galleys::new(ui, &vis, &font, &pal, cw);
            assert!(
                g.x(1, x_col) > (x_col + 2) as f32 * cw,
                "the icons are wider than a cell"
            );
            for c in 0..=end + 2 {
                assert_eq!(g.col(1, g.x(1, c)), c.min(end), "col {c}");
            }
            xs.push(g.x(1, x_col));
        });
        h.frame(vec![]); // the view's widgets again, for the pointer to hit
        // A click on the `x` after the wide glyphs puts the cursor before it.
        let r = h.doc.text.text_rect.unwrap();
        let p = Pos2::new(r.left() + xs[0] + 1.0, r.top() + 1.5 * ROW_H);
        h.click(p);
        assert_eq!(
            h.doc.text.cursor,
            TextPos {
                line: 1,
                col: x_col
            }
        );
        assert_eq!(h.doc.text.status.as_deref(), Some("Ln 2, Col 13"));
        h.frame(vec![key(Key::End, Modifiers::NONE)]);
        h.frame(vec![]);
        assert_eq!(h.doc.text.status.as_deref(), Some("Ln 2, Col 16"));
        // Selected from the indentation to the end of the line.
        h.doc.text.anchor = Some(TextPos { line: 1, col: 2 });
        h.frame(vec![]);
        assert_eq!(
            h.doc.text.status.as_deref(),
            Some("Ln 2, Col 16 (13 selected)")
        );
        // Ctrl+G with a UTF-16 column lands on the same character.
        h.frame(vec![key(Key::G, Modifiers::COMMAND)]);
        h.frame(vec![]);
        h.frame(vec![Event::Text("2:13".into())]);
        h.frame(vec![key(Key::Enter, Modifiers::NONE)]);
        h.frame(vec![]);
        assert_eq!(
            h.doc.text.cursor,
            TextPos {
                line: 1,
                col: x_col
            }
        );
        assert_eq!(h.doc.text.status.as_deref(), Some("Ln 2, Col 13"));
    }

    /// Rows `from..to` of the view as text (from the current top).
    fn rows(h: &mut Harness, from: usize, to: usize) -> Vec<String> {
        (from..to).map(|i| h.row_text(i)).collect()
    }

    /// Unsaved edits show in the text view: the lines follow every edit and its undo, a fold
    /// stays on its node when an insert moves it, and the status counts the new lines.
    #[test]
    fn edited_document_is_shown() {
        use jv_core::edit::ops::Op;
        let mut h = Harness::new(SAMPLE, "edited.json");
        let before = rows(&mut h, 0, 12);
        // Fold the second element of "list" (row 7: `    {`).
        assert_eq!(h.row_text(7), "    {");
        h.click(h.at(7, -1.0));
        assert_eq!(h.row_text(7), "    { … }");
        // Insert a new first element: the folded one is now the third.
        h.doc
            .commit(&Op::Insert {
                parent: vec![0, 1],
                at: 0,
                key: None,
                value: "{\"x\": 0}".into(),
            })
            .unwrap();
        h.frame(vec![]);
        assert_eq!(
            rows(&mut h, 0, 11),
            [
                "{",
                "  \"a\": 1,",
                "  \"list\": [",
                "    {\"x\": 0},",
                "    {",
                "      \"x\": 1,",
                "      \"y\": [1, 2]",
                "    },",
                "    { … }",
                "  ],",
                "  \"z\": \"end\"",
            ]
        );
        // A value that no longer fits on one line, and a deleted member.
        let long: Vec<String> = (0..40).map(|i| format!("{}", i * 1000)).collect();
        h.doc
            .commit(&Op::Replace {
                path: vec![0, 1, 1, 1],
                value: format!("[{}]", long.join(", ")),
            })
            .unwrap();
        h.doc.commit(&Op::Delete { path: vec![0, 0] }).unwrap();
        h.frame(vec![]);
        assert_eq!(h.row_text(1), "  \"list\": [");
        assert_eq!(h.row_text(5), "      \"y\": [");
        assert_eq!(h.row_text(6), "        0,");
        assert_eq!(h.row_text(45), "        39000");
        assert_eq!(h.row_text(46), "      ]");
        assert_eq!(h.row_text(47), "    },");
        assert_eq!(h.row_text(48), "    { … }");
        // Ctrl+End: the end of the last line (`}`), numbered in the edited document.
        h.frame(vec![key(Key::End, Modifiers::COMMAND)]);
        h.frame(vec![]);
        assert_eq!(h.doc.text.status.as_deref(), Some("Ln 55, Col 2"));
        // Everything undone: the original lines again.
        for _ in 0..3 {
            assert!(h.doc.undo_edit().is_some());
        }
        h.frame(vec![]);
        h.doc.text.unfold_all();
        h.doc.text.top = 0;
        h.frame(vec![]);
        assert_eq!(rows(&mut h, 0, 12), before);
    }

    /// Editor mode: F2 / Enter edits the cursor's node, Insert adds a sibling after it, and
    /// Delete removes a node only when its lines are selected whole.
    #[test]
    fn editor_mode_keys() {
        let mut h = Harness::new(SAMPLE, "keys.json");
        let at3 = TextPos { line: 3, col: 0 }; // `    {` of list[0]
        h.doc.text.cursor = at3;
        h.frame(vec![key(Key::F2, Modifiers::NONE)]);
        assert!(h.actions.is_empty(), "viewer mode edits nothing");
        h.editing = true;
        h.frame(vec![key(Key::F2, Modifiers::NONE)]);
        h.frame(vec![key(Key::Insert, Modifiers::NONE)]);
        h.frame(vec![key(Key::Delete, Modifiers::NONE)]);
        // Delete without a selection takes the cursor's node, like the selected row in the tree.
        assert!(matches!(
            h.actions.as_slice(),
            [TreeAction::Edit(a), TreeAction::InsertAfter(b), TreeAction::Delete(c)]
                if a == &[0, 1, 0] && b == &[0, 1, 0] && c == &[0, 1, 0]
        ));
        h.actions.clear();
        // Part of the node selected: no delete, but a reason.
        h.doc.text.anchor = Some(TextPos { line: 3, col: 4 });
        h.doc.text.cursor = TextPos { line: 6, col: 5 };
        h.frame(vec![key(Key::Delete, Modifiers::NONE)]);
        assert!(matches!(h.actions.as_slice(), [TreeAction::Notice(_)]));
        h.actions.clear();
        // From its indentation to the start of the line after its `},`: deleted.
        h.doc.text.anchor = Some(TextPos { line: 3, col: 4 });
        h.doc.text.cursor = TextPos { line: 7, col: 0 };
        h.frame(vec![key(Key::Delete, Modifiers::NONE)]);
        assert!(matches!(h.actions.as_slice(), [TreeAction::Delete(p)] if p == &[0, 1, 0]));
        h.actions.clear();
        // A scalar's line, selected to its end.
        h.doc.text.anchor = Some(TextPos { line: 1, col: 0 });
        h.doc.text.cursor = TextPos { line: 1, col: 9 };
        h.frame(vec![key(Key::Delete, Modifiers::NONE)]);
        assert!(matches!(h.actions.as_slice(), [TreeAction::Delete(p)] if p == &[0, 0]));
    }

    /// Cost of the edited text index on a big file (`JV_BIG=<file>`; an edit is made and undone,
    /// so a sidecar appears next to the file for the duration).
    #[test]
    #[ignore = "needs a big file: JV_BIG=<path>"]
    fn edited_index_cost() {
        use jv_core::edit::ops::Op;
        let Ok(path) = std::env::var("JV_BIG") else {
            return;
        };
        let t = Instant::now();
        let mut d =
            OpenDoc::open(std::path::Path::new(&path), Mode::Pread, Arc::new(|| {})).unwrap();
        while d.indexing() {
            d.pump();
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("indexed in {:?}", t.elapsed());
        let l = Layout { inline: true };
        for (i, op) in [
            Op::Replace {
                path: vec![0, 1, 5_000_000, 1],
                value: "\"renamed\"".into(),
            },
            Op::Insert {
                parent: vec![0, 1],
                at: 10,
                key: None,
                value: "{\"id\": -1, \"tags\": [1, 2, 3, 4]}".into(),
            },
            Op::Delete {
                path: vec![0, 1, 9_000_000],
            },
        ]
        .iter()
        .enumerate()
        {
            d.commit(op).unwrap();
            let t = Instant::now();
            let ix = d.text_ix();
            let took = t.elapsed();
            let TextIx::Edited(flat) = &ix else {
                panic!("no edited index")
            };
            let doc = Doc::new(&d.src, flat, &d.cfg);
            let n = doc.text_line_count(l).unwrap();
            let t = Instant::now();
            let mid = doc.text_lines(n / 2, l).take(60).count();
            eprintln!(
                "edit {i}: edited index {took:?}, {} containers, {n} lines; 60 lines from the middle in {:?} ({mid})",
                flat.containers.len(),
                t.elapsed()
            );
        }
        while d.undo_edit().is_some() {}
    }

    #[test]
    fn utf16_columns_and_goto_input() {
        let s = "a\u{1F600}b";
        assert_eq!(utf16_col(s, 0), 0);
        assert_eq!(utf16_col(s, 2), 3);
        assert_eq!(utf16_col(s, 9), 4);
        assert_eq!(char_col(s, 3), 2);
        assert_eq!(char_col(s, 2), 2); // inside the pair: after it
        assert_eq!(char_col(s, 99), 3);
        assert_eq!(parse_goto("1,234"), Some((1234, 1)));
        assert_eq!(parse_goto(" 12 : 5 "), Some((12, 5)));
        assert_eq!(parse_goto("12:"), None);
        assert_eq!(parse_goto("x"), None);
    }

    /// Breadcrumb segments that are not drawn are links for a screen reader only: a real click
    /// in the bar's corner (over the `…`) opens nothing.
    #[test]
    fn undrawn_breadcrumb_links_take_no_real_clicks() {
        use egui::accesskit::Role;
        let key = "a_rather_long_key_name_for_the_breadcrumb";
        let mut body = String::from("1");
        for _ in 0..12 {
            body = format!(r#"{{"{key}": {body}}}"#);
        }
        let mut h = Harness::new(&body, "corner.json");
        h.ctx.enable_accesskit();
        h.doc.text.cursor = TextPos { line: 12, col: 0 };
        h.frame(vec![]);
        h.frame(vec![]);
        let u = h.ak.take().expect("AccessKit update");
        let links: Vec<_> = u
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::Link)
            .map(|(_, n)| (n.label().unwrap_or_default().to_owned(), n.bounds()))
            .collect();
        let undrawn = links
            .iter()
            .filter(|l| l.0.starts_with("Folder ") && l.1.is_some_and(|b| b.width() == 0.0))
            .count();
        assert!(undrawn > 0, "folders dropped on the left: {links:?}");
        assert!(
            links.iter().filter(|l| l.0 == key).count() >= 10,
            "{links:?}"
        );

        for p in [
            Pos2::new(1.0, 1.0),
            Pos2::new(3.0, 11.0),
            Pos2::new(799.0, 1.0),
        ] {
            h.click(p);
        }
        assert!(
            !h.actions.iter().any(|a| matches!(a, TreeAction::OpenIn(_))),
            "a click in the corner opened a folder"
        );
    }

    #[test]
    fn minimap_click_and_drag_scroll() {
        let items: Vec<String> = (0..1000).map(|i| format!("{{\"n\": {i}}}")).collect();
        let mut h = Harness::new(&format!("[{}]", items.join(", ")), "minimap.json");
        h.frame(vec![]);
        let r = h
            .doc
            .text
            .minimap
            .rect
            .expect("a minimap at 800 points wide");
        assert!(r.width() >= 50.0, "{r:?}");
        // The slider shows only with the pointer over the minimap.
        assert!(!h.doc.text.minimap.slider_shown);
        h.frame(vec![Event::PointerMoved(r.center())]);
        h.frame(vec![]);
        assert!(h.doc.text.minimap.slider_shown);
        h.frame(vec![Event::PointerMoved(Pos2::new(
            r.left() - 200.0,
            r.center().y,
        ))]);
        h.frame(vec![]);
        assert!(!h.doc.text.minimap.slider_shown);
        // The lines and the structure strip come within a time budget per frame.
        let mut frames = 0;
        while !(h.doc.text.minimap.strip_done() && h.doc.text.minimap.window_done()) && frames < 500
        {
            h.frame(vec![]);
            frames += 1;
        }
        let mm = &h.doc.text.minimap;
        assert!(mm.window_done() && mm.strip_done(), "{frames} frames");
        // The cached window starts at the top and draws the brackets and keys at their columns.
        let (first, lines) = h.doc.text.minimap.cached();
        assert_eq!(first, 0);
        assert!(lines.len() > 200, "{}", lines.len());
        assert_eq!(lines[0], Some((Tok::Punct, 0, 1)));
        assert_eq!(lines[1], Some((Tok::Punct, 2, 1)));
        assert_eq!(lines[200], Some((Tok::Punct, 2, 1)));

        // A click below the slider centers the view on the line under the pointer.
        let rows = ((h.doc.text.text_rect.unwrap().height() / ROW_H).floor()) as u64;
        let y = 300.0;
        h.click(Pos2::new(r.center().x, r.top() + y));
        let line = (y / crate::minimap::ROW_H) as u64;
        let total = 1 + 1000 + 1; // short objects on one line
        let max_top = total - rows;
        // (The minimap was at the top: its line `line` is the document's.)
        assert_eq!(h.doc.text.top, line - rows / 2);
        // Dragging the slider to the bottom scrolls to the end.
        let s = Pos2::new(r.center().x, r.top() + y);
        h.press(s, true);
        for k in 1..=10 {
            let p = Pos2::new(s.x, s.y + k as f32 * 40.0);
            h.frame(vec![Event::PointerMoved(p)]);
        }
        h.press(Pos2::new(s.x, r.bottom() + 50.0), false);
        assert_eq!(h.doc.text.top, max_top);
        // Off from the context menu: the text takes the room back.
        h.doc.text.minimap.off = true;
        h.frame(vec![]);
        let wide = h.doc.text.text_rect.unwrap();
        assert!(wide.right() > r.left() + 50.0, "{wide:?}");
    }

    #[test]
    fn char_slices() {
        assert_eq!(char_slice("aé😀b", 1, 3), "é😀");
        assert_eq!(char_slice("ab", 1, 9), "b");
        assert_eq!(char_slice("ab", 5, 9), "");
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::Duration;

    /// Opens `json` from a file the way the app does by default (pread, not mmap).
    fn open(name: &str, json: &str) -> OpenDoc {
        let dir = jv_core::scratch::root().join(format!("jv-app-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, json).unwrap();
        // A process id can come back: an earlier run's sidecar would be restored.
        let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&p));
        let mut d = OpenDoc::open(&p, Mode::Pread, Arc::new(|| {})).unwrap();
        while d.indexing() {
            d.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        d
    }

    fn select_all(d: &mut OpenDoc) -> Result<String, u64> {
        d.text.anchor = Some(TextPos { line: 0, col: 0 });
        d.text.cursor = TextPos {
            line: 6,
            col: usize::MAX,
        };
        d.text_selection(Layout { inline: false }).unwrap()
    }

    /// A string longer than the on-screen token cap is copied whole.
    #[test]
    fn copy_keeps_long_strings_whole() {
        let long = "x".repeat(TOKEN_CAP * 3);
        let mut d = open(
            "long.json",
            &format!("{{\"a\": \"{long}\", \"b\": [1, 2]}}"),
        );
        let t = select_all(&mut d).unwrap();
        assert!(t.starts_with('{') && t.ends_with('}'), "{}", &t[..40]);
        assert!(t.contains(&format!("\"a\": \"{long}\",")));
        assert!(!t.contains('\u{2026}'));
    }

    /// A selection over the limit is refused (nothing half-copied), and at once: Ctrl+A, Ctrl+C on
    /// a 1 GB file used to render every line, reading each string up to the end of the file.
    #[test]
    fn copy_refuses_over_the_limit() {
        let long = "y".repeat(COPY_LIMIT + 10);
        let mut d = open(
            "huge.json",
            &format!("{{\"a\": \"{long}\", \"b\": [1, 2]}}"),
        );
        let n = select_all(&mut d).unwrap_err();
        assert!(n > COPY_LIMIT as u64, "{n}");
    }
}
