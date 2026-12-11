use crate::config::Format;
use crate::error::ParseError;

/// End of a container that is still open.
pub const OPEN_END: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    /// Virtual root: its children are the top-level values (1 in JSON, 1 per line in NDJSON).
    Root,
    Object,
    Array,
}

/// A checkpoint: the big container's `ordinal`-th child starts at `offset`
/// (for object members, at the key's opening quote).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Checkpoint {
    pub offset: u64,
    pub ordinal: u64,
}

/// Line marker: there are `newlines_before` `\n`s before `offset`. An explicit (offset, count)
/// pair — a stride key implicit in the array index would not survive rebasing after a
/// length-changing save (ARCHITECTURE.md §10.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineMark {
    pub offset: u64,
    pub newlines_before: u64,
}

/// Lines longer than this (bytes, without the newline) are listed in [`Skeleton::long_lines`]:
/// the raw text view wraps them into rows instead of laying out one huge row.
pub const LONG_LINE: u64 = 64 * 1024;

/// A line longer than [`LONG_LINE`]: `start` is its first byte, `len` excludes its newline,
/// `line` is its 0-based number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LongLine {
    pub start: u64,
    pub len: u64,
    pub line: u64,
}

/// Largest raw span (bytes, brackets included) of a leaf container that the text view may show
/// on one line (`[1.5, 2.0, 3.25]`). A leaf container has only one-line children (scalars and
/// empty containers). The rule is
/// structural, so the indexer and the window parser agree on it; changing it needs a reindex.
pub const INLINE_MAX_SPAN: u64 = 120;

/// Pretty-printed line counts at a checkpoint, relative to the container's first child line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineCkpt {
    /// Lines of the children before the checkpoint's child, fully expanded, one element per line.
    pub lines_before: u64,
    /// Of those, lines saved when short leaf containers are shown on one line.
    pub saved_before: u64,
}

/// Pretty-printed size of a big container for the text view (docs: notes/tv-00).
///
/// Fully expanded, one element per line: scalar / empty container = 1 line; a non-empty
/// container = 1 + children + 1 (the virtual root: only its children). `saved` is the number
/// of those lines that disappear when short leaf containers ([`INLINE_MAX_SPAN`]) are shown on
/// one line, so both layouts are available without a reindex.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrettyLines {
    /// Total lines; 0 while the container is open (unknown).
    pub lines: u64,
    pub saved: u64,
    /// One entry per `checkpoints` element, same order. Empty for containers not built by the
    /// indexer (edit overlays): their counts are not known.
    pub marks: Vec<LineCkpt>,
}

/// Big (span >= T) container. Stored in pre-order in the vector (sorted by start).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BigContainer {
    pub start: u64,
    /// Offset after the closing bracket; [`OPEN_END`] while open.
    pub end: u64,
    pub child_count: u64,
    /// Parent index; `u32::MAX` for the root.
    pub parent: u32,
    pub kind: ContainerKind,
    pub depth: u32,
    /// Closed due to an error (truncated file, NDJSON line end, mismatched bracket).
    pub truncated: bool,
    /// The first child is always a checkpoint; after that, every child >= C away.
    pub checkpoints: Vec<Checkpoint>,
    pub pretty: PrettyLines,
}

impl BigContainer {
    pub fn is_open(&self) -> bool {
        self.end == OPEN_END
    }

    /// The nearest checkpoint at or before the `ordinal`-th child.
    pub fn checkpoint_for_ordinal(&self, ordinal: u64) -> Option<Checkpoint> {
        let i = self.checkpoints.partition_point(|c| c.ordinal <= ordinal);
        i.checked_sub(1)
            .and_then(|i| self.checkpoints.get(i))
            .copied()
    }

    /// The nearest checkpoint at or before `offset`.
    pub fn checkpoint_for_offset(&self, offset: u64) -> Option<Checkpoint> {
        let i = self.checkpoints.partition_point(|c| c.offset <= offset);
        i.checked_sub(1)
            .and_then(|i| self.checkpoints.get(i))
            .copied()
    }
}

/// Global, sparse index of the whole file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skeleton {
    pub format: Format,
    pub file_len: u64,
    pub containers: Vec<BigContainer>,
    /// Markers in ascending offset order (one per `line_stride` during indexing).
    pub line_table: Vec<LineMark>,
    pub line_stride: u64,
    /// Lines longer than [`LONG_LINE`], in offset order (the last line once complete).
    pub long_lines: Vec<LongLine>,
    pub errors: Vec<ParseError>,
    pub error_count: u64,
    pub indexed_until: u64,
    pub complete: bool,
}

impl Skeleton {
    pub fn empty(format: Format, file_len: u64, line_stride: u64) -> Self {
        Self {
            format,
            file_len,
            containers: Vec::new(),
            line_table: Vec::new(),
            line_stride,
            long_lines: Vec::new(),
            errors: Vec::new(),
            error_count: 0,
            indexed_until: 0,
            complete: false,
        }
    }

    pub fn root(&self) -> Option<&BigContainer> {
        self.containers.first()
    }

    /// Index of the big (real, not virtual-root) container starting at offset `start`.
    ///
    /// The virtual root (index 0) is skipped: if the file starts with `{`/`[` at byte 0, the
    /// root and the top-level value share a start, and a binary search over duplicate keys
    /// could return either.
    pub fn big_at(&self, start: u64) -> Option<u32> {
        let real = self.containers.get(1..)?;
        let i = real.binary_search_by_key(&start, |c| c.start).ok()?;
        u32::try_from(i + 1).ok()
    }

    pub fn container(&self, idx: u32) -> Option<&BigContainer> {
        self.containers.get(idx as usize)
    }

    /// 0-based line number for an offset (from the line table + counting at most
    /// `line_stride` bytes).
    pub fn line_of<S: crate::bytes::ByteSource + ?Sized>(
        &self,
        src: &S,
        offset: u64,
    ) -> Option<u64> {
        if self.line_stride == 0 {
            return None;
        }
        let i = self
            .line_table
            .partition_point(|m| m.offset <= offset)
            .checked_sub(1)?;
        let mark = self.line_table.get(i)?;
        let (from, base_count) = (mark.offset, mark.newlines_before);
        let to = offset.min(src.len());
        let w = src.window(from, usize::try_from(to.saturating_sub(from)).ok()?);
        let bytes = w.bytes();
        let span = bytes
            .range(usize::try_from(from).ok()?..usize::try_from(to).ok()?)
            .unwrap_or(&[]);
        Some(base_count + memchr::memchr_iter(b'\n', span).count() as u64)
    }
    pub fn apply(&mut self, delta: SkeletonDelta) {
        self.containers.extend(delta.new_containers);
        for u in delta.updates {
            if let Some(c) = self.containers.get_mut(u.idx as usize) {
                c.child_count = u.child_count;
                c.end = u.end;
                c.truncated = u.truncated;
                c.checkpoints.extend(u.new_checkpoints);
                c.pretty.lines = u.lines;
                c.pretty.saved = u.saved;
                c.pretty.marks.extend(u.new_marks);
            }
        }
        self.errors.extend(delta.new_errors);
        self.error_count = delta.error_count;
        self.line_table.extend(delta.new_lines);
        self.long_lines.extend(delta.new_long_lines);
        self.indexed_until = delta.indexed_until;
        self.complete = delta.complete;
    }
}

/// Incremental update for the UI thread (append-only, can be applied without a lock).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkeletonDelta {
    pub new_containers: Vec<BigContainer>,
    pub updates: Vec<ContainerUpdate>,
    pub new_errors: Vec<ParseError>,
    pub error_count: u64,
    pub new_lines: Vec<LineMark>,
    pub new_long_lines: Vec<LongLine>,
    pub indexed_until: u64,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerUpdate {
    pub idx: u32,
    pub child_count: u64,
    pub end: u64,
    pub truncated: bool,
    pub new_checkpoints: Vec<Checkpoint>,
    pub lines: u64,
    pub saved: u64,
    pub new_marks: Vec<LineCkpt>,
}
