//! Szerkezeti folt: minden, amiben a logikai szerkezet eltér a Skeletontól — gyerekszám-delták,
//! extra checkpointok, overlay-konténerek, és (E2) a helyben véglegesített, de a memóriabeli
//! Skeleton szerint még régi tartalmú tartományok (EDITING-PLAN §3, ARCHITECTURE §15–16).
//! A Skeletonba semmi nem íródik.
//!
//! Gyerek-delta szabály: egy `delta` a konténer azon gyerekeire hat, amelyek logikai kezdete
//! `> pos` (beszúrás, nem inkluzív) illetve `>= pos` (törlés, inkluzív). Így a `D(p)` minden
//! élő gyerekre pontosan a „korábbi logikai testvérek száma − eredeti ordinális”.
//!
//! **Függő és véglegesített rész (E2).** A helyben a .json-ba írt szerkesztések tényei a
//! `committed_*` / `frozen` vektorokba kerülnek: a memóriabeli (régi) Skeletonhoz még kellenek,
//! de a sidecarba nem — újranyitáskor a friss index már tartalmazza őket. A függő tényeket a
//! véglegesítéskor *normalizáljuk*: az extra checkpointok és az overlay-k bázisa elnyeli a
//! véglegesített deltákat, ezért rájuk a `D_függő`, a Skeleton checkpointjaira a `D_összes` hat.

use super::pieces::{Anchor, PieceTable};
use crate::index::ContainerKind;
use std::collections::HashMap;

/// Konténer-azonosító. Az alap-konténert a KEZDŐOFFSETJE azonosítja (nem a Skeleton-beli
/// indexe), így a tény egy újraindexelés után is ugyanarra a konténerre mutat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContainerId {
    /// A virtuális gyökér.
    Root,
    /// Skeleton-beli nagy konténer az eredeti kezdőoffsetjén.
    Base(u64),
    /// Függő overlay (index a `StructPatch::overlays`-ben).
    Overlay(u32),
    /// Véglegesített overlay (index a `StructPatch::frozen`-ben) — csak a munkamenetben él.
    Frozen(u32),
}

/// A [`crate::nav::NodeRef::Big`]-ben: overlay = `OVERLAY_BIT | k`, véglegesített overlay =
/// `OVERLAY_BIT | FROZEN_BIT | k`. Az alap-indexek ennél kisebbek.
pub const OVERLAY_BIT: u32 = 0x8000_0000;
pub const FROZEN_BIT: u32 = 0x4000_0000;

impl ContainerId {
    /// Overlay-azonosító a `NodeRef::Big` kódolásából (alap-indexnél `None`).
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

    /// Overlay `NodeRef::Big`-kódja.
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
    /// Mindig élő anchor (ha egy későbbi szerkesztés kiveszi, átkötjük — lásd `EditMap`).
    pub at: Anchor,
    pub inclusive: bool,
    pub delta: i64,
}

/// Szerkesztéskor felvett checkpoint (a szerkesztett / beszúrt gyerekre és a következő testvérre),
/// hogy a C-szabály a módosított környezetben is teljesüljön. Logikai ordinálisa
/// `base_ordinal + D_függő(pos)` (véglegesített extránál `D_összes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtraCheckpoint {
    pub container: ContainerId,
    pub at: Anchor,
    pub base_ordinal: i64,
}

/// Előléptetett kis konténer vagy nagy beillesztés mini-indexe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayContainer {
    pub start: Anchor,
    /// A záró zárójel (a logikai vég = `logical(last) + 1`).
    pub last: Anchor,
    pub kind: ContainerKind,
    pub child_count: u64,
    /// (gyerek eleje, ordinális a létrehozáskor) — kicsi (≤ span / C), lineárisan keresve.
    pub checkpoints: Vec<(Anchor, u64)>,
}

/// Egy delta-halmaz feloldva: pozíció szerint rendezve, prefix-összeggel.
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

    /// Csak a `p` ELŐTTI deltákat számolja (a `p`-n lévőket nem) — kivett checkpoint kulcsához:
    /// így a halott és élő checkpointok kulcsa együtt is monoton marad.
    pub fn d_strict(&self, p: u64) -> i64 {
        let i = self.pos.partition_point(|&x| x < p);
        self.prefix.get(i).copied().unwrap_or(self.total)
    }

    /// `D(p)`: a `p`-n kezdődő gyerek ordinálisának eltolása.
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

/// Egy konténer feloldott (aktuális verzióra érvényes) foltja.
#[derive(Clone, Debug, Default)]
pub struct Res {
    /// Csak a függő delták (extra checkpointok, függő overlay-k).
    pub pend: Deltas,
    /// Függő + véglegesített delták (a Skeleton checkpointjai és gyerekszáma).
    pub all: Deltas,
    /// (logikai pozíció, logikai ordinális), pozíció szerint rendezve.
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
    /// Véglegesítési „korszakok” (E2/E3): mely eredeti tartományokat írtuk felül (ott a
    /// memóriabeli Skeleton érvénytelen), és mely bájtok csúsztak el (B osztály). A Skeleton
    /// offsetjei korszakonként, sorrendben fordítódnak a mai fizikai helyre.
    pub epochs: Vec<Epoch>,
    per: HashMap<ContainerId, Res>,
    /// Élő overlay-k logikai kezdet szerint.
    overlay_starts: Vec<(u64, ContainerId)>,
}

/// Egy B osztályú régió-újraírás (E3): a régi `[b, r1)` bájtjai közül a `stolen` (whitespace)
/// kiesett, a többi `delta − (előttük ellopottak)`-tal jobbra csúszott; a `[a, b + delta)` új
/// tartalom (a beszúrt érték).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reloc {
    pub a: u64,
    pub b: u64,
    pub r1: u64,
    /// Ellopott régi offsetek, rendezve.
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
            return None; // az új tartalom (nem Skeleton-bájt)
        }
        // A `shifted` szigorúan monoton a nem ellopott bájtokon: bináris keresés.
        let (mut lo, mut hi) = (self.b, self.r1);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.shifted(mid) < p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // Egy ellopott bájt ugyanoda képeződne, mint az utána következő megmaradt.
        while lo < self.r1 && self.stolen.binary_search(&lo).is_ok() {
            lo += 1;
        }
        (lo < self.r1 && self.shifted(lo) == p).then_some(lo)
    }
}

/// Egy véglegesítés: a felülírt tartományok (a korszak ELŐTTI koordinátákban) és a régiók.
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

    /// Van-e függő (a sidecarba tartozó) tény.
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

    /// Egy véglegesítés korszaka (felülírt tartományok + elcsúszott régiók).
    pub fn push_epoch(&mut self, mut stale: Vec<(u64, u64)>, relocs: Vec<Reloc>) {
        stale.retain(|r| r.0 < r.1);
        stale.sort_unstable();
        if stale.is_empty() && relocs.is_empty() {
            return;
        }
        self.epochs.push(Epoch { stale, relocs });
    }

    /// Skeleton-offset → mai fizikai offset; `None`, ha a Skeleton bejegyzése ott érvénytelen
    /// (a tartalmát felülírtuk, vagy ellopott whitespace-re mutatna).
    pub fn skel_fwd(&self, mut o: u64) -> Option<u64> {
        for e in &self.epochs {
            if e.is_stale(o) {
                return None;
            }
            o = e.fwd(o)?;
        }
        Some(o)
    }

    /// Mint a [`Self::skel_fwd`], de érvénytelenségtől függetlenül (monoton kulcs halott
    /// checkpointokhoz).
    pub fn skel_fwd_floor(&self, mut o: u64) -> u64 {
        for e in &self.epochs {
            o = e.fwd_floor(o);
        }
        o
    }

    /// Mai fizikai offset → Skeleton-offset (ha ott a Skeleton egy érvényes bájtja áll).
    pub fn skel_inv(&self, mut p: u64) -> Option<u64> {
        for e in self.epochs.iter().rev() {
            p = e.inv(p)?;
            if e.is_stale(p) {
                return None;
            }
        }
        Some(p)
    }

    /// A feloldott nézet újraszámolása (minden szerkesztés / undo / redo után; O(E log P)).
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
        // Azonos kezdetnél a függő (és azon belül a legújabb) overlay nyer: egy befagyott
        // vagy régebbi overlay-t egy későbbi újraindexelés felülír.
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

    /// `D_összes(p)` — a Skeleton checkpointjaira és gyerekszámára.
    pub fn d_all(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.all.d(p))
    }

    pub fn d_all_strict(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.all.d_strict(p))
    }

    pub fn total_all(&self, id: ContainerId) -> i64 {
        self.per.get(&id).map_or(0, |r| r.all.total)
    }

    /// `D_függő(p)` — a függő extra checkpointokra és overlay-kre.
    pub fn d_pend(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.pend.d(p))
    }

    /// Az overlay saját checkpointjaira / gyerekszámára ható D: függő overlay-nél a függő,
    /// véglegesítettnél (`frozen`) az összes delta. `key`: a tények kulcsa.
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

    /// Egy véglegesített overlay TÉNY-kulcsa: a kezdőoffsetje (`Base(o)`) — újranyitáskor a friss
    /// index natív nagy konténere pontosan ott lesz, így a rá vonatkozó függő tények a sidecarban
    /// is érvényesek. (Ha a kezdete nem eredeti bájt — nem fordulhat elő —, `Frozen(k)`.)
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
        // 1. korszak: [10, 20) felülírva.
        p.push_epoch(vec![(10, 20)], Vec::new());
        // 2. korszak: [30, 32) helyére 4 bájt, a [32, 40) régióból a 34 és 36 ellopva.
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
        assert_eq!(p.skel_fwd(34), None, "ellopott");
        assert_eq!(p.skel_fwd(35), Some(36));
        assert_eq!(p.skel_fwd(37), Some(37));
        assert_eq!(p.skel_fwd(40), Some(40));
        for o in [25u64, 32, 33, 35, 37, 38, 39, 45] {
            let f = p.skel_fwd(o).unwrap();
            assert_eq!(p.skel_inv(f), Some(o), "{o}");
        }
        assert_eq!(p.skel_inv(31), None, "új tartalom");
        assert_eq!(p.skel_inv(15), None, "felülírt");
        let mut prev = 0;
        for o in 0..50 {
            let f = p.skel_fwd_floor(o);
            assert!(f >= prev);
            prev = f;
        }
    }
}
