//! Raw text: the logical document's own bytes, line by line, the way an editor shows a file.
//!
//! - **Lines** are the real `\n`-separated lines. Line <-> offset comes from the Skeleton's line
//!   table when there are no edits (binary search + counting at most one stride), and from the
//!   newline count of every piece when there are ([`PieceLines`], built once per edit).
//! - **Long lines** (over [`LONG_LINE`] bytes, e.g. a minified file) are wrapped into rows of
//!   `wb` bytes ([`Rows`]); the row starts are computed, never scanned for, so a 10 GB line costs
//!   no more than a short one. Shorter lines are one row each.
//! - **Syntax classes** of a row come from a small lexer ([`lex`]); the string state at the
//!   start of a wrapped row is taken from the structure (`Doc::locate`) by the caller.

use crate::bytes::ByteSource;
use crate::edit::EditedSource;
use crate::edit::pieces::{Buf, Piece};
use crate::index::{LONG_LINE, LongLine, Skeleton};
use crate::nav::lines::Tok;

/// Bytes of the `k`-th newline's neighborhood read per step while scanning.
const SCAN: usize = 1 << 20;

/// Newlines before `off` in the base file (`None` past the indexed part).
fn base_nl_before<S: ByteSource + ?Sized>(skel: &Skeleton, src: &S, off: u64) -> Option<u64> {
    if off > skel.indexed_until {
        return None;
    }
    skel.line_of(src, off)
}

/// Offset of the newline with `k` newlines before it in the base file.
fn base_nth_lf<S: ByteSource + ?Sized>(skel: &Skeleton, src: &S, k: u64) -> Option<u64> {
    let marks = &skel.line_table;
    let i = marks
        .partition_point(|m| m.newlines_before <= k)
        .checked_sub(1)?;
    let m = marks.get(i)?;
    let end = marks
        .get(i + 1)
        .map_or(skel.indexed_until, |n| n.offset)
        .min(src.len());
    nth_lf_in(src, m.offset, end, k - m.newlines_before)
}

/// Offset of the `j`-th (0-based) newline in `[from, to)` of `src`.
fn nth_lf_in<S: ByteSource + ?Sized>(src: &S, from: u64, to: u64, mut j: u64) -> Option<u64> {
    let mut pos = from;
    while pos < to {
        let n = usize::try_from(to - pos).unwrap_or(usize::MAX).min(SCAN);
        let w = src.window(pos, n);
        let b = w.bytes();
        let (s, e) = (usize::try_from(pos).ok()?, usize::try_from(pos).ok()? + n);
        let span = b.range(s..e).unwrap_or(&[]);
        if span.is_empty() {
            return None;
        }
        for p in memchr::memchr_iter(b'\n', span) {
            if j == 0 {
                return Some(pos + p as u64);
            }
            j -= 1;
        }
        pos += span.len() as u64;
    }
    None
}

/// Newlines in `[from, to)` of `src`.
fn count_lf<S: ByteSource + ?Sized>(src: &S, from: u64, to: u64) -> u64 {
    let mut pos = from;
    let mut n = 0u64;
    while pos < to {
        let len = usize::try_from(to - pos).unwrap_or(usize::MAX).min(SCAN);
        let w = src.window(pos, len);
        let b = w.bytes();
        let s = usize::try_from(pos).unwrap_or(usize::MAX);
        let span = b.range(s..s.saturating_add(len)).unwrap_or(&[]);
        if span.is_empty() {
            break;
        }
        n += memchr::memchr_iter(b'\n', span).count() as u64;
        pos += span.len() as u64;
    }
    n
}

/// Offset of the first newline in `[from, to)`.
fn first_lf<S: ByteSource + ?Sized>(src: &S, from: u64, to: u64) -> Option<u64> {
    nth_lf_in(src, from, to, 0)
}

/// Line structure of an edited document: newlines per piece, and its long lines.
#[derive(Clone, Debug, Default)]
pub struct PieceLines {
    pieces: Vec<Piece>,
    /// Logical start of piece `i`; the last entry is the total length.
    lstart: Vec<u64>,
    /// Newlines before piece `i`; the last entry is the total.
    nl: Vec<u64>,
    /// For an Orig piece: newlines before its start in the base file.
    base_nl: Vec<u64>,
    long: Vec<LongLine>,
}

impl PieceLines {
    /// `None` while the base file is still being indexed (its line table is incomplete).
    pub fn build(src: &EditedSource, skel: &Skeleton) -> Option<Self> {
        if !skel.complete {
            return None;
        }
        let pieces = src.map.pieces.pieces().to_vec();
        let mut lstart = Vec::with_capacity(pieces.len() + 1);
        let mut nl = Vec::with_capacity(pieces.len() + 1);
        let mut base_nl = Vec::with_capacity(pieces.len());
        let (mut l, mut n) = (0u64, 0u64);
        for p in &pieces {
            lstart.push(l);
            nl.push(n);
            match p.buf {
                Buf::Orig => {
                    let a = base_nl_before(skel, &src.base, p.start)?;
                    let b = base_nl_before(skel, &src.base, p.end())?;
                    base_nl.push(a);
                    n += b - a;
                }
                Buf::Add => {
                    base_nl.push(0);
                    let s = usize::try_from(p.start).ok()?;
                    let e = usize::try_from(p.end()).ok()?;
                    n += memchr::memchr_iter(b'\n', src.map.add.get(s..e)?).count() as u64;
                }
                Buf::Spill => {
                    base_nl.push(0);
                    n += src.map.spill.as_ref()?.count_lf(p.start, p.end());
                }
            }
            l += p.len;
        }
        lstart.push(l);
        nl.push(n);
        let mut out = Self {
            pieces,
            lstart,
            nl,
            base_nl,
            long: Vec::new(),
        };
        out.long = out.long_lines(src, skel);
        Some(out)
    }

    /// The long lines: the base file's that are still there whole (with the newlines around
    /// them), translated; plus the long ones among the lines that the edits touch.
    fn long_lines(&self, src: &EditedSource, skel: &Skeleton) -> Vec<LongLine> {
        let base_len = src.map.pieces.base_len();
        let last = self.pieces.len().saturating_sub(1);
        let mut out = Vec::new();
        for (i, p) in self.pieces.iter().enumerate() {
            if p.buf != Buf::Orig {
                continue;
            }
            let (ls, bn) = (self.ls(i), self.bnl(i));
            let from = skel.long_lines.partition_point(|x| x.start < p.start);
            for x in skel.long_lines.get(from..).unwrap_or(&[]) {
                let end = x.start + x.len; // its newline, or the end of the base
                if end > p.end() {
                    break;
                }
                let head = if x.start == 0 {
                    i == 0
                } else {
                    x.start > p.start
                };
                let tail = if end == base_len {
                    i == last && p.end() == base_len
                } else {
                    end < p.end()
                };
                if head && tail {
                    out.push(LongLine {
                        start: ls + (x.start - p.start),
                        len: x.len,
                        line: self.nl_at(i) + (x.line - bn),
                    });
                }
            }
        }
        // The lines around every edit site.
        let text = RawText {
            src,
            skel,
            pl: Some(self),
        };
        let len = text.len();
        for (a, b) in self.sites(base_len) {
            let (Some(f), Some(g)) = (text.line_of(a), text.line_of(b.min(len))) else {
                continue;
            };
            let Some(mut s) = text.line_start(f) else {
                continue;
            };
            for n in f..=g {
                let e = self.next_lf(src, skel, s).unwrap_or(len);
                if e - s > LONG_LINE {
                    out.push(LongLine {
                        start: s,
                        len: e - s,
                        line: n,
                    });
                }
                if e >= len {
                    break;
                }
                s = e + 1;
            }
        }
        out.sort_by_key(|x| x.start);
        out.dedup_by_key(|x| x.start);
        out
    }

    /// Logical ranges `[a, b]` where the document differs from the base: inserted bytes and
    /// the points where base bytes were removed.
    fn sites(&self, base_len: u64) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut push = |a: u64, b: u64| match out.last_mut() {
            Some(l) if a <= l.1 + 1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        };
        let mut next = Some(0u64);
        for (i, p) in self.pieces.iter().enumerate() {
            let l = self.ls(i);
            match p.buf {
                Buf::Orig => {
                    if next.is_some_and(|n| n != p.start) {
                        push(l, l);
                    }
                    next = Some(p.end());
                }
                Buf::Add | Buf::Spill => {
                    push(l, l + p.len);
                    next = None;
                }
            }
        }
        let total = self.lstart.last().copied().unwrap_or(0);
        if next.is_some_and(|n| n != base_len) {
            push(total, total);
        }
        out
    }

    /// The first newline at or after logical `from`, piece by piece: inside a base long line
    /// its end is looked up, elsewhere at most [`LONG_LINE`] bytes of a piece are scanned.
    fn next_lf(&self, src: &EditedSource, skel: &Skeleton, from: u64) -> Option<u64> {
        let mut i = self.piece_of(from)?;
        let mut at = from;
        while let Some(p) = self.pieces.get(i) {
            let ls = self.ls(i);
            let q = p.start + (at - ls);
            let found = match p.buf {
                Buf::Add => {
                    let s = usize::try_from(q).ok()?;
                    let e = usize::try_from(p.end()).ok()?;
                    memchr::memchr(b'\n', src.map.add.get(s..e)?).map(|k| q + k as u64)
                }
                Buf::Spill => src.map.spill.as_ref()?.nth_lf(q, p.end(), 0),
                Buf::Orig => {
                    let longs = &skel.long_lines;
                    let j = longs.partition_point(|x| x.start <= q);
                    match j.checked_sub(1).and_then(|j| longs.get(j)) {
                        Some(x) if q < x.start + x.len => {
                            let e = x.start + x.len;
                            (e < p.end()).then_some(e)
                        }
                        // Not within reach: the line goes on past this piece (a line not
                        // listed as long ends within LONG_LINE bytes).
                        _ => first_lf(&src.base, q, q.saturating_add(LONG_LINE + 1).min(p.end())),
                    }
                }
            };
            if let Some(e) = found {
                return Some(ls + (e - p.start));
            }
            i += 1;
            at = self.lstart.get(i).copied()?;
        }
        None
    }

    fn ls(&self, i: usize) -> u64 {
        self.lstart.get(i).copied().unwrap_or(0)
    }

    fn nl_at(&self, i: usize) -> u64 {
        self.nl.get(i).copied().unwrap_or(0)
    }

    fn bnl(&self, i: usize) -> u64 {
        self.base_nl.get(i).copied().unwrap_or(0)
    }

    fn piece_of(&self, off: u64) -> Option<usize> {
        let i = self.lstart.partition_point(|&s| s <= off).checked_sub(1)?;
        (i < self.pieces.len()).then_some(i)
    }
}

/// Line access to the logical document. `pl` must be given exactly when it has edits.
#[derive(Clone, Copy)]
pub struct RawText<'a> {
    pub src: &'a EditedSource,
    pub skel: &'a Skeleton,
    pub pl: Option<&'a PieceLines>,
}

impl<'a> RawText<'a> {
    pub fn new(src: &'a EditedSource, skel: &'a Skeleton, pl: Option<&'a PieceLines>) -> Self {
        Self { src, skel, pl }
    }

    pub fn len(&self) -> u64 {
        self.src.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Logical bytes whose lines are known (all of them once indexed).
    pub fn known(&self) -> u64 {
        match self.pl {
            Some(_) => self.len(),
            None if self.skel.complete => self.len(),
            None => self.skel.indexed_until.min(self.len()),
        }
    }

    pub fn complete(&self) -> bool {
        self.pl.is_some() || self.skel.complete
    }

    /// Lines of the document once complete; while indexing, those known so far plus an
    /// estimate for the rest (at the density seen so far).
    pub fn line_count(&self) -> u64 {
        let known = self.known();
        let nl = self.nl_before(known).unwrap_or(0);
        if self.complete() || known == 0 {
            return nl + 1;
        }
        let est = nl as f64 / known as f64 * self.len() as f64;
        (est as u64).max(nl) + 1
    }

    /// Newlines before logical offset `off`.
    pub fn nl_before(&self, off: u64) -> Option<u64> {
        let Some(pl) = self.pl else {
            return base_nl_before(self.skel, &self.src.base, off.min(self.len()));
        };
        let off = off.min(self.len());
        if off == self.len() {
            return pl.nl.last().copied();
        }
        let i = pl.piece_of(off)?;
        let p = pl.pieces.get(i)?;
        let into = off - pl.ls(i);
        Some(
            pl.nl_at(i)
                + match p.buf {
                    Buf::Orig => {
                        base_nl_before(self.skel, &self.src.base, p.start + into)? - pl.bnl(i)
                    }
                    Buf::Add => {
                        let s = usize::try_from(p.start).ok()?;
                        let e = usize::try_from(p.start + into).ok()?;
                        memchr::memchr_iter(b'\n', self.src.map.add.get(s..e)?).count() as u64
                    }
                    Buf::Spill => self
                        .src
                        .map
                        .spill
                        .as_ref()?
                        .count_lf(p.start, p.start + into),
                },
        )
    }

    /// 0-based line of logical offset `off`.
    pub fn line_of(&self, off: u64) -> Option<u64> {
        self.nl_before(off)
    }

    /// Offset of the newline with `k` newlines before it.
    pub fn nth_lf(&self, k: u64) -> Option<u64> {
        let Some(pl) = self.pl else {
            return base_nth_lf(self.skel, &self.src.base, k);
        };
        // The piece holding it: the last one with fewer than k + 1 newlines before it.
        let i = pl.nl.partition_point(|&n| n <= k).checked_sub(1)?;
        let p = pl.pieces.get(i)?;
        if pl.nl.get(i + 1).is_none_or(|&n| n <= k) {
            return None;
        }
        let j = k - pl.nl_at(i);
        let at = match p.buf {
            Buf::Orig => base_nth_lf(self.skel, &self.src.base, pl.bnl(i) + j)? - p.start,
            Buf::Add => {
                let s = usize::try_from(p.start).ok()?;
                let e = usize::try_from(p.end()).ok()?;
                let bytes = self.src.map.add.get(s..e)?;
                memchr::memchr_iter(b'\n', bytes).nth(usize::try_from(j).ok()?)? as u64
            }
            Buf::Spill => self.src.map.spill.as_ref()?.nth_lf(p.start, p.end(), j)? - p.start,
        };
        Some(pl.ls(i) + at)
    }

    /// First byte of line `n`.
    pub fn line_start(&self, n: u64) -> Option<u64> {
        match n {
            0 => Some(0),
            _ => self.nth_lf(n - 1).map(|p| p + 1),
        }
    }

    pub fn long_lines(&self) -> &[LongLine] {
        match self.pl {
            Some(pl) => &pl.long,
            None => &self.skel.long_lines,
        }
    }

    /// The long line starting at `start`, if it is one.
    pub fn long_at(&self, start: u64) -> Option<LongLine> {
        let l = self.long_lines();
        l.binary_search_by_key(&start, |x| x.start)
            .ok()
            .and_then(|i| l.get(i).copied())
    }

    /// End of the content of the line starting at `start`: its newline, or the end of the
    /// document; `None` if that is past what is known. A line not in the long list is at most
    /// [`LONG_LINE`] bytes, so this never scans more than that.
    pub fn line_end(&self, start: u64) -> Option<u64> {
        if let Some(x) = self.long_at(start) {
            return Some(x.start + x.len);
        }
        let known = self.known();
        let to = start.saturating_add(LONG_LINE + 1).min(known);
        if let Some(e) = first_lf(self.src, start, to) {
            return Some(e);
        }
        (known >= self.len() && to >= known).then_some(self.len())
    }

    /// Newlines in logical `[a, b)` (counted, not looked up: for short ranges).
    pub fn count_lf(&self, a: u64, b: u64) -> u64 {
        count_lf(self.src, a, b)
    }
}

/// Row layout: lines are one row each, long lines `ceil(len / wb)` rows.
#[derive(Clone, Debug)]
pub struct Rows {
    pub wb: u64,
    /// Per long line: its line number and the extra rows of the long lines before it.
    longs: Vec<(u64, u64, u64)>,
    lines: u64,
    extra: u64,
}

/// Rows of a long line of `len` bytes.
fn rows_of(len: u64, wb: u64) -> u64 {
    len.div_ceil(wb.max(1)).max(1)
}

impl Rows {
    pub fn new(text: &RawText<'_>, wb: u64) -> Self {
        let wb = wb.max(16);
        let mut longs = Vec::with_capacity(text.long_lines().len());
        let mut extra = 0u64;
        for x in text.long_lines() {
            let r = rows_of(x.len, wb);
            longs.push((x.line, r, extra));
            extra += r - 1;
        }
        Self {
            wb,
            longs,
            lines: text.line_count(),
            extra,
        }
    }

    pub fn total(&self) -> u64 {
        self.lines + self.extra
    }

    /// First row of line `n`.
    pub fn row_of_line(&self, n: u64) -> u64 {
        let i = self.longs.partition_point(|x| x.0 < n);
        let before = match i.checked_sub(1).and_then(|j| self.longs.get(j)) {
            Some(&(_, r, e)) => e + r - 1,
            None => 0,
        };
        n + before
    }

    /// (line, row within it) of row `r`.
    pub fn line_of_row(&self, r: u64) -> (u64, u64) {
        // The last long line whose first row is at or before r.
        let i = self.longs.partition_point(|x| x.0 + x.2 <= r);
        match i.checked_sub(1).and_then(|j| self.longs.get(j)) {
            Some(&(line, rows, e)) => {
                let first = line + e;
                if r < first + rows {
                    (line, r - first)
                } else {
                    (r - (e + rows - 1), 0)
                }
            }
            None => (r, 0),
        }
    }

    /// Rows of the line starting at `start` (1 unless it is long).
    pub fn rows_in(&self, text: &RawText<'_>, start: u64) -> u64 {
        text.long_at(start).map_or(1, |x| rows_of(x.len, self.wb))
    }
}

/// A row on screen: part of a line, `[start, end)` of logical bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub line: u64,
    /// Row within its line (0 unless the line is long).
    pub k: u64,
    pub start: u64,
    pub end: u64,
    /// First byte of the line and the end of its content (its newline or the end of the
    /// document).
    pub line_start: u64,
    pub line_end: u64,
    /// Last row of its line.
    pub last: bool,
}

/// First byte at or after `pos` that starts a UTF-8 character (at most 3 steps).
fn char_ceil(src: &EditedSource, pos: u64, end: u64) -> u64 {
    if pos >= end {
        return end;
    }
    let b = src.read_range(pos, (pos + 4).min(end));
    let skip = b.iter().take_while(|&&c| c & 0xC0 == 0x80).count().min(3);
    pos + skip as u64
}

/// The rows of a line (`start`..`end` its content), from row `k`.
fn row_in(rows: &Rows, src: &EditedSource, line: u64, s: u64, e: u64, k: u64, long: bool) -> Row {
    let (a, b, last) = if long {
        let n = rows_of(e - s, rows.wb);
        let a = char_ceil(src, s.saturating_add(k * rows.wb), e);
        let b = if k + 1 >= n {
            e
        } else {
            char_ceil(src, s.saturating_add((k + 1) * rows.wb), e)
        };
        (a, b, k + 1 >= n)
    } else {
        (s, e, true)
    };
    Row {
        line,
        k,
        start: a,
        end: b,
        line_start: s,
        line_end: e,
        last,
    }
}

/// Rows from row `r` on, in order (as many as are taken). Stops at the end of the document
/// or of what is known.
pub fn rows_from<'a>(text: RawText<'a>, rows: &'a Rows, r: u64) -> impl Iterator<Item = Row> + 'a {
    let (line, k) = rows.line_of_row(r);
    let mut cur: Option<Row> = text.line_start(line).and_then(|s| {
        let e = text.line_end(s)?;
        let long = text.long_at(s).is_some();
        let k = if long {
            k.min(rows_of(e - s, rows.wb) - 1)
        } else {
            0
        };
        Some(row_in(rows, text.src, line, s, e, k, long))
    });
    std::iter::from_fn(move || {
        let row = cur?;
        cur = if !row.last {
            Some(row_in(
                rows,
                text.src,
                row.line,
                row.line_start,
                row.line_end,
                row.k + 1,
                true,
            ))
        } else if row.line_end < text.len() {
            let s = row.line_end + 1;
            text.line_end(s).map(|e| {
                let long = text.long_at(s).is_some();
                row_in(rows, text.src, row.line + 1, s, e, 0, long)
            })
        } else {
            None
        };
        Some(row)
    })
}

/// The row holding logical offset `off` (the cursor's row), as a row number.
pub fn row_of_offset(text: &RawText<'_>, rows: &Rows, off: u64) -> Option<u64> {
    let line = text.line_of(off)?;
    let s = text.line_start(line)?;
    let k = if text.long_at(s).is_some() {
        // Byte rows, nudged forward to a character start: a row's first byte may lie a little
        // after `s + k * wb`.
        let mut k = (off - s) / rows.wb;
        let e = text.line_end(s)?;
        if k > 0 && char_ceil(text.src, s + k * rows.wb, e) > off {
            k -= 1;
        }
        k
    } else {
        0
    };
    Some(rows.row_of_line(line) + k)
}

/// Syntax classes of `bytes` (a row's text) starting in a string or not: (class, byte
/// range) spans, and whether a string is still open at the end. A string followed by `:` on
/// the same row is a key.
pub fn lex(bytes: &[u8], in_string: bool) -> (Vec<(Tok, std::ops::Range<usize>)>, bool) {
    let mut out: Vec<(Tok, std::ops::Range<usize>)> = Vec::new();
    let mut i = 0usize;
    let n = bytes.len();
    let string_end = |from: usize| -> (usize, bool) {
        let mut j = from;
        let mut esc = false;
        while let Some(&c) = bytes.get(j) {
            j += 1;
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                return (j, false);
            }
        }
        (j, true)
    };
    let mut open = false;
    if in_string {
        let (j, still) = string_end(0);
        out.push((Tok::Str, 0..j));
        i = j;
        open = still;
    }
    while i < n {
        let c = bytes.get(i).copied().unwrap_or(b' ');
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'"' => {
                let (j, still) = string_end(i + 1);
                out.push((Tok::Str, i..j));
                open = still;
                i = j;
            }
            b'{' | b'}' | b'[' | b']' | b',' => {
                out.push((Tok::Punct, i..i + 1));
                i += 1;
            }
            b':' => {
                // The string before it (whitespace between) is a key.
                if let Some(last) = out.last_mut()
                    && last.0 == Tok::Str
                    && bytes
                        .get(last.1.end..i)
                        .is_some_and(|g| g.iter().all(|b| b.is_ascii_whitespace()))
                {
                    last.0 = Tok::Key;
                }
                out.push((Tok::Punct, i..i + 1));
                i += 1;
            }
            _ => {
                let j = bytes
                    .iter()
                    .skip(i)
                    .position(|d| b" \t\r\n,:]}[{\"".contains(d))
                    .map_or(n, |p| i + p)
                    .max(i + 1);
                let word = bytes.get(i..j).unwrap_or(&[]);
                let tok = match c {
                    b'-' | b'0'..=b'9' => Tok::Num,
                    _ if matches!(word, b"true" | b"false" | b"null") => Tok::Lit,
                    _ => Tok::Invalid,
                };
                out.push((tok, i..j));
                i = j;
            }
        }
    }
    (out, open)
}

#[cfg(test)]
mod tests;
