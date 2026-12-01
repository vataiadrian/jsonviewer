//! Darablista (piece table): a logikai dokumentum az eredeti fájl és az append-only add buffer
//! szeleteiből áll. A fizikai `Source` és a Skeleton eredeti koordinátában marad; a fordítás
//! lekérdezésenként egy bináris keresés (EDITING-PLAN §3).

/// Tartós pozíció: soha nem mozdul, a logikai offset belőle számolódik ([`PieceTable::logical`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Anchor {
    /// Eredeti fájl-offset.
    Orig(u64),
    /// Add-buffer offset.
    Add(u64),
    /// A logikai dokumentum vége (mindig él).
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

/// Egymás utáni, összefűzhető darabok összevonása (az undo így pontosan az identitásba tér vissza).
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
    /// `lstart[i]` = az i. darab logikai kezdete; `lstart[n]` = a teljes hossz.
    lstart: Vec<u64>,
    /// Az Orig darabok indexei eredeti offset szerint (v1-ben a sorrendjük monoton).
    orig_ix: Vec<u32>,
    /// Az Add darabok indexei add-offset szerint rendezve.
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

    /// Darablistából (sidecar-pillanatkép); a hívó ellenőrzi a határokat.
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

    /// Az alapfájl új hossza (E2: helyben hozzáfűzés / csonkolás a fájl végén).
    pub fn set_base_len(&mut self, n: u64) {
        self.base_len = n;
    }

    /// Nincs szerkesztés: a logikai dokumentum bájtra azonos az eredetivel.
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

    /// A logikai `l` pozíciót tartalmazó darab indexe és logikai kezdete (`l < len`).
    pub fn piece_at(&self, l: u64) -> Option<(usize, u64)> {
        if l >= self.len() {
            return None;
        }
        let i = self.lstart.partition_point(|&s| s <= l).checked_sub(1)?;
        Some((i, *self.lstart.get(i)?))
    }

    /// Logikai pozíció → anchor. A dokumentum végén (és azon túl) [`Anchor::End`].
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

    /// Anchor → logikai pozíció; `None`, ha a bájtot kivették.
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

    /// Eredeti offset → logikai pozíció; kivett bájtnál a törlés helye (az előző élő eredeti
    /// darab vége). Monoton, ezért rendezett eredeti listákon bináris keresési kulcs lehet.
    pub fn logical_floor_orig(&self, o: u64) -> u64 {
        let Some(i) = self.find(&self.orig_ix, o) else {
            return 0;
        };
        let (Some(p), Some(&s)) = (self.pieces.get(i), self.lstart.get(i)) else {
            return 0;
        };
        s + (o.min(p.end()) - p.start)
    }

    /// Eredeti konténer-vég (a záró zárójel UTÁNI offset) → logikai.
    pub fn logical_end_orig(&self, end: u64) -> Option<u64> {
        if end == 0 {
            return Some(0);
        }
        self.logical(Anchor::Orig(end - 1)).map(|l| l + 1)
    }

    /// `[at, at + remove)` helyére az `insert` darabok kerülnek; visszaadja a kivett darabokat.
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

    /// Naiv modell: minden logikai bájt anchorja.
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
                // A floor monoton, és élő bájtnál egyezik a logikaival.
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
