//! F5: saves the view (expanded branches, selection, scroll position) before a reload and restores
//! it afterwards.
//!
//! Ordinal paths are fragile (one inserted key shifts everything), so we store a semantic path:
//! the key for object members (+ the old ordinal as a hint), the index for array elements.
//! Restoring is progressive: while the indexer runs it only decides on already-indexed regions
//! ("not available yet" ≠ "deleted"); for anything that is gone for good it stops at the nearest
//! existing parent. After the user's first scroll / click the restore stops — we don't yank the
//! view.

use crate::doc::OpenDoc;
use jv_core::bytes::ByteSource;
use jv_core::nav::{ChildInfo, NodeRef};
use jv_core::text::decode_string;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Save at most this many expanded branches (the first N in pre-order).
pub const MAX_RESTORE_BRANCHES: usize = 300;
/// Number of bytes decoded for key comparison.
const KEY_CAP: usize = 4096;
/// Look for a key first within ± this many of the old ordinal…
const KEY_NEAR: u64 = 32;
/// …then from the start, over at most this many children.
const KEY_SCAN_LIMIT: u64 = 4096;
/// While indexing, retry at most this often.
const RETRY_EVERY: Duration = Duration::from_millis(150);
/// Time budget of one step (part of a UI frame).
const STEP_BUDGET: Duration = Duration::from_millis(8);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Seg {
    /// Array element, NDJSON line or top-level value.
    Index(u64),
    /// Object member: key + the old ordinal (a hint; decides between duplicate keys).
    Key { name: String, hint: u64 },
}

pub type SemPath = Vec<Seg>;

/// View state saved before a reload.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Pre-order, ancestor-closed list.
    pub expanded: Vec<SemPath>,
    pub selected: Option<SemPath>,
    /// The row at the top of the screen.
    pub top: Option<SemPath>,
    pub frac: f32,
    pub visible_rows: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct ViewState {
    top: u64,
    frac_bits: u32,
    selected: Option<Vec<u64>>,
}

pub(crate) struct Restore {
    snap: Snapshot,
    next: usize,
    /// Resolved prefixes. The index is append-only, so anything resolved once stays valid.
    memo: HashMap<SemPath, Vec<u64>>,
    expect: Option<ViewState>,
    last_try: Option<Instant>,
    budget: Duration,
}

enum Resolved {
    Full(Vec<u64>),
    /// The longest still-existing prefix; `pending`: the missing part may still be under indexing.
    Partial {
        path: Vec<u64>,
        pending: bool,
    },
}

fn key_name<S: ByteSource + ?Sized>(src: &S, k: u64) -> String {
    let w = src.window(k, KEY_CAP * 4 + 16);
    decode_string(w.bytes(), k, KEY_CAP).0
}

impl OpenDoc {
    /// Saves the view (fast: ~1 child lookup per expanded branch, memoized).
    pub fn snapshot(&mut self) -> Snapshot {
        let mut memo: HashMap<Vec<u64>, Seg> = HashMap::new();
        let paths = self.rows.expanded_paths(MAX_RESTORE_BRANCHES);
        let expanded = paths
            .iter()
            .filter_map(|p| self.sem_path(p, &mut memo))
            .collect();
        let selected = self
            .view
            .selected
            .clone()
            .and_then(|p| self.sem_path(&p, &mut memo));
        let top = self
            .rows
            .resolve(self.view.top_row)
            .and_then(|p| self.sem_path(&p, &mut memo));
        Snapshot {
            expanded,
            selected,
            top,
            frac: self.view.frac,
            visible_rows: self.view.visible_rows,
        }
    }

    fn sem_path(&mut self, path: &[u64], memo: &mut HashMap<Vec<u64>, Seg>) -> Option<SemPath> {
        let mut out = Vec::with_capacity(path.len());
        for i in 0..path.len() {
            let prefix = path.get(..=i)?;
            if let Some(s) = memo.get(prefix) {
                out.push(s.clone());
                continue;
            }
            let ord = *prefix.last()?;
            let parent = self.node_ref(path.get(..i)?)?;
            let info = self.doc().child(parent, ord)?;
            let seg = match info.key {
                Some(k) if i > 0 => Seg::Key {
                    name: key_name(&self.src, k),
                    hint: ord,
                },
                _ => Seg::Index(ord),
            };
            memo.insert(prefix.to_vec(), seg.clone());
            out.push(seg);
        }
        Some(out)
    }

    /// Starts the restore (the first step runs immediately).
    pub fn set_restore(&mut self, snap: Snapshot) {
        self.set_restore_budget(snap, STEP_BUDGET);
    }

    /// Like [`Self::set_restore`], with a configurable step time budget (for tests).
    pub(crate) fn set_restore_budget(&mut self, snap: Snapshot, budget: Duration) {
        self.view.visible_rows = snap.visible_rows;
        self.restore = Some(Restore {
            snap,
            next: 0,
            memo: HashMap::new(),
            expect: None,
            last_try: None,
            budget,
        });
        self.step_restore();
    }

    pub fn restoring(&self) -> bool {
        self.restore.is_some()
    }

    fn view_state(&self) -> ViewState {
        ViewState {
            top: self.view.top_row,
            frac_bits: self.view.frac.to_bits(),
            selected: self.view.selected.clone(),
        }
    }

    /// Is the node's child list final (can it no longer grow during indexing)?
    fn settled(&self, parent: NodeRef) -> bool {
        if !self.indexing() {
            return true;
        }
        match parent {
            NodeRef::Big(i) => self.ix().container(i).is_some_and(|c| !c.is_open()),
            // A small container is < T bytes; once its whole possible range is indexed it can no
            // longer
            // be promoted to big, and its child list is final.
            NodeRef::Small(s) => {
                s.saturating_add(self.cfg.big_threshold) <= self.skel.indexed_until
            }
        }
    }

    fn resolve_sem(&mut self, sp: &[Seg], memo: &mut HashMap<SemPath, Vec<u64>>) -> Resolved {
        let mut cur: Vec<u64> = Vec::with_capacity(sp.len());
        for i in 0..sp.len() {
            let Some(prefix) = sp.get(..=i) else { break };
            if let Some(p) = memo.get(prefix) {
                cur.clone_from(p);
                continue;
            }
            let Some(parent) = self.node_ref(&cur) else {
                // No longer a container (e.g. an object became a number): final.
                return Resolved::Partial {
                    path: cur,
                    pending: false,
                };
            };
            let n = self.doc().child_count(parent);
            let found = match prefix.last() {
                Some(Seg::Index(o)) => (*o < n).then_some(*o),
                Some(Seg::Key { name, hint }) => self.find_key(parent, n, name, *hint),
                None => None,
            };
            let Some(o) = found else {
                let pending = !self.settled(parent);
                return Resolved::Partial { path: cur, pending };
            };
            cur.push(o);
            memo.insert(prefix.to_vec(), cur.clone());
        }
        Resolved::Full(cur)
    }

    /// Key lookup: first around the old position (the typical case: nothing or little shifted),
    /// then, bounded, from the start.
    fn find_key(&self, parent: NodeRef, n: u64, name: &str, hint: u64) -> Option<u64> {
        let doc = self.doc();
        let is = |c: &ChildInfo| c.key.is_some_and(|k| key_name(&self.src, k) == name);
        let from = hint.saturating_sub(KEY_NEAR).min(n);
        let near = doc.children(
            parent,
            from,
            usize::try_from(2 * KEY_NEAR + 1).unwrap_or(65),
        );
        if let Some(c) = near
            .iter()
            .find(|c| c.ordinal == hint && is(c))
            .or_else(|| near.iter().find(|c| is(c)))
        {
            return Some(c.ordinal);
        }
        let lim = n.min(KEY_SCAN_LIMIT);
        let mut o = 0;
        while o < lim {
            let batch = doc.children(parent, o, 512);
            if let Some(c) = batch.iter().find(|c| c.ordinal < lim && is(c)) {
                return Some(c.ordinal);
            }
            match batch.last() {
                Some(c) => o = c.ordinal + 1,
                None => break,
            }
        }
        None
    }

    /// One restore step (called by `pump` every frame). Time-budgeted, and runs less often while
    /// indexing.
    pub(crate) fn step_restore(&mut self) {
        let Some(mut r) = self.restore.take() else {
            return;
        };
        // The user scrolled / selected / jumped: we no longer take the view away from them.
        if r.expect.as_ref().is_some_and(|e| *e != self.view_state()) {
            return;
        }
        let settled = !self.indexing();
        if !settled && r.last_try.is_some_and(|t| t.elapsed() < RETRY_EVERY) {
            self.restore = Some(r);
            return;
        }
        r.last_try = Some(Instant::now());
        let t0 = Instant::now();
        let mut processed = 0usize;
        while let Some(sp) = r.snap.expanded.get(r.next).cloned() {
            // At least one item per step: makes progress even with a zero budget.
            if processed > 0 && t0.elapsed() > r.budget {
                break;
            }
            processed += 1;
            match self.resolve_sem(&sp, &mut r.memo) {
                Resolved::Full(p) => {
                    self.expand(&p);
                    r.next += 1;
                }
                // Not indexed yet: because of the ordering (parent before child) we wait here.
                Resolved::Partial { pending: true, .. } => break,
                // Gone for good: skip.
                Resolved::Partial { pending: false, .. } => r.next += 1,
            }
        }
        let expansions_done = r.next >= r.snap.expanded.len();
        let view_done = self.apply_view(&mut r);
        r.expect = Some(self.view_state());
        if !(expansions_done && view_done) {
            self.restore = Some(r);
        }
    }

    /// Selection and scroll position. `true` if both are decided for good.
    fn apply_view(&mut self, r: &mut Restore) -> bool {
        let mut done = true;
        let mut sel_row = None;
        if let Some(sp) = r.snap.selected.clone() {
            let target = match self.resolve_sem(&sp, &mut r.memo) {
                Resolved::Full(p) => Some(p),
                Resolved::Partial { pending: true, .. } => {
                    done = false;
                    None
                }
                // The nearest still-existing parent.
                Resolved::Partial { path, .. } => Some(path),
            };
            if let Some(p) = target {
                if p.is_empty() {
                    self.view.selected = None;
                } else {
                    sel_row = self.reveal_path(&p);
                    self.view.selected = sel_row.map(|_| p);
                }
            }
        }
        let mut top = None;
        if let Some(sp) = r.snap.top.clone() {
            match self.resolve_sem(&sp, &mut r.memo) {
                Resolved::Full(p) => top = self.rows.row_of(&p).map(|t| (t, r.snap.frac)),
                Resolved::Partial { pending: true, .. } => done = false,
                Resolved::Partial { path, .. } => top = self.rows.row_of(&path).map(|t| (t, 0.0)),
            }
        }
        let vis = self.view.visible_rows.max(1);
        let (mut t, mut frac) = top.unwrap_or((self.view.top_row, self.view.frac));
        if let Some(s) = sel_row
            && (s < t || s >= t + vis)
        {
            t = s.saturating_sub(vis / 2);
            frac = 0.0;
        }
        // Same clamping as in `show_tree` — otherwise it would look like a "user scroll".
        let max_top = self.rows.row_count().saturating_sub(vis);
        if t > max_top {
            t = max_top;
            frac = 0.0;
        }
        self.view.top_row = t;
        self.view.frac = frac;
        self.version += 1;
        done
    }
}
