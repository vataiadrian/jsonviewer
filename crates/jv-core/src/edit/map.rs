//! `EditMap`: piece table + add buffer + structural patch + undo/redo. Every change is described
//! by a [`Txn`] such that replaying it from the sidecar (or via redo) yields byte-for-byte the
//! same state: structural facts are stored, not recomputed.

use super::patch::{
    ChildDelta, ContainerId, Deltas, ExtraCheckpoint, OverlayContainer, Reloc, StructPatch,
};
use super::pieces::{Anchor, Buf, Piece, PieceTable, cut, merged};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// A piece inside a history transaction that lives in an undo stash file (old bytes kept by a
/// save): `Buf::Add` with this bit set, the stash's index in bits 48..63 and the offset in the
/// low 48 bits. Never in the live table: undo / redo read it into the add buffer first.
const STASH_BIT: u64 = 1 << 63;
const STASH_SHIFT: u32 = 48;
const STASH_OFF: u64 = (1 << STASH_SHIFT) - 1;

fn stash_ref(p: &Piece) -> Option<(usize, u64)> {
    (p.buf == Buf::Add && p.start & STASH_BIT != 0).then_some((
        ((p.start & !STASH_BIT) >> STASH_SHIFT) as usize,
        p.start & STASH_OFF,
    ))
}

/// An undo stash file the history refers to; deleted when the last reference goes.
#[derive(Debug)]
struct StashFile {
    path: PathBuf,
    file: std::fs::File,
}

impl Drop for StashFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl StashFile {
    fn read(&self, off: u64, len: u64) -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; usize::try_from(len).map_err(std::io::Error::other)?];
        let mut done = 0usize;
        while done < buf.len() {
            let Some(rest) = buf.get_mut(done..) else {
                break;
            };
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_read(&self.file, rest, off + done as u64)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::read_at(&self.file, rest, off + done as u64)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the undo stash file is shorter than expected",
                ));
            }
            done += n;
        }
        Ok(buf)
    }
}

/// The undo stash a save wrote: old-file `[old, old + len)` is at `at` in the file at `path`
/// (`ranges`: `(old, len, at)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedStash {
    pub path: PathBuf,
    pub ranges: Vec<(u64, u64, u64)>,
}

/// The spill file: bytes too big to keep in memory (`Buf::Spill` pieces point into it), e.g. the
/// output of Format Document on a multi-GB file. Append-only. Deleted when the last map that
/// refers to it goes, unless it is kept for crash recovery ([`EditMap::keep_spill`]).
#[derive(Debug)]
pub struct SpillFile {
    path: PathBuf,
    file: std::fs::File,
    keep: std::sync::atomic::AtomicBool,
    /// Not beside this document (a journal named it elsewhere): it may be another document's,
    /// so it is never deleted from here.
    borrowed: bool,
    /// Line feeds per [`SPILL_BLOCK`] of the file (blocks the pieces cover), and their running
    /// sum: line counts over GBs of spilled text without reading it.
    lf: std::sync::RwLock<LfIndex>,
}

/// Block of the spill file's line-feed index; appenders start on a block boundary.
pub const SPILL_BLOCK: u64 = 64 * 1024;

#[derive(Debug, Default)]
struct LfIndex {
    /// `cum[k]`: line feeds in blocks `0..k` (`cum[0] = 0`).
    cum: Vec<u64>,
}

impl LfIndex {
    fn set(&mut self, first_block: u64, counts: &[u32]) {
        let first = usize::try_from(first_block).unwrap_or(usize::MAX);
        if self.cum.is_empty() {
            self.cum.push(0);
        }
        // Blocks no piece covers (an abandoned appender) count as empty.
        while self.cum.len() <= first {
            let last = self.cum.last().copied().unwrap_or(0);
            self.cum.push(last);
        }
        self.cum.truncate(first + 1);
        let mut acc = self.cum.last().copied().unwrap_or(0);
        for &c in counts {
            acc += u64::from(c);
            self.cum.push(acc);
        }
    }

    /// Line feeds in whole blocks `a..b` (`None`: not indexed).
    fn blocks(&self, a: u64, b: u64) -> Option<u64> {
        let (a, b) = (usize::try_from(a).ok()?, usize::try_from(b).ok()?);
        Some(self.cum.get(b)? - self.cum.get(a)?)
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        if self.keep.load(std::sync::atomic::Ordering::Relaxed) {
            // A sidecar names its bytes: on disk before the document closes (power loss).
            let _ = self.file.sync_data();
        } else if !self.borrowed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The same file under two spellings of its path (case, `..`, a drive letter or UNC form, a
/// link): the paths are equal, or both resolve to one file.
pub fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

impl SpillFile {
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Not beside this document: read only, never written or deleted from here.
    pub fn borrowed(&self) -> bool {
        self.borrowed
    }

    /// Fills `buf` from offset `off`.
    pub fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let Some(rest) = buf.get_mut(done..) else {
                break;
            };
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_read(&self.file, rest, off + done as u64)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::read_at(&self.file, rest, off + done as u64)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the spill file is shorter than expected",
                ));
            }
            done += n;
        }
        Ok(())
    }

    /// `[off, off + len)` of the file (zeros past a short file: a reader never fails).
    pub fn read(&self, off: u64, len: u64) -> Vec<u8> {
        let mut v = vec![0u8; usize::try_from(len).unwrap_or(0)];
        let _ = self.read_exact_at(&mut v, off);
        v
    }

    pub fn len(&self) -> u64 {
        self.file.metadata().map_or(0, |m| m.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Makes the written bytes durable (with the sidecar's Ctrl+S flush).
    pub fn sync(&self) -> std::io::Result<()> {
        self.file.sync_data()
    }

    /// CRC32 of `[start, start + len)` (an error if the file is shorter).
    pub fn crc_of(&self, start: u64, len: u64) -> std::io::Result<u32> {
        let mut h = crc32fast::Hasher::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut at = start;
        while at < start + len {
            let n = (start + len - at).min(buf.len() as u64);
            let b = buf.get_mut(..n as usize).unwrap_or(&mut []);
            self.read_exact_at(b, at)?;
            h.update(b);
            at += n;
        }
        Ok(h.finalize())
    }

    /// Indexes `[start, start + len)` by reading it (a span replayed from the sidecar).
    pub fn index_span(&self, start: u64, len: u64) -> std::io::Result<()> {
        let first = start / SPILL_BLOCK;
        let end = start + len;
        let mut counts = Vec::new();
        let mut buf = vec![0u8; SPILL_BLOCK as usize];
        let mut k = first;
        while k * SPILL_BLOCK < end {
            let a = k * SPILL_BLOCK;
            let n = SPILL_BLOCK.min(self.len().saturating_sub(a));
            let b = buf.get_mut(..n as usize).unwrap_or(&mut []);
            self.read_exact_at(b, a)?;
            counts.push(memchr::memchr_iter(b'\n', b).count() as u32);
            k += 1;
        }
        if let Ok(mut ix) = self.lf.write() {
            ix.set(first, &counts);
        }
        Ok(())
    }

    fn scan(&self, a: u64, b: u64) -> Vec<u8> {
        self.read(a, b.saturating_sub(a))
    }

    /// Line feeds in `[a, b)`.
    pub fn count_lf(&self, a: u64, b: u64) -> u64 {
        if a >= b {
            return 0;
        }
        let (ka, kb) = (a.div_ceil(SPILL_BLOCK), b / SPILL_BLOCK);
        if ka < kb
            && let Some(mid) = self.lf.read().ok().and_then(|ix| ix.blocks(ka, kb))
        {
            let n = |x: &[u8]| memchr::memchr_iter(b'\n', x).count() as u64;
            return n(&self.scan(a, ka * SPILL_BLOCK)) + mid + n(&self.scan(kb * SPILL_BLOCK, b));
        }
        memchr::memchr_iter(b'\n', &self.scan(a, b)).count() as u64
    }

    /// The `j`-th line feed (0-based) in `[a, b)`.
    pub fn nth_lf(&self, a: u64, b: u64, mut j: u64) -> Option<u64> {
        let mut pos = a;
        while pos < b {
            let k = pos / SPILL_BLOCK;
            // Skip whole blocks by their counts.
            if pos == k * SPILL_BLOCK
                && let Ok(ix) = self.lf.read()
            {
                let lim = b / SPILL_BLOCK;
                if k < lim && ix.blocks(k, lim).is_some() {
                    // Last block start with fewer than j + 1 line feeds before it.
                    let (mut lo, mut hi) = (k, lim);
                    while lo < hi {
                        let mid = (lo + hi).div_ceil(2);
                        if ix.blocks(k, mid).is_some_and(|c| c <= j) {
                            lo = mid;
                        } else {
                            hi = mid - 1;
                        }
                    }
                    j -= ix.blocks(k, lo).unwrap_or(0);
                    pos = lo * SPILL_BLOCK;
                    if pos >= b {
                        return None;
                    }
                }
            }
            let end = ((pos / SPILL_BLOCK + 1) * SPILL_BLOCK).min(b);
            let bytes = self.scan(pos, end);
            let mut it = memchr::memchr_iter(b'\n', &bytes);
            let jj = usize::try_from(j).ok()?;
            match it.nth(jj) {
                Some(i) => return Some(pos + i as u64),
                None => j -= memchr::memchr_iter(b'\n', &bytes).count() as u64,
            }
            pos = end;
        }
        None
    }
}

/// Appends to the spill file, on any thread ([`EditMap::spill_appender`]).
#[derive(Debug)]
pub struct SpillAppender {
    file: std::fs::File,
    start: u64,
    pos: u64,
    /// Line feeds per block from `start` (block aligned).
    lf: Vec<u32>,
    crc: crc32fast::Hasher,
    /// Finished: the bytes belong to a span. Otherwise dropping cuts them off again.
    done: bool,
}

impl Drop for SpillAppender {
    fn drop(&mut self) {
        if !self.done && self.pos > self.start {
            // Aborted (Format cancelled): the tail is nobody's.
            let _ = self.file.set_len(self.start);
        }
    }
}

/// Bytes an appender wrote: `[start, start + len)` of the spill file, their CRC32 (the
/// sidecar record carries it: a torn spill file is detected, never read as wrong bytes) and
/// their line-feed index ([`EditMap::splice_spill`] installs it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpillSpan {
    pub start: u64,
    pub len: u64,
    pub crc: u32,
    lf: Vec<u32>,
}

impl SpillAppender {
    pub fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        // Count the line feeds per block before the bytes go out.
        let mut at = self.pos;
        let mut rest = bytes;
        while !rest.is_empty() {
            let k = usize::try_from((at - self.start) / SPILL_BLOCK).unwrap_or(usize::MAX);
            let room = usize::try_from(SPILL_BLOCK - at % SPILL_BLOCK).unwrap_or(usize::MAX);
            let (head, tail) = rest.split_at(room.min(rest.len()));
            if self.lf.len() <= k {
                self.lf.resize(k + 1, 0);
            }
            if let Some(c) = self.lf.get_mut(k) {
                *c += memchr::memchr_iter(b'\n', head).count() as u32;
            }
            at += head.len() as u64;
            rest = tail;
        }
        self.crc.update(bytes);
        let mut buf = bytes;
        while !buf.is_empty() {
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_write(&self.file, buf, self.pos)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::write_at(&self.file, buf, self.pos)?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            buf = buf.get(n..).unwrap_or(&[]);
            self.pos += n as u64;
        }
        Ok(())
    }

    /// Bytes written so far.
    pub fn written(&self) -> u64 {
        self.pos - self.start
    }

    pub fn finish(mut self) -> SpillSpan {
        self.done = true;
        SpillSpan {
            start: self.start,
            len: self.pos - self.start,
            crc: std::mem::take(&mut self.crc).finalize(),
            lf: std::mem::take(&mut self.lf),
        }
    }
}

impl std::io::Write for SpillAppender {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        SpillAppender::write(self, buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What [`EditMap::rebase_after_save`] did with the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rebased {
    /// Undo / redo still work across the save.
    Kept,
    /// The history referred to old bytes that were not kept (no stash, or a range missing from
    /// it): it is gone, the saved state is the new start.
    Dropped,
}

/// Row-model adjustment (applied to the jv-app `RowModel`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowSplice {
    pub parent: Vec<u64>,
    pub at: u64,
    pub removed: u64,
    pub inserted: u64,
    /// Path of a replaced container value: its expanded subtree is stale and must be collapsed.
    pub collapse: Option<Vec<u64>>,
}

/// One splice of a transaction: `[at, at + removed_len)` became `inserted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Splice {
    pub at: u64,
    pub removed: Vec<Piece>,
    pub inserted: Vec<Piece>,
}

impl Splice {
    pub fn removed_len(&self) -> u64 {
        self.removed.iter().map(|p| p.len).sum()
    }
    pub fn inserted_len(&self) -> u64 {
        self.inserted.iter().map(|p| p.len).sum()
    }
    fn delta(&self) -> i64 {
        self.inserted_len() as i64 - self.removed_len() as i64
    }
}

/// A splice to commit: `[at, at + remove)` → `insert` (coordinates before the transaction).
#[derive(Clone, Debug)]
pub struct Step {
    pub at: u64,
    pub remove: u64,
    pub insert: Vec<Piece>,
}

/// How a text edit joins the previous one: a run of typing (same id, adjacent position) is one
/// undo step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    New,
    Typing(u64),
}

/// The effect of a text edit, in logical coordinates: `[at, at + removed)` became `inserted`
/// bytes. `seq`: the undo step it belongs to (an earlier one when `merged`; 0 when the step
/// cancelled out and was dropped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextChange {
    pub at: u64,
    pub removed: u64,
    pub inserted: u64,
    pub version: u64,
    pub seq: u64,
    pub merged: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// `[at, at + remove)` does not lie within the document of length `len`.
    OutOfRange { at: u64, remove: u64, len: u64 },
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfRange { at, remove, len } => write!(
                f,
                "the range {at}..{} is outside the document (length {len})",
                at.saturating_add(*remove)
            ),
        }
    }
}

impl std::error::Error for EditError {}

/// Whether the Skeleton (plus the structural patch) still describes the logical document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Structure {
    Clean,
    /// A text edit touched the document at `from`; the structure before it is still valid.
    Stale {
        from: u64,
    },
}

/// One undoable change: a single edit, or a batch of non-overlapping edits (one Ctrl+Z).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Txn {
    pub seq: u64,
    /// In the order of application: descending `at`, non-overlapping. Each `at` is valid both
    /// before the transaction and at the time of its own application (only higher splices ran
    /// before it).
    pub splices: Vec<Splice>,
    /// (index into `deltas`, old, new): re-binding of deltas whose anchor was removed.
    pub reanchored: Vec<(u32, ChildDelta, ChildDelta)>,
    /// (index into the PRE-edit `extras`, ascending): extra checkpoints whose anchor was removed.
    pub extras_removed: Vec<(u32, ExtraCheckpoint)>,
    /// The same for committed (already written in place) facts (E2; never reaches the sidecar).
    pub committed_reanchored: Vec<(u32, ChildDelta, ChildDelta)>,
    pub committed_extras_removed: Vec<(u32, ExtraCheckpoint)>,
    pub deltas: Vec<ChildDelta>,
    pub extras: Vec<ExtraCheckpoint>,
    pub overlays: Vec<OverlayContainer>,
    /// Row-model adjustments in the order of application (undo: inverses in reverse).
    pub rows: Vec<RowSplice>,
    pub label: String,
}

impl Txn {
    /// More than one splice (a `K_BATCH` record in the sidecar).
    pub fn is_batch(&self) -> bool {
        self.splices.len() != 1 || self.rows.len() != 1
    }

    /// Whether a piece it removes or inserts is in the spill file (a sidecar transaction cannot
    /// name it).
    pub fn touches_spill(&self) -> bool {
        self.splices
            .iter()
            .flat_map(|s| s.removed.iter().chain(&s.inserted))
            .any(|p| p.buf == Buf::Spill)
    }

    /// A text edit (no row-model adjustment; every value-level operation has one).
    pub fn is_text(&self) -> bool {
        self.rows.is_empty()
    }

    /// The first logical position the transaction touches.
    pub fn first_at(&self) -> u64 {
        self.splices.iter().map(|s| s.at).min().unwrap_or(0)
    }

    /// The splices in ascending order, in coordinates BEFORE the transaction:
    /// `(at, removed_len, inserted)`.
    fn forward(&self) -> Vec<(u64, u64, &[Piece])> {
        self.splices
            .iter()
            .rev()
            .map(|s| (s.at, s.removed_len(), s.inserted.as_slice()))
            .collect()
    }

    /// The inverse splices in ascending order, in coordinates AFTER the transaction:
    /// `(at, inserted_len, removed)`.
    fn backward(&self) -> Vec<(u64, u64, &[Piece])> {
        let mut shift = 0i64;
        let mut out = Vec::with_capacity(self.splices.len());
        for s in self.splices.iter().rev() {
            let at = u64::try_from(i64::try_from(s.at).unwrap_or(i64::MAX) + shift).unwrap_or(0);
            out.push((at, s.inserted_len(), s.removed.as_slice()));
            shift += s.delta();
        }
        out
    }

    /// Whether the splices are in descending order and do not overlap.
    fn well_ordered(&self) -> bool {
        self.splices
            .windows(2)
            .all(|w| matches!(w, [hi, lo] if lo.at + lo.removed_len() <= hi.at))
    }
}

/// Structural facts of a new edit, in logical coordinates AFTER the splice (of a batch: after
/// ALL its splices). An extra checkpoint's ordinal is the logical one in the state right after its
/// own splice, plus the child-count deltas of the batch's lower splices in the same container.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// (container, position, inclusive, delta)
    pub deltas: Vec<(ContainerId, u64, bool, i64)>,
    /// (container, child start, logical ordinal)
    pub extras: Vec<(ContainerId, u64, u64)>,
}

/// A section committed in place (E2), in logical coordinates BEFORE the commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// Logical start of the section and length of the new content (L).
    pub ls: u64,
    pub l_len: u64,
    /// This many original bytes after L (comma + whitespace up to end of line) were rewritten too.
    pub tail_len: u64,
    /// The overwritten original gap `[a, b)`; the physical region is `[a, a + region_len)`.
    pub a: u64,
    pub b: u64,
    pub region_len: u64,
    /// Class B (E3): old offsets of the whitespace stolen from the `[b, b + tail_len)` region;
    /// empty: class A (at most one comma moves).
    pub stolen: Vec<u64>,
}

impl Written {
    fn reloc(&self) -> Option<Reloc> {
        (!self.stolen.is_empty()).then(|| Reloc {
            a: self.a,
            b: self.b,
            r1: self.b + self.tail_len,
            stolen: self.stolen.clone(),
        })
    }
}

/// For splitting facts at commit time: a section's logical range (`[ls, le]`, plus the trailing
/// whitespace / comma up to `ext_end`) and whether it was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanRange {
    pub ls: u64,
    pub le: u64,
    pub ext_end: u64,
    pub written: bool,
}

/// Snapshot written to the sidecar (E2): the pending state that remained after a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub base_len: u64,
    pub pieces: Vec<Piece>,
    pub deltas: Vec<ChildDelta>,
    pub extras: Vec<ExtraCheckpoint>,
    pub overlays: Vec<OverlayContainer>,
    pub baseline: u64,
}

#[derive(Clone, Debug)]
pub struct EditMap {
    pub pieces: PieceTable,
    pub add: Vec<u8>,
    pub patch: StructPatch,
    undo: Vec<Txn>,
    redo: Vec<Txn>,
    next_seq: u64,
    /// Number of pending sections left over from an earlier commit that can no longer be undone
    /// individually (from the sidecar snapshot).
    baseline: usize,
    /// Bumped on every change (cache key).
    pub version: u64,
    /// Parallel to `undo`: the lowest position a text edit touched in `undo[..=i]`
    /// (`u64::MAX`: none).
    stale: Vec<u64>,
    /// (group, seq): the top undo step is a run of typing that a further keystroke may extend.
    typing: Option<(u64, u64)>,
    /// The undo position (top seq, 0: empty) and baseline the file on disk matches; `None`: no
    /// reachable state does.
    saved: Option<u64>,
    saved_baseline: usize,
    /// Undo stash files the history refers to (index = the stash index in a stash piece).
    stashes: Vec<Arc<StashFile>>,
    /// Transactions up to this seq were made before the last save: their pieces are stash or
    /// add bytes, so a redo checks only their lengths against the table.
    rebased_upto: u64,
    /// Lowest position where the document may differ from the last saved file because an
    /// undo went back past the save (`u64::MAX`: never).
    base_stale: u64,
    /// The spill file `Buf::Spill` pieces read from.
    pub spill: Option<Arc<SpillFile>>,
    /// Where the next spill appender starts (one at a time).
    spill_end: u64,
    /// [`Self::keep_spill`]: also applies to a spill file attached later.
    spill_keep: bool,
    /// The spans of the spill file the document took in: (start, len, CRC32). A sidecar names
    /// them before a transaction with spilled pieces ([`Self::adopt_spill_spans`] on replay).
    spill_spans: Vec<(u64, u64, u32)>,
}

impl EditMap {
    /// The pending state without the undo / redo history (to plan a batch on elsewhere).
    pub fn planning_copy(&self) -> Self {
        Self {
            pieces: self.pieces.clone(),
            add: self.add.clone(),
            patch: self.patch.clone(),
            undo: Vec::new(),
            redo: Vec::new(),
            next_seq: self.next_seq,
            baseline: self.baseline,
            version: self.version,
            stale: Vec::new(),
            typing: None,
            saved: self.saved,
            saved_baseline: self.saved_baseline,
            stashes: Vec::new(),
            rebased_upto: self.rebased_upto,
            base_stale: self.base_stale,
            spill: self.spill.clone(),
            spill_end: self.spill_end,
            spill_keep: self.spill_keep,
            spill_spans: self.spill_spans.clone(),
        }
    }

    pub fn new(base_len: u64) -> Self {
        Self {
            pieces: PieceTable::identity(base_len),
            add: Vec::new(),
            patch: StructPatch::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            next_seq: 1,
            baseline: 0,
            version: 0,
            stale: Vec::new(),
            typing: None,
            saved: Some(0),
            saved_baseline: 0,
            stashes: Vec::new(),
            rebased_upto: 0,
            base_stale: u64::MAX,
            spill: None,
            spill_end: 0,
            spill_keep: false,
            spill_spans: Vec::new(),
        }
    }

    pub fn len(&self) -> u64 {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// No edit in effect, and the logical structure matches the Skeleton (the redo stack may be
    /// non-empty).
    pub fn is_identity(&self) -> bool {
        self.undo.is_empty()
            && self.baseline == 0
            && self.pieces.is_identity()
            && self.patch.is_empty()
    }

    /// Uncommitted changes: the transactions in effect + sections left over from an earlier
    /// commit.
    pub fn pending(&self) -> usize {
        self.baseline + self.undo.len()
    }

    /// Whether there is an individually undoable step.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn applied(&self) -> &[Txn] {
        &self.undo
    }

    /// Whether step `seq` was made before the last save. Undoing or redoing one changes the
    /// document against a file the journal does not describe it from (its bytes come from the
    /// undo stash): the journal is started over from [`Self::journal_base`].
    pub fn before_save(&self, seq: u64) -> bool {
        seq <= self.rebased_upto
    }

    /// The next step gets sequence number `n` at least (a journal started after earlier steps,
    /// replayed: its text edits are numbered as they were).
    pub fn start_seq_at(&mut self, n: u64) {
        self.next_seq = self.next_seq.max(n);
    }

    /// Whether a piece refers to the spill file.
    pub fn has_spill_pieces(&self) -> bool {
        self.pieces.pieces().iter().any(|p| p.buf == Buf::Spill)
    }

    /// The spill file's spans the document took in: (start, len, CRC32).
    pub fn spill_spans(&self) -> &[(u64, u64, u32)] {
        &self.spill_spans
    }

    /// Sidecar replay: attaches the spill file at `path` and takes in `spans` (checked against
    /// their CRCs: a torn spill file is an error, never wrong bytes), so transactions with
    /// spilled pieces can be applied.
    pub fn adopt_spill_spans(
        &mut self,
        path: &std::path::Path,
        borrowed: bool,
        spans: &[(u64, u64, u32)],
    ) -> Result<(), String> {
        self.attach_existing_spill(path, borrowed)
            .map_err(|e| format!("the spill file cannot be opened: {e}"))?;
        let f = self.spill.clone().ok_or("no spill file")?;
        for &(start, len, crc) in spans {
            match f.crc_of(start, len) {
                Ok(c) if c == crc => {}
                _ => return Err("the spill file does not hold the edit's bytes".to_owned()),
            }
            let _ = f.index_span(start, len);
            self.spill_end = self.spill_end.max(start + len);
            if !self.spill_spans.contains(&(start, len, crc)) {
                self.spill_spans.push((start, len, crc));
            }
        }
        Ok(())
    }

    /// Takes back the step just made (it could not be journaled): as if it never happened,
    /// its sequence number included (a sidecar replay numbers later text edits without it).
    pub fn retract(&mut self) {
        if self.undo().is_none() {
            return;
        }
        if let Some(t) = self.redo.pop()
            && t.seq + 1 == self.next_seq
        {
            self.next_seq = t.seq;
        }
    }

    /// The latest sequence number handed out (0: none yet).
    pub fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// The document as one step from the saved file (replace it all with the current pieces),
    /// for a journal started over after an undo or redo past the save: replayed on the saved
    /// file it gives the document, whatever history led there (that history's stash does not
    /// survive a crash anyway). Takes a sequence number of its own. `None`: no edit in effect.
    pub fn journal_base(&mut self) -> Option<Txn> {
        if self.pieces.is_identity() {
            return None;
        }
        let file = self.pieces.base_len();
        let removed = if file > 0 {
            vec![Piece {
                buf: Buf::Orig,
                start: 0,
                len: file,
            }]
        } else {
            Vec::new()
        };
        let seq = self.next_seq;
        self.next_seq += 1;
        Some(Txn {
            seq,
            splices: vec![Splice {
                at: 0,
                removed,
                inserted: self.pieces.pieces().to_vec(),
            }],
            reanchored: Vec::new(),
            extras_removed: Vec::new(),
            committed_reanchored: Vec::new(),
            committed_extras_removed: Vec::new(),
            deltas: Vec::new(),
            extras: Vec::new(),
            overlays: Vec::new(),
            rows: Vec::new(),
            label: "Changes since the last save".into(),
        })
    }

    /// The step the next redo re-applies (the last one undone).
    pub fn last_undone(&self) -> Option<&Txn> {
        self.redo.last()
    }

    pub fn last_label(&self) -> Option<&str> {
        self.undo.last().map(|t| t.label.as_str())
    }

    /// Bytes into the add buffer; the returned piece can be inserted.
    pub fn push_add(&mut self, bytes: &[u8]) -> Piece {
        let start = self.add.len() as u64;
        self.add.extend_from_slice(bytes);
        Piece {
            buf: Buf::Add,
            start,
            len: bytes.len() as u64,
        }
    }

    /// New edit: splice + record the structural facts. Clears the redo stack.
    pub fn commit(
        &mut self,
        at: u64,
        remove: u64,
        insert: Vec<Piece>,
        facts: &Facts,
        rows: RowSplice,
        label: String,
    ) -> u64 {
        self.commit_batch(vec![Step { at, remove, insert }], facts, vec![rows], label)
    }

    /// New transaction of one or more splices (one undo step). `steps`: non-overlapping, in
    /// coordinates before the transaction, any order (applied back to front); `facts`: in
    /// coordinates after ALL splices; `rows`: in the order of application. Equivalent to
    /// committing the steps one by one back to front: a delta whose anchor a splice removes is
    /// re-bound (inclusive) to the first byte after that splice's insertion. Clears the redo
    /// stack.
    pub fn commit_batch(
        &mut self,
        mut steps: Vec<Step>,
        facts: &Facts,
        rows: Vec<RowSplice>,
        label: String,
    ) -> u64 {
        steps.sort_by_key(|s| s.at);
        // Which splice removes a (live, pre-transaction) position; a dead anchor counts as
        // removed by the first applied (highest) splice, as a one-by-one commit would see it.
        let ranges: Vec<(u64, u64)> = steps.iter().map(|s| (s.at, s.at + s.remove)).collect();
        let killer = |p: Option<u64>| -> Option<usize> {
            let Some(p) = p else {
                return ranges.len().checked_sub(1);
            };
            let j = ranges.partition_point(|r| r.1 <= p);
            ranges.get(j).filter(|r| r.0 <= p).map(|_| j)
        };
        let pieces = &self.pieces;
        let dead_deltas = |v: &[ChildDelta]| -> Vec<(usize, usize)> {
            v.iter()
                .enumerate()
                .filter_map(|(i, d)| killer(pieces.logical(d.at)).map(|j| (i, j)))
                .collect()
        };
        let dead_extras = |v: &[ExtraCheckpoint]| -> Vec<usize> {
            v.iter()
                .enumerate()
                .filter_map(|(i, e)| killer(pieces.logical(e.at)).map(|_| i))
                .collect()
        };
        let pend_dead = dead_deltas(&self.patch.deltas);
        let comm_dead = dead_deltas(&self.patch.committed_deltas);
        let pend_xdead = dead_extras(&self.patch.extras);
        let comm_xdead = dead_extras(&self.patch.committed_extras);
        // The first byte after each splice's insertion, in final coordinates.
        let mut after_pos = Vec::with_capacity(steps.len());
        let mut shift = 0i64;
        for s in &steps {
            let ins: u64 = s.insert.iter().map(|p| p.len).sum();
            let at = i64::try_from(s.at).unwrap_or(i64::MAX) + shift;
            after_pos.push(u64::try_from(at).unwrap_or(0) + ins);
            shift += ins as i64 - s.remove as i64;
        }
        let edits: Vec<(u64, u64, &[Piece])> = steps
            .iter()
            .map(|s| (s.at, s.remove, s.insert.as_slice()))
            .collect();
        let removed = self.pieces.splice_many(&edits);
        let after: Vec<Anchor> = after_pos.iter().map(|&p| self.pieces.anchor(p)).collect();
        let reanchor = |v: &mut Vec<ChildDelta>, dead: &[(usize, usize)]| {
            let mut out = Vec::with_capacity(dead.len());
            for &(i, j) in dead {
                if let (Some(d), Some(&a)) = (v.get_mut(i), after.get(j)) {
                    let old = *d;
                    d.at = a;
                    d.inclusive = true;
                    out.push((u32::try_from(i).unwrap_or(u32::MAX), old, *d));
                }
            }
            out
        };
        let reanchored = reanchor(&mut self.patch.deltas, &pend_dead);
        let committed_reanchored = reanchor(&mut self.patch.committed_deltas, &comm_dead);
        let prune = |v: &mut Vec<ExtraCheckpoint>, dead: &[usize]| {
            let mut removed = Vec::with_capacity(dead.len());
            let mut kept = Vec::with_capacity(v.len());
            let mut d = dead.iter().peekable();
            for (i, e) in std::mem::take(v).into_iter().enumerate() {
                if d.peek() == Some(&&i) {
                    d.next();
                    removed.push((u32::try_from(i).unwrap_or(u32::MAX), e));
                } else {
                    kept.push(e);
                }
            }
            *v = kept;
            removed
        };
        let extras_removed = prune(&mut self.patch.extras, &pend_xdead);
        let committed_extras_removed = prune(&mut self.patch.committed_extras, &comm_xdead);
        let deltas: Vec<ChildDelta> = facts
            .deltas
            .iter()
            .map(|&(container, pos, inclusive, delta)| ChildDelta {
                container,
                at: self.pieces.anchor(pos),
                inclusive,
                delta,
            })
            .collect();
        self.patch.deltas.extend_from_slice(&deltas);
        self.patch.resolve(&self.pieces);
        let extras: Vec<ExtraCheckpoint> = facts
            .extras
            .iter()
            .map(|&(container, pos, ord)| ExtraCheckpoint {
                container,
                at: self.pieces.anchor(pos),
                base_ordinal: i64::try_from(ord).unwrap_or(i64::MAX)
                    - self.patch.d_pend(container, pos),
            })
            .collect();
        self.patch.extras.extend_from_slice(&extras);
        self.patch.resolve(&self.pieces);
        let splices: Vec<Splice> = steps
            .into_iter()
            .zip(removed)
            .rev()
            .map(|(s, removed)| Splice {
                at: s.at,
                removed,
                inserted: s.insert,
            })
            .collect();
        let txn = Txn {
            seq: self.next_seq,
            splices,
            reanchored,
            extras_removed,
            committed_reanchored,
            committed_extras_removed,
            deltas,
            extras,
            overlays: Vec::new(),
            rows,
            label,
        };
        self.next_seq += 1;
        self.redo.clear();
        self.version += 1;
        let seq = txn.seq;
        self.typing = None;
        self.push_undo(txn);
        seq
    }

    fn push_undo(&mut self, txn: Txn) {
        let prev = self.stale.last().copied().unwrap_or(u64::MAX);
        self.stale.push(if txn.is_text() {
            prev.min(txn.first_at())
        } else {
            prev
        });
        self.undo.push(txn);
    }

    fn pop_undo(&mut self) -> Option<Txn> {
        self.stale.pop();
        self.typing = None;
        self.undo.pop()
    }

    fn top_seq(&self) -> u64 {
        self.undo.last().map_or(0, |t| t.seq)
    }

    /// Text edit: logical `[at, at + remove)` becomes `bytes`. One undo step, or folded into the
    /// previous one when that is a run of typing with the same `Typing` id and this edit touches
    /// its inserted text (adjacent or overlapping). Clears the redo stack; the structure becomes
    /// stale from `at`.
    pub fn splice_text(
        &mut self,
        at: u64,
        remove: u64,
        bytes: &[u8],
        group: Group,
    ) -> Result<TextChange, EditError> {
        let len = self.len();
        if at > len || remove > len - at {
            return Err(EditError::OutOfRange { at, remove, len });
        }
        let insert = if bytes.is_empty() {
            Vec::new()
        } else {
            vec![self.push_add(bytes)]
        };
        Ok(self.splice_pieces(at, remove, insert, group))
    }

    /// Opens (or creates) the spill file at `path` for `Buf::Spill` pieces; an existing one is
    /// kept as it is (sidecar replay). Only one per map: a different path is refused.
    pub fn attach_spill(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        self.attach_spill_as(path, true, false)
    }

    /// Sidecar replay: lets go of a spill file that turned out to hold other bytes (before any
    /// piece refers to it), to try another.
    pub fn detach_spill(&mut self) {
        self.spill = None;
        self.spill_end = 0;
        self.spill_spans.clear();
    }

    /// Sidecar replay: attaches the spill file a journal names, which must exist (it is not
    /// created). `borrowed`: not beside this document, never deleted from here.
    pub fn attach_existing_spill(
        &mut self,
        path: &std::path::Path,
        borrowed: bool,
    ) -> std::io::Result<()> {
        self.attach_spill_as(path, false, borrowed)
    }

    fn attach_spill_as(
        &mut self,
        path: &std::path::Path,
        create: bool,
        borrowed: bool,
    ) -> std::io::Result<()> {
        if let Some(s) = &self.spill {
            return if same_file(&s.path, path) {
                Ok(())
            } else if s.borrowed {
                Err(std::io::Error::other(format!(
                    "the recovered edits read the spill file at {} (the document was moved \
                     without it) — save first",
                    s.path.display()
                )))
            } else {
                Err(std::io::Error::other(
                    "this document already has another spill file",
                ))
            };
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            // A borrowed one is only read (it may be read-only).
            .write(!borrowed)
            .create(create)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        self.spill = Some(Arc::new(SpillFile {
            path: path.to_path_buf(),
            file,
            keep: std::sync::atomic::AtomicBool::new(self.spill_keep),
            borrowed,
            lf: Default::default(),
        }));
        self.spill_end = self.spill_end.max(len);
        Ok(())
    }

    /// An appender at the end of the spill file (attach one first, [`Self::attach_spill`]):
    /// write the bytes, possibly on another thread, then [`Self::splice_spill`] the span. Only
    /// one at a time; an appender dropped without a splice leaves unused bytes in the file.
    pub fn spill_appender(&mut self) -> std::io::Result<SpillAppender> {
        let s = self
            .spill
            .as_ref()
            .ok_or_else(|| std::io::Error::other("no spill file attached"))?;
        let start = self.spill_end.max(s.len()).next_multiple_of(SPILL_BLOCK);
        Ok(SpillAppender {
            file: s.file.try_clone()?,
            start,
            pos: start,
            lf: Vec::new(),
            crc: crc32fast::Hasher::new(),
            done: false,
        })
    }

    /// A span of the attached spill file without its index (sidecar replay; indexed by reading
    /// when spliced).
    pub fn spill_span(start: u64, len: u64, crc: u32) -> SpillSpan {
        SpillSpan {
            start,
            len,
            crc,
            lf: Vec::new(),
        }
    }

    /// Keep the spill file on disk when the map goes (a sidecar refers to it), or not.
    pub fn keep_spill(&mut self, keep: bool) {
        self.spill_keep = keep;
        if let Some(s) = &self.spill {
            s.keep.store(keep, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Replaces logical `[at, at + remove)` with spill bytes `span` (written by an appender):
    /// one undo step, like [`Self::splice_text`] with `Group::New`.
    pub fn splice_spill(
        &mut self,
        at: u64,
        remove: u64,
        span: &SpillSpan,
    ) -> Result<TextChange, EditError> {
        let len = self.len();
        if at > len || remove > len - at {
            return Err(EditError::OutOfRange { at, remove, len });
        }
        let file_len = self.spill.as_ref().map_or(0, |s| s.len());
        if span.len > 0 && span.start.saturating_add(span.len) > file_len {
            return Err(EditError::OutOfRange {
                at: span.start,
                remove: span.len,
                len: file_len,
            });
        }
        self.spill_end = self.spill_end.max(span.start + span.len);
        let known = (span.start, span.len, span.crc);
        if span.len > 0 && !self.spill_spans.contains(&known) {
            self.spill_spans.push(known);
        }
        let aligned = span.start.is_multiple_of(SPILL_BLOCK);
        if let Some(s) = &self.spill {
            if aligned && !span.lf.is_empty() {
                if let Ok(mut ix) = s.lf.write() {
                    ix.set(span.start / SPILL_BLOCK, &span.lf);
                }
            } else if span.len > 0 {
                // Not from an appender here (a replayed span): index it by reading.
                let _ = s.index_span(span.start, span.len);
            }
        }
        let insert = if span.len == 0 {
            Vec::new()
        } else {
            vec![Piece {
                buf: Buf::Spill,
                start: span.start,
                len: span.len,
            }]
        };
        Ok(self.splice_pieces(at, remove, insert, Group::New))
    }

    /// Bytes of one piece's `[from, to)` (offsets in its buffer; `Orig` is not here).
    pub fn buf_bytes(&self, buf: Buf, from: u64, to: u64) -> std::borrow::Cow<'_, [u8]> {
        match buf {
            Buf::Add => {
                std::borrow::Cow::Borrowed(self.add.get(from as usize..to as usize).unwrap_or(&[]))
            }
            Buf::Spill => std::borrow::Cow::Owned(
                self.spill
                    .as_ref()
                    .map_or_else(Vec::new, |s| s.read(from, to.saturating_sub(from))),
            ),
            Buf::Orig => std::borrow::Cow::Borrowed(&[]),
        }
    }

    fn splice_pieces(
        &mut self,
        at: u64,
        remove: u64,
        insert: Vec<Piece>,
        group: Group,
    ) -> TextChange {
        let inserted: u64 = insert.iter().map(|p| p.len).sum();
        if remove == 0 && insert.is_empty() {
            return TextChange {
                at,
                removed: 0,
                inserted: 0,
                version: self.version,
                seq: self.top_seq(),
                merged: false,
            };
        }
        let join = match (group, self.typing, self.undo.last()) {
            (Group::Typing(g), Some((tg, ts)), Some(top))
                if g == tg
                    && ts == top.seq
                    && self.saved != Some(top.seq)
                    && top.is_text()
                    && matches!(top.splices.as_slice(),
                        [p] if at <= p.at + p.inserted_len() && at + remove >= p.at) =>
            {
                Some(g)
            }
            _ => None,
        };
        let step = Step { at, remove, insert };
        let label = match group {
            Group::Typing(_) => "Typing",
            Group::New => "Text edit",
        };
        let seq = self.commit_batch(vec![step], &Facts::default(), Vec::new(), label.into());
        let seq = match join {
            Some(g) => self.fold_top(g),
            None => {
                if let Group::Typing(g) = group {
                    self.typing = Some((g, seq));
                }
                seq
            }
        };
        TextChange {
            at,
            removed: remove,
            inserted,
            version: self.version,
            seq,
            merged: join.is_some(),
        }
    }

    /// Fold the top undo step (one text splice) into the one below it (also one text splice,
    /// whose inserted text the top one touches); returns the surviving seq, 0 if the two cancel
    /// out.
    fn fold_top(&mut self, group: u64) -> u64 {
        let (Some(n), Some(mut p)) = (self.pop_undo(), self.pop_undo()) else {
            return self.top_seq();
        };
        let (Some(ns), Some(ps)) = (n.splices.first(), p.splices.first()) else {
            self.push_undo(p);
            self.push_undo(n);
            return self.top_seq();
        };
        // In the state between the two: `ns` replaced [a, a + r), `ps` had inserted [pp, pp + pi).
        let (a, r) = (ns.at, ns.removed_len());
        let (pp, pi) = (ps.at, ps.inserted_len());
        let start = a.min(pp);
        let end_mid = (a + r).max(pp + pi);
        let mut removed = cut(&ns.removed, 0, pp.saturating_sub(a));
        removed.extend(ps.removed.iter().copied());
        removed.extend(cut(&ns.removed, (pp + pi).saturating_sub(a), r));
        let end_now = end_mid + ns.inserted_len() - r;
        let inserted = self.pieces.slice(start, end_now);
        p.splices = vec![Splice {
            at: start,
            removed: merged(removed),
            inserted,
        }];
        p.reanchored.extend(n.reanchored);
        p.committed_reanchored.extend(n.committed_reanchored);
        // Undo re-inserts in list order: the later step's checkpoints first.
        let mut xr = n.extras_removed;
        xr.append(&mut p.extras_removed);
        p.extras_removed = xr;
        let mut cxr = n.committed_extras_removed;
        cxr.append(&mut p.committed_extras_removed);
        p.committed_extras_removed = cxr;
        p.deltas.extend(n.deltas);
        p.extras.extend(n.extras);
        p.overlays.extend(n.overlays);
        let no_effect = p
            .splices
            .iter()
            .all(|s| s.removed.is_empty() && s.inserted.is_empty())
            && p.reanchored.is_empty()
            && p.committed_reanchored.is_empty()
            && p.extras_removed.is_empty()
            && p.committed_extras_removed.is_empty()
            && p.deltas.is_empty()
            && p.extras.is_empty()
            && p.overlays.is_empty();
        if no_effect {
            // Typed and erased again: the step does nothing, drop it.
            return 0;
        }
        let seq = p.seq;
        self.push_undo(p);
        self.typing = Some((group, seq));
        seq
    }

    /// Whether the logical document differs from the file on disk (as of the last
    /// [`Self::mark_saved`], or the opening).
    pub fn is_dirty(&self) -> bool {
        self.saved != Some(self.top_seq()) || self.baseline != self.saved_baseline
    }

    /// The file on disk now holds the logical document (after a successful save).
    pub fn mark_saved(&mut self) {
        self.saved = Some(self.top_seq());
        self.saved_baseline = self.baseline;
        self.typing = None;
    }

    /// Whether the Skeleton still describes the document, or from where it does not.
    pub fn structure(&self) -> Structure {
        let from = self
            .stale
            .last()
            .copied()
            .unwrap_or(u64::MAX)
            .min(self.base_stale);
        if from == u64::MAX {
            Structure::Clean
        } else {
            Structure::Stale { from }
        }
    }

    /// Add overlay containers to the latest transaction (promotion after the splice).
    pub fn attach_overlays(&mut self, overlays: Vec<OverlayContainer>) {
        if overlays.is_empty() {
            return;
        }
        if let Some(t) = self.undo.last_mut() {
            t.overlays.extend(overlays.iter().cloned());
            self.patch.overlays.extend(overlays);
            self.patch.resolve(&self.pieces);
            self.version += 1;
        }
    }

    /// Apply a stored transaction (redo, sidecar replay). `Err`: it does not fit (nothing is
    /// changed then).
    pub fn apply_forward(&mut self, txn: &Txn) -> Result<(), String> {
        self.apply_forward_as(txn, false)
    }

    /// [`Self::apply_forward`]; `redo`: the step comes off this map's own redo stack, so the
    /// bytes it removes are the ones it recorded even where they are held by other pieces (a
    /// step from before a save, redone from the undo stash, put its bytes back as copies:
    /// the steps after it find those copies, not the saved file's pieces).
    fn apply_forward_as(&mut self, txn: &Txn, redo: bool) -> Result<(), String> {
        let len = self.len();
        if txn.splices.is_empty()
            || !txn.well_ordered()
            || txn.splices.iter().any(|s| s.at + s.removed_len() > len)
        {
            return Err(format!(
                "transaction {} falls outside the document",
                txn.seq
            ));
        }
        let before = self.pieces.clone();
        let removed = self.pieces.splice_many(&txn.forward());
        let by_len = || {
            removed
                .iter()
                .map(|v| v.iter().map(|p| p.len).sum::<u64>())
                .eq(txn.splices.iter().rev().map(Splice::removed_len))
        };
        let same = if redo {
            by_len()
        } else if txn.seq <= self.rebased_upto {
            // Made before a save: the same bytes, now in the saved file.
            by_len()
        } else {
            removed
                .iter()
                .eq(txn.splices.iter().rev().map(|s| &s.removed))
        };
        if !same {
            self.pieces = before;
            return Err(format!(
                "the removed pieces of transaction {} differ",
                txn.seq
            ));
        }
        for (v, list) in [
            (&mut self.patch.deltas, &txn.reanchored),
            (&mut self.patch.committed_deltas, &txn.committed_reanchored),
        ] {
            for (i, _, new) in list {
                match v.get_mut(*i as usize) {
                    Some(d) => *d = *new,
                    None => return Err("invalid delta index".into()),
                }
            }
        }
        for (v, list) in [
            (&mut self.patch.extras, &txn.extras_removed),
            (
                &mut self.patch.committed_extras,
                &txn.committed_extras_removed,
            ),
        ] {
            for (i, _) in list.iter().rev() {
                if (*i as usize) < v.len() {
                    v.remove(*i as usize);
                } else {
                    return Err("invalid checkpoint index".into());
                }
            }
        }
        self.patch.deltas.extend_from_slice(&txn.deltas);
        self.patch.extras.extend_from_slice(&txn.extras);
        self.patch.overlays.extend(txn.overlays.iter().cloned());
        self.patch.resolve(&self.pieces);
        self.next_seq = self.next_seq.max(txn.seq + 1);
        self.version += 1;
        Ok(())
    }

    /// Undo; returns the undone transaction (an `Undo` record goes to the sidecar).
    pub fn undo(&mut self) -> Option<&Txn> {
        let mut t = self.pop_undo()?;
        if self.load_stashed(&mut t).is_err() {
            // The old bytes cannot be read back: the step stays where it was.
            self.push_undo(t);
            return None;
        }
        if t.seq <= self.rebased_upto {
            // Back past the save: the document now differs from the saved file here.
            self.base_stale = self.base_stale.min(t.first_at());
        }
        let n = |v: usize, k: usize| v.saturating_sub(k);
        self.patch
            .overlays
            .truncate(n(self.patch.overlays.len(), t.overlays.len()));
        self.patch
            .extras
            .truncate(n(self.patch.extras.len(), t.extras.len()));
        for (v, list) in [
            (&mut self.patch.extras, &t.extras_removed),
            (
                &mut self.patch.committed_extras,
                &t.committed_extras_removed,
            ),
        ] {
            for (i, e) in list {
                let i = (*i as usize).min(v.len());
                v.insert(i, *e);
            }
        }
        self.patch
            .deltas
            .truncate(n(self.patch.deltas.len(), t.deltas.len()));
        for (v, list) in [
            (&mut self.patch.deltas, &t.reanchored),
            (&mut self.patch.committed_deltas, &t.committed_reanchored),
        ] {
            for (i, old, _) in list.iter().rev() {
                if let Some(d) = v.get_mut(*i as usize) {
                    *d = *old;
                }
            }
        }
        self.pieces.splice_many(&t.backward());
        self.patch.resolve(&self.pieces);
        self.version += 1;
        self.redo.push(t);
        self.redo.last()
    }

    /// Redo; returns the re-applied transaction.
    pub fn redo(&mut self) -> Option<&Txn> {
        let mut t = self.redo.pop()?;
        if self.load_stashed(&mut t).is_err() {
            self.redo.push(t);
            return None;
        }
        if self.apply_forward_as(&t, true).is_err() {
            // The step stays redoable (it was dropped before).
            self.redo.push(t);
            return None;
        }
        self.typing = None;
        self.push_undo(t);
        self.undo.last()
    }

    /// Sidecar replay: push a stored transaction onto the undo stack.
    pub fn replay(&mut self, txn: Txn) -> Result<(), String> {
        self.apply_forward(&txn)?;
        self.redo.clear();
        self.typing = None;
        self.push_undo(txn);
        Ok(())
    }

    /// Drop the redo stack (after rolling back a failed commit).
    pub fn forget_redo(&mut self) {
        self.redo.clear();
    }

    /// Drop all edits (discarding the sidecar).
    pub fn reset(&mut self) {
        *self = Self::new(self.pieces.base_len());
    }

    /// The old-file ranges `(start, len)` the undo / redo history refers to, sorted and merged:
    /// a save keeps these in an undo stash before it overwrites them
    /// (`SaveInput::preserve`).
    pub fn preserve_ranges(&self) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = self
            .undo
            .iter()
            .chain(&self.redo)
            .flat_map(|t| &t.splices)
            .flat_map(|s| s.removed.iter().chain(&s.inserted))
            .filter(|p| p.buf == Buf::Orig && p.len > 0)
            .map(|p| (p.start, p.end()))
            .collect();
        v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (a, b) in v {
            match out.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        out.into_iter().map(|(a, b)| (a, b - a)).collect()
    }

    /// After a successful save: the file now holds the logical document (`new_len` bytes), so
    /// the table becomes its identity and the history moves onto the stash the save wrote
    /// (the map takes the file over and deletes it when the history no longer needs it). Every
    /// history step becomes a text step (the structure is indexed again from the new file).
    /// Marks the state saved.
    pub fn rebase_after_save(&mut self, new_len: u64, stash: Option<SavedStash>) -> Rebased {
        let mut ranges = Vec::new();
        let mut file = None;
        if let Some(SavedStash { path, ranges: r }) = stash {
            ranges = r;
            ranges.sort_unstable();
            match std::fs::File::open(&path) {
                Ok(f) => file = Some(StashFile { path, file: f }),
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                    ranges.clear();
                }
            }
        }
        let idx = self.stashes.len() as u64;
        // An old-file piece → its place in the stash (split where the ranges split).
        let translate = |p: &Piece| -> Option<Vec<Piece>> {
            if p.buf != Buf::Orig {
                return Some(vec![*p]);
            }
            let i = ranges.partition_point(|r| r.0 + r.1 <= p.start);
            let &(old, len, at) = ranges.get(i)?;
            (old <= p.start && p.end() <= old + len && file.is_some()).then(|| {
                vec![Piece {
                    buf: Buf::Add,
                    start: STASH_BIT | (idx << STASH_SHIFT) | (at + (p.start - old)),
                    len: p.len,
                }]
            })
        };
        let mut kept = true;
        let mut undo = std::mem::take(&mut self.undo);
        let mut redo = std::mem::take(&mut self.redo);
        'all: for t in undo.iter_mut().chain(redo.iter_mut()) {
            for s in &mut t.splices {
                for v in [&mut s.removed, &mut s.inserted] {
                    let mut out = Vec::with_capacity(v.len());
                    for p in v.iter() {
                        match translate(p) {
                            Some(x) => out.extend(x),
                            None => {
                                kept = false;
                                break 'all;
                            }
                        }
                    }
                    *v = out;
                }
            }
            // A text step from now on: the patch is rebuilt from the new file's index.
            t.reanchored.clear();
            t.extras_removed.clear();
            t.committed_reanchored.clear();
            t.committed_extras_removed.clear();
            t.deltas.clear();
            t.extras.clear();
            t.overlays.clear();
            t.rows.clear();
        }
        self.pieces = PieceTable::identity(new_len);
        self.patch = StructPatch::default();
        self.baseline = 0;
        self.stale.clear();
        self.typing = None;
        self.base_stale = u64::MAX;
        self.version += 1;
        if kept {
            if let Some(f) = file {
                self.stashes.push(Arc::new(f));
            }
            self.rebased_upto = self.next_seq.saturating_sub(1);
            // The steps in effect are the saved file now: nothing stale below them.
            self.stale = vec![u64::MAX; undo.len()];
            self.undo = undo;
            self.redo = redo;
        } else {
            // `file` drops here and deletes the stash; older stashes go with the history.
            self.stashes.clear();
        }
        self.saved = Some(self.undo.last().map_or(0, |t| t.seq));
        self.saved_baseline = 0;
        if kept {
            Rebased::Kept
        } else {
            Rebased::Dropped
        }
    }

    /// Reads a transaction's stash pieces into the add buffer (before it is applied again).
    fn load_stashed(&mut self, t: &mut Txn) -> std::io::Result<()> {
        for s in &mut t.splices {
            for v in [&mut s.removed, &mut s.inserted] {
                for p in v.iter_mut() {
                    let Some((i, off)) = stash_ref(p) else {
                        continue;
                    };
                    let f = self.stashes.get(i).cloned().ok_or_else(|| {
                        std::io::Error::other("the undo stash of this step is gone")
                    })?;
                    let bytes = f.read(off, p.len)?;
                    *p = self.push_add(&bytes);
                }
            }
        }
        Ok(())
    }

    /// Snapshot to write to the sidecar (the pending state that remained after a commit).
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            base_len: self.pieces.base_len(),
            pieces: self.pieces.pieces().to_vec(),
            deltas: self.patch.deltas.clone(),
            extras: self.patch.extras.clone(),
            overlays: self.patch.overlays.clone(),
            baseline: self.pending() as u64,
        }
    }

    /// Load a snapshot (sidecar replay); the add buffer is already in place.
    pub fn load_snapshot(&mut self, s: &Snapshot) -> Result<(), String> {
        let add_len = self.add.len() as u64;
        for p in &s.pieces {
            let ok = match p.buf {
                Buf::Orig => p.end() <= s.base_len,
                Buf::Add => p.end() <= add_len,
                Buf::Spill => self.spill.as_ref().is_some_and(|f| p.end() <= f.len()),
            };
            if !ok {
                return Err("the snapshot pieces are out of bounds".into());
            }
        }
        self.pieces = PieceTable::from_pieces(s.base_len, &s.pieces);
        let mut patch = StructPatch::default();
        patch.deltas = s.deltas.clone();
        patch.extras = s.extras.clone();
        patch.overlays = s.overlays.clone();
        self.patch = patch;
        self.patch.resolve(&self.pieces);
        self.undo.clear();
        self.stale.clear();
        self.typing = None;
        self.redo.clear();
        self.baseline = usize::try_from(s.baseline).unwrap_or(0);
        self.version += 1;
        Ok(())
    }

    /// E2: fold back the sections written in place. The written bytes become original (Orig)
    /// pieces (padding included, so the logical view matches the disk byte for byte), their facts
    /// move into the `committed_*` / `frozen` vectors, the base of the pending facts absorbs the
    /// just-committed deltas, and the overwritten old content becomes `stale`. History is cleared
    /// (written steps cannot be undone individually). `spans`: ALL sections (for sorting the
    /// facts), `written`: the written ones; `new_base_len`: the new file length.
    pub fn materialize(&mut self, spans: &[SpanRange], written: &[Written], new_base_len: u64) {
        let pieces = &self.pieces;
        let pos = |a: Anchor| match a {
            Anchor::Orig(o) => pieces
                .logical(a)
                .unwrap_or_else(|| pieces.logical_floor_orig(o)),
            a => pieces.logical(a).unwrap_or(pieces.len()),
        };
        // 1) Which section does a position belong to? (Strict containment first, then the
        //    whitespace / comma after the section.) No match: neutral → committed.
        let owner = |p: u64| -> bool {
            let s = spans
                .iter()
                .find(|s| s.ls <= p && p <= s.le)
                .or_else(|| spans.iter().find(|s| s.le < p && p <= s.ext_end));
            s.is_some_and(|s| !s.written)
        };
        let pending_ranges: Vec<(u64, u64)> = spans
            .iter()
            .filter(|s| !s.written)
            .map(|s| (s.ls, s.le))
            .collect();
        // Overlay: pending if it contains a pending section or a pending fact refers to it.
        let mut ov_pending: Vec<bool> = self
            .patch
            .overlays
            .iter()
            .map(|o| {
                let (s, e) = (pos(o.start), pos(o.last));
                pending_ranges.iter().any(|&(a, b)| a <= e && s <= b)
            })
            .collect();
        let d_pending: Vec<bool> = self.patch.deltas.iter().map(|d| owner(pos(d.at))).collect();
        let e_pending: Vec<bool> = self.patch.extras.iter().map(|e| owner(pos(e.at))).collect();
        for (c, p) in self
            .patch
            .deltas
            .iter()
            .map(|d| d.container)
            .zip(d_pending.iter())
            .chain(
                self.patch
                    .extras
                    .iter()
                    .map(|e| e.container)
                    .zip(e_pending.iter()),
            )
        {
            if *p
                && let ContainerId::Overlay(k) = c
                && let Some(f) = ov_pending.get_mut(k as usize)
            {
                *f = true;
            }
        }
        // 2) Normalize: the base of pending extras / overlays absorbs the just-committed deltas.
        let mut newly: HashMap<ContainerId, Vec<(u64, bool, i64)>> = HashMap::new();
        for (d, p) in self.patch.deltas.iter().zip(d_pending.iter()) {
            if !p {
                newly
                    .entry(d.container)
                    .or_default()
                    .push((pos(d.at), d.inclusive, d.delta));
            }
        }
        let newly: HashMap<ContainerId, Deltas> = newly
            .into_iter()
            .map(|(k, v)| (k, Deltas::build(v)))
            .collect();
        let dn = |id: ContainerId, p: u64| newly.get(&id).map_or(0, |d| d.d(p));
        // Previously committed deltas must be subtracted from the base of a fact moving from
        // pending to committed (`base + D_pending` → `base' + D_total`).
        let mut old: HashMap<ContainerId, Vec<(u64, bool, i64)>> = HashMap::new();
        for d in &self.patch.committed_deltas {
            old.entry(d.container)
                .or_default()
                .push((pos(d.at), d.inclusive, d.delta));
        }
        let old: HashMap<ContainerId, Deltas> = old
            .into_iter()
            .map(|(k, v)| (k, Deltas::build(v)))
            .collect();
        let dc = |id: ContainerId, p: u64| old.get(&id).map_or(0, |d| d.d(p));
        let mut extras_pend = Vec::new();
        let mut extras_comm = Vec::new();
        for (e, p) in self.patch.extras.iter().zip(e_pending.iter()) {
            let mut e = *e;
            if *p {
                e.base_ordinal += dn(e.container, pos(e.at));
                extras_pend.push(e);
            } else {
                e.base_ordinal -= dc(e.container, pos(e.at));
                extras_comm.push(e);
            }
        }
        // Renumber overlays: pending ones in order, the rest appended to `frozen`.
        // Dead overlays (start removed; an edit replaced their container) are dropped together with
        // the facts pointing at them (history is cleared anyway).
        // Dead (removed) overlay checkpoints are dropped: otherwise the anchor rewrite below would
        // "revive" them at the start of the overwritten region, with a stale ordinal.
        for o in self
            .patch
            .overlays
            .iter_mut()
            .chain(self.patch.frozen.iter_mut())
        {
            o.checkpoints.retain(|(a, _)| pieces.logical(*a).is_some());
        }
        let mut remap: HashMap<u32, Option<ContainerId>> = HashMap::new();
        let mut ov_frozen: Vec<OverlayContainer> = std::mem::take(&mut self.patch.frozen)
            .into_iter()
            .filter(|o| pieces.logical(o.start).is_some())
            .collect();
        let prev_frozen = ov_frozen.len();
        let mut ov_pend = Vec::new();
        for (k, (mut o, p)) in std::mem::take(&mut self.patch.overlays)
            .into_iter()
            .zip(ov_pending.iter())
            .enumerate()
        {
            let k = u32::try_from(k).unwrap_or(u32::MAX);
            let id = ContainerId::Overlay(k);
            if pieces.logical(o.start).is_none() {
                remap.insert(k, None);
            } else if *p {
                o.child_count = u64::try_from(
                    i64::try_from(o.child_count).unwrap_or(i64::MAX)
                        + newly.get(&id).map_or(0, |d| d.total),
                )
                .unwrap_or(0);
                for (a, ord) in &mut o.checkpoints {
                    *ord = u64::try_from(i64::try_from(*ord).unwrap_or(i64::MAX) + dn(id, pos(*a)))
                        .unwrap_or(0);
                }
                remap.insert(
                    k,
                    Some(ContainerId::Overlay(
                        u32::try_from(ov_pend.len()).unwrap_or(0),
                    )),
                );
                ov_pend.push(o);
            } else {
                // Frozen: from now on `D_total` applies to it (see the base adjustment above).
                o.child_count = u64::try_from(
                    i64::try_from(o.child_count).unwrap_or(i64::MAX)
                        - old.get(&id).map_or(0, |d| d.total),
                )
                .unwrap_or(0);
                for (a, ord) in &mut o.checkpoints {
                    *ord = u64::try_from(i64::try_from(*ord).unwrap_or(i64::MAX) - dc(id, pos(*a)))
                        .unwrap_or(0);
                }
                remap.insert(
                    k,
                    Some(ContainerId::Frozen(
                        u32::try_from(ov_frozen.len()).unwrap_or(0),
                    )),
                );
                ov_frozen.push(o);
            }
        }
        let rekey = |c: ContainerId| -> Option<ContainerId> {
            match c {
                ContainerId::Overlay(k) => remap.get(&k).copied().unwrap_or(Some(c)),
                c => Some(c),
            }
        };
        // Overlay-keyed facts left over from earlier commits get the new numbering too.
        let old_cd: Vec<ChildDelta> = std::mem::take(&mut self.patch.committed_deltas)
            .into_iter()
            .filter_map(|d| {
                Some(ChildDelta {
                    container: rekey(d.container)?,
                    ..d
                })
            })
            .collect();
        self.patch.committed_deltas = old_cd;
        let old_ce: Vec<ExtraCheckpoint> = std::mem::take(&mut self.patch.committed_extras)
            .into_iter()
            .filter_map(|e| {
                Some(ExtraCheckpoint {
                    container: rekey(e.container)?,
                    ..e
                })
            })
            .collect();
        self.patch.committed_extras = old_ce;
        let mut deltas_pend = Vec::new();
        for (d, p) in std::mem::take(&mut self.patch.deltas)
            .into_iter()
            .zip(d_pending)
        {
            let Some(container) = rekey(d.container) else {
                continue;
            };
            let d = ChildDelta { container, ..d };
            if p {
                deltas_pend.push(d);
            } else {
                self.patch.committed_deltas.push(d);
            }
        }
        let extras_pend: Vec<ExtraCheckpoint> = extras_pend
            .into_iter()
            .filter_map(|e| {
                Some(ExtraCheckpoint {
                    container: rekey(e.container)?,
                    ..e
                })
            })
            .collect();
        for e in extras_comm {
            if let Some(container) = rekey(e.container) {
                self.patch
                    .committed_extras
                    .push(ExtraCheckpoint { container, ..e });
            }
        }
        self.patch.deltas = deltas_pend;
        self.patch.extras = extras_pend;
        self.patch.overlays = ov_pend;
        self.patch.frozen = ov_frozen;
        // Base containers starting inside the overwritten (old) content are dead: drop their facts
        // so they don't mix with the key (`Base(o)`) of a just-frozen overlay starting at the same
        // spot.
        let dead = |c: ContainerId| match c {
            ContainerId::Base(o) => written.iter().any(|w| o >= w.a && o < w.b),
            _ => false,
        };
        let p = &mut self.patch;
        p.deltas.retain(|d| !dead(d.container));
        p.extras.retain(|e| !dead(e.container));
        p.committed_deltas.retain(|d| !dead(d.container));
        p.committed_extras.retain(|e| !dead(e.container));
        // 3) Rewrite anchors for the written sections (with the old mapping, before the splice).
        let map_anchor = |a: Anchor| -> Anchor {
            for w in written {
                match a {
                    Anchor::Add(_) => {
                        if let Some(p) = pieces.logical(a)
                            && p >= w.ls
                            && p < w.ls + w.l_len
                        {
                            return Anchor::Orig(w.a + (p - w.ls));
                        }
                    }
                    Anchor::Orig(o) if o >= w.a && o < w.b => {
                        // Removed old content (dead anchor): to the start of the region.
                        return if w.region_len > 0 {
                            Anchor::Orig(w.a)
                        } else {
                            Anchor::End
                        };
                    }
                    Anchor::Orig(o) if o >= w.b && o < w.b + w.tail_len => {
                        // Class B: the region's bytes shifted (stolen ones to the position of the
                        // next surviving byte); class A: the relocated comma / end-of-line
                        // whitespace sits right after L.
                        return match w.reloc() {
                            Some(r) => Anchor::Orig(r.fwd_floor(o)),
                            None => Anchor::Orig(w.a + w.l_len),
                        };
                    }
                    _ => {}
                }
            }
            a
        };
        let p = &mut self.patch;
        for d in p.deltas.iter_mut().chain(p.committed_deltas.iter_mut()) {
            d.at = map_anchor(d.at);
        }
        // The fact key of frozen overlays is their (now original) start offset.
        for o in p.frozen.iter_mut() {
            o.start = map_anchor(o.start);
        }
        // The key of existing base containers (current physical start offset) shifts further within
        // a class B region. ONLY for old `Base` keys: facts of overlays freezing now are still
        // keyed `Frozen`, and their start is already in the new coordinates.
        let relocs: Vec<Reloc> = written.iter().filter_map(Written::reloc).collect();
        let rekey_base = |c: &mut ContainerId| {
            if let ContainerId::Base(o) = *c
                && let Some(r) = relocs.iter().find(|r| o >= r.b && o < r.r1)
            {
                *c = ContainerId::Base(r.fwd_floor(o));
            }
        };
        for d in p.deltas.iter_mut().chain(p.committed_deltas.iter_mut()) {
            rekey_base(&mut d.container);
        }
        for e in p.extras.iter_mut().chain(p.committed_extras.iter_mut()) {
            rekey_base(&mut e.container);
        }
        let keys: Vec<ContainerId> = (0..p.frozen.len())
            .map(|k| p.frozen_key(u32::try_from(k).unwrap_or(u32::MAX)))
            .collect();
        // An overlay freezing now reflects the full current state: existing facts at the same start
        // (keyed `Base(o)`) belong to an older container it shadows (an earlier frozen overlay or a
        // container of the old Skeleton); they must not count twice.
        let fresh: Vec<ContainerId> = keys.get(prev_frozen..).unwrap_or(&[]).to_vec();
        let shadowed = |c: ContainerId| matches!(c, ContainerId::Base(_)) && fresh.contains(&c);
        p.deltas.retain(|d| !shadowed(d.container));
        p.extras.retain(|e| !shadowed(e.container));
        p.committed_deltas.retain(|d| !shadowed(d.container));
        p.committed_extras.retain(|e| !shadowed(e.container));
        let refreeze = |c: &mut ContainerId| {
            if let ContainerId::Frozen(k) = *c
                && let Some(&key) = keys.get(k as usize)
            {
                *c = key;
            }
        };
        for d in p.deltas.iter_mut().chain(p.committed_deltas.iter_mut()) {
            refreeze(&mut d.container);
        }
        for e in p.extras.iter_mut().chain(p.committed_extras.iter_mut()) {
            refreeze(&mut e.container);
        }
        for e in p.extras.iter_mut().chain(p.committed_extras.iter_mut()) {
            e.at = map_anchor(e.at);
        }
        for o in p.overlays.iter_mut() {
            o.start = map_anchor(o.start);
        }
        for o in p.overlays.iter_mut().chain(p.frozen.iter_mut()) {
            o.last = map_anchor(o.last);
            for (a, _) in &mut o.checkpoints {
                *a = map_anchor(*a);
            }
        }
        // 4) Splice back to front: the written region becomes an original piece.
        let mut ws: Vec<&Written> = written.iter().collect();
        ws.sort_by_key(|w| std::cmp::Reverse(w.ls));
        for w in ws {
            let piece = Piece {
                buf: Buf::Orig,
                start: w.a,
                len: w.region_len,
            };
            let ins: &[Piece] = if w.region_len > 0 {
                std::slice::from_ref(&piece)
            } else {
                &[]
            };
            self.pieces
                .set_base_len(new_base_len.max(self.pieces.base_len()));
            self.pieces.splice(w.ls, w.l_len + w.tail_len, ins);
        }
        self.patch
            .push_epoch(written.iter().map(|w| (w.a, w.b)).collect(), relocs);
        self.pieces.set_base_len(new_base_len);
        self.baseline = spans.iter().filter(|s| !s.written).count();
        self.undo.clear();
        self.stale.clear();
        self.typing = None;
        self.redo.clear();
        // The disk now holds everything but the leftover sections.
        self.saved = Some(0);
        self.saved_baseline = 0;
        self.patch.resolve(&self.pieces);
        self.version += 1;
    }
}
