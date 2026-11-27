//! Szerkezeti folt: minden, amiben a logikai szerkezet eltér a Skeletontól — gyerekszám-delták,
//! extra checkpointok és overlay-konténerek (EDITING-PLAN §3). A Skeletonba semmi nem íródik.
//!
//! Gyerek-delta szabály: egy `delta` a konténer azon gyerekeire hat, amelyek logikai kezdete
//! `> pos` (beszúrás, nem inkluzív) illetve `>= pos` (törlés, inkluzív). Így a `D(p)` minden
//! élő gyerekre pontosan a „korábbi logikai testvérek száma − eredeti ordinális”.

use super::pieces::{Anchor, PieceTable};
use crate::index::ContainerKind;
use std::collections::HashMap;

/// Konténer-azonosító: a Skeleton indexe vagy overlay. A [`crate::nav::NodeRef::Big`]-ben
/// az overlay a felső bittel kódolt (az alap-Vec az indexelés alatt nő, az „index ≥ alaphossz”
/// séma ütközne).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContainerId {
    Base(u32),
    Overlay(u32),
}

pub const OVERLAY_BIT: u32 = 0x8000_0000;

impl ContainerId {
    pub fn encode(self) -> u32 {
        match self {
            Self::Base(i) => i & !OVERLAY_BIT,
            Self::Overlay(i) => i | OVERLAY_BIT,
        }
    }
    pub fn decode(v: u32) -> Self {
        if v & OVERLAY_BIT != 0 {
            Self::Overlay(v & !OVERLAY_BIT)
        } else {
            Self::Base(v)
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
/// `base_ordinal + D(pos)`.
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

/// Egy konténer feloldott (aktuális verzióra érvényes) foltja.
#[derive(Clone, Debug, Default)]
pub struct Res {
    pos: Vec<u64>,
    incl: Vec<bool>,
    /// `prefix[i]` = a `pos[..i]` deltáinak összege.
    prefix: Vec<i64>,
    delta: Vec<i64>,
    pub total: i64,
    /// (logikai pozíció, logikai ordinális), pozíció szerint rendezve.
    pub extras: Vec<(u64, u64)>,
}

impl Res {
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

#[derive(Clone, Debug, Default)]
pub struct StructPatch {
    pub deltas: Vec<ChildDelta>,
    pub extras: Vec<ExtraCheckpoint>,
    pub overlays: Vec<OverlayContainer>,
    per: HashMap<ContainerId, Res>,
    /// Élő overlay-k logikai kezdet szerint: (pozíció, overlay-index).
    overlay_starts: Vec<(u64, u32)>,
}

impl StructPatch {
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty() && self.extras.is_empty() && self.overlays.is_empty()
    }

    pub fn res(&self, id: ContainerId) -> Option<&Res> {
        self.per.get(&id)
    }

    pub fn overlay_at(&self, l: u64) -> Option<u32> {
        let i = self.overlay_starts.binary_search_by_key(&l, |e| e.0).ok()?;
        self.overlay_starts.get(i).map(|e| e.1)
    }

    /// A feloldott nézet újraszámolása (minden szerkesztés / undo / redo után; O(E log P)).
    pub fn resolve(&mut self, pieces: &PieceTable) {
        let mut per: HashMap<ContainerId, Vec<(u64, bool, i64)>> = HashMap::new();
        for d in &self.deltas {
            let pos = match d.at {
                Anchor::Orig(o) => pieces
                    .logical(d.at)
                    .unwrap_or_else(|| pieces.logical_floor_orig(o)),
                a => pieces.logical(a).unwrap_or(pieces.len()),
            };
            per.entry(d.container)
                .or_default()
                .push((pos, d.inclusive, d.delta));
        }
        let mut out: HashMap<ContainerId, Res> = HashMap::new();
        for (id, mut v) in per {
            v.sort_by_key(|e| e.0);
            let mut r = Res::default();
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
            out.insert(id, r);
        }
        let mut extras: HashMap<ContainerId, Vec<(u64, i64)>> = HashMap::new();
        for e in &self.extras {
            if let Some(p) = pieces.logical(e.at) {
                extras
                    .entry(e.container)
                    .or_default()
                    .push((p, e.base_ordinal));
            }
        }
        for (id, mut v) in extras {
            v.sort_by_key(|e| e.0);
            let r = out.entry(id).or_default();
            if r.prefix.is_empty() {
                r.prefix.push(0);
            }
            let list: Vec<(u64, u64)> = v
                .iter()
                .map(|&(p, b)| (p, u64::try_from(b + r.d(p)).unwrap_or(0)))
                .collect();
            r.extras = list;
        }
        self.per = out;
        self.overlay_starts = self
            .overlays
            .iter()
            .enumerate()
            .filter_map(|(i, o)| Some((pieces.logical(o.start)?, u32::try_from(i).ok()?)))
            .collect();
        self.overlay_starts.sort_by_key(|e| e.0);
    }

    /// `D(p)` egy konténerre (0, ha nincs foltja).
    pub fn d(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.d(p))
    }

    pub fn d_strict(&self, id: ContainerId, p: u64) -> i64 {
        self.per.get(&id).map_or(0, |r| r.d_strict(p))
    }

    pub fn total(&self, id: ContainerId) -> i64 {
        self.per.get(&id).map_or(0, |r| r.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_id_roundtrip() {
        for id in [
            ContainerId::Base(0),
            ContainerId::Base(7),
            ContainerId::Overlay(3),
        ] {
            assert_eq!(ContainerId::decode(id.encode()), id);
        }
    }

    #[test]
    fn d_respects_inclusive_rule() {
        let pieces = PieceTable::identity(100);
        let mut p = StructPatch::default();
        let c = ContainerId::Base(1);
        p.deltas.push(ChildDelta {
            container: c,
            at: Anchor::Orig(10),
            inclusive: false,
            delta: 1,
        });
        p.deltas.push(ChildDelta {
            container: c,
            at: Anchor::Orig(20),
            inclusive: true,
            delta: -1,
        });
        p.resolve(&pieces);
        assert_eq!(p.d(c, 10), 0);
        assert_eq!(p.d(c, 11), 1);
        assert_eq!(p.d(c, 20), 0);
        assert_eq!(p.d(c, 19), 1);
        assert_eq!(p.total(c), 0);
    }
}
