//! Raw text view: the file's real bytes, editable like a code editor. Positions are logical
//! byte offsets of the edited document; lines come from `jv_core::nav::raw` (line index over the
//! piece table), so only the rows on screen are ever read. Lines longer than `LONG_LINE` are
//! wrapped at a byte width; shorter ones scroll horizontally.

use crate::doc::OpenDoc;
use crate::tree::{Palette, TreeAction};
use eframe::egui::{
    self, Align2, Color32, Event, FontId, Galley, Key, Mesh, Modifiers, Pos2, Rect, Sense, Stroke,
    Ui, Vec2, epaint::Vertex,
};
use jv_core::edit::{EditedSource, Group};
use jv_core::nav::lines::Tok;
use jv_core::nav::raw::{PieceLines, RawText, Row, Rows, lex, row_of_offset, rows_from};
use std::sync::Arc;

const ROW_H: f32 = 18.0;
const FONT: f32 = 13.0;
const SCROLLBAR_W: f32 = 12.0;
const GUTTER_PAD: f32 = 10.0;

/// What the current typing run is made of: a new kind starts a new undo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunKind {
    Type,
    Delete,
}

/// Cache key of the line index: edit version, index progress.
type LinesKey = (u64, u64, bool);

#[derive(Default)]
pub struct RawState {
    /// Caret and the other end of the selection (logical byte offsets).
    pub caret: u64,
    pub anchor: Option<u64>,
    /// First row on screen.
    pub top: u64,
    frac: f32,
    hscroll: f32,
    /// Column that vertical moves aim for.
    goal: Option<usize>,
    lines: Option<(LinesKey, Option<Arc<PieceLines>>)>,
    rows: Option<((LinesKey, u64), Rows)>,
    next_group: u64,
    run: Option<(RunKind, u64)>,
    drag: bool,
    /// (edit version, top undo seq, top redo seq) last seen: a change by someone else (undo /
    /// redo from the app) moves the caret to it.
    seen: Option<(u64, u64, Option<u64>)>,
    /// Where the text was drawn last frame (tests aim the pointer with it).
    pub text_rect: Option<Rect>,
    /// Status bar text (`Ln …, Col …`).
    pub status: Option<String>,
    /// This frame's work, when it handled input: (inputs, edit, line index, paint) in µs.
    timing: Option<(usize, u128, u128, u128)>,
    /// The search hits' rows, for their ticks on the scrollbar.
    pub(crate) hit_marks: crate::search_marks::HitMarks,
    /// Minimap of the rows, like the formatted view's.
    pub(crate) minimap: crate::minimap::Minimap,
    /// The node selected elsewhere (tree, formatted view, jq) that the caret was put on.
    synced: Option<Vec<u64>>,
    /// A search hit to select: (offset, length).
    pub(crate) hit: Option<(u64, u64)>,
    /// The caret position whose node was last made the selected one (for the other views).
    published: Option<u64>,
}

impl RawState {
    pub fn selection(&self) -> Option<(u64, u64)> {
        self.anchor
            .filter(|&a| a != self.caret)
            .map(|a| (a.min(self.caret), a.max(self.caret)))
    }

    fn move_to(&mut self, off: u64, extend: bool) {
        if extend {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = off;
        self.run = None;
    }

    fn group(&mut self, kind: RunKind, fresh: bool) -> Group {
        match self.run {
            Some((k, g)) if k == kind && !fresh => Group::Typing(g),
            _ => {
                self.next_group += 1;
                self.run = Some((kind, self.next_group));
                Group::Typing(self.next_group)
            }
        }
    }
}

/// One input the view handles.
enum In {
    Text(String),
    Paste(String),
    Copy,
    Cut,
    Key(Key, Modifiers),
}

/// Ctrl (Option on macOS) with an arrow or Backspace / Delete: by word.
fn word_mod(m: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.alt && !m.command
    } else {
        m.command && !m.alt
    }
}

fn handled(key: Key, m: Modifiers) -> bool {
    use Key::*;
    match key {
        // Alt+Up / Down move the lines, with Shift they copy them.
        ArrowUp | ArrowDown => !m.alt || !m.command,
        ArrowLeft | ArrowRight => !m.alt || word_mod(m),
        Home | End | PageUp | PageDown => !m.alt,
        Backspace | Delete => (!m.alt && !m.command) || word_mod(m),
        Enter => !m.alt && !m.command,
        Tab => !m.alt && !m.command,
        A => m.command && !m.shift && !m.alt,
        Escape => m.is_none(),
        _ => false,
    }
}

/// Largest text a line or selection command rewrites (it goes into the add buffer).
const REWRITE_LIMIT: u64 = 16 * 1024 * 1024;

/// How far word moves look (a word longer than this is crossed in steps).
const WORD_WINDOW: u64 = 4096;

/// Word classes, as VS Code's default word separators draw them: blanks, separators, word
/// characters (any non-ASCII byte counts as a word character), line breaks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Blank,
    Sep,
    Word,
    Eol,
}

fn class(b: u8) -> Class {
    match b {
        b' ' | b'\t' => Class::Blank,
        b'\r' | b'\n' => Class::Eol,
        b'`' | b'~' | b'!' | b'@' | b'#' | b'$' | b'%' | b'^' | b'&' | b'*' | b'(' | b')'
        | b'-' | b'=' | b'+' | b'[' | b'{' | b']' | b'}' | b'\\' | b'|' | b';' | b':' | b'\''
        | b'"' | b',' | b'.' | b'<' | b'>' | b'/' | b'?' => Class::Sep,
        _ => Class::Word,
    }
}

/// Ctrl+Right: to the end of the next word (or run of separators); a line break is a stop.
fn word_right(src: &EditedSource, off: u64) -> u64 {
    let len = src.len();
    if off >= len {
        return len;
    }
    let b = src.read_range(off, (off + WORD_WINDOW).min(len));
    if b.first().is_some_and(|&c| class(c) == Class::Eol) {
        return next_char(src, off);
    }
    let mut i = b.iter().take_while(|&&c| class(c) == Class::Blank).count();
    if let Some(&c) = b.get(i)
        && class(c) != Class::Eol
    {
        let k = class(c);
        i += b.iter().skip(i).take_while(|&&c| class(c) == k).count();
    }
    off + i as u64
}

/// Ctrl+Left: to the start of the previous word (or run of separators); a line break is a stop.
fn word_left(src: &EditedSource, off: u64) -> u64 {
    if off == 0 {
        return 0;
    }
    let from = off.saturating_sub(WORD_WINDOW);
    let b = src.read_range(from, off);
    if b.last().is_some_and(|&c| class(c) == Class::Eol) {
        return prev_char(src, off);
    }
    let mut i = b.len()
        - b.iter()
            .rev()
            .take_while(|&&c| class(c) == Class::Blank)
            .count();
    if let Some(&c) = i.checked_sub(1).and_then(|j| b.get(j))
        && class(c) != Class::Eol
    {
        let k = class(c);
        i -= b
            .iter()
            .take(i)
            .rev()
            .take_while(|&&c| class(c) == k)
            .count();
    }
    from + i as u64
}

/// The closing half of a pair that typing over a selection wraps it in (JSON's pairs).
fn surround(t: &str) -> Option<&'static str> {
    match t {
        "\"" => Some("\""),
        "[" => Some("]"),
        "{" => Some("}"),
        _ => None,
    }
}

/// Characters of a row's bytes: (byte offset, char shown). Invalid UTF-8 is one replacement
/// cell per byte; control characters show as `·`.
fn cells(bytes: &[u8]) -> Vec<(u32, char)> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0u32;
    for chunk in bytes.utf8_chunks() {
        for (i, c) in chunk.valid().char_indices() {
            let shown = if c == '\t' {
                ' '
            } else if c.is_control() {
                '·'
            } else {
                c
            };
            out.push((at + i as u32, shown));
        }
        at += chunk.valid().len() as u32;
        for _ in chunk.invalid() {
            out.push((at, '\u{FFFD}'));
            at += 1;
        }
    }
    out
}

/// Bytes of a row read for its minimap line (more would be past the minimap's edge).
const MINI_BYTES: u64 = 512;

/// `n` rows from row `first` as minimap lines, colored like the text.
fn mini_rows(
    src: &EditedSource,
    text: RawText<'_>,
    rows: &Rows,
    first: u64,
    n: usize,
) -> Vec<crate::minimap::MiniLine> {
    let mut out = Vec::with_capacity(n);
    let mut in_string = false;
    let mut prev_line = None;
    for row in rows_from(text, rows, first).take(n) {
        if row.k == 0 || prev_line != Some(row.line) {
            in_string = false;
        }
        prev_line = Some(row.line);
        let end = content_end(src, &row).min(row.start + MINI_BYTES);
        let bytes = src.read_range(row.start, end);
        let (spans, open) = lex(&bytes, in_string);
        in_string = open;
        let mut m = crate::minimap::MiniLine::default();
        let mut si = 0usize;
        for (col, (o, c)) in cells(&bytes).into_iter().enumerate() {
            let o = o as usize;
            while spans.get(si).is_some_and(|s| s.1.end <= o) {
                si += 1;
            }
            let t = match spans.get(si) {
                Some((t, r)) if r.start <= o => *t,
                _ => Tok::Punct,
            };
            if !m.push(t, col, c) {
                break;
            }
        }
        out.push(m);
    }
    out
}

/// End of the row's visible content: a line's last row stops before a `\r` of its `\r\n`.
fn content_end(src: &EditedSource, row: &Row) -> u64 {
    if row.last
        && row.end > row.start
        && row.end == row.line_end
        && src.read_range(row.end - 1, row.end).first() == Some(&b'\r')
    {
        row.end - 1
    } else {
        row.end
    }
}

fn row_cells(src: &EditedSource, row: &Row) -> (Vec<(u32, char)>, u64) {
    let end = content_end(src, row);
    (cells(&src.read_range(row.start, end)), end)
}

/// Column of offset `off` in `row`.
fn col_of(src: &EditedSource, row: &Row, off: u64) -> usize {
    let (c, _) = row_cells(src, row);
    let rel = off.saturating_sub(row.start);
    c.partition_point(|&(b, _)| u64::from(b) < rel)
}

/// Offset at column `col` of `row` (past its end: its content end).
fn off_at(src: &EditedSource, row: &Row, col: usize) -> u64 {
    let (c, end) = row_cells(src, row);
    match c.get(col) {
        Some(&(b, _)) => row.start + u64::from(b),
        None if row.last => end,
        // A wrapped row continues on the next one: its end is the next row's start.
        None => c
            .last()
            .map_or(row.start, |&(b, _)| row.start + u64::from(b)),
    }
}

/// The next character boundary after `off` (`\r\n` is one step).
fn next_char(src: &EditedSource, off: u64) -> u64 {
    let len = src.len();
    if off >= len {
        return len;
    }
    let b = src.read_range(off, (off + 4).min(len));
    if b.starts_with(b"\r\n") {
        return off + 2;
    }
    let cont = b.iter().skip(1).take_while(|&&c| c & 0xC0 == 0x80).count();
    let lead = b.first().copied().unwrap_or(0);
    let want = match lead {
        0xC0..=0xDF => 1,
        0xE0..=0xEF => 2,
        0xF0..=0xF7 => 3,
        _ => 0,
    };
    off + 1 + cont.min(want) as u64
}

/// The character boundary before `off` (`\r\n` is one step).
fn prev_char(src: &EditedSource, off: u64) -> u64 {
    if off == 0 {
        return 0;
    }
    let from = off.saturating_sub(4);
    let b = src.read_range(from, off);
    let mut i = b.len();
    let mut steps = 0;
    while i > 1 && steps < 3 && b.get(i - 1).is_some_and(|&c| c & 0xC0 == 0x80) {
        i -= 1;
        steps += 1;
    }
    let mut p = from + i as u64 - 1;
    if b.get(i - 1) == Some(&b'\n') && p > 0 && src.read_range(p - 1, p).first() == Some(&b'\r') {
        p -= 1;
    }
    p
}

fn color_of(t: Tok, pal: &Palette) -> Color32 {
    match t {
        Tok::Key => pal.key,
        Tok::Str => pal.string,
        Tok::Num => pal.number,
        Tok::Lit => pal.literal,
        Tok::Punct | Tok::More => pal.text,
        Tok::Invalid => pal.error,
    }
}

impl OpenDoc {
    fn raw_lines_key(&self) -> LinesKey {
        (
            self.src.map.version,
            self.skel.indexed_until,
            self.skel.complete,
        )
    }

    /// Brings the line index and the row layout up to date. `false`: the document has edits but
    /// its lines are not known yet (indexing still running).
    fn raw_prepare(&mut self, wb: u64) -> bool {
        let key = self.raw_lines_key();
        if self.raw.lines.as_ref().is_none_or(|l| l.0 != key) {
            let pl = if self.src.map.pieces.is_identity() {
                None
            } else {
                match PieceLines::build(&self.src, &self.skel) {
                    Some(p) => Some(Arc::new(p)),
                    None => {
                        self.raw.lines = None;
                        self.raw.rows = None;
                        return false;
                    }
                }
            };
            self.raw.lines = Some((key, pl));
        }
        if self.raw.rows.as_ref().is_none_or(|r| r.0 != (key, wb)) {
            let rows = Rows::new(&self.raw_text(), wb);
            self.raw.rows = Some(((key, wb), rows));
        }
        true
    }

    fn raw_text(&self) -> RawText<'_> {
        let pl = self.raw.lines.as_ref().and_then(|l| l.1.as_deref());
        RawText::new(&self.src, &self.skel, pl)
    }

    /// The row at row number `r` (clamped to the document).
    fn raw_row(&self, r: u64) -> Option<Row> {
        let rows = &self.raw.rows.as_ref()?.1;
        let r = r.min(rows.total().saturating_sub(1));
        rows_from(self.raw_text(), rows, r).next()
    }

    /// The search hits as ticks on the scrollbar track `rect` (`total` rows). A hit's row
    /// comes from the line index, so they are cheap here.
    fn raw_hit_ticks(
        &mut self,
        ui: &Ui,
        rect: Rect,
        total: u64,
        hits: crate::search_marks::Hits<'_>,
    ) {
        if hits.hidden || (hits.all.is_empty() && self.raw.hit_marks.is_empty()) {
            return;
        }
        let map = &self.src.map;
        let wb = self.raw.rows.as_ref().map_or(0, |r| r.0.1);
        let key = (hits.search, map.version, map.add.len(), wb, true);
        let track = crate::search_marks::Track {
            total,
            height: rect.height(),
        };
        let mut marks = std::mem::take(&mut self.raw.hit_marks);
        let done = marks.update(hits, key, self.skel.indexed_until, track, |off, _| {
            self.raw_row_of(off).map(|r| (r, ()))
        });
        if !done {
            ui.ctx().request_repaint();
        }
        marks.paint(ui, rect, total, hits.current);
        self.raw.hit_marks = marks;
    }

    /// The minimap (`hovered` given) or the structure strip in the scrollbar (`strip` given).
    fn raw_minimap(
        &mut self,
        ui: &Ui,
        pal: &Palette,
        view_rows: u64,
        hovered: Option<bool>,
        strip: Option<Rect>,
    ) {
        let mut mm = std::mem::take(&mut self.raw.minimap);
        if let Some(((_, wb), rows)) = self.raw.rows.as_ref() {
            let total = rows.total();
            // The edits (in place, see the minimap), the wrap width, and not the formatted view.
            let map = &self.src.map;
            let key = (map.version.wrapping_shl(24) ^ map.add.len() as u64, *wb, 2);
            let indexing = !self.skel.complete;
            let mut lines = |v, n| mini_rows(&self.src, self.raw_text(), rows, v, n);
            if let Some(h) = hovered {
                let cursor = self.raw_row_of(self.raw.caret).unwrap_or(u64::MAX);
                let top = self.raw.top;
                mm.paint(
                    ui, &mut lines, key, indexing, pal, top, view_rows, total, cursor, h,
                );
            }
            if let Some(r) = strip {
                mm.paint_strip(ui, r, &mut lines, key, indexing, pal, total);
            }
        }
        self.raw.minimap = mm;
    }

    fn raw_row_of(&self, off: u64) -> Option<u64> {
        let rows = &self.raw.rows.as_ref()?.1;
        row_of_offset(&self.raw_text(), rows, off)
    }

    /// The selected bytes for the clipboard; `Err(bytes)` above the clipboard limit.
    pub fn raw_selection_text(&self) -> Option<Result<String, u64>> {
        let (a, b) = self.raw.selection()?;
        if b - a > crate::doc::CLIPBOARD_LIMIT {
            return Some(Err(b - a));
        }
        Some(Ok(
            String::from_utf8_lossy(&self.src.read_range(a, b)).into_owned()
        ))
    }

    /// Replaces the selection (or inserts at the caret) through the journaled text edit.
    fn raw_edit(
        &mut self,
        at: u64,
        remove: u64,
        bytes: &[u8],
        group: Group,
        actions: &mut Vec<TreeAction>,
    ) -> bool {
        if !self.skel.complete {
            actions.push(TreeAction::Notice(
                "The text can be edited once indexing has finished".into(),
            ));
            return false;
        }
        match self.commit_text(at, remove, bytes, group) {
            Ok(ch) => {
                self.raw.caret = ch.at + ch.inserted;
                self.raw.anchor = None;
                self.raw.goal = None;
                self.raw.seen = Some(self.raw_seen());
                true
            }
            Err(e) => {
                self.raw.run = None;
                actions.push(TreeAction::Notice(format!("Cannot edit: {e}")));
                false
            }
        }
    }

    fn raw_seen(&self) -> (u64, u64, Option<u64>) {
        let m = &self.src.map;
        (
            m.version,
            m.applied().last().map_or(0, |t| t.seq),
            m.last_undone().map(|t| t.seq),
        )
    }

    /// An undo / redo made elsewhere: put the caret on what it changed. `true`: it moved.
    fn raw_follow_external(&mut self) -> bool {
        let now = self.raw_seen();
        let Some(was) = self.raw.seen.replace(now) else {
            return false;
        };
        if was.0 == now.0 {
            return false;
        }
        self.raw.run = None;
        self.raw.goal = None;
        let m = &self.src.map;
        let undone = now.2.is_some() && now.2 == Some(was.1);
        let redone = now.1 != 0 && was.2 == Some(now.1);
        let pick = if undone {
            m.last_undone().and_then(|t| {
                let s = t.splices.last()?;
                Some((s.at, s.at + s.removed_len()))
            })
        } else if redone {
            m.applied().last().and_then(|t| {
                let s = t.splices.last()?;
                Some((s.at + s.inserted_len(), s.at + s.inserted_len()))
            })
        } else {
            None
        };
        let len = self.src.len();
        match pick {
            Some((a, b)) => {
                self.raw.caret = b.min(len);
                self.raw.anchor = (a < b).then_some(a.min(len));
            }
            None => {
                self.raw.caret = self.raw.caret.min(len);
                self.raw.anchor = self.raw.anchor.map(|a| a.min(len));
            }
        }
        pick.is_some()
    }

    /// Draws the raw text view and handles its input.
    pub fn show_raw(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        keyboard: bool,
        hits: crate::search_marks::Hits<'_>,
    ) -> Vec<TreeAction> {
        let mut actions = Vec::new();
        let full = ui.available_rect_before_wrap();
        let font = FontId::monospace(FONT);
        let cw = ui.ctx().fonts_mut(|f| f.glyph_width(&font, 'x')).max(1.0);
        let digits = (self.src.len() / 40 + 1).to_string().len().max(3) as f32;
        let gutter_w = digits * cw + GUTTER_PAD;
        let mm_w = self
            .raw
            .minimap
            .width(full.width() - gutter_w - SCROLLBAR_W);
        let text_rect = Rect::from_min_max(
            Pos2::new(full.min.x + gutter_w, full.min.y),
            Pos2::new(full.max.x - SCROLLBAR_W - mm_w, full.max.y),
        );
        let mm_rect = Rect::from_min_max(
            Pos2::new(text_rect.right(), full.min.y),
            Pos2::new(full.max.x - SCROLLBAR_W, full.max.y),
        );
        let sb_rect = Rect::from_min_max(Pos2::new(full.max.x - SCROLLBAR_W, full.min.y), full.max);
        self.raw.text_rect = Some(text_rect);
        // A fixed id: a banner appearing above the view after the first edit must not move the
        // keyboard focus off it (an automatic id would change with the widgets before it).
        let area = Rect::from_min_max(full.min, text_rect.max);
        ui.allocate_rect(area, Sense::hover());
        let resp = ui.interact(
            area,
            ui.scope_id().with("jv-raw-text"),
            Sense::click_and_drag(),
        );
        crate::a11y::hold_focus(ui, resp.id, keyboard);
        // The text cursor says this text takes typing (the formatted view keeps the arrow).
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
        // Tab indents here, like in an editor; it does not move the focus on.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resp.id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: false,
                },
            );
        });
        let sb = ui.interact(
            sb_rect,
            ui.scope_id().with("jv-raw-sb"),
            Sense::click_and_drag(),
        );
        let ncols = ((text_rect.width() / cw).floor() as u64).max(16);
        let full_rows = ((text_rect.height() / ROW_H).floor() as u64).max(1);
        let t_prep = std::time::Instant::now();
        let ready = self.raw_prepare(ncols);
        let mut prep_us = t_prep.elapsed().as_micros();
        if !ready {
            self.raw.status = None;
            ui.painter().text(
                full.center(),
                Align2::CENTER_CENTER,
                "Indexing…",
                FontId::proportional(14.0),
                pal.dim,
            );
            return actions;
        }
        let followed = self.raw_follow_external();
        let len = self.src.len();
        self.raw.caret = self.raw.caret.min(len);

        // Scrolling: wheel, scrollbar.
        let total = self.raw.rows.as_ref().map_or(1, |r| r.1.total());
        let max_top = total.saturating_sub(full_rows);
        let synced = self.raw_sync_selection(full_rows, max_top);
        let (mm_top, mm) = if mm_w > 0.0 {
            let (t, r) = self
                .raw
                .minimap
                .interact(ui, mm_rect, self.raw.top, full_rows, total);
            (t, Some(r))
        } else {
            (None, None)
        };
        if resp.hovered() || mm.as_ref().is_some_and(|m| m.hovered()) {
            let (dx, dy, shift) = ui.input(|i| {
                (
                    i.smooth_scroll_delta.x,
                    i.smooth_scroll_delta.y,
                    i.modifiers.shift,
                )
            });
            let (dx, dy) = if shift && dx == 0.0 {
                (dy, 0.0)
            } else {
                (dx, dy)
            };
            if dy != 0.0 {
                let pos = self.raw.top as f32 + self.raw.frac - dy / ROW_H;
                let pos = pos.clamp(0.0, max_top as f32);
                self.raw.top = pos.floor() as u64;
                self.raw.frac = pos - pos.floor();
            }
            if dx != 0.0 {
                self.raw.hscroll = (self.raw.hscroll - dx).max(0.0);
            }
        }
        if (sb.dragged() || sb.clicked())
            && let Some(p) = sb.interact_pointer_pos()
        {
            let t = ((p.y - sb_rect.top()) / sb_rect.height()).clamp(0.0, 1.0);
            self.raw.top = ((t * total as f32) as u64).min(max_top);
            self.raw.frac = 0.0;
        }
        if let Some(t) = mm_top {
            self.raw.top = t;
            self.raw.frac = 0.0;
        }

        // Mouse: place the caret, drag a selection.
        let rows_on_screen = |d: &Self| -> Vec<Row> {
            match d.raw.rows.as_ref() {
                Some((_, rows)) => rows_from(d.raw_text(), rows, d.raw.top)
                    .take(full_rows as usize + 2)
                    .collect(),
                None => Vec::new(),
            }
        };
        let off_at_pos = |d: &Self, vis: &[Row], p: Pos2| -> Option<u64> {
            let i = ((p.y - text_rect.top()) / ROW_H + d.raw.frac)
                .floor()
                .max(0.0) as usize;
            let row = vis.get(i).or(vis.last())?;
            let col = ((p.x - text_rect.left() + d.raw.hscroll) / cw)
                .round()
                .max(0.0) as usize;
            Some(off_at(&d.src, row, col))
        };
        let (pressed, down, shift_held) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.modifiers.shift,
            )
        });
        if pressed && resp.hovered() {
            resp.request_focus();
            let vis = rows_on_screen(self);
            if let Some(off) = ui
                .input(|i| i.pointer.interact_pos())
                .and_then(|p| off_at_pos(self, &vis, p))
            {
                self.raw.move_to(off, shift_held);
                if !shift_held {
                    self.raw.anchor = Some(off);
                }
                self.raw.goal = None;
                self.raw.drag = true;
            }
        } else if self.raw.drag && down {
            let vis = rows_on_screen(self);
            if let Some(off) = ui
                .input(|i| i.pointer.interact_pos())
                .and_then(|p| off_at_pos(self, &vis, p))
            {
                self.raw.caret = off;
            }
        } else if self.raw.drag {
            self.raw.drag = false;
        }

        // Keyboard and text input.
        // Like the formatted view: the keys are ours whenever no text field has them (a toolbar
        // button keeping the focus after a click must not take typing away).
        let focused = keyboard;
        let inputs: Vec<In> = if focused {
            ui.input_mut(|i| {
                let mut out = Vec::new();
                i.events.retain(|e| match e {
                    Event::Text(t) => {
                        out.push(In::Text(t.clone()));
                        false
                    }
                    Event::Paste(t) => {
                        out.push(In::Paste(t.clone()));
                        false
                    }
                    Event::Copy => {
                        out.push(In::Copy);
                        false
                    }
                    Event::Cut => {
                        out.push(In::Cut);
                        false
                    }
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } if handled(*key, *modifiers) => {
                        out.push(In::Key(*key, *modifiers));
                        false
                    }
                    Event::Key {
                        key,
                        pressed: false,
                        modifiers,
                        ..
                    } if handled(*key, *modifiers) => false,
                    _ => true,
                });
                out
            })
        } else {
            Vec::new()
        };
        let mut moved = followed || synced;
        let n_inputs = inputs.len();
        let mut edit_us = 0u128;
        for input in inputs {
            let t = std::time::Instant::now();
            moved |= self.raw_input(input, full_rows, &mut actions, ui.ctx());
            edit_us += t.elapsed().as_micros();
            let t = std::time::Instant::now();
            self.raw_prepare(ncols);
            prep_us += t.elapsed().as_micros();
        }
        if moved {
            self.raw_reveal(full_rows, text_rect.width(), cw);
        }

        // Paint.
        let t_paint = std::time::Instant::now();
        let painter = ui.painter_at(full);
        let vis = rows_on_screen(self);
        let caret = self.raw.caret;
        let sel = self.raw.selection();
        let col0 = (self.raw.hscroll / cw).floor() as usize;
        let x0 = text_rect.left() - (self.raw.hscroll - col0 as f32 * cw);
        let mut in_string = false;
        let mut prev_line = None;
        let mut caret_col = None;
        let mut glyphs: std::collections::HashMap<char, Arc<Galley>> = Default::default();
        let mut text = Mesh::default();
        let ppp = ui.ctx().pixels_per_point();
        let snap = |v: f32| (v * ppp).round() / ppp;
        for (i, row) in vis.iter().enumerate() {
            let y = text_rect.top() + (i as f32 - self.raw.frac) * ROW_H;
            if y > full.bottom() {
                break;
            }
            if row.k == 0 {
                in_string = false;
                painter.text(
                    Pos2::new(full.left() + gutter_w - GUTTER_PAD / 2.0, y + ROW_H / 2.0),
                    Align2::RIGHT_CENTER,
                    (row.line + 1).to_string(),
                    font.clone(),
                    pal.dim,
                );
            } else if prev_line != Some(row.line) {
                in_string = false;
            }
            prev_line = Some(row.line);
            let end = content_end(&self.src, row);
            let bytes = self.src.read_range(row.start, end);
            let cs = cells(&bytes);
            let (spans, open) = lex(&bytes, in_string);
            in_string = open;
            // Selection background (the line break counts as one cell past the end).
            if let Some((a, b)) = sel {
                let row_end = if row.last { row.line_end + 1 } else { row.end };
                if a < row_end && b > row.start {
                    let ca = cs.partition_point(|&(o, _)| row.start + u64::from(o) < a);
                    let cb = cs.partition_point(|&(o, _)| row.start + u64::from(o) < b);
                    let extra = if row.last && b > end { 1 } else { 0 };
                    let xa = x0 + (ca as f32 - col0 as f32) * cw;
                    let xb = x0 + ((cb + extra) as f32 - col0 as f32) * cw;
                    let r = Rect::from_min_max(
                        Pos2::new(xa.max(text_rect.left()), y),
                        Pos2::new(xb.min(text_rect.right()), y + ROW_H),
                    );
                    if r.width() > 0.0 {
                        painter.rect_filled(r, 0.0, pal.selected);
                    }
                }
            }
            let mut si = 0usize;
            // Text: only the columns on screen, one cell per column. Each glyph is laid out once
            // per frame (an egui cache hit after the first) and copied into one mesh: laying
            // out every fresh row after a jump cost ~150 µs a row.
            for (k, &(o, c)) in cs.iter().skip(col0).take(ncols as usize + 2).enumerate() {
                if c == ' ' {
                    continue;
                }
                let o = o as usize;
                while spans.get(si).is_some_and(|s| s.1.end <= o) {
                    si += 1;
                }
                let color = match spans.get(si) {
                    Some((t, r)) if r.start <= o => color_of(*t, pal),
                    _ => pal.text,
                };
                let g = glyphs.entry(c).or_insert_with(|| {
                    painter.layout_no_wrap(c.to_string(), font.clone(), Color32::WHITE)
                });
                let at = Vec2::new(
                    snap(x0 + k as f32 * cw),
                    snap(y + (ROW_H - g.size().y) / 2.0),
                );
                for pr in &g.rows {
                    let m = &pr.row.visuals.mesh;
                    // Glyphs live in the font atlas (one texture).
                    text.texture_id = m.texture_id;
                    let base = text.vertices.len() as u32;
                    let off = at + pr.pos.to_vec2();
                    text.vertices.extend(m.vertices.iter().map(|v| Vertex {
                        pos: v.pos + off,
                        uv: v.uv,
                        color,
                    }));
                    text.indices.extend(m.indices.iter().map(|i| base + i));
                }
            }
            // Caret: on this row if it lies in it (a wrapped row's end belongs to the next).
            let here =
                caret >= row.start && (caret < row.end || (row.last && caret <= row.line_end));
            if here && caret_col.is_none() {
                let col = cs.partition_point(|&(o, _)| row.start + u64::from(o) < caret);
                caret_col = Some((row.line, col));
                let x = x0 + (col as f32 - col0 as f32) * cw;
                if focused && x >= text_rect.left() - 1.0 && x <= text_rect.right() {
                    painter.line_segment(
                        [Pos2::new(x, y + 1.0), Pos2::new(x, y + ROW_H - 1.0)],
                        Stroke::new(1.5, pal.text),
                    );
                }
            }
        }
        if !text.is_empty() {
            // Galley meshes keep atlas texels (the tessellator normalizes them); the atlas may
            // have grown for this frame's new glyphs, so its size is read after the layouts.
            let [w, h] = ui.ctx().fonts(|f| f.font_image_size());
            let n = Vec2::new(1.0 / w.max(1) as f32, 1.0 / h.max(1) as f32);
            for v in &mut text.vertices {
                v.uv = Pos2::new(v.uv.x * n.x, v.uv.y * n.y);
            }
            painter.add(text);
        }
        if let Some(r) = &mm {
            self.raw_minimap(ui, pal, full_rows, Some(r.hovered()), None);
        }
        // Scrollbar: the structure strip, the thumb.
        if total > full_rows {
            self.raw_minimap(ui, pal, full_rows, None, Some(sb_rect));
        }
        if total > full_rows {
            let h = (sb_rect.height() * full_rows as f32 / total as f32).max(16.0);
            let t = self.raw.top as f32 / max_top.max(1) as f32;
            let y = sb_rect.top() + t * (sb_rect.height() - h);
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(sb_rect.left() + 2.0, y),
                    Vec2::new(SCROLLBAR_W - 4.0, h),
                ),
                3.0,
                pal.dim.gamma_multiply(0.5),
            );
        }
        self.raw_hit_ticks(ui, sb_rect, total, hits);
        self.raw_publish_caret();
        resp.context_menu(|ui| {
            let label = if self.raw.minimap.off {
                "Show minimap"
            } else {
                "Hide minimap"
            };
            if ui.button(label).clicked() {
                self.raw.minimap.off = !self.raw.minimap.off;
                ui.close();
            }
        });
        if n_inputs > 0 || moved {
            self.raw.timing = Some((n_inputs, edit_us, prep_us, t_paint.elapsed().as_micros()));
        }
        self.raw.status = Some(match caret_col {
            Some((line, col)) => {
                let mut s = format!("Ln {}, Col {}", line + 1, col + 1);
                if let Some((a, b)) = sel {
                    s.push_str(&format!(" ({} selected)", b - a));
                }
                s
            }
            // Off screen (scrolled away): the line from the index, no column.
            None => self
                .raw_text()
                .line_of(caret)
                .map_or_else(String::new, |l| format!("Ln {}", l + 1)),
        });
        actions
    }

    /// A search hit, or a node selected in another view: the caret goes there, centered when
    /// off screen. `true` if it moved.
    fn raw_sync_selection(&mut self, full_rows: u64, max_top: u64) -> bool {
        let len = self.src.len();
        if let Some((off, n)) = self.raw.hit.take() {
            let off = off.min(len);
            self.raw.anchor = Some(off);
            self.raw.caret = (off + n).min(len);
        } else if self.view.selected != self.raw.synced {
            self.raw.synced = self.view.selected.clone();
            let Some(start) = self
                .raw
                .synced
                .as_ref()
                .and_then(|p| self.doc().resolve(p))
                .and_then(|v| v.last().map(|c| c.start))
            else {
                return false;
            };
            self.raw.caret = start.min(len);
            self.raw.anchor = None;
            self.raw.published = Some(self.raw.caret);
        } else {
            return false;
        }
        self.raw.synced = self.view.selected.clone();
        self.raw.goal = None;
        if let Some(r) = self.raw_row_of(self.raw.caret)
            && (r < self.raw.top || r >= self.raw.top + full_rows)
        {
            self.raw.top = r.saturating_sub(full_rows / 2).min(max_top);
            self.raw.frac = 0.0;
        }
        true
    }

    /// The caret moved here: its node becomes the selected one, so the tree and the formatted
    /// view open at it.
    fn raw_publish_caret(&mut self) {
        let caret = self.raw.caret;
        if self.raw.published == Some(caret) {
            return;
        }
        self.raw.published = Some(caret);
        let path: Vec<u64> = self.doc().locate(caret).iter().map(|c| c.ordinal).collect();
        if !path.is_empty() {
            self.view.selected = Some(path);
            self.raw.synced = self.view.selected.clone();
        }
    }

    /// Keeps the caret on screen.
    fn raw_reveal(&mut self, full_rows: u64, width: f32, cw: f32) {
        let Some(r) = self.raw_row_of(self.raw.caret) else {
            return;
        };
        if r < self.raw.top {
            self.raw.top = r;
            self.raw.frac = 0.0;
        } else if r >= self.raw.top + full_rows {
            self.raw.top = r + 1 - full_rows;
            self.raw.frac = 0.0;
        }
        if let Some(row) = self.raw_row(r) {
            let x = col_of(&self.src, &row, self.raw.caret) as f32 * cw;
            if x < self.raw.hscroll {
                self.raw.hscroll = (x - 4.0 * cw).max(0.0);
            } else if x > self.raw.hscroll + width - 2.0 * cw {
                self.raw.hscroll = x - width + 4.0 * cw;
            }
        }
    }

    /// One input; `true` if the caret moved (to be revealed).
    fn raw_input(
        &mut self,
        input: In,
        page: u64,
        actions: &mut Vec<TreeAction>,
        ctx: &egui::Context,
    ) -> bool {
        let caret = self.raw.caret;
        let sel = self.raw.selection();
        let len = self.src.len();
        match input {
            In::Text(t) => {
                if t.is_empty() || t.chars().any(char::is_control) {
                    return false;
                }
                // A quote or bracket typed over a selection wraps it (the text stays selected).
                if let (Some((a, b)), Some(close)) = (sel, surround(&t))
                    && b - a <= REWRITE_LIMIT
                {
                    let mut out = Vec::with_capacity((b - a) as usize + 2);
                    out.extend_from_slice(t.as_bytes());
                    out.extend_from_slice(&self.src.read_range(a, b));
                    out.extend_from_slice(close.as_bytes());
                    let (s, e) = (a + t.len() as u64, b + t.len() as u64);
                    let (an, ca) = if self.raw.caret < b { (e, s) } else { (s, e) };
                    return self.raw_replace(a, b - a, &out, (an, ca), actions);
                }
                let (at, rem) = sel.map_or((caret, 0), |(a, b)| (a, b - a));
                let g = self.raw.group(RunKind::Type, sel.is_some());
                self.raw_edit(at, rem, t.as_bytes(), g, actions)
            }
            In::Paste(t) => {
                let (at, rem) = sel.map_or((caret, 0), |(a, b)| (a, b - a));
                self.raw.run = None;
                self.raw_edit(at, rem, t.as_bytes(), Group::New, actions)
            }
            In::Copy | In::Cut => {
                match self.raw_selection_text() {
                    Some(Ok(t)) => {
                        let n = t.len();
                        ctx.copy_text(t);
                        if matches!(input, In::Cut) {
                            if let Some((a, b)) = sel {
                                self.raw.run = None;
                                return self.raw_edit(a, b - a, b"", Group::New, actions);
                            }
                        } else {
                            actions.push(TreeAction::Notice(format!(
                                "Copied to clipboard ({n} bytes)"
                            )));
                        }
                    }
                    Some(Err(n)) => actions.push(TreeAction::Notice(format!(
                        "Not copied: the selection is {n} bytes, over the clipboard limit"
                    ))),
                    None => {}
                }
                false
            }
            In::Key(key, m) => {
                let extend = m.shift;
                match key {
                    Key::Escape => {
                        self.raw.anchor = None;
                        false
                    }
                    Key::A => {
                        self.raw.anchor = Some(0);
                        self.raw.caret = len;
                        self.raw.run = None;
                        false
                    }
                    Key::ArrowLeft | Key::ArrowRight if word_mod(m) => {
                        self.raw.goal = None;
                        let to = if key == Key::ArrowLeft {
                            word_left(&self.src, caret)
                        } else {
                            word_right(&self.src, caret)
                        };
                        self.raw.move_to(to, extend);
                        true
                    }
                    Key::ArrowUp | Key::ArrowDown if m.alt => {
                        let up = key == Key::ArrowUp;
                        if m.shift {
                            self.raw_copy_lines(up, actions)
                        } else {
                            self.raw_move_lines(up, actions)
                        }
                    }
                    Key::Tab => self.raw_tab(m.shift, actions),
                    Key::Backspace | Key::Delete if word_mod(m) && sel.is_none() => {
                        let (a, b) = if key == Key::Backspace {
                            (word_left(&self.src, caret), caret)
                        } else {
                            (caret, word_right(&self.src, caret))
                        };
                        if a == b {
                            return false;
                        }
                        self.raw.run = None;
                        self.raw_edit(a, b - a, b"", Group::New, actions)
                    }
                    Key::ArrowLeft | Key::ArrowRight => {
                        self.raw.goal = None;
                        let to = match (sel, extend, key == Key::ArrowLeft) {
                            (Some((a, _)), false, true) => a,
                            (Some((_, b)), false, false) => b,
                            (_, _, true) => prev_char(&self.src, caret),
                            (_, _, false) => next_char(&self.src, caret),
                        };
                        self.raw.move_to(to, extend);
                        true
                    }
                    Key::ArrowUp | Key::ArrowDown | Key::PageUp | Key::PageDown => {
                        let n = if matches!(key, Key::PageUp | Key::PageDown) {
                            page.saturating_sub(1).max(1)
                        } else {
                            1
                        };
                        let up = matches!(key, Key::ArrowUp | Key::PageUp);
                        // Like VS Code: with a selection, Up starts from its start and Down
                        // from its end (Ctrl+A then Up goes to the top).
                        let from = match sel {
                            Some((a, b)) if !extend => {
                                self.raw.goal = None;
                                if up { a } else { b }
                            }
                            _ => caret,
                        };
                        let Some(r) = self.raw_row_of(from) else {
                            return false;
                        };
                        let goal = match self.raw.goal {
                            Some(g) => g,
                            None => self
                                .raw_row(r)
                                .map_or(0, |row| col_of(&self.src, &row, from)),
                        };
                        let to = if up && r == 0 {
                            0
                        } else if !up
                            && self.raw.rows.as_ref().is_some_and(|x| r + 1 >= x.1.total())
                        {
                            len
                        } else {
                            let r2 = if up { r.saturating_sub(n) } else { r + n };
                            match self.raw_row(r2) {
                                Some(row) => off_at(&self.src, &row, goal),
                                None => caret,
                            }
                        };
                        if matches!(key, Key::PageUp | Key::PageDown) {
                            self.raw.top = if up {
                                self.raw.top.saturating_sub(n)
                            } else {
                                self.raw.top + n
                            };
                        }
                        self.raw.move_to(to, extend);
                        self.raw.goal = Some(goal);
                        true
                    }
                    Key::Home | Key::End => {
                        self.raw.goal = None;
                        let to = if m.command {
                            if key == Key::Home { 0 } else { len }
                        } else {
                            let row = self.raw_row_of(caret).and_then(|r| self.raw_row(r));
                            match row {
                                Some(row) if key == Key::Home => row.start,
                                Some(row) if row.last => content_end(&self.src, &row),
                                Some(row) => off_at(&self.src, &row, usize::MAX),
                                None => caret,
                            }
                        };
                        self.raw.move_to(to, extend);
                        true
                    }
                    Key::Backspace | Key::Delete => {
                        let (at, rem, g) = match sel {
                            Some((a, b)) => {
                                self.raw.run = None;
                                (a, b - a, Group::New)
                            }
                            None if key == Key::Backspace => {
                                let p = prev_char(&self.src, caret);
                                (p, caret - p, self.raw.group(RunKind::Delete, false))
                            }
                            None => {
                                let n = next_char(&self.src, caret);
                                (caret, n - caret, self.raw.group(RunKind::Delete, false))
                            }
                        };
                        if rem == 0 {
                            return false;
                        }
                        self.raw_edit(at, rem, b"", g, actions)
                    }
                    Key::Enter => {
                        let eol: &[u8] = if self.raw_crlf_at(caret) {
                            b"\r\n"
                        } else {
                            b"\n"
                        };
                        let (at, rem) = sel.map_or((caret, 0), |(a, b)| (a, b - a));
                        self.raw.run = None;
                        self.raw_edit(at, rem, eol, Group::New, actions)
                    }
                    _ => false,
                }
            }
        }
    }

    /// Replaces `[at, at + remove)` with `bytes` as one undo step, then selects
    /// `(anchor, caret)` (no selection when they are equal).
    fn raw_replace(
        &mut self,
        at: u64,
        remove: u64,
        bytes: &[u8],
        (anchor, caret): (u64, u64),
        actions: &mut Vec<TreeAction>,
    ) -> bool {
        self.raw.run = None;
        if !self.raw_edit(at, remove, bytes, Group::New, actions) {
            return false;
        }
        self.raw.caret = caret;
        self.raw.anchor = (anchor != caret).then_some(anchor);
        true
    }

    /// The whole lines the caret or selection is on: (start of the first, end of the last
    /// including its line break, the last has a line break). A selection that ends at the
    /// start of a line does not take that line.
    fn raw_line_span(&self) -> Option<(u64, u64, bool)> {
        let (a, b) = self
            .raw
            .selection()
            .unwrap_or((self.raw.caret, self.raw.caret));
        let first = self.raw_row(self.raw_row_of(a)?)?;
        let mut last = self.raw_row(self.raw_row_of(b)?)?;
        if b > a && b == last.line_start && last.line_start > first.line_start {
            last = self.raw_row(self.raw_row_of(b - 1)?)?;
        }
        let len = self.src.len();
        Some(if last.line_end < len {
            (first.line_start, last.line_end + 1, true)
        } else {
            (first.line_start, len, false)
        })
    }

    fn raw_eol(&self) -> &'static [u8] {
        if self.raw_crlf_at(self.raw.caret) {
            b"\r\n"
        } else {
            b"\n"
        }
    }

    /// The selection or caret shifted by `d` bytes.
    fn raw_shifted(&self, d: i64) -> (u64, u64) {
        let f = |x: u64| x.saturating_add_signed(d);
        (
            f(self.raw.anchor.unwrap_or(self.raw.caret)),
            f(self.raw.caret),
        )
    }

    fn too_long(actions: &mut Vec<TreeAction>, what: &str) -> bool {
        actions.push(TreeAction::Notice(format!(
            "The {what} is too long for this (over {} MiB)",
            REWRITE_LIMIT >> 20
        )));
        false
    }

    /// Shift+Alt+Up / Down: copy the lines above (the caret stays) or below (the caret goes
    /// with the copy).
    fn raw_copy_lines(&mut self, up: bool, actions: &mut Vec<TreeAction>) -> bool {
        let Some((s, e, eol)) = self.raw_line_span() else {
            return false;
        };
        if e - s > REWRITE_LIMIT {
            return Self::too_long(actions, "selection");
        }
        let block = self.src.read_range(s, e).into_owned();
        let nl = self.raw_eol();
        let keep = (self.raw.anchor.unwrap_or(self.raw.caret), self.raw.caret);
        if eol {
            let sel = if up {
                keep
            } else {
                self.raw_shifted((e - s) as i64)
            };
            let at = if up { s } else { e };
            self.raw_replace(at, 0, &block, sel, actions)
        } else {
            // The last line has no line break: the copy gets one between.
            let mut out = Vec::with_capacity(block.len() + 2);
            if up {
                out.extend_from_slice(&block);
                out.extend_from_slice(nl);
                self.raw_replace(s, 0, &out, keep, actions)
            } else {
                out.extend_from_slice(nl);
                out.extend_from_slice(&block);
                let sel = self.raw_shifted((block.len() + nl.len()) as i64);
                self.raw_replace(e, 0, &out, sel, actions)
            }
        }
    }

    /// Alt+Up / Down: move the lines past the line above / below.
    fn raw_move_lines(&mut self, up: bool, actions: &mut Vec<TreeAction>) -> bool {
        let Some((s, e, eol)) = self.raw_line_span() else {
            return false;
        };
        let len = self.src.len();
        // The neighbour line: [ns, ne), ending with a line break unless it is the last.
        let (ns, ne) = if up {
            if s == 0 {
                return false;
            }
            let Some(prev) = self.raw_row_of(s - 1).and_then(|r| self.raw_row(r)) else {
                return false;
            };
            (prev.line_start, s)
        } else {
            if !eol {
                return false;
            }
            let Some(next) = self.raw_row_of(e).and_then(|r| self.raw_row(r)) else {
                return false;
            };
            (
                e,
                if next.line_end < len {
                    next.line_end + 1
                } else {
                    len
                },
            )
        };
        let (from, to) = (s.min(ns), e.max(ne));
        if to - from > REWRITE_LIMIT {
            return Self::too_long(actions, "selection");
        }
        let block = self.src.read_range(s, e).into_owned();
        let other = self.src.read_range(ns, ne).into_owned();
        // Lines without their break, and the break each had (the document's last line has
        // none: whichever line ends up last gives its break away).
        let split = |b: &[u8]| -> (Vec<u8>, Vec<u8>) {
            let n = if b.ends_with(b"\r\n") {
                2
            } else if b.ends_with(b"\n") {
                1
            } else {
                0
            };
            let (t, e) = b.split_at(b.len() - n);
            (t.to_vec(), e.to_vec())
        };
        let ((bt, mut bn), (ot, mut on)) = (split(&block), split(&other));
        let nl = self.raw_eol().to_vec();
        let mut out = Vec::with_capacity((to - from) as usize + 2);
        let d = if up {
            // block, then the line above; the block ends with a break now, the line above
            // keeps the block's (none if the block was last).
            if bn.is_empty() {
                bn = on.clone();
                on.clear();
            }
            out.extend_from_slice(&bt);
            out.extend_from_slice(&bn);
            out.extend_from_slice(&ot);
            out.extend_from_slice(&on);
            -((ne - ns) as i64)
        } else {
            if on.is_empty() {
                on = if bn.is_empty() { nl } else { bn.clone() };
                bn.clear();
            }
            out.extend_from_slice(&ot);
            out.extend_from_slice(&on);
            out.extend_from_slice(&bt);
            out.extend_from_slice(&bn);
            (ot.len() + on.len()) as i64
        };
        let sel = self.raw_shifted(d);
        self.raw_replace(from, to - from, &out, sel, actions)
    }

    /// The file's indentation step: a tab, or the smallest run of spaces that starts an
    /// indented line near the top (2 when there is none).
    fn raw_indent_unit(&self) -> Vec<u8> {
        let head = self.src.read_range(0, self.src.len().min(64 * 1024));
        let mut best: Option<usize> = None;
        for line in head.split(|&c| c == b'\n').skip(1).take(400) {
            match line.first() {
                Some(b'\t') => return b"\t".to_vec(),
                Some(b' ') => {
                    let n = line.iter().take_while(|&&c| c == b' ').count();
                    if n < line.len() {
                        best = Some(best.map_or(n, |b| b.min(n)));
                    }
                }
                _ => {}
            }
        }
        vec![b' '; best.unwrap_or(2).clamp(1, 8)]
    }

    /// Tab: indent the selected lines, or insert spaces to the next indentation stop (a tab
    /// in a file indented with tabs). Shift+Tab: outdent the lines.
    fn raw_tab(&mut self, outdent: bool, actions: &mut Vec<TreeAction>) -> bool {
        let unit = self.raw_indent_unit();
        let sel = self.raw.selection();
        let Some((s, e, _)) = self.raw_line_span() else {
            return false;
        };
        let multi = sel.is_some_and(|(a, b)| self.src.read_range(a, b).contains(&b'\n'));
        if !outdent && !multi {
            let caret = self.raw.caret;
            let (at, rem) = sel.map_or((caret, 0), |(a, b)| (a, b - a));
            let ins = if unit == b"\t" {
                unit
            } else {
                let col = (at - s) as usize;
                vec![b' '; unit.len() - col % unit.len()]
            };
            self.raw.run = None;
            return self.raw_edit(at, rem, &ins, Group::New, actions);
        }
        if e - s > REWRITE_LIMIT {
            return Self::too_long(actions, "selection");
        }
        let text = self.src.read_range(s, e).into_owned();
        // New text, and per line: (old start, bytes added (+) or removed (-) there, shift
        // before it).
        let mut out = Vec::with_capacity(text.len() + 64);
        let mut lines_at: Vec<(u64, i64, i64)> = Vec::new();
        let mut d = 0i64;
        let mut at = s;
        for line in text.split_inclusive(|&c| c == b'\n') {
            let blank = line.iter().all(|c| c.is_ascii_whitespace());
            let delta = if outdent {
                let n = if line.first() == Some(&b'\t') {
                    1
                } else {
                    line.iter()
                        .take(unit.len())
                        .take_while(|&&c| c == b' ')
                        .count()
                };
                out.extend_from_slice(line.get(n..).unwrap_or_default());
                -(n as i64)
            } else if blank {
                out.extend_from_slice(line);
                0
            } else {
                out.extend_from_slice(&unit);
                out.extend_from_slice(line);
                unit.len() as i64
            };
            lines_at.push((at, delta, d));
            d += delta;
            at += line.len() as u64;
        }
        let map = |x: u64| -> u64 {
            let k = lines_at.partition_point(|&(o, _, _)| o <= x);
            let Some(&(o, delta, before)) = lines_at.get(k.wrapping_sub(1)) else {
                return x;
            };
            let base = o.saturating_add_signed(before);
            if delta < 0 {
                // Inside the removed indentation: the line start.
                let rel = x - o;
                base + rel.saturating_sub(delta.unsigned_abs())
            } else if x > o {
                x.saturating_add_signed(before + delta)
            } else {
                base
            }
        };
        let new_sel = (
            map(self.raw.anchor.unwrap_or(self.raw.caret)),
            map(self.raw.caret),
        );
        if out == text {
            return false;
        }
        self.raw_replace(s, e - s, &out, new_sel, actions)
    }

    /// Whether the line of `off` ends with `\r\n` (Enter inserts the same).
    fn raw_crlf_at(&self, off: u64) -> bool {
        let Some(row) = self.raw_row_of(off).and_then(|r| self.raw_row(r)) else {
            return false;
        };
        let e = row.line_end;
        e > 0 && e < self.src.len() && self.src.read_range(e - 1, e).first() == Some(&b'\r')
            || e == self.src.len() && row.line > 0 && {
                // The last line has no break: look at the one before it.
                let prev = row.line_start.saturating_sub(1);
                prev > 0 && self.src.read_range(prev - 1, prev).first() == Some(&b'\r')
            }
    }
}

/// Temporary switch to the raw text view (`JV_RAW_VIEW=1`), until the Formatted toggle exists.
pub(crate) fn raw_view_requested() -> bool {
    static RAW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *RAW.get_or_init(|| std::env::var_os("JV_RAW_VIEW").is_some_and(|v| v == "1"))
}

/// `JV_FRAME_LOG=<file>`: one line per frame in which the raw view handled input, with the
/// frame's CPU time and the view's share of it (µs): `frame inputs edit index paint`.
pub(crate) fn log_frame(d: &mut OpenDoc, frame: std::time::Duration) {
    use std::io::Write as _;
    static LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
        std::sync::OnceLock::new();
    let Some(t) = d.raw.timing.take() else {
        return;
    };
    let log = LOG.get_or_init(|| {
        let p = std::env::var_os("JV_FRAME_LOG")?;
        std::fs::File::create(p).ok().map(std::sync::Mutex::new)
    });
    if let Some(f) = log
        && let Ok(mut f) = f.lock()
    {
        let _ = writeln!(f, "{} {} {} {} {}", frame.as_micros(), t.0, t.1, t.2, t.3);
    }
}

#[cfg(test)]
#[path = "rawview_tests.rs"]
mod tests;
