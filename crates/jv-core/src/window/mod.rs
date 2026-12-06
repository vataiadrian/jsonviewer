//! Lazy window parser: a dense tape of 12-byte nodes from a bounded byte range.
//!
//! Overflow protection (clarification 2): every position is `usize`/`u64`; a `u32` window
//! offset is only formed within `base..=base + budget`, and `budget` itself is `u32`. Anything
//! extending past that (e.g. a 5 GiB string) is closed with the `partial` flag and parsing
//! stops — the caller reaches the next sibling from a checkpoint (the checkpoint rule
//! guarantees there is one).

use crate::bytes::Bytes;
use crate::error::{ErrorKind, ParseError};
use crate::index::{ContainerKind, OPEN_END, Skeleton};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Null = 0,
    False = 1,
    True = 2,
    Number = 3,
    String = 4,
    Array = 5,
    Object = 6,
    Invalid = 7,
}

impl Kind {
    fn from_bits(b: u32) -> Self {
        match b & 0b111 {
            0 => Self::Null,
            1 => Self::False,
            2 => Self::True,
            3 => Self::Number,
            4 => Self::String,
            5 => Self::Array,
            6 => Self::Object,
            _ => Self::Invalid,
        }
    }

    pub fn is_container(self) -> bool {
        matches!(self, Self::Array | Self::Object)
    }
}

const KEY_BIT: u32 = 1 << 3;
const PARTIAL_BIT: u32 = 1 << 4;
const BIG_BIT: u32 = 1 << 5;
const N_SHIFT: u32 = 6;
/// Upper bound of the `n` field (26 bits). Larger values saturate.
pub const N_MAX: u32 = (1 << 26) - 1;

/// Tape node: 12 bytes. Does NOT store text, parent or expanded/collapsed state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Node {
    /// Window-relative offset; for object members, the KEY's opening quote.
    pub off: u32,
    /// Subtree size in nodes (including itself) → next sibling: `i + skip`.
    pub skip: u32,
    /// kind:3 | key:1 | partial:1 | big:1 | n:26 (container: child count; scalar: byte length).
    pub info: u32,
}

const _: () = assert!(std::mem::size_of::<Node>() == 12);

impl Node {
    fn new(off: u32, kind: Kind, has_key: bool) -> Self {
        Self {
            off,
            skip: 1,
            info: kind as u32 | if has_key { KEY_BIT } else { 0 },
        }
    }
    pub fn kind(&self) -> Kind {
        Kind::from_bits(self.info)
    }
    pub fn has_key(&self) -> bool {
        self.info & KEY_BIT != 0
    }
    /// The value did not fit in the window / was cut short by an error.
    pub fn partial(&self) -> bool {
        self.info & PARTIAL_BIT != 0
    }
    /// Stub of a big container: its children are reachable via the skeleton.
    pub fn big(&self) -> bool {
        self.info & BIG_BIT != 0
    }
    pub fn n(&self) -> u32 {
        self.info >> N_SHIFT
    }
    fn set_n(&mut self, n: u64) {
        let n = u32::try_from(n).unwrap_or(N_MAX).min(N_MAX);
        self.info = (self.info & ((1 << N_SHIFT) - 1)) | (n << N_SHIFT);
    }
    fn set_flag(&mut self, flag: u32) {
        self.info |= flag;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// All requested values / end of container / end of file.
    Complete,
    /// Reached the requested count; `resume` is the start of the next sibling.
    Count,
    /// Budget exhausted. If it happened at a sibling boundary, `resume` is set.
    Budget,
    /// A big child still open during indexing: we cannot continue past it.
    OpenBigChild,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tape {
    pub base: u64,
    pub nodes: Vec<Node>,
    /// Parser position at the stop (absolute).
    pub end: u64,
    /// Start of the next sibling, if we stopped at a sibling boundary.
    pub resume: Option<u64>,
    pub stop: Stop,
    pub error: Option<ParseError>,
}

impl Tape {
    pub fn node(&self, i: usize) -> Option<&Node> {
        self.nodes.get(i)
    }
    pub fn start(&self, i: usize) -> Option<u64> {
        self.nodes.get(i).map(|n| self.base + u64::from(n.off))
    }
    /// Indices of the level-0 (sibling) nodes.
    pub fn top_level(&self) -> SiblingIter<'_> {
        SiblingIter {
            tape: self,
            next: 0,
            end: self.nodes.len(),
        }
    }
    /// Direct children of node `i`.
    pub fn children(&self, i: usize) -> SiblingIter<'_> {
        let end = self
            .nodes
            .get(i)
            .map_or(i, |n| (i + n.skip as usize).min(self.nodes.len()));
        SiblingIter {
            tape: self,
            next: i + 1,
            end,
        }
    }
    /// End of a node (subtree): start of the first node after the subtree, or end of the tape.
    pub fn subtree_end(&self, i: usize) -> u64 {
        let after = self.nodes.get(i).map_or(i + 1, |n| i + n.skip as usize);
        self.start(after).unwrap_or(self.end)
    }
}

pub struct SiblingIter<'a> {
    tape: &'a Tape,
    next: usize,
    end: usize,
}

impl Iterator for SiblingIter<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.next >= self.end {
            return None;
        }
        let i = self.next;
        let skip = self.tape.nodes.get(i).map_or(1, |n| n.skip.max(1) as usize);
        self.next = i + skip;
        Some(i)
    }
}

/// Big-container data for the parser (for the stub node).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BigInfo {
    pub idx: u32,
    pub kind: ContainerKind,
    pub end: u64,
    pub child_count: u64,
}

pub trait BigLookup {
    fn big_child(&self, start: u64) -> Option<BigInfo>;
}

/// No skeleton (inside a small container, where no big child can exist).
pub struct NoBig;

impl BigLookup for NoBig {
    fn big_child(&self, _: u64) -> Option<BigInfo> {
        None
    }
}

impl BigLookup for Skeleton {
    fn big_child(&self, start: u64) -> Option<BigInfo> {
        let idx = self.big_at(start)?;
        let c = self.container(idx)?;
        (c.kind != ContainerKind::Root).then_some(BigInfo {
            idx,
            kind: c.kind,
            end: c.end,
            child_count: c.child_count,
        })
    }
}

/// Context of a sibling sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    /// A single value.
    Single,
    /// Object members (`"k": v, ...`) up to the closing `}`.
    Object,
    /// Array elements up to the closing `]`.
    Array,
    /// Top-level values separated by whitespace; in NDJSON with per-line error recovery.
    Root { ndjson: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    FirstOrClose,
    Next,
    After,
}

struct Open {
    node: Option<usize>,
    is_obj: bool,
    count: u64,
    state: St,
}

/// Upper bound for scanning a string / key, measured from the string's OWN start: longer
/// strings become `partial`, but shorter strings starting or extending past the window
/// boundary are complete. The `u32` offset is unaffected: a node can only start within `limit`.
pub const STRING_SCAN_CAP: usize = 16 * 1024 * 1024;

struct Parser<'a, L: BigLookup> {
    src: Bytes<'a>,
    pos: usize,
    base: usize,
    budget: usize,
    /// Hard limit for starting a new nested element; shifted when a level-0 value starts
    /// (`value start + budget`), so a small container after long whitespace / a key is complete.
    limit: usize,
    ndjson: bool,
    nodes: Vec<Node>,
    lookup: &'a L,
    error: Option<ParseError>,
    last_error_at: usize,
    resume: Option<u64>,
}

enum Step {
    Continue,
    Stop(Stop),
}

#[inline]
fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

#[inline]
fn is_delim(b: u8) -> bool {
    is_ws(b) || matches!(b, b',' | b'}' | b']' | b':')
}

impl<'a, L: BigLookup> Parser<'a, L> {
    #[inline(always)]
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    /// The position is at the end of the view, but the file has not ended (pread window).
    fn at_window_end(&self) -> bool {
        self.peek().is_none() && (self.pos as u64) < self.src.file_len()
    }

    /// Skips whitespace up to `max` (in SIMD blocks); returns the position of the first `\n`
    /// crossed.
    #[inline]
    fn skip_ws(&mut self, max: usize) -> Option<usize> {
        // Fast path: no whitespace (the most common case).
        if !self.peek().is_some_and(is_ws) {
            return None;
        }
        let end = max.min(self.src.end());
        let rest = self.src.range(self.pos..end).unwrap_or(&[]);
        let (n, nl) = crate::scan::skip_whitespace(rest);
        let newline = nl.map(|r| self.pos + r);
        self.pos += n;
        newline
    }

    /// Non-fatal error: record it (the first one) and carry on.
    fn note(&mut self, offset: usize, kind: ErrorKind) {
        self.last_error_at = offset;
        if self.error.is_none() {
            self.error = Some(ParseError {
                offset: offset as u64,
                kind,
            });
        }
    }

    fn fail(&mut self, offset: usize, kind: ErrorKind) -> Step {
        self.note(offset, kind);
        Step::Stop(Stop::Error)
    }

    fn rel(&self, abs: usize) -> Option<u32> {
        abs.checked_sub(self.base)
            .and_then(|r| u32::try_from(r).ok())
    }

    fn push_node(&mut self, start: usize, kind: Kind, has_key: bool) -> Option<usize> {
        let off = self.rel(start)?;
        self.nodes.push(Node::new(off, kind, has_key));
        Some(self.nodes.len() - 1)
    }

    /// Scalar node with the measured length.
    fn push_sized(
        &mut self,
        elem_start: usize,
        kind: Kind,
        has_key: bool,
        value_start: usize,
    ) -> Step {
        let Some(i) = self.push_node(elem_start, kind, has_key) else {
            return Step::Stop(Stop::Budget);
        };
        if let Some(n) = self.nodes.get_mut(i) {
            n.set_n(self.pos.saturating_sub(value_start) as u64);
        }
        Step::Continue
    }

    /// `Invalid` node in place of a bad member / value, so the count matches the builder's.
    fn push_invalid(&mut self, elem_start: usize, has_key: bool) -> Step {
        let vs = self.pos;
        self.push_sized(elem_start, Kind::Invalid, has_key, vs)
    }

    fn skip_scalar_run(&mut self) {
        let start = self.pos;
        while self
            .src
            .get(self.pos)
            .is_some_and(|&b| crate::scan::is_scalar_byte(b))
        {
            self.pos += 1;
        }
        if self.pos == start {
            self.pos += 1;
        }
    }

    /// String at `self.pos` (opening quote). Ok(true): complete; Ok(false): exceeds the scan
    /// limit or the view (partial). Err: the file ended before it closed.
    /// Tolerant: accepts control characters and unknown escapes; in NDJSON, however, a raw
    /// line end terminates it (the builder does the same).
    fn scan_string(&mut self) -> Result<bool, (usize, ErrorKind)> {
        let start = self.pos;
        let cap = self
            .limit
            .max(start.saturating_add(STRING_SCAN_CAP))
            .min(self.src.end());
        let mut i = start + 1;
        loop {
            let hay = self.src.range(i..cap).unwrap_or(&[]);
            let found = if self.ndjson {
                memchr::memchr3(b'"', b'\\', b'\n', hay)
            } else {
                memchr::memchr2(b'"', b'\\', hay)
            };
            let Some(rel) = found else {
                return self.string_cut(start, cap);
            };
            let at = i + rel;
            match self.src.get(at) {
                Some(b'"') => {
                    self.pos = at + 1;
                    return Ok(true);
                }
                Some(b'\n') => return Err((at, ErrorKind::UnterminatedString)),
                _ => {
                    let unicode = self.src.get(at + 1) == Some(&b'u')
                        && self
                            .src
                            .range(at + 2..at + 6)
                            .is_some_and(|h| h.len() == 4 && h.iter().all(u8::is_ascii_hexdigit));
                    i = if unicode { at + 6 } else { at + 2 };
                    if i >= cap {
                        return self.string_cut(start, cap);
                    }
                }
            }
        }
    }

    fn string_cut(&mut self, start: usize, cap: usize) -> Result<bool, (usize, ErrorKind)> {
        if cap as u64 >= self.src.file_len() {
            return Err((start, ErrorKind::UnterminatedString));
        }
        self.pos = cap.max(start + 1);
        Ok(false)
    }

    fn scan_number(&mut self) -> Result<(), (usize, ErrorKind)> {
        let start = self.pos;
        let src = self.src;
        let digits = |p: &mut usize| -> usize {
            let s = *p;
            while src.get(*p).is_some_and(u8::is_ascii_digit) {
                *p += 1;
            }
            *p - s
        };
        let mut p = self.pos;
        if src.get(p) == Some(&b'-') {
            p += 1;
        }
        match src.get(p) {
            Some(b'0') => p += 1,
            Some(b'1'..=b'9') => {
                digits(&mut p);
            }
            _ => return Err((start, ErrorKind::InvalidNumber)),
        }
        if src.get(p) == Some(&b'.') {
            p += 1;
            if digits(&mut p) == 0 {
                return Err((start, ErrorKind::InvalidNumber));
            }
        }
        if matches!(src.get(p), Some(b'e' | b'E')) {
            p += 1;
            if matches!(src.get(p), Some(b'+' | b'-')) {
                p += 1;
            }
            if digits(&mut p) == 0 {
                return Err((start, ErrorKind::InvalidNumber));
            }
        }
        if src.get(p).is_some_and(|&b| !is_delim(b)) {
            return Err((start, ErrorKind::InvalidNumber));
        }
        self.pos = p;
        Ok(())
    }

    fn scan_literal(&mut self, lit: &[u8]) -> Result<(), (usize, ErrorKind)> {
        let end = self.pos + lit.len();
        if self.src.range(self.pos..end) != Some(lit)
            || self.src.get(end).is_some_and(|&b| !is_delim(b))
        {
            return Err((self.pos, ErrorKind::InvalidLiteral));
        }
        self.pos = end;
        Ok(())
    }

    /// Value at `self.pos`. `elem_start`: the node's offset (start of key or value).
    fn value(
        &mut self,
        elem_start: usize,
        has_key: bool,
        depth0: bool,
        stack: &mut Vec<Open>,
    ) -> Step {
        if depth0 {
            // A level-0 value gets its own budget from its start.
            self.limit = self
                .limit
                .max(self.pos.saturating_add(self.budget).min(self.src.end()));
        }
        let Some(b) = self.peek() else {
            if self.at_window_end() {
                return Step::Stop(Stop::Budget);
            }
            return self.fail(self.pos, ErrorKind::UnexpectedEof);
        };
        match b {
            b'{' | b'[' => {
                let kind = if b == b'{' { Kind::Object } else { Kind::Array };
                if depth0 && let Some(big) = self.lookup.big_child(self.pos as u64) {
                    let Some(i) = self.push_node(elem_start, kind, has_key) else {
                        return Step::Stop(Stop::Budget);
                    };
                    if let Some(n) = self.nodes.get_mut(i) {
                        n.set_flag(BIG_BIT);
                        n.set_n(big.child_count);
                    }
                    if big.end == OPEN_END {
                        return Step::Stop(Stop::OpenBigChild);
                    }
                    self.pos = usize::try_from(big.end).unwrap_or(usize::MAX);
                    return Step::Continue;
                }
                let Some(i) = self.push_node(elem_start, kind, has_key) else {
                    return Step::Stop(Stop::Budget);
                };
                stack.push(Open {
                    node: Some(i),
                    is_obj: b == b'{',
                    count: 0,
                    state: St::FirstOrClose,
                });
                self.pos += 1;
                Step::Continue
            }
            b'"' => {
                let Some(i) = self.push_node(elem_start, Kind::String, has_key) else {
                    return Step::Stop(Stop::Budget);
                };
                let value_start = self.pos;
                match self.scan_string() {
                    Ok(complete) => {
                        if let Some(n) = self.nodes.get_mut(i) {
                            n.set_n(self.pos.saturating_sub(value_start) as u64);
                            if !complete {
                                n.set_flag(PARTIAL_BIT);
                            }
                        }
                        if complete {
                            Step::Continue
                        } else {
                            Step::Stop(Stop::Budget)
                        }
                    }
                    Err((at, kind)) => {
                        if let Some(n) = self.nodes.get_mut(i) {
                            n.set_flag(PARTIAL_BIT);
                        }
                        self.fail(at, kind)
                    }
                }
            }
            b'-' | b'0'..=b'9' => self.scalar(elem_start, has_key, Kind::Number, None),
            b't' => self.scalar(elem_start, has_key, Kind::True, Some(b"true")),
            b'f' => self.scalar(elem_start, has_key, Kind::False, Some(b"false")),
            b'n' => self.scalar(elem_start, has_key, Kind::Null, Some(b"null")),
            _ => {
                // Unknown scalar run: the builder also counts it as one child.
                self.note(self.pos, ErrorKind::UnexpectedChar);
                let vs = self.pos;
                self.skip_scalar_run();
                self.push_sized(elem_start, Kind::Invalid, has_key, vs)
            }
        }
    }

    fn scalar(&mut self, elem_start: usize, has_key: bool, kind: Kind, lit: Option<&[u8]>) -> Step {
        let value_start = self.pos;
        let r = match lit {
            Some(l) => self.scan_literal(l),
            None => self.scan_number(),
        };
        if let Err((at, k)) = r {
            // Tolerant: Invalid node, skip the run, and carry on.
            self.note(at, k);
            self.skip_scalar_run();
            return self.push_sized(elem_start, Kind::Invalid, has_key, value_start);
        }
        self.push_sized(elem_start, kind, has_key, value_start)
    }

    fn close_frame(&mut self, stack: &mut Vec<Open>) {
        if let Some(f) = stack.pop() {
            let len = self.nodes.len();
            if let Some(i) = f.node
                && let Some(node) = self.nodes.get_mut(i)
            {
                node.skip = u32::try_from(len - i).unwrap_or(u32::MAX);
                node.set_n(f.count);
            }
            self.pos += 1;
            if let Some(parent) = stack.last_mut() {
                parent.state = St::After;
            }
        }
    }

    /// Truncated close of the topmost frame (on a mismatched closing bracket), without
    /// advancing the position.
    fn close_truncated(&mut self, stack: &mut Vec<Open>) {
        if let Some(f) = stack.pop() {
            let len = self.nodes.len();
            if let Some(i) = f.node
                && let Some(node) = self.nodes.get_mut(i)
            {
                node.skip = u32::try_from(len - i).unwrap_or(u32::MAX);
                node.set_n(f.count);
                node.set_flag(PARTIAL_BIT);
            }
            if let Some(parent) = stack.last_mut() {
                parent.state = St::After;
            }
        }
    }

    /// Closes frames left open with the `partial` flag, except the bottom `keep` frames.
    fn finalize(&mut self, stack: &mut Vec<Open>, keep: usize) {
        let len = self.nodes.len();
        while stack.len() > keep {
            let Some(f) = stack.pop() else { break };
            if let Some(i) = f.node
                && let Some(node) = self.nodes.get_mut(i)
            {
                node.skip = u32::try_from(len - i).unwrap_or(u32::MAX);
                node.set_n(f.count);
                node.set_flag(PARTIAL_BIT);
            }
        }
    }

    /// Mismatched closing bracket: like the builder, close up to the nearest matching frame;
    /// if there is none in the window, drop the bracket.
    fn mismatched_close(&mut self, c: u8, outer_can_close: bool, stack: &mut Vec<Open>) -> Step {
        let want_obj = c == b'}';
        let found = stack
            .iter()
            .enumerate()
            .rev()
            .find(|(j, f)| f.is_obj == want_obj && (*j > 0 || outer_can_close))
            .map(|(j, _)| j);
        match found {
            Some(j) => {
                self.note(self.pos, ErrorKind::MismatchedClose);
                while stack.len() > j + 1 {
                    self.close_truncated(stack);
                }
                if j == 0 {
                    return Step::Stop(Stop::Complete);
                }
                self.close_frame(stack);
                Step::Continue
            }
            None => {
                self.note(self.pos, ErrorKind::UnexpectedClose);
                self.pos += 1;
                Step::Continue
            }
        }
    }

    fn run(&mut self, ctx: Context, max_count: u64) -> Stop {
        let root_ctx = matches!(ctx, Context::Root { .. });
        let mut stack = vec![Open {
            node: None,
            is_obj: ctx == Context::Object,
            count: 0,
            state: St::FirstOrClose,
        }];
        let mut prev_recovery = 0usize;
        loop {
            let stop = match self.step(ctx, root_ctx, max_count, &mut stack) {
                Step::Continue => continue,
                Step::Stop(s) => s,
            };
            // NDJSON recovery: after a bad line, continue from the next line.
            if stop == Stop::Error && self.ndjson {
                // Always search for the line end from the LATEST error, and advance at least
                // one byte.
                let err_at = self.last_error_at.max(prev_recovery);
                self.finalize(&mut stack, 1);
                let tail = self.src.range(err_at..).unwrap_or(&[]);
                match memchr::memchr(b'\n', tail) {
                    Some(nl) => {
                        self.pos = err_at + nl + 1;
                        prev_recovery = self.pos;
                        if let Some(outer) = stack.first_mut() {
                            outer.state = St::Next;
                        }
                        continue;
                    }
                    None if self.src.reaches_eof() => {
                        self.pos = self.src.end();
                        self.finalize(&mut stack, 0);
                        return Stop::Complete;
                    }
                    None => {
                        self.finalize(&mut stack, 0);
                        return Stop::Budget;
                    }
                }
            }
            self.finalize(&mut stack, 0);
            return stop;
        }
    }

    fn step(
        &mut self,
        ctx: Context,
        root_ctx: bool,
        max_count: u64,
        stack: &mut Vec<Open>,
    ) -> Step {
        let depth0 = stack.len() == 1;
        // After a single value stop immediately: `tape.end` must be exactly the value's end
        // (format detection inspects the whitespace that follows).
        if depth0 && ctx == Context::Single && stack.first().is_some_and(|f| f.state == St::After) {
            return Step::Stop(Stop::Complete);
        }
        // At level 0 (between siblings) whitespace skipping is bounded (ARCHITECTURE.md §6.3): a huge whitespace
        // run is not read through on every frame — the caller jumps to the next checkpoint.
        // The bound applies to the whitespace RUN length: if it exceeds `budget/2` (≥ C), the
        // next child is guaranteed to be a checkpoint by the checkpoint rule.
        let siblings = depth0 && ctx != Context::Single;
        let ws_max = if siblings {
            self.pos.saturating_add(self.budget / 2 + 1)
        } else {
            usize::MAX
        };
        let crossed_newline = self.skip_ws(ws_max);
        if siblings && self.pos >= ws_max && self.peek().is_some_and(is_ws) {
            return Step::Stop(Stop::Budget);
        }
        if self.ndjson
            && !depth0
            && let Some(nl) = crossed_newline
        {
            return self.fail(nl, ErrorKind::UnterminatedLine);
        }
        let b = self.src.get(self.pos).copied();
        if b.is_none() && (self.pos as u64) < self.src.file_len() {
            return Step::Stop(Stop::Budget); // end of the view (pread window), not of the file
        }
        let Some((top_is_obj, state, count)) = stack.last().map(|t| (t.is_obj, t.state, t.count))
        else {
            return Step::Stop(Stop::Complete);
        };
        let set_state = |stack: &mut Vec<Open>, s: St| {
            if let Some(t) = stack.last_mut() {
                t.state = s;
            }
        };
        let close = if top_is_obj { b'}' } else { b']' };
        let outer_can_close = !(root_ctx || ctx == Context::Single);
        let can_close = !depth0 || outer_can_close;
        if let Some(c @ (b'}' | b']')) = b {
            if c == close && can_close {
                if state == St::Next {
                    self.note(self.pos, ErrorKind::TrailingComma);
                }
                if depth0 {
                    return Step::Stop(Stop::Complete);
                }
                self.close_frame(stack);
                return Step::Continue;
            }
            return self.mismatched_close(c, outer_can_close, stack);
        }
        match state {
            St::After => match b {
                None if depth0 && root_ctx => Step::Stop(Stop::Complete),
                None => self.fail(self.pos, ErrorKind::UnexpectedEof),
                Some(b',') if !(depth0 && root_ctx) => {
                    self.pos += 1;
                    set_state(stack, St::Next);
                    Step::Continue
                }
                Some(b',' | b':') => {
                    self.note(self.pos, ErrorKind::UnexpectedChar);
                    self.pos += 1;
                    Step::Continue
                }
                Some(_) if depth0 && root_ctx => {
                    set_state(stack, St::Next);
                    Step::Continue
                }
                Some(_) => {
                    // Missing comma: the builder treats it as a new child — so do we.
                    self.note(self.pos, ErrorKind::MissingComma);
                    set_state(stack, St::Next);
                    Step::Continue
                }
            },
            St::FirstOrClose | St::Next => {
                if depth0 {
                    if count >= max_count {
                        self.resume = Some(self.pos as u64);
                        return Step::Stop(Stop::Count);
                    }
                    // Soft limit: budget/2. A small (< T) sibling started here is thus guaranteed
                    // to fit within the hard `limit`.
                    if self.pos - self.base > self.budget / 2 {
                        self.resume = Some(self.pos as u64);
                        return Step::Stop(Stop::Budget);
                    }
                } else if self.pos > self.limit {
                    return Step::Stop(Stop::Budget);
                }
                let Some(c) = b else {
                    if depth0 && root_ctx {
                        return Step::Stop(Stop::Complete);
                    }
                    return self.fail(self.pos, ErrorKind::UnexpectedEof);
                };
                if matches!(c, b',' | b':') {
                    let kind = if c == b',' {
                        ErrorKind::ExpectedValue
                    } else {
                        ErrorKind::UnexpectedChar
                    };
                    self.note(self.pos, kind);
                    self.pos += 1;
                    return Step::Continue;
                }
                let elem_start = self.pos;
                let is_obj = top_is_obj;
                if let Some(t) = stack.last_mut() {
                    t.count += 1;
                    t.state = St::After;
                }
                if !is_obj {
                    return self.value(elem_start, false, depth0, stack);
                }
                if c != b'"' {
                    // Member without a key: the builder also counts it as a child.
                    self.note(self.pos, ErrorKind::ExpectedKey);
                    return self.value(elem_start, false, depth0, stack);
                }
                match self.scan_string() {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = self.push_invalid(elem_start, true);
                        if let Some(n) = self.nodes.last_mut() {
                            n.set_flag(PARTIAL_BIT);
                        }
                        return Step::Stop(Stop::Budget);
                    }
                    Err((at, k)) => {
                        let _ = self.push_invalid(elem_start, true);
                        return self.fail(at, k);
                    }
                }
                // In NDJSON no member may span into the next line.
                if let (true, Some(nl)) = (self.ndjson, self.skip_ws(usize::MAX)) {
                    let _ = self.push_invalid(elem_start, true);
                    return self.fail(nl, ErrorKind::UnterminatedLine);
                }
                match self.peek() {
                    Some(b':') => {
                        self.pos += 1;
                        if let (true, Some(nl)) = (self.ndjson, self.skip_ws(usize::MAX)) {
                            let _ = self.push_invalid(elem_start, true);
                            return self.fail(nl, ErrorKind::UnterminatedLine);
                        }
                    }
                    Some(b',' | b'}' | b']') | None => {}
                    Some(_) => self.note(self.pos, ErrorKind::MissingColon),
                }
                if matches!(self.peek(), Some(b',' | b'}' | b']'))
                    || (self.peek().is_none() && !self.at_window_end())
                {
                    self.note(self.pos, ErrorKind::ExpectedValue);
                    return self.push_invalid(elem_start, true);
                }
                self.value(elem_start, true, depth0, stack)
            }
        }
    }
}

fn parse<L: BigLookup>(
    src: Bytes<'_>,
    start: u64,
    ctx: Context,
    max_count: u64,
    budget: u32,
    lookup: &L,
) -> Tape {
    let base = usize::try_from(start)
        .unwrap_or(usize::MAX)
        .clamp(src.base(), src.end());
    let budget = budget as usize;
    let mut p = Parser {
        src,
        pos: base,
        base,
        budget,
        limit: base.saturating_add(budget).min(src.end()),
        ndjson: matches!(ctx, Context::Root { ndjson: true }),
        nodes: Vec::new(),
        lookup,
        error: None,
        last_error_at: base,
        resume: None,
    };
    let stop = p.run(ctx, max_count);
    Tape {
        base: base as u64,
        nodes: p.nodes,
        end: p.pos as u64,
        resume: p.resume,
        stop,
        error: p.error,
    }
}

/// A single value (with its subtree) at offset `start`.
pub fn parse_value<'a, L: BigLookup>(
    src: impl Into<Bytes<'a>>,
    start: u64,
    budget: u32,
    lookup: &L,
) -> Tape {
    parse(src.into(), start, Context::Single, 1, budget, lookup)
}

/// At most `max_count` siblings from offset `start` (child start: key or value).
pub fn parse_siblings<'a, L: BigLookup>(
    src: impl Into<Bytes<'a>>,
    start: u64,
    ctx: Context,
    max_count: u64,
    budget: u32,
    lookup: &L,
) -> Tape {
    parse(src.into(), start, ctx, max_count, budget, lookup)
}

/// Count-only sibling skipper (ARCHITECTURE.md §10.7): from the child starting at `start` (key
/// quote in an object, value in an array), steps over `n` siblings without building a tape and
/// returns the start of the child `n` positions later — where [`parse_siblings`] would start that
/// child after the `,` and its whitespace.
///
/// Strict on purpose: the skipped stretch must be well-formed JSON (string escapes, number and
/// literal grammar, matching brackets, no raw line end in a string). Anything else — the
/// tolerant parser's recovery territory, where its child count is the reference — returns
/// `None`, and so does running out of the view or into the parent's closing bracket. The caller
/// then falls back to the tape scan, so `None` costs only the bytes looked at.
pub fn skip_siblings(src: Bytes<'_>, start: u64, ctx: Context, n: u64) -> Option<u64> {
    let obj = match ctx {
        Context::Object => true,
        Context::Array => false,
        _ => return None,
    };
    let mut p = usize::try_from(start).ok()?;
    let mut stack = Vec::new();
    for _ in 0..n {
        if obj {
            p = skip_key(src, p)?;
        }
        p = skip_value(src, p, &mut stack)?;
        p = skip_ws(src, p);
        if *src.get(p)? != b',' {
            return None;
        }
        p = skip_ws(src, p + 1);
    }
    // The next child must start here, or the parser would not count it here.
    match *src.get(p)? {
        b'"' => {}
        b'{' | b'[' | b't' | b'f' | b'n' | b'-' | b'0'..=b'9' if !obj => {}
        _ => return None,
    }
    Some(p as u64)
}

/// Nesting deeper than this inside a skipped sibling falls back to the tape.
const SKIP_MAX_DEPTH: usize = 1024;

#[inline]
fn skip_ws(src: Bytes<'_>, mut p: usize) -> usize {
    while src.get(p).copied().is_some_and(is_ws) {
        p += 1;
    }
    p
}

/// `"key"`, whitespace, `:`, whitespace → the value's position.
#[inline]
fn skip_key(src: Bytes<'_>, p: usize) -> Option<usize> {
    if *src.get(p)? != b'"' {
        return None;
    }
    let p = skip_ws(src, skip_str(src, p)?);
    if *src.get(p)? != b':' {
        return None;
    }
    Some(skip_ws(src, p + 1))
}

/// String at its opening quote → the position after the closing one.
#[inline]
fn skip_str(src: Bytes<'_>, p: usize) -> Option<usize> {
    let mut i = p + 1;
    loop {
        let hay = src.range(i..)?;
        let rel = memchr::memchr3(b'"', b'\\', b'\n', hay)?;
        let at = i + rel;
        match *src.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' => match *src.get(at + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i = at + 2,
                b'u' => {
                    let h = src.range(at + 2..at + 6)?;
                    if h.len() != 4 || !h.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    i = at + 6;
                }
                _ => return None,
            },
            _ => return None,
        }
    }
}

#[inline]
fn skip_digits(src: Bytes<'_>, mut p: usize) -> (usize, usize) {
    let s = p;
    while src.get(p).is_some_and(u8::is_ascii_digit) {
        p += 1;
    }
    (p, p - s)
}

/// A JSON number (strict grammar) → the position after it.
fn skip_num(src: Bytes<'_>, mut p: usize) -> Option<usize> {
    if *src.get(p)? == b'-' {
        p += 1;
    }
    match *src.get(p)? {
        b'0' => p += 1,
        b'1'..=b'9' => p = skip_digits(src, p).0,
        _ => return None,
    }
    if src.get(p) == Some(&b'.') {
        let (q, k) = skip_digits(src, p + 1);
        if k == 0 {
            return None;
        }
        p = q;
    }
    if matches!(src.get(p), Some(b'e' | b'E')) {
        p += 1;
        if matches!(src.get(p), Some(b'+' | b'-')) {
            p += 1;
        }
        let (q, k) = skip_digits(src, p);
        if k == 0 {
            return None;
        }
        p = q;
    }
    // The view must show what follows, or the number might go on.
    src.get(p)?;
    Some(p)
}

/// One complete value (with its subtree) → the position after it. `stack` is scratch space.
fn skip_value(src: Bytes<'_>, mut p: usize, stack: &mut Vec<u8>) -> Option<usize> {
    stack.clear();
    loop {
        // At a value.
        match *src.get(p)? {
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                p = skip_ws(src, p + 1);
                if *src.get(p)? == close {
                    p += 1;
                } else {
                    if stack.len() >= SKIP_MAX_DEPTH {
                        return None;
                    }
                    stack.push(close);
                    if close == b'}' {
                        p = skip_key(src, p)?;
                    }
                    continue;
                }
            }
            b'"' => p = skip_str(src, p)?,
            b't' | b'f' | b'n' => {
                let lit: &[u8] = match src.get(p) {
                    Some(b't') => b"true",
                    Some(b'f') => b"false",
                    _ => b"null",
                };
                if src.range(p..p + lit.len())? != lit {
                    return None;
                }
                p += lit.len();
                src.get(p)?;
            }
            b'-' | b'0'..=b'9' => p = skip_num(src, p)?,
            _ => return None,
        }
        // After a value: close containers until the next value or the end of this one.
        loop {
            let Some(&close) = stack.last() else {
                return Some(p);
            };
            p = skip_ws(src, p);
            match *src.get(p)? {
                b',' => {
                    p = skip_ws(src, p + 1);
                    if close == b'}' {
                        p = skip_key(src, p)?;
                    }
                    break;
                }
                c if c == close => {
                    stack.pop();
                    p += 1;
                }
                _ => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests;
