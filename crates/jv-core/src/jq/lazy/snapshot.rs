//! The logical index handed to the worker in a scratch file (`JVSKEL01`): the parent flattens
//! its `IndexView` ([`crate::edit::IndexView::flatten`]) and writes it; the worker reads it and
//! removes the file at once (the parent removes it too when the run ends, whatever the end).
//!
//! Layout (little-endian): magic, `u8` format, `u64` file length, `u8` complete, `u64` line
//! stride, `u64` big threshold, `u64` checkpoint gap, `u64` containers; per container `u64`
//! start, end, child count, `u32` parent, `u8` kind, `u32` depth, `u8` truncated, `u64`
//! checkpoints and per checkpoint `u64` offset, ordinal. Pretty line counts are not sent.

use crate::config::{Format, IndexConfig};
use crate::edit::EditedSource;
use crate::index::{BigContainer, Checkpoint, ContainerKind, OPEN_END, PrettyLines, Skeleton};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"JVSKEL01";

/// The logical index of `src` with the configuration it was built with.
pub struct Snapshot {
    pub skel: Skeleton,
    pub cfg: IndexConfig,
}

fn bad(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the index snapshot is damaged ({what})"),
    )
}

/// Writes the flattened logical index of `src` into `path`.
pub fn write(
    src: &EditedSource,
    skel: &Skeleton,
    cfg: &IndexConfig,
    path: &Path,
) -> io::Result<()> {
    let flat = src.index(skel).flatten(src.len());
    let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(path)?);
    encode(&mut w, &flat, cfg)?;
    let f = w.into_inner().map_err(|e| e.into_error())?;
    f.sync_all()
}

pub fn encode(w: &mut impl Write, s: &Skeleton, cfg: &IndexConfig) -> io::Result<()> {
    w.write_all(MAGIC)?;
    w.write_all(&[match s.format {
        Format::Json => 0,
        Format::Ndjson => 1,
    }])?;
    w.write_all(&s.file_len.to_le_bytes())?;
    w.write_all(&[u8::from(s.complete)])?;
    w.write_all(&s.line_stride.to_le_bytes())?;
    w.write_all(&cfg.big_threshold.to_le_bytes())?;
    w.write_all(&cfg.checkpoint_gap.to_le_bytes())?;
    w.write_all(&(s.containers.len() as u64).to_le_bytes())?;
    for c in &s.containers {
        w.write_all(&c.start.to_le_bytes())?;
        w.write_all(&c.end.to_le_bytes())?;
        w.write_all(&c.child_count.to_le_bytes())?;
        w.write_all(&c.parent.to_le_bytes())?;
        w.write_all(&[match c.kind {
            ContainerKind::Root => 0,
            ContainerKind::Object => 1,
            ContainerKind::Array => 2,
        }])?;
        w.write_all(&c.depth.to_le_bytes())?;
        w.write_all(&[u8::from(c.truncated)])?;
        w.write_all(&(c.checkpoints.len() as u64).to_le_bytes())?;
        for k in &c.checkpoints {
            w.write_all(&k.offset.to_le_bytes())?;
            w.write_all(&k.ordinal.to_le_bytes())?;
        }
    }
    w.flush()
}

struct Dec<R: Read>(R);

impl<R: Read> Dec<R> {
    fn arr<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut a = [0u8; N];
        self.0.read_exact(&mut a).map_err(|_| bad("cut short"))?;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.arr::<1>()?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
}

/// Reads a snapshot of a document of `len` bytes; every count is checked against the file
/// (never trusted for an allocation).
pub fn decode(r: impl Read, len: u64) -> io::Result<Snapshot> {
    let mut d = Dec(r);
    if &d.arr::<8>()? != MAGIC {
        return Err(bad("header"));
    }
    let format = match d.u8()? {
        0 => Format::Json,
        1 => Format::Ndjson,
        _ => return Err(bad("format")),
    };
    let file_len = d.u64()?;
    if file_len != len {
        return Err(bad("it is for another document"));
    }
    let complete = d.u8()? != 0;
    let line_stride = d.u64()?;
    let mut cfg = IndexConfig::new(format);
    cfg.big_threshold = d.u64()?;
    cfg.checkpoint_gap = d.u64()?;
    if cfg.validate().is_err() {
        return Err(bad("configuration"));
    }
    let n = d.u64()?;
    // A big container spans at least a byte (plus the virtual root).
    if n > file_len.saturating_add(1) {
        return Err(bad("container count"));
    }
    let mut skel = Skeleton::empty(format, file_len, line_stride);
    skel.complete = complete;
    skel.indexed_until = if complete { file_len } else { 0 };
    for i in 0..n {
        let start = d.u64()?;
        let end = d.u64()?;
        let child_count = d.u64()?;
        let parent = d.u32()?;
        let kind = match d.u8()? {
            0 => ContainerKind::Root,
            1 => ContainerKind::Object,
            2 => ContainerKind::Array,
            _ => return Err(bad("kind")),
        };
        let depth = d.u32()?;
        let truncated = d.u8()? != 0;
        let m = d.u64()?;
        let root = i == 0;
        if root != (kind == ContainerKind::Root)
            || (!root && u64::from(parent) >= i)
            || start > file_len
            || (end != OPEN_END && (end < start || end > file_len))
            || m > child_count.saturating_add(1)
            || m > file_len.saturating_add(1)
        {
            return Err(bad("container"));
        }
        let mut checkpoints = Vec::with_capacity(usize::try_from(m.min(1 << 16)).unwrap_or(0));
        for _ in 0..m {
            checkpoints.push(Checkpoint {
                offset: d.u64()?,
                ordinal: d.u64()?,
            });
        }
        skel.containers.push(BigContainer {
            start,
            end,
            child_count,
            parent,
            kind,
            depth,
            truncated,
            checkpoints,
            pretty: PrettyLines::default(),
        });
    }
    let mut extra = [0u8; 1];
    if d.0.read(&mut extra)? != 0 {
        return Err(bad("trailing bytes"));
    }
    Ok(Snapshot { skel, cfg })
}

/// Reads the snapshot at `path` for a document of `len` bytes.
pub fn read(path: &Path, len: u64) -> io::Result<Snapshot> {
    let f = std::fs::File::open(path)?;
    decode(BufReader::with_capacity(1 << 20, f), len)
}
