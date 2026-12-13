//! `.jvedit` sidecar: CRC-protected, append-only journal of uncommitted edits (ARCHITECTURE.md §10.4).
//! It never touches the original .json; on power loss at most the last, unflushed record is
//! lost.
//!
//! Layout: two 4 KiB header slots (A/B; the one with the higher `seq` counts as valid), records
//! from byte 8192: `[u32 len][u8 kind][payload][u32 crc32(kind ‖ payload)]`.

use super::inplace::{Block, Intent};
use super::map::{EditMap, Group, RowSplice, Snapshot, Splice, Txn};
use super::patch::{ChildDelta, ContainerId, ExtraCheckpoint, OverlayContainer};
use super::pieces::{Anchor, Buf, Piece};
use super::shift::{ShiftPlan, Step};
use crate::config::Format;
use crate::index::ContainerKind;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const MAGIC: [u8; 8] = *b"JVEDIT\0\x1A";
/// 2: the container id is the base container's start offset (E2). Version 1 (E1) stored the
/// index, which would not survive the reindex after an in-place write. 3: may contain `K_BATCH`
/// records. A sidecar is written as version 2 until its first batch, so a journal without
/// batches stays readable by older builds; both versions are read.
pub const VERSION: u16 = 7;
/// The first version with `K_SPILL_FILE`.
const VERSION_SPILL_FILE: u16 = 7;
/// The first version with `K_SEQ`.
const VERSION_SEQ: u16 = 6;
/// The first version with split text edits and spilled bytes.
const VERSION_SPILL: u16 = 5;
/// The first version with text edits (`K_TEXT`).
const VERSION_TEXT: u16 = 4;
/// The first version with batches.
const VERSION_BATCH: u16 = 3;
const VERSION_PLAIN: u16 = 2;
pub(crate) const SLOT: usize = 4096;
/// Bytes a sidecar needs before even one header slot can be read: a shorter one was cut short.
pub const HEADER_LEN: u64 = SLOT as u64;
const RECORDS_AT: u64 = 2 * SLOT as u64;
pub const SAMPLES: usize = 64;
const SAMPLE_LEN: usize = 4096;
/// Upper limit for one record (a 16 MiB draft + headroom).
const MAX_RECORD: u32 = 64 * 1024 * 1024;
/// New add-buffer bytes are journaled in records of at most this size.
const ADD_CHUNK: usize = 32 * 1024 * 1024;

const K_ADD: u8 = 1;
const K_TXN: u8 = 2;
const K_UNDO: u8 = 3;
const K_REDO: u8 = 4;
const K_SNAPSHOT: u8 = 5;
/// A transaction of several splices (a batch; version 3).
const K_BATCH: u8 = 6;
/// A text edit, replayed through `EditMap::splice_text` (version 4).
const K_TEXT: u8 = 7;
/// The leading bytes of a text edit too big for one record; the `K_TEXT` that follows carries
/// the rest (version 5).
const K_TEXT_PART: u8 = 8;
/// A text edit whose bytes are in the spill file (version 5): path, span and CRC.
const K_SPILL: u8 = 9;
const K_INTENT: u8 = 10;
/// The sequence number the journal's first step gets (version 6): one started after earlier
/// steps (after a save, or after everything was undone) numbers its text edits as the
/// document did, so its undo and redo records refer to them.
const K_SEQ: u8 = 11;
/// The spill file and the spans of it the document took in, with their CRCs (version 7):
/// written before the first transaction with spilled pieces, so the replay can read them.
const K_SPILL_FILE: u8 = 12;

/// Spans of the spill file: (start, len, CRC32).
pub type SpillSpans<'a> = &'a [(u64, u64, u32)];
const K_SHIFT: u8 = 20;
const K_STEP: u8 = 21;
const K_REPLACE: u8 = 22;

/// Identity of the base file: size + mtime + volume/file id + CRC of 64 content samples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub len: u64,
    pub mtime_ns: u64,
    pub volume: u64,
    pub file_id: [u8; 16],
    pub samples: Vec<u32>,
}

#[cfg(windows)]
pub(crate) fn file_id(f: &File) -> (u64, [u8; 16]) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut info = FILE_ID_INFO {
        VolumeSerialNumber: 0,
        FileId: windows_sys::Win32::Storage::FileSystem::FILE_ID_128 {
            Identifier: [0; 16],
        },
    };
    // SAFETY: valid, open handle and a writable FILE_ID_INFO buffer of the right size; the call
    // writes only into that buffer. On failure (e.g. network drive) it stays zeroed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return (0, [0; 16]);
    }
    (info.VolumeSerialNumber, info.FileId.Identifier)
}

#[cfg(unix)]
pub(crate) fn file_id(f: &File) -> (u64, [u8; 16]) {
    use std::os::unix::fs::MetadataExt;
    match f.metadata() {
        Ok(m) => {
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&m.ino().to_le_bytes());
            (m.dev(), id)
        }
        Err(_) => (0, [0; 16]),
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn file_id(_: &File) -> (u64, [u8; 16]) {
    (0, [0; 16])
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
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = buf.get(n..).unwrap_or(&[]);
        off += n as u64;
    }
    Ok(())
}

/// Writes queued and not done yet, the first error, and its wake-up.
type Queue = (
    std::sync::Mutex<(usize, Option<io::Error>)>,
    std::sync::Condvar,
);

/// A writer thread for [`SidecarWriter::background`]: positioned writes in order, off the
/// caller's thread. The first failure stops it; the error comes back from the next call.
struct Background {
    tx: Option<std::sync::mpsc::Sender<(u64, Vec<u8>)>>,
    /// Writes queued and not done yet, and the first error.
    state: std::sync::Arc<Queue>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Background {
    fn start(file: File) -> io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<(u64, Vec<u8>)>();
        let state = std::sync::Arc::new((
            std::sync::Mutex::new((0usize, None::<io::Error>)),
            std::sync::Condvar::new(),
        ));
        let st = state.clone();
        let thread = std::thread::Builder::new()
            .name("jv-sidecar".into())
            .spawn(move || {
                for (off, bytes) in rx {
                    let failed = st.0.lock().map(|g| g.1.is_some()).unwrap_or(true);
                    let r = if failed {
                        Ok(())
                    } else {
                        write_all_at(&file, &bytes, off)
                    };
                    if let Ok(mut g) = st.0.lock() {
                        g.0 = g.0.saturating_sub(1);
                        if let Err(e) = r
                            && g.1.is_none()
                        {
                            g.1 = Some(e);
                        }
                        st.1.notify_all();
                    }
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            state,
            thread: Some(thread),
        })
    }

    fn send(&self, off: u64, bytes: Vec<u8>) -> io::Result<()> {
        let mut g = self
            .state
            .0
            .lock()
            .map_err(|_| io::Error::other("sidecar writer"))?;
        if let Some(e) = &g.1 {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| io::Error::other("sidecar writer"))?;
        tx.send((off, bytes))
            .map_err(|_| io::Error::other("the sidecar writer thread is gone"))?;
        g.0 += 1;
        Ok(())
    }

    /// Waits until every queued write is done.
    fn drain(&self) -> io::Result<()> {
        let mut g = self
            .state
            .0
            .lock()
            .map_err(|_| io::Error::other("sidecar writer"))?;
        while g.0 > 0 {
            g = self
                .state
                .1
                .wait(g)
                .map_err(|_| io::Error::other("sidecar writer"))?;
        }
        match &g.1 {
            Some(e) => Err(io::Error::new(e.kind(), e.to_string())),
            None => Ok(()),
        }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        // Closing the channel ends the thread after the queued writes.
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Fingerprint {
    /// Metadata only (size, mtime, volume/file id), without content samples: for locating the
    /// sidecar's fallback location without slowing down the open path.
    pub fn quick(f: &File) -> io::Result<Self> {
        let m = f.metadata()?;
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        let (volume, file_id) = file_id(f);
        Ok(Self {
            len: m.len(),
            mtime_ns,
            volume,
            file_id,
            samples: Vec::new(),
        })
    }

    /// Full fingerprint: + CRC32 of 64 content samples of 4 KiB each.
    pub fn of(f: &File) -> io::Result<Self> {
        let m = f.metadata()?;
        let len = m.len();
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        let (volume, file_id) = file_id(f);
        let mut samples = Vec::with_capacity(SAMPLES);
        let span = len.saturating_sub(SAMPLE_LEN as u64);
        let mut buf = vec![0u8; SAMPLE_LEN];
        for i in 0..SAMPLES as u64 {
            let off = span * i / (SAMPLES as u64 - 1);
            let n = read_at(f, &mut buf, off).unwrap_or(0);
            samples.push(crc32fast::hash(buf.get(..n).unwrap_or(&[])));
        }
        Ok(Self {
            len,
            mtime_ns,
            volume,
            file_id,
            samples,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub seq: u64,
    pub flags: u16,
    pub format: Format,
    pub base: Fingerprint,
    /// CRC32 of the whole base file when the sidecar was created ([`content_crc`]); `None` for
    /// files above [`CONTENT_HASH_MAX`] and for older sidecars. Lets a file whose mtime alone
    /// changed (touch, a backup tool, a failed write attempt) keep its pending modifications.
    pub content: Option<u32>,
    /// Number of records the journal held when this header was written; `None` in older
    /// sidecars. Kept current by [`SidecarWriter`] after every logged record, so a journal cut
    /// exactly at a record boundary (an interrupted copy) shows as incomplete instead of as a
    /// shorter, valid history. Whatever a caller sets here is replaced on write.
    pub records: Option<u64>,
}

/// Files up to this size get a whole-content CRC in the header (read once, at the first edit).
pub const CONTENT_HASH_MAX: u64 = 512 << 20;

/// The format version of a sidecar this build cannot read: `Some(v)` when `head` (its first
/// bytes) starts like a sidecar but carries a version outside the supported range, so the
/// message can say "older" or "newer" instead of "corrupt".
pub fn foreign_version(head: &[u8]) -> Option<u16> {
    if head.get(..8)? != MAGIC {
        return None;
    }
    let v = u16::from_le_bytes(head.get(8..10)?.try_into().ok()?);
    (!(VERSION_PLAIN..=VERSION).contains(&v)).then_some(v)
}

/// CRC32 of the whole file, if it is at most [`CONTENT_HASH_MAX`] bytes.
pub fn content_crc(f: &File) -> Option<u32> {
    let len = f.metadata().ok()?.len();
    if len > CONTENT_HASH_MAX {
        return None;
    }
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < len {
        let n = read_at(f, &mut buf, off).ok()?;
        if n == 0 {
            return None;
        }
        h.update(buf.get(..n)?);
        off += n as u64;
    }
    Some(h.finalize())
}

/// Whether a sidecar written against `header` still applies to the base file `f` (whose
/// fingerprint is `fp`). The fingerprint must match; if only the mtime differs, the whole content
/// must still have the recorded CRC.
pub fn base_matches(header: &Header, f: &File, fp: &Fingerprint) -> bool {
    if header.base == *fp {
        return true;
    }
    only_mtime_differs(header, fp) && header.content.is_some() && content_crc(f) == header.content
}

/// Whether the base file `fp` differs from the one `header` was written against in its mtime
/// only: same size, volume, file id and content samples.
pub fn only_mtime_differs(header: &Header, fp: &Fingerprint) -> bool {
    let b = &header.base;
    b.len == fp.len && b.volume == fp.volume && b.file_id == fp.file_id && b.samples == fp.samples
}

impl Header {
    pub(crate) fn encode(&self, version: u16) -> Vec<u8> {
        let mut b = vec![0u8; SLOT];
        let mut w = W(Vec::with_capacity(SLOT));
        w.0.extend_from_slice(&MAGIC);
        w.u16(version);
        w.u16(self.flags);
        w.u32(0);
        w.u64(self.seq);
        w.u64(self.base.len);
        w.u64(self.base.mtime_ns);
        w.u64(self.base.volume);
        w.0.extend_from_slice(&self.base.file_id);
        for i in 0..SAMPLES {
            w.u32(self.base.samples.get(i).copied().unwrap_or(0));
        }
        w.u8(u8::from(self.format == Format::Ndjson));
        // Optional since 0.2.1; older readers stop before it (the CRC covers the whole slot).
        w.u8(u8::from(self.content.is_some()));
        w.u32(self.content.unwrap_or(0));
        w.u8(u8::from(self.records.is_some()));
        w.u64(self.records.unwrap_or(0));
        let n = w.0.len().min(SLOT - 4);
        if let (Some(dst), Some(src)) = (b.get_mut(..n), w.0.get(..n)) {
            dst.copy_from_slice(src);
        }
        let crc = crc32fast::hash(b.get(..SLOT - 4).unwrap_or(&[]));
        if let Some(t) = b.get_mut(SLOT - 4..) {
            t.copy_from_slice(&crc.to_le_bytes());
        }
        b
    }

    /// The header of a slot and its version.
    fn decode(b: &[u8]) -> Option<(Self, u16)> {
        let body = b.get(..SLOT - 4)?;
        let crc = u32::from_le_bytes(b.get(SLOT - 4..SLOT)?.try_into().ok()?);
        if crc32fast::hash(body) != crc || body.get(..8)? != MAGIC {
            return None;
        }
        let mut r = R { b: body, i: 8 };
        let version = r.u16()?;
        if !(VERSION_PLAIN..=VERSION).contains(&version) {
            return None;
        }
        let flags = r.u16()?;
        r.u32()?;
        let seq = r.u64()?;
        let len = r.u64()?;
        let mtime_ns = r.u64()?;
        let volume = r.u64()?;
        let file_id: [u8; 16] = r.take(16)?.try_into().ok()?;
        let mut samples = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            samples.push(r.u32()?);
        }
        let format = if r.u8()? == 1 {
            Format::Ndjson
        } else {
            Format::Json
        };
        let content = match (r.u8(), r.u32()) {
            (Some(1), Some(c)) => Some(c),
            _ => None,
        };
        let records = match (r.u8(), r.u64()) {
            (Some(1), Some(n)) => Some(n),
            _ => None,
        };
        Some((
            Self {
                seq,
                flags,
                format,
                content,
                records,
                base: Fingerprint {
                    len,
                    mtime_ns,
                    volume,
                    file_id,
                    samples,
                },
            },
            version,
        ))
    }

    /// The valid header of a sidecar's two slots (the higher `seq` wins), its version and slot.
    fn best(data: &[u8]) -> Option<(Self, u16, usize)> {
        let slot = |i: usize| {
            data.get(i * SLOT..(i + 1) * SLOT)
                .and_then(Self::decode)
                .map(|(h, v)| (h, v, i))
        };
        match (slot(0), slot(1)) {
            (Some(a), Some(b)) => Some(if b.0.seq > a.0.seq { b } else { a }),
            (Some(h), None) | (None, Some(h)) => Some(h),
            (None, None) => None,
        }
    }
}

// ---- binary encoding ----

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u64(v.len() as u64);
        self.0.extend_from_slice(v);
    }
    fn anchor(&mut self, a: Anchor) {
        match a {
            Anchor::Orig(o) => {
                self.u8(0);
                self.u64(o);
            }
            Anchor::Add(o) => {
                self.u8(1);
                self.u64(o);
            }
            Anchor::Spill(o) => {
                self.u8(3);
                self.u64(o);
            }
            Anchor::End => {
                self.u8(2);
                self.u64(0);
            }
        }
    }
    fn piece(&mut self, p: &Piece) {
        self.u8(match p.buf {
            Buf::Orig => 0,
            Buf::Add => 1,
            Buf::Spill => 2,
        });
        self.u64(p.start);
        self.u64(p.len);
    }
    fn pieces(&mut self, v: &[Piece]) {
        self.u64(v.len() as u64);
        for p in v {
            self.piece(p);
        }
    }
    fn cid(&mut self, c: ContainerId) {
        let (t, v) = match c {
            ContainerId::Root => (0, 0),
            ContainerId::Base(o) => (1, o),
            ContainerId::Overlay(k) => (2, u64::from(k)),
            // A committed overlay never goes into the sidecar (it lives only for the session).
            ContainerId::Frozen(k) => (3, u64::from(k)),
        };
        self.u8(t);
        self.u64(v);
    }
    fn overlay(&mut self, o: &OverlayContainer) {
        self.anchor(o.start);
        self.anchor(o.last);
        self.u8(match o.kind {
            ContainerKind::Object => 0,
            ContainerKind::Array => 1,
            ContainerKind::Root => 2,
        });
        self.u64(o.child_count);
        self.u64(o.checkpoints.len() as u64);
        for (a, ord) in &o.checkpoints {
            self.anchor(*a);
            self.u64(*ord);
        }
    }
    fn snapshot(&mut self, s: &Snapshot) {
        self.u64(s.base_len);
        self.pieces(&s.pieces);
        self.u64(s.deltas.len() as u64);
        for d in &s.deltas {
            self.delta(d);
        }
        self.u64(s.extras.len() as u64);
        for e in &s.extras {
            self.extra(e);
        }
        self.u64(s.overlays.len() as u64);
        for o in &s.overlays {
            self.overlay(o);
        }
        self.u64(s.baseline);
    }
    fn shift(&mut self, s: &ShiftPlan) {
        self.u64(s.p);
        self.u64(s.old_len);
        self.u64(s.new_len);
        self.u64(s.chunk);
        self.pieces(&s.pieces);
    }
    fn step(&mut self, s: &Step) {
        self.u64(s.t0);
        self.u64(s.t1);
        self.u8(s.slot.unwrap_or(u8::MAX));
    }
    fn intent(&mut self, i: &Intent) {
        self.u64(i.id);
        self.u64(i.len_before);
        self.u64(i.len_after);
        self.u64(i.blocks.len() as u64);
        for b in &i.blocks {
            self.u64(b.off);
            self.bytes(&b.pre);
            self.u32(b.post_crc);
        }
    }
    fn delta(&mut self, d: &ChildDelta) {
        self.cid(d.container);
        self.anchor(d.at);
        self.u8(u8::from(d.inclusive));
        self.i64(d.delta);
    }
    fn extra(&mut self, e: &ExtraCheckpoint) {
        self.cid(e.container);
        self.anchor(e.at);
        self.i64(e.base_ordinal);
    }
    fn path(&mut self, p: &[u64]) {
        self.u64(p.len() as u64);
        for &x in p {
            self.u64(x);
        }
    }
    fn splice(&mut self, s: &Splice) {
        self.u64(s.at);
        self.pieces(&s.removed);
        self.pieces(&s.inserted);
    }
    fn rows(&mut self, r: &RowSplice) {
        self.path(&r.parent);
        self.u64(r.at);
        self.u64(r.removed);
        self.u64(r.inserted);
        match &r.collapse {
            Some(p) => {
                self.u8(1);
                self.path(p);
            }
            None => self.u8(0),
        }
    }
    /// `K_TXN`: one splice, one row splice.
    fn txn(&mut self, t: &Txn) {
        self.u64(t.seq);
        if let Some(s) = t.splices.first() {
            self.splice(s);
        }
        self.facts(t);
        if let Some(r) = t.rows.first() {
            self.rows(r);
        }
        self.bytes(t.label.as_bytes());
    }
    /// `K_BATCH`: the splices and row splices in the order of application.
    fn batch(&mut self, t: &Txn) {
        self.u64(t.seq);
        self.u64(t.splices.len() as u64);
        for s in &t.splices {
            self.splice(s);
        }
        self.facts(t);
        self.u64(t.rows.len() as u64);
        for r in &t.rows {
            self.rows(r);
        }
        self.bytes(t.label.as_bytes());
    }
    fn facts(&mut self, t: &Txn) {
        self.u64(t.reanchored.len() as u64);
        for (i, a, b) in &t.reanchored {
            self.u32(*i);
            self.delta(a);
            self.delta(b);
        }
        self.u64(t.extras_removed.len() as u64);
        for (i, e) in &t.extras_removed {
            self.u32(*i);
            self.extra(e);
        }
        self.u64(t.deltas.len() as u64);
        for d in &t.deltas {
            self.delta(d);
        }
        self.u64(t.extras.len() as u64);
        for e in &t.extras {
            self.extra(e);
        }
        self.u64(t.overlays.len() as u64);
        for o in &t.overlays {
            self.overlay(o);
        }
    }
}

struct R<'a> {
    b: &'a [u8],
    i: usize,
}

impl R<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn len(&mut self) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        // No length may exceed the remaining bytes (a corrupt record must not allocate).
        (n <= self.b.len().saturating_sub(self.i)).then_some(n)
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.len()?;
        Some(self.take(n)?.to_vec())
    }
    fn anchor(&mut self) -> Option<Anchor> {
        let t = self.u8()?;
        let v = self.u64()?;
        match t {
            0 => Some(Anchor::Orig(v)),
            1 => Some(Anchor::Add(v)),
            2 => Some(Anchor::End),
            3 => Some(Anchor::Spill(v)),
            _ => None,
        }
    }
    fn piece(&mut self) -> Option<Piece> {
        let buf = match self.u8()? {
            1 => Buf::Add,
            2 => Buf::Spill,
            _ => Buf::Orig,
        };
        Some(Piece {
            buf,
            start: self.u64()?,
            len: self.u64()?,
        })
    }
    fn vec<T>(&mut self, mut f: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let n = self.len()?;
        let mut v = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            v.push(f(self)?);
        }
        Some(v)
    }
    fn cid(&mut self) -> Option<ContainerId> {
        let t = self.u8()?;
        let v = self.u64()?;
        match t {
            0 => Some(ContainerId::Root),
            1 => Some(ContainerId::Base(v)),
            2 => Some(ContainerId::Overlay(u32::try_from(v).ok()?)),
            _ => None,
        }
    }
    fn overlay(&mut self) -> Option<OverlayContainer> {
        let start = self.anchor()?;
        let last = self.anchor()?;
        let kind = match self.u8()? {
            0 => ContainerKind::Object,
            1 => ContainerKind::Array,
            _ => ContainerKind::Root,
        };
        let child_count = self.u64()?;
        let checkpoints = self.vec(|r| Some((r.anchor()?, r.u64()?)))?;
        Some(OverlayContainer {
            start,
            last,
            kind,
            child_count,
            checkpoints,
        })
    }
    fn snapshot(&mut self) -> Option<Snapshot> {
        Some(Snapshot {
            base_len: self.u64()?,
            pieces: self.vec(|r| r.piece())?,
            deltas: self.vec(|r| r.delta())?,
            extras: self.vec(|r| r.extra())?,
            overlays: self.vec(|r| r.overlay())?,
            baseline: self.u64()?,
        })
    }
    fn shift(&mut self) -> Option<ShiftPlan> {
        Some(ShiftPlan {
            p: self.u64()?,
            old_len: self.u64()?,
            new_len: self.u64()?,
            chunk: self.u64()?,
            pieces: self.vec(|r| r.piece())?,
        })
    }
    fn step(&mut self) -> Option<Step> {
        let t0 = self.u64()?;
        let t1 = self.u64()?;
        let slot = self.u8()?;
        Some(Step {
            t0,
            t1,
            slot: (slot != u8::MAX).then_some(slot),
        })
    }
    fn intent(&mut self) -> Option<Intent> {
        Some(Intent {
            id: self.u64()?,
            len_before: self.u64()?,
            len_after: self.u64()?,
            blocks: self.vec(|r| {
                Some(Block {
                    off: r.u64()?,
                    pre: r.bytes()?,
                    post_crc: r.u32()?,
                })
            })?,
        })
    }
    fn delta(&mut self) -> Option<ChildDelta> {
        Some(ChildDelta {
            container: self.cid()?,
            at: self.anchor()?,
            inclusive: self.u8()? == 1,
            delta: self.i64()?,
        })
    }
    fn extra(&mut self) -> Option<ExtraCheckpoint> {
        Some(ExtraCheckpoint {
            container: self.cid()?,
            at: self.anchor()?,
            base_ordinal: self.i64()?,
        })
    }
    fn path(&mut self) -> Option<Vec<u64>> {
        self.vec(|r| r.u64())
    }
    fn splice(&mut self) -> Option<Splice> {
        Some(Splice {
            at: self.u64()?,
            removed: self.vec(|r| r.piece())?,
            inserted: self.vec(|r| r.piece())?,
        })
    }
    fn rows(&mut self) -> Option<RowSplice> {
        Some(RowSplice {
            parent: self.path()?,
            at: self.u64()?,
            removed: self.u64()?,
            inserted: self.u64()?,
            collapse: match self.u8()? {
                1 => Some(self.path()?),
                _ => None,
            },
        })
    }
    /// `K_TXN` (`batch: false`) or `K_BATCH`.
    fn txn(&mut self, batch: bool) -> Option<Txn> {
        let seq = self.u64()?;
        let splices = if batch {
            self.vec(|r| r.splice())?
        } else {
            vec![self.splice()?]
        };
        let reanchored = self.vec(|r| Some((r.u32()?, r.delta()?, r.delta()?)))?;
        let extras_removed = self.vec(|r| Some((r.u32()?, r.extra()?)))?;
        let deltas = self.vec(|r| r.delta())?;
        let extras = self.vec(|r| r.extra())?;
        let overlays = self.vec(|r| r.overlay())?;
        let rows = if batch {
            self.vec(|r| r.rows())?
        } else {
            vec![self.rows()?]
        };
        let label = String::from_utf8(self.bytes()?).ok()?;
        Some(Txn {
            seq,
            splices,
            reanchored,
            extras_removed,
            // Committed facts live only for the session: they don't exist on replay.
            committed_reanchored: Vec::new(),
            committed_extras_removed: Vec::new(),
            deltas,
            extras,
            overlays,
            rows,
            label,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    Add {
        off: u64,
        bytes: Vec<u8>,
    },
    Txn(Box<Txn>),
    /// A text edit: `bytes` were appended to the add buffer at `off` and replaced logical
    /// `[at, at + remove)`.
    Text {
        off: u64,
        at: u64,
        remove: u64,
        bytes: Vec<u8>,
        group: Group,
    },
    /// Leading bytes of the next `Text` (`off`: where they go in the add buffer): an insert
    /// too big for one record is split over several.
    TextPart {
        off: u64,
        bytes: Vec<u8>,
    },
    /// A text edit with spilled bytes: logical `[at, at + remove)` became spill-file
    /// `[start, start + len)` (CRC `crc`) of the file at `path`.
    Spill {
        path: PathBuf,
        at: u64,
        remove: u64,
        start: u64,
        len: u64,
        crc: u32,
    },
    Undo(u64),
    Redo(u64),
    /// The next step's sequence number (the first record of a journal started after earlier
    /// steps).
    Seq(u64),
    /// The spill file and the spans of it (start, len, CRC32) later transactions refer to.
    SpillFile {
        path: PathBuf,
        spans: Vec<(u64, u64, u32)>,
    },
    /// Pending state that remained after a commit (E2).
    Snapshot(Box<Snapshot>),
    /// Intent of an in-place write, with the pre-images (E2). Only remains here after an
    /// interrupted write.
    Intent(Box<Intent>),
    /// Tail-shift plan (E3, class C); the sidecar is deleted on completion.
    Shift(Box<ShiftPlan>),
    /// One tail-shift step (journaled before writing the .json).
    Step(Step),
    /// Commit point of the reflink swap (E3): the finished `.jvnew` (this many bytes) replaces the
    /// .json.
    Replace(u64),
}

fn encode_record(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 9);
    out.extend_from_slice(
        &u32::try_from(payload.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.push(kind);
    out.extend_from_slice(payload);
    let mut h = crc32fast::Hasher::new();
    h.update(&[kind]);
    h.update(payload);
    out.extend_from_slice(&h.finalize().to_le_bytes());
    out
}

impl Record {
    /// The add-buffer bytes the record appends (`K_ADD`, `K_TEXT`).
    pub fn add_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Add { bytes, .. } | Self::Text { bytes, .. } | Self::TextPart { bytes, .. } => {
                Some(bytes)
            }
            _ => None,
        }
    }
}

fn decode_record(kind: u8, p: &[u8]) -> Option<Record> {
    let mut r = R { b: p, i: 0 };
    let rec = match kind {
        K_ADD => Record::Add {
            off: r.u64()?,
            bytes: r.bytes()?,
        },
        K_TXN => Record::Txn(Box::new(r.txn(false)?)),
        K_BATCH => Record::Txn(Box::new(r.txn(true)?)),
        K_TEXT => Record::Text {
            off: r.u64()?,
            at: r.u64()?,
            remove: r.u64()?,
            group: match r.u8()? {
                0 => Group::New,
                1 => Group::Typing(r.u64()?),
                _ => return None,
            },
            bytes: r.bytes()?,
        },
        K_TEXT_PART => Record::TextPart {
            off: r.u64()?,
            bytes: r.bytes()?,
        },
        K_SPILL => Record::Spill {
            path: PathBuf::from(String::from_utf8(r.bytes()?).ok()?),
            at: r.u64()?,
            remove: r.u64()?,
            start: r.u64()?,
            len: r.u64()?,
            crc: u32::try_from(r.u64()?).ok()?,
        },
        K_UNDO => Record::Undo(r.u64()?),
        K_REDO => Record::Redo(r.u64()?),
        K_SEQ => Record::Seq(r.u64()?),
        K_SPILL_FILE => {
            let path = PathBuf::from(String::from_utf8(r.bytes()?).ok()?);
            let n = r.u64()?;
            let mut spans = Vec::new();
            for _ in 0..n {
                spans.push((r.u64()?, r.u64()?, r.u32()?));
            }
            Record::SpillFile { path, spans }
        }
        K_SNAPSHOT => Record::Snapshot(Box::new(r.snapshot()?)),
        K_INTENT => Record::Intent(Box::new(r.intent()?)),
        K_SHIFT => Record::Shift(Box::new(r.shift()?)),
        K_STEP => Record::Step(r.step()?),
        K_REPLACE => Record::Replace(r.u64()?),
        _ => return None,
    };
    (r.i == p.len()).then_some(rec)
}

/// A loaded sidecar: the header, the intact records and the end of the last intact record.
#[derive(Debug)]
pub struct Loaded {
    pub header: Header,
    /// 2, or 3 if it may contain `K_BATCH` records.
    pub version: u16,
    pub records: Vec<Record>,
    /// End (byte offset) of each record; on partial replay we truncate here.
    pub ends: Vec<u64>,
    pub valid_end: u64,
    /// The tail was corrupt or truncated (power loss / crash during a write).
    pub torn: bool,
    /// Records the header counts but the file no longer has (cut at a record boundary).
    pub missing: u64,
    /// It ends inside the second header slot (an interrupted copy): it was cut short, not
    /// corrupted in place. Implies `torn`.
    pub short: bool,
}

/// Read a sidecar; `Ok(None)` if there is no valid header.
pub fn read(path: &Path) -> io::Result<Option<Loaded>> {
    let mut f = File::open(path)?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    let Some((header, version, _)) = Header::best(&data) else {
        return Ok(None);
    };
    let mut records = Vec::new();
    let mut ends = Vec::new();
    let mut i = RECORDS_AT as usize;
    // Shorter than the two header slots (an interrupted copy): whatever records it had are gone —
    // damaged, not "nothing to replay".
    let short = data.len() < RECORDS_AT as usize;
    let mut torn = short;
    while i < data.len() {
        let rec = (|| {
            let len = u32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?);
            if len > MAX_RECORD {
                return None;
            }
            let len = len as usize;
            let kind = *data.get(i + 4)?;
            let payload = data.get(i + 5..i + 5 + len)?;
            let crc = u32::from_le_bytes(data.get(i + 5 + len..i + 9 + len)?.try_into().ok()?);
            let mut h = crc32fast::Hasher::new();
            h.update(&[kind]);
            h.update(payload);
            if h.finalize() != crc {
                return None;
            }
            Some((decode_record(kind, payload)?, 9 + len))
        })();
        match rec {
            Some((r, n)) => {
                records.push(r);
                i += n;
                ends.push(i as u64);
            }
            None => {
                torn = true;
                break;
            }
        }
    }
    let missing = header
        .records
        .map_or(0, |n| n.saturating_sub(records.len() as u64));
    Ok(Some(Loaded {
        header,
        version,
        records,
        ends,
        valid_end: i.min(data.len()).max(RECORDS_AT as usize) as u64,
        torn,
        missing,
        short,
    }))
}

/// Whether the journal ever held a modification (a transaction or a remaining snapshot). One
/// with only add-buffer bytes, or nothing at all, is not "everything undone": it lost its
/// records.
pub fn has_history(records: &[Record]) -> bool {
    records.iter().any(|r| {
        matches!(
            r,
            Record::Txn(_) | Record::Text { .. } | Record::Spill { .. } | Record::Snapshot(_)
        )
    })
}

/// Number of whole records in `file` between the header slots and `end`.
fn count_records(file: &mut File, end: u64) -> io::Result<u64> {
    let (mut at, mut n) = (RECORDS_AT, 0u64);
    let mut len = [0u8; 4];
    while at + 9 <= end {
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut len)?;
        let next = at + 9 + u64::from(u32::from_le_bytes(len));
        if next > end {
            break;
        }
        at = next;
        n += 1;
    }
    Ok(n)
}

/// Apply the records to a fresh `EditMap`. Stops at the first record that does not fit and
/// returns how many went through (the rest are to be dropped; the file is to be truncated
/// there).
pub fn replay(map: &mut EditMap, records: &[Record]) -> (usize, Option<String>) {
    replay_with(map, records, None)
}

/// The spill file beside `base` (`<base>.jvspill`).
pub fn spill_path_for(base: &Path) -> PathBuf {
    let mut p = base.as_os_str().to_owned();
    p.push(".jvspill");
    PathBuf::from(p)
}

/// [`replay`] for the document at `base`: a spill file the journal names under another
/// spelling of the same path, or at a place it is no longer at (the document was moved or
/// renamed together with its sidecar and spill file), is read from beside `base`. The span
/// CRCs still decide whether its bytes are the right ones.
pub fn replay_beside(
    map: &mut EditMap,
    records: &[Record],
    base: &Path,
) -> (usize, Option<String>) {
    replay_with(map, records, Some(&spill_path_for(base)))
}

/// Where a spill file the journal names at `recorded` is read from, and whether it is
/// borrowed (not beside the document: never deleted from here). The one beside the document
/// wins when it exists (the document was moved or renamed with it; or the journal spells the
/// path differently); otherwise the recorded one (moved without it). The span CRCs decide
/// whether its bytes are the right ones.
fn spill_at(recorded: &Path, own: Option<&Path>) -> (PathBuf, bool) {
    match own {
        Some(own) if own.exists() || super::map::same_file(recorded, own) => {
            (own.to_path_buf(), false)
        }
        Some(_) => (recorded.to_path_buf(), true),
        None => (recorded.to_path_buf(), false),
    }
}

/// Attaches (and checks, `attach`) the spill file a record names at `recorded`, first the one
/// [`spill_at`] picks. When the right bytes turn out to be in a spill file elsewhere (the
/// document was moved without its own, or a stale one is beside it), that file is copied
/// beside the document and used from there: later Format Document runs append to it, and the
/// copy does not depend on whoever owns the old place. Only if the copy fails is the file
/// elsewhere used as it is (borrowed: never written or deleted from here).
fn with_spill(
    map: &mut EditMap,
    recorded: &Path,
    own: Option<&Path>,
    attach: impl Fn(&mut EditMap, &Path, bool) -> Result<(), String>,
) -> Result<(), String> {
    let (file, borrowed) = spill_at(recorded, own);
    if map.spill.is_some() {
        return attach(map, &file, borrowed);
    }
    let r = attach(map, &file, borrowed);
    let elsewhere =
        borrowed || (r.is_err() && recorded.exists() && !super::map::same_file(recorded, &file));
    let Some(own) = own else {
        return r;
    };
    if !elsewhere {
        return r;
    }
    map.detach_spill();
    if std::fs::copy(recorded, own).is_ok() {
        if attach(map, own, false).is_ok() {
            return Ok(());
        }
        map.detach_spill();
        let _ = std::fs::remove_file(own);
    }
    attach(map, recorded, true)
}

fn replay_with(
    map: &mut EditMap,
    records: &[Record],
    own: Option<&Path>,
) -> (usize, Option<String>) {
    // The parts of a big text edit, until its `Text` record (one `n` covers them all: a cut
    // inside the run drops the whole edit).
    let mut staged: Vec<u8> = Vec::new();
    let mut run_start = 0usize;
    for (n, r) in records.iter().enumerate() {
        if !staged.is_empty() && !matches!(r, Record::TextPart { .. } | Record::Text { .. }) {
            return (run_start, Some("a split text edit is incomplete".into()));
        }
        let res = match r {
            Record::Add { off, bytes } => {
                if *off == map.add.len() as u64 {
                    map.push_add(bytes);
                    Ok(())
                } else {
                    Err(format!(
                        "add buffer offset mismatch ({off} ≠ {})",
                        map.add.len()
                    ))
                }
            }
            Record::Txn(t) => map.replay((**t).clone()),
            Record::TextPart { off, bytes } => {
                if staged.is_empty() {
                    run_start = n;
                }
                if *off == map.add.len() as u64 + staged.len() as u64 {
                    staged.extend_from_slice(bytes);
                    Ok(())
                } else {
                    Err(format!(
                        "add buffer offset mismatch ({off} ≠ {})",
                        map.add.len() + staged.len()
                    ))
                }
            }
            Record::Text {
                off,
                at,
                remove,
                bytes,
                group,
            } => {
                if *off == map.add.len() as u64 {
                    let r = if staged.is_empty() {
                        map.splice_text(*at, *remove, bytes, *group)
                    } else {
                        let mut all = std::mem::take(&mut staged);
                        all.extend_from_slice(bytes);
                        map.splice_text(*at, *remove, &all, *group)
                    };
                    r.map(|_| ()).map_err(|e| e.to_string())
                } else {
                    Err(format!(
                        "add buffer offset mismatch ({off} ≠ {})",
                        map.add.len()
                    ))
                }
            }
            Record::Spill {
                path,
                at,
                remove,
                start,
                len,
                crc,
            } => with_spill(map, path, own, |map, file, borrowed| {
                map.attach_existing_spill(file, borrowed)
                    .map_err(|e| format!("the spill file cannot be opened: {e}"))?;
                let f = map.spill.as_ref().ok_or("no spill file")?;
                // A short or changed spill file: the record is torn, not wrong bytes.
                match f.crc_of(*start, *len) {
                    Ok(c) if c == *crc => Ok(()),
                    _ => Err("the spill file does not hold the edit's bytes".to_owned()),
                }
            })
            .and_then(|()| {
                map.splice_spill(*at, *remove, &EditMap::spill_span(*start, *len, *crc))
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }),
            Record::Undo(seq) => match map.applied().last() {
                Some(t) if t.seq == *seq => {
                    map.undo();
                    Ok(())
                }
                _ => Err(format!(
                    "the undo ({seq}) does not refer to the latest transaction"
                )),
            },
            Record::Redo(seq) => match map.redo() {
                Some(t) if t.seq == *seq => Ok(()),
                _ => Err(format!("the redo ({seq}) does not match")),
            },
            Record::Seq(n) => {
                map.start_seq_at(*n);
                Ok(())
            }
            Record::SpillFile { path, spans } => {
                with_spill(map, path, own, |map, file, borrowed| {
                    map.adopt_spill_spans(file, borrowed, spans)
                })
            }
            Record::Snapshot(s) => map.load_snapshot(s),
            Record::Intent(_) => {
                Err("interrupted in-place write — it must be recovered first".into())
            }
            Record::Shift(_) | Record::Step(_) => {
                Err("interrupted tail shift — it must be finished first".into())
            }
            Record::Replace(_) => {
                Err("interrupted reflink swap — it must be finished first".into())
            }
        };
        if let Err(e) = res {
            return (if staged.is_empty() { n } else { run_start }, Some(e));
        }
    }
    if !staged.is_empty() {
        return (run_start, Some("a split text edit is incomplete".into()));
    }
    (records.len(), None)
}

/// Offset after the first `n` records (truncate here if only that many fit).
pub fn end_of(loaded: &Loaded, n: usize) -> u64 {
    n.checked_sub(1)
        .and_then(|i| loaded.ends.get(i).copied())
        .unwrap_or(RECORDS_AT)
}

/// Writable sidecar.
pub struct SidecarWriter {
    file: File,
    path: PathBuf,
    /// This many add-buffer bytes are already in the journal.
    add_logged: u64,
    /// Version in the header (`VERSION_PLAIN` until the first batch).
    version: u16,
    /// The current header and its slot (0 or 1).
    header: Option<(Header, usize)>,
    /// Records in the journal (goes into the header after each logged record).
    count: u64,
    /// Created and never made durable yet: nothing of it survives a power loss, so ordering
    /// flushes are pointless; the first durability point flushes the file and its directory
    /// entry. Keeps the first keystroke free of fsyncs.
    fresh: std::cell::Cell<bool>,
    /// End of the journal (where the next record goes).
    end: u64,
    /// Records and header marks are written by this thread ([`Self::background`]).
    bg: Option<Background>,
    /// The journal names the spill file ([`Self::name_spill`] or a `K_SPILL` record): a
    /// transaction with spilled pieces can be logged.
    spill_named: bool,
}

impl SidecarWriter {
    /// New sidecar (overwrites the old one): header A + empty B slot, flush.
    pub fn create(path: &Path, header: &Header) -> io::Result<Self> {
        Self::create_with(path, header, false)
    }

    /// New sidecar where none exists (`AlreadyExists` otherwise).
    pub fn create_new(path: &Path, header: &Header) -> io::Result<Self> {
        Self::create_with(path, header, true)
    }

    fn create_with(path: &Path, header: &Header, new: bool) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut o = OpenOptions::new();
        o.read(true).write(true);
        if new {
            o.create_new(true);
        } else {
            o.create(true).truncate(true);
        }
        let mut file = o.open(path)?;
        let header = Header {
            records: Some(0),
            ..header.clone()
        };
        file.write_all(&header.encode(VERSION_PLAIN))?;
        file.write_all(&[0u8; SLOT])?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            add_logged: 0,
            version: VERSION_PLAIN,
            header: Some((header, 0)),
            count: 0,
            fresh: std::cell::Cell::new(true),
            end: RECORDS_AT,
            bg: None,
            spill_named: false,
        })
    }

    /// Continue an existing sidecar after the last intact record (the corrupt tail is cut off).
    pub fn resume(path: &Path, valid_end: u64, add_logged: u64) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let current = Self::header_of(&mut file)?;
        let version = current.as_ref().map_or(VERSION_PLAIN, |h| h.1);
        file.set_len(valid_end)?;
        let count = count_records(&mut file, valid_end)?;
        file.seek(SeekFrom::Start(valid_end))?;
        let mut w = Self {
            file,
            path: path.to_path_buf(),
            add_logged,
            version,
            header: current.map(|(h, _, slot)| (h, slot)),
            count,
            fresh: std::cell::Cell::new(false),
            end: valid_end,
            bg: None,
            spill_named: false,
        };
        // A cut tail (or an older sidecar without a count): the header states what is left.
        if w.header
            .as_ref()
            .is_some_and(|(h, _)| h.records != Some(count))
        {
            w.mark()?;
            w.file.sync_data()?;
        }
        Ok(w)
    }

    /// From now on records and header marks are written on a thread of their own: a logging
    /// call only queues them, so a slow disk (or a virus scanner) never stalls the caller. The
    /// durability points and every call that reads the file wait for the queue first; a write
    /// error comes back from the next call.
    pub fn background(&mut self) -> io::Result<()> {
        if self.bg.is_none() {
            self.bg = Some(Background::start(self.file.try_clone()?)?);
        }
        Ok(())
    }

    /// Positioned write, queued in background mode.
    fn write_at(&mut self, off: u64, bytes: Vec<u8>) -> io::Result<()> {
        match &self.bg {
            Some(bg) => bg.send(off, bytes),
            None => write_all_at(&self.file, &bytes, off),
        }
    }

    /// Waits for the queued writes (before the file is read by its path).
    pub fn settle(&self) -> io::Result<()> {
        self.drain()
    }

    /// The queued writes are done (nothing queued without [`Self::background`]).
    fn drain(&self) -> io::Result<()> {
        self.bg.as_ref().map_or(Ok(()), Background::drain)
    }

    /// Writes the record count into the header (the other slot, so the previous header stays
    /// intact until this one is complete). Not flushed: it travels with the record it counts.
    fn mark(&mut self) -> io::Result<()> {
        let Some((h, slot)) = &self.header else {
            return Ok(());
        };
        let next = Header {
            seq: h.seq + 1,
            records: Some(self.count),
            ..h.clone()
        };
        let other = 1 - *slot;
        let bytes = next.encode(self.version);
        self.header = Some((next, other));
        self.write_at((other * SLOT) as u64, bytes)
    }

    /// The valid header of the file and its version (the position is left at the slots' end).
    fn header_of(file: &mut File) -> io::Result<Option<(Header, u16, usize)>> {
        let mut slots = Vec::with_capacity(2 * SLOT);
        file.seek(SeekFrom::Start(0))?;
        (&mut *file).take(2 * SLOT as u64).read_to_end(&mut slots)?;
        Ok(Header::best(&slots))
    }

    /// Raise the header version before the first record that needs it (`K_BATCH`: 3, `K_TEXT`:
    /// 4; new slot, flushed): an older build then refuses the journal instead of cutting it at the
    /// unknown record.
    fn require(&mut self, version: u16) -> io::Result<()> {
        if self.version >= version {
            return Ok(());
        }
        self.drain()?;
        let header = Self::header_of(&mut self.file)?;
        let Some((mut h, _, _)) = header else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the sidecar header is unreadable",
            ));
        };
        h.seq += 1;
        self.version = version;
        self.update_header(&h)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn put(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let rec = encode_record(kind, payload);
        let len = rec.len() as u64;
        self.write_at(self.end, rec)?;
        self.end += len;
        self.count += 1;
        Ok(())
    }

    /// The not-yet-journaled part of the add buffer (in records of at most 32 MiB) + the
    /// transaction (`K_TXN`, or `K_BATCH` for several splices). Survives a process crash (OS
    /// cache); [`Self::sync`] (Ctrl+S) protects against power loss.
    pub fn log_txn(&mut self, add: &[u8], t: &Txn) -> io::Result<()> {
        if t.splices
            .iter()
            .flat_map(|s| s.removed.iter().chain(&s.inserted))
            .any(|p| p.buf == Buf::Spill)
            && !self.spill_named
        {
            return Err(io::Error::other(
                "the journal does not name the spill file yet (name_spill)",
            ));
        }
        if t.is_batch() {
            self.require(VERSION_BATCH)?;
        }
        let from = usize::try_from(self.add_logged).unwrap_or(usize::MAX);
        if let Some(new) = add.get(from..) {
            for chunk in new.chunks(ADD_CHUNK) {
                let mut w = W(Vec::with_capacity(chunk.len() + 16));
                w.u64(self.add_logged);
                w.bytes(chunk);
                self.put(K_ADD, &w.0)?;
                self.add_logged += chunk.len() as u64;
            }
        }
        let mut w = W(Vec::new());
        if t.is_batch() {
            w.batch(t);
            self.put(K_BATCH, &w.0)?;
        } else {
            w.txn(t);
            self.put(K_TXN, &w.0)?;
        }
        self.mark()
    }

    /// A text edit just made with [`EditMap::splice_text`]: its `inserted` bytes are the end of
    /// `add`. Earlier unjournaled add bytes go first (`K_ADD`), then a `K_TEXT` record that
    /// carries the new bytes itself.
    pub fn log_text(
        &mut self,
        add: &[u8],
        at: u64,
        remove: u64,
        inserted: u64,
        group: Group,
    ) -> io::Result<()> {
        let big = inserted > ADD_CHUNK as u64;
        self.require(if big { VERSION_SPILL } else { VERSION_TEXT })?;
        let split = (add.len() as u64).saturating_sub(inserted);
        let from = usize::try_from(self.add_logged).unwrap_or(usize::MAX);
        let split_ix = usize::try_from(split).unwrap_or(usize::MAX);
        if let Some(new) = add.get(from..split_ix) {
            for chunk in new.chunks(ADD_CHUNK) {
                let mut w = W(Vec::with_capacity(chunk.len() + 16));
                w.u64(self.add_logged);
                w.bytes(chunk);
                self.put(K_ADD, &w.0)?;
                self.add_logged += chunk.len() as u64;
            }
        }
        let mut bytes = add.get(split_ix..).unwrap_or(&[]);
        // A record holds at most 64 MiB: the leading bytes of a bigger insert go first.
        let start = self.add_logged;
        while bytes.len() > ADD_CHUNK {
            let (head, rest) = bytes.split_at(ADD_CHUNK);
            let mut w = W(Vec::with_capacity(head.len() + 16));
            w.u64(self.add_logged);
            w.bytes(head);
            self.put(K_TEXT_PART, &w.0)?;
            self.add_logged += head.len() as u64;
            bytes = rest;
        }
        let mut w = W(Vec::with_capacity(bytes.len() + 48));
        w.u64(start);
        w.u64(at);
        w.u64(remove);
        match group {
            Group::New => w.u8(0),
            Group::Typing(g) => {
                w.u8(1);
                w.u64(g);
            }
        }
        w.bytes(bytes);
        self.put(K_TEXT, &w.0)?;
        self.add_logged += bytes.len() as u64;
        self.mark()
    }

    /// A text edit made with [`EditMap::splice_spill`]: only the reference goes into the
    /// journal (the bytes are in the spill file, written before this record).
    pub fn log_spill(
        &mut self,
        path: &Path,
        at: u64,
        remove: u64,
        span: &super::map::SpillSpan,
    ) -> io::Result<()> {
        self.require(VERSION_SPILL)?;
        let p = path
            .to_str()
            .ok_or_else(|| io::Error::other("the spill path is not valid UTF-8"))?;
        let mut w = W(Vec::with_capacity(p.len() + 48));
        w.bytes(p.as_bytes());
        w.u64(at);
        w.u64(remove);
        w.u64(span.start);
        w.u64(span.len);
        w.u64(u64::from(span.crc));
        self.put(K_SPILL, &w.0)?;
        // It attaches the spill file and checks its span: later transactions can refer to it.
        self.spill_named = true;
        self.mark()
    }

    /// Names the spill file and its spans (`K_SPILL_FILE`), once, before a transaction with
    /// spilled pieces.
    pub fn name_spill(&mut self, path: &Path, spans: &[(u64, u64, u32)]) -> io::Result<()> {
        if self.spill_named {
            return Ok(());
        }
        self.require(VERSION_SPILL_FILE)?;
        let p = path
            .to_str()
            .ok_or_else(|| io::Error::other("the spill path is not valid UTF-8"))?;
        let mut w = W(Vec::with_capacity(p.len() + 16 + spans.len() * 20));
        w.bytes(p.as_bytes());
        w.u64(spans.len() as u64);
        for &(start, len, crc) in spans {
            w.u64(start);
            w.u64(len);
            w.u32(crc);
        }
        self.put(K_SPILL_FILE, &w.0)?;
        self.spill_named = true;
        self.mark()
    }

    pub fn log_undo(&mut self, seq: u64) -> io::Result<()> {
        self.put(K_UNDO, &seq.to_le_bytes())?;
        self.mark()
    }

    /// The next step's sequence number, first thing in a journal started after earlier steps
    /// (nothing is written for 1, which a replay starts at anyway).
    pub fn log_seq(&mut self, next: u64) -> io::Result<()> {
        if next <= 1 {
            return Ok(());
        }
        self.require(VERSION_SEQ)?;
        self.put(K_SEQ, &next.to_le_bytes())?;
        self.mark()
    }

    pub fn log_redo(&mut self, seq: u64) -> io::Result<()> {
        self.put(K_REDO, &seq.to_le_bytes())?;
        self.mark()
    }

    /// In-place write intent + flush. Returns the record's START (truncate here on abort).
    pub fn log_intent(&mut self, i: &Intent) -> io::Result<u64> {
        let at = self.end;
        let mut w = W(Vec::new());
        w.intent(i);
        self.put(K_INTENT, &w.0)?;
        self.mark()?;
        self.durable()?;
        Ok(at)
    }

    /// Tail-shift plan + flush (E3).
    pub fn log_shift(&mut self, s: &ShiftPlan) -> io::Result<()> {
        let mut w = W(Vec::new());
        w.shift(s);
        self.put(K_SHIFT, &w.0)?;
        self.mark()?;
        self.durable()
    }

    /// One tail-shift step + flush (BEFORE writing the .json).
    pub fn log_step(&mut self, s: &Step) -> io::Result<()> {
        let mut w = W(Vec::new());
        w.step(s);
        self.put(K_STEP, &w.0)?;
        self.mark()?;
        self.durable()
    }

    /// Commit point of the reflink swap + flush (E3): from here on `.jvnew` is the document.
    pub fn log_replace(&mut self, new_len: u64) -> io::Result<()> {
        self.put(K_REPLACE, &new_len.to_le_bytes())?;
        self.mark()?;
        self.durable()
    }

    /// Truncate the journal (removes a withdrawn intent).
    pub fn truncate_to(&mut self, end: u64) -> io::Result<()> {
        self.drain()?;
        self.file.set_len(end)?;
        self.count = count_records(&mut self.file, end)?;
        self.end = end;
        self.mark()?;
        self.durable()
    }

    /// New header into the OTHER slot (the old one stays intact until the new one is durable).
    pub fn update_header(&mut self, header: &Header) -> io::Result<()> {
        // The slot NOT holding the current header (`create` writes slot A whatever the seq).
        let current = match &self.header {
            Some((h, slot)) => Some((h.seq, *slot)),
            None => {
                self.drain()?;
                Self::header_of(&mut self.file)?.map(|(h, _, slot)| (h.seq, slot))
            }
        };
        let slot = match current {
            Some((_, 0)) => 1,
            Some(_) => 0,
            None => (header.seq % 2) as usize,
        };
        // The count marks advance the sequence too: the caller's copy may be behind.
        let header = Header {
            seq: header.seq.max(current.map_or(0, |c| c.0 + 1)),
            records: Some(self.count),
            ..header.clone()
        };
        self.write_at((slot * SLOT) as u64, header.encode(self.version))?;
        self.header = Some((header, slot));
        // Ordering point: the old slot stays valid until this one is on disk.
        if !self.fresh.get() {
            self.drain()?;
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// Atomic replace: new sidecar (header + full add buffer + snapshot) into `.tmp`, flush, then
    /// rename over the old one. This is the commit point of an in-place write: if we crash before
    /// it, the old journal (containing the intent) stays in effect.
    /// `next_seq`: the sequence number the document gives its next step (text edits journaled
    /// after the snapshot are numbered as the document's).
    pub fn replace(
        path: &Path,
        header: &Header,
        add: &[u8],
        snap: &Snapshot,
        next_seq: u64,
        spill: Option<(&Path, SpillSpans<'_>)>,
    ) -> io::Result<Self> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut w = Self::create(&tmp, header)?;
        let mut off = 0u64;
        for chunk in add.chunks(ADD_CHUNK) {
            let mut a = W(Vec::with_capacity(chunk.len() + 16));
            a.u64(off);
            a.bytes(chunk);
            w.put(K_ADD, &a.0)?;
            off += chunk.len() as u64;
        }
        // Spilled pieces in the snapshot: the replay attaches the file first.
        if let Some((p, spans)) = spill
            && snap.pieces.iter().any(|p| p.buf == Buf::Spill)
        {
            w.name_spill(p, spans)?;
        }
        let mut s = W(Vec::new());
        s.snapshot(snap);
        w.put(K_SNAPSHOT, &s.0)?;
        w.mark()?;
        w.log_seq(next_seq)?;
        w.drain()?;
        w.file.sync_all()?;
        let end = w.end;
        drop(w);
        std::fs::rename(&tmp, path)?;
        sync_dir(path);
        let mut w = Self::resume(path, end, add.len() as u64)?;
        w.path = path.to_path_buf();
        Ok(w)
    }

    /// Durability point (`FlushFileBuffers` / `fsync`).
    pub fn sync(&self) -> io::Result<()> {
        self.durable()
    }

    /// Everything written so far survives a power loss; the first time also the file's
    /// metadata and directory entry.
    fn durable(&self) -> io::Result<()> {
        self.drain()?;
        if self.fresh.get() {
            self.file.sync_all()?;
            sync_dir(&self.path);
            self.fresh.set(false);
            Ok(())
        } else {
            self.file.sync_data()
        }
    }

    /// Delete the sidecar (all edits undone / discarded).
    pub fn delete(self) -> io::Result<()> {
        let path = self.path.clone();
        drop(self);
        std::fs::remove_file(&path)?;
        sync_dir(&path);
        Ok(())
    }
}

fn sync_dir(_path: &Path) {
    #[cfg(unix)]
    if let Some(d) = _path.parent()
        && let Ok(f) = File::open(d)
    {
        let _ = f.sync_all();
    }
}

/// Location of the sidecar next to the file.
pub fn beside(base: &Path) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".jvedit");
    PathBuf::from(s)
}

/// jsonviewer's per-user state directory (`%LOCALAPPDATA%\jsonviewer`, XDG state on Unix).
fn state_dir() -> Option<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_STATE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(root.join("jsonviewer"))
}

/// The base file's identity as a file name stem (volume + file id).
fn id_name(fp: &Fingerprint) -> String {
    fp.file_id
        .iter()
        .chain(fp.volume.to_le_bytes().iter())
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Fallback location if the file's directory is not writable.
pub fn fallback(fp: &Fingerprint) -> Option<PathBuf> {
    Some(
        state_dir()?
            .join("sidecar")
            .join(format!("{}.jvedit", id_name(fp))),
    )
}

/// Another jsonviewer window (or process) edits the same file.
#[derive(Debug)]
pub struct SessionBusy;

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the file is being edited in another jsonviewer window")
    }
}

/// The editing session of one base file: one writer of its sidecar at a time, across windows
/// and processes. An advisory lock on a file in the state directory, keyed by the base file's
/// identity (so every spelling of its path, UNC included, meets the same lock); the operating
/// system releases it when the process ends. The lock file itself is never deleted (deleting
/// it would let two holders lock two different files).
#[derive(Debug)]
pub struct SessionLock {
    _file: Option<File>,
}

impl SessionLock {
    /// Takes the session of the file `fp` describes. Without a usable state directory or file
    /// identity the session is not locked (editing still works, as before the lock existed).
    pub fn acquire(fp: &Fingerprint) -> Result<Self, SessionBusy> {
        if fp.file_id == [0; 16] && fp.volume == 0 {
            return Ok(Self { _file: None });
        }
        let Some(dir) = state_dir().map(|d| d.join("locks")) else {
            return Ok(Self { _file: None });
        };
        let path = dir.join(format!("{}.lock", id_name(fp)));
        let file = std::fs::create_dir_all(&dir).and_then(|()| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
        });
        let Ok(file) = file else {
            return Ok(Self { _file: None });
        };
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: Some(file) }),
            Err(std::fs::TryLockError::WouldBlock) => Err(SessionBusy),
            Err(std::fs::TryLockError::Error(_)) => Ok(Self { _file: None }),
        }
    }
}

/// Find the existing sidecar (next to the file first).
pub fn find(base: &Path, fp: &Fingerprint) -> Option<PathBuf> {
    let b = beside(base);
    if b.is_file() {
        return Some(b);
    }
    fallback(fp).filter(|p| p.is_file())
}

/// New sidecar: next to the file, or at the fallback location if the directory is not
/// writable. Never replaces an existing sidecar (`AlreadyExists`): one that appeared since the
/// file was opened holds another session's modifications.
pub fn create_for(base: &Path, header: &Header) -> io::Result<SidecarWriter> {
    match SidecarWriter::create_new(&beside(base), header) {
        Ok(w) => Ok(w),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(e) => match fallback(&header.base) {
            Some(p) => SidecarWriter::create_new(&p, header),
            None => Err(e),
        },
    }
}
