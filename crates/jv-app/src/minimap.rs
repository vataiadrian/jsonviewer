//! Minimap of the text views (like a code editor's) and a structure strip on their scrollbar.
//! The lines come from the view: the formatted view's pretty lines ([`formatted_lines`]) or the
//! raw view's rows.
//!
//! Nothing here reads the whole document, so both work on files of any size:
//!
//! - The **minimap** draws the lines around the visible ones, a few points per line. Its window
//!   onto the document moves with the scroll position like an editor's (the whole document if
//!   it fits, else a neighborhood placed proportionally), and its lines are cached as a sliding
//!   window: scrolling generates only the lines that came into view, and a jump fills the
//!   window over a few frames within a time budget.
//! - The **structure strip** samples one line every couple of points of the scrollbar over the
//!   whole document (seek to the line, render it short) and draws its indentation and length,
//!   so nesting and long values show as a texture of the file. The samples are computed within
//!   a time budget per frame and kept until a fresh pass replaces them.

use crate::tree::Palette;
use eframe::egui::{self, Color32, CornerRadius, Mesh, Pos2, Rect, Response, Sense, Ui, Vec2};
use jv_core::edit::EditedSource;
use jv_core::nav::Doc;
use jv_core::nav::lines::{Layout, Part, Rendered, Tok};
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

type D<'a> = Doc<'a, EditedSource>;

/// Height of a minimap line and width of a character, in points.
pub const ROW_H: f32 = 2.0;
const CHAR_W: f32 = 1.0;
/// Height and opacity of a run of characters: thin and dim, so the minimap reads as a texture
/// behind the text rather than a second copy of it.
const GLYPH_H: f32 = 1.2;
const GLYPH_ALPHA: f32 = 0.55;
/// Gap between the text's clip edge and the minimap's first column.
const LEFT_PAD: f32 = 6.0;
/// Widest minimap, and the narrowest text area that still gets one.
const MAX_W: f32 = 100.0;
const MIN_TEXT_W: f32 = 420.0;
/// Characters of a line drawn (the rest is past the minimap's edge anyway).
const MAX_COLS: usize = 100;
/// Bytes of a token rendered for the minimap and for a strip sample.
const TOKEN_CAP: usize = 160;
/// Height of one strip sample, in points.
const SAMPLE_H: f32 = 2.0;
/// Time spent per frame generating minimap lines and strip samples; the rest comes next frame.
const LINE_BUDGET: Duration = Duration::from_millis(1);
const STRIP_BUDGET: Duration = Duration::from_millis(2);
/// While indexing, lines and samples are refreshed this often (the line count still grows).
const INDEXING_REFRESH: Duration = Duration::from_secs(2);

/// The text view's folds, as the minimap needs them.
pub struct Folds<'a> {
    pub set: &'a HashSet<Vec<u64>>,
    /// Visible line → line of the fully expanded document.
    pub full_of: &'a dyn Fn(u64) -> u64,
}

/// A run of non-blank characters: syntax class, first column, length.
type Run = (Tok, u16, u16);

/// A minimap line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MiniLine {
    runs: Vec<Run>,
}

/// Where the minimap's lines come from: `n` lines from line `first` (fewer at the end).
pub type Lines<'a> = dyn FnMut(u64, usize) -> Vec<MiniLine> + 'a;

/// What the lines depend on (the edits, the folds, the layout): another key starts over.
pub type Key = (u64, u64, u64);

impl MiniLine {
    fn of(r: &Rendered) -> Self {
        let mut m = Self::default();
        let mut col = 2 * r.depth;
        for (t, s) in &r.spans {
            for c in s.chars() {
                if !m.push(*t, col, c) {
                    return m;
                }
                col += 1;
            }
        }
        m
    }

    /// Character `c` of class `t` at column `col`. `false`: past the minimap's last column.
    pub fn push(&mut self, t: Tok, col: usize, c: char) -> bool {
        if col >= MAX_COLS {
            return false;
        }
        if !c.is_whitespace() {
            let c16 = col as u16;
            match self.runs.last_mut() {
                Some((lt, start, len)) if *lt == t && *start + *len == c16 => *len += 1,
                _ => self.runs.push((t, c16, 1)),
            }
        }
        true
    }

    /// Indentation and length in characters (for the strip).
    fn extent(&self) -> (u16, u16) {
        match (self.runs.first(), self.runs.last()) {
            (Some(a), Some(b)) => (a.1, b.1 + b.2 - a.1),
            _ => (0, 0),
        }
    }
}

/// The formatted view's lines: `n` visible lines from visible line `v`, folded containers on one line.
pub fn formatted_lines(
    doc: &D<'_>,
    folds: &Folds<'_>,
    l: Layout,
    v: u64,
    n: usize,
) -> Vec<MiniLine> {
    let mut out = Vec::with_capacity(n);
    let mut full = (folds.full_of)(v);
    'outer: while out.len() < n {
        for line in doc.text_lines(full, l) {
            let folded = line.part == Part::Open && folds.set.contains(&line.path);
            let mut r = doc.render_line(&line, TOKEN_CAP);
            if folded {
                r.spans.push((Tok::More, " … ".into()));
            }
            out.push(MiniLine::of(&r));
            if out.len() >= n {
                break 'outer;
            }
            if folded {
                match doc.text_line_of(&line.path, true, l) {
                    Some(c) => {
                        full = c + 1;
                        continue 'outer;
                    }
                    None => break 'outer,
                }
            }
        }
        break;
    }
    out
}

/// The cached lines of the minimap: a contiguous run of visible lines from `first`.
#[derive(Default)]
struct Window {
    key: Option<Key>,
    since: Option<Instant>,
    first: u64,
    lines: VecDeque<MiniLine>,
    /// The generator stopped short: end of the document (or of what is indexed so far).
    ended: bool,
    /// Lines asked for last time.
    want: usize,
    /// The document was being indexed last frame.
    indexing: bool,
    /// An edit changed the text: the lines from this one on are regenerated in place.
    redo: Option<usize>,
}

impl Window {
    /// New folds or layout start over; an edit regenerates the lines in place (typing would
    /// make a cleared minimap blink); while indexing, the window may grow now and then. More
    /// of the file indexed does not clear the lines already drawn (a line's text does not
    /// change as indexing goes on): clearing them made the minimap blink.
    fn sync(&mut self, key: Key, indexing: bool) {
        if self.key != Some(key) {
            if self.key.is_some_and(|k| (k.1, k.2) == (key.1, key.2)) {
                self.key = Some(key);
                self.redo = Some(0);
                self.ended = false;
            } else {
                self.reset(key);
            }
        } else if (indexing && self.since.is_none_or(|s| s.elapsed() > INDEXING_REFRESH))
            || (self.indexing && !indexing)
        {
            self.since = Some(Instant::now());
            self.ended = false;
        }
        self.indexing = indexing;
    }

    fn reset(&mut self, key: Key) {
        self.key = Some(key);
        self.since = Some(Instant::now());
        self.lines.clear();
        self.ended = false;
        self.redo = None;
    }

    /// Makes the window start at `first` and hold up to `n` lines, generating what is missing
    /// within [`LINE_BUDGET`]; `false` if lines are still missing.
    fn fill(&mut self, gen_lines: &mut Lines<'_>, first: u64, n: usize) -> bool {
        let len = self.lines.len() as u64;
        if self.redo.is_some() && first != self.first {
            // Scrolled while regenerating: the stale lines would move with the new ones.
            self.lines.clear();
            self.redo = None;
            self.ended = false;
        } else if first >= self.first && first < self.first + len {
            self.lines
                .drain(..usize::try_from(first - self.first).unwrap_or(0));
        } else if first < self.first && self.first - first <= n as u64 && len > 0 {
            let k = usize::try_from(self.first - first).unwrap_or(0);
            let new = gen_lines(first, k);
            if new.len() == k {
                for x in new.into_iter().rev() {
                    self.lines.push_front(x);
                }
            } else {
                self.lines.clear();
            }
        } else {
            self.lines.clear();
            self.ended = false;
        }
        if self.first != first {
            self.ended = false;
        }
        self.first = first;
        self.want = n;
        self.lines.truncate(n);
        let t = Instant::now();
        while let Some(i) = self.redo {
            if i >= self.lines.len() {
                self.redo = None;
                break;
            }
            let want = (self.lines.len() - i).min(16);
            let new = gen_lines(self.first + i as u64, want);
            let got = new.len();
            for (k, x) in new.into_iter().enumerate() {
                if let Some(slot) = self.lines.get_mut(i + k) {
                    *slot = x;
                }
            }
            if got < want {
                // The text got shorter: it ends here.
                self.lines.truncate(i + got);
                self.ended = true;
            }
            self.redo = Some(i + want);
            if t.elapsed() >= LINE_BUDGET {
                return false;
            }
        }
        while self.lines.len() < n && !self.ended {
            let want = (n - self.lines.len()).min(16);
            let v = self.first + self.lines.len() as u64;
            let new = gen_lines(v, want);
            self.ended = new.len() < want;
            self.lines.extend(new);
            if t.elapsed() >= LINE_BUDGET {
                break;
            }
        }
        self.lines.len() >= n || self.ended
    }
}

/// The structure strip's samples: one line every [`SAMPLE_H`] points of the scrollbar.
#[derive(Default)]
struct Strip {
    key: Option<(Key, u64, usize)>,
    since: Option<Instant>,
    /// (indentation, length) in characters; `None`: not sampled yet.
    samples: Vec<Option<(u16, u16)>>,
    /// Next sample to compute.
    next: usize,
}

impl Strip {
    /// Samples within [`STRIP_BUDGET`]; `false` while some are missing.
    fn fill(&mut self, gen_lines: &mut Lines<'_>, total: u64) -> bool {
        let n = self.samples.len();
        let t = Instant::now();
        while self.next < n {
            let i = self.next;
            let v = (i as u128 * u128::from(total) / n as u128) as u64;
            if let Some(x) = self.samples.get_mut(i) {
                *x = gen_lines(v, 1).first().map(MiniLine::extent);
            }
            self.next += 1;
            if t.elapsed() >= STRIP_BUDGET {
                break;
            }
        }
        self.next >= n
    }
}

/// Minimap state, kept with the text view.
#[derive(Default)]
pub struct Minimap {
    /// Turned off from the context menu.
    pub off: bool,
    window: Window,
    strip: Strip,
    /// Dragging the slider: pointer offset from the slider's top.
    grab: Option<f32>,
    /// The slider was drawn last frame (pointer over the minimap, or dragging).
    pub(crate) slider_shown: bool,
    /// Where the minimap was laid out last frame.
    pub(crate) rect: Option<Rect>,
}

/// Where the minimap's lines sit on screen for a scroll position.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    /// First visible line shown.
    first: u64,
    /// Lines that fit.
    rows: u64,
    /// Slider: top offset from the minimap's top, and height.
    slider_y: f32,
    slider_h: f32,
    /// Points of slider travel per line of scrolling, inverted (lines per point).
    lines_per_pt: f64,
}

/// Like an editor: the whole document when it fits, else a window that moves so that the
/// slider travels the minimap's height while the view travels the document.
fn geometry(height: f32, top: u64, view_rows: u64, total: u64) -> Geometry {
    let rows = ((height / ROW_H).floor() as u64).max(1);
    let max_top = total.saturating_sub(view_rows);
    let top = top.min(max_top);
    let first = if total <= rows || max_top == 0 {
        0
    } else {
        (u128::from(top) * u128::from(total - rows) / u128::from(max_top)) as u64
    };
    let shown = total.min(rows);
    let slider_h = (view_rows.min(shown) as f32 * ROW_H).max(4.0);
    let travel = (shown as f32 * ROW_H - slider_h).max(1.0);
    Geometry {
        first,
        rows,
        slider_y: (top - first) as f32 * ROW_H,
        slider_h,
        lines_per_pt: max_top as f64 / f64::from(travel),
    }
}

impl Minimap {
    /// Width taken from a text area `text_w` points wide (0: no minimap).
    pub fn width(&self, text_w: f32) -> f32 {
        if self.off || text_w < MIN_TEXT_W {
            0.0
        } else {
            MAX_W.min(text_w * 0.15).round()
        }
    }

    /// Mouse on the minimap: a click centers the view on the line under the pointer and
    /// grabs the slider, dragging the slider scrolls. Returns the new top line, if any, and
    /// the response (for hover / wheel).
    pub fn interact(
        &mut self,
        ui: &Ui,
        rect: Rect,
        top: u64,
        view_rows: u64,
        total: u64,
    ) -> (Option<u64>, Response) {
        self.rect = Some(rect);
        let resp = ui.interact(
            rect,
            ui.scope_id().with("jv-minimap"),
            Sense::click_and_drag(),
        );
        let g = geometry(rect.height(), top, view_rows, total);
        let max_top = total.saturating_sub(view_rows);
        let mut new_top = None;
        let press = if resp.drag_started() {
            ui.input(|i| i.pointer.press_origin())
        } else if resp.clicked() {
            resp.interact_pointer_pos()
        } else {
            None
        };
        let mut jumped = false;
        if let Some(p) = press {
            let y = p.y - rect.top();
            if y >= g.slider_y && y < g.slider_y + g.slider_h {
                self.grab = Some(y - g.slider_y);
            } else {
                let shown = total.min(g.rows);
                let line = g.first + ((y / ROW_H).max(0.0) as u64).min(shown.saturating_sub(1));
                let t = line.saturating_sub(view_rows / 2).min(max_top);
                new_top = Some(t);
                jumped = true;
                // Dragging on from here moves the view relative to where it went (the
                // slider may have moved away from the pointer: the minimap scrolled too).
                self.grab = Some(y - geometry(rect.height(), t, view_rows, total).slider_y);
            }
        }
        if resp.clicked() || resp.drag_stopped() {
            self.grab = None;
        }
        if resp.dragged()
            && !jumped
            && let (Some(grab), Some(p)) = (self.grab, resp.interact_pointer_pos())
        {
            let y = (p.y - rect.top() - grab).max(0.0);
            new_top = Some(((f64::from(y) * g.lines_per_pt).round() as u64).min(max_top));
        }
        (new_top, resp)
    }

    /// Draws the minimap in `rect` (as last given to [`Self::interact`]).
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        ui: &Ui,
        lines: &mut Lines<'_>,
        key: Key,
        indexing: bool,
        pal: &Palette,
        top: u64,
        view_rows: u64,
        total: u64,
        cursor: u64,
        hovered: bool,
    ) {
        let Some(rect) = self.rect else { return };
        let w = &mut self.window;
        w.sync(key, indexing);
        let g = geometry(rect.height(), top, view_rows, total);
        let n = usize::try_from(total.min(g.rows)).unwrap_or(0);
        if !w.fill(lines, g.first, n) {
            ui.ctx().request_repaint();
        }
        // No background of its own: the minimap sits on the editor's, like in VS Code.
        let painter = ui.painter_at(rect);
        let mut mesh = Mesh::default();
        if let Some(y) = cursor.checked_sub(g.first)
            && y < g.rows
        {
            let y = rect.top() + y as f32 * ROW_H;
            mesh.add_colored_rect(
                Rect::from_min_size(Pos2::new(rect.left(), y), Vec2::new(rect.width(), ROW_H)),
                pal.hover,
            );
        }
        for (i, line) in w.lines.iter().enumerate() {
            let y = rect.top() + i as f32 * ROW_H;
            for &(t, c, n) in &line.runs {
                let x = rect.left() + LEFT_PAD + f32::from(c) * CHAR_W;
                if x >= rect.right() {
                    break;
                }
                let r = Rect::from_min_max(
                    Pos2::new(x, y),
                    Pos2::new((x + f32::from(n) * CHAR_W).min(rect.right()), y + GLYPH_H),
                );
                mesh.add_colored_rect(r, tok_color(t, pal).gamma_multiply(GLYPH_ALPHA));
            }
        }
        painter.add(egui::Shape::mesh(mesh));
        // The slider shows only while the pointer is over the minimap (or drags it), a
        // translucent gray over the lines (VS Code's scrollbar slider colors).
        self.slider_shown = hovered || self.grab.is_some();
        if self.slider_shown {
            let slider = Rect::from_min_size(
                Pos2::new(rect.left(), rect.top() + g.slider_y),
                Vec2::new(rect.width(), g.slider_h),
            );
            let dark = ui.visuals().dark_mode;
            let c = match (dark, self.grab.is_some()) {
                (true, false) => Color32::from_rgba_unmultiplied(0x79, 0x79, 0x79, 0x66),
                (true, true) => Color32::from_rgba_unmultiplied(0xbf, 0xbf, 0xbf, 0x66),
                (false, false) => Color32::from_rgba_unmultiplied(0x64, 0x64, 0x64, 0x66),
                (false, true) => Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x99),
            };
            painter.rect_filled(slider, CornerRadius::same(3), c);
        }
    }

    /// Draws the structure strip into the scrollbar track `rect`.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_strip(
        &mut self,
        ui: &Ui,
        rect: Rect,
        lines: &mut Lines<'_>,
        base: Key,
        indexing: bool,
        pal: &Palette,
        total: u64,
    ) {
        let n = ((rect.height() / SAMPLE_H).floor() as usize).max(1);
        let s = &mut self.strip;
        // While indexing the total grows every frame: keep the key on the base and refresh
        // the samples now and then instead.
        let key = (base, if indexing { 0 } else { total }, n);
        let stale = indexing && s.since.is_none_or(|t| t.elapsed() > INDEXING_REFRESH);
        if s.key != Some(key) || stale {
            s.key = Some(key);
            s.since = Some(Instant::now());
            s.samples.resize(n, None);
            s.next = 0;
        }
        if !s.fill(lines, total) {
            ui.ctx().request_repaint();
        }
        let painter = ui.painter_at(rect);
        let color = pal.dim.gamma_multiply(0.55);
        let mut mesh = Mesh::default();
        let inner = rect.width() - 3.0;
        for (i, x) in s.samples.iter().enumerate() {
            let Some((indent, len)) = *x else { continue };
            if len == 0 {
                continue;
            }
            // Indentation at half a point per character, length at a sixth.
            let x0 = (f32::from(indent) * 0.5).min(inner * 0.6);
            let w = (f32::from(len) / 6.0).clamp(1.0, inner - x0);
            let y = rect.top() + i as f32 * SAMPLE_H;
            mesh.add_colored_rect(
                Rect::from_min_size(
                    Pos2::new(rect.left() + 1.5 + x0, y),
                    Vec2::new(w, SAMPLE_H * 0.7),
                ),
                color,
            );
        }
        painter.add(egui::Shape::mesh(mesh));
    }
}

#[cfg(test)]
impl Minimap {
    /// First line of the cached window and its lines' first runs.
    pub(crate) fn cached(&self) -> (u64, Vec<Option<Run>>) {
        let w = &self.window;
        (
            w.first,
            w.lines.iter().map(|l| l.runs.first().copied()).collect(),
        )
    }

    pub(crate) fn window_done(&self) -> bool {
        self.window.redo.is_none()
            && (self.window.ended || self.window.lines.len() >= self.window.want)
    }

    pub(crate) fn strip_done(&self) -> bool {
        self.strip.next >= self.strip.samples.len() && !self.strip.samples.is_empty()
    }
}

fn tok_color(t: Tok, pal: &Palette) -> Color32 {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Frame times of the text view on a big file, minimap on and off (release build):
    /// `JV_BENCH_FILE=… cargo test --release -p jv-app --bin jsonviewer minimap_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a big file in JV_BENCH_FILE"]
    fn minimap_bench() {
        use crate::doc::OpenDoc;
        use eframe::egui::RawInput;
        use jv_core::source::Mode;
        use std::sync::Arc;
        let Ok(path) = std::env::var("JV_BENCH_FILE") else {
            return;
        };
        let mode = if std::env::var("JV_BENCH_MMAP").is_ok() {
            Mode::Mmap
        } else {
            Mode::Pread
        };
        let mut d = OpenDoc::open(std::path::Path::new(&path), mode, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() {
            d.pump();
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("indexed in {:.1} s ({mode:?})", t.elapsed().as_secs_f64());
        let lines = Doc::with_index(&d.src, d.src.index(&d.skel), &d.cfg)
            .text_line_count(Layout { inline: true })
            .unwrap();
        println!("{lines} lines");
        let ctx = egui::Context::default();
        let pal = crate::tree::palette(true);
        let l = Layout { inline: true };
        let frame = |d: &mut OpenDoc| -> f64 {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 1000.0))),
                ..Default::default()
            };
            let t = Instant::now();
            let mut out = ctx.run_ui(input, |ui| {
                d.show_text(ui, &pal, true, false, l, Default::default());
            });
            let _ = ctx.tessellate(std::mem::take(&mut out.shapes), 1.0);
            out.textures_delta.clear();
            t.elapsed().as_secs_f64() * 1000.0
        };
        let stats = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            let avg = v.iter().sum::<f64>() / v.len() as f64;
            format!(
                "avg {avg:.2} ms, p95 {:.2} ms, max {:.2} ms",
                v[v.len() * 95 / 100],
                v[v.len() - 1]
            )
        };
        for off in [true, false, true, false] {
            d.text.minimap.off = off;
            d.text.top = 0;
            for _ in 0..3 {
                frame(&mut d);
            }
            // Smooth scrolling (3 lines a frame), from the middle.
            let mut v = Vec::new();
            d.text.top = lines / 2;
            frame(&mut d);
            for _ in 0..300 {
                d.text.top += 3;
                v.push(frame(&mut d));
            }
            println!("minimap off={off}: smooth scroll  {}", stats(&mut v));
            // Fast scrolling: ~1000 lines a frame (nothing cached ever hits).
            let mut v = Vec::new();
            for _ in 0..120 {
                d.text.top += 997;
                v.push(frame(&mut d));
            }
            println!("minimap off={off}: 997 lines/frame {}", stats(&mut v));
            // Random jumps (dragging the scrollbar over the whole file).
            let mut v = Vec::new();
            let mut x = 0x9e37_79b9_7f4a_7c15u64;
            for _ in 0..60 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                d.text.top = x % lines;
                v.push(frame(&mut d));
            }
            println!("minimap off={off}: random jumps   {}", stats(&mut v));
            // Idle frames until the strip and the minimap are complete.
            let t = Instant::now();
            let mut n = 0;
            while !(off || d.text.minimap.strip_done() && d.text.minimap.window_done()) && n < 2000
            {
                frame(&mut d);
                n += 1;
            }
            if !off {
                println!(
                    "minimap complete after a jump: {n} frames, {:.0} ms",
                    t.elapsed().as_secs_f64() * 1000.0
                );
                // A whole strip pass from scratch.
                d.text.minimap.strip.key = None;
                let t = Instant::now();
                let mut n = 0;
                while {
                    frame(&mut d);
                    n += 1;
                    !d.text.minimap.strip_done()
                } {}
                println!(
                    "strip pass: {} samples in {n} frames, {:.0} ms",
                    d.text.minimap.strip.samples.len(),
                    t.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
    }

    #[test]
    fn geometry_follows_the_view() {
        // Fits: the minimap shows every line from the top; the slider moves a line per line.
        let g = geometry(200.0, 10, 20, 50);
        assert_eq!((g.first, g.rows), (0, 100));
        assert_eq!(g.slider_y, 20.0);
        assert_eq!(g.slider_h, 40.0);
        // Too long: at the top the window is at the top, at the end it ends at the end.
        let total = 4_000_000_000u64;
        let g = geometry(200.0, 0, 20, total);
        assert_eq!((g.first, g.slider_y), (0, 0.0));
        let end = total - 20;
        let g = geometry(200.0, end, 20, total);
        assert_eq!(g.first + g.rows, total);
        assert_eq!(g.slider_y + g.slider_h, 200.0);
        // Half way: the slider is half way down.
        let g = geometry(200.0, end / 2, 20, total);
        assert!((g.slider_y - 80.0).abs() <= ROW_H, "{g:?}");
        // Dragging the slider over its travel scrolls over the whole document.
        assert!((g.lines_per_pt * 160.0 - end as f64).abs() < 1.0);
    }

    #[test]
    fn indexing_progress_keeps_the_drawn_lines() {
        let key = (1, 0, 1);
        let mut w = Window::default();
        w.sync(key, true);
        w.lines.extend([MiniLine::default(), MiniLine::default()]);
        w.ended = true;
        // A refresh while indexing (and the end of indexing) only lets the window grow.
        w.since = Instant::now().checked_sub(INDEXING_REFRESH * 2);
        w.sync(key, true);
        assert_eq!((w.lines.len(), w.ended), (2, false));
        w.ended = true;
        w.sync(key, false);
        assert_eq!((w.lines.len(), w.ended), (2, false));
        // New folds or layout start over (an edit regenerates in place, see below).
        w.sync((1, 1, 1), false);
        assert!(w.lines.is_empty());
    }

    #[test]
    fn an_edit_regenerates_the_lines_in_place() {
        let lines_of = |t: &[u16]| {
            let t = t.to_vec();
            move |v: u64, n: usize| -> Vec<MiniLine> {
                t.iter()
                    .skip(usize::try_from(v).unwrap_or(usize::MAX))
                    .take(n)
                    .map(|&x| MiniLine {
                        runs: vec![(Tok::Num, 0, x + 1)],
                    })
                    .collect()
            }
        };
        let mut text: Vec<u16> = (0..50).collect();
        let mut w = Window::default();
        w.sync((1, 0, 0), false);
        while !w.fill(&mut lines_of(&text), 0, 20) {}
        assert_eq!(w.lines.len(), 20);
        // An edit: the drawn lines stay until their new versions replace them.
        text[3] = 99;
        w.sync((2, 0, 0), false);
        assert_eq!(w.lines.len(), 20);
        assert_eq!(w.lines[3].runs, vec![(Tok::Num, 0, 4)]);
        while !w.fill(&mut lines_of(&text), 0, 20) {}
        assert_eq!(w.lines[3].runs, vec![(Tok::Num, 0, 100)]);
        assert!(w.redo.is_none());
        // Text that got shorter than the window ends early.
        text.truncate(10);
        w.sync((3, 0, 0), false);
        while !w.fill(&mut lines_of(&text), 0, 20) {}
        assert_eq!((w.lines.len(), w.ended), (10, true));
        // And longer again: the window fills up.
        text.extend(0..40);
        w.sync((4, 0, 0), false);
        while !w.fill(&mut lines_of(&text), 0, 20) {}
        assert_eq!(w.lines.len(), 20);
        // New folds or layout start over.
        w.sync((4, 1, 0), false);
        assert!(w.lines.is_empty());
    }

    #[test]
    fn mini_lines_keep_columns() {
        let r = Rendered {
            depth: 1,
            spans: vec![
                (Tok::Key, "\"a b\"".into()),
                (Tok::Punct, ": ".into()),
                (Tok::Num, "12".into()),
                (Tok::Punct, ",".into()),
            ],
        };
        let m = MiniLine::of(&r);
        assert_eq!(
            m.runs,
            vec![
                (Tok::Key, 2, 2),
                (Tok::Key, 5, 2),
                (Tok::Punct, 7, 1),
                (Tok::Num, 9, 2),
                (Tok::Punct, 11, 1),
            ]
        );
        assert_eq!(m.extent(), (2, 10));
        let long = Rendered {
            depth: 0,
            spans: vec![(Tok::Str, "x".repeat(500))],
        };
        assert_eq!(
            MiniLine::of(&long).runs,
            vec![(Tok::Str, 0, MAX_COLS as u16)]
        );
    }
}
