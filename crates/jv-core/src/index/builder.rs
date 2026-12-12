//! Stage 2: token state machine → skeleton. Sequential, but runs on tokens instead of bytes
//! (typically 6–10× fewer items), and also records grammar errors with recovery.

use super::skeleton::{
    BigContainer, Checkpoint, ContainerKind, ContainerUpdate, INLINE_MAX_SPAN, LONG_LINE, LineCkpt,
    LineMark, LongLine, OPEN_END, PrettyLines, Skeleton, SkeletonDelta,
};
use crate::config::{Format, IndexConfig};
use crate::error::{ErrorKind, ParseError};
use crate::scan::{ChunkTokens, ScanState, Tok, tok_kind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Expect {
    ValueOrClose,
    Value,
    CommaOrClose,
    KeyOrClose,
    Key,
    Colon,
    MemberValue,
}

#[derive(Clone, Debug)]
pub(super) struct Frame {
    pub(super) start: u64,
    pub(super) kind: ContainerKind,
    pub(super) expect: Expect,
    pub(super) child_count: u64,
    pub(super) first_child: Option<u64>,
    pub(super) last_ckpt: u64,
    /// Checkpoints before promotion (ordinal > 0). Only allocates for containers with span > C.
    /// With their pretty line counts (one vector: a frame is pushed per container).
    pub(super) ckpts: Vec<(Checkpoint, LineCkpt)>,
    pub(super) skel: Option<u32>,
    /// Pretty lines of the children beyond one per child (added when a non-empty container child
    /// closes), and the lines the one-line layout saves among them. Kept off the per-value path:
    /// the children's lines are `child_count + extra`.
    pub(super) extra: u64,
    pub(super) saved: u64,
}

impl Frame {
    pub(super) fn new(start: u64, kind: ContainerKind) -> Self {
        let expect = match kind {
            ContainerKind::Object => Expect::KeyOrClose,
            ContainerKind::Array => Expect::ValueOrClose,
            ContainerKind::Root => Expect::Value,
        };
        Self {
            start,
            kind,
            expect,
            child_count: 0,
            first_child: None,
            last_ckpt: 0,
            ckpts: Vec::new(),
            skel: None,
            extra: 0,
            saved: 0,
        }
    }
}

/// Line table data for a chunk: `\n` count from the chunk start to every stride boundary, and
/// where its lines longer than [`LONG_LINE`] are (the raw text view wraps them).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineCounts {
    pub at_boundaries: Vec<u64>,
    pub total: u64,
    /// Chunk-relative offsets of the first and the last `\n`.
    pub first_lf: Option<u32>,
    pub last_lf: Option<u32>,
    /// Lines between two `\n`s of the chunk longer than [`LONG_LINE`]: (relative start,
    /// length without the `\n`, newlines in the chunk before it).
    pub long: Vec<(u32, u32, u64)>,
}

impl LineCounts {
    /// `base`: absolute start of the chunk. Boundary: `k * stride`, where
    /// `base < boundary <= base + len`.
    pub fn compute(chunk: &[u8], base: u64, stride: u64, out: &mut LineCounts) {
        out.at_boundaries.clear();
        out.total = 0;
        out.first_lf = None;
        out.last_lf = None;
        out.long.clear();
        if stride == 0 {
            return;
        }
        let end = base + chunk.len() as u64;
        let mut boundary = (base / stride + 1) * stride;
        let mut count = 0u64;
        let mut prev: Option<usize> = None;
        for p in memchr::memchr_iter(b'\n', chunk) {
            // A boundary at or before this newline does not count it.
            while boundary <= base + p as u64 {
                out.at_boundaries.push(count);
                boundary += stride;
            }
            match prev {
                Some(q) => {
                    let len = p - q - 1;
                    if len as u64 > LONG_LINE
                        && let (Ok(s), Ok(n)) = (u32::try_from(q + 1), u32::try_from(len))
                    {
                        out.long.push((s, n, count));
                    }
                }
                None => out.first_lf = u32::try_from(p).ok(),
            }
            prev = Some(p);
            count += 1;
        }
        while boundary <= end {
            out.at_boundaries.push(count);
            boundary += stride;
        }
        out.last_lf = prev.and_then(|p| u32::try_from(p).ok());
        out.total = count;
    }
}

/// Pretty lines of a closing container and the lines its subtree saves in the one-line layout
/// (see [`PrettyLines`]). A truncated container keeps a (synthetic) closing line and is never
/// shown on one line.
pub(super) fn pretty_of(f: &Frame, end: u64, truncated: bool) -> (u64, u64) {
    if f.child_count == 0 {
        return (1, f.saved);
    }
    let lines = f.child_count + f.extra + 2;
    // Leaf: every child is one line (`extra == 0`), so none was shown on one line either.
    let inline = !truncated && f.extra == 0 && end.saturating_sub(f.start) <= INLINE_MAX_SPAN;
    (lines, if inline { f.saved + lines - 1 } else { f.saved })
}

pub struct Builder {
    big_threshold: u64,
    checkpoint_gap: u64,
    max_errors: usize,
    /// Basis of the error storage limit: the chunk-local builder stores max_errors per segment.
    pub(super) error_floor: usize,
    ndjson: bool,
    pub(super) skel: Skeleton,
    pub(super) stack: Vec<Frame>,
    pub(super) promoted: usize,
    pub(super) last_string_start: Option<u64>,
    newlines_before: u64,
    /// Start and number of the line still open at the end of the bytes fed so far.
    line_start: u64,
    line_no: u64,
    // publication watermarks for deltas
    pub_containers: usize,
    pub_ckpts: Vec<usize>,
    pub_errors: usize,
    pub_lines: usize,
    pub_long: usize,
    dirty: Vec<u32>,
}

impl Builder {
    pub fn new(cfg: &IndexConfig, file_len: u64) -> Self {
        let mut skel = Skeleton::empty(cfg.format, file_len, cfg.line_stride);
        skel.line_table.push(LineMark {
            offset: 0,
            newlines_before: 0,
        });
        skel.containers.push(BigContainer {
            start: 0,
            end: OPEN_END,
            child_count: 0,
            parent: u32::MAX,
            kind: ContainerKind::Root,
            depth: 0,
            truncated: false,
            checkpoints: Vec::new(),
            pretty: PrettyLines::default(),
        });
        let mut root = Frame::new(0, ContainerKind::Root);
        root.skel = Some(0);
        Self {
            big_threshold: cfg.big_threshold,
            checkpoint_gap: cfg.checkpoint_gap,
            max_errors: cfg.max_errors,
            error_floor: 0,
            ndjson: cfg.format == Format::Ndjson,
            skel,
            stack: vec![root],
            promoted: 1,
            last_string_start: None,
            newlines_before: 0,
            line_start: 0,
            line_no: 0,
            pub_containers: 0,
            pub_ckpts: Vec::new(),
            pub_errors: 0,
            pub_lines: 0,
            pub_long: 0,
            dirty: Vec::new(),
        }
    }

    pub fn skeleton(&self) -> &Skeleton {
        &self.skel
    }

    pub fn set_file_len(&mut self, len: u64) {
        self.skel.file_len = len;
    }

    /// Processes the tokens of a chunk that went through Pass B (must be called in order).
    pub fn feed_chunk(&mut self, bytes: &[u8], base: u64, toks: &ChunkTokens, lines: &LineCounts) {
        let mut resets = toks.string_resets.iter().peekable();
        for &p in &toks.positions {
            let reset = resets.next_if_eq(&&p).is_some();
            let b = bytes.get(p as usize).copied().unwrap_or(b' ');
            self.token(base + u64::from(p), b, reset);
        }
        self.add_lines(base, lines);
        self.skel.indexed_until = base + bytes.len() as u64;
    }

    pub(crate) fn add_lines(&mut self, base: u64, lines: &LineCounts) {
        for &c in &lines.at_boundaries {
            let offset = self.skel.line_table.len() as u64 * self.skel.line_stride;
            self.skel.line_table.push(LineMark {
                offset,
                newlines_before: self.newlines_before + c,
            });
        }
        let before = self.newlines_before;
        self.newlines_before += lines.total;
        if let (Some(first), Some(last)) = (lines.first_lf, lines.last_lf) {
            self.long_line(self.line_start, base + u64::from(first));
            self.skel
                .long_lines
                .extend(lines.long.iter().map(|&(s, n, c)| LongLine {
                    start: base + u64::from(s),
                    len: u64::from(n),
                    line: before + c,
                }));
            self.line_start = base + u64::from(last) + 1;
            self.line_no = self.newlines_before;
        }
    }

    /// Records the line `[start, end)` (`end`: its newline or the end of the file) if it is
    /// long.
    fn long_line(&mut self, start: u64, end: u64) {
        let len = end.saturating_sub(start);
        if len > LONG_LINE {
            self.skel.long_lines.push(LongLine {
                start,
                len,
                line: self.line_no,
            });
        }
    }

    /// A single token (absolute position, byte, NDJSON string-reset flag).
    pub(crate) fn token(&mut self, pos: u64, b: u8, string_reset: bool) {
        self.promote(pos);
        match tok_kind(b) {
            Tok::Newline => self.newline(pos, string_reset),
            Tok::ObjOpen => self.open(pos, ContainerKind::Object),
            Tok::ArrOpen => self.open(pos, ContainerKind::Array),
            Tok::ObjClose => self.close(pos, ContainerKind::Object),
            Tok::ArrClose => self.close(pos, ContainerKind::Array),
            Tok::Comma => self.comma(pos),
            Tok::Colon => self.colon(pos),
            Tok::Str => {
                self.last_string_start = Some(pos);
                let key_expected = self.stack.last().is_some_and(|f| {
                    f.kind == ContainerKind::Object
                        && matches!(
                            f.expect,
                            Expect::KeyOrClose | Expect::Key | Expect::CommaOrClose
                        )
                });
                if key_expected {
                    if self.top_expect() == Some(Expect::CommaOrClose) {
                        self.error(pos, ErrorKind::MissingComma);
                    }
                    self.add_child(pos);
                    self.set_expect(Expect::Colon);
                } else {
                    self.value_start(pos);
                }
            }
            Tok::Scalar => self.value_start(pos),
        }
    }

    fn open(&mut self, pos: u64, kind: ContainerKind) {
        self.value_start(pos);
        self.stack.push(Frame::new(pos, kind));
    }

    pub(super) fn is_ndjson(&self) -> bool {
        self.ndjson
    }

    fn top_expect(&self) -> Option<Expect> {
        self.stack.last().map(|f| f.expect)
    }

    fn set_expect(&mut self, e: Expect) {
        if let Some(f) = self.stack.last_mut() {
            f.expect = e;
        }
    }

    pub(super) fn error(&mut self, offset: u64, kind: ErrorKind) {
        self.skel.error_count += 1;
        if self.skel.errors.len() - self.error_floor < self.max_errors {
            self.skel.errors.push(ParseError { offset, kind });
        }
    }

    /// Promotes containers at the bottom of the stack that have reached T (parent always
    /// before child).
    pub(super) fn promote(&mut self, pos: u64) {
        while let Some(f) = self.stack.get(self.promoted) {
            if pos + 1 - f.start < self.big_threshold {
                break;
            }
            let parent = self
                .promoted
                .checked_sub(1)
                .and_then(|i| self.stack.get(i))
                .and_then(|p| p.skel)
                .unwrap_or(u32::MAX);
            let idx = u32::try_from(self.skel.containers.len()).unwrap_or(u32::MAX);
            let depth = u32::try_from(self.promoted).unwrap_or(u32::MAX);
            let Some(f) = self.stack.get_mut(self.promoted) else {
                break;
            };
            let mut checkpoints = Vec::with_capacity(f.ckpts.len() + 1);
            let mut marks = Vec::with_capacity(f.ckpts.len() + 1);
            if let Some(first) = f.first_child {
                checkpoints.push(Checkpoint {
                    offset: first,
                    ordinal: 0,
                });
                marks.push(LineCkpt::default());
            }
            for (ck, m) in f.ckpts.drain(..) {
                checkpoints.push(ck);
                marks.push(m);
            }
            f.skel = Some(idx);
            self.skel.containers.push(BigContainer {
                start: f.start,
                end: OPEN_END,
                child_count: f.child_count,
                parent,
                kind: f.kind,
                depth,
                truncated: false,
                checkpoints,
                pretty: PrettyLines {
                    lines: 0,
                    saved: 0,
                    marks,
                },
            });
            self.promoted += 1;
        }
    }

    fn add_child(&mut self, pos: u64) {
        let gap = self.checkpoint_gap;
        let Some(f) = self.stack.last_mut() else {
            return;
        };
        let ordinal = f.child_count;
        f.child_count += 1;
        let mark = LineCkpt {
            lines_before: ordinal + f.extra,
            saved_before: f.saved,
        };
        let ckpt = if ordinal == 0 {
            f.first_child = Some(pos);
            f.last_ckpt = pos;
            Some(Checkpoint {
                offset: pos,
                ordinal,
            })
        } else if pos - f.last_ckpt >= gap {
            f.last_ckpt = pos;
            Some(Checkpoint {
                offset: pos,
                ordinal,
            })
        } else {
            None
        };
        match f.skel {
            Some(idx) => {
                if let Some(c) = self.skel.containers.get_mut(idx as usize) {
                    c.child_count = f.child_count;
                    if let Some(ck) = ckpt {
                        c.checkpoints.push(ck);
                        c.pretty.marks.push(mark);
                    }
                }
            }
            None => {
                if let Some(ck) = ckpt.filter(|c| c.ordinal > 0) {
                    f.ckpts.push((ck, mark));
                }
            }
        }
    }

    pub(super) fn value_start(&mut self, pos: u64) {
        let Some(f) = self.stack.last() else { return };
        let (kind, expect) = (f.kind, f.expect);
        match (kind, expect) {
            (ContainerKind::Object, Expect::MemberValue) => {}
            (ContainerKind::Object, Expect::Colon) => {
                self.error(pos, ErrorKind::MissingColon);
            }
            (ContainerKind::Object, Expect::KeyOrClose | Expect::Key) => {
                self.error(pos, ErrorKind::ExpectedKey);
                self.add_child(pos);
            }
            (ContainerKind::Root, Expect::CommaOrClose) => {
                if self.ndjson {
                    self.error(pos, ErrorKind::MultipleValuesOnLine);
                }
                self.add_child(pos);
            }
            (_, Expect::CommaOrClose) => {
                self.error(pos, ErrorKind::MissingComma);
                self.add_child(pos);
            }
            _ => self.add_child(pos),
        }
        self.set_expect(Expect::CommaOrClose);
    }

    fn pop(&mut self, end: u64, truncated: bool) {
        if self.stack.len() <= 1 {
            return;
        }
        let Some(f) = self.stack.pop() else { return };
        self.promoted = self.promoted.min(self.stack.len());
        let (lines, saved) = pretty_of(&f, end, truncated);
        if let Some(p) = self.stack.last_mut() {
            p.extra += lines - 1;
            p.saved += saved;
        }
        if let Some(idx) = f.skel {
            if let Some(c) = self.skel.containers.get_mut(idx as usize) {
                c.end = end;
                c.child_count = f.child_count;
                c.truncated = truncated;
                c.pretty.lines = lines;
                c.pretty.saved = saved;
            }
            self.dirty.push(idx);
        }
    }

    fn close(&mut self, pos: u64, kind: ContainerKind) {
        let Some(top) = self.stack.last() else { return };
        if top.kind == kind {
            match top.expect {
                Expect::Value | Expect::Key => self.error(pos, ErrorKind::TrailingComma),
                Expect::Colon | Expect::MemberValue => self.error(pos, ErrorKind::ExpectedValue),
                _ => {}
            }
            self.pop(pos + 1, false);
            return;
        }
        // Mismatched bracket: if a matching one is deeper, close up to it; otherwise drop it.
        let matching = self
            .stack
            .iter()
            .rposition(|f| f.kind == kind)
            .filter(|&i| i > 0);
        match matching {
            Some(i) => {
                self.error(pos, ErrorKind::MismatchedClose);
                while self.stack.len() > i + 1 {
                    self.pop(pos, true);
                }
                self.pop(pos + 1, false);
            }
            None => self.error(pos, ErrorKind::UnexpectedClose),
        }
    }

    fn comma(&mut self, pos: u64) {
        let Some(f) = self.stack.last() else { return };
        match (f.kind, f.expect) {
            (ContainerKind::Array, Expect::CommaOrClose) => self.set_expect(Expect::Value),
            (ContainerKind::Object, Expect::CommaOrClose) => self.set_expect(Expect::Key),
            (ContainerKind::Object, Expect::MemberValue | Expect::Colon) => {
                self.error(pos, ErrorKind::ExpectedValue);
                self.set_expect(Expect::Key);
            }
            (ContainerKind::Object, _) => self.error(pos, ErrorKind::ExpectedKey),
            (ContainerKind::Array, _) => self.error(pos, ErrorKind::ExpectedValue),
            (ContainerKind::Root, _) => self.error(pos, ErrorKind::UnexpectedChar),
        }
    }

    fn colon(&mut self, pos: u64) {
        match self.stack.last() {
            Some(f) if f.kind == ContainerKind::Object && f.expect == Expect::Colon => {
                self.set_expect(Expect::MemberValue);
            }
            _ => self.error(pos, ErrorKind::UnexpectedChar),
        }
    }

    fn newline(&mut self, pos: u64, string_reset: bool) {
        if !self.ndjson {
            return;
        }
        if string_reset {
            let at = self.last_string_start.unwrap_or(pos);
            self.error(at, ErrorKind::UnterminatedString);
        }
        if self.stack.len() > 1 {
            self.error(pos, ErrorKind::UnterminatedLine);
            while self.stack.len() > 1 {
                self.pop(pos, true);
            }
        }
        self.set_expect(Expect::Value);
    }

    /// End of file: unclosed string / containers → error; containers close as truncated.
    pub fn finish(&mut self, exit: ScanState) {
        let len = self.skel.file_len;
        if exit.in_string {
            let at = self.last_string_start.unwrap_or(len);
            self.error(at, ErrorKind::UnterminatedString);
        }
        if self.stack.len() > 1 {
            // A container open until EOF has span len - start: if that is >= T, it goes into
            // the skeleton.
            self.promote(len.saturating_sub(1));
            self.error(len, ErrorKind::UnexpectedEof);
            while self.stack.len() > 1 {
                self.pop(len, true);
            }
        }
        if let Some(root) = self.stack.first() {
            let (count, lines, saved) =
                (root.child_count, root.child_count + root.extra, root.saved);
            if let Some(c) = self.skel.containers.first_mut() {
                c.end = len;
                c.child_count = count;
                c.pretty.lines = lines;
                c.pretty.saved = saved;
            }
        }
        self.long_line(self.line_start, len);
        self.dirty.push(0);
        self.skel.indexed_until = len;
        self.skel.complete = true;
    }

    /// Changes since the last call.
    pub fn take_delta(&mut self) -> SkeletonDelta {
        let published = self.pub_containers;
        let new_containers = self
            .skel
            .containers
            .get(published..)
            .unwrap_or(&[])
            .to_vec();
        self.pub_ckpts
            .extend(new_containers.iter().map(|c| c.checkpoints.len()));
        self.pub_containers = self.skel.containers.len();

        let mut idxs: Vec<u32> = std::mem::take(&mut self.dirty);
        idxs.extend(self.stack.iter().filter_map(|f| f.skel));
        idxs.retain(|&i| (i as usize) < published);
        idxs.sort_unstable();
        idxs.dedup();
        let mut updates = Vec::with_capacity(idxs.len());
        for idx in idxs {
            let i = idx as usize;
            let (Some(c), Some(seen)) = (self.skel.containers.get(i), self.pub_ckpts.get_mut(i))
            else {
                continue;
            };
            updates.push(ContainerUpdate {
                idx,
                child_count: c.child_count,
                end: c.end,
                truncated: c.truncated,
                new_checkpoints: c.checkpoints.get(*seen..).unwrap_or(&[]).to_vec(),
                lines: c.pretty.lines,
                saved: c.pretty.saved,
                new_marks: c.pretty.marks.get(*seen..).unwrap_or(&[]).to_vec(),
            });
            *seen = c.checkpoints.len();
        }

        let new_errors = self
            .skel
            .errors
            .get(self.pub_errors..)
            .unwrap_or(&[])
            .to_vec();
        self.pub_errors = self.skel.errors.len();
        let new_lines = self
            .skel
            .line_table
            .get(self.pub_lines..)
            .unwrap_or(&[])
            .to_vec();
        self.pub_lines = self.skel.line_table.len();
        let new_long_lines = self
            .skel
            .long_lines
            .get(self.pub_long..)
            .unwrap_or(&[])
            .to_vec();
        self.pub_long = self.skel.long_lines.len();

        SkeletonDelta {
            new_containers,
            updates,
            new_errors,
            error_count: self.skel.error_count,
            new_lines,
            new_long_lines,
            indexed_until: self.skel.indexed_until,
            complete: self.skel.complete,
        }
    }

    pub fn into_skeleton(self) -> Skeleton {
        self.skel
    }
}
