//! Parallel Stage 2: chunk-local build + in-order concatenation (stitch), matching the
//! sequential [`Builder`] result exactly.
//!
//! ## Why is it exact?
//! The state of a container opened within a chunk is known locally from its opening on
//! (it starts in `KeyOrClose` / `ValueOrClose`), so its entire interior — child count,
//! checkpoints, promotion (`T`), grammar errors and recovery — can be computed locally,
//! identically to the sequential builder. We call these **segments** (from the opening token
//! to the closing one or to the chunk end).
//!
//! Whatever affects the unknown outer frame open at the chunk start — tokens at relative
//! depth 0 (comma, key, scalar, a bracket closing an outer container, NDJSON line end) — is
//! **replayed** by the stitcher on the real builder. This is typically a small fraction of
//! the tokens: one comma per element in a record array, one line end per line in NDJSON.
//!
//! In two situations the local decision would need outside knowledge; then the segment is
//! **raw-replayed** from its start to the chunk end (correct, just slower; happens only on
//! malformed input):
//! - a mismatched closing bracket with no local partner (the sequential builder would search
//!   the outer frames for a match);
//! - an NDJSON line end inside an open local frame (the sequential builder also closes the
//!   outer frames).
//!
//! ## Container indices
//! The sequential builder promotes containers in start-offset (pre-order) order: a parent's
//! span is always ≥ its child's, and a sibling is decided before the next one opens. So when
//! applying a segment the stitcher FIRST promotes the outer frames up to the segment's last
//! token, and only then splices in the segment's (also start-ordered) containers — so
//! indices, parent pointers and depths are bit-identical.

use super::builder::{Builder, Frame};
use super::skeleton::{BigContainer, ContainerKind};
use crate::config::IndexConfig;
use crate::error::ParseError;
use crate::scan::{ChunkTokens, Tok, tok_kind};
use std::ops::Range;

const NONE: u32 = u32::MAX;

#[inline]
fn u32c(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(NONE)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    /// These tokens (indices into `ChunkTokens::positions`) are replayed by the stitcher.
    Replay(Range<u32>),
    /// Locally processed segment (index into `segments`).
    Segment(u32),
    /// From here to the end of the chunk, every token is raw-replayed.
    RawFrom(u32),
}

/// Compact segment record (44 B): positions as token indices, ranges as `u32`.
/// A 1 MiB record-array chunk has ~5000 of them, so the size matters.
#[derive(Clone, Copy, Debug)]
struct Segment {
    open_tok: u32,
    /// Last token (closing bracket, or for a tail segment the chunk's last token).
    last_tok: u32,
    /// The segment's last string token, or `NONE`.
    last_str_tok: u32,
    /// Ranges in the `Stage2Chunk::containers` / `errors` vectors (scratch index space).
    c_start: u32,
    c_end: u32,
    e_start: u32,
    e_end: u32,
    error_count: u32,
    /// Tail: frames left open at the chunk end (`Stage2Chunk::tail`) go onto the global stack.
    tail: bool,
    /// Pretty lines the closed segment adds to the outer frame beyond the 1 its opening counts
    /// (`lines - 1`), and the lines its subtree saves in the one-line layout. 0 for a tail:
    /// its open frames carry their own counts onto the global stack.
    /// `u32`: a segment lies within one chunk (≤ 256 MiB), and a line needs at least one byte.
    extra_lines: u32,
    extra_saved: u32,
}

/// Local Stage 2 result of one chunk.
#[derive(Debug, Default)]
pub struct Stage2Chunk {
    items: Vec<Item>,
    segments: Vec<Segment>,
    /// Containers of the scratch builder (index 0 = sentinel standing for the outer frame).
    containers: Vec<BigContainer>,
    errors: Vec<ParseError>,
    tail: Vec<Frame>,
}

impl Stage2Chunk {
    /// Diagnostics: how many tokens the stitcher must replay sequentially.
    pub fn replayed_tokens(&self, total_tokens: usize) -> usize {
        self.items
            .iter()
            .map(|it| match it {
                Item::Replay(r) => r.len(),
                Item::RawFrom(t) => total_tokens.saturating_sub(*t as usize),
                Item::Segment(_) => 0,
            })
            .sum()
    }

    /// Diagnostics: approximate heap size of the record in bytes.
    pub fn heap_bytes(&self) -> usize {
        self.items.capacity() * std::mem::size_of::<Item>()
            + self.segments.capacity() * std::mem::size_of::<Segment>()
            + self.containers.capacity() * std::mem::size_of::<BigContainer>()
            + self.errors.capacity() * std::mem::size_of::<ParseError>()
            + self.tail.capacity() * std::mem::size_of::<Frame>()
    }
}

struct Open {
    open_tok: u32,
    containers: usize,
    errors: usize,
    error_count: u64,
    last_str_tok: u32,
    /// The local root frame's counts when the segment opened.
    root_lines: u64,
    root_saved: u64,
}

fn open_kind(kind: Tok) -> ContainerKind {
    if matches!(kind, Tok::ObjOpen | Tok::ObjClose) {
        ContainerKind::Object
    } else {
        ContainerKind::Array
    }
}

fn close_segment(b: &Builder, o: &Open, last_tok: u32, tail: bool) -> Segment {
    let (extra_lines, extra_saved) = match (tail, b.stack.first()) {
        (false, Some(root)) => (
            u32::try_from(root.lines - o.root_lines).unwrap_or(NONE),
            u32::try_from(root.saved - o.root_saved).unwrap_or(NONE),
        ),
        _ => (0, 0),
    };
    Segment {
        extra_lines,
        extra_saved,
        open_tok: o.open_tok,
        last_tok,
        last_str_tok: o.last_str_tok,
        c_start: u32c(o.containers),
        c_end: u32c(b.skel.containers.len()),
        e_start: u32c(o.errors),
        e_end: u32c(b.skel.errors.len()),
        error_count: u32::try_from(b.skel.error_count - o.error_count).unwrap_or(NONE),
        tail,
    }
}

/// Chunk-local Stage 2 (can run in parallel, after the chunk's Pass B).
pub fn local_stage2(bytes: &[u8], base: u64, toks: &ChunkTokens, cfg: &IndexConfig) -> Stage2Chunk {
    let mut b = Builder::new(cfg, 0);
    let mut out = Stage2Chunk::default();
    let mut replay_from: Option<u32> = None;
    let mut open: Option<Open> = None;
    let mut resets = toks.string_resets.iter().peekable();
    let n = toks.positions.len();
    for (ti, &p) in toks.positions.iter().enumerate() {
        let ti = u32c(ti);
        let reset = resets.next_if_eq(&&p).is_some();
        let byte = bytes.get(p as usize).copied().unwrap_or(b' ');
        let pos = base + u64::from(p);
        let kind = tok_kind(byte);
        let Some(o) = open.as_mut() else {
            // Relative depth 0: the token affects the outer (unknown) frame.
            if matches!(kind, Tok::ObjOpen | Tok::ArrOpen) {
                if let Some(r) = replay_from.take() {
                    out.items.push(Item::Replay(r..ti));
                }
                b.error_floor = b.skel.errors.len();
                open = Some(Open {
                    open_tok: ti,
                    containers: b.skel.containers.len(),
                    errors: b.skel.errors.len(),
                    error_count: b.skel.error_count,
                    last_str_tok: NONE,
                    root_lines: b.stack.first().map_or(0, |f| f.lines),
                    root_saved: b.stack.first().map_or(0, |f| f.saved),
                });
                // The effect on the outer frame (value_start) is applied by the stitcher.
                b.promote(pos);
                b.stack.push(Frame::new(pos, open_kind(kind)));
            } else {
                replay_from.get_or_insert(ti);
            }
            continue;
        };
        // Local frame(s) open: does this need knowledge of the outer stack?
        let needs_outer = match kind {
            Tok::Newline => b.is_ndjson(),
            Tok::ObjClose | Tok::ArrClose => {
                let ck = open_kind(kind);
                !b.stack.iter().skip(1).any(|f| f.kind == ck)
            }
            _ => false,
        };
        if needs_outer {
            // Raw replay from the segment start; the segment's local result is discarded.
            out.items.push(Item::RawFrom(o.open_tok));
            b.skel.containers.truncate(o.containers);
            b.skel.errors.truncate(o.errors);
            out.containers = b.skel.containers;
            out.errors = b.skel.errors;
            return out;
        }
        if kind == Tok::Str {
            o.last_str_tok = ti;
        }
        b.token(pos, byte, reset);
        if b.stack.len() == 1 {
            let seg = close_segment(&b, o, ti, false);
            out.segments.push(seg);
            out.items.push(Item::Segment(u32c(out.segments.len() - 1)));
            open = None;
        }
    }
    if let Some(r) = replay_from.take() {
        out.items.push(Item::Replay(r..u32c(n)));
    }
    if let Some(o) = open.take() {
        let seg = close_segment(&b, &o, u32c(n.saturating_sub(1)), true);
        out.segments.push(seg);
        out.items.push(Item::Segment(u32c(out.segments.len() - 1)));
        out.tail = b.stack.split_off(1);
    }
    out.containers = b.skel.containers;
    out.errors = b.skel.errors;
    out
}

impl Builder {
    /// Stitches in one chunk's local Stage 2 result (must be called in chunk order).
    pub fn apply_stage2(
        &mut self,
        bytes: &[u8],
        base: u64,
        toks: &ChunkTokens,
        st: &Stage2Chunk,
        lines: &super::LineCounts,
    ) {
        let resets = &toks.string_resets;
        let mut r_ptr = 0usize;
        let mut replay = |this: &mut Builder, ti: usize| {
            let Some(&p) = toks.positions.get(ti) else {
                return;
            };
            while resets.get(r_ptr).is_some_and(|&r| r < p) {
                r_ptr += 1;
            }
            let reset = resets.get(r_ptr) == Some(&p);
            let byte = bytes.get(p as usize).copied().unwrap_or(b' ');
            this.token(base + u64::from(p), byte, reset);
        };
        let abs = |ti: u32| -> Option<u64> {
            toks.positions
                .get(ti as usize)
                .map(|&p| base + u64::from(p))
        };
        for item in &st.items {
            match item {
                Item::Replay(r) => {
                    for ti in r.start as usize..r.end as usize {
                        replay(self, ti);
                    }
                }
                Item::RawFrom(t) => {
                    for ti in *t as usize..toks.positions.len() {
                        replay(self, ti);
                    }
                }
                Item::Segment(si) => {
                    let Some(seg) = st.segments.get(*si as usize) else {
                        continue;
                    };
                    let (Some(open_pos), Some(last_pos)) = (abs(seg.open_tok), abs(seg.last_tok))
                    else {
                        continue;
                    };
                    let last_str = if seg.last_str_tok == NONE {
                        None
                    } else {
                        abs(seg.last_str_tok)
                    };
                    self.apply_segment(seg, st, open_pos, last_pos, last_str);
                }
            }
        }
        self.add_lines(lines);
        self.skel.indexed_until = base + bytes.len() as u64;
    }

    fn apply_segment(
        &mut self,
        seg: &Segment,
        st: &Stage2Chunk,
        open_pos: u64,
        last_pos: u64,
        last_str: Option<u64>,
    ) {
        // 1) Promote outer frames up to the segment's last token (they stay on the stack
        //    throughout).
        self.promote(last_pos);
        // 2) Effect of the opening token on the outer frame (child, checkpoint, grammar
        //    state/error).
        self.value_start(open_pos);
        if let Some(top) = self.stack.last_mut() {
            top.has_container_child = true;
            top.lines += u64::from(seg.extra_lines);
            top.saved += u64::from(seg.extra_saved);
        }
        // 3) Splice in the segment's containers: shift index, parent and depth.
        let outer = self.stack.last().and_then(|f| f.skel).unwrap_or(NONE);
        let depth_base = u32c(self.stack.len()) - 1;
        let global_base = u32c(self.skel.containers.len());
        let local_base = seg.c_start;
        let map = |local: u32| -> u32 {
            if local == 0 {
                outer
            } else {
                global_base + (local - local_base)
            }
        };
        if let Some(cs) = st.containers.get(seg.c_start as usize..seg.c_end as usize) {
            for c in cs {
                let mut c = c.clone();
                c.parent = map(c.parent);
                c.depth += depth_base;
                self.skel.containers.push(c);
            }
        }
        // 4) Errors in order (with the global limit); any excess not stored locally is only
        //    counted.
        let stored = st
            .errors
            .get(seg.e_start as usize..seg.e_end as usize)
            .unwrap_or(&[]);
        for e in stored {
            self.error(e.offset, e.kind);
        }
        self.skel.error_count += u64::from(seg.error_count).saturating_sub(stored.len() as u64);
        if last_str.is_some() {
            self.last_string_start = last_str;
        }
        // 5) Tail: local frames left open go onto the global stack.
        if seg.tail {
            for f in &st.tail {
                let mut f = f.clone();
                f.skel = f.skel.map(map);
                self.stack.push(f);
            }
            self.promoted = self.stack.iter().take_while(|f| f.skel.is_some()).count();
        }
    }
}
