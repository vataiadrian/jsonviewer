//! Navigation over the skeleton + window parser: child access, `locate(offset)`, JSON Path.
//!
//! A node is identified by its ordinal path from the virtual root; big containers are
//! identified by their skeleton index, small ones by the value's start offset ([`NodeRef`]).

use crate::bytes::{ByteSource, Bytes};
use crate::config::{Format, IndexConfig};
use crate::edit::IndexView;
use crate::index::{ContainerKind, OPEN_END, Skeleton};
use crate::text::{decode_string, key_segment, value_after_key};
use crate::window::{Context, Kind, NoBig, Stop, Tape, parse_siblings, parse_value, skip_siblings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeRef {
    /// Big container in the skeleton (0 is the virtual root).
    Big(u32),
    /// Small container at the value's start offset (`{` / `[`).
    Small(u64),
}

/// Description of a child for display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildInfo {
    pub ordinal: u64,
    /// Start of the child (for object members, the key's opening quote).
    pub start: u64,
    /// Opening quote of the key, if an object member.
    pub key: Option<u64>,
    /// Start of the value.
    pub value: u64,
    pub kind: Kind,
    /// For containers the child count (exact for big ones, at most 2^26-1 for small ones);
    /// for scalars the byte length.
    pub n: u64,
    pub big: Option<u32>,
    pub partial: bool,
}

impl ChildInfo {
    /// Whether it is expandable, and if so, how its children are reached.
    pub fn node_ref(&self) -> Option<NodeRef> {
        match (self.big, self.kind.is_container()) {
            (Some(i), _) => Some(NodeRef::Big(i)),
            (None, true) => Some(NodeRef::Small(self.value)),
            _ => None,
        }
    }
}

/// Big containers a `Doc` keeps a lookup cursor for.
const CURSORS: usize = 16;

/// From this many siblings ahead, `children` first tries the count-only skipper
/// ([`skip_siblings`]) instead of a tape parse over the skipped siblings.
const SKIP_MIN: u64 = 4;

/// Window requested for the skipper: the gap to the next checkpoint is < `C` (64 KiB) plus one
/// child; a longer stretch falls back to the tape.
/// Tests use tiny windows so every fallback path runs.
const SKIP_WINDOW: usize = if cfg!(test) { 256 } else { 192 * 1024 };

/// Short sibling runs are first parsed over a window this large ([`Doc::siblings_small`]).
const SMALL_WINDOW: usize = if cfg!(test) { 96 } else { 64 * 1024 };
const SMALL_WANT: u64 = 64;

/// Number of siblings parsed in one pass when advancing from a checkpoint.
const SCAN_BATCH: u64 = 4096;

/// Navigation over a byte source. `S`: `[u8]` / `Vec<u8>` (memory, mmap slice) or
/// [`crate::source::Source`] (mmap or pread). Every operation fetches only the window it needs.
pub struct Doc<'a, S: ByteSource + ?Sized = [u8]> {
    pub src: &'a S,
    /// Logical index view (without edits, the Skeleton itself).
    pub ix: IndexView<'a>,
    pub budget: u32,
    /// The last child returned per big container: (container, start, ordinal); a few
    /// containers (a path passes through several big ones). A later
    /// lookup of an ordinal at or after it resumes there when that is nearer than the
    /// checkpoint, so ascending lookups (a batch of edits planned in path order) scan each
    /// stretch once instead of once per lookup. Valid as long as the `Doc` lives: it borrows a
    /// fixed logical state.
    cursor: std::sync::Mutex<Vec<(u32, u64, u64)>>,
}

impl<'a, S: ByteSource + ?Sized> Doc<'a, S> {
    pub fn new(src: &'a S, skel: &'a Skeleton, cfg: &IndexConfig) -> Self {
        Self::with_index(src, IndexView::plain(skel), cfg)
    }

    /// Edited document: `src` is the logical byte source, `ix` the matching view.
    pub fn with_index(src: &'a S, ix: IndexView<'a>, cfg: &IndexConfig) -> Self {
        Self {
            src,
            ix,
            budget: cfg.window_budget(),
            cursor: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Window size for one parse: the budget + headroom for the value position after a key.
    fn win_len(&self) -> usize {
        self.budget as usize + 64 * 1024
    }

    pub fn root(&self) -> NodeRef {
        NodeRef::Big(0)
    }

    /// Last resort when the sibling run stopped in a long whitespace run and the next child has
    /// no exact checkpoint (the C-rule checkpoint can be lost after a finalize fills a gap):
    /// linearly step over the whitespace — and, if the run followed a value, the comma and the
    /// whitespace after it — to the start of the next value. Slower, but always correct.
    fn skip_gap(&self, tape: &Tape, limit: u64) -> Option<u64> {
        if tape.stop != Stop::Budget {
            return None;
        }
        const STEP: usize = 1 << 20;
        let ws = |c: u8| matches!(c, b' ' | b'\t' | b'\r' | b'\n');
        let (mut p, mut comma) = (tape.end, false);
        let starts_in_ws = {
            let w = self.src.window(p, 1);
            w.bytes()
                .get(usize::try_from(p).ok()?)
                .is_some_and(|&c| ws(c))
        };
        if !starts_in_ws {
            return None;
        }
        while p < limit {
            let w = self.src.window(p, STEP);
            let b = w.bytes();
            let mut moved = false;
            while let Some(&c) = b.get(usize::try_from(p).ok()?) {
                moved = true;
                if ws(c) {
                    p += 1;
                } else if c == b',' && !comma {
                    comma = true;
                    p += 1;
                } else {
                    return Some(p);
                }
                if p >= limit {
                    return None;
                }
            }
            if !moved {
                return None;
            }
        }
        None
    }

    /// Parses siblings over a window; if the window (pread) ran out before end of file and there
    /// was no progress or the last element is truncated, retries with a 4× window (max 64 MiB).
    /// On mmap the window is the whole file, so this never repeats.
    fn siblings_adaptive(
        &self,
        pos: u64,
        ctx: Context,
        want: u64,
    ) -> (crate::bytes::Win<'a>, Tape) {
        const MAX_WINDOW: usize = 64 * 1024 * 1024;
        let mut len = self.win_len();
        loop {
            let w = self.src.window(pos, len);
            let tape = parse_siblings(w.bytes(), pos, ctx, want, self.budget, &self.ix);
            let short = !w.bytes().reaches_eof()
                && tape.stop == Stop::Budget
                && tape.resume.is_none()
                && tape
                    .top_level()
                    .last()
                    .is_none_or(|i| tape.node(i).is_some_and(|n| n.partial()));
            if !short || len >= MAX_WINDOW {
                return (w, tape);
            }
            len = (len * 4).min(MAX_WINDOW);
        }
    }

    /// A short sibling run (≤ [`SMALL_WANT`] children) parsed over a [`SMALL_WINDOW`] instead of
    /// the full budget window, which with pread is a 704 KiB copy per lookup. Taken only when the
    /// run ended inside the small window on its own terms — the count reached or the parent
    /// closed, nothing partial, no error — so the tape is the one the full window would give;
    /// otherwise `None` and the caller parses the full window.
    fn siblings_small(
        &self,
        pos: u64,
        ctx: Context,
        want: u64,
    ) -> Option<(crate::bytes::Win<'a>, Tape)> {
        if want > SMALL_WANT {
            return None;
        }
        let w = self.src.window(pos, SMALL_WINDOW);
        let b = w.bytes();
        if b.end() as u64 >= self.src.len() || b.end() - b.base() >= self.win_len() {
            return None; // the small window is the full one (mmap, end of file): nothing to save
        }
        let tape = parse_siblings(b, pos, ctx, want, self.budget, &self.ix);
        if tape.error.is_some() || tape.nodes.iter().any(|n| n.partial()) {
            return None;
        }
        let ended_inside = matches!(tape.stop, Stop::Count | Stop::Complete)
            && tape.end < b.end() as u64
            && tape.resume.is_none_or(|r| r < b.end() as u64);
        // The run's last child is a big stub (the parser jumps to its skeleton end) whose end
        // lies past the full window too: up to the jump both parses read the same bytes, and
        // after it neither window holds any.
        let stub_past_full = tape.end >= pos.saturating_add(self.win_len() as u64)
            && tape
                .top_level()
                .last()
                .and_then(|i| tape.node(i))
                .is_some_and(|n| n.big());
        (ended_inside || stub_past_full).then_some((w, tape))
    }

    fn context(&self, kind: ContainerKind) -> Context {
        match kind {
            ContainerKind::Root => Context::Root {
                ndjson: self.ix.format() == Format::Ndjson,
            },
            ContainerKind::Object => Context::Object,
            ContainerKind::Array => Context::Array,
        }
    }

    fn small_tape(&self, start: u64) -> (crate::bytes::Win<'a>, Tape) {
        // Most small containers are far below the budget: try the small window first (see
        // `siblings_small` for why an accepted tape equals the full-window one).
        let w = self.src.window(start, SMALL_WINDOW);
        let b = w.bytes();
        if (b.end() as u64) < self.src.len() && b.end() - b.base() < self.win_len() {
            let tape = parse_value(b, start, self.budget, &NoBig);
            if matches!(tape.stop, Stop::Count | Stop::Complete)
                && tape.error.is_none()
                && tape.end < b.end() as u64
                && !tape.nodes.iter().any(|n| n.partial())
            {
                return (w, tape);
            }
        }
        let w = self.src.window(start, self.win_len());
        let tape = parse_value(w.bytes(), start, self.budget, &NoBig);
        (w, tape)
    }

    pub fn child_count(&self, node: NodeRef) -> u64 {
        match node {
            NodeRef::Big(i) => self.ix.container(i).map_or(0, |c| c.child_count),
            NodeRef::Small(s) => self
                .small_tape(s)
                .1
                .nodes
                .first()
                .map_or(0, |n| u64::from(n.n())),
        }
    }

    fn info(&self, src: Bytes<'_>, tape: &Tape, i: usize, ordinal: u64) -> Option<ChildInfo> {
        let node = tape.node(i)?;
        let start = tape.start(i)?;
        let key = node.has_key().then_some(start);
        let value = match key {
            Some(k) => match value_after_key(src, k) {
                Some(v) => v,
                // The value after the key is beyond the window (pread): request a window from
                // the key.
                None => {
                    value_after_key(self.src.window(k, self.win_len()).bytes(), k).unwrap_or(start)
                }
            },
            None => start,
        };
        let big = node.big().then(|| self.ix.big_at(value)).flatten();
        let n = match big.and_then(|b| self.ix.container(b)) {
            Some(c) => c.child_count,
            None => u64::from(node.n()),
        };
        Some(ChildInfo {
            ordinal,
            start,
            key,
            value,
            kind: node.kind(),
            n,
            big,
            partial: node.partial(),
        })
    }

    /// At most `count` children from ordinal `from`.
    pub fn children(&self, node: NodeRef, from: u64, count: usize) -> Vec<ChildInfo> {
        self.children_with(node, from, count, |_, _, _, info| info)
    }

    /// [`Self::children`], mapping each child together with the window and tape it was parsed
    /// from (`f(bytes, tape, node index, info)`), so a caller can read the child's subtree
    /// without parsing it again.
    pub(crate) fn children_with<T>(
        &self,
        node: NodeRef,
        from: u64,
        count: usize,
        mut f: impl FnMut(Bytes<'_>, &Tape, usize, ChildInfo) -> T,
    ) -> Vec<T> {
        let mut out = Vec::with_capacity(count.min(1024));
        let mut last: Option<(u64, u64)> = None;
        match node {
            NodeRef::Small(s) => {
                let (w, tape) = self.small_tape(s);
                for (ord, i) in tape
                    .children(0)
                    .enumerate()
                    .skip(usize::try_from(from).unwrap_or(usize::MAX))
                    .take(count)
                {
                    if let Some(info) = self.info(w.bytes(), &tape, i, ord as u64) {
                        out.push(f(w.bytes(), &tape, i, info));
                    }
                }
            }
            NodeRef::Big(idx) => {
                let Some(c) = self.ix.container(idx) else {
                    return out;
                };
                let Some((mut pos, mut ord)) = self.ix.ck_for_ordinal(idx, from) else {
                    return out;
                };
                let hint = self
                    .cursor
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .find(|c| c.0 == idx)
                    .copied();
                if let Some((_, p, o)) = hint
                    && o <= from
                    && o > ord
                {
                    (pos, ord) = (p, o);
                }
                let ctx = self.context(c.kind);
                let mut first = true;
                if from - ord >= SKIP_MIN && c.end != OPEN_END {
                    let w = self.src.window(pos, SKIP_WINDOW);
                    if let Some(p) = skip_siblings(w.bytes(), pos, ctx, from - ord) {
                        (pos, ord) = (p, from);
                    }
                }
                while out.len() < count && ord < c.child_count {
                    let want = (from.saturating_sub(ord)) + (count - out.len()) as u64;
                    let (w, tape) = match first.then(|| self.siblings_small(pos, ctx, want)) {
                        Some(Some(hit)) => hit,
                        _ => self.siblings_adaptive(pos, ctx, want),
                    };
                    first = false;
                    for i in tape.top_level() {
                        if ord >= from
                            && out.len() < count
                            && let Some(info) = self.info(w.bytes(), &tape, i, ord)
                        {
                            last = Some((info.start, info.ordinal));
                            out.push(f(w.bytes(), &tape, i, info));
                        }
                        ord += 1;
                    }
                    if out.len() >= count {
                        break; // done: no need to find where the run would continue
                    }
                    match (tape.stop, tape.resume) {
                        (Stop::Count | Stop::Budget, Some(r)) if r > pos => pos = r,
                        (Stop::Complete, _) => break,
                        // Run cannot continue (element too long, bounded whitespace, window
                        // end): jump to the next ordinal's checkpoint (ARCHITECTURE.md §6.3) — the C-rule
                        // guarantees one exists.
                        _ => match self.ix.ck_exactly(idx, ord, pos) {
                            Some(o) => pos = o,
                            None => match self.skip_gap(&tape, c.end) {
                                Some(o) if o > pos => pos = o,
                                _ => break,
                            },
                        },
                    }
                }
                if let Some((start, ordinal)) = last {
                    let mut cur = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
                    let entry = (idx, start, ordinal);
                    match cur.iter_mut().find(|c| c.0 == idx) {
                        Some(c) => *c = entry,
                        None => {
                            if cur.len() >= CURSORS {
                                cur.remove(0);
                            }
                            cur.push(entry);
                        }
                    }
                }
            }
        }
        out
    }

    pub fn child(&self, node: NodeRef, ordinal: u64) -> Option<ChildInfo> {
        self.children(node, ordinal, 1).into_iter().next()
    }

    /// Resolves an ordinal path from the root.
    pub fn resolve(&self, path: &[u64]) -> Option<Vec<ChildInfo>> {
        let mut node = self.root();
        let mut out = Vec::with_capacity(path.len());
        for (depth, &ord) in path.iter().enumerate() {
            let info = self.child(node, ord)?;
            out.push(info);
            if depth + 1 < path.len() {
                node = info.node_ref()?;
            }
        }
        Some(out)
    }

    /// The deepest value containing the offset, with its path from the root.
    /// Only READS — expanding is the caller's decision (see [`crate::rows::RowModel::reveal`]).
    pub fn locate(&self, offset: u64) -> Vec<ChildInfo> {
        self.locate_from(offset, &[])
    }

    /// [`Self::locate`], continuing from `hint`: the path of an offset located before (at or
    /// below `offset`). In a big container the scan starts at the hint's child instead of the
    /// checkpoint before it when that is closer, so sorted offsets (search hits) are found
    /// without rescanning the same siblings.
    pub fn locate_from(&self, offset: u64, hint: &[ChildInfo]) -> Vec<ChildInfo> {
        let mut path: Vec<ChildInfo> = Vec::new();
        let mut node = self.root();
        loop {
            // The hint's child at this depth, while the path so far is the hint's own.
            let same = path.len() < hint.len()
                && path.iter().zip(hint).all(|(a, b)| a.ordinal == b.ordinal);
            let h = hint.get(path.len()).filter(|_| same);
            let next = match node {
                NodeRef::Big(idx) => self.locate_in_big(idx, offset, h),
                NodeRef::Small(s) => {
                    self.locate_in_small(s, offset, &mut path);
                    return path;
                }
            };
            match next {
                Some(info) => {
                    path.push(info);
                    match info.node_ref() {
                        Some(r) => node = r,
                        None => return path,
                    }
                }
                None => return path,
            }
        }
    }

    fn locate_in_big(&self, idx: u32, offset: u64, hint: Option<&ChildInfo>) -> Option<ChildInfo> {
        let c = self.ix.container(idx)?;
        if c.kind != ContainerKind::Root && (offset < c.start || offset >= c.end) {
            return None;
        }
        let (mut pos, mut ord) = self.ix.ck_for_offset(idx, offset)?;
        if let Some(h) = hint
            && h.start > pos
            && h.start <= offset
        {
            (pos, ord) = (h.start, h.ordinal);
        }
        let ctx = self.context(c.kind);
        let mut best: Option<ChildInfo> = None;
        // The target is usually near the scan's start (a checkpoint, or the hint's child): a
        // short run first, longer ones while it is not reached, instead of a full batch.
        let mut want = SMALL_WANT;
        loop {
            let (w, tape) = match self.siblings_small(pos, ctx, want) {
                Some(small) => small,
                None => self.siblings_adaptive(pos, ctx, want),
            };
            want = (want * 4).min(SCAN_BATCH);
            for i in tape.top_level() {
                let start = tape.start(i)?;
                if start > offset {
                    return best.filter(|b| self.contains(b, offset, Some(start)));
                }
                best = self.info(w.bytes(), &tape, i, ord);
                ord += 1;
            }
            let end = (c.kind != ContainerKind::Root).then_some(c.end);
            match (tape.stop, tape.resume) {
                (Stop::Count | Stop::Budget, Some(r)) if r > pos => pos = r,
                (Stop::Complete, _) => return best.filter(|b| self.contains(b, offset, end)),
                _ => match self.ix.ck_exactly(idx, ord, pos) {
                    // The next child starts after the target: the target is in the previous one.
                    Some(o) if o > offset => {
                        return best.filter(|b| self.contains(b, offset, Some(o)));
                    }
                    Some(o) => pos = o,
                    None => match self.skip_gap(&tape, c.end) {
                        Some(o) if o > offset => {
                            return best.filter(|b| self.contains(b, offset, Some(o)));
                        }
                        Some(o) if o > pos => pos = o,
                        _ => return best.filter(|b| self.contains(b, offset, end)),
                    },
                },
            }
        }
    }

    /// Whether the child contains the offset. For a big child the skeleton end is exact; for a
    /// small one the next sibling's start (or the parent's end) is the upper bound.
    fn contains(&self, info: &ChildInfo, offset: u64, upper: Option<u64>) -> bool {
        if let Some(c) = info.big.and_then(|b| self.ix.container(b)) {
            return offset < c.end;
        }
        upper.is_none_or(|u| offset < u)
    }

    fn locate_in_small(&self, start: u64, offset: u64, path: &mut Vec<ChildInfo>) {
        let (w, tape) = self.small_tape(start);
        let mut node = 0usize;
        loop {
            let mut hit = None;
            for (ord, i) in tape.children(node).enumerate() {
                let Some(s) = tape.start(i) else { break };
                if s > offset {
                    break;
                }
                if offset < tape.subtree_end(i) {
                    hit = Some((ord, i));
                }
            }
            let Some((ord, i)) = hit else { return };
            let Some(info) = self.info(w.bytes(), &tape, i, ord as u64) else {
                return;
            };
            path.push(info);
            if !info.kind.is_container() {
                return;
            }
            node = i;
        }
    }

    /// End of a value (subtree): from the skeleton for big containers, by parsing for small
    /// ones, by length for scalars.
    pub fn value_end(&self, info: &ChildInfo) -> u64 {
        if let Some(c) = info.big.and_then(|b| self.ix.container(b)) {
            return c.end.min(self.src.len());
        }
        if info.kind.is_container() {
            return self.small_tape(info.value).1.end;
        }
        info.value + info.n
    }

    /// JSON Path (`$.users[42].email`). In JSON with a single top-level value the root is `$`;
    /// in NDJSON / with multiple top-level values it is `$[row]`.
    pub fn json_path(&self, path: &[ChildInfo]) -> String {
        let mut s = String::from("$");
        let single_root = self.ix.format() == Format::Json && self.ix.root_children() <= 1;
        for (depth, step) in path.iter().enumerate() {
            if depth == 0 {
                if !single_root {
                    s.push_str(&format!("[{}]", step.ordinal));
                }
                continue;
            }
            match step.key {
                Some(k) => {
                    let w = self.src.window(k, 4096 * 4);
                    s.push_str(&key_segment(&decode_string(w.bytes(), k, 4096).0));
                }
                None => s.push_str(&format!("[{}]", step.ordinal)),
            }
        }
        s
    }
}
pub mod lines;
pub mod raw;
#[cfg(test)]
mod tests;
