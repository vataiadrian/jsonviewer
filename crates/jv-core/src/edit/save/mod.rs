//! v0.5 save engine: Ctrl+S writes the logical document into the .json, byte for byte.
//!
//! Routes ([`plan`] picks one):
//! - **In place** — the length is unchanged and only add-buffer bytes land on the file: each
//!   chunk is written over the old bytes.
//! - **Tail rewrite** — the default when the length changes: everything from the first changed
//!   byte to the end is rewritten in place. Pieces moving left are copied front to back, pieces
//!   moving right back to front, add-buffer bytes last; this order never overwrites a source
//!   that a later step still has to read. A step whose own target overlaps its own source goes
//!   through a two-slot staging ring in the journal first.
//! - **Clone rewrite** — the file system clones blocks (ReFS / Dev Drive, XFS, Btrfs): a clone
//!   of the file is edited the same way and then takes the original's place. Atomic, and it
//!   writes only the bytes that move.
//! - **Full copy** — the logical document is streamed into a new file that then takes the
//!   original's place (`ReplaceFileW` / `rename`): when the change is near the start of a big
//!   file (rewriting the tail would cost more than a copy), when the pieces do not keep the
//!   file's order, or when the user prefers atomic saves.
//!
//! **Crash safety.** The in-place routes keep a journal (`<file>.jvjournal`): the plan, the
//! add-buffer bytes, the staging ring and an append-only log. Nothing touches the .json until
//! the journal is durable and its BEGIN record is synced; each step's START record (and its
//! staged copy) is synced before the step writes, and the .json is synced before the next
//! START. After a crash [`recover`] (run before the file is opened) redoes the last started
//! step and finishes the rest: roll forward, so the file ends up as the saved document. Before
//! BEGIN the file is untouched and the journal is discarded. The copy routes leave the original
//! alone until the replacement is complete and synced (READY record); a crash before that
//! deletes the scratch file, after it finishes the replacement.
//!
//! **Spill.** Pieces in the spill file (`<file>.jvspill`, big generated text such as Format
//! Document) are written like add-buffer bytes, but the journal only references them: the
//! spill is synced and the CRC of the bytes the save reads from it goes into the journal head
//! before BEGIN. Recovery checks that CRC before it continues and refuses
//! ([`SaveError::Spill`]) if the spill is gone or different. The engine never deletes the spill;
//! whoever owns it keeps it until the save has finished.
//!
//! **Undo after save.** Before the file changes, the old-file ranges the undo history still
//! needs ([`SaveInput::preserve`]) are copied into a temporary stash file, up to
//! [`UNDO_LIMIT`]; above that [`SavePlan::undo_dropped`] warns that the history before the save
//! is lost.

pub mod disk;
mod journal;

#[cfg(test)]
mod tests;

use super::pieces::{Buf, Piece};
pub use disk::BaseId;
use disk::{Disk, Mode, Real};
use journal::{Head, Journal, Rec};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Largest step (and staging slot).
pub const CHUNK: u64 = 64 * 1024 * 1024;
/// Largest undo stash; above it the history before the save is dropped.
pub const UNDO_LIMIT: u64 = 1 << 30;
/// Free space left over on top of what a route needs.
const MARGIN: u64 = 16 * 1024 * 1024;

/// What to save: the logical document as pieces over the file at `path` (`base_len` bytes
/// long) and the add buffer — [`super::EditedSource::snapshot`]`(0, len)`.
#[derive(Clone, Debug)]
pub struct SaveInput {
    pub path: PathBuf,
    pub base_len: u64,
    pub pieces: Vec<Piece>,
    pub add: Arc<[u8]>,
    /// Old-file ranges `(start, len)` the undo history refers to (kept in the undo stash).
    pub preserve: Vec<(u64, u64)>,
    /// The spill file that [`Buf::Spill`] pieces point into. The in-place routes need it at
    /// [`spill_path`]`(path)` (recovery finds it there); elsewhere only the copy routes can use it.
    pub spill: Option<PathBuf>,
    /// The file as the document read it (taken when it was opened or last saved): a save
    /// refuses a file whose id, length or modification time differ. `None`: the length only.
    pub base_id: Option<BaseId>,
}

impl SaveInput {
    pub fn new_len(&self) -> u64 {
        self.pieces.iter().map(|p| p.len).sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveRoute {
    /// Same length, only add-buffer bytes land on the file.
    InPlace,
    /// Rewrite in place from the first changed byte, journaled.
    TailRewrite { from: u64 },
    /// Clone the file, edit the clone from `from`, replace the original.
    CloneRewrite { from: u64 },
    /// Stream the document into a new file, replace the original.
    FullCopy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavePlan {
    pub route: SaveRoute,
    /// Bytes written in total (file, journal, staging, scratch).
    pub bytes_written: u64,
    /// Extra disk space needed while saving (journal, scratch file, growth).
    pub extra_space: u64,
    /// Size of the undo stash.
    pub undo_bytes: u64,
    /// The undo stash would exceed [`UNDO_LIMIT`]: the history before this save is dropped
    /// (ask the user first).
    pub undo_dropped: bool,
    pub new_len: u64,
    chunk: u64,
    cluster: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    /// Cancelling is still possible (the original file has not been touched yet).
    pub cancellable: bool,
}

/// One preserved range: old-file `[old, old + len)` is at `at` in the stash file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StashRange {
    pub old: u64,
    pub len: u64,
    pub at: u64,
}

/// The undo stash: a temporary file the caller owns (delete it when the history goes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoStash {
    pub path: PathBuf,
    pub ranges: Vec<StashRange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveOutcome {
    pub new_len: u64,
    pub route: SaveRoute,
    pub undo_stash: Option<UndoStash>,
    /// The stash could not be written (the save itself succeeded; the history is gone).
    pub undo_error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("the save was cancelled")]
    Cancelled,
    #[error("not enough free space: {need} bytes needed, {free} free")]
    NoSpace { need: u64, free: u64 },
    #[error("{err}")]
    Io {
        err: io::Error,
        /// The .json still holds its old content (otherwise the journal finishes the save on
        /// the next open).
        original_intact: bool,
    },
    #[error("the file changed since it was opened (expected {expected} bytes, found {found})")]
    Changed { expected: u64, found: u64 },
    #[error("the file was changed or replaced by another program since it was opened")]
    Replaced,
    #[error("the save journal {0} does not match the file — it was left in place")]
    Mismatch(PathBuf),
    #[error(
        "the interrupted save cannot be finished: its spill file {0} is missing or changed — \
         the save journal was left in place"
    )]
    Spill(PathBuf),
}

impl SaveError {
    fn io(err: io::Error, original_intact: bool) -> Self {
        Self::Io {
            err,
            original_intact,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovered {
    /// No interrupted save.
    Nothing,
    /// An interrupted save was finished: the file holds the saved document.
    RolledForward,
    /// An interrupted save had not touched the file yet: it was dropped, the file is unchanged.
    Discarded,
}

fn suffixed(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(ext);
    PathBuf::from(s)
}

/// The journal of an in-place save (and the marker of a copy save).
pub fn journal_path(path: &Path) -> PathBuf {
    suffixed(path, ".jvjournal")
}

/// The spill file of the document at `path` (generated text the pieces may point into).
pub fn spill_path(path: &Path) -> PathBuf {
    suffixed(path, ".jvspill")
}

/// The replacement file of a copy save.
pub fn scratch_path(path: &Path) -> PathBuf {
    suffixed(path, ".jvsave")
}

// ---------------------------------------------------------------------------------------------
// Layout: what has to move where.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Src {
    /// Old-file offset.
    File(u64),
    /// Add-buffer offset (in the journal: offset in its add area).
    Add(u64),
    /// Spill-file offset.
    Spill(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Op {
    dst: u64,
    len: u64,
    src: Src,
}

impl Op {
    fn sub(self, skip: u64, len: u64) -> Op {
        Op {
            dst: self.dst + skip,
            len,
            src: match self.src {
                Src::File(o) => Src::File(o + skip),
                Src::Add(o) => Src::Add(o + skip),
                Src::Spill(o) => Src::Spill(o + skip),
            },
        }
    }
}

/// A batch of ops: all sources are read, then all targets written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Step {
    first: usize,
    n: usize,
    len: u64,
    /// A target overlaps a source of the same step: staged in the journal first.
    stage: bool,
}

struct Layout {
    /// Pieces that land somewhere else than where they are (logical order).
    ops: Vec<Op>,
    /// Old-file pieces keep the file's order without overlapping (needed in place).
    monotone: bool,
    /// First changed offset.
    from: u64,
    old_len: u64,
    new_len: u64,
}

fn layout(input: &SaveInput) -> Layout {
    let mut ops = Vec::new();
    let mut l = 0u64;
    let mut monotone = true;
    let mut last_end = 0u64;
    for p in input.pieces.iter().filter(|p| p.len > 0) {
        match p.buf {
            Buf::Orig => {
                if p.start < last_end {
                    monotone = false;
                }
                last_end = p.end();
                if p.start != l {
                    ops.push(Op {
                        dst: l,
                        len: p.len,
                        src: Src::File(p.start),
                    });
                }
            }
            Buf::Add => ops.push(Op {
                dst: l,
                len: p.len,
                src: Src::Add(p.start),
            }),
            Buf::Spill => ops.push(Op {
                dst: l,
                len: p.len,
                src: Src::Spill(p.start),
            }),
        }
        l += p.len;
    }
    let old_len = input.base_len;
    let new_len = l;
    let from = ops
        .first()
        .map(|o| o.dst)
        .unwrap_or_else(|| old_len.min(new_len));
    Layout {
        ops,
        monotone,
        from,
        old_len,
        new_len,
    }
}

/// The in-place order: left movers front to back, right movers back to front, add bytes last;
/// split to `chunk` and batched into steps of at most `chunk` bytes.
fn sequence(lay: &Layout, chunk: u64) -> (Vec<Op>, Vec<Step>) {
    let chunk = chunk.max(1);
    let mut seq = Vec::new();
    let split_fwd = |o: Op, out: &mut Vec<Op>| {
        let mut s = 0;
        while s < o.len {
            let n = chunk.min(o.len - s);
            out.push(o.sub(s, n));
            s += n;
        }
    };
    for o in &lay.ops {
        if let Src::File(src) = o.src
            && src > o.dst
        {
            split_fwd(*o, &mut seq);
        }
    }
    for o in lay.ops.iter().rev() {
        if let Src::File(src) = o.src
            && src < o.dst
        {
            let mut e = o.len;
            while e > 0 {
                let s = e.saturating_sub(chunk);
                seq.push(o.sub(s, e - s));
                e = s;
            }
        }
    }
    for o in &lay.ops {
        if matches!(o.src, Src::Add(_) | Src::Spill(_)) {
            split_fwd(*o, &mut seq);
        }
    }
    let mut steps: Vec<Step> = Vec::new();
    for (i, o) in seq.iter().enumerate() {
        match steps.last_mut() {
            Some(s) if s.len + o.len <= chunk => {
                s.n += 1;
                s.len += o.len;
            }
            _ => steps.push(Step {
                first: i,
                n: 1,
                len: o.len,
                stage: false,
            }),
        }
    }
    for s in &mut steps {
        s.stage = self_overlap(seq.get(s.first..s.first + s.n).unwrap_or(&[]));
    }
    (seq, steps)
}

/// Whether a target of `ops` overlaps an old-file source of `ops`.
fn self_overlap(ops: &[Op]) -> bool {
    let mut srcs: Vec<(u64, u64)> = ops
        .iter()
        .filter_map(|o| match o.src {
            Src::File(s) => Some((s, s + o.len)),
            Src::Add(_) | Src::Spill(_) => None,
        })
        .collect();
    if srcs.is_empty() {
        return false;
    }
    srcs.sort_unstable();
    let mut max_end = Vec::with_capacity(srcs.len());
    let mut m = 0;
    for &(_, e) in &srcs {
        m = m.max(e);
        max_end.push(m);
    }
    ops.iter().any(|o| {
        let (a, b) = (o.dst, o.dst + o.len);
        let k = srcs.partition_point(|&(s, _)| s < b);
        k > 0 && max_end.get(k - 1).is_some_and(|&e| e > a)
    })
}

fn merged_ranges(r: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = r
        .iter()
        .filter(|r| r.1 > 0)
        .map(|&(s, l)| (s, s + l))
        .collect();
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out.into_iter().map(|(s, e)| (s, e - s)).collect()
}

fn spill_bytes(ops: &[Op]) -> u64 {
    ops.iter()
        .filter(|o| matches!(o.src, Src::Spill(_)))
        .map(|o| o.len)
        .sum()
}

fn add_bytes(ops: &[Op]) -> u64 {
    ops.iter()
        .filter(|o| matches!(o.src, Src::Add(_)))
        .map(|o| o.len)
        .sum()
}

// ---------------------------------------------------------------------------------------------
// Planning.

/// Picks the route for saving `input` (queries free space and block cloning).
pub fn plan(input: &SaveInput, prefer_atomic: bool) -> Result<SavePlan, SaveError> {
    let free = super::shift::free_space(&input.path).unwrap_or(u64::MAX);
    let dir = match input.path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let cluster = super::reflink::probe(&dir);
    plan_with(input, prefer_atomic, free, cluster, CHUNK)
}

fn plan_with(
    input: &SaveInput,
    prefer_atomic: bool,
    free: u64,
    cluster: Option<u64>,
    chunk: u64,
) -> Result<SavePlan, SaveError> {
    let lay = layout(input);
    let undo_bytes = merged_ranges(&input.preserve)
        .iter()
        .map(|r| r.1)
        .sum::<u64>();
    let undo_dropped = undo_bytes > UNDO_LIMIT;
    let (n, old) = (lay.new_len, lay.old_len);
    let base = SavePlan {
        route: SaveRoute::InPlace,
        bytes_written: 0,
        extra_space: 0,
        undo_bytes,
        undo_dropped,
        new_len: n,
        chunk,
        cluster,
    };
    let moved: u64 = lay.ops.iter().map(|o| o.len).sum();
    let full_copy = SavePlan {
        route: SaveRoute::FullCopy,
        bytes_written: n,
        extra_space: n,
        ..base.clone()
    };
    let clone = cluster.map(|_| SavePlan {
        route: SaveRoute::CloneRewrite { from: lay.from },
        bytes_written: moved,
        extra_space: moved + n.saturating_sub(old),
        ..base.clone()
    });
    let fits = |p: &SavePlan| free >= p.extra_space.saturating_add(MARGIN);
    let no_space = |p: &SavePlan| SaveError::NoSpace {
        need: p.extra_space,
        free,
    };
    if lay.ops.is_empty() && n == old {
        return Ok(base);
    }
    let only_add = lay
        .ops
        .iter()
        .all(|o| matches!(o.src, Src::Add(_) | Src::Spill(_)));
    // Recovery of an in-place save finds the spill only at its standard place.
    let spill_ok = spill_bytes(&lay.ops) == 0
        || input.spill.as_deref() == Some(spill_path(&input.path).as_path());
    if prefer_atomic || !lay.monotone || !spill_ok {
        if let Some(c) = clone.filter(fits) {
            return Ok(c);
        }
        return if fits(&full_copy) {
            Ok(full_copy)
        } else {
            Err(no_space(&full_copy))
        };
    }
    let (seq, steps) = sequence(&lay, chunk);
    let staged = steps.iter().any(|s| s.stage);
    let journal = journal::size_estimate(seq.len(), steps.len(), add_bytes(&seq), staged, chunk);
    let route = if only_add && n == old {
        SaveRoute::InPlace
    } else {
        SaveRoute::TailRewrite { from: lay.from }
    };
    let tail = SavePlan {
        route,
        bytes_written: route_bytes(&lay, route, chunk),
        extra_space: journal + n.saturating_sub(old),
        ..base.clone()
    };
    if tail.route == SaveRoute::InPlace && fits(&tail) {
        return Ok(tail);
    }
    if let Some(c) = clone.filter(fits) {
        return Ok(c);
    }
    // A change near the start of a big file: rewriting the tail costs more than a copy.
    if 2 * (n - lay.from.min(n)) > n && fits(&full_copy) {
        return Ok(full_copy);
    }
    if fits(&tail) {
        return Ok(tail);
    }
    if fits(&full_copy) {
        return Ok(full_copy);
    }
    Err(no_space(&tail))
}

// ---------------------------------------------------------------------------------------------
// Execution.

/// Saves `input` along `plan` (from [`plan`]). Runs on a worker thread; the caller has
/// released its own handles and mappings of the file and reopens it afterwards.
pub fn execute(
    input: &SaveInput,
    plan: &SavePlan,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<SaveOutcome, SaveError> {
    execute_with_release(input, plan, progress, cancel, &|| {})
}

/// Like [`execute`], for a caller that keeps the document open (read-only) while the save
/// prepares: `release` is called once, on the save's thread, right before the file is first
/// opened for writing (in place) or replaced (copy routes), and returns once the caller has
/// closed its handles and mappings of the file. Until then the save only reads the file. Not
/// called when the save fails or is cancelled before that point.
pub fn execute_with_release(
    input: &SaveInput,
    plan: &SavePlan,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    release: &dyn Fn(),
) -> Result<SaveOutcome, SaveError> {
    execute_on(&Real, input, plan, progress, cancel, release)
}

/// Finishes or drops an interrupted save of `path`. Call it before the file is opened.
pub fn recover(path: &Path) -> Result<Recovered, SaveError> {
    recover_on(&Real, path)
}

/// Whether `path` has an interrupted save (its journal exists).
pub fn pending(path: &Path) -> bool {
    journal_path(path).is_file()
}

struct Ctx<'a> {
    progress: &'a dyn Fn(Progress),
    cancel: &'a AtomicBool,
    done: AtomicU64,
    total: u64,
    cancellable: AtomicBool,
    release: &'a dyn Fn(),
}

impl Ctx<'_> {
    fn tick(&self, n: u64) {
        let done = self.done.fetch_add(n, Ordering::Relaxed) + n;
        (self.progress)(Progress {
            done,
            total: self.total,
            cancellable: self.cancellable.load(Ordering::Relaxed),
        });
    }

    fn check(&self) -> Result<(), SaveError> {
        if self.cancellable.load(Ordering::Relaxed) && self.cancel.load(Ordering::Relaxed) {
            Err(SaveError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn commit(&self) {
        self.cancellable.store(false, Ordering::Relaxed);
        self.tick(0);
    }
}

/// Where add-buffer bytes come from: memory (a save) or the journal's add area (recovery).
enum AddBytes<'a, H> {
    Mem(&'a [u8]),
    Journal(&'a H, u64),
}

/// The sources besides the file: add-buffer bytes and the spill file.
struct AddSrc<'a, H> {
    add: AddBytes<'a, H>,
    spill: Option<&'a H>,
}

fn read_op<D: Disk>(
    d: &D,
    file: &D::H,
    add: &AddSrc<'_, D::H>,
    o: &Op,
    out: &mut [u8],
) -> io::Result<()> {
    match (o.src, &add.add) {
        (Src::File(s), _) => d.read_at(file, out, s),
        (Src::Spill(s), _) => match add.spill {
            Some(h) => d.read_at(h, out, s),
            None => Err(io::Error::other(
                "the document has spilled pieces but no spill file",
            )),
        },
        (Src::Add(s), AddBytes::Mem(a)) => {
            let from = usize::try_from(s).unwrap_or(usize::MAX);
            let src = a
                .get(from..from.saturating_add(out.len()))
                .ok_or_else(|| io::Error::other("the add buffer is shorter than its pieces"))?;
            out.copy_from_slice(src);
            Ok(())
        }
        (Src::Add(s), AddBytes::Journal(j, base)) => d.read_at(*j, out, base + s),
    }
}

fn read_step<D: Disk>(
    d: &D,
    file: &D::H,
    add: &AddSrc<'_, D::H>,
    ops: &[Op],
    len: u64,
) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
    let mut at = 0usize;
    for o in ops {
        let n = usize::try_from(o.len).unwrap_or(0);
        let part = buf
            .get_mut(at..at + n)
            .ok_or_else(|| io::Error::other("step length mismatch"))?;
        read_op(d, file, add, o, part)?;
        at += n;
    }
    Ok(buf)
}

fn write_step<D: Disk>(d: &D, file: &D::H, ops: &[Op], data: &[u8]) -> io::Result<()> {
    let mut at = 0usize;
    for o in ops {
        let n = usize::try_from(o.len).unwrap_or(0);
        let part = data
            .get(at..at + n)
            .ok_or_else(|| io::Error::other("step length mismatch"))?;
        d.write_at(file, part, o.dst)?;
        at += n;
    }
    Ok(())
}

fn execute_on<D: Disk>(
    d: &D,
    input: &SaveInput,
    plan: &SavePlan,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    release: &dyn Fn(),
) -> Result<SaveOutcome, SaveError> {
    let lay = layout(input);
    let ctx = Ctx {
        progress,
        cancel,
        done: AtomicU64::new(0),
        total: route_bytes(&lay, plan.route, plan.chunk)
            + match plan.route {
                // The spilled bytes are read once more for the journal's CRC.
                SaveRoute::InPlace | SaveRoute::TailRewrite { .. } => spill_bytes(&lay.ops),
                _ => 0,
            }
            + if plan.undo_dropped {
                0
            } else {
                plan.undo_bytes
            },
        cancellable: AtomicBool::new(true),
        release,
    };
    ctx.tick(0);
    {
        // The file must still be the one the pieces describe.
        let f = d
            .open(&input.path, Mode::Read)
            .map_err(|e| SaveError::io(e, true))?;
        check_base(d, &f, input, input.base_len)?;
    }
    let (undo_stash, undo_error) = if plan.undo_dropped || input.preserve.is_empty() {
        (None, None)
    } else {
        match stash(d, input, &ctx) {
            Ok(s) => (Some(s), None),
            Err(SaveError::Cancelled) => return Err(SaveError::Cancelled),
            Err(e) => (None, Some(e.to_string())),
        }
    };
    let res = match plan.route {
        SaveRoute::InPlace | SaveRoute::TailRewrite { .. } => {
            if lay.ops.is_empty() && lay.new_len == lay.old_len {
                Ok(())
            } else {
                in_place(d, input, &lay, plan.chunk, &ctx)
            }
        }
        SaveRoute::CloneRewrite { .. } => copy_save(d, input, &lay, plan.cluster, true, &ctx),
        SaveRoute::FullCopy => copy_save(d, input, &lay, None, false, &ctx),
    };
    if let Err(e) = res {
        if let Some(s) = &undo_stash {
            let _ = d.remove(&s.path);
        }
        return Err(e);
    }
    Ok(SaveOutcome {
        new_len: lay.new_len,
        route: plan.route,
        undo_stash,
        undo_error,
    })
}

/// The file behind `f` is still the one the document read: its length, and with a
/// [`SaveInput::base_id`] also its id and modification time.
fn check_base<D: Disk>(d: &D, f: &D::H, input: &SaveInput, len: u64) -> Result<(), SaveError> {
    let found = d.len(f).map_err(|e| SaveError::io(e, true))?;
    if found != len {
        return Err(SaveError::Changed {
            expected: len,
            found,
        });
    }
    if let Some(want) = input.base_id
        && d.ident(f).map_err(|e| SaveError::io(e, true))? != want
    {
        return Err(SaveError::Replaced);
    }
    Ok(())
}

/// Bytes a route writes (the progress total).
fn route_bytes(lay: &Layout, route: SaveRoute, chunk: u64) -> u64 {
    let moved: u64 = lay.ops.iter().map(|o| o.len).sum();
    match route {
        SaveRoute::InPlace | SaveRoute::TailRewrite { .. } => {
            let (seq, steps) = sequence(lay, chunk);
            let staged: u64 = steps.iter().filter(|s| s.stage).map(|s| s.len).sum();
            moved + staged + add_bytes(&seq)
        }
        SaveRoute::CloneRewrite { .. } => moved,
        SaveRoute::FullCopy => lay.new_len,
    }
}

fn stash_path() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "jsonviewer-undo-{}-{}.bin",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn stash<D: Disk>(d: &D, input: &SaveInput, ctx: &Ctx<'_>) -> Result<UndoStash, SaveError> {
    let path = stash_path();
    let res = (|| -> Result<Vec<StashRange>, SaveError> {
        let src = d
            .open(&input.path, Mode::Read)
            .map_err(|e| SaveError::io(e, true))?;
        let dst = d
            .open(&path, Mode::Create)
            .map_err(|e| SaveError::io(e, true))?;
        let mut ranges = Vec::new();
        let mut at = 0u64;
        for (s, l) in merged_ranges(&input.preserve) {
            let mut k = 0;
            while k < l {
                ctx.check()?;
                let n = (l - k).min(8 << 20);
                let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
                d.read_at(&src, &mut buf, s + k)
                    .map_err(|e| SaveError::io(e, true))?;
                d.write_at(&dst, &buf, at + k)
                    .map_err(|e| SaveError::io(e, true))?;
                ctx.tick(n);
                k += n;
            }
            ranges.push(StashRange { old: s, len: l, at });
            at += l;
        }
        Ok(ranges)
    })();
    match res {
        Ok(ranges) => Ok(UndoStash { path, ranges }),
        Err(e) => {
            let _ = d.remove(&path);
            Err(e)
        }
    }
}

/// Opens the spill file if `ops` read from it.
fn open_spill<D: Disk>(
    d: &D,
    input: &SaveInput,
    ops: &[Op],
    m: Mode,
) -> Result<Option<D::H>, SaveError> {
    if spill_bytes(ops) == 0 {
        return Ok(None);
    }
    let p = input.spill.as_deref().ok_or_else(|| {
        SaveError::io(
            io::Error::other("the document has spilled pieces but no spill file"),
            true,
        )
    })?;
    d.open(p, m).map(Some).map_err(|e| SaveError::io(e, true))
}

/// CRC of the spill bytes `ops` read, in their order. `tick(bytes)` returns `false` to cancel
/// (`Interrupted`).
fn spill_crc<D: Disk>(
    d: &D,
    spill: &D::H,
    ops: &[Op],
    tick: &dyn Fn(u64) -> bool,
) -> io::Result<u32> {
    let mut crc = crc32fast::Hasher::new();
    let mut buf = Vec::new();
    for o in ops {
        let Src::Spill(s) = o.src else { continue };
        let mut k = 0;
        while k < o.len {
            let n = (o.len - k).min(8 << 20);
            buf.resize(usize::try_from(n).unwrap_or(0), 0);
            d.read_at(spill, &mut buf, s + k)?;
            crc.update(&buf);
            k += n;
            if !tick(n) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
        }
    }
    Ok(crc.finalize())
}

fn prefix_crc<D: Disk>(d: &D, f: &D::H, from: u64) -> io::Result<(u64, u32)> {
    let n = from.min(4096);
    let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
    d.read_at(f, &mut buf, 0)?;
    Ok((n, crc32fast::hash(&buf)))
}

fn in_place<D: Disk>(
    d: &D,
    input: &SaveInput,
    lay: &Layout,
    chunk: u64,
    ctx: &Ctx<'_>,
) -> Result<(), SaveError> {
    if !lay.monotone {
        return Err(SaveError::io(
            io::Error::other("the pieces do not keep the file's order: this needs a copy save"),
            true,
        ));
    }
    let (seq, steps) = sequence(lay, chunk);
    let (prefix_len, prefix_crc) = d
        .open(&input.path, Mode::Read)
        .and_then(|f| prefix_crc(d, &f, lay.from))
        .map_err(|e| SaveError::io(e, true))?;
    let jp = journal_path(&input.path);
    let cancel_err = |e: io::Error| match e.kind() {
        io::ErrorKind::Interrupted => SaveError::Cancelled,
        _ => SaveError::io(e, true),
    };
    // The journal references the spilled bytes instead of copying them: they must be durable,
    // and recovery must be able to tell they are still the same.
    let spill = open_spill(d, input, &seq, Mode::Update)?;
    let mut head = Head::in_place(lay.old_len, lay.new_len, chunk, prefix_len, prefix_crc);
    if let Some(h) = &spill {
        d.sync(h).map_err(|e| SaveError::io(e, true))?;
        let crc = spill_crc(d, h, &seq, &|n| {
            ctx.tick(n);
            ctx.check().is_ok()
        })
        .map_err(cancel_err)?;
        head = head.with_spill(spill_bytes(&seq), crc);
    }
    let started = (|| -> Result<(Journal<D>, D::H), SaveError> {
        let mut j = Journal::create(d, &jp, head, &seq, &steps, &input.add, &|n| {
            ctx.tick(n);
            ctx.check().is_ok()
        })
        .map_err(cancel_err)?;
        ctx.check()?;
        (ctx.release)();
        let file = d
            .open(&input.path, Mode::Exclusive)
            .map_err(|e| SaveError::io(e, true))?;
        // Again, now that this process holds the only handle: nothing may have come between.
        check_base(d, &file, input, lay.old_len)?;
        j.append(Rec::Begin, 0)
            .map_err(|e| SaveError::io(e, true))?;
        Ok((j, file))
    })();
    let (mut j, file) = match started {
        Ok(j) => j,
        Err(e) => {
            let _ = d.remove(&jp);
            return Err(e);
        }
    };
    ctx.commit();
    let res = (|| -> io::Result<()> {
        if lay.new_len > lay.old_len {
            d.set_len(&file, lay.new_len)?;
        }
        let add = AddSrc {
            add: AddBytes::Mem(&input.add),
            spill: spill.as_ref(),
        };
        run_steps(d, &file, &mut j, &seq, &steps, &add, 0, false, ctx)?;
        finish(d, &file, &mut j, lay.new_len, &jp)
    })();
    res.map_err(|e| SaveError::io(e, false))
}

/// Runs `steps[k0..]`. `redo`: step `k0` was started before a crash (its START record exists).
#[allow(clippy::too_many_arguments)]
fn run_steps<D: Disk>(
    d: &D,
    file: &D::H,
    j: &mut Journal<'_, D>,
    seq: &[Op],
    steps: &[Step],
    add: &AddSrc<'_, D::H>,
    k0: usize,
    redo: bool,
    ctx: &Ctx<'_>,
) -> io::Result<()> {
    for (k, s) in steps.iter().enumerate().skip(k0) {
        let ops = seq.get(s.first..s.first + s.n).unwrap_or(&[]);
        let data = if redo && k == k0 {
            match j.slot(k).filter(|_| s.stage) {
                Some(data) => data,
                None => {
                    // Not staged, or the staged copy never became durable: then the step's
                    // write never began and its sources are intact.
                    let data = read_step(d, file, add, ops, s.len)?;
                    if s.stage {
                        j.put_slot(k, &data)?;
                        j.sync()?;
                    }
                    data
                }
            }
        } else {
            let data = read_step(d, file, add, ops, s.len)?;
            if s.stage {
                j.put_slot(k, &data)?;
            }
            j.append(Rec::Start, k as u64)?;
            data
        };
        write_step(d, file, ops, &data)?;
        d.sync(file)?;
        ctx.tick(s.len + if s.stage { s.len } else { 0 });
    }
    Ok(())
}

fn finish<D: Disk>(
    d: &D,
    file: &D::H,
    j: &mut Journal<'_, D>,
    new_len: u64,
    jp: &Path,
) -> io::Result<()> {
    j.append(Rec::Done, 0)?;
    d.set_len(file, new_len)?;
    d.sync(file)?;
    d.remove(jp)?;
    d.sync_dir(jp)
}

fn copy_save<D: Disk>(
    d: &D,
    input: &SaveInput,
    lay: &Layout,
    cluster: Option<u64>,
    clone: bool,
    ctx: &Ctx<'_>,
) -> Result<(), SaveError> {
    let jp = journal_path(&input.path);
    let tmp = scratch_path(&input.path);
    let cleanup = || {
        let _ = d.remove(&tmp);
        let _ = d.remove(&jp);
    };
    let prepared = (|| -> Result<Journal<'_, D>, SaveError> {
        let mut j = Journal::create(
            d,
            &jp,
            Head::copy(lay.old_len, lay.new_len),
            &[],
            &[],
            &[],
            &|_| true,
        )
        .map_err(|e| SaveError::io(e, true))?;
        let orig = d
            .open(&input.path, Mode::Read)
            .map_err(|e| SaveError::io(e, true))?;
        let out = d
            .open(&tmp, Mode::Create)
            .map_err(|e| SaveError::io(e, true))?;
        let io_err = |e| SaveError::io(e, true);
        let spill = open_spill(d, input, &lay.ops, Mode::Read)?;
        let add = AddSrc {
            add: AddBytes::Mem(&input.add),
            spill: spill.as_ref(),
        };
        if clone {
            d.clone_into(&orig, &out, lay.old_len, cluster)
                .map_err(io_err)?;
            for o in &lay.ops {
                let mut s = 0;
                while s < o.len {
                    ctx.check()?;
                    let n = (o.len - s).min(8 << 20);
                    let part = o.sub(s, n);
                    let data = read_step(d, &orig, &add, std::slice::from_ref(&part), n)
                        .map_err(io_err)?;
                    d.write_at(&out, &data, part.dst).map_err(io_err)?;
                    ctx.tick(n);
                    s += n;
                }
            }
            d.set_len(&out, lay.new_len).map_err(io_err)?;
        } else {
            let mut at = 0u64;
            for p in input.pieces.iter().filter(|p| p.len > 0) {
                let o = Op {
                    dst: at,
                    len: p.len,
                    src: match p.buf {
                        Buf::Orig => Src::File(p.start),
                        Buf::Add => Src::Add(p.start),
                        Buf::Spill => Src::Spill(p.start),
                    },
                };
                let mut s = 0;
                while s < o.len {
                    ctx.check()?;
                    let n = (o.len - s).min(8 << 20);
                    let part = o.sub(s, n);
                    let data = read_step(d, &orig, &add, std::slice::from_ref(&part), n)
                        .map_err(io_err)?;
                    d.write_at(&out, &data, part.dst).map_err(io_err)?;
                    ctx.tick(n);
                    s += n;
                }
                at += p.len;
            }
        }
        d.sync(&out).map_err(io_err)?;
        d.sync_dir(&tmp).map_err(io_err)?;
        ctx.check()?;
        j.append(Rec::Ready, 0).map_err(io_err)?;
        Ok(j)
    })();
    let j = match prepared {
        Ok(j) => j,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };
    ctx.commit();
    drop(j);
    (ctx.release)();
    // The copy was made from the file as it was: it must not replace another program's newer
    // version.
    let unchanged = d
        .open(&input.path, Mode::Read)
        .map_err(|e| SaveError::io(e, true))
        .and_then(|f| check_base(d, &f, input, lay.old_len));
    if let Err(e) = unchanged {
        cleanup();
        return Err(e);
    }
    match d
        .replace(&tmp, &input.path)
        .and_then(|()| d.sync_dir(&input.path))
    {
        Ok(()) => {}
        Err(e) => {
            // The rename did not happen (it is atomic): the original is intact.
            if d.exists(&tmp) {
                cleanup();
                return Err(SaveError::io(e, true));
            }
            return Err(SaveError::io(e, false));
        }
    }
    d.remove(&jp)
        .and_then(|()| d.sync_dir(&jp))
        .map_err(|e| SaveError::io(e, false))
}

// ---------------------------------------------------------------------------------------------
// Recovery.

fn recover_on<D: Disk>(d: &D, path: &Path) -> Result<Recovered, SaveError> {
    let jp = journal_path(path);
    let tmp = scratch_path(path);
    let io_err = |e| SaveError::io(e, false);
    if !d.exists(&jp) {
        if d.exists(&tmp) {
            // A copy save that crashed before its journal became durable.
            d.remove(&tmp).map_err(io_err)?;
            return Ok(Recovered::Discarded);
        }
        return Ok(Recovered::Nothing);
    }
    let j = d.open(&jp, Mode::Update).map_err(io_err)?;
    let Some(loaded) = journal::load(d, &jp, &j).map_err(io_err)? else {
        // Never became durable: nothing was touched.
        drop(j);
        d.remove(&tmp).map_err(io_err)?;
        d.remove(&jp).map_err(io_err)?;
        d.sync_dir(&jp).map_err(io_err)?;
        return Ok(Recovered::Discarded);
    };
    let head = loaded.head;
    if head.is_copy() {
        drop(j);
        if !loaded.has(Rec::Ready) {
            d.remove(&tmp).map_err(io_err)?;
            d.remove(&jp).map_err(io_err)?;
            d.sync_dir(&jp).map_err(io_err)?;
            return Ok(Recovered::Discarded);
        }
        if d.exists(&tmp) {
            d.replace(&tmp, path).map_err(io_err)?;
            d.sync_dir(path).map_err(io_err)?;
        }
        d.remove(&jp).map_err(io_err)?;
        d.sync_dir(&jp).map_err(io_err)?;
        return Ok(Recovered::RolledForward);
    }
    if !loaded.has(Rec::Begin) {
        drop(j);
        d.remove(&jp).map_err(io_err)?;
        d.sync_dir(&jp).map_err(io_err)?;
        return Ok(Recovered::Discarded);
    }
    let file = d.open(path, Mode::Exclusive).map_err(io_err)?;
    let len = d.len(&file).map_err(io_err)?;
    let max = head.old_len.max(head.new_len);
    let (_, crc) = prefix_crc(d, &file, head.prefix_len).map_err(io_err)?;
    if len > max || crc != head.prefix_crc {
        return Err(SaveError::Mismatch(jp));
    }
    let mut jw = Journal::reopen(d, j, &loaded);
    if loaded.has(Rec::Done) {
        finish(d, &file, &mut jw, head.new_len, &jp).map_err(io_err)?;
        return Ok(Recovered::RolledForward);
    }
    // The spilled bytes still to be written must be the ones the save read.
    let spill = if head.spill_len > 0 {
        let sp = spill_path(path);
        let ok = d
            .open(&sp, Mode::Read)
            .ok()
            .filter(|h| spill_crc(d, h, &loaded.ops, &|_| true).is_ok_and(|c| c == head.spill_crc));
        match ok {
            Some(h) => Some(h),
            None => return Err(SaveError::Spill(sp)),
        }
    } else {
        None
    };
    if len < max {
        d.set_len(&file, max).map_err(io_err)?;
    }
    let (k0, redo) = match loaded.last(Rec::Start) {
        Some(k) => (usize::try_from(k).unwrap_or(usize::MAX), true),
        None => (0, false),
    };
    run_recovered(
        d,
        &file,
        &mut jw,
        &loaded.steps,
        loaded.add_off,
        spill.as_ref(),
        k0,
        redo,
    )
    .map_err(io_err)?;
    finish(d, &file, &mut jw, head.new_len, &jp).map_err(io_err)?;
    Ok(Recovered::RolledForward)
}

#[allow(clippy::too_many_arguments)]
fn run_recovered<D: Disk>(
    d: &D,
    file: &D::H,
    jw: &mut Journal<'_, D>,
    steps: &[Step],
    add_off: u64,
    spill: Option<&D::H>,
    k0: usize,
    redo: bool,
) -> io::Result<()> {
    // Add bytes are read through a second handle of the journal, so the record writer can
    // stay mutable.
    let jh2 = d.open(jw.path(), Mode::Read)?;
    let add = AddSrc {
        add: AddBytes::Journal(&jh2, add_off),
        spill,
    };
    let ctx = Ctx {
        progress: &|_| {},
        cancel: &AtomicBool::new(false),
        done: AtomicU64::new(0),
        total: 0,
        cancellable: AtomicBool::new(false),
        release: &|| {},
    };
    let ops = jw.ops.clone();
    run_steps(d, file, jw, &ops, steps, &add, k0, redo, &ctx)
}
