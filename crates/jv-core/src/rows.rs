//! Virtualizált sor-modell: csak a KINYITOTT csomópontokat tárolja (felhasználó-arányos memória).
//!
//! Sorok: a virtuális gyökér gyerekei (mélység 0), alattuk a kinyitott konténerek gyerekei
//! pre-order sorrendben. Záró zárójel-sor nincs. Egy sor azonosítója az ordinal-útvonal.
//!
//! `row → path`: szintenként bináris keresés a kinyitott gyerekek prefix-összegein, O(mélység × log E).
//! Minden mutáció iteratív (a mély láncok nem okoznak stack overflow-t).

#[derive(Debug, Default)]
struct Exp {
    child_count: u64,
    /// Kinyitott gyerekek, ordinal szerint rendezve.
    kids: Vec<(u64, Exp)>,
    /// `prefix[i]` = a `kids[..i]` részfáinak látható sorszáma összesen.
    prefix: Vec<u64>,
    /// Látható sorok e csomópont alatt (önmaga nélkül).
    rows: u64,
}

/// Iteratív drop: egy több tízezer szint mély kinyitott lánc rekurzív drop-ja stack overflow lenne.
impl Drop for Exp {
    fn drop(&mut self) {
        let mut stack = std::mem::take(&mut self.kids);
        while let Some((_, mut k)) = stack.pop() {
            stack.append(&mut k.kids);
        }
    }
}

impl Exp {
    fn leaf(child_count: u64) -> Self {
        Self {
            child_count,
            kids: Vec::new(),
            prefix: Vec::new(),
            rows: child_count,
        }
    }

    fn recompute(&mut self) {
        self.prefix.clear();
        let mut acc = 0u64;
        for (_, k) in &self.kids {
            self.prefix.push(acc);
            acc += k.rows;
        }
        self.rows = self.child_count + acc;
    }

    fn kid_index(&self, ordinal: u64) -> Result<usize, usize> {
        self.kids.binary_search_by_key(&ordinal, |(o, _)| *o)
    }

    fn kid_row(&self, i: usize) -> u64 {
        self.kids.get(i).map_or(0, |(o, _)| *o) + self.prefix.get(i).copied().unwrap_or(0)
    }
}

#[derive(Debug, Default)]
pub struct RowModel {
    root: Exp,
}

impl RowModel {
    /// `root_children`: a virtuális gyökér gyerekszáma (indexelés közben növekszik).
    pub fn new(root_children: u64) -> Self {
        Self {
            root: Exp::leaf(root_children),
        }
    }

    pub fn row_count(&self) -> u64 {
        self.root.rows
    }

    /// Hány csomópont van kinyitva (a gyökér nélkül) — memória-diagnosztika és tesztek.
    pub fn expanded_count(&self) -> usize {
        let mut n = 0;
        let mut stack = vec![&self.root];
        while let Some(e) = stack.pop() {
            n += e.kids.len();
            stack.extend(e.kids.iter().map(|(_, k)| k));
        }
        n
    }

    /// A kinyitott csomópontok útvonalai pre-order sorrendben (szülő a gyerekei előtt), legfeljebb
    /// `limit` darab. Bármely prefixe ős-zárt: minden visszaadott útvonal összes őse is benne van —
    /// így sorban visszajátszva (újratöltés után) mindig kinyitható.
    pub fn expanded_paths(&self, limit: usize) -> Vec<Vec<u64>> {
        let mut out = Vec::new();
        let mut stack: Vec<(Vec<u64>, &Exp)> = self
            .root
            .kids
            .iter()
            .rev()
            .map(|(o, k)| (vec![*o], k))
            .collect();
        while let Some((p, e)) = stack.pop() {
            if out.len() >= limit {
                break;
            }
            for (o, k) in e.kids.iter().rev() {
                let mut c = p.clone();
                c.push(*o);
                stack.push((c, k));
            }
            out.push(p);
        }
        out
    }

    /// Sor → ordinal-útvonal.
    pub fn resolve(&self, row: u64) -> Option<Vec<u64>> {
        let mut out = Vec::new();
        let mut e = &self.root;
        let mut r = row;
        loop {
            if r >= e.rows {
                return None;
            }
            // Első kinyitott gyerek, amelynek sora > r (bináris keresés a monoton kid_row-on).
            let (mut lo, mut hi) = (0usize, e.kids.len());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if e.kid_row(mid) <= r {
                    lo = mid + 1
                } else {
                    hi = mid
                }
            }
            let Some(j) = lo.checked_sub(1) else {
                out.push(r);
                return Some(out);
            };
            let (ord, kid) = e.kids.get(j)?;
            let row_j = e.kid_row(j);
            if r == row_j {
                out.push(*ord);
                return Some(out);
            }
            let sub = r - row_j - 1;
            if sub < kid.rows {
                out.push(*ord);
                e = kid;
                r = sub;
            } else {
                out.push(ord + 1 + (sub - kid.rows));
                return Some(out);
            }
        }
    }

    /// Útvonal → sor. `None`, ha egy ős nincs kinyitva vagy az ordinal érvénytelen.
    pub fn row_of(&self, path: &[u64]) -> Option<u64> {
        let mut e = &self.root;
        let mut total = 0u64;
        for (d, &ord) in path.iter().enumerate() {
            if ord >= e.child_count {
                return None;
            }
            let before = match e.kid_index(ord) {
                Ok(i) | Err(i) => i,
            };
            total += ord
                + e.prefix
                    .get(before)
                    .copied()
                    .unwrap_or_else(|| e.rows - e.child_count);
            if d + 1 == path.len() {
                return Some(total);
            }
            let i = e.kid_index(ord).ok()?;
            e = &e.kids.get(i)?.1;
            total += 1;
        }
        None
    }

    pub fn is_expanded(&self, path: &[u64]) -> bool {
        let mut e = &self.root;
        for &ord in path {
            match e.kid_index(ord) {
                Ok(i) => match e.kids.get(i) {
                    Some((_, k)) => e = k,
                    None => return false,
                },
                Err(_) => return false,
            }
        }
        true
    }

    /// Lemegy az útvonalon (hiányzó csomópontot `create(mélység)` gyerekszámával létrehoz, ha
    /// az `Some`), alkalmazza `f`-et, majd alulról felfelé újraszámolja az összegeket.
    fn walk_mut(
        &mut self,
        path: &[u64],
        mut create: impl FnMut(usize) -> Option<u64>,
        f: impl FnOnce(&mut Exp),
    ) -> bool {
        let mut chain: Vec<(Exp, usize)> = Vec::with_capacity(path.len());
        let mut cur = std::mem::take(&mut self.root);
        let mut ok = true;
        for (d, &ord) in path.iter().enumerate() {
            if ord >= cur.child_count {
                ok = false;
                break;
            }
            let idx = match cur.kid_index(ord) {
                Ok(i) => i,
                Err(i) => match create(d) {
                    Some(n) => {
                        cur.kids.insert(i, (ord, Exp::leaf(n)));
                        i
                    }
                    None => {
                        ok = false;
                        break;
                    }
                },
            };
            let child = cur
                .kids
                .get_mut(idx)
                .map(|(_, k)| std::mem::take(k))
                .unwrap_or_default();
            chain.push((cur, idx));
            cur = child;
        }
        if ok {
            f(&mut cur);
        }
        cur.recompute();
        while let Some((mut parent, idx)) = chain.pop() {
            if let Some(slot) = parent.kids.get_mut(idx) {
                slot.1 = cur;
            }
            parent.recompute();
            cur = parent;
        }
        self.root = cur;
        ok
    }

    /// Kinyit egy csomópontot (az őseinek már kinyitva kell lenniük).
    pub fn expand(&mut self, path: &[u64], child_count: u64) -> bool {
        if path.is_empty() {
            return false;
        }
        let last = path.len() - 1;
        self.walk_mut(path, |d| (d == last).then_some(child_count), |_| {})
    }

    /// Becsukja a csomópontot és vele a teljes kinyitott részfáját.
    pub fn collapse(&mut self, path: &[u64]) -> bool {
        let Some((&last, parent)) = path.split_last() else {
            return false;
        };
        let mut removed = false;
        self.walk_mut(
            parent,
            |_| None,
            |e| {
                if let Ok(i) = e.kid_index(last) {
                    e.kids.remove(i);
                    removed = true;
                }
            },
        );
        removed
    }

    pub fn toggle(&mut self, path: &[u64], child_count: u64) -> bool {
        if self.is_expanded(path) {
            self.collapse(path)
        } else {
            self.expand(path, child_count)
        }
    }

    /// Kinyitott csomópont (vagy `[]` = gyökér) gyerekszámának frissítése (növekvő nagy konténer).
    pub fn set_count(&mut self, path: &[u64], child_count: u64) -> bool {
        self.walk_mut(
            path,
            |_| None,
            |e| {
                e.child_count = child_count;
                // Ha a gyerekszám csökkenne, a már nem létező kinyitott gyerekeket eldobjuk.
                e.kids.retain(|(o, _)| *o < child_count);
            },
        )
    }

    /// Szerkesztés (EDITING-PLAN §4): a `path` konténer `[at, at + removed)` gyerekei helyére
    /// `inserted` új gyerek kerül. A kiesők kinyitott részfája eldobódik, a későbbi kinyitott
    /// gyerekek ordinálisa `inserted − removed`-del csúszik. `false`, ha a konténer nincs kinyitva
    /// (a gyökér `[]` mindig az) — ilyenkor nincs mit igazítani.
    pub fn splice_children(&mut self, path: &[u64], at: u64, removed: u64, inserted: u64) -> bool {
        if !self.is_expanded(path) {
            return false;
        }
        self.walk_mut(
            path,
            |_| None,
            |e| {
                let end = at.saturating_add(removed);
                e.kids.retain(|(o, _)| *o < at || *o >= end);
                for (o, _) in &mut e.kids {
                    if *o >= end {
                        *o = *o - removed + inserted;
                    }
                }
                e.child_count = e.child_count.saturating_sub(removed) + inserted;
            },
        )
    }

    /// Ugrás egy találatra: CSAK a cél őseit nyitja ki (a célt magát nem, más ágat sem),
    /// majd visszaadja a cél sorát. `count_of(útvonal)`: az adott konténer gyerekszáma.
    pub fn reveal(&mut self, path: &[u64], mut count_of: impl FnMut(&[u64]) -> u64) -> Option<u64> {
        if let Some((_, ancestors)) = path.split_last()
            && !ancestors.is_empty()
            && !self.walk_mut(
                ancestors,
                |d| Some(count_of(ancestors.get(..=d).unwrap_or(ancestors))),
                |_| {},
            )
        {
            return None;
        }
        self.row_of(path)
    }

    /// „Mindent kinyit” korlátokkal: legfeljebb `max_new` új csomópont, `max_depth` szint mélyen.
    /// `containers_of(útvonal)`: a konténer-gyerekek (ordinal, gyerekszám) listája — a hívó felel
    /// azért, hogy óriási konténernél ezt is korlátozza.
    pub fn expand_all(
        &mut self,
        path: &[u64],
        child_count: u64,
        max_new: usize,
        max_depth: usize,
        mut containers_of: impl FnMut(&[u64]) -> Vec<(u64, u64)>,
    ) -> usize {
        let mut added = 0usize;
        if !path.is_empty() && !self.is_expanded(path) {
            if !self.expand(path, child_count) {
                return 0;
            }
            added += 1;
        }
        let mut queue = std::collections::VecDeque::from([(path.to_vec(), 0usize)]);
        while let Some((p, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            for (ord, n) in containers_of(&p) {
                if added >= max_new {
                    return added;
                }
                let mut child = p.clone();
                child.push(ord);
                if !self.is_expanded(&child) && self.expand(&child, n) {
                    added += 1;
                }
                queue.push_back((child, depth + 1));
            }
        }
        added
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    /// Tesztfa: minden csomópont gyerekszáma determinisztikusan az útvonalból.
    fn count(path: &[u64]) -> u64 {
        if path.len() >= 4 {
            return 0;
        }
        let h = path
            .iter()
            .fold(7u64, |a, &o| a.wrapping_mul(31).wrapping_add(o));
        h % 5
    }

    /// Brute-force: látható sorok DFS-sel a kinyitott halmazból.
    fn visible(expanded: &BTreeSet<Vec<u64>>, root_n: u64) -> Vec<Vec<u64>> {
        fn go(p: &mut Vec<u64>, n: u64, exp: &BTreeSet<Vec<u64>>, out: &mut Vec<Vec<u64>>) {
            for o in 0..n {
                p.push(o);
                out.push(p.clone());
                if exp.contains(p) {
                    go(p, count(p), exp, out);
                }
                p.pop();
            }
        }
        let mut out = Vec::new();
        go(&mut Vec::new(), root_n, expanded, &mut out);
        out
    }

    #[test]
    fn expanded_paths_are_preorder_and_ancestor_closed() {
        let mut m = RowModel::new(5);
        for p in [&[3u64][..], &[1], &[1, 2], &[1, 0], &[1, 2, 4], &[3, 0]] {
            assert!(m.expand(p, 6), "{p:?}");
        }
        let all = m.expanded_paths(usize::MAX);
        let want: Vec<Vec<u64>> = vec![
            vec![1],
            vec![1, 0],
            vec![1, 2],
            vec![1, 2, 4],
            vec![3],
            vec![3, 0],
        ];
        assert_eq!(all, want);
        // Korlát: a prefix is ős-zárt.
        assert_eq!(m.expanded_paths(3), want[..3].to_vec());
        assert!(m.expanded_paths(0).is_empty());
    }

    fn check(m: &RowModel, expanded: &BTreeSet<Vec<u64>>, root_n: u64) {
        let rows = visible(expanded, root_n);
        assert_eq!(m.row_count(), rows.len() as u64);
        for (r, p) in rows.iter().enumerate() {
            assert_eq!(m.resolve(r as u64).as_ref(), Some(p), "resolve({r})");
            assert_eq!(m.row_of(p), Some(r as u64), "row_of({p:?})");
        }
        assert_eq!(m.resolve(rows.len() as u64), None);
    }

    #[test]
    fn reveal_expands_only_the_target_ancestors() {
        let mut m = RowModel::new(1000);
        m.expand(&[3], 50);
        let before = m.expanded_count();
        let row = m.reveal(&[500, 7, 2], |p| match p {
            [500] => 20,
            [500, 7] => 9,
            _ => 0,
        });
        // Csak [500] és [500,7] nyílt ki; a cél [500,7,2] nem, és más ág sem.
        assert_eq!(m.expanded_count(), before + 2);
        assert!(m.is_expanded(&[500]) && m.is_expanded(&[500, 7]));
        assert!(!m.is_expanded(&[500, 7, 2]));
        assert_eq!(row, Some(50 + 500 + 1 + 7 + 1 + 2));
        assert_eq!(m.resolve(row.unwrap()), Some(vec![500, 7, 2]));
    }

    #[test]
    fn growing_root_and_deep_chain() {
        let mut m = RowModel::new(10);
        assert!(m.set_count(&[], 1_000_000));
        assert_eq!(m.row_count(), 1_000_000);
        // 50 000 mély lánc: iteratív mutáció, nincs stack overflow.
        let path: Vec<u64> = vec![0; 50_000];
        assert_eq!(m.reveal(&path, |_| 1), Some(49_999));
        assert_eq!(m.row_count(), 1_000_000 + 49_999);
        assert!(m.collapse(&[0]));
        assert_eq!(m.row_count(), 1_000_000);
    }

    #[test]
    fn expand_all_respects_limits() {
        let mut m = RowModel::new(3);
        let added = m.expand_all(&[1], 50, 10, 3, |p| {
            (0..count(p).max(4)).map(|o| (o, 4)).collect()
        });
        assert_eq!(added, 10);
        assert_eq!(m.expanded_count(), 10);
    }

    #[test]
    fn splice_children_shifts_and_drops_expanded_kids() {
        let mut m = RowModel::new(4);
        m.expand(&[1], 10);
        for o in [2u64, 5, 7] {
            m.expand(&[1, o], 3);
        }
        m.expand(&[1, 7, 0], 2);
        // [1] alatt a 5. törlése (removed 1) és két új beszúrása a helyére.
        assert!(m.splice_children(&[1], 5, 1, 2));
        assert!(m.is_expanded(&[1, 2]));
        assert!(!m.is_expanded(&[1, 5]));
        assert!(m.is_expanded(&[1, 8]) && m.is_expanded(&[1, 8, 0]));
        assert!(!m.is_expanded(&[1, 7]));
        // sorok: 4 gyökér + 11 gyerek + 3 + 3 + 2
        assert_eq!(m.row_count(), 4 + 11 + 3 + 3 + 2);
        // Gyökérszintű beszúrás és törlés.
        assert!(m.splice_children(&[], 0, 0, 1));
        assert!(m.is_expanded(&[2, 8, 0]));
        assert!(m.splice_children(&[], 2, 1, 0));
        assert_eq!(m.row_count(), 4);
        assert!(!m.splice_children(&[3], 0, 0, 1), "nem kinyitott konténer");
    }

    proptest! {
        #[test]
        fn matches_brute_force(ops in prop::collection::vec((prop::collection::vec(0u64..5, 1..4), any::<bool>()), 0..40)) {
            let root_n = 6;
            let mut m = RowModel::new(root_n);
            let mut expanded: BTreeSet<Vec<u64>> = BTreeSet::new();
            for (path, expand) in ops {
                // csak érvényes, látható csomópontra alkalmazzuk (mint a UI)
                let valid = path.iter().enumerate().all(|(d, &o)| o < if d == 0 { root_n } else { count(&path[..d]) })
                    && (1..path.len()).all(|d| expanded.contains(&path[..d]));
                if !valid { continue; }
                if expand && count(&path) > 0 {
                    m.expand(&path, count(&path));
                    expanded.insert(path);
                } else {
                    m.collapse(&path);
                    expanded.retain(|p| !p.starts_with(&path));
                }
                check(&m, &expanded, root_n);
            }
        }
    }
}
