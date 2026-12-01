//! Navigáció a skeleton + ablak-parser fölött: gyerek-elérés, `locate(offset)`, JSON Path.
//!
//! Csomópont-azonosító a virtuális gyökértől vezető ordinal-útvonal; a nagy konténereket a
//! skeleton indexe, a kicsiket az érték kezdő offsetje azonosítja ([`NodeRef`]).

use crate::bytes::{ByteSource, Bytes};
use crate::config::{Format, IndexConfig};
use crate::edit::IndexView;
use crate::index::{ContainerKind, Skeleton};
use crate::text::{decode_string, key_segment, value_after_key};
use crate::window::{Context, Kind, NoBig, Stop, Tape, parse_siblings, parse_value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeRef {
    /// Skeleton-beli nagy konténer (a 0. a virtuális gyökér).
    Big(u32),
    /// Kicsi konténer az érték kezdő offsetjén (`{` / `[`).
    Small(u64),
}

/// Egy gyerek leírása megjelenítéshez.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildInfo {
    pub ordinal: u64,
    /// A gyerek eleje (objektumtagnál a kulcs nyitó idézőjele).
    pub start: u64,
    /// Kulcs nyitó idézőjele, ha objektumtag.
    pub key: Option<u64>,
    /// Az érték eleje.
    pub value: u64,
    pub kind: Kind,
    /// Konténernél gyerekszám (nagynál pontos, kicsinél max. 2^26-1), skalárnál bájthossz.
    pub n: u64,
    pub big: Option<u32>,
    pub partial: bool,
}

impl ChildInfo {
    /// Kinyitható-e, és ha igen, hogyan érhetők el a gyerekei.
    pub fn node_ref(&self) -> Option<NodeRef> {
        match (self.big, self.kind.is_container()) {
            (Some(i), _) => Some(NodeRef::Big(i)),
            (None, true) => Some(NodeRef::Small(self.value)),
            _ => None,
        }
    }
}

/// Ennyi testvért parsolunk egy menetben checkpointtól való előrehaladáskor.
const SCAN_BATCH: u64 = 4096;

/// Navigáció egy bájtforrás fölött. `S`: `[u8]` / `Vec<u8>` (memória, mmap-szelet) vagy
/// [`crate::source::Source`] (mmap vagy pread). Minden művelet csak a szükséges ablakot kéri le.
pub struct Doc<'a, S: ByteSource + ?Sized = [u8]> {
    pub src: &'a S,
    /// Logikai index-nézet (szerkesztés nélkül a Skeleton maga).
    pub ix: IndexView<'a>,
    pub budget: u32,
}

impl<'a, S: ByteSource + ?Sized> Doc<'a, S> {
    pub fn new(src: &'a S, skel: &'a Skeleton, cfg: &IndexConfig) -> Self {
        Self::with_index(src, IndexView::plain(skel), cfg)
    }

    /// Szerkesztett dokumentum: a `src` logikai bájtforrás, az `ix` a hozzá tartozó nézet.
    pub fn with_index(src: &'a S, ix: IndexView<'a>, cfg: &IndexConfig) -> Self {
        Self {
            src,
            ix,
            budget: cfg.window_budget(),
        }
    }

    /// Ablakméret egy parse-hoz: a budget + tartalék a kulcs utáni érték-pozícióhoz.
    fn win_len(&self) -> usize {
        self.budget as usize + 64 * 1024
    }

    pub fn root(&self) -> NodeRef {
        NodeRef::Big(0)
    }

    /// Végső tartalék, ha a testvér-szalag egy hosszú whitespace-futamban állt meg, és a következő
    /// gyereknek nincs pontos checkpointja (a C-szabály checkpointja egy véglegesítés kitöltése
    /// után elveszhet): a whitespace — és ha a futam egy érték után állt, a vessző és az utána
    /// jövő whitespace — lineáris átlépése a következő érték elejéig. Lassabb, de mindig helyes.
    fn skip_gap(&self, tape: &Tape, limit: u64) -> Option<u64> {
        if tape.stop != Stop::Budget {
            return None;
        }
        const STEP: usize = 1 << 20;
        let ws = |c: u8| matches!(c, b' ' | b'\t' | b'\r' | b'\n');
        let (mut p, mut comma) = (tape.end, false);
        let starts_in_ws = {
            let w = self.src.window(p, 1);
            w.bytes()
                .get(usize::try_from(p).ok()?)
                .is_some_and(|&c| ws(c))
        };
        if !starts_in_ws {
            return None;
        }
        while p < limit {
            let w = self.src.window(p, STEP);
            let b = w.bytes();
            let mut moved = false;
            while let Some(&c) = b.get(usize::try_from(p).ok()?) {
                moved = true;
                if ws(c) {
                    p += 1;
                } else if c == b',' && !comma {
                    comma = true;
                    p += 1;
                } else {
                    return Some(p);
                }
                if p >= limit {
                    return None;
                }
            }
            if !moved {
                return None;
            }
        }
        None
    }

    /// Testvérek parse-a egy ablakon; ha az ablak (pread) a fájl vége előtt elfogyott, és nem volt
    /// előrehaladás vagy az utolsó elem csonka, négyszeres ablakkal újrapróbálja (max. 64 MiB).
    /// mmap-en az ablak a teljes fájl, így ez sosem ismétel.
    fn siblings_adaptive(
        &self,
        pos: u64,
        ctx: Context,
        want: u64,
    ) -> (crate::bytes::Win<'a>, Tape) {
        const MAX_WINDOW: usize = 64 * 1024 * 1024;
        let mut len = self.win_len();
        loop {
            let w = self.src.window(pos, len);
            let tape = parse_siblings(w.bytes(), pos, ctx, want, self.budget, &self.ix);
            let short = !w.bytes().reaches_eof()
                && tape.stop == Stop::Budget
                && tape.resume.is_none()
                && tape
                    .top_level()
                    .last()
                    .is_none_or(|i| tape.node(i).is_some_and(|n| n.partial()));
            if !short || len >= MAX_WINDOW {
                return (w, tape);
            }
            len = (len * 4).min(MAX_WINDOW);
        }
    }

    fn context(&self, kind: ContainerKind) -> Context {
        match kind {
            ContainerKind::Root => Context::Root {
                ndjson: self.ix.format() == Format::Ndjson,
            },
            ContainerKind::Object => Context::Object,
            ContainerKind::Array => Context::Array,
        }
    }

    fn small_tape(&self, start: u64) -> (crate::bytes::Win<'a>, Tape) {
        let w = self.src.window(start, self.win_len());
        let tape = parse_value(w.bytes(), start, self.budget, &NoBig);
        (w, tape)
    }

    pub fn child_count(&self, node: NodeRef) -> u64 {
        match node {
            NodeRef::Big(i) => self.ix.container(i).map_or(0, |c| c.child_count),
            NodeRef::Small(s) => self
                .small_tape(s)
                .1
                .nodes
                .first()
                .map_or(0, |n| u64::from(n.n())),
        }
    }

    fn info(&self, src: Bytes<'_>, tape: &Tape, i: usize, ordinal: u64) -> Option<ChildInfo> {
        let node = tape.node(i)?;
        let start = tape.start(i)?;
        let key = node.has_key().then_some(start);
        let value = match key {
            Some(k) => match value_after_key(src, k) {
                Some(v) => v,
                // A kulcs utáni érték az ablakon túl van (pread): kérünk egy ablakot a kulcstól.
                None => {
                    value_after_key(self.src.window(k, self.win_len()).bytes(), k).unwrap_or(start)
                }
            },
            None => start,
        };
        let big = node.big().then(|| self.ix.big_at(value)).flatten();
        let n = match big.and_then(|b| self.ix.container(b)) {
            Some(c) => c.child_count,
            None => u64::from(node.n()),
        };
        Some(ChildInfo {
            ordinal,
            start,
            key,
            value,
            kind: node.kind(),
            n,
            big,
            partial: node.partial(),
        })
    }

    /// Legfeljebb `count` gyerek a `from` ordinaltól.
    pub fn children(&self, node: NodeRef, from: u64, count: usize) -> Vec<ChildInfo> {
        let mut out = Vec::with_capacity(count.min(1024));
        match node {
            NodeRef::Small(s) => {
                let (w, tape) = self.small_tape(s);
                for (ord, i) in tape
                    .children(0)
                    .enumerate()
                    .skip(usize::try_from(from).unwrap_or(usize::MAX))
                    .take(count)
                {
                    if let Some(info) = self.info(w.bytes(), &tape, i, ord as u64) {
                        out.push(info);
                    }
                }
            }
            NodeRef::Big(idx) => {
                let Some(c) = self.ix.container(idx) else {
                    return out;
                };
                let Some((mut pos, mut ord)) = self.ix.ck_for_ordinal(idx, from) else {
                    return out;
                };
                let ctx = self.context(c.kind);
                while out.len() < count && ord < c.child_count {
                    let want = (from.saturating_sub(ord)) + (count - out.len()) as u64;
                    let (w, tape) = self.siblings_adaptive(pos, ctx, want);
                    for i in tape.top_level() {
                        if ord >= from
                            && out.len() < count
                            && let Some(info) = self.info(w.bytes(), &tape, i, ord)
                        {
                            out.push(info);
                        }
                        ord += 1;
                    }
                    match (tape.stop, tape.resume) {
                        (Stop::Count | Stop::Budget, Some(r)) if r > pos => pos = r,
                        (Stop::Complete, _) => break,
                        // Nem folytatható szalag (túl hosszú elem, korlátos whitespace, ablakvég):
                        // a következő ordinal checkpointjára ugrunk (F4/F5) — a C-szabály szerint van.
                        _ => match self.ix.ck_exactly(idx, ord, pos) {
                            Some(o) => pos = o,
                            None => match self.skip_gap(&tape, c.end) {
                                Some(o) if o > pos => pos = o,
                                _ => break,
                            },
                        },
                    }
                }
            }
        }
        out
    }

    pub fn child(&self, node: NodeRef, ordinal: u64) -> Option<ChildInfo> {
        self.children(node, ordinal, 1).into_iter().next()
    }

    /// Ordinal-útvonal feloldása a gyökértől.
    pub fn resolve(&self, path: &[u64]) -> Option<Vec<ChildInfo>> {
        let mut node = self.root();
        let mut out = Vec::with_capacity(path.len());
        for (depth, &ord) in path.iter().enumerate() {
            let info = self.child(node, ord)?;
            out.push(info);
            if depth + 1 < path.len() {
                node = info.node_ref()?;
            }
        }
        Some(out)
    }

    /// A legmélyebb érték, amely az offsetet tartalmazza, útvonallal együtt a gyökértől.
    /// Csak OLVAS — a kinyitás a hívó döntése (lásd [`crate::rows::RowModel::reveal`]).
    pub fn locate(&self, offset: u64) -> Vec<ChildInfo> {
        let mut path = Vec::new();
        let mut node = self.root();
        loop {
            let next = match node {
                NodeRef::Big(idx) => self.locate_in_big(idx, offset),
                NodeRef::Small(s) => {
                    self.locate_in_small(s, offset, &mut path);
                    return path;
                }
            };
            match next {
                Some(info) => {
                    path.push(info);
                    match info.node_ref() {
                        Some(r) => node = r,
                        None => return path,
                    }
                }
                None => return path,
            }
        }
    }

    fn locate_in_big(&self, idx: u32, offset: u64) -> Option<ChildInfo> {
        let c = self.ix.container(idx)?;
        if c.kind != ContainerKind::Root && (offset < c.start || offset >= c.end) {
            return None;
        }
        let (mut pos, mut ord) = self.ix.ck_for_offset(idx, offset)?;
        let ctx = self.context(c.kind);
        let mut best: Option<ChildInfo> = None;
        loop {
            let (w, tape) = self.siblings_adaptive(pos, ctx, SCAN_BATCH);
            for i in tape.top_level() {
                let start = tape.start(i)?;
                if start > offset {
                    return best.filter(|b| self.contains(b, offset, Some(start)));
                }
                best = self.info(w.bytes(), &tape, i, ord);
                ord += 1;
            }
            let end = (c.kind != ContainerKind::Root).then_some(c.end);
            match (tape.stop, tape.resume) {
                (Stop::Count | Stop::Budget, Some(r)) if r > pos => pos = r,
                (Stop::Complete, _) => return best.filter(|b| self.contains(b, offset, end)),
                _ => match self.ix.ck_exactly(idx, ord, pos) {
                    // A következő gyerek a cél után kezdődik: a cél az előzőben van.
                    Some(o) if o > offset => {
                        return best.filter(|b| self.contains(b, offset, Some(o)));
                    }
                    Some(o) => pos = o,
                    None => match self.skip_gap(&tape, c.end) {
                        Some(o) if o > offset => {
                            return best.filter(|b| self.contains(b, offset, Some(o)));
                        }
                        Some(o) if o > pos => pos = o,
                        _ => return best.filter(|b| self.contains(b, offset, end)),
                    },
                },
            }
        }
    }

    /// Tartalmazza-e a gyerek az offsetet. Nagy gyereknél a skeleton vége pontos; kicsinél
    /// a következő testvér eleje (vagy a szülő vége) a felső korlát.
    fn contains(&self, info: &ChildInfo, offset: u64, upper: Option<u64>) -> bool {
        if let Some(c) = info.big.and_then(|b| self.ix.container(b)) {
            return offset < c.end;
        }
        upper.is_none_or(|u| offset < u)
    }

    fn locate_in_small(&self, start: u64, offset: u64, path: &mut Vec<ChildInfo>) {
        let (w, tape) = self.small_tape(start);
        let mut node = 0usize;
        loop {
            let mut hit = None;
            for (ord, i) in tape.children(node).enumerate() {
                let Some(s) = tape.start(i) else { break };
                if s > offset {
                    break;
                }
                if offset < tape.subtree_end(i) {
                    hit = Some((ord, i));
                }
            }
            let Some((ord, i)) = hit else { return };
            let Some(info) = self.info(w.bytes(), &tape, i, ord as u64) else {
                return;
            };
            path.push(info);
            if !info.kind.is_container() {
                return;
            }
            node = i;
        }
    }

    /// Egy érték (részfa) vége: nagy konténernél a skeletonból, kicsinél parse-olva, skalárnál a hossz.
    pub fn value_end(&self, info: &ChildInfo) -> u64 {
        if let Some(c) = info.big.and_then(|b| self.ix.container(b)) {
            return c.end.min(self.src.len());
        }
        if info.kind.is_container() {
            return self.small_tape(info.value).1.end;
        }
        info.value + info.n
    }

    /// JSON Path (`$.users[42].email`). JSON-ban egyetlen top-level értéknél a gyökér `$`,
    /// NDJSON-ban / több top-level értéknél `$[sor]`.
    pub fn json_path(&self, path: &[ChildInfo]) -> String {
        let mut s = String::from("$");
        let single_root = self.ix.format() == Format::Json && self.ix.root_children() <= 1;
        for (depth, step) in path.iter().enumerate() {
            if depth == 0 {
                if !single_root {
                    s.push_str(&format!("[{}]", step.ordinal));
                }
                continue;
            }
            match step.key {
                Some(k) => {
                    let w = self.src.window(k, 4096 * 4);
                    s.push_str(&key_segment(&decode_string(w.bytes(), k, 4096).0));
                }
                None => s.push_str(&format!("[{}]", step.ordinal)),
            }
        }
        s
    }
}
#[cfg(test)]
mod tests;
