//! Navigáció a skeleton + ablak-parser fölött: gyerek-elérés, `locate(offset)`, JSON Path.
//!
//! Csomópont-azonosító a virtuális gyökértől vezető ordinal-útvonal; a nagy konténereket a
//! skeleton indexe, a kicsiket az érték kezdő offsetje azonosítja ([`NodeRef`]).

use crate::config::{Format, IndexConfig};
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

pub struct Doc<'a> {
    pub src: &'a [u8],
    pub skel: &'a Skeleton,
    pub budget: u32,
}

impl<'a> Doc<'a> {
    pub fn new(src: &'a [u8], skel: &'a Skeleton, cfg: &IndexConfig) -> Self {
        Self {
            src,
            skel,
            budget: cfg.window_budget(),
        }
    }

    pub fn root(&self) -> NodeRef {
        NodeRef::Big(0)
    }

    fn context(&self, kind: ContainerKind) -> Context {
        match kind {
            ContainerKind::Root => Context::Root {
                ndjson: self.skel.format == Format::Ndjson,
            },
            ContainerKind::Object => Context::Object,
            ContainerKind::Array => Context::Array,
        }
    }

    fn small_tape(&self, start: u64) -> Tape {
        parse_value(self.src, start, self.budget, &NoBig)
    }

    pub fn child_count(&self, node: NodeRef) -> u64 {
        match node {
            NodeRef::Big(i) => self.skel.container(i).map_or(0, |c| c.child_count),
            NodeRef::Small(s) => self
                .small_tape(s)
                .nodes
                .first()
                .map_or(0, |n| u64::from(n.n())),
        }
    }

    fn info(&self, tape: &Tape, i: usize, ordinal: u64) -> Option<ChildInfo> {
        let node = tape.node(i)?;
        let start = tape.start(i)?;
        let key = node.has_key().then_some(start);
        let value = match key {
            Some(k) => value_after_key(self.src, k)?,
            None => start,
        };
        let big = node.big().then(|| self.skel.big_at(value)).flatten();
        let n = match big.and_then(|b| self.skel.container(b)) {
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
                let tape = self.small_tape(s);
                for (ord, i) in tape
                    .children(0)
                    .enumerate()
                    .skip(usize::try_from(from).unwrap_or(usize::MAX))
                    .take(count)
                {
                    if let Some(info) = self.info(&tape, i, ord as u64) {
                        out.push(info);
                    }
                }
            }
            NodeRef::Big(idx) => {
                let Some(c) = self.skel.container(idx) else {
                    return out;
                };
                let Some(ck) = c.checkpoint_for_ordinal(from) else {
                    return out;
                };
                let ctx = self.context(c.kind);
                let (mut pos, mut ord) = (ck.offset, ck.ordinal);
                while out.len() < count {
                    let want = (from.saturating_sub(ord)) + (count - out.len()) as u64;
                    let tape = parse_siblings(self.src, pos, ctx, want, self.budget, self.skel);
                    for i in tape.top_level() {
                        if ord >= from
                            && out.len() < count
                            && let Some(info) = self.info(&tape, i, ord)
                        {
                            out.push(info);
                        }
                        ord += 1;
                    }
                    match (tape.stop, tape.resume) {
                        (Stop::Count | Stop::Budget, Some(r)) if r > pos => pos = r,
                        _ => break,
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
        let c = self.skel.container(idx)?;
        if c.kind != ContainerKind::Root && (offset < c.start || offset >= c.end) {
            return None;
        }
        let ck = c.checkpoint_for_offset(offset)?;
        let ctx = self.context(c.kind);
        let (mut pos, mut ord) = (ck.offset, ck.ordinal);
        let mut best: Option<ChildInfo> = None;
        loop {
            let tape = parse_siblings(self.src, pos, ctx, SCAN_BATCH, self.budget, self.skel);
            for i in tape.top_level() {
                let start = tape.start(i)?;
                if start > offset {
                    return best.filter(|b| self.contains(b, offset, Some(start)));
                }
                best = self.info(&tape, i, ord);
                ord += 1;
            }
            match (tape.stop, tape.resume) {
                (Stop::Count | Stop::Budget, Some(r)) if r > pos => pos = r,
                _ => {
                    let end = (c.kind != ContainerKind::Root).then_some(c.end);
                    return best.filter(|b| self.contains(b, offset, end));
                }
            }
        }
    }

    /// Tartalmazza-e a gyerek az offsetet. Nagy gyereknél a skeleton vége pontos; kicsinél
    /// a következő testvér eleje (vagy a szülő vége) a felső korlát.
    fn contains(&self, info: &ChildInfo, offset: u64, upper: Option<u64>) -> bool {
        if let Some(c) = info.big.and_then(|b| self.skel.container(b)) {
            return offset < c.end;
        }
        upper.is_none_or(|u| offset < u)
    }

    fn locate_in_small(&self, start: u64, offset: u64, path: &mut Vec<ChildInfo>) {
        let tape = self.small_tape(start);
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
            let Some(info) = self.info(&tape, i, ord as u64) else {
                return;
            };
            path.push(info);
            if !info.kind.is_container() {
                return;
            }
            node = i;
        }
    }

    /// JSON Path (`$.users[42].email`). JSON-ban egyetlen top-level értéknél a gyökér `$`,
    /// NDJSON-ban / több top-level értéknél `$[sor]`.
    pub fn json_path(&self, path: &[ChildInfo]) -> String {
        let mut s = String::from("$");
        let single_root = self.skel.format == Format::Json
            && self.skel.root().is_some_and(|r| r.child_count <= 1);
        for (depth, step) in path.iter().enumerate() {
            if depth == 0 {
                if !single_root {
                    s.push_str(&format!("[{}]", step.ordinal));
                }
                continue;
            }
            match step.key {
                Some(k) => s.push_str(&key_segment(&decode_string(self.src, k, 4096).0)),
                None => s.push_str(&format!("[{}]", step.ordinal)),
            }
        }
        s
    }
}

#[cfg(test)]
mod tests;
