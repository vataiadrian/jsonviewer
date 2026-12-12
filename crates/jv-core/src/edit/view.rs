//! Logical views over the Skeleton and the physical `Source` (ARCHITECTURE.md §10.1):
//! - [`IndexView`]: containers, checkpoints, `big_at` in logical coordinates (+ [`BigLookup`]);
//! - [`EditedSource`]: `Source` + `EditMap` together, a logical [`ByteSource`].
//!
//! Without edits both are the identity and call straight into the base.

use super::map::EditMap;
use super::patch::ContainerId;
use super::pieces::{Anchor, Buf};
use crate::bytes::{ByteSource, Bytes, Win};
use crate::config::Format;
use crate::index::{BigContainer, Checkpoint, ContainerKind, OPEN_END, PrettyLines, Skeleton};
use crate::source::{Mode, Source};
use crate::window::{BigInfo, BigLookup};
use std::borrow::Cow;
use std::io::Write;

/// Logical data of one container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CView {
    pub start: u64,
    /// Logical offset after the closing bracket; [`OPEN_END`] while still open.
    pub end: u64,
    pub child_count: u64,
    pub kind: ContainerKind,
}

impl CView {
    pub fn is_open(&self) -> bool {
        self.end == OPEN_END
    }
}

/// Step-back limit over dead (removed) checkpoints: a value-level edit kills at most one per
/// parent; more would only happen in pathological cases.
const MAX_DEAD_STEPS: usize = 1 << 16;

fn add_count(n: u64, d: i64) -> u64 {
    u64::try_from(i64::try_from(n).unwrap_or(i64::MAX).saturating_add(d)).unwrap_or(0)
}

#[derive(Clone, Copy)]
pub struct IndexView<'a> {
    pub skel: &'a Skeleton,
    map: Option<&'a EditMap>,
}

impl<'a> IndexView<'a> {
    pub fn plain(skel: &'a Skeleton) -> Self {
        Self { skel, map: None }
    }

    pub fn new(skel: &'a Skeleton, map: &'a EditMap) -> Self {
        Self {
            skel,
            map: (!map.is_identity()).then_some(map),
        }
    }

    pub fn edited(&self) -> bool {
        self.map.is_some()
    }

    pub fn format(&self) -> Format {
        self.skel.format
    }

    pub fn root_children(&self) -> u64 {
        self.container(0).map_or(0, |c| c.child_count)
    }

    /// Original offset → logical (for a removed byte, the deletion point).
    pub fn logical_of_orig(&self, o: u64) -> u64 {
        self.map.map_or(o, |m| m.pieces.logical_floor_orig(o))
    }

    /// Logical position → original offset, if the byte comes from the original file.
    pub fn orig_of_logical(&self, l: u64) -> Option<u64> {
        match self.map {
            None => Some(l),
            Some(m) => match m.pieces.anchor(l) {
                Anchor::Orig(o) => Some(o),
                Anchor::End => Some(self.skel.file_len),
                Anchor::Add(_) | Anchor::Spill(_) => None,
            },
        }
    }

    /// `NodeRef::Big` code → durable container id (a base container is identified by its start
    /// offset).
    pub fn id_of(&self, idx: u32) -> Option<ContainerId> {
        if let Some(id) = ContainerId::overlay_of(idx) {
            return Some(match (id, self.map) {
                (ContainerId::Frozen(k), Some(m)) => m.patch.frozen_key(k),
                _ => id,
            });
        }
        if idx == 0 {
            return Some(ContainerId::Root);
        }
        // The key is the container's CURRENT physical start (a class B region rewrite may move it),
        // so it is the same in the fresh index after a reopen.
        self.skel.container(idx).map(|c| {
            ContainerId::Base(
                self.map
                    .map_or(c.start, |m| m.patch.skel_fwd_floor(c.start)),
            )
        })
    }

    /// Whether an entry starting at an original offset is live (valid per the in-memory Skeleton).
    fn skel_live(m: &EditMap, o: u64) -> Option<u64> {
        let p = m.patch.skel_fwd(o)?;
        m.pieces.logical(Anchor::Orig(p))
    }

    /// The edits, if any.
    pub(crate) fn edit_map(&self) -> Option<&'a EditMap> {
        self.map
    }

    /// Logical offset of a Skeleton offset, if the byte there is still live.
    pub(crate) fn live(&self, o: u64) -> Option<u64> {
        match self.map {
            None => Some(o),
            Some(m) => Self::skel_live(m, o),
        }
    }

    /// The indexer's record of a big container, with its pretty line counts (text view). `None`
    /// for an edited document: its counts are in [`crate::nav::lines::edited_index`].
    pub fn indexed(&self, idx: u32) -> Option<&'a BigContainer> {
        if self.map.is_some() {
            return None;
        }
        self.skel.container(idx)
    }

    pub fn container(&self, idx: u32) -> Option<CView> {
        let Some(m) = self.map else {
            let c = self.skel.container(idx)?;
            return Some(CView {
                start: c.start,
                end: c.end,
                child_count: c.child_count,
                kind: c.kind,
            });
        };
        let id = self.id_of(idx)?;
        match ContainerId::overlay_of(idx).unwrap_or(id) {
            ContainerId::Root | ContainerId::Base(_) => {
                let c = self.skel.container(idx)?;
                let child_count = add_count(c.child_count, m.patch.total_all(id));
                if id == ContainerId::Root {
                    let end = if c.is_open() { OPEN_END } else { m.len() };
                    return Some(CView {
                        start: 0,
                        end,
                        child_count,
                        kind: c.kind,
                    });
                }
                let start = Self::skel_live(m, c.start)?;
                let end = if c.is_open() {
                    OPEN_END
                } else {
                    match c.end.checked_sub(1) {
                        Some(last) => Self::skel_live(m, last)? + 1,
                        None => 0,
                    }
                };
                Some(CView {
                    start,
                    end,
                    child_count,
                    kind: c.kind,
                })
            }
            _ => {
                let obj = ContainerId::overlay_of(idx)?;
                let frozen = matches!(obj, ContainerId::Frozen(_));
                let o = m.patch.overlay(obj)?;
                Some(CView {
                    start: m.pieces.logical(o.start)?,
                    end: m.pieces.logical(o.last)? + 1,
                    child_count: add_count(o.child_count, m.patch.total_overlay(id, frozen)),
                    kind: o.kind,
                })
            }
        }
    }

    /// The big container starting at logical offset `l` (excluding the virtual root).
    pub fn big_at(&self, l: u64) -> Option<u32> {
        let Some(m) = self.map else {
            return self.skel.big_at(l);
        };
        if let Some(id) = m.patch.overlay_at(l) {
            return id.overlay_code();
        }
        match m.pieces.anchor(l) {
            Anchor::Orig(o) => m.patch.skel_inv(o).and_then(|so| self.skel.big_at(so)),
            _ => None,
        }
    }

    /// Fallback checkpoint: child 0 right after the opening bracket (checked in window::tests) / start of the root.
    fn first(&self, idx: u32, c: &CView) -> (u64, u64) {
        if idx == 0 || c.kind == ContainerKind::Root {
            (0, 0)
        } else {
            (c.start + 1, 0)
        }
    }

    /// Find a live checkpoint in an original list: `key` is monotonic (dead ones included), then
    /// step back to the first live one. Returns (logical position, logical ordinal).
    fn base_search(
        &self,
        m: &EditMap,
        id: ContainerId,
        cks: &[Checkpoint],
        below: impl Fn(u64, i64) -> bool,
    ) -> Option<(u64, u64)> {
        // Live checkpoint: the logical ordinal. Removed one: deltas at its own position are not
        // counted (so several deletions at one spot cannot push a dead key below the previous live
        // one; keeps monotonicity).
        let key = |ck: &Checkpoint| {
            let b = i64::try_from(ck.ordinal).unwrap_or(i64::MAX);
            match Self::skel_live(m, ck.offset) {
                Some(p) => (p, b + m.patch.d_all(id, p)),
                None => {
                    let p = m
                        .pieces
                        .logical_floor_orig(m.patch.skel_fwd_floor(ck.offset));
                    (p, b + m.patch.d_all_strict(id, p))
                }
            }
        };
        let j = cks.partition_point(|ck| {
            let (p, o) = key(ck);
            below(p, o)
        });
        let lo = j.saturating_sub(MAX_DEAD_STEPS);
        (lo..j).rev().find_map(|i| {
            let ck = cks.get(i)?;
            let p = Self::skel_live(m, ck.offset)?;
            Some((p, u64::try_from(key(ck).1).unwrap_or(0)))
        })
    }

    fn lookup(&self, idx: u32, below: impl Fn(u64, i64) -> bool + Copy) -> Option<(u64, u64)> {
        let m = self.map?;
        let id = self.id_of(idx)?;
        let c = self.container(idx)?;
        let base = match ContainerId::overlay_of(idx) {
            None => {
                let bc: &BigContainer = self.skel.container(idx)?;
                self.base_search(m, id, &bc.checkpoints, below)
            }
            Some(obj) => {
                let frozen = matches!(obj, ContainerId::Frozen(_));
                let o = m.patch.overlay(obj)?;
                o.checkpoints
                    .iter()
                    .filter_map(|&(a, ord)| {
                        let p = m.pieces.logical(a)?;
                        let lo = i64::try_from(ord).unwrap_or(i64::MAX)
                            + m.patch.d_overlay(id, frozen, p);
                        below(p, lo).then_some((p, u64::try_from(lo).unwrap_or(0)))
                    })
                    .last()
            }
        };
        let extra = m.patch.res(id).and_then(|r| {
            r.extras
                .iter()
                .take_while(|&&(p, o)| below(p, i64::try_from(o).unwrap_or(i64::MAX)))
                .last()
                .copied()
        });
        let best = match (base, extra) {
            (Some(a), Some(b)) => Some(if (b.1, b.0) > (a.1, a.0) { b } else { a }),
            (a, b) => a.or(b),
        };
        best.or_else(|| {
            let f = self.first(idx, &c);
            below(f.0, 0).then_some(f)
        })
    }

    /// The checkpoint with the largest ordinal not greater than `ord`: (logical offset, ordinal).
    pub fn ck_for_ordinal(&self, idx: u32, ord: u64) -> Option<(u64, u64)> {
        if self.map.is_none() {
            let ck = self.skel.container(idx)?.checkpoint_for_ordinal(ord)?;
            return Some((ck.offset, ck.ordinal));
        }
        let ord = i64::try_from(ord).unwrap_or(i64::MAX);
        self.lookup(idx, move |_, o| o <= ord)
    }

    /// The latest checkpoint not later than `l`.
    pub fn ck_for_offset(&self, idx: u32, l: u64) -> Option<(u64, u64)> {
        if self.map.is_none() {
            let ck = self.skel.container(idx)?.checkpoint_for_offset(l)?;
            return Some((ck.offset, ck.ordinal));
        }
        self.lookup(idx, move |p, _| p <= l)
    }

    /// The checkpoint of exactly the `ord`-th child, if it falls after `pos`.
    pub fn ck_exactly(&self, idx: u32, ord: u64, pos: u64) -> Option<u64> {
        if self.map.is_none() {
            let c = self.skel.container(idx)?;
            let i = c
                .checkpoints
                .binary_search_by_key(&ord, |k| k.ordinal)
                .ok()?;
            return c.checkpoints.get(i).map(|k| k.offset).filter(|&o| o > pos);
        }
        self.ck_for_ordinal(idx, ord)
            .filter(|&(p, o)| o == ord && p > pos)
            .map(|(p, _)| p)
    }
}

impl IndexView<'_> {
    /// The logical index as a plain [`Skeleton`] in logical offsets: navigating it over the
    /// logical bytes (`len` of them) equals navigating through this view. The jq worker gets it
    /// instead of indexing the document again (ARCHITECTURE.md §16.8). Line table and parse
    /// errors are left out.
    pub fn flatten(&self, len: u64) -> Skeleton {
        let Some(m) = self.map else {
            let mut s = self.skel.clone();
            s.line_table.clear();
            s.long_lines.clear();
            s.errors.clear();
            return s;
        };
        let mut codes: Vec<u32> = (0..self.skel.containers.len() as u32).collect();
        codes.extend(
            (0..m.patch.overlays.len() as u32)
                .filter_map(|k| ContainerId::Overlay(k).overlay_code()),
        );
        codes.extend(
            (0..m.patch.frozen.len() as u32).filter_map(|k| ContainerId::Frozen(k).overlay_code()),
        );
        let mut root = None;
        let mut rest = Vec::new();
        for code in codes {
            let Some(c) = self.container(code) else {
                continue;
            };
            // Only the container navigation finds at its start (an overlay supersedes the base
            // container or an older overlay there).
            if code != 0 && self.big_at(c.start) != Some(code) {
                continue;
            }
            let truncated = ContainerId::overlay_of(code).is_none()
                && self.skel.container(code).is_some_and(|b| b.truncated);
            let bc = BigContainer {
                start: c.start,
                end: c.end,
                child_count: c.child_count,
                parent: u32::MAX,
                kind: c.kind,
                depth: 0,
                truncated,
                checkpoints: self.logical_checkpoints(m, code, &c),
                pretty: PrettyLines::default(),
            };
            if code == 0 {
                root = Some(bc);
            } else if c.kind != ContainerKind::Root {
                rest.push(bc);
            }
        }
        rest.sort_by_key(|c| c.start);
        rest.dedup_by_key(|c| c.start);
        let mut containers: Vec<BigContainer> = root.into_iter().collect();
        // Parents and depths from the nesting of the ranges (pre-order = start order).
        let mut stack: Vec<u32> = Vec::new();
        for mut c in rest {
            while let Some(&top) = stack.last() {
                let inside = containers
                    .get(top as usize)
                    .is_some_and(|p| c.start < p.end || p.end == OPEN_END);
                if inside {
                    break;
                }
                stack.pop();
            }
            c.parent = stack.last().copied().unwrap_or(0);
            c.depth = stack.len() as u32 + 1;
            stack.push(containers.len() as u32);
            containers.push(c);
        }
        let mut s = Skeleton::empty(self.skel.format, len, self.skel.line_stride);
        s.containers = containers;
        s.complete = self.skel.complete;
        s.indexed_until = if s.complete { len } else { 0 };
        s
    }

    /// Every checkpoint of a container in logical coordinates, strictly ascending; the first
    /// child (or the fallback right after the bracket) is always one.
    fn logical_checkpoints(&self, m: &EditMap, idx: u32, c: &CView) -> Vec<Checkpoint> {
        let Some(id) = self.id_of(idx) else {
            return Vec::new();
        };
        let ordinal = |o: i64| u64::try_from(o).unwrap_or(0);
        let mut v: Vec<(u64, u64)> = match ContainerId::overlay_of(idx) {
            None => self.skel.container(idx).map_or_else(Vec::new, |bc| {
                bc.checkpoints
                    .iter()
                    .filter_map(|ck| {
                        let p = Self::skel_live(m, ck.offset)?;
                        let b = i64::try_from(ck.ordinal).unwrap_or(i64::MAX);
                        Some((p, ordinal(b + m.patch.d_all(id, p))))
                    })
                    .collect()
            }),
            Some(obj) => {
                let frozen = matches!(obj, ContainerId::Frozen(_));
                m.patch.overlay(obj).map_or_else(Vec::new, |o| {
                    o.checkpoints
                        .iter()
                        .filter_map(|&(a, ord)| {
                            let p = m.pieces.logical(a)?;
                            let b = i64::try_from(ord).unwrap_or(i64::MAX);
                            Some((p, ordinal(b + m.patch.d_overlay(id, frozen, p))))
                        })
                        .collect()
                })
            }
        };
        if let Some(r) = m.patch.res(id) {
            v.extend(r.extras.iter().copied());
        }
        v.push(self.first(idx, c));
        v.sort_by_key(|&(p, o)| (o, p));
        let mut out: Vec<Checkpoint> = Vec::with_capacity(v.len());
        for (p, o) in v {
            match out.last_mut() {
                // The same child twice (the fallback and the real start): the later offset.
                Some(l) if l.ordinal == o => l.offset = l.offset.max(p),
                Some(l) if p <= l.offset => {}
                _ => out.push(Checkpoint {
                    offset: p,
                    ordinal: o,
                }),
            }
        }
        // Equal ordinals merged upwards may now overtake the next one.
        out.dedup_by(|b, a| b.offset <= a.offset);
        out
    }
}

impl BigLookup for IndexView<'_> {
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

/// The physical source plus the edits: a logical byte source.
pub struct EditedSource {
    pub base: Source,
    pub map: EditMap,
}

impl EditedSource {
    pub fn new(base: Source) -> Self {
        let n = base.len();
        Self {
            base,
            map: EditMap::new(n),
        }
    }

    /// Detach the physical source (replaced by an empty one); E2: for the duration of our own
    /// write.
    pub fn detach_base(&mut self) -> Source {
        std::mem::replace(&mut self.base, Source::empty())
    }

    /// New physical source (reopen / remap after our own write).
    pub fn set_base(&mut self, base: Source) {
        self.base = base;
    }

    /// Text edit of the logical document ([`EditMap::splice_text`]).
    pub fn splice_text(
        &mut self,
        at: u64,
        remove: u64,
        bytes: &[u8],
        group: super::map::Group,
    ) -> Result<super::map::TextChange, super::map::EditError> {
        self.map.splice_text(at, remove, bytes, group)
    }

    pub fn index<'a>(&'a self, skel: &'a Skeleton) -> IndexView<'a> {
        IndexView::new(skel, &self.map)
    }

    pub fn len(&self) -> u64 {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn mode(&self) -> Mode {
        self.base.mode()
    }

    pub fn fallback_reason(&self) -> Option<&str> {
        self.base.fallback_reason()
    }

    pub fn cache_stats(&self) -> Option<(u64, u64)> {
        self.base.cache_stats()
    }

    fn identity(&self) -> bool {
        self.map.pieces.is_identity()
    }

    /// Whether the logical document has the same bytes as the base file, read cheaply: the
    /// lengths must match, an original piece must sit at its own offset, and only the other
    /// pieces' bytes are compared with the file. `None`: more than `limit` such bytes (not
    /// checked), or more than `MAX_PIECES` of them (each costs a read of the file).
    pub fn same_as_base(&self, limit: u64) -> Option<bool> {
        const MAX_PIECES: usize = 4096;
        if self.len() != self.base.len() {
            return Some(false);
        }
        let mut other = 0u64;
        let mut pieces = 0usize;
        let mut pos = 0u64;
        for p in self.map.pieces.pieces() {
            match p.buf {
                Buf::Orig if p.start != pos => return Some(false),
                Buf::Orig => {}
                _ => {
                    other += p.len;
                    pieces += 1;
                    if other > limit || pieces > MAX_PIECES {
                        return None;
                    }
                }
            }
            pos += p.len;
        }
        const CHUNK: u64 = 1 << 20;
        let mut pos = 0u64;
        for p in self.map.pieces.pieces() {
            if p.buf != Buf::Orig {
                let mut done = 0;
                while done < p.len {
                    let n = (p.len - done).min(CHUNK);
                    let mine = self
                        .map
                        .buf_bytes(p.buf, p.start + done, p.start + done + n);
                    let file = self.base.read_range(pos + done, pos + done + n);
                    if mine[..] != file[..] {
                        return Some(false);
                    }
                    done += n;
                }
            }
            pos += p.len;
        }
        Some(true)
    }

    /// Append logical `[a, b)` to `out`, piece by piece.
    fn read_into(&self, a: u64, b: u64, out: &mut Vec<u8>) {
        let b = b.min(self.len());
        let mut pos = a;
        while pos < b {
            let Some((i, s)) = self.map.pieces.piece_at(pos) else {
                break;
            };
            let Some(p) = self.map.pieces.pieces().get(i) else {
                break;
            };
            let from = p.start + (pos - s);
            let to = p.start + (b.min(s + p.len) - s);
            match p.buf {
                Buf::Orig => out.extend_from_slice(&self.base.read_range(from, to)),
                b => out.extend_from_slice(&self.map.buf_bytes(b, from, to)),
            }
            pos = s + p.len;
        }
    }

    /// The spill file `Buf::Spill` pieces read from (a reader in another process opens it).
    pub fn spill_path(&self) -> Option<&std::path::Path> {
        self.map.spill.as_ref().map(|s| s.path())
    }

    /// Logical bytes of `[a, b)` (borrowed when it lies within one piece).
    pub fn read_range(&self, a: u64, b: u64) -> Cow<'_, [u8]> {
        if self.identity() {
            return self.base.read_range(a, b);
        }
        let b = b.min(self.len());
        if let Some((i, s)) = self.map.pieces.piece_at(a)
            && let Some(p) = self.map.pieces.pieces().get(i)
            && b <= s + p.len
            && p.buf == Buf::Add
        {
            let from = (p.start + (a - s)) as usize;
            let to = (p.start + (b - s)) as usize;
            return Cow::Borrowed(self.map.add.get(from..to).unwrap_or(&[]));
        }
        let mut v = Vec::new();
        self.read_into(a, b, &mut v);
        Cow::Owned(v)
    }

    /// Write `[a, b)` out, piece by piece.
    pub fn copy_range_to(&self, a: u64, b: u64, w: &mut impl Write) -> std::io::Result<()> {
        if self.identity() {
            return self.base.copy_range_to(a, b, w);
        }
        const STEP: u64 = 8 * 1024 * 1024;
        let mut pos = a;
        let b = b.min(self.len());
        while pos < b {
            let next = (pos + STEP).min(b);
            w.write_all(&self.read_range(pos, next))?;
            pos = next;
        }
        Ok(())
    }
}

impl ByteSource for EditedSource {
    fn len(&self) -> u64 {
        self.map.len()
    }

    fn window(&self, start: u64, len: usize) -> Win<'_> {
        if self.identity() {
            return self.base.window(start, len);
        }
        let total = self.len();
        let empty = || Win::Owned {
            data: Vec::new(),
            base: start,
            file_len: total,
        };
        let Some((i, s)) = self.map.pieces.piece_at(start) else {
            return empty();
        };
        let Some(p) = self.map.pieces.pieces().get(i).copied() else {
            return empty();
        };
        let want_end = start.saturating_add(len.max(1) as u64).min(total);
        if want_end <= s + p.len {
            // Within one piece: zero-copy (Add, mmap); with pread, from the page cache.
            match (p.buf, self.base.mapped_bytes()) {
                (Buf::Add, _) => {
                    let d = self
                        .map
                        .add
                        .get(p.start as usize..p.end() as usize)
                        .unwrap_or(&[]);
                    return Win::Borrowed(Bytes::window(d, s, total));
                }
                (Buf::Orig, Some(m)) => {
                    let d = m.get(p.start as usize..p.end() as usize).unwrap_or(&[]);
                    return Win::Borrowed(Bytes::window(d, s, total));
                }
                (Buf::Spill, _) => {
                    let o = p.start + (start - s);
                    return Win::Owned {
                        data: self
                            .map
                            .buf_bytes(Buf::Spill, o, o + (want_end - start))
                            .into_owned(),
                        base: start,
                        file_len: total,
                    };
                }
                (Buf::Orig, None) => {
                    let o = p.start + (start - s);
                    let n = usize::try_from(want_end - start).unwrap_or(0);
                    let data = match self.base.window(o, n) {
                        Win::Owned { data, .. } => data,
                        Win::Borrowed(b) => b.slice(o as usize..o as usize + n).to_vec(),
                    };
                    return Win::Owned {
                        data,
                        base: start,
                        file_len: total,
                    };
                }
            }
        }
        // Window spanning a piece boundary: copy (≤ the requested length).
        let mut data = Vec::with_capacity(usize::try_from(want_end - start).unwrap_or(0));
        self.read_into(start, want_end, &mut data);
        Win::Owned {
            data,
            base: start,
            file_len: total,
        }
    }
}
