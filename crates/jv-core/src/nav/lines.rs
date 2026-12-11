//! Text view: the document pretty-printed, one element per line, without materializing it.
//!
//! The layout is fixed: two-space indent per depth, `"key": value`, a closing line for every
//! non-empty container, a comma after every element but the last; keys and scalars are shown
//! as their raw source bytes (only whitespace is re-laid out). Optionally a short leaf container
//! ([`INLINE_MAX_SPAN`]) takes one line (`[1, 2, 3]`). Line numbers come from the indexer's
//! counts on big containers and checkpoints ([`crate::index::PrettyLines`]); between
//! checkpoints and inside small containers they are counted from the window tape. The tape
//! counts follow the same rules as the indexer, so both agree.
//!
//! Not available for an edited document yet: the counts do not follow edits.

use super::{ChildInfo, Doc, NodeRef};
use crate::bytes::{ByteSource, Bytes};
use crate::index::{INLINE_MAX_SPAN, OPEN_END};
use crate::text::value_after_key;
use crate::window::{Kind, Tape};

/// Lines of a big container still open during indexing: unknown, and everything after it is
/// not indexed yet, so it is treated as reaching past any line asked for.
const OPEN_LINES: u64 = u64::MAX / 4;

/// Children fetched per step while walking or seeking.
const BATCH: usize = 128;

/// Bytes of one key or scalar shown on a line; the rest is summarized.
pub const TOKEN_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// Short leaf containers on one line.
    pub inline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// `"key": {` — first line of a multi-line container.
    Open,
    /// `}` — last line of a multi-line container.
    Close,
    /// A scalar, an empty container or a container shown on one line.
    Leaf,
}

/// One line of the text view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Ordinal path of the node from the virtual root (the JSON value is `[0]`).
    pub path: Vec<u64>,
    pub part: Part,
    pub info: ChildInfo,
    /// Last child of its parent, or a top-level value: no trailing comma.
    pub last: bool,
}

impl Line {
    pub fn depth(&self) -> usize {
        self.path.len().saturating_sub(1)
    }
}

/// Syntax class of a span of a rendered line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Key,
    Str,
    Num,
    Lit,
    Punct,
    Invalid,
    /// A token cut at [`TOKEN_CAP`]: the text says how much is left.
    More,
}

/// A rendered line: indentation depth and the text in syntax-classed spans.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
    pub depth: usize,
    pub spans: Vec<(Tok, String)>,
}

impl Rendered {
    /// The line as plain text with a two-space indent.
    pub fn text(&self) -> String {
        let mut s = "  ".repeat(self.depth);
        for (_, t) in &self.spans {
            s.push_str(t);
        }
        s
    }
}

#[derive(Clone, Copy, Debug)]
struct Kid {
    info: ChildInfo,
    lines: u64,
}

/// End (after the closing bracket) of a container starting at `start`, if its whole span is at
/// most [`INLINE_MAX_SPAN`] bytes.
fn short_span_end(b: Bytes<'_>, start: u64) -> Option<u64> {
    let s = usize::try_from(start).ok()?;
    let max = s + usize::try_from(INLINE_MAX_SPAN).ok()?;
    let (mut depth, mut in_str, mut esc) = (0u32, false, false);
    let mut i = s;
    while i < max {
        let c = *b.get(i)?;
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (false, b'\\') => esc = true,
                (false, b'"') => in_str = false,
                _ => {}
            }
        } else {
            match c {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i as u64 + 1);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn value_start(b: Bytes<'_>, tape: &Tape, i: usize) -> Option<u64> {
    let node = tape.node(i)?;
    let start = tape.start(i)?;
    if node.has_key() {
        value_after_key(b, start)
    } else {
        Some(start)
    }
}

impl<S: ByteSource + ?Sized> Doc<'_, S> {
    /// Whether the text view can show this document.
    pub fn text_supported(&self) -> bool {
        !self.ix.edited()
    }

    /// Lines of a big container in the layout.
    fn big_lines(&self, idx: u32, layout: Layout) -> u64 {
        match self.ix.indexed(idx) {
            Some(c) if c.end != OPEN_END => {
                c.pretty.lines - if layout.inline { c.pretty.saved } else { 0 }
            }
            _ => OPEN_LINES,
        }
    }

    /// Total lines of the document, `None` while it is still being indexed.
    pub fn text_line_count(&self, layout: Layout) -> Option<u64> {
        if !self.text_supported() || !self.ix.skel.complete {
            return None;
        }
        Some(self.big_lines(0, layout))
    }

    /// Total lines, or while indexing an estimate from the lines counted so far along the
    /// containers still open (lines per byte up to the last checkpoint, scaled to the file).
    pub fn text_line_estimate(&self, l: Layout) -> u64 {
        if let Some(n) = self.text_line_count(l) {
            return n;
        }
        let skel = self.ix.skel;
        let (mut idx, mut lines, mut pos) = (0u32, 0u64, 0u64);
        while let Some(c) = self.ix.indexed(idx) {
            if let (Some(m), Some(ck)) = (c.pretty.marks.last(), c.checkpoints.last()) {
                lines += m.lines_before - if l.inline { m.saved_before } else { 0 };
                pos = ck.offset;
            }
            let child = skel
                .containers
                .iter()
                .enumerate()
                .rev()
                .take_while(|(i, _)| *i > idx as usize)
                .find(|(_, k)| k.parent == idx && k.end == OPEN_END)
                .and_then(|(i, _)| u32::try_from(i).ok());
            match child {
                Some(k) => {
                    idx = k;
                    lines += 1;
                }
                None => break,
            }
        }
        if pos == 0 {
            return lines.max(1);
        }
        let est = lines as f64 / pos as f64 * skel.file_len as f64;
        (est as u64).max(lines)
    }

    /// Lines of the subtree at tape node `i` (counted bottom-up over the tape).
    fn tape_lines(&self, b: Bytes<'_>, tape: &Tape, i: usize, info: &ChildInfo, l: Layout) -> u64 {
        if let Some(idx) = info.big {
            return self.big_lines(idx, l);
        }
        let Some(node) = tape.node(i) else { return 1 };
        if !node.kind().is_container() || node.n() == 0 {
            return 1;
        }
        let len = node.skip as usize;
        // (full lines, saved lines) per subtree node; scalars stay (1, 0).
        let mut acc = vec![(1u64, 0u64); len];
        for j in (i..i + len).rev() {
            let Some(n) = tape.node(j) else { continue };
            if !n.kind().is_container() || n.n() == 0 {
                continue;
            }
            let (mut lines, mut saved, mut leaf) = (2u64, 0u64, true);
            for c in tape.children(j) {
                let (cl, cs) = acc.get(c - i).copied().unwrap_or((1, 0));
                lines += cl;
                saved += cs;
                leaf &= cl == 1;
            }
            if leaf
                && !n.partial()
                && value_start(b, tape, j)
                    .and_then(|v| short_span_end(b, v))
                    .is_some()
            {
                saved += lines - 1;
            }
            if let Some(a) = acc.get_mut(j - i) {
                *a = (lines, saved);
            }
        }
        let (lines, saved) = acc.first().copied().unwrap_or((1, 0));
        lines - if l.inline { saved } else { 0 }
    }

    fn kids(&self, node: NodeRef, from: u64, count: usize, l: Layout) -> Vec<Kid> {
        self.children_with(node, from, count, |b, tape, i, info| Kid {
            lines: self.tape_lines(b, tape, i, &info, l),
            info,
        })
    }

    /// The child of `node` holding relative line `line`: (child, lines before it).
    fn kid_at_line(&self, node: NodeRef, line: u64, l: Layout) -> Option<(Kid, u64)> {
        let (mut ord, mut acc) = (0u64, 0u64);
        if let NodeRef::Big(idx) = node {
            let c = self.ix.indexed(idx)?;
            let adj = |m: &crate::index::LineCkpt| {
                m.lines_before - if l.inline { m.saved_before } else { 0 }
            };
            let k = c.pretty.marks.partition_point(|m| adj(m) <= line);
            if let (Some(m), Some(ck)) = (
                k.checked_sub(1).and_then(|k| c.pretty.marks.get(k)),
                k.checked_sub(1).and_then(|k| c.checkpoints.get(k)),
            ) {
                (ord, acc) = (ck.ordinal, adj(m));
            }
        }
        loop {
            let batch = self.kids(node, ord, BATCH, l);
            if batch.is_empty() {
                return None;
            }
            for k in &batch {
                if line < acc + k.lines {
                    return Some((*k, acc));
                }
                acc += k.lines;
            }
            ord += batch.len() as u64;
        }
    }

    /// Lines of `node`'s children before ordinal `ord`.
    fn lines_before(&self, node: NodeRef, ord: u64, l: Layout) -> Option<u64> {
        let (mut from, mut acc) = (0u64, 0u64);
        if let NodeRef::Big(idx) = node {
            let c = self.ix.indexed(idx)?;
            let k = c.checkpoints.partition_point(|ck| ck.ordinal <= ord);
            if let (Some(m), Some(ck)) = (
                k.checked_sub(1).and_then(|k| c.pretty.marks.get(k)),
                k.checked_sub(1).and_then(|k| c.checkpoints.get(k)),
            ) {
                from = ck.ordinal;
                acc = m.lines_before - if l.inline { m.saved_before } else { 0 };
            }
        }
        while from < ord {
            let want = usize::try_from(ord - from)
                .unwrap_or(usize::MAX)
                .min(BATCH * 8);
            let batch = self.kids(node, from, want, l);
            if batch.is_empty() {
                return None;
            }
            acc += batch.iter().map(|k| k.lines).sum::<u64>();
            from += batch.len() as u64;
        }
        Some(acc)
    }

    /// First line of the node at `path` (its `Open` or `Leaf` line); with `close`, the line of
    /// its `Close` (or its only line). A node inside a container shown on one line is on that
    /// line.
    pub fn text_line_of(&self, path: &[u64], close: bool, l: Layout) -> Option<u64> {
        if !self.text_supported() || path.is_empty() {
            return None;
        }
        let mut node = self.root();
        let mut line = 0u64;
        for (d, &ord) in path.iter().enumerate() {
            line += self.lines_before(node, ord, l)?;
            let kid = self.kids(node, ord, 1, l).into_iter().next()?;
            if d + 1 == path.len() {
                if close {
                    line += kid.lines - 1;
                }
                return Some(line);
            }
            if kid.lines == 1 {
                return Some(line); // a one-line container: its members are on its line
            }
            node = kid.info.node_ref()?;
            line += 1; // the container's opening line
        }
        Some(line)
    }

    /// Lines from `first` on, in order (take as many as needed).
    pub fn text_lines(&self, first: u64, l: Layout) -> TextLines<'_, '_, S> {
        let mut it = TextLines {
            doc: self,
            layout: l,
            frames: Vec::new(),
            path: Vec::new(),
        };
        if !self.text_supported() {
            return it;
        }
        it.frames.push(Frame {
            node: self.root(),
            count: self.ix.root_children(),
            info: None,
            last: true,
            next: 0,
            buf: Vec::new(),
            buf_from: 0,
        });
        let mut rem = first;
        while let Some(top) = it.frames.last_mut() {
            let Some((kid, before)) = self.kid_at_line(top.node, rem, l) else {
                top.next = top.count; // past the end
                break;
            };
            let r = rem - before;
            let ord = kid.info.ordinal;
            let node_ref = kid.info.node_ref();
            if kid.lines == 1 || r == 0 || node_ref.is_none() {
                top.next = ord;
                break;
            }
            top.next = ord + 1;
            // Top-level values (the JSON value, NDJSON records) take no comma.
            let last = ord + 1 == top.count || it.frames.len() == 1;
            let Some(node) = node_ref else { break };
            let count = kid.info.n;
            let close = r == kid.lines - 1;
            it.frames.push(Frame {
                node,
                count,
                info: Some(kid.info),
                last,
                next: if close { count } else { 0 },
                buf: Vec::new(),
                buf_from: 0,
            });
            it.path.push(ord);
            if close {
                break;
            }
            rem = r - 1;
        }
        it
    }

    /// Text of a line, keys and scalars cut at `cap` bytes.
    pub fn render_line(&self, line: &Line, cap: usize) -> Rendered {
        let mut out = Rendered {
            depth: line.depth(),
            spans: Vec::new(),
        };
        let info = &line.info;
        if line.part != Part::Close
            && let Some(k) = info.key
        {
            self.push_string(&mut out.spans, Tok::Key, k, cap);
            out.spans.push((Tok::Punct, ": ".into()));
        }
        let (open, close) = if info.kind == Kind::Object {
            ("{", "}")
        } else {
            ("[", "]")
        };
        match (line.part, info.kind.is_container()) {
            (Part::Open, _) => out.spans.push((Tok::Punct, open.into())),
            (Part::Close, _) => out.spans.push((Tok::Punct, close.into())),
            (Part::Leaf, true) if info.n == 0 => {
                out.spans.push((Tok::Punct, format!("{open}{close}")));
            }
            (Part::Leaf, true) => self.push_inline(&mut out.spans, info.value),
            (Part::Leaf, false) => self.push_scalar(&mut out.spans, info, cap),
        }
        if !line.last && line.part != Part::Open {
            out.spans.push((Tok::Punct, ",".into()));
        }
        out
    }

    fn push_string(&self, spans: &mut Vec<(Tok, String)>, tok: Tok, quote: u64, cap: usize) {
        let w = self.src.window(quote, cap + 2);
        let b = w.bytes();
        let Ok(s) = usize::try_from(quote) else {
            return;
        };
        let (mut i, mut esc) = (s + 1, false);
        let limit = s + 1 + cap;
        while let Some(&c) = b.get(i) {
            i += 1;
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                spans.push((
                    tok,
                    String::from_utf8_lossy(b.range(s..i).unwrap_or(&[])).into(),
                ));
                return;
            }
            if i >= limit {
                break;
            }
        }
        spans.push((
            tok,
            String::from_utf8_lossy(b.range(s..i).unwrap_or(&[])).into(),
        ));
        spans.push((Tok::More, " …".into()));
    }

    fn push_scalar(&self, spans: &mut Vec<(Tok, String)>, info: &ChildInfo, cap: usize) {
        let tok = match info.kind {
            Kind::String => {
                return self.push_string(spans, Tok::Str, info.value, cap);
            }
            Kind::Number => Tok::Num,
            Kind::Null | Kind::True | Kind::False => Tok::Lit,
            _ => Tok::Invalid,
        };
        let len = usize::try_from(info.n).unwrap_or(usize::MAX).min(cap);
        let w = self.src.window(info.value, len);
        let b = w.bytes();
        let s = usize::try_from(info.value).unwrap_or(usize::MAX);
        let text = b.range(s..s.saturating_add(len)).unwrap_or(&[]);
        spans.push((tok, String::from_utf8_lossy(text).into()));
        if info.partial || (len as u64) < info.n {
            spans.push((Tok::More, " …".into()));
        }
    }

    /// A short leaf container on one line: its tokens with `, ` and `: ` between them.
    fn push_inline(&self, spans: &mut Vec<(Tok, String)>, start: u64) {
        let span = usize::try_from(INLINE_MAX_SPAN).unwrap_or(0);
        let w = self.src.window(start, span);
        let b = w.bytes();
        let Some(end) = short_span_end(b, start) else {
            return;
        };
        let (Ok(s), Ok(e)) = (usize::try_from(start), usize::try_from(end)) else {
            return;
        };
        let bytes = b.range(s..e).unwrap_or(&[]);
        // Tokens: (class, text); a string followed by ':' is a key.
        let mut toks: Vec<(Tok, String)> = Vec::new();
        let mut i = 0;
        while let Some(&c) = bytes.get(i) {
            match c {
                b' ' | b'\t' | b'\r' | b'\n' => i += 1,
                b'"' => {
                    let mut j = i + 1;
                    let mut esc = false;
                    while let Some(&d) = bytes.get(j) {
                        j += 1;
                        if esc {
                            esc = false;
                        } else if d == b'\\' {
                            esc = true;
                        } else if d == b'"' {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(bytes.get(i..j).unwrap_or(&[])).into();
                    toks.push((Tok::Str, text));
                    i = j;
                }
                b'{' | b'}' | b'[' | b']' => {
                    toks.push((Tok::Punct, (c as char).to_string()));
                    i += 1;
                }
                b',' => {
                    toks.push((Tok::Punct, ", ".into()));
                    i += 1;
                }
                b':' => {
                    if let Some(last) = toks.last_mut()
                        && last.0 == Tok::Str
                    {
                        last.0 = Tok::Key;
                    }
                    toks.push((Tok::Punct, ": ".into()));
                    i += 1;
                }
                _ => {
                    let j = bytes
                        .iter()
                        .skip(i)
                        .position(|d| b" \t\r\n,:]}".contains(d))
                        .map_or(bytes.len(), |p| i + p);
                    let text: String =
                        String::from_utf8_lossy(bytes.get(i..j).unwrap_or(&[])).into();
                    let tok = match c {
                        b'-' | b'0'..=b'9' => Tok::Num,
                        b't' | b'f' | b'n' => Tok::Lit,
                        _ => Tok::Invalid,
                    };
                    toks.push((tok, text));
                    i = j.max(i + 1);
                }
            }
        }
        spans.extend(toks);
    }
}

struct Frame {
    node: NodeRef,
    count: u64,
    /// The container this frame walks (its `Open` / `Close` lines); `None` for the root.
    info: Option<ChildInfo>,
    last: bool,
    /// Next child ordinal to emit.
    next: u64,
    buf: Vec<Kid>,
    buf_from: u64,
}

/// Iterator over text-view lines (see [`Doc::text_lines`]).
pub struct TextLines<'d, 'a, S: ByteSource + ?Sized> {
    doc: &'d Doc<'a, S>,
    layout: Layout,
    frames: Vec<Frame>,
    /// Ordinals of the containers entered (one per frame after the root).
    path: Vec<u64>,
}

impl<S: ByteSource + ?Sized> Iterator for TextLines<'_, '_, S> {
    type Item = Line;

    fn next(&mut self) -> Option<Line> {
        let doc = self.doc;
        let l = self.layout;
        let depth = self.frames.len();
        let top = self.frames.last_mut()?;
        if top.next < top.count {
            let ord = top.next;
            let have = ord
                .checked_sub(top.buf_from)
                .and_then(|o| usize::try_from(o).ok())
                .is_some_and(|o| o < top.buf.len());
            if !have {
                top.buf = doc.kids(top.node, ord, BATCH, l);
                top.buf_from = ord;
            }
            let kid = *top.buf.get(usize::try_from(ord - top.buf_from).ok()?)?;
            top.next += 1;
            let last = ord + 1 == top.count || depth == 1;
            let mut path = self.path.clone();
            path.push(ord);
            let node = kid.info.node_ref().filter(|_| kid.lines > 1);
            let Some(node) = node else {
                return Some(Line {
                    path,
                    part: Part::Leaf,
                    info: kid.info,
                    last,
                });
            };
            self.frames.push(Frame {
                node,
                count: kid.info.n,
                info: Some(kid.info),
                last,
                next: 0,
                buf: Vec::new(),
                buf_from: 0,
            });
            self.path.push(ord);
            return Some(Line {
                path,
                part: Part::Open,
                info: kid.info,
                last,
            });
        }
        if depth <= 1 {
            return None;
        }
        let f = self.frames.pop()?;
        let path = self.path.clone();
        self.path.pop();
        Some(Line {
            path,
            part: Part::Close,
            info: f.info?,
            last: f.last,
        })
    }
}

#[cfg(test)]
mod tests;
