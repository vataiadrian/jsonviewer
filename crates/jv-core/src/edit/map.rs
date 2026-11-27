//! `EditMap`: darablista + add buffer + szerkezeti folt + undo/redo. Minden változás egy
//! [`Txn`]-ben van leírva úgy, hogy a sidecarból újrajátszva (vagy redo-val) bájtra ugyanazt
//! az állapotot adja — a szerkezeti tényeket tároljuk, nem számoljuk újra.

use super::patch::{ChildDelta, ContainerId, ExtraCheckpoint, OverlayContainer, StructPatch};
use super::pieces::{Anchor, Buf, Piece, PieceTable};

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

#[derive(Clone, Debug)]
pub struct EditMap {
    pub pieces: PieceTable,
    pub add: Vec<u8>,
    pub patch: StructPatch,
    undo: Vec<Txn>,
    redo: Vec<Txn>,
    next_seq: u64,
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
            version: 0,
        }
    }

    pub fn len(&self) -> u64 {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Nincs érvényben lévő szerkesztés (a redo-verem lehet nem üres).
    pub fn is_identity(&self) -> bool {
        self.undo.is_empty() && self.pieces.is_identity() && self.patch.is_empty()
    }

    /// Érvényben lévő (nem visszavont) tranzakciók száma.
    pub fn pending(&self) -> usize {
        self.undo.len()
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

    fn live(&self, a: Anchor) -> bool {
        self.pieces.logical(a).is_some()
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
        let mut reanchored = Vec::new();
        for (i, d) in self.patch.deltas.iter_mut().enumerate() {
            if self.pieces.logical(d.at).is_none() {
                let old = *d;
                d.at = after;
                d.inclusive = true;
                reanchored.push((u32::try_from(i).unwrap_or(u32::MAX), old, *d));
            }
        }
        let mut extras_removed = Vec::new();
        let mut kept = Vec::with_capacity(self.patch.extras.len());
        for (i, e) in std::mem::take(&mut self.patch.extras)
            .into_iter()
            .enumerate()
        {
            if self.live(e.at) {
                kept.push(e);
            } else {
                extras_removed.push((u32::try_from(i).unwrap_or(u32::MAX), e));
            }
        }
        self.patch.extras = kept;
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
                base_ordinal: i64::try_from(ord).unwrap_or(i64::MAX) - self.patch.d(container, pos),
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
        for (i, _, new) in &txn.reanchored {
            match self.patch.deltas.get_mut(*i as usize) {
                Some(d) => *d = *new,
                None => return Err("érvénytelen delta-index".into()),
            }
        }
        for (i, _) in txn.extras_removed.iter().rev() {
            if (*i as usize) < self.patch.extras.len() {
                self.patch.extras.remove(*i as usize);
            } else {
                return Err("érvénytelen checkpoint-index".into());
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
        for (i, e) in &t.extras_removed {
            let i = (*i as usize).min(self.patch.extras.len());
            self.patch.extras.insert(i, *e);
        }
        self.patch
            .deltas
            .truncate(n(self.patch.deltas.len(), t.deltas.len()));
        for (i, old, _) in t.reanchored.iter().rev() {
            if let Some(d) = self.patch.deltas.get_mut(*i as usize) {
                *d = *old;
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
}
