//! E2: in-place writes into the .json (classes A and D) with an undo journal.
//!
//! **The unit is the "dirty section"**: the maximal non-identity run between two consecutive
//! original (Orig) pieces: the original gap `[a, b)` and the logical content `L` (`[ls, le)`).
//! - **A / D-replace / D-delete:** if `|L| ≤ b − a`, `L` goes to the start of the gap and the
//!   rest is `0x20`. If only (one) comma and whitespace up to the LF follow the gap on the line,
//!   the comma moves right behind `L` and the padding goes before the LF (`"x",␠␠␠\n`). Brackets
//!   never move (the Skeleton's container ends point at them).
//! - **End of file (D-append, deleting the last NDJSON line, replace at EOF):** `L` goes to `a`,
//!   the new file length is `a + |L|` (`set_len`).
//! - Everything else (grew, in the middle) stays in the sidecar (class B/C, E3).
//!
//! **Journal:** the pre-image of every affected 4 KiB-aligned block (+ the post-image CRC) is
//! written to the sidecar AND flushed before the .json is touched. After an interrupted write
//! [`rollback`] writes the pre-images back (idempotent): the .json is the old one, the changes
//! are in the sidecar, no data is lost.

use super::map::{SpanRange, Written};
use super::pieces::Buf;
use super::sidecar::{self, Fingerprint, Header, Record, SidecarWriter};
use super::view::EditedSource;
use crate::config::Format;
use crate::source::Source;
use std::fs::File;
use std::io;
use std::path::Path;

pub const BLOCK: u64 = 4096;
/// Upper limit for the pre-images of one commit (the journal grows by this much).
pub const MAX_JOURNAL: u64 = 64 * 1024 * 1024;
/// For an NDJSON delete, the neighbouring line (spaces included) may be at most this large.
pub const NDJSON_LINE_CAP: u64 = 16 * 1024 * 1024;

/// One block in the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub off: u64,
    pub pre: Vec<u8>,
    pub post_crc: u32,
}

/// Intent of an in-place write (written to the sidecar BEFORE the .json is touched).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub id: u64,
    pub len_before: u64,
    pub len_after: u64,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Class {
    /// In place (A / D-replace / D-delete, B: whitespace borrowing): `bytes` for the
    /// `[a, a + bytes.len())` region. `stolen`: for class B, old offsets of the whitespace stolen
    /// from the `[b, b + tail_len)` region (empty for class A).
    InPlace {
        bytes: Vec<u8>,
        tail_len: u64,
        stolen: Vec<u64>,
    },
    /// End of file: `bytes` at `a`, then truncate / extend to `a + bytes.len()`.
    Tail { bytes: Vec<u8> },
    /// Stays in the sidecar; the reason in human language.
    Remains(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanPlan {
    pub ls: u64,
    pub le: u64,
    pub ext_end: u64,
    pub a: u64,
    pub b: u64,
    pub class: Class,
}

impl SpanPlan {
    pub fn writes(&self) -> bool {
        !matches!(self.class, Class::Remains(_))
    }

    /// For materialization (`EditMap::materialize`).
    pub fn written(&self) -> Option<Written> {
        let (region_len, tail_len, stolen) = match &self.class {
            Class::InPlace {
                bytes,
                tail_len,
                stolen,
            } => (bytes.len() as u64, *tail_len, stolen.clone()),
            Class::Tail { bytes } => (bytes.len() as u64, 0, Vec::new()),
            Class::Remains(_) => return None,
        };
        Some(Written {
            ls: self.ls,
            l_len: self.le - self.ls,
            tail_len,
            a: self.a,
            b: self.b,
            region_len,
            stolen,
        })
    }

    pub fn range(&self) -> SpanRange {
        SpanRange {
            ls: self.ls,
            le: self.le,
            ext_end: self.ext_end,
            written: self.writes(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub spans: Vec<SpanPlan>,
    pub len_before: u64,
    pub len_after: u64,
}

impl Plan {
    pub fn writable(&self) -> usize {
        self.spans.iter().filter(|s| s.writes()).count()
    }

    pub fn ranges(&self) -> Vec<SpanRange> {
        self.spans.iter().map(SpanPlan::range).collect()
    }

    pub fn written(&self) -> Vec<Written> {
        self.spans.iter().filter_map(SpanPlan::written).collect()
    }
}

/// The dirty sections: (ls, le, a, b).
pub fn spans(src: &EditedSource) -> Vec<(u64, u64, u64, u64)> {
    let pieces = src.map.pieces.pieces();
    let base_len = src.map.pieces.base_len();
    let mut out = Vec::new();
    let (mut pe, mut l) = (0u64, 0u64);
    let mut start: Option<u64> = None;
    for p in pieces {
        match p.buf {
            Buf::Add | Buf::Spill => {
                start.get_or_insert(l);
            }
            Buf::Orig => {
                if p.start != pe || start.is_some() {
                    out.push((start.unwrap_or(l), l, pe, p.start));
                }
                start = None;
                pe = p.end();
            }
        }
        l += p.len;
    }
    if start.is_some() || pe != base_len {
        out.push((start.unwrap_or(l), l, pe, base_len));
    }
    out
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// Class B: maximum region size (the journal pre-image is this large too).
pub const MAX_SLACK_REGION: u64 = 4 * 1024 * 1024;
/// Class B: at most this much whitespace may be stolen for one section.
pub const MAX_STOLEN: u64 = 64 * 1024;

/// A whitespace run (without LF) in the region, with its steal class (lower = earlier).
struct Run {
    start: u64,
    len: u64,
    class: u8,
}

/// Find stealable whitespace forward from `b` (`b` is outside any string: a value boundary), up
/// to `end`, until `need` bytes are collected. Steal order (EDITING-RESEARCH direction 3):
/// (1) earlier padding, (2) trailing space / CR, (3) space after `:`, (4) indentation, (5) other
/// space between tokens. Never an LF or a byte inside a string; nor the last whitespace byte
/// between two value tokens (e.g. `1 2` at the root). Returns (region end, stolen offsets).
fn steal(src: &EditedSource, b: u64, end: u64, need: u64) -> Option<(u64, Vec<u64>)> {
    const STEP: u64 = 64 * 1024;
    let word = |c: u8| !(is_ws(c) || matches!(c, b',' | b':' | b'{' | b'}' | b'[' | b']'));
    let mut runs: Vec<Run> = Vec::new();
    let mut have = 0u64;
    let (mut in_str, mut esc) = (false, false);
    let (mut prev, mut run_start): (u8, Option<u64>) = (b',', None);
    // Depth relative to the section's parent. We only steal from the section's own container or an
    // ancestor (depth = running minimum): stealing from inside a sibling container would shrink it,
    // and it could become "small" in the fresh index, orphaning the facts keyed to it.
    let (mut depth, mut min_depth) = (0i64, 0i64);
    let mut pos = b;
    'scan: while pos < end {
        let chunk = src.base.read_range(pos, (pos + STEP).min(end));
        if chunk.is_empty() {
            break;
        }
        for (i, &c) in chunk.iter().enumerate() {
            let at = pos + i as u64;
            if in_str {
                if esc {
                    esc = false;
                } else if c == b'\\' {
                    esc = true;
                } else if c == b'"' {
                    in_str = false;
                }
                prev = c;
                continue;
            }
            if matches!(c, b' ' | b'\t' | b'\r') {
                run_start.get_or_insert(at);
                continue;
            }
            if let Some(s) = run_start.take() {
                let len = at - s;
                let before = if s == b { b',' } else { prev };
                let class = if c == b'\n' {
                    1
                } else if before == b'\n' {
                    3
                } else if before == b':' {
                    2
                } else if len >= 2 {
                    0
                } else {
                    4
                };
                // One byte must remain between two value tokens.
                let len = if word(before) && word(c) {
                    len - 1
                } else {
                    len
                };
                if len > 0 && depth == min_depth {
                    runs.push(Run {
                        start: s,
                        len,
                        class,
                    });
                    have += len;
                    if have >= need {
                        break 'scan;
                    }
                }
            }
            match c {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    min_depth = min_depth.min(depth);
                }
                _ => {}
            }
            prev = c;
        }
        pos += chunk.len() as u64;
    }
    if have < need {
        return None;
    }
    // Steal from the best class first; within a run, from its end (just before the next token).
    let mut order: Vec<usize> = (0..runs.len()).collect();
    order.sort_by_key(|&i| runs.get(i).map_or(u8::MAX, |r| r.class));
    let mut stolen = Vec::with_capacity(usize::try_from(need).unwrap_or(0));
    let mut left = need;
    for i in order {
        let Some(r) = runs.get(i) else { continue };
        let take = r.len.min(left);
        stolen.extend(r.start + r.len - take..r.start + r.len);
        left -= take;
        if left == 0 {
            break;
        }
    }
    stolen.sort_unstable();
    let r1 = stolen.last().map_or(b, |&x| x + 1);
    Some((r1, stolen))
}

/// Classification: what can be written in place, and how.
pub fn plan(src: &EditedSource, format: Format) -> Plan {
    let base_len = src.map.pieces.base_len();
    let mut journal = 0u64;
    let mut len_after = base_len;
    let mut out = Vec::new();
    let all = spans(src);
    for (i, &(ls, le, a, b)) in all.iter().enumerate() {
        // The next section's gap: the comma relocation must not reach into it.
        let next_a = all.get(i + 1).map_or(base_len, |n| n.2);
        // Whitespace / comma after the section (for sorting the facts).
        let after = src.read_range(le, le + 256);
        let ext_end = le + after.iter().take_while(|&&c| is_ws(c) || c == b',').count() as u64;
        let l = le - ls;
        let gap = b - a;
        let aligned = a / BLOCK * BLOCK;
        let class = if b == base_len {
            let cost = base_len - aligned + BLOCK;
            if journal + cost > MAX_JOURNAL {
                Class::Remains(format!(
                    "the region at the end of the file is too large for the journal ({} MiB)",
                    (base_len - a) >> 20
                ))
            } else {
                journal += cost;
                len_after = a + l;
                Class::Tail {
                    bytes: src.read_range(ls, le).into_owned(),
                }
            }
        } else if l > gap {
            let need = l - gap;
            let end = next_a.min(b + MAX_SLACK_REGION).min(base_len);
            match (need <= MAX_STOLEN)
                .then(|| steal(src, b, end, need))
                .flatten()
            {
                Some((r1, stolen)) => {
                    let cost = r1.div_ceil(BLOCK) * BLOCK - aligned;
                    if journal + cost > MAX_JOURNAL {
                        Class::Remains(format!(
                            "journal limit ({} MiB) reached — goes with the next commit",
                            MAX_JOURNAL >> 20
                        ))
                    } else {
                        journal += cost;
                        // L, then the old [b, r1) without the stolen whitespace: same length.
                        let mut bytes = src.read_range(ls, le).into_owned();
                        let old = src.base.read_range(b, r1);
                        let mut k = 0usize;
                        for (i, &c) in old.iter().enumerate() {
                            if stolen.get(k) == Some(&(b + i as u64)) {
                                k += 1;
                            } else {
                                bytes.push(c);
                            }
                        }
                        Class::InPlace {
                            bytes,
                            tail_len: r1 - b,
                            stolen,
                        }
                    }
                }
                None => Class::Remains(format!(
                    "grew by {need} B and there is not enough stealable whitespace nearby \
                     (≤ {} MiB region, ≤ {} KiB) — needs a tail shift",
                    MAX_SLACK_REGION >> 20,
                    MAX_STOLEN >> 10
                )),
            }
        } else {
            let tail = src.base.read_range(b, (b + 64).min(base_len));
            let nl = tail.iter().position(|&c| c == b'\n');
            let comma_move = nl.is_some_and(|t| b + t as u64 <= next_a)
                && nl.is_some_and(|t| {
                    let s = tail.get(..t).unwrap_or(&[]);
                    s.iter().filter(|&&c| c == b',').count() == 1
                        && s.iter()
                            .all(|&c| c == b',' || matches!(c, b' ' | b'\t' | b'\r'))
                });
            let ndjson_too_long = format == Format::Ndjson && l == 0 && {
                // The spaces replacing the deleted line (and its LF) attach to the next line.
                let rest = src.base.read_range(b, (b + NDJSON_LINE_CAP).min(base_len));
                match rest.iter().position(|&c| c == b'\n') {
                    Some(n) => gap + n as u64 > NDJSON_LINE_CAP,
                    None => b + (rest.len() as u64) < base_len,
                }
            };
            let tail_len = if comma_move {
                nl.unwrap_or(0) as u64
            } else {
                0
            };
            let region = gap + tail_len;
            let cost = (a + region).div_ceil(BLOCK) * BLOCK - aligned;
            if ndjson_too_long {
                Class::Remains(
                    "the spaces replacing the deleted line would make the next line too long"
                        .into(),
                )
            } else if journal + cost > MAX_JOURNAL {
                Class::Remains(format!(
                    "journal limit ({} MiB) reached — goes with the next commit",
                    MAX_JOURNAL >> 20
                ))
            } else {
                journal += cost;
                let mut bytes = src.read_range(ls, le).into_owned();
                if comma_move {
                    bytes.push(b',');
                }
                bytes.resize(usize::try_from(region).unwrap_or(0), b' ');
                Class::InPlace {
                    bytes,
                    tail_len,
                    stolen: Vec::new(),
                }
            }
        };
        out.push(SpanPlan {
            ls,
            le,
            ext_end,
            a,
            b,
            class,
        });
    }
    Plan {
        spans: out,
        len_before: base_len,
        len_after,
    }
}

fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(f, buf, off)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(f, buf, off)
    }
}

fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, buf, off)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, off)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write failed"));
        }
        buf = buf.get(n..).unwrap_or(&[]);
        off += n as u64;
    }
    Ok(())
}

fn read_exact_at(f: &File, off: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
    let mut filled = 0;
    while filled < buf.len() {
        let Some(dst) = buf.get_mut(filled..) else {
            break;
        };
        match read_at(f, dst, off + filled as u64)? {
            0 => break,
            n => filled += n,
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Journal blocks (pre-image, post-image) from the plan; `f` is the current .json (for
/// reading). Touching / overlapping blocks are merged.
pub fn build(plan: &Plan, f: &File, id: u64) -> io::Result<(Intent, Vec<Vec<u8>>)> {
    let len = plan.len_before;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for s in &plan.spans {
        let (start, end) = match &s.class {
            Class::InPlace { bytes, .. } => (s.a, s.a + bytes.len() as u64),
            Class::Tail { .. } => (s.a, len),
            Class::Remains(_) => continue,
        };
        let a = start / BLOCK * BLOCK;
        let b = end.div_ceil(BLOCK).saturating_mul(BLOCK).min(len).max(a);
        ranges.push((a, b));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for r in ranges {
        match merged.last_mut() {
            Some(m) if r.0 <= m.1 => m.1 = m.1.max(r.1),
            _ => merged.push(r),
        }
    }
    let mut blocks = Vec::new();
    let mut posts = Vec::new();
    for (a, b) in merged {
        let pre = read_exact_at(f, a, b - a)?;
        if pre.len() as u64 != b - a {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the .json is shorter than expected",
            ));
        }
        let mut post = pre.clone();
        for s in &plan.spans {
            let (off, bytes, truncate) = match &s.class {
                Class::InPlace { bytes, .. } => (s.a, bytes, false),
                Class::Tail { bytes } => (s.a, bytes, true),
                Class::Remains(_) => continue,
            };
            let end = off + bytes.len() as u64;
            if truncate && off >= a && off <= b {
                post.truncate(usize::try_from(off - a).unwrap_or(0));
                post.extend_from_slice(bytes);
                continue;
            }
            if end <= a || off >= b {
                continue;
            }
            for (i, &byte) in bytes.iter().enumerate() {
                let p = off + i as u64;
                if p >= a
                    && p < b
                    && let Some(slot) = post.get_mut(usize::try_from(p - a).unwrap_or(usize::MAX))
                {
                    *slot = byte;
                }
            }
        }
        blocks.push(Block {
            off: a,
            post_crc: crc32fast::hash(&post),
            pre,
        });
        posts.push(post);
    }
    Ok((
        Intent {
            id,
            len_before: len,
            len_after: plan.len_after,
            blocks,
        },
        posts,
    ))
}

#[derive(Debug)]
pub enum WriteError {
    /// The .json changed since the intent was recorded (another program wrote to it): nothing
    /// written.
    Changed,
    Io(io::Error),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => write!(
                f,
                "the .json changed in the meantime — nothing was written to it"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Execute the intent on the writable handle `f`: verify (length + every pre-image), write,
/// adjust length, durable flush. `fail_after`: for tests, "crashes" after this many blocks.
pub fn execute(
    f: &File,
    intent: &Intent,
    posts: &[Vec<u8>],
    fail_after: Option<usize>,
) -> Result<(), WriteError> {
    let len = f.metadata().map_err(WriteError::Io)?.len();
    if len != intent.len_before {
        return Err(WriteError::Changed);
    }
    for b in &intent.blocks {
        let now = read_exact_at(f, b.off, b.pre.len() as u64).map_err(WriteError::Io)?;
        if now != b.pre {
            return Err(WriteError::Changed);
        }
    }
    if intent.len_after > intent.len_before {
        f.set_len(intent.len_after).map_err(WriteError::Io)?;
    }
    for (i, (b, post)) in intent.blocks.iter().zip(posts).enumerate() {
        if fail_after == Some(i) {
            // Simulated crash: half-finished write (half a block), no flush.
            let half = post.get(..post.len() / 2).unwrap_or(&[]);
            let _ = write_all_at(f, half, b.off);
            return Err(WriteError::Io(io::Error::other("simulated crash")));
        }
        write_all_at(f, post, b.off).map_err(WriteError::Io)?;
    }
    if intent.len_after < intent.len_before {
        f.set_len(intent.len_after).map_err(WriteError::Io)?;
    }
    f.sync_all().map_err(WriteError::Io)
}

/// Rollback (recovery after an interrupted write): write back the pre-images and the original
/// length, durable flush. Idempotent.
pub fn rollback(f: &File, intent: &Intent) -> io::Result<()> {
    if f.metadata()?.len() < intent.len_before {
        f.set_len(intent.len_before)?;
    }
    for b in &intent.blocks {
        write_all_at(f, &b.pre, b.off)?;
    }
    f.set_len(intent.len_before)?;
    f.sync_all()
}

/// Open for writing for our own commit: `FILE_SHARE_READ | FILE_SHARE_DELETE` (no foreign
/// writer can open it meanwhile; if one already holds it, this fails with 32 → we don't write).
pub fn open_rw(path: &Path) -> io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(0x1 | 0x4);
    }
    o.open(path)
}

/// Result of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitReport {
    /// Sections written in place, and the bytes physically written.
    pub written: usize,
    pub bytes: u64,
    /// Sections left in the sidecar: (logical start BEFORE the commit, reason).
    pub remaining: Vec<(u64, String)>,
    pub len_after: u64,
    /// Whether pending changes remain (otherwise the sidecar was deleted and the lock can be
    /// released).
    pub pending_left: bool,
}

#[derive(Debug)]
pub enum CommitError {
    /// Nothing was written (both the .json and the sidecar are the old ones).
    NotWritten(String),
    /// Interrupted; recovery at open time fixes it up (the journal is in the sidecar).
    Interrupted(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWritten(e) => write!(f, "nothing was written to the .json: {e}"),
            Self::Interrupted(e) => write!(
                f,
                "the commit was interrupted ({e}); it will be rolled back from the journal on the next open"
            ),
        }
    }
}

/// Lock handling for the duration of the commit (the app's `BaseGuard`).
pub trait Lock {
    fn release(&mut self);
    fn acquire(&mut self);
}

/// The full in-place write (E2), step by step:
/// 1. plan + journal blocks, intent into the sidecar (flush);
/// 2. detach the mapping (unmap on a background thread): no live mmap slice during our write;
/// 3. release the lock, immediately reopen RW without `FILE_SHARE_WRITE` (a foreign writer that
///    slipped into the gap → 32, or the pre-image check fails → we don't write);
/// 4. write + `FlushFileBuffers`, new fingerprint;
/// 5. **commit point:** atomically replace the sidecar with the remaining pending state, or
///    delete it;
/// 6. reopen the `Source` (remap) on the calling thread, re-take the lock (if pending changes
///    remain).
///
/// `fail_after`: for tests, a simulated crash while writing block n (no cleanup).
pub fn commit(
    src: &mut EditedSource,
    path: &Path,
    writer: &mut Option<SidecarWriter>,
    header: &Header,
    lock: &mut dyn Lock,
    fail_after: Option<usize>,
) -> Result<CommitReport, CommitError> {
    let nw = |e: String| CommitError::NotWritten(e);
    let plan = plan(src, header.format);
    let remaining: Vec<(u64, String)> = plan
        .spans
        .iter()
        .filter_map(|s| match &s.class {
            Class::Remains(why) => Some((s.ls, why.clone())),
            _ => None,
        })
        .collect();
    if plan.spans.is_empty() {
        // The edits' net effect is zero (e.g. insert, then delete it): nothing to write, nothing to
        // keep; the sidecar can be deleted.
        src.map.materialize(&[], &[], plan.len_before);
        if let Some(w) = writer.take() {
            let _ = w.delete();
        }
        return Ok(CommitReport {
            written: 0,
            bytes: 0,
            pending_left: false,
            remaining,
            len_after: plan.len_before,
        });
    }
    if plan.writable() == 0 {
        return Ok(CommitReport {
            written: 0,
            bytes: 0,
            pending_left: true,
            remaining,
            len_after: plan.len_before,
        });
    }
    let Some(w) = writer.as_mut() else {
        return Err(nw("no active sidecar".into()));
    };
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(0));
    let (intent, posts) = File::open(path)
        .and_then(|f| build(&plan, &f, id))
        .map_err(|e| nw(e.to_string()))?;
    let bytes: u64 = plan
        .spans
        .iter()
        .map(|s| match &s.class {
            Class::InPlace { bytes, .. } | Class::Tail { bytes } => bytes.len() as u64,
            Class::Remains(_) => 0,
        })
        .sum();
    let intent_at = w.log_intent(&intent).map_err(|e| nw(e.to_string()))?;
    let mode = src.mode();
    // 2) Detach: the old mapping goes away on a background thread. With a shrinking file we must
    //    wait for it (Windows: a mapped file cannot be truncated, error 1224); otherwise not.
    if let Some(m) = src.detach_base().into_unmap() {
        let h = std::thread::Builder::new()
            .name("jv-unmap".into())
            .spawn(move || drop(m));
        if intent.len_after < intent.len_before
            && let Ok(h) = h
        {
            let _ = h.join();
        }
    }
    let reopen = |src: &mut EditedSource| -> Result<(), String> {
        let s = Source::open(path, mode).map_err(|e| e.to_string())?;
        src.set_base(s);
        Ok(())
    };
    // Back out without writing: drop the intent, restore the source and the lock.
    let abort =
        |src: &mut EditedSource, w: &mut SidecarWriter, lock: &mut dyn Lock, why: String| {
            let _ = w.truncate_to(intent_at);
            let _ = reopen(src);
            lock.acquire();
            CommitError::NotWritten(why)
        };
    lock.release();
    let rw = match open_rw(path) {
        Ok(f) => f,
        Err(e) => {
            let why = if e.raw_os_error() == Some(32) {
                "another program has the file open for writing".to_owned()
            } else {
                e.to_string()
            };
            return Err(abort(src, w, lock, why));
        }
    };
    match execute(&rw, &intent, &posts, fail_after) {
        Ok(()) => {}
        Err(WriteError::Changed) => {
            drop(rw);
            return Err(abort(src, w, lock, WriteError::Changed.to_string()));
        }
        Err(WriteError::Io(e)) if fail_after.is_some() => {
            // Simulated crash: no cleanup (we are testing recovery at open time).
            return Err(CommitError::Interrupted(e.to_string()));
        }
        Err(WriteError::Io(e)) => {
            let rolled = rollback(&rw, &intent).is_ok();
            drop(rw);
            if rolled {
                return Err(abort(src, w, lock, e.to_string()));
            }
            let _ = reopen(src);
            lock.acquire();
            return Err(CommitError::Interrupted(e.to_string()));
        }
    }
    let fp = Fingerprint::of(&rw).map_err(|e| CommitError::Interrupted(e.to_string()));
    let mut next = src.map.clone();
    next.materialize(&plan.ranges(), &plan.written(), plan.len_after);
    let pending_left = next.pending() > 0;
    // 5) Commit point.
    let committed = fp.and_then(|fp| {
        if pending_left {
            // The snapshot may name spilled bytes: they reach the disk before it does.
            if let Some(s) = &next.spill {
                let _ = s.sync();
            }
            let h = Header {
                seq: 1,
                flags: header.flags,
                format: header.format,
                base: fp,
                content: sidecar::content_crc(&rw),
                records: None,
            };
            SidecarWriter::replace(
                w.path(),
                &h,
                &next.add,
                &next.snapshot(),
                next.last_seq() + 1,
                next.spill.as_ref().map(|s| (s.path(), next.spill_spans())),
            )
            .map(|neww| *w = neww)
            .map_err(|e| CommitError::Interrupted(e.to_string()))
        } else {
            Ok(())
        }
    });
    if let Err(e) = committed {
        // The sidecar cannot be replaced: roll the .json back immediately (the old journal is
        // valid).
        let rolled = rollback(&rw, &intent).is_ok();
        drop(rw);
        if rolled {
            let _ = w.truncate_to(intent_at);
        }
        let _ = reopen(src);
        lock.acquire();
        return Err(e);
    }
    drop(rw);
    if !pending_left && let Some(w) = writer.take() {
        // No pending changes left: deleting the sidecar is the commit point.
        let _ = w.delete();
    }
    src.map = next;
    // 6) New mapping on the calling (UI) thread.
    reopen(src).map_err(CommitError::Interrupted)?;
    if pending_left {
        lock.acquire();
    }
    Ok(CommitReport {
        written: plan.writable(),
        bytes,
        remaining,
        len_after: plan.len_after,
        pending_left,
    })
}

/// At open time, BEFORE the `Source`: if the sidecar ends with the intent of an interrupted
/// in-place write, write back the pre-images, cut off the intent and refresh the header
/// fingerprint. `Ok(Some(message))` if a recovery happened.
pub fn recover_interrupted(base: &Path, side: &Path) -> io::Result<Option<String>> {
    let Some(l) = sidecar::read(side)? else {
        return Ok(None);
    };
    let Some(Record::Intent(intent)) = l.records.last() else {
        return Ok(None);
    };
    let f = open_rw(base)?;
    rollback(&f, intent)?;
    let fp = Fingerprint::of(&f)?;
    drop(f);
    let keep = l.records.len() - 1;
    let end = sidecar::end_of(&l, keep);
    let mut w = SidecarWriter::resume(side, end, 0)?;
    // The content is the old one: size, id and samples match, only the mtime is new.
    let same = fp.len == l.header.base.len
        && fp.file_id == l.header.base.file_id
        && fp.samples == l.header.base.samples;
    if same {
        let h = Header {
            seq: l.header.seq + 1,
            base: fp,
            ..l.header.clone()
        };
        w.update_header(&h)?;
    }
    Ok(Some(
        "An interrupted commit was rolled back: the .json is in its previous state, the changes \
         are in the sidecar."
            .into(),
    ))
}
