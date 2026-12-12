//! The save journal (`<file>.jvjournal`).
//!
//! ```text
//! [0, 128)            head: lengths, offsets, CRCs (its own CRC last)
//! [128, ..)           body: ops (25 B each), steps (25 B each); an op reads the old file, the
//!                     add area or the document's spill file (only referenced: the length
//!                     and CRC of the spilled bytes the ops read are in the head)
//! [add_off, ..)       add-buffer bytes the ops write (ops point here)
//! [slots_off, ..)     staging ring: 2 × (32 B header + chunk), only if a step is staged
//! [log_off, ..)       records, 32 B each: BEGIN, START k, DONE, READY
//! ```
//! Every record carries a CRC; the log ends at the first record that does not check out.

use super::disk::{Disk, Mode};
use super::{Op, Src, Step};
use std::io;
use std::path::{Path, PathBuf};

const MAGIC: u32 = 0x4A53_564A; // "JVSJ"
const VERSION: u32 = 1;
const SLOT_MAGIC: u32 = 0x5353_564A; // "JVSS"
const REC_MAGIC: u32 = 0x5253_564A; // "JVSR"
const HEAD: u64 = 128;
const ENTRY: u64 = 25;
const SLOT_HEAD: u64 = 32;
const REC: u64 = 32;
const KIND_IN_PLACE: u32 = 1;
const KIND_COPY: u32 = 2;

fn align(n: u64) -> u64 {
    n.div_ceil(4096) * 4096
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rec {
    /// The journal is durable; from here on the file is being changed.
    Begin = 1,
    /// Step `k` is about to write (its staged copy, if any, is durable).
    Start = 2,
    /// Every step is written and synced; only the final size and the cleanup remain.
    Done = 3,
    /// Copy save: the replacement is complete and synced.
    Ready = 4,
}

impl Rec {
    fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::Begin,
            2 => Self::Start,
            3 => Self::Done,
            4 => Self::Ready,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Head {
    kind: u32,
    pub old_len: u64,
    pub new_len: u64,
    pub chunk: u64,
    pub prefix_len: u64,
    pub prefix_crc: u32,
    n_ops: u64,
    n_steps: u64,
    add_len: u64,
    add_off: u64,
    slots_off: u64,
    log_off: u64,
    add_crc: u32,
    body_crc: u32,
    /// Spilled bytes the ops read, and their CRC in op order.
    pub spill_len: u64,
    pub spill_crc: u32,
}

impl Head {
    pub fn in_place(
        old_len: u64,
        new_len: u64,
        chunk: u64,
        prefix_len: u64,
        prefix_crc: u32,
    ) -> Self {
        Self {
            kind: KIND_IN_PLACE,
            old_len,
            new_len,
            chunk,
            prefix_len,
            prefix_crc,
            n_ops: 0,
            n_steps: 0,
            add_len: 0,
            add_off: 0,
            slots_off: 0,
            log_off: 0,
            add_crc: 0,
            body_crc: 0,
            spill_len: 0,
            spill_crc: 0,
        }
    }

    pub fn with_spill(self, spill_len: u64, spill_crc: u32) -> Self {
        Self {
            spill_len,
            spill_crc,
            ..self
        }
    }

    pub fn copy(old_len: u64, new_len: u64) -> Self {
        Self {
            kind: KIND_COPY,
            ..Self::in_place(old_len, new_len, 0, 0, 0)
        }
    }

    pub fn is_copy(&self) -> bool {
        self.kind == KIND_COPY
    }

    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEAD as usize);
        for v in [MAGIC, VERSION, self.kind, self.prefix_crc] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for v in [
            self.old_len,
            self.new_len,
            self.chunk,
            self.prefix_len,
            self.n_ops,
            self.n_steps,
            self.add_len,
            self.add_off,
            self.slots_off,
            self.log_off,
        ] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for v in [self.add_crc, self.body_crc] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&self.spill_len.to_le_bytes());
        b.extend_from_slice(&self.spill_crc.to_le_bytes());
        b.resize(HEAD as usize - 4, 0);
        let crc = crc32fast::hash(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        b
    }

    fn decode(b: &[u8]) -> Option<Self> {
        let crc = u32_at(b, HEAD as usize - 4)?;
        if crc32fast::hash(b.get(..HEAD as usize - 4)?) != crc
            || u32_at(b, 0)? != MAGIC
            || u32_at(b, 4)? != VERSION
        {
            return None;
        }
        Some(Self {
            kind: u32_at(b, 8)?,
            prefix_crc: u32_at(b, 12)?,
            old_len: u64_at(b, 16)?,
            new_len: u64_at(b, 24)?,
            chunk: u64_at(b, 32)?,
            prefix_len: u64_at(b, 40)?,
            n_ops: u64_at(b, 48)?,
            n_steps: u64_at(b, 56)?,
            add_len: u64_at(b, 64)?,
            add_off: u64_at(b, 72)?,
            slots_off: u64_at(b, 80)?,
            log_off: u64_at(b, 88)?,
            add_crc: u32_at(b, 96)?,
            body_crc: u32_at(b, 100)?,
            spill_len: u64_at(b, 104)?,
            spill_crc: u32_at(b, 112)?,
        })
    }
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Journal size for a plan (for the free-space check).
pub(super) fn size_estimate(
    n_ops: usize,
    n_steps: usize,
    add_len: u64,
    staged: bool,
    chunk: u64,
) -> u64 {
    let body = align(HEAD + (n_ops + n_steps) as u64 * ENTRY);
    let slots = if staged { 2 * (SLOT_HEAD + chunk) } else { 0 };
    body + align(add_len) + slots + 64 * REC
}

pub(super) struct Journal<'a, D: Disk> {
    d: &'a D,
    h: D::H,
    path: PathBuf,
    head: Head,
    nrec: u64,
    /// The ops with add sources pointing into the journal's add area.
    #[cfg_attr(not(test), allow(dead_code))]
    pub ops: Vec<Op>,
}

impl<'a, D: Disk> Journal<'a, D> {
    /// Writes the head, body and add area and makes them durable (with the directory entry).
    /// `tick(bytes)` reports progress and returns `false` to cancel (`Interrupted`).
    pub fn create(
        d: &'a D,
        path: &Path,
        mut head: Head,
        seq: &[Op],
        steps: &[Step],
        add: &[u8],
        tick: &dyn Fn(u64) -> bool,
    ) -> io::Result<Self> {
        let h = d.open(path, Mode::Create)?;
        let mut body = Vec::with_capacity((seq.len() + steps.len()) * ENTRY as usize);
        let mut jops = Vec::with_capacity(seq.len());
        let mut add_len = 0u64;
        for o in seq {
            let (tag, src) = match o.src {
                Src::File(s) => (0u8, s),
                Src::Add(_) => {
                    let at = add_len;
                    add_len += o.len;
                    (1u8, at)
                }
                Src::Spill(s) => (2u8, s),
            };
            let jo = Op {
                src: if tag == 1 { Src::Add(src) } else { o.src },
                ..*o
            };
            jops.push(jo);
            body.extend_from_slice(&o.dst.to_le_bytes());
            body.extend_from_slice(&o.len.to_le_bytes());
            body.push(tag);
            body.extend_from_slice(&src.to_le_bytes());
        }
        for s in steps {
            body.extend_from_slice(&(s.first as u64).to_le_bytes());
            body.extend_from_slice(&(s.n as u64).to_le_bytes());
            body.extend_from_slice(&s.len.to_le_bytes());
            body.push(u8::from(s.stage));
        }
        let staged = steps.iter().any(|s| s.stage);
        head.n_ops = seq.len() as u64;
        head.n_steps = steps.len() as u64;
        head.add_len = add_len;
        head.add_off = align(HEAD + body.len() as u64);
        head.slots_off = align(head.add_off + add_len);
        head.log_off = head.slots_off
            + if staged {
                2 * (SLOT_HEAD + head.chunk)
            } else {
                0
            };
        head.body_crc = crc32fast::hash(&body);
        d.write_at(&h, &body, HEAD)?;
        let mut crc = crc32fast::Hasher::new();
        let mut at = head.add_off;
        for o in seq {
            let Src::Add(s) = o.src else { continue };
            let mut k = 0u64;
            while k < o.len {
                let n = (o.len - k).min(8 << 20);
                let from = usize::try_from(s + k).unwrap_or(usize::MAX);
                let part = add
                    .get(from..from.saturating_add(usize::try_from(n).unwrap_or(0)))
                    .ok_or_else(|| io::Error::other("the add buffer is shorter than its pieces"))?;
                crc.update(part);
                d.write_at(&h, part, at)?;
                at += n;
                k += n;
                if !tick(n) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
            }
        }
        head.add_crc = crc.finalize();
        d.write_at(&h, &head.encode(), 0)?;
        d.sync(&h)?;
        d.sync_dir(path)?;
        Ok(Self {
            d,
            h,
            path: path.to_path_buf(),
            head,
            nrec: 0,
            ops: jops,
        })
    }

    pub fn reopen(d: &'a D, h: D::H, loaded: &Loaded) -> Self {
        Self {
            d,
            h,
            path: loaded.path.clone(),
            head: loaded.head,
            nrec: loaded.recs.len() as u64,
            ops: loaded.ops.clone(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends a record and makes it (and everything written before it) durable.
    pub fn append(&mut self, r: Rec, k: u64) -> io::Result<()> {
        let mut b = Vec::with_capacity(REC as usize);
        b.extend_from_slice(&REC_MAGIC.to_le_bytes());
        b.extend_from_slice(&(r as u32).to_le_bytes());
        b.extend_from_slice(&k.to_le_bytes());
        b.resize(REC as usize - 4, 0);
        let crc = crc32fast::hash(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        self.d
            .write_at(&self.h, &b, self.head.log_off + self.nrec * REC)?;
        self.nrec += 1;
        self.d.sync(&self.h)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.d.sync(&self.h)
    }

    fn slot_off(&self, k: usize) -> u64 {
        self.head.slots_off + (k as u64 % 2) * (SLOT_HEAD + self.head.chunk)
    }

    /// Stages step `k`'s data (durable with the next [`append`](Self::append) / [`sync`](Self::sync)).
    pub fn put_slot(&self, k: usize, data: &[u8]) -> io::Result<()> {
        let off = self.slot_off(k);
        self.d.write_at(&self.h, data, off + SLOT_HEAD)?;
        let mut b = Vec::with_capacity(SLOT_HEAD as usize);
        b.extend_from_slice(&SLOT_MAGIC.to_le_bytes());
        b.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        b.extend_from_slice(&(k as u64).to_le_bytes());
        b.extend_from_slice(&(data.len() as u64).to_le_bytes());
        b.resize(SLOT_HEAD as usize - 4, 0);
        let crc = crc32fast::hash(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        self.d.write_at(&self.h, &b, off)
    }

    /// Step `k`'s staged data, if the slot holds an intact copy of it.
    pub fn slot(&self, k: usize) -> Option<Vec<u8>> {
        let off = self.slot_off(k);
        let mut b = vec![0u8; SLOT_HEAD as usize];
        self.d.read_at(&self.h, &mut b, off).ok()?;
        let crc = u32_at(&b, SLOT_HEAD as usize - 4)?;
        if crc32fast::hash(b.get(..SLOT_HEAD as usize - 4)?) != crc
            || u32_at(&b, 0)? != SLOT_MAGIC
            || u64_at(&b, 8)? != k as u64
        {
            return None;
        }
        let len = u64_at(&b, 16)?;
        if len > self.head.chunk {
            return None;
        }
        let mut data = vec![0u8; usize::try_from(len).ok()?];
        self.d.read_at(&self.h, &mut data, off + SLOT_HEAD).ok()?;
        (crc32fast::hash(&data) == u32_at(&b, 4)?).then_some(data)
    }
}

pub(super) struct Loaded {
    pub head: Head,
    pub ops: Vec<Op>,
    pub steps: Vec<Step>,
    pub add_off: u64,
    pub recs: Vec<(Rec, u64)>,
    path: PathBuf,
}

impl Loaded {
    pub fn has(&self, r: Rec) -> bool {
        self.recs.iter().any(|x| x.0 == r)
    }

    pub fn last(&self, r: Rec) -> Option<u64> {
        self.recs.iter().rev().find(|x| x.0 == r).map(|x| x.1)
    }
}

/// Reads a journal. `None`: it never became durable (no valid head, or no valid body and no
/// BEGIN record), so the save it describes never touched the file.
pub(super) fn load<D: Disk>(d: &D, path: &Path, h: &D::H) -> io::Result<Option<Loaded>> {
    let len = d.len(h)?;
    if len < HEAD {
        return Ok(None);
    }
    let mut hb = vec![0u8; HEAD as usize];
    d.read_at(h, &mut hb, 0)?;
    let Some(head) = Head::decode(&hb) else {
        return Ok(None);
    };
    let mut recs = Vec::new();
    let mut at = head.log_off;
    while at + REC <= len {
        let mut b = vec![0u8; REC as usize];
        d.read_at(h, &mut b, at)?;
        let ok = (|| {
            let crc = u32_at(&b, REC as usize - 4)?;
            if crc32fast::hash(b.get(..REC as usize - 4)?) != crc || u32_at(&b, 0)? != REC_MAGIC {
                return None;
            }
            Some((Rec::from_u32(u32_at(&b, 4)?)?, u64_at(&b, 8)?))
        })();
        let Some(r) = ok else { break };
        recs.push(r);
        at += REC;
    }
    let body_len = (head.n_ops + head.n_steps) * ENTRY;
    let parsed = (|| -> io::Result<Option<(Vec<Op>, Vec<Step>)>> {
        if HEAD + body_len > len {
            return Ok(None);
        }
        let mut body = vec![0u8; usize::try_from(body_len).unwrap_or(0)];
        d.read_at(h, &mut body, HEAD)?;
        if crc32fast::hash(&body) != head.body_crc {
            return Ok(None);
        }
        let e = ENTRY as usize;
        let mut ops = Vec::new();
        for i in 0..head.n_ops as usize {
            let b = body.get(i * e..i * e + e).unwrap_or(&[]);
            let (Some(dst), Some(l), Some(&tag), Some(src)) =
                (u64_at(b, 0), u64_at(b, 8), b.get(16), u64_at(b, 17))
            else {
                return Ok(None);
            };
            ops.push(Op {
                dst,
                len: l,
                src: match tag {
                    0 => Src::File(src),
                    1 => Src::Add(src),
                    2 => Src::Spill(src),
                    _ => return Ok(None),
                },
            });
        }
        let base = head.n_ops as usize * e;
        let mut steps = Vec::new();
        for i in 0..head.n_steps as usize {
            let b = body.get(base + i * e..base + i * e + e).unwrap_or(&[]);
            let (Some(first), Some(n), Some(l), Some(&st)) =
                (u64_at(b, 0), u64_at(b, 8), u64_at(b, 16), b.get(24))
            else {
                return Ok(None);
            };
            steps.push(Step {
                first: usize::try_from(first).unwrap_or(usize::MAX),
                n: usize::try_from(n).unwrap_or(0),
                len: l,
                stage: st != 0,
            });
        }
        // The add area must be intact too.
        let mut crc = crc32fast::Hasher::new();
        let mut k = 0u64;
        while k < head.add_len {
            let n = (head.add_len - k).min(8 << 20);
            let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
            if head.add_off + k + n > len {
                return Ok(None);
            }
            d.read_at(h, &mut buf, head.add_off + k)?;
            crc.update(&buf);
            k += n;
        }
        if crc.finalize() != head.add_crc {
            return Ok(None);
        }
        Ok(Some((ops, steps)))
    })()?;
    let Some((ops, steps)) = parsed else {
        if recs.iter().any(|r| r.0 == Rec::Begin) {
            return Err(io::Error::other(
                "the save journal is damaged after the save began — the file was left as it is",
            ));
        }
        return Ok(None);
    };
    Ok(Some(Loaded {
        head,
        ops,
        steps,
        add_off: head.add_off,
        recs,
        path: path.to_path_buf(),
    }))
}
