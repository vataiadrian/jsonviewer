//! Piece table: the logical document is made of slices of the original file and the
//! append-only add buffer. The physical `Source` and the Skeleton stay in original coordinates;
//! translation is one binary search per query (ARCHITECTURE.md §10.1).

/// Durable position: never moves; the logical offset is derived from it
/// ([`PieceTable::logical`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Anchor {
    /// Offset in the original file.
    Orig(u64),
    /// Offset in the add buffer.
    Add(u64),
    /// End of the logical document (always live).
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Buf {
    Orig,
    Add,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Piece {
    pub buf: Buf,
    pub start: u64,
    pub len: u64,
}

impl Piece {
    pub fn end(&self) -> u64 {
        self.start + self.len
    }

    fn joins(&self, next: &Piece) -> bool {
        self.buf == next.buf && self.end() == next.start
    }

    fn anchor_at(&self, off: u64) -> Anchor {
        match self.buf {
            Buf::Orig => Anchor::Orig(self.start + off),
            Buf::Add => Anchor::Add(self.start + off),
        }
    }
}

/// Merge adjacent, concatenable pieces (so undo returns exactly to the identity).
fn merged(pieces: impl IntoIterator<Item = Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    for p in pieces {
        if p.len == 0 {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.joins(&p) => last.len += p.len,
            _ => out.push(p),
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct PieceTable {
    pieces: Vec<Piece>,
    /// `lstart[i]` = logical start of piece i; `lstart[n]` = total length.
    lstart: Vec<u64>,
    /// Indices of the Orig pieces by original offset (in v1 their order is monotonic).
    orig_ix: Vec<u32>,
    /// Indices of the Add pieces, sorted by add offset.
    add_ix: Vec<u32>,
    base_len: u64,
}

impl PieceTable {
    pub fn identity(base_len: u64) -> Self {
        let mut t = Self {
            pieces: merged([Piece {
                buf: Buf::Orig,
                start: 0,
                len: base_len,
            }]),
            lstart: Vec::new(),
            orig_ix: Vec::new(),
            add_ix: Vec::new(),
            base_len,
        };
        t.rebuild();
        t
    }

    fn rebuild(&mut self) {
        self.lstart.clear();
        let mut acc = 0u64;
        for p in &self.pieces {
            self.lstart.push(acc);
            acc += p.len;
        }
        self.lstart.push(acc);
        let idx = |b: Buf| -> Vec<u32> {
            let mut v: Vec<u32> = (0..self.pieces.len())
                .filter(|&i| self.pieces.get(i).is_some_and(|p| p.buf == b))
                .filter_map(|i| u32::try_from(i).ok())
                .collect();
            v.sort_by_key(|&i| self.pieces.get(i as usize).map_or(0, |p| p.start));
            v
        };
        self.orig_ix = idx(Buf::Orig);
        self.add_ix = idx(Buf::Add);
    }

    pub fn len(&self) -> u64 {
        self.lstart.last().copied().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn base_len(&self) -> u64 {
        self.base_len
    }

    /// From a piece list (sidecar snapshot); the caller checks the bounds.
    pub fn from_pieces(base_len: u64, pieces: &[Piece]) -> Self {
        let mut t = Self {
            pieces: merged(pieces.iter().copied()),
            lstart: Vec::new(),
            orig_ix: Vec::new(),
            add_ix: Vec::new(),
            base_len,
        };
        t.rebuild();
        t
    }

    /// New length of the base file (E2: in-place append / truncation at the end of the file).
    pub fn set_base_len(&mut self, n: u64) {
        self.base_len = n;
    }

    /// No edits: the logical document is byte-identical to the original.
    pub fn is_identity(&self) -> bool {
        match self.pieces.as_slice() {
            [] => self.base_len == 0,
            [p] => p.buf == Buf::Orig && p.start == 0 && p.len == self.base_len,
            _ => false,
        }
    }

    pub fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    /// Index and logical start of the piece containing logical position `l` (`l < len`).
    pub fn piece_at(&self, l: u64) -> Option<(usize, u64)> {
        if l >= self.len() {
            return None;
        }
        let i = self.lstart.partition_point(|&s| s <= l).checked_sub(1)?;
        Some((i, *self.lstart.get(i)?))
    }

    /// Logical position → anchor. At (and past) the end of the document, [`Anchor::End`].
    pub fn anchor(&self, l: u64) -> Anchor {
        match self.piece_at(l) {
            Some((i, s)) => self
                .pieces
                .get(i)
                .map_or(Anchor::End, |p| p.anchor_at(l - s)),
            None => Anchor::End,
        }
    }

    fn find(&self, ix: &[u32], o: u64) -> Option<usize> {
        let j = ix
            .partition_point(|&i| self.pieces.get(i as usize).is_some_and(|p| p.start <= o))
            .checked_sub(1)?;
        ix.get(j).map(|&i| i as usize)
    }

    /// Anchor → logical position; `None` if the byte was removed.
    pub fn logical(&self, a: Anchor) -> Option<u64> {
        let (ix, o) = match a {
            Anchor::End => return Some(self.len()),
            Anchor::Orig(o) => (&self.orig_ix, o),
            Anchor::Add(o) => (&self.add_ix, o),
        };
        let i = self.find(ix, o)?;
        let p = self.pieces.get(i)?;
        (o < p.end()).then(|| self.lstart.get(i).map(|s| s + (o - p.start)))?
    }

    /// Original offset → logical position; for a removed byte, the deletion point (end of the
    /// previous live original piece). Monotonic, so usable as a binary-search key on sorted
    /// original lists.
    pub fn logical_floor_orig(&self, o: u64) -> u64 {
        let Some(i) = self.find(&self.orig_ix, o) else {
            return 0;
        };
        let (Some(p), Some(&s)) = (self.pieces.get(i), self.lstart.get(i)) else {
            return 0;
        };
        s + (o.min(p.end()) - p.start)
    }

    /// Original container end (offset AFTER the closing bracket) → logical.
    pub fn logical_end_orig(&self, end: u64) -> Option<u64> {
        if end == 0 {
            return Some(0);
        }
        self.logical(Anchor::Orig(end - 1)).map(|l| l + 1)
    }

    /// Replace `[at, at + remove)` with the `insert` pieces; returns the removed pieces.
    pub fn splice(&mut self, at: u64, remove: u64, insert: &[Piece]) -> Vec<Piece> {
        let at = at.min(self.len());
        let end = at.saturating_add(remove).min(self.len());
        let (mut before, mut removed, mut after) = (Vec::new(), Vec::new(), Vec::new());
        let mut pos = 0u64;
        for p in &self.pieces {
            let (ps, pe) = (pos, pos + p.len);
            pos = pe;
            let cut = |a: u64, b: u64| -> Option<Piece> {
                let (a, b) = (a.max(ps), b.min(pe));
                (a < b).then(|| Piece {
                    buf: p.buf,
                    start: p.start + (a - ps),
                    len: b - a,
                })
            };
            before.extend(cut(0, at));
            removed.extend(cut(at, end));
            after.extend(cut(end, u64::MAX));
        }
        self.pieces = merged(
            before
                .into_iter()
                .chain(insert.iter().copied())
                .chain(after),
        );
        self.rebuild();
        merged(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Naive model: the anchor of every logical byte.
    fn model(base: u64) -> Vec<Anchor> {
        (0..base).map(Anchor::Orig).collect()
    }

    fn check(t: &PieceTable, m: &[Anchor]) {
        assert_eq!(t.len(), m.len() as u64);
        for (l, &a) in m.iter().enumerate() {
            assert_eq!(t.anchor(l as u64), a);
            assert_eq!(t.logical(a), Some(l as u64));
        }
        assert_eq!(t.anchor(m.len() as u64), Anchor::End);
    }

    #[test]
    fn identity_and_undo_back_to_identity() {
        let mut t = PieceTable::identity(100);
        assert!(t.is_identity());
        let ins = [Piece {
            buf: Buf::Add,
            start: 0,
            len: 5,
        }];
        let removed = t.splice(10, 20, &ins);
        assert!(!t.is_identity());
        assert_eq!(t.len(), 85);
        assert_eq!(t.logical(Anchor::Orig(15)), None);
        assert_eq!(t.logical_floor_orig(15), 10);
        assert_eq!(t.logical(Anchor::Orig(30)), Some(15));
        assert_eq!(t.logical_end_orig(100), Some(85));
        t.splice(10, 5, &removed);
        assert!(t.is_identity());
    }

    proptest! {
        #[test]
        fn matches_naive_model(ops in prop::collection::vec((0u64..400, 0u64..40, 0u64..12), 1..60)) {
            let base = 200u64;
            let mut t = PieceTable::identity(base);
            let mut m = model(base);
            let mut add = 0u64;
            let mut undo: Vec<(u64, u64, Vec<Piece>)> = Vec::new();
            for (at, rem, ins) in ops {
                let at = at % (m.len() as u64 + 1);
                let rem = rem.min(m.len() as u64 - at);
                let piece = Piece { buf: Buf::Add, start: add, len: ins };
                let removed = t.splice(at, rem, &[piece]);
                let (a, r) = (at as usize, rem as usize);
                m.splice(a..a + r, (add..add + ins).map(Anchor::Add));
                add += ins;
                undo.push((at, ins, removed));
                check(&t, &m);
                // The floor is monotonic and equals the logical position for live bytes.
                let mut prev = 0;
                for o in 0..base {
                    let f = t.logical_floor_orig(o);
                    prop_assert!(f >= prev);
                    prev = f;
                    if let Some(l) = t.logical(Anchor::Orig(o)) {
                        prop_assert_eq!(f, l);
                    }
                }
            }
            while let Some((at, ins, removed)) = undo.pop() {
                t.splice(at, ins, &removed);
            }
            prop_assert!(t.is_identity());
        }
    }
}
