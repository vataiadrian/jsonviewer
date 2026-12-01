//! Structural patch: everything in which the logical structure differs from the Skeleton:
//! child-count deltas, extra checkpoints, overlay containers, and (E2) ranges committed in place
//! whose content is still the old one per the in-memory Skeleton (EDITING-PLAN §3,
//! ARCHITECTURE §15–16). Nothing is written into the Skeleton.
//!
//! Child-delta rule: a `delta` affects the container's children whose logical start is `> pos`
//! (insert, non-inclusive) or `>= pos` (delete, inclusive). Thus for every live child `D(p)` is
//! exactly "number of preceding logical siblings − original ordinal".
//!
//! **Pending and committed parts (E2).** Facts of edits written in place into the .json move
//! into the `committed_*` / `frozen` vectors: the in-memory (old) Skeleton still needs them, the
//! sidecar does not, since after a reopen the fresh index already contains them. Pending facts
//! are *normalized* at commit time: the base of extra checkpoints and overlays absorbs the
//! committed deltas, so `D_pending` applies to them and `D_total` to the Skeleton's checkpoints.

use super::pieces::{Anchor, PieceTable};
use crate::index::ContainerKind;
use std::collections::HashMap;

/// Container id. A base container is identified by its START OFFSET (not its Skeleton index),
/// so a fact still points at the same container after a reindex.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContainerId {
    /// The virtual root.
    Root,
    /// Big container of the Skeleton, at its original start offset.
    Base(u64),
    /// Pending overlay (index into `StructPatch::overlays`).
    Overlay(u32),
    /// Committed overlay (index into `StructPatch::frozen`); lives only for the session.
    Frozen(u32),
}

/// In [`crate::nav::NodeRef::Big`]: overlay = `OVERLAY_BIT | k`, committed overlay =
/// `OVERLAY_BIT | FROZEN_BIT | k`. Base indices are smaller than this.
pub const OVERLAY_BIT: u32 = 0x8000_0000;
pub const FROZEN_BIT: u32 = 0x4000_0000;

impl ContainerId {
    /// Overlay id from the `NodeRef::Big` encoding (`None` for a base index).
    pub fn overlay_of(v: u32) -> Option<Self> {
        if v & OVERLAY_BIT == 0 {
            return None;
        }
        Some(if v & FROZEN_BIT != 0 {
            Self::Frozen(v & !(OVERLAY_BIT | FROZEN_BIT))
        } else {
            Self::Overlay(v & !OVERLAY_BIT)
        })
    }

    /// `NodeRef::Big` code of an overlay.
    pub fn overlay_code(self) -> Option<u32> {
        match self {
            Self::Overlay(k) => Some(k | OVERLAY_BIT),
            Self::Frozen(k) => Some(k | OVERLAY_BIT | FROZEN_BIT),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildDelta {
    pub container: ContainerId,
    /// Always-live anchor (if a later edit removes it, it is re-bound; see `EditMap`).
    pub at: Anchor,
    pub inclusive: bool,
    pub delta: i64,
}

/// Checkpoint recorded at edit time (on the edited / inserted child and the next sibling) so
/// the C rule holds in the modified neighbourhood too. Its logical ordinal is
/// `base_ordinal + D_pending(pos)` (`D_total` for a committed extra).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtraCheckpoint {
    pub container: ContainerId,
    pub at: Anchor,
    pub base_ordinal: i64,
}

/// Mini-index of a promoted small container or a big insertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayContainer {
    pub start: Anchor,
    /// The closing bracket (logical end = `logical(last) + 1`).
    pub last: Anchor,
    pub kind: ContainerKind,
    pub child_count: u64,
    /// (child start, ordinal at creation): small (≤ span / C), searched linearly.
    pub checkpoints: Vec<(Anchor, u64)>,
}

/// A resolved delta set: sorted by position, with prefix sums.
#[derive(Clone, Debug, Default)]
pub struct Deltas {
    pos: Vec<u64>,
    incl: Vec<bool>,
    prefix: Vec<i64>,
    delta: Vec<i64>,
    pub total: i64,
}

impl Deltas {
    pub(crate) fn build(mut v: Vec<(u64, bool, i64)>) -> Self {
        v.sort_by_key(|e| e.0);
        let mut r = Self::default();
        let mut acc = 0i64;
        for (p, inc, d) in v {
            r.pos.push(p);
            r.incl.push(inc);
            r.delta.push(d);
            r.prefix.push(acc);
            acc += d;
        }
        r.prefix.push(acc);
        r.total = acc;
        r
    }

    /// Counts only the deltas BEFORE `p` (not those at `p`); used for a removed checkpoint's key,
    /// so dead and live checkpoint keys stay monotonic together.
    pub fn d_strict(&self, p: u64) -> i64 {
        let i = self.pos.partition_point(|&x| x < p);
        self.prefix.get(i).copied().unwrap_or(self.total)
    }

    /// `D(p)`: ordinal shift of the child starting at `p`.
    pub fn d(&self, p: u64) -> i64 {
        let i = self.pos.partition_point(|&x| x < p);
        let mut acc = self.prefix.get(i).copied().unwrap_or(self.total);
        let mut j = i;
        while self.pos.get(j) == Some(&p) {
            if self.incl.get(j) == Some(&true) {
                acc += self.delta.get(j).copied().unwrap_or(0);
            }
            j += 1;
        }
        acc
    }
}

/// The resolved patch of one container (valid for the current version).
#[derive(Clone, Debug, Default)]
pub struct Res {
    /// Pending deltas only (extra checkpoints, pending overlays).
    pub pend: Deltas,
    /// Pending + committed deltas (the Skeleton's checkpoints and child count).
    pub all: Deltas,
    /// (logical position, logical ordinal), sorted by position.
    pub extras: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Default)]
pub struct StructPatch {
    pub deltas: Vec<ChildDelta>,
    pub extras: Vec<ExtraCheckpoint>,
    pub overlays: Vec<OverlayContainer>,
    pub committed_deltas: Vec<ChildDelta>,
    pub committed_extras: Vec<ExtraCheckpoint>,
    pub frozen: Vec<OverlayContainer>,
    /// Commit "epochs" (E2/E3): which original ranges were overwritten (the in-memory Skeleton is
    /// invalid there) and which bytes shifted (class B). Skeleton offsets are translated to their
    /// current physical position epoch by epoch, in order.
    pub epochs: Vec<Epoch>,
    per: HashMap<ContainerId, Res>,
    /// Live overlays by logical start.
    overlay_starts: Vec<(u64, ContainerId)>,
}

/// A class B region rewrite (E3): of the old `[b, r1)` bytes the `stolen` (whitespace) ones
/// dropped out, the rest shifted right by `delta − (stolen before them)`; `[a, b + delta)` is
/// new content (the inserted value).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reloc {
    pub a: u64,
    pub b: u64,
    pub r1: u64,
    /// Stolen old offsets, sorted.
    pub stolen: Vec<u64>,
}

impl Reloc {
    fn delta(&self) -> u64 {
        self.stolen.len() as u64
    }

    fn contains(&self, o: u64) -> bool {
        o >= self.b && o < self.r1
    }

    fn shifted(&self, o: u64) -> u64 {
        let s = self.stolen.partition_point(|&x| x < o) as u64;
        o + self.delta() - s
    }

    pub fn fwd(&self, o: u64) -> Option<u64> {
        if !self.contains(o) {
            return Some(o);
        }
        if self.stolen.binary_search(&o).is_ok() {
            return None;
        }
        Some(self.shifted(o))
    }

    pub fn fwd_floor(&self, o: u64) -> u64 {
        if self.contains(o) { self.shifted(o) } else { o }
    }

    pub fn inv(&self, p: u64) -> Option<u64> {
        if p < self.a || p >= self.r1 {
            return Some(p);
        }
        if p < self.b + self.delta() {
            return None; // new content (not a Skeleton byte)
        }
        // `shifted` is strictly monotonic over non-stolen bytes: binary search.
        let (mut lo, mut hi) = (self.b, self.r1);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.shifted(mid) < p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // A stolen byte would map to the same place as the next surviving one.
        while lo < self.r1 && self.stolen.binary_search(&lo).is_ok() {
            lo += 1;
        }
        (lo < self.r1 && self.shifted(lo) == p).then_some(lo)
    }
}

/// One commit: the overwritten ranges (in coordinates BEFORE the epoch) and the regions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Epoch {
    pub stale: Vec<(u64, u64)>,
    pub relocs: Vec<Reloc>,
}

impl Epoch {
    fn is_stale(&self, o: u64) -> bool {
        let i = self.stale.partition_point(|r| r.1 <= o);
        self.stale.get(i).is_some_and(|r| r.0 <= o)
    }

    fn fwd(&self, o: u64) -> Option<u64> {
        match self.relocs.iter().find(|r| r.contains(o)) {
            Some(r) => r.fwd(o),
            None => Some(o),
        }
    }

    fn fwd_floor(&self, o: u64) -> u64 {
        self.relocs
            .iter()
            .find(|r| r.contains(o))
            .map_or(o, |r| r.fwd_floor(o))
    }

    fn inv(&self, p: u64) -> Option<u64> {
        match self.relocs.iter().find(|r| p >= r.a && p < r.r1) {
            Some(r) => r.inv(p),
            None => Some(p),
        }
    }
}

fn pos_of(pieces: &PieceTable, a: Anchor) -> u64 {
    match a {
        Anchor::Orig(o) => pieces
            .logical(a)
            .unwrap_or_else(|| pieces.logical_floor_orig(o)),
        a => pieces.logical(a).unwrap_or(pieces.len()),
    }
}

impl StructPatch {
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
            && self.extras.is_empty()
            && self.overlays.is_empty()
            && self.committed_deltas.is_empty()
            && self.committed_extras.is_empty()
            && self.frozen.is_empty()
            && self.epochs.is_empty()
    }

    /// Whether there is a pending fact (one that belongs in the sidecar).
    pub fn has_pending(&self) -> bool {
        !(self.deltas.is_empty() && self.extras.is_empty() && self.overlays.is_empty())
    }

    pub fn res(&self, id: ContainerId) -> Option<&Res> {
        self.per.get(&id)
    }

    pub fn overlay(&self, id: ContainerId) -> Option<&OverlayContainer> {
        match id {
            ContainerId::Overlay(k) => self.overlays.get(k as usize),
            ContainerId::Frozen(k) => self.frozen.get(k as usize),
            _ => None,
        }
    }

    pub fn overlay_at(&self, l: u64) -> Option<ContainerId> {
        let i = self.overlay_starts.binary_search_by_key(&l, |e| e.0).ok()?;
        self.overlay_starts.get(i).map(|e| e.1)
    }

    /// Epoch of one commit (overwritten ranges + shifted regions).
    pub fn push_epoch(&mut self, mut stale: Vec<(u64, u64)>, relocs: Vec<Reloc>) {
        stale.retain(|r| r.0 < r.1);
        stale.sort_unstable();
        if stale.is_empty() && relocs.is_empty() {
            return;
        }
        self.epochs.push(Epoch { stale, relocs });
    }

    /// Skeleton offset → current physical offset; `None` if the Skeleton entry is invalid there
    /// (its content was overwritten, or it would point at stolen whitespace).
    pub fn skel_fwd(&self, mut o: u64) -> Option<u64> {
        for e in &self.epochs {
            if e.is_stale(o) {
                return None;
            }
            o = e.fwd(o)?;
        }
        Some(o)
    }

    /// Like [`Self::skel_fwd`], but regardless of validity (monotonic key for dead checkpoints).
    pub fn skel_fwd_floor(&self, mut o: u64) -> u64 {
        for e in &self.epochs {
            o = e.fwd_floor(o);
        }
        o
    }

    /// Current physical offset → Skeleton offset (if a valid Skeleton byte sits there).
    pub fn skel_inv(&self, mut p: u64) -> Option<u64> {
        for e in self.epochs.iter().rev() {
            p = e.inv(p)?;
            if e.is_stale(p) {
                return None;
            }
        }
        Some(p)
    }

    /// Recompute the resolved view (after every edit / undo / redo; O(E log P)).
    pub fn resolve(&mut self, pieces: &PieceTable) {
        let mut pend: HashMap<ContainerId, Vec<(u64, bool, i64)>> = HashMap::new();
        let mut all: HashMap<ContainerId, Vec<(u64, bool, i64)>> = HashMap::new();
        for (d, committed) in self
            .deltas
            .iter()
            .map(|d| (d, false))
            .chain(self.committed_deltas.iter().map(|d| (d, true)))
        {
            let e = (pos_of(pieces, d.at), d.inclusive, d.delta);
            all.entry(d.container).or_default().push(e);
            if !committed {
                pend.entry(d.container).or_default().push(e);
            }
        }
        let mut out: HashMap<ContainerId, Res> = HashMap::new();
        for (id, v) in all {
            out.entry(id).or_default().all = Deltas::build(v);
        }
        for (id, v) in pend {
            out.entry(id).or_default().pend = Deltas::build(v);
        }
        let mut extras: HashMap<ContainerId, Vec<(u64, i64, bool)>> = HashMap::new();
        for (e, committed) in self
            .extras
            .iter()
            .map(|e| (e, false))
            .chain(self.committed_extras.iter().map(|e| (e, true)))
        {
            if let Some(p) = pieces.logical(e.at) {
                extras
                    .entry(e.container)
                    .or_default()
                    .push((p, e.base_ordinal, committed));
            }
        }
        for (id, mut v) in extras {
            v.sort_by_key(|e| e.0);
            let r = out.entry(id).or_default();
            r.extras = v
                .iter()
                .map(|&(p, b, committed)| {
                    let d = if committed { r.all.d(p) } else { r.pend.d(p) };
                    (p, u64::try_from(b + d).unwrap_or(0))
                })
                .collect();
        }
        self.per = out;
        let ov = |v: &Vec<OverlayContainer>,
                  f: fn(u32) -> ContainerId|
         -> Vec<(u64, ContainerId)> {
            v.iter()
                .enumerate()
                .filter_map(|(i, o)| Some((pieces.logical(o.start)?, f(u32::try_from(i).ok()?))))
                .collect()
        };
        // At the same start the pending (and among those the newest) overlay wins: a frozen or
        // older overlay is superseded by a later reindex.
        let mut starts = ov(&self.frozen, ContainerId::Frozen);
        starts.extend(ov(&self.overlays, ContainerId::Overlay));
        starts.sort_by_key(|e| e.0);
        let mut dedup: Vec<(u64, ContainerId)> = Vec::with_capacity(starts.len());
        for e in starts {
            match dedup.last_mut() {
                Some(l) if l.0 == e.0 => *l = e,
                _ => dedup.push(e),
            }
        }
        self.overlay_starts = dedup;
    }

    /// `D_total(p)`: for the Skeleton's checkpoints and child count.
    pub fn d_all(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.all.d(p))
    }

    pub fn d_all_strict(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.all.d_strict(p))
    }

    pub fn total_all(&self, id: ContainerId) -> i64 {
        self.per.get(&id).map_or(0, |r| r.all.total)
    }

    /// `D_pending(p)`: for pending extra checkpoints and overlays.
    pub fn d_pend(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.pend.d(p))
    }

    /// D for the overlay's own checkpoints / child count: the pending deltas for a pending
    /// overlay, all deltas for a committed (`frozen`) one. `key`: the facts' key.
    pub fn d_overlay(&self, key: ContainerId, frozen: bool, p: u64) -> i64 {
        if frozen {
            self.d_all(key, p)
        } else {
            self.d_pend(key, p)
        }
    }

    pub fn total_overlay(&self, key: ContainerId, frozen: bool) -> i64 {
        self.per
            .get(&key)
            .map_or(0, |r| if frozen { r.all.total } else { r.pend.total })
    }

    /// FACT key of a committed overlay: its start offset (`Base(o)`). After a reopen the fresh
    /// index's native big container sits exactly there, so pending facts about it stay valid in the
    /// sidecar too. (If its start is not an original byte, which cannot happen, `Frozen(k)`.)
    pub fn frozen_key(&self, k: u32) -> ContainerId {
        match self.frozen.get(k as usize).map(|o| o.start) {
            Some(Anchor::Orig(o)) => ContainerId::Base(o),
            _ => ContainerId::Frozen(k),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_codes_roundtrip() {
        for id in [ContainerId::Overlay(3), ContainerId::Frozen(7)] {
            assert_eq!(
                id.overlay_code().and_then(ContainerId::overlay_of),
                Some(id)
            );
        }
        assert_eq!(ContainerId::overlay_of(5), None);
    }

    #[test]
    fn d_respects_inclusive_rule_and_committed_split() {
        let pieces = PieceTable::identity(100);
        let mut p = StructPatch::default();
        let c = ContainerId::Base(1);
        p.deltas.push(ChildDelta {
            container: c,
            at: Anchor::Orig(10),
            inclusive: false,
            delta: 1,
        });
        p.committed_deltas.push(ChildDelta {
            container: c,
            at: Anchor::Orig(20),
            inclusive: true,
            delta: -1,
        });
        p.resolve(&pieces);
        assert_eq!(p.d_all(c, 10), 0);
        assert_eq!(p.d_all(c, 11), 1);
        assert_eq!(p.d_all(c, 20), 0);
        assert_eq!(p.d_all(c, 19), 1);
        assert_eq!(p.total_all(c), 0);
        assert_eq!(p.d_pend(c, 50), 1);
    }

    #[test]
    fn epochs_translate_skeleton_offsets() {
        let mut p = StructPatch::default();
        // Epoch 1: [10, 20) overwritten.
        p.push_epoch(vec![(10, 20)], Vec::new());
        // Epoch 2: 4 bytes replace [30, 32); 34 and 36 stolen from the [32, 40) region.
        p.push_epoch(
            vec![(30, 32)],
            vec![Reloc {
                a: 30,
                b: 32,
                r1: 40,
                stolen: vec![34, 36],
            }],
        );
        assert_eq!(p.skel_fwd(15), None);
        assert_eq!(p.skel_fwd(25), Some(25));
        assert_eq!(p.skel_fwd(31), None);
        assert_eq!(p.skel_fwd(32), Some(34));
        assert_eq!(p.skel_fwd(34), None, "stolen");
        assert_eq!(p.skel_fwd(35), Some(36));
        assert_eq!(p.skel_fwd(37), Some(37));
        assert_eq!(p.skel_fwd(40), Some(40));
        for o in [25u64, 32, 33, 35, 37, 38, 39, 45] {
            let f = p.skel_fwd(o).unwrap();
            assert_eq!(p.skel_inv(f), Some(o), "{o}");
        }
        assert_eq!(p.skel_inv(31), None, "new content");
        assert_eq!(p.skel_inv(15), None, "overwritten");
        let mut prev = 0;
        for o in 0..50 {
            let f = p.skel_fwd_floor(o);
            assert!(f >= prev);
            prev = f;
        }
    }
}
