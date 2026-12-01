//! `EditMap`: darablista + add buffer + szerkezeti folt + undo/redo. Minden változás egy
//! [`Txn`]-ben van leírva úgy, hogy a sidecarból újrajátszva (vagy redo-val) bájtra ugyanazt
//! az állapotot adja — a szerkezeti tényeket tároljuk, nem számoljuk újra.

use super::patch::{
    ChildDelta, ContainerId, Deltas, ExtraCheckpoint, OverlayContainer, Reloc, StructPatch,
};
use super::pieces::{Anchor, Buf, Piece, PieceTable};
use std::collections::HashMap;

/// A sor-modell igazítása (a jv-app `RowModel`-jén alkalmazva).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowSplice {
    pub parent: Vec<u64>,
    pub at: u64,
    pub removed: u64,
    pub inserted: u64,
    /// Lecserélt konténer-érték útvonala: a kinyitott részfája elavult, be kell csukni.
    pub collapse: Option<Vec<u64>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Txn {
    pub seq: u64,
    pub at: u64,
    pub removed: Vec<Piece>,
    pub inserted: Vec<Piece>,
    /// (index a `deltas`-ban, régi, új) — a kivett anchorú delták átkötése.
    pub reanchored: Vec<(u32, ChildDelta, ChildDelta)>,
    /// (index a szerkesztés ELŐTTI `extras`-ban, növekvő) — a kivett anchorú extra checkpointok.
    pub extras_removed: Vec<(u32, ExtraCheckpoint)>,
    /// Ugyanez a véglegesített (helyben már beírt) tényekre (E2; a sidecarba nem kerül).
    pub committed_reanchored: Vec<(u32, ChildDelta, ChildDelta)>,
    pub committed_extras_removed: Vec<(u32, ExtraCheckpoint)>,
    pub deltas: Vec<ChildDelta>,
    pub extras: Vec<ExtraCheckpoint>,
    pub overlays: Vec<OverlayContainer>,
    pub rows: RowSplice,
    pub label: String,
}

impl Txn {
    pub fn removed_len(&self) -> u64 {
        self.removed.iter().map(|p| p.len).sum()
    }
    pub fn inserted_len(&self) -> u64 {
        self.inserted.iter().map(|p| p.len).sum()
    }
}

/// Egy új szerkesztés szerkezeti tényei, a splice UTÁNI logikai koordinátákban.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// (konténer, pozíció, inkluzív, delta)
    pub deltas: Vec<(ContainerId, u64, bool, i64)>,
    /// (konténer, gyerek eleje, logikai ordinális)
    pub extras: Vec<(ContainerId, u64, u64)>,
}

/// Egy helyben véglegesített szakasz (E2), a véglegesítés ELŐTTI logikai koordinátákban.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// A szakasz logikai kezdete és az új tartalom (L) hossza.
    pub ls: u64,
    pub l_len: u64,
    /// L után ennyi eredeti bájt (vessző + whitespace a sorvégig) íródott át szintén.
    pub tail_len: u64,
    /// A felülírt eredeti rés `[a, b)`; a fizikai régió `[a, a + region_len)`.
    pub a: u64,
    pub b: u64,
    pub region_len: u64,
    /// B osztály (E3): a `[b, b + tail_len)` régióból ellopott whitespace régi offsetjei;
    /// üres: A osztály (legfeljebb egy vessző költözik).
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

/// A véglegesítés tény-szétválasztásához: egy szakasz logikai tartománya (`[ls, le]`, plusz a
/// mögötte álló whitespace / vessző `ext_end`-ig) és hogy beíródott-e.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanRange {
    pub ls: u64,
    pub le: u64,
    pub ext_end: u64,
    pub written: bool,
}

/// A sidecarba írt pillanatkép (E2): a véglegesítés után megmaradt függő állapot.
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
    /// Egy korábbi véglegesítés után megmaradt, egyenként már vissza nem vonható függő
    /// szakaszok száma (a sidecar pillanatképéből).
    baseline: usize,
    /// Minden változásnál nő (cache-kulcs).
    pub version: u64,
}

impl EditMap {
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
        }
    }

    pub fn len(&self) -> u64 {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Nincs érvényben lévő szerkesztés, és a logikai szerkezet is egyezik a Skeletonnal
    /// (a redo-verem lehet nem üres).
    pub fn is_identity(&self) -> bool {
        self.undo.is_empty()
            && self.baseline == 0
            && self.pieces.is_identity()
            && self.patch.is_empty()
    }

    /// Nem véglegesített módosítások: az érvényben lévő tranzakciók + egy korábbi véglegesítés
    /// után megmaradt szakaszok.
    pub fn pending(&self) -> usize {
        self.baseline + self.undo.len()
    }

    /// Van-e egyenként visszavonható lépés.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn applied(&self) -> &[Txn] {
        &self.undo
    }

    pub fn last_label(&self) -> Option<&str> {
        self.undo.last().map(|t| t.label.as_str())
    }

    /// Bájtok az add bufferbe; a visszaadott darab beszúrható.
    pub fn push_add(&mut self, bytes: &[u8]) -> Piece {
        let start = self.add.len() as u64;
        self.add.extend_from_slice(bytes);
        Piece {
            buf: Buf::Add,
            start,
            len: bytes.len() as u64,
        }
    }

    /// Új szerkesztés: splice + a szerkezeti tények rögzítése. A redo-verem törlődik.
    pub fn commit(
        &mut self,
        at: u64,
        remove: u64,
        insert: Vec<Piece>,
        facts: &Facts,
        rows: RowSplice,
        label: String,
    ) -> u64 {
        let removed = self.pieces.splice(at, remove, &insert);
        let ins_len: u64 = insert.iter().map(|p| p.len).sum();
        let after = self.pieces.anchor(at + ins_len);
        // Kivett anchorú delták átkötése a kivett tartomány utáni első bájtra (inkluzív).
        let pieces = &self.pieces;
        let reanchor = |v: &mut Vec<ChildDelta>| {
            let mut out = Vec::new();
            for (i, d) in v.iter_mut().enumerate() {
                if pieces.logical(d.at).is_none() {
                    let old = *d;
                    d.at = after;
                    d.inclusive = true;
                    out.push((u32::try_from(i).unwrap_or(u32::MAX), old, *d));
                }
            }
            out
        };
        let reanchored = reanchor(&mut self.patch.deltas);
        let committed_reanchored = reanchor(&mut self.patch.committed_deltas);
        let prune = |v: &mut Vec<ExtraCheckpoint>| {
            let mut removed = Vec::new();
            let mut kept = Vec::with_capacity(v.len());
            for (i, e) in std::mem::take(v).into_iter().enumerate() {
                if pieces.logical(e.at).is_some() {
                    kept.push(e);
                } else {
                    removed.push((u32::try_from(i).unwrap_or(u32::MAX), e));
                }
            }
            *v = kept;
            removed
        };
        let extras_removed = prune(&mut self.patch.extras);
        let committed_extras_removed = prune(&mut self.patch.committed_extras);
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
        let txn = Txn {
            seq: self.next_seq,
            at,
            removed,
            inserted: insert,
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
        self.undo.push(txn);
        seq
    }

    /// Overlay-konténerek hozzáadása a legutóbbi tranzakcióhoz (előléptetés a splice után).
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

    /// Egy tárolt tranzakció alkalmazása (redo, sidecar-újrajátszás). `Err`: nem illeszkedik.
    pub fn apply_forward(&mut self, txn: &Txn) -> Result<(), String> {
        if txn.at > self.len() || txn.at + txn.removed_len() > self.len() {
            return Err(format!(
                "a {}. tranzakció a dokumentumon kívül esik",
                txn.seq
            ));
        }
        let removed = self.pieces.splice(txn.at, txn.removed_len(), &txn.inserted);
        if removed != txn.removed {
            return Err(format!(
                "a {}. tranzakció kivett darabjai eltérnek",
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
                    None => return Err("érvénytelen delta-index".into()),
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
                    return Err("érvénytelen checkpoint-index".into());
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

    /// Visszavonás; a visszavont tranzakciót adja (a sidecarba `Undo` rekord kerül).
    pub fn undo(&mut self) -> Option<&Txn> {
        let t = self.undo.pop()?;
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
        self.pieces.splice(t.at, t.inserted_len(), &t.removed);
        self.patch.resolve(&self.pieces);
        self.version += 1;
        self.redo.push(t);
        self.redo.last()
    }

    /// Újra végrehajtás; a végrehajtott tranzakciót adja.
    pub fn redo(&mut self) -> Option<&Txn> {
        let t = self.redo.pop()?;
        if self.apply_forward(&t).is_err() {
            return None;
        }
        self.undo.push(t);
        self.undo.last()
    }

    /// Sidecar-újrajátszás: tárolt tranzakció felvétele az undo-verembe.
    pub fn replay(&mut self, txn: Txn) -> Result<(), String> {
        self.apply_forward(&txn)?;
        self.redo.clear();
        self.undo.push(txn);
        Ok(())
    }

    /// A redo-verem eldobása (egy félresikerült commit visszagörgetése után).
    pub fn forget_redo(&mut self) {
        self.redo.clear();
    }

    /// Minden szerkesztés eldobása (Sidecar elvetése).
    pub fn reset(&mut self) {
        *self = Self::new(self.pieces.base_len());
    }

    /// A sidecarba írandó pillanatkép (a véglegesítés után megmaradt függő állapot).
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

    /// Pillanatkép betöltése (sidecar-újrajátszás); az add buffer már a helyén van.
    pub fn load_snapshot(&mut self, s: &Snapshot) -> Result<(), String> {
        let add_len = self.add.len() as u64;
        for p in &s.pieces {
            let ok = match p.buf {
                Buf::Orig => p.end() <= s.base_len,
                Buf::Add => p.end() <= add_len,
            };
            if !ok {
                return Err("a pillanatkép darabjai kilógnak".into());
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
        self.redo.clear();
        self.baseline = usize::try_from(s.baseline).unwrap_or(0);
        self.version += 1;
        Ok(())
    }

    /// E2: a helyben beírt szakaszok visszaolvasztása. A beírt bájtok eredeti (Orig) darabbá
    /// válnak (a kitöltéssel együtt — a logikai nézet így bájtra egyezik a lemezzel), a tényeik
    /// a `committed_*` / `frozen` vektorokba kerülnek, a függő tények bázisa elnyeli a most
    /// véglegesített deltákat, a felülírt régi tartalom `stale` lesz. Az előzmények törlődnek
    /// (a beírt lépések nem vonhatók vissza egyenként). `spans`: MINDEN szakasz (a tények
    /// szétválogatásához), `written`: a beírtak; `new_base_len`: a fájl új hossza.
    pub fn materialize(&mut self, spans: &[SpanRange], written: &[Written], new_base_len: u64) {
        let pieces = &self.pieces;
        let pos = |a: Anchor| match a {
            Anchor::Orig(o) => pieces
                .logical(a)
                .unwrap_or_else(|| pieces.logical_floor_orig(o)),
            a => pieces.logical(a).unwrap_or(pieces.len()),
        };
        // 1) Melyik szakaszhoz tartozik egy pozíció? (Szigorú tartalmazás előbb, utána a
        //    szakasz mögötti whitespace / vessző.) Nem találatnál: semleges → véglegesített.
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
        // Overlay: függő, ha függő szakaszt tartalmaz, vagy függő tény hivatkozik rá.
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
        // 2) Normalizálás: a függő extrák / overlay-k bázisa elnyeli a most véglegesített deltákat.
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
        // A korábban már véglegesített delták: a függőből véglegesítettbe átkerülő tény
        // (`base + D_függő` → `base' + D_összes`) bázisából ezeket ki kell vonni.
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
        // Overlay-k újraszámozása: függők sorrendben, a többi a `frozen` végére.
        // Halott (kivett kezdetű) overlay-k — a konténerüket egy szerkesztés lecserélte — kiesnek;
        // a rájuk mutató tényekkel együtt (az előzmények úgyis törlődnek).
        // Az overlay-k halott (kivett) checkpointjai kiesnek: a lenti anchor-átírás különben a
        // felülírt régió elejére „élesztené” őket, régi ordinálissal.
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
                // Befagy: innentől `D_összes` hat rá (lásd fent a bázis-igazítást).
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
        // A korábbi véglegesítésekből megmaradt, overlay-kulcsú tények is az új számozást kapják.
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
        // A felülírt (régi) tartalomban kezdődő alap-konténerek halottak: a tényeiket eldobjuk,
        // hogy egy ugyanott kezdődő, most befagyott overlay kulcsával (`Base(o)`) ne keveredjenek.
        let dead = |c: ContainerId| match c {
            ContainerId::Base(o) => written.iter().any(|w| o >= w.a && o < w.b),
            _ => false,
        };
        let p = &mut self.patch;
        p.deltas.retain(|d| !dead(d.container));
        p.extras.retain(|e| !dead(e.container));
        p.committed_deltas.retain(|d| !dead(d.container));
        p.committed_extras.retain(|e| !dead(e.container));
        // 3) Anchor-átírás a beírt szakaszokra (a régi leképezéssel, a splice előtt).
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
                        // Kivett régi tartalom (halott anchor): a régió elejére.
                        return if w.region_len > 0 {
                            Anchor::Orig(w.a)
                        } else {
                            Anchor::End
                        };
                    }
                    Anchor::Orig(o) if o >= w.b && o < w.b + w.tail_len => {
                        // B osztály: a régió bájtjai elcsúsztak (az ellopottak a következő
                        // megmaradt bájt helyére); A osztály: az áthelyezett vessző / sorvégi
                        // whitespace közvetlenül L után.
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
        // A befagyott overlay-k tény-kulcsa a (most már eredeti) kezdőoffsetjük.
        for o in p.frozen.iter_mut() {
            o.start = map_anchor(o.start);
        }
        // A meglévő alap-konténerek kulcsa (mai fizikai kezdőoffset) a B osztályú régióban
        // továbbcsúszik. CSAK a régi `Base` kulcsokra: a most befagyó overlay-k tényei még
        // `Frozen` kulcsúak, és a kezdetük már az új koordinátában van.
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
        // Egy most befagyó overlay a teljes jelenlegi állapotot tükrözi: az ugyanazon a kezdeten
        // már meglévő (`Base(o)` kulcsú) tények egy általa elfedett régebbi konténerhez tartoznak
        // (egy korábbi befagyott overlay vagy a régi Skeleton konténere) — kétszer nem számíthatnak.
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
        // 4) Splice hátulról előre: a beírt régió eredeti darab lesz.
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
        self.redo.clear();
        self.patch.resolve(&self.pieces);
        self.version += 1;
    }
}
